"""Crediting rules: exactly once, amount/currency/merchant matching, retries."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor

from payment_sandbox.providers.base import CallbackEvent

from .conftest import auth_headers


def _create_order(client, headers, package_id: str = "starter") -> dict:
    response = client.post(
        "/v1/recharge/orders", headers=headers, json={"package_id": package_id}
    )
    assert response.status_code == 201, response.text
    return response.json()["order"]


def _confirm(client, headers, order_id: str, outcome: str = "success"):
    return client.post(
        "/v1/payments/mock/confirm",
        headers=headers,
        json={"order_id": order_id, "outcome": outcome},
    )


def _wallet(client, headers) -> dict:
    return client.get("/v1/wallet", headers=headers).json()


def test_successful_payment_credits_wallet_once(client, headers, svc):
    order = _create_order(client, headers)
    response = _confirm(client, headers, order["id"])
    assert response.status_code == 200, response.text
    body = response.json()
    assert body["outcome"] == "credited"
    assert body["order_status"] == "paid"
    assert body["usage_credits"] == 100
    assert body["project_credits"] == 2
    assert body["wallet"]["usage_credits"] == 100
    assert body["wallet"]["project_credits"] == 2

    ledger = svc.db.fetch_all(
        "SELECT * FROM credit_transactions WHERE order_id = ?", (order["id"],)
    )
    assert len(ledger) == 1
    assert ledger[0]["kind"] == "recharge"
    assert ledger[0]["usage_delta"] == 100
    assert ledger[0]["project_delta"] == 2
    assert ledger[0]["balance_usage"] == 100


def test_repeated_callback_does_not_double_credit(client, headers, svc):
    order = _create_order(client, headers)
    first = _confirm(client, headers, order["id"])
    assert first.json()["duplicate"] is False

    second = _confirm(client, headers, order["id"])
    assert second.status_code == 200
    assert second.json()["duplicate"] is True
    assert second.json()["outcome"] == "duplicate"

    wallet = _wallet(client, headers)
    assert wallet["usage_credits"] == 100
    assert wallet["project_credits"] == 2
    ledger = svc.db.fetch_all(
        "SELECT * FROM credit_transactions WHERE order_id = ?", (order["id"],)
    )
    assert len(ledger) == 1
    events = svc.db.fetch_all("SELECT * FROM payment_events WHERE order_id = ?", (order["id"],))
    assert len(events) == 1


def test_failed_payment_grants_nothing(client, headers):
    order = _create_order(client, headers)
    response = _confirm(client, headers, order["id"], outcome="fail")
    assert response.status_code == 200
    assert response.json()["order_status"] == "failed"
    assert response.json()["outcome"] == "order_failed"
    assert _wallet(client, headers)["usage_credits"] == 0

    # a later "success" for the same order must not resurrect it
    late = _confirm(client, headers, order["id"])
    assert late.json()["order_status"] == "failed"
    assert _wallet(client, headers)["usage_credits"] == 0


def test_expire_outcome_expires_order(client, headers):
    order = _create_order(client, headers)
    response = _confirm(client, headers, order["id"], outcome="expire")
    assert response.status_code == 200
    assert response.json()["order_status"] == "expired"
    assert _wallet(client, headers)["usage_credits"] == 0


def test_amount_mismatch_is_rejected(client, headers, svc):
    order = _create_order(client, headers)
    event = CallbackEvent(
        provider="mock",
        event_id="evt-amount-mismatch",
        order_id=order["id"],
        status="paid",
        amount_cents=order["amount_cents"] - 1,
        currency="CNY",
        merchant_id="mock-merchant",
    )
    outcome = svc.callbacks.apply(event)
    assert outcome.outcome == "amount_mismatch"

    wallet = _wallet(client, headers)
    assert wallet["usage_credits"] == 0
    assert wallet["project_credits"] == 0
    fetched = client.get(f"/v1/recharge/orders/{order['id']}", headers=headers).json()
    assert fetched["status"] == "pending"

    record = svc.db.fetch_one(
        "SELECT * FROM payment_events WHERE event_id = ?", ("evt-amount-mismatch",)
    )
    assert record is not None
    assert record["processed"] == 0
    assert record["outcome"] == "amount_mismatch"


def test_currency_mismatch_is_rejected(client, headers, svc):
    order = _create_order(client, headers)
    outcome = svc.callbacks.apply(
        CallbackEvent(
            provider="mock",
            event_id="evt-currency-mismatch",
            order_id=order["id"],
            status="paid",
            amount_cents=order["amount_cents"],
            currency="USD",
            merchant_id="mock-merchant",
        )
    )
    assert outcome.outcome == "currency_mismatch"
    assert _wallet(client, headers)["usage_credits"] == 0


def test_merchant_mismatch_is_rejected(client, headers, svc):
    order = _create_order(client, headers)
    outcome = svc.callbacks.apply(
        CallbackEvent(
            provider="mock",
            event_id="evt-merchant-mismatch",
            order_id=order["id"],
            status="paid",
            amount_cents=order["amount_cents"],
            currency="CNY",
            merchant_id="someone-else",
        )
    )
    assert outcome.outcome == "merchant_mismatch"
    assert _wallet(client, headers)["usage_credits"] == 0


def test_unknown_order_callback_is_ignored(svc):
    outcome = svc.callbacks.apply(
        CallbackEvent(
            provider="mock",
            event_id="evt-unknown-order",
            order_id="ord_does_not_exist",
            status="paid",
            amount_cents=990,
            currency="CNY",
            merchant_id="mock-merchant",
        )
    )
    assert outcome.outcome == "unknown_order"


def test_callback_from_unconfigured_provider_is_404(client):
    response = client.post(
        "/v1/payments/callbacks/alipay",
        content="out_trade_no=ord_1&total_amount=9.90",
        headers={"content-type": "application/x-www-form-urlencoded"},
    )
    assert response.status_code == 404
    assert response.text == "failure"

    wechat = client.post("/v1/payments/callbacks/wechat", json={})
    assert wechat.status_code == 404
    assert wechat.json()["code"] == "FAIL"


def test_concurrent_duplicate_callbacks_credit_once(client, headers, svc):
    order = _create_order(client, headers)
    event = CallbackEvent(
        provider="mock",
        event_id="evt-race-0001",
        order_id=order["id"],
        status="paid",
        amount_cents=order["amount_cents"],
        currency="CNY",
        merchant_id="mock-merchant",
    )

    with ThreadPoolExecutor(max_workers=8) as pool:
        outcomes = list(pool.map(lambda _: svc.callbacks.apply(event).outcome, range(8)))

    assert outcomes.count("credited") == 1
    assert outcomes.count("duplicate") == 7
    wallet = _wallet(client, headers)
    assert wallet["usage_credits"] == 100
    ledger = svc.db.fetch_all(
        "SELECT * FROM credit_transactions WHERE order_id = ?", (order["id"],)
    )
    assert len(ledger) == 1


def test_mock_confirm_requires_order_ownership(client):
    order = _create_order(client, auth_headers("alice"))
    response = _confirm(client, auth_headers("bob"), order["id"])
    assert response.status_code == 404