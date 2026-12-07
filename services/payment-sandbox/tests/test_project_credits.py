"""Project credit reservations: atomic debit, idempotent transitions, no negatives."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor

from payment_sandbox.errors import ConflictError, InsufficientCreditsError

from .conftest import auth_headers, set_wallet


def _fund_project_credits(client, headers) -> None:
    """Pay the starter package so the wallet holds 100 usage / 2 project credits."""
    order = client.post(
        "/v1/recharge/orders", headers=headers, json={"package_id": "starter"}
    ).json()["order"]
    paid = client.post(
        "/v1/payments/mock/confirm", headers=headers, json={"order_id": order["id"]}
    )
    assert paid.status_code == 200, paid.text
    assert paid.json()["wallet"]["project_credits"] == 2


def test_reserve_requires_credits(client, headers):
    response = client.post(
        "/v1/project-credits/reserve", headers=headers, json={"request_key": "proj-key-1"}
    )
    assert response.status_code == 409
    assert response.json()["error"]["code"] == "insufficient_project_credits"


def test_reserve_debits_and_confirm_is_idempotent(client, headers):
    _fund_project_credits(client, headers)
    reserve = client.post(
        "/v1/project-credits/reserve", headers=headers, json={"request_key": "proj-key-a"}
    )
    assert reserve.status_code == 201, reserve.text
    body = reserve.json()
    reservation_id = body["reservation"]["id"]
    assert body["reservation"]["status"] == "reserved"
    assert body["wallet"]["project_credits"] == 1

    confirm = client.post(f"/v1/project-credits/{reservation_id}/confirm", headers=headers)
    assert confirm.status_code == 200
    assert confirm.json()["status"] == "confirmed"

    replay = client.post(f"/v1/project-credits/{reservation_id}/confirm", headers=headers)
    assert replay.status_code == 200
    assert replay.json()["status"] == "confirmed"

    wallet = client.get("/v1/wallet", headers=headers).json()
    assert wallet["project_credits"] == 1


def test_reserve_is_idempotent_per_request_key(client, headers, svc):
    _fund_project_credits(client, headers)
    first = client.post(
        "/v1/project-credits/reserve", headers=headers, json={"request_key": "proj-key-b"}
    )
    second = client.post(
        "/v1/project-credits/reserve", headers=headers, json={"request_key": "proj-key-b"}
    )
    assert first.status_code == 201
    assert second.status_code == 200
    assert second.json()["created"] is False
    assert first.json()["reservation"]["id"] == second.json()["reservation"]["id"]

    wallet = client.get("/v1/wallet", headers=headers).json()
    assert wallet["project_credits"] == 1
    ledger = svc.db.fetch_all("SELECT * FROM credit_transactions WHERE kind LIKE 'reservation%'")
    assert len(ledger) == 1


def test_release_refunds_and_is_idempotent(client, headers):
    _fund_project_credits(client, headers)
    reservation_id = client.post(
        "/v1/project-credits/reserve", headers=headers, json={"request_key": "proj-key-c"}
    ).json()["reservation"]["id"]

    release = client.post(f"/v1/project-credits/{reservation_id}/release", headers=headers)
    assert release.status_code == 200
    assert release.json()["status"] == "released"
    wallet = client.get("/v1/wallet", headers=headers).json()
    assert wallet["project_credits"] == 2

    replay = client.post(f"/v1/project-credits/{reservation_id}/release", headers=headers)
    assert replay.status_code == 200
    assert replay.json()["status"] == "released"
    wallet = client.get("/v1/wallet", headers=headers).json()
    assert wallet["project_credits"] == 2  # never refunded twice


def test_confirmed_reservation_cannot_be_released(client, headers):
    _fund_project_credits(client, headers)
    reservation_id = client.post(
        "/v1/project-credits/reserve", headers=headers, json={"request_key": "proj-key-d"}
    ).json()["reservation"]["id"]
    client.post(f"/v1/project-credits/{reservation_id}/confirm", headers=headers)
    response = client.post(f"/v1/project-credits/{reservation_id}/release", headers=headers)
    assert response.status_code == 409
    wallet = client.get("/v1/wallet", headers=headers).json()
    assert wallet["project_credits"] == 1


def test_reservations_are_scoped_to_the_owner(client, headers):
    _fund_project_credits(client, headers)
    reservation_id = client.post(
        "/v1/project-credits/reserve", headers=headers, json={"request_key": "proj-key-e"}
    ).json()["reservation"]["id"]
    other = client.post(
        f"/v1/project-credits/{reservation_id}/confirm", headers=auth_headers("bob")
    )
    assert other.status_code == 404


def test_concurrent_reserve_never_goes_negative(svc):
    svc.wallet.get_row("racer")
    set_wallet(svc, "racer", usage=0, project=1)

    def attempt(index: int):
        try:
            result = svc.project_credits.reserve("racer", f"race-key-{index:02d}")
            return result.created
        except InsufficientCreditsError:
            return False

    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(attempt, range(8)))

    assert sum(1 for created in results if created) == 1
    row = svc.wallet.get_row("racer")
    assert row["project_credits"] == 0
    reservations = svc.db.fetch_all(
        "SELECT * FROM project_credit_reservations WHERE user_id = ?", ("racer",)
    )
    assert len(reservations) == 1


def test_concurrent_release_only_refunds_once(svc):
    set_wallet(svc, "releaser", project=1)
    reservation = svc.project_credits.reserve("releaser", "release-race-key")

    def attempt(_: int):
        try:
            svc.project_credits.release("releaser", reservation.reservation.id)
            return "released"
        except ConflictError:  # pragma: no cover - release is idempotent
            return "conflict"

    with ThreadPoolExecutor(max_workers=6) as pool:
        list(pool.map(attempt, range(6)))

    row = svc.wallet.get_row("releaser")
    assert row["project_credits"] == 1


def test_reserve_via_session_requires_csrf(client, session):
    csrf, csrf_headers = session
    _fund_project_credits(client, csrf_headers)
    rejected = client.post(
        "/v1/project-credits/reserve", json={"request_key": "proj-key-session"}
    )
    assert rejected.status_code == 403
    accepted = client.post(
        "/v1/project-credits/reserve",
        json={"request_key": "proj-key-session"},
        headers=csrf_headers,
    )
    assert accepted.status_code == 201