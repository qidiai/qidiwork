"""Provider adapters: mock token semantics, SDK adapters against fake clients.

These tests never touch the network: the mock provider is pure in-memory and the
official adapters are exercised through injected fake clients.
"""

from __future__ import annotations

import importlib.util
import json
import socket
from urllib.parse import urlencode

import pytest
from fastapi.testclient import TestClient

from payment_sandbox.api.app import create_app
from payment_sandbox.errors import CallbackVerificationError
from payment_sandbox.providers.alipay import AlipayProvider
from payment_sandbox.providers.base import (
    CheckoutRequest,
    ProviderNotConfigured,
    cents_to_yuan,
    yuan_to_cents,
)
from payment_sandbox.providers.mock import MockPaymentProvider
from payment_sandbox.providers.wechat import NATIVE_PATH, WechatProvider
from payment_sandbox.utils import now_ts

from .conftest import alipay_settings, auth_headers


# ---------------------------------------------------------------------------
# amount helpers
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("cents", "text"),
    [(0, "0.00"), (1, "0.01"), (990, "9.90"), (4900, "49.00"), (123456, "1234.56")],
)
def test_cents_to_yuan(cents, text):
    assert cents_to_yuan(cents) == text


@pytest.mark.parametrize(("text", "cents"), [("9.9", 990), ("0.01", 1), (49, 4900)])
def test_yuan_to_cents(text, cents):
    assert yuan_to_cents(text) == cents


def test_yuan_to_cents_rejects_sub_cent():
    with pytest.raises(ValueError):
        yuan_to_cents("9.901")


# ---------------------------------------------------------------------------
# mock provider
# ---------------------------------------------------------------------------


def _checkout_request(order_id: str = "ord_test", amount_cents: int = 990) -> CheckoutRequest:
    return CheckoutRequest(
        order_id=order_id,
        amount_cents=amount_cents,
        currency="CNY",
        subject="QIDI Starter",
        user_id="alice",
        expires_at=now_ts() + 1800,
    )


def test_mock_checkout_roundtrip():
    provider = MockPaymentProvider(secret="s" * 32)
    checkout = provider.create_checkout(_checkout_request())
    assert checkout.kind == "mock"
    token = checkout.payload["token"]

    body = json.dumps({"token": token, "outcome": "success"}).encode()
    event = provider.verify_callback(body, {})
    assert event.status == "paid"
    assert event.order_id == "ord_test"
    assert event.amount_cents == 990
    assert event.currency == "CNY"
    assert event.merchant_id == "mock-merchant"

    # the same confirmation replayed yields the same event id
    assert provider.verify_callback(body, {}).event_id == event.event_id


def test_mock_rejects_forged_token():
    provider = MockPaymentProvider(secret="s" * 32)
    provider.create_checkout(_checkout_request())
    with pytest.raises(CallbackVerificationError):
        provider.verify_callback(
            json.dumps({"token": "forged-token", "outcome": "success"}).encode(), {}
        )


def test_mock_rejects_unknown_outcome():
    provider = MockPaymentProvider(secret="s" * 32)
    token = provider.create_checkout(_checkout_request()).payload["token"]
    with pytest.raises(CallbackVerificationError):
        provider.verify_callback(
            json.dumps({"token": token, "outcome": "refund-everything"}).encode(), {}
        )


def test_mock_query_and_refund():
    provider = MockPaymentProvider(secret="s" * 32)
    provider.create_checkout(_checkout_request())
    token = provider.create_checkout(_checkout_request()).payload["token"]
    provider.verify_callback(json.dumps({"token": token, "outcome": "success"}).encode(), {})
    assert provider.query_order("ord_test").status == "paid"

    refund = provider.refund("ord_test", "mock_ord_test", 990)
    assert refund.accepted is True
    assert refund.amount_cents == 990


