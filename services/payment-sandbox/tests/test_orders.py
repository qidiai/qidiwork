"""Recharge catalogue and order lifecycle."""

from __future__ import annotations

from payment_sandbox.utils import now_ts

from .conftest import auth_headers, execute


def _create_order(client, headers, package_id: str = "starter", **extra) -> dict:
    payload = {"package_id": package_id, **extra}
    response = client.post("/v1/recharge/orders", headers=headers, json=payload)
    assert response.status_code == 201, response.text
    return response.json()


def _mock_confirm(client, headers, order_id: str, outcome: str = "success"):
    return client.post(
        "/v1/payments/mock/confirm",
        headers=headers,
        json={"order_id": order_id, "outcome": outcome},
    )


def test_health_reports_sandbox_mode(client):
    body = client.get("/v1/health").json()
    assert body == {
        "status": "ok",
        "env": "sandbox",
        "provider": "mock",
        "mock_endpoints": True,
    }


def test_packages_are_price_in_integer_cents(client):
    response = client.get("/v1/recharge/packages")
    assert response.status_code == 200
    body = response.json()
    assert body["currency"] == "CNY"
    by_id = {item["id"]: item for item in body["items"]}
    assert set(by_id) == {"starter", "standard"}
    for item in body["items"]:
        assert isinstance(item["amount_cents"], int)
        assert isinstance(item["usage_credits"], int)
        assert isinstance(item["project_credits"], int)
    assert by_id["starter"]["amount_cents"] == 990
    assert by_id["starter"]["plan"] == "trial"
    assert by_id["starter"]["plan_days"] == 30


def test_create_order_returns_mock_checkout(client, headers):
    body = _create_order(client, headers)
    order = body["order"]
    assert body["created"] is True
    assert order["status"] == "pending"
    assert order["amount_cents"] == 990
    assert order["currency"] == "CNY"
    assert order["provider"] == "mock"
    assert order["checkout"]["kind"] == "mock"
    assert order["checkout"]["payload"]["token"]
    # no credits before payment
    wallet = client.get("/v1/wallet", headers=headers).json()
    assert wallet["usage_credits"] == 0
    assert wallet["project_credits"] == 0


def test_unknown_package_is_404(client, headers):
    response = client.post(
        "/v1/recharge/orders", headers=headers, json={"package_id": "does-not-exist"}
    )
    assert response.status_code == 404


def test_order_creation_is_idempotent(client, headers):
    key = "idem-key-0001"
    first = client.post(
        "/v1/recharge/orders",
        headers={**headers, "Idempotency-Key": key},
        json={"package_id": "starter"},
    )
    assert first.status_code == 201
    second = client.post(
        "/v1/recharge/orders",
        headers={**headers, "Idempotency-Key": key},
        json={"package_id": "starter"},
    )
    assert second.status_code == 200
    assert second.json()["created"] is False
    assert second.json()["order"]["id"] == first.json()["order"]["id"]

    orders = client.get("/v1/recharge/orders", headers=headers).json()
    assert len(orders["items"]) == 1


def test_list_and_fetch_order(client, headers):
    created = _create_order(client, headers)["order"]
    fetched = client.get(f"/v1/recharge/orders/{created['id']}", headers=headers)
    assert fetched.status_code == 200
    assert fetched.json()["id"] == created["id"]

    listing = client.get("/v1/recharge/orders?limit=10", headers=headers).json()
    assert [item["id"] for item in listing["items"]] == [created["id"]]
    assert listing["has_more"] is False


def test_orders_are_scoped_to_the_owner(client):
    created = _create_order(client, auth_headers("alice"))["order"]
    response = client.get(
        f"/v1/recharge/orders/{created['id']}", headers=auth_headers("bob")
    )
    assert response.status_code == 404


def test_cancel_order_is_idempotent(client, headers):
    order_id = _create_order(client, headers)["order"]["id"]
    first = client.post(f"/v1/recharge/orders/{order_id}/cancel", headers=headers)
    assert first.status_code == 200
    assert first.json()["status"] == "cancelled"
    second = client.post(f"/v1/recharge/orders/{order_id}/cancel", headers=headers)
    assert second.status_code == 200
    assert second.json()["status"] == "cancelled"


def test_cancelled_order_cannot_be_paid(client, headers):
    order_id = _create_order(client, headers)["order"]["id"]
    client.post(f"/v1/recharge/orders/{order_id}/cancel", headers=headers)

    confirm = _mock_confirm(client, headers, order_id)
    assert confirm.status_code == 200
    assert confirm.json()["order_status"] == "cancelled"
    assert confirm.json()["outcome"] == "order_not_payable"

    wallet = client.get("/v1/wallet", headers=headers).json()
    assert wallet["usage_credits"] == 0
    assert wallet["project_credits"] == 0


def test_paid_order_cannot_be_cancelled(client, headers):
    order_id = _create_order(client, headers)["order"]["id"]
    assert _mock_confirm(client, headers, order_id).json()["order_status"] == "paid"
    response = client.post(f"/v1/recharge/orders/{order_id}/cancel", headers=headers)
    assert response.status_code == 409


def test_expired_order_is_not_payable(client, headers, svc):
    order_id = _create_order(client, headers)["order"]["id"]
    execute(svc, "UPDATE recharge_orders SET expires_at = ? WHERE id = ?", (now_ts() - 5, order_id))

    confirm = _mock_confirm(client, headers, order_id)
    assert confirm.status_code == 200
    assert confirm.json()["order_status"] == "expired"
    assert confirm.json()["outcome"] == "order_not_payable"

    wallet = client.get("/v1/wallet", headers=headers).json()
    assert wallet["usage_credits"] == 0

    fetched = client.get(f"/v1/recharge/orders/{order_id}", headers=headers).json()
    assert fetched["status"] == "expired"