"""WeChat Pay v3 adapter (official ``wechatpayv3``).

Structure only, mirroring the Alipay adapter: the SDK is imported lazily and
every call is delegated to an injectable client, so the adapter is unit tested
against a fake client with no network access.
"""

from __future__ import annotations

import json
from typing import Any, Mapping

from ..config import WechatSettings
from ..errors import CallbackVerificationError, ProviderError
from .base import (
    CallbackEvent,
    CheckoutRequest,
    CheckoutResult,
    ProviderNotConfigured,
    QueryResult,
    RefundResult,
)

TRADE_STATE_MAP = {
    "SUCCESS": "paid",
    "CLOSED": "failed",
    "REVOKED": "failed",
    "PAYERROR": "failed",
    "REFUND": "refunded",
}
NATIVE_PATH = "/v3/pay/transactions/native"
QUERY_PATH = "/v3/pay/transactions/out-trade-no/{order_id}?mchid={mchid}"
REFUND_PATH = "/v3/refund/domestic/refunds"
HTTP_OK = 200


class WechatProvider:
    name = "wechat"

    def __init__(self, settings: WechatSettings, *, client: Any | None = None) -> None:
        self._settings = settings
        self._client = client

    # -- construction --------------------------------------------------------
    def _gateway(self) -> Any:
        if self._client is None:
            try:
                from wechatpayv3 import WeChatPay, WeChatPayType  # type: ignore[import-not-found]
            except ImportError as exc:  # pragma: no cover - depends on env
                raise ProviderNotConfigured(
                    "wechatpayv3 is not installed; run `pip install \"wechatpayv3>=1.2,<2\"`"
                ) from exc
            self._client = WeChatPay(
                wechatpay_type=WeChatPayType.NATIVE,
                mchid=self._settings.mchid,
                private_key=self._settings.private_key,
                cert_serial_no=self._settings.cert_serial_no,
                apiv3_key=self._settings.api_v3_key,
                appid=self._settings.appid,
                notify_url=self._settings.notify_url,
            )
        return self._client

    @staticmethod
    def _decode(message: Any) -> dict[str, Any]:
        if isinstance(message, dict):
            return message
        if isinstance(message, (bytes, str)):
            try:
                return json.loads(message)
            except json.JSONDecodeError as exc:
                raise ProviderError(f"WeChat returned malformed JSON: {message!r}") from exc
        raise ProviderError(f"WeChat returned an unexpected payload: {type(message)!r}")

    # -- gateway surface -----------------------------------------------------
    def create_checkout(self, request: CheckoutRequest) -> CheckoutResult:
        body = {
            "appid": self._settings.appid,
            "mchid": self._settings.mchid,
            "description": request.subject,
            "out_trade_no": request.order_id,
            "notify_url": self._settings.notify_url,
            "amount": {"total": request.amount_cents, "currency": request.currency},
        }
        try:
            status, message = self._gateway().call("POST", NATIVE_PATH, data=json.dumps(body))
        except ProviderNotConfigured:
            raise
        except Exception as exc:
            raise ProviderError(f"WeChat checkout creation failed: {exc}") from exc
        if status != HTTP_OK:
            raise ProviderError(f"WeChat checkout rejected ({status}): {message!r}")
        response = self._decode(message)
        return CheckoutResult(
            provider=self.name,
            kind="redirect",
            provider_order_id=request.order_id,
            payload={
                "code_url": response.get("code_url"),
                "qr_kind": "wechat_code_url",
                "expires_at": request.expires_at,
            },
        )

    def verify_callback(self, body: bytes, headers: Mapping[str, str]) -> CallbackEvent:
        try:
            resource = self._gateway().callback(dict(headers), body.decode("utf-8"))
        except ProviderNotConfigured:
            raise
        except Exception as exc:
            raise CallbackVerificationError(f"WeChat callback verification failed: {exc}") from exc
        if not isinstance(resource, dict):
            raise CallbackVerificationError("WeChat callback payload is malformed")

        trade_state = str(resource.get("trade_state", ""))
        status = TRADE_STATE_MAP.get(trade_state)
        if status is None:
            raise CallbackVerificationError(f"Unhandled WeChat trade_state: {trade_state!r}")
        amount = resource.get("amount") or {}
        total = amount.get("total")
        if not isinstance(total, int):
            raise CallbackVerificationError("WeChat callback is missing amount.total")
        order_id = resource.get("out_trade_no")
        if not order_id:
            raise CallbackVerificationError("WeChat callback is missing out_trade_no")
        transaction_id = resource.get("transaction_id")
        return CallbackEvent(
            provider=self.name,
            event_id=str(resource.get("event_id") or transaction_id or f"{order_id}:{trade_state}"),
            order_id=str(order_id),
            status=status,
            amount_cents=int(total),
            currency=str(amount.get("currency", "CNY")),
            provider_order_id=transaction_id,
            merchant_id=resource.get("mchid") or self._settings.mchid,
            raw=body.decode("utf-8", errors="replace"),
        )

    def query_order(self, order_id: str, provider_order_id: str | None = None) -> QueryResult:
        path = QUERY_PATH.format(order_id=order_id, mchid=self._settings.mchid)
        try:
            status, message = self._gateway().call("GET", path)
        except Exception as exc:
            raise ProviderError(f"WeChat query failed: {exc}") from exc
        if status != HTTP_OK:
            raise ProviderError(f"WeChat query rejected ({status}): {message!r}")
        response = self._decode(message)
        amount = (response.get("amount") or {}).get("total")
        return QueryResult(
            provider=self.name,
            order_id=order_id,
            status=TRADE_STATE_MAP.get(str(response.get("trade_state", "")), "pending"),
            amount_cents=int(amount) if isinstance(amount, int) else None,
            provider_order_id=response.get("transaction_id", provider_order_id),
        )

    def refund(
        self,
        order_id: str,
        provider_order_id: str | None,
        amount_cents: int,
        reason: str | None = None,
    ) -> RefundResult:
        body = {
            "out_trade_no": order_id,
            "out_refund_no": f"rf_{order_id}",
            "amount": {"refund": amount_cents, "total": amount_cents, "currency": "CNY"},
        }
        if reason:
            body["reason"] = reason
        try:
            status, message = self._gateway().call("POST", REFUND_PATH, data=json.dumps(body))
        except Exception as exc:
            raise ProviderError(f"WeChat refund failed: {exc}") from exc
        response = self._decode(message) if status == HTTP_OK else {}
        return RefundResult(
            provider=self.name,
            order_id=order_id,
            refund_id=str(response.get("refund_id") or f"rf_{order_id}"),
            amount_cents=amount_cents,
            accepted=status == HTTP_OK,
        )