def test_mock_flow_never_opens_a_socket(monkeypatch, settings):
    def boom(*args, **kwargs):  # pragma: no cover - only fires on a regression
        raise AssertionError("network access attempted in sandbox mode")

    with TestClient(create_app(settings)) as client:
        # Patch only after the client's event loop exists: asyncio builds its
        # self-pipe through socketpair/connect at loop creation time.
        monkeypatch.setattr(socket.socket, "connect", boom)
        monkeypatch.setattr(socket.socket, "connect_ex", boom)
        monkeypatch.setattr(socket, "create_connection", boom)
        monkeypatch.setattr(socket, "getaddrinfo", boom)

        headers = auth_headers()
        order = client.post(
            "/v1/recharge/orders", headers=headers, json={"package_id": "starter"}
        ).json()["order"]
        paid = client.post(
            "/v1/payments/mock/confirm", headers=headers, json={"order_id": order["id"]}
        )
        assert paid.status_code == 200
        assert paid.json()["wallet"]["usage_credits"] == 100


# ---------------------------------------------------------------------------
# Alipay adapter (fake client, no network)
# ---------------------------------------------------------------------------


class FakeAlipayClient:
    def __init__(self, *, verify_result: bool = True) -> None:
        self.verify_result = verify_result
        self.calls: list[tuple[str, dict]] = []

    def api_alipay_trade_page_pay(self, **kwargs):
        self.calls.append(("page_pay", kwargs))
        return "app_id=2021&sign=deadbeef"

    def verify(self, data, signature):
        self.calls.append(("verify", {"data": data, "signature": signature}))
        return self.verify_result

    def api_alipay_trade_query(self, **kwargs):
        self.calls.append(("query", kwargs))
        return {"trade_status": "TRADE_SUCCESS", "total_amount": "9.90", "trade_no": "20240101"}

    def api_alipay_trade_refund(self, **kwargs):
        self.calls.append(("refund", kwargs))
        return {"code": "10000", "trade_no": "20240101"}


def _alipay_callback_body(**overrides) -> bytes:
    fields = {
        "out_trade_no": "ord_test",
        "trade_no": "20240101",
        "trade_status": "TRADE_SUCCESS",
        "total_amount": "9.90",
        "app_id": "2021000000000000",
        "notify_id": "notify-1",
        "sign": "signature",
        "sign_type": "RSA2",
    }
    fields.update(overrides)
    return urlencode(fields).encode()


def test_alipay_checkout_redirects_with_decimal_amount():
    client = FakeAlipayClient()
    provider = AlipayProvider(alipay_settings(), client=client)
    result = provider.create_checkout(_checkout_request())
    assert result.kind == "redirect"
    assert result.payload["url"].startswith("https://openapi-sandbox.dl.alipaydev.com/gateway.do?")
    method, params = client.calls[0]
    assert method == "page_pay"
    assert params["out_trade_no"] == "ord_test"
    assert params["total_amount"] == "9.90"
    assert params["notify_url"] == alipay_settings().notify_url


def test_alipay_callback_is_normalised_to_cents():
    client = FakeAlipayClient()
    provider = AlipayProvider(alipay_settings(), client=client)
    event = provider.verify_callback(_alipay_callback_body(), {})
    assert event.status == "paid"
    assert event.amount_cents == 990
    assert event.currency == "CNY"
    assert event.order_id == "ord_test"
    assert event.provider_order_id == "20240101"
    assert event.merchant_id == "2021000000000000"
    assert event.event_id == "notify-1"


def test_alipay_rejects_bad_signature():
    provider = AlipayProvider(alipay_settings(), client=FakeAlipayClient(verify_result=False))
    with pytest.raises(CallbackVerificationError):
        provider.verify_callback(_alipay_callback_body(), {})


def test_alipay_rejects_unsigned_notification():
    provider = AlipayProvider(alipay_settings(), client=FakeAlipayClient())
    with pytest.raises(CallbackVerificationError):
        provider.verify_callback(_alipay_callback_body(sign=""), {})


def test_alipay_rejects_unknown_trade_status():
    provider = AlipayProvider(alipay_settings(), client=FakeAlipayClient())
    with pytest.raises(CallbackVerificationError):
        provider.verify_callback(_alipay_callback_body(trade_status="WAIT_BUYER_PAY"), {})


def test_alipay_query_and_refund_use_client():
    client = FakeAlipayClient()
    provider = AlipayProvider(alipay_settings(), client=client)
    query = provider.query_order("ord_test")
    assert query.status == "paid"
    assert query.amount_cents == 990

    refund = provider.refund("ord_test", "20240101", 990, reason="duplicate")
    assert refund.accepted is True
    assert refund.refund_id == "20240101"
    assert any(call[0] == "refund" for call in client.calls)


def test_alipay_without_sdk_raises_not_configured():
    if importlib.util.find_spec("alipay") is not None:  # pragma: no cover
        pytest.skip("alipay SDK installed; adapter would hit the network")
    provider = AlipayProvider(alipay_settings())
    with pytest.raises(ProviderNotConfigured):
        provider.create_checkout(_checkout_request())


# ---------------------------------------------------------------------------
# WeChat adapter (fake client, no network)
# ---------------------------------------------------------------------------


class FakeWechatClient:
    def __init__(self, *, reject_callback: bool = False) -> None:
        self.reject_callback = reject_callback
        self.calls: list[tuple] = []

    def call(self, method, path, data=None):
        self.calls.append((method, path, data))
        if path == NATIVE_PATH:
            return 200, json.dumps({"code_url": "weixin://wxpay/bizpayurl?pr=abc"})
        if path.startswith("/v3/pay/transactions/out-trade-no/"):
            return 200, json.dumps(
                {"trade_state": "SUCCESS", "amount": {"total": 990}, "transaction_id": "wx-1"}
            )
        return 200, json.dumps({"refund_id": "wx-refund-1", "status": "PROCESSING"})

    def callback(self, headers, body):
        if self.reject_callback or headers.get("Wechatpay-Signature") != "ok":
            raise ValueError("signature verification failed")
        return json.loads(body)


class WechatSettingsStub:
    mchid = "mch-0001"
    appid = "wx-app"
    cert_serial_no = "serial"
    private_key = "key"
    api_v3_key = "v3key"
    notify_url = "https://pay.invalid/v1/payments/callbacks/wechat"


def _wechat_provider(client: FakeWechatClient) -> WechatProvider:
    return WechatProvider(WechatSettingsStub(), client=client)


def test_wechat_checkout_returns_code_url():
    client = FakeWechatClient()
    provider = _wechat_provider(client)
    result = provider.create_checkout(_checkout_request())
    assert result.kind == "redirect"
    assert result.payload["code_url"].startswith("weixin://")
    body = json.loads(client.calls[0][2])
    assert body["amount"]["total"] == 990
    assert body["out_trade_no"] == "ord_test"


def test_wechat_callback_is_verified_and_normalised():
    client = FakeWechatClient()
    provider = _wechat_provider(client)
    body = json.dumps(
        {
            "out_trade_no": "ord_test",
            "transaction_id": "wx-1",
            "trade_state": "SUCCESS",
            "amount": {"total": 990, "currency": "CNY"},
            "mchid": "mch-0001",
        }
    ).encode()
    event = provider.verify_callback(body, {"Wechatpay-Signature": "ok"})
    assert event.status == "paid"
    assert event.amount_cents == 990
    assert event.order_id == "ord_test"
    assert event.merchant_id == "mch-0001"
    assert event.event_id == "wx-1"


def test_wechat_rejects_bad_signature():
    provider = _wechat_provider(FakeWechatClient(reject_callback=True))
    with pytest.raises(CallbackVerificationError):
        provider.verify_callback(b"{}", {"Wechatpay-Signature": "nope"})


def test_wechat_query_and_refund():
    client = FakeWechatClient()
    provider = _wechat_provider(client)
    query = provider.query_order("ord_test")
    assert query.status == "paid"
    assert query.amount_cents == 990

    refund = provider.refund("ord_test", "wx-1", 990)
    assert refund.accepted is True
    assert refund.refund_id == "wx-refund-1"