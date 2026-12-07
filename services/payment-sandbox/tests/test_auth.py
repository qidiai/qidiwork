"""Bootstrap auth: tickets, sessions, CSRF/Origin, production JWT mode."""

from __future__ import annotations

import hashlib
from concurrent.futures import ThreadPoolExecutor

import jwt as pyjwt
import pytest
from fastapi.testclient import TestClient

from payment_sandbox.api.app import create_app
from payment_sandbox.config import Settings
from payment_sandbox.errors import ConfigError
from payment_sandbox.utils import now_ts

from .conftest import (
    JWT_SECRET,
    SANDBOX_TOKEN,
    alipay_settings,
    auth_headers,
    execute,
    make_settings,
)


def _issue_ticket(client, headers) -> str:
    response = client.post("/v1/auth/ticket", headers=headers)
    assert response.status_code == 200, response.text
    body = response.json()
    assert body["expires_in"] > 0
    return body["ticket"]


def test_missing_credentials_are_rejected(client):
    assert client.get("/v1/wallet").status_code == 401


def test_invalid_sandbox_token_is_rejected(client):
    response = client.get("/v1/wallet", headers={"Authorization": "Bearer nope"})
    assert response.status_code == 401


def test_ticket_is_single_use(client, headers):
    ticket = _issue_ticket(client, headers)
    first = client.post("/v1/auth/exchange", json={"ticket": ticket})
    assert first.status_code == 200
    replay = client.post("/v1/auth/exchange", json={"ticket": ticket})
    assert replay.status_code == 401


def test_ticket_expiry_is_enforced(client, headers, svc):
    ticket = _issue_ticket(client, headers)
    execute(svc, "UPDATE auth_tickets SET expires_at = ?", (now_ts() - 1,))
    response = client.post("/v1/auth/exchange", json={"ticket": ticket})
    assert response.status_code == 401


def test_ticket_is_stored_only_as_hash(client, headers, svc):
    ticket = _issue_ticket(client, headers)
    rows = svc.db.fetch_all("SELECT ticket_hash FROM auth_tickets")
    assert rows, "ticket row should exist"
    assert all(SANDBOX_TOKEN not in row["ticket_hash"] for row in rows)
    assert ticket not in {row["ticket_hash"] for row in rows}
    assert hashlib.sha256(ticket.encode()).hexdigest() in {
        row["ticket_hash"] for row in rows
    }


def test_session_cookie_is_httponly_lax(client, headers):
    ticket = _issue_ticket(client, headers)
    response = client.post("/v1/auth/exchange", json={"ticket": ticket})
    cookie = response.headers["set-cookie"].lower()
    assert cookie.startswith("qsid=")
    assert "httponly" in cookie
    assert "samesite=lax" in cookie
    assert "path=/" in cookie
    # sandbox serves plain http locally, so Secure must be absent here
    assert "secure" not in cookie


def test_session_cookie_authenticates(client, headers, session):
    response = client.get("/v1/wallet")
    assert response.status_code == 200, response.text
    assert response.json()["user_id"] == "alice"


def test_session_mutation_requires_csrf(client, session):
    csrf, _ = session
    rejected = client.post("/v1/recharge/orders", json={"package_id": "starter"})
    assert rejected.status_code == 403
    assert rejected.json()["error"]["code"] == "forbidden"

    accepted = client.post(
        "/v1/recharge/orders",
        json={"package_id": "starter"},
        headers={"X-CSRF-Token": csrf},
    )
    assert accepted.status_code == 201, accepted.text


def test_disallowed_origin_is_rejected(client, session):
    csrf, _ = session
    rejected = client.post(
        "/v1/recharge/orders",
        json={"package_id": "starter"},
        headers={"X-CSRF-Token": csrf, "Origin": "https://evil.example"},
    )
    assert rejected.status_code == 403

    allowed = client.post(
        "/v1/recharge/orders",
        json={"package_id": "starter"},
        headers={"X-CSRF-Token": csrf, "Origin": "http://localhost:5173"},
    )
    assert allowed.status_code == 201


def test_ticket_cannot_be_redeemed_twice_concurrently(svc):
    ticket, _ = svc.auth.issue_ticket("alice")

    def redeem(_: int) -> bool:
        try:
            svc.auth.redeem_ticket(ticket)
            return True
        except Exception:
            return False

    with ThreadPoolExecutor(max_workers=6) as pool:
        results = list(pool.map(redeem, range(6)))

    assert sum(1 for ok in results if ok) == 1


def test_logout_revokes_session(client, headers, svc, session):
    csrf, csrf_headers = session
    assert client.get("/v1/wallet").status_code == 200

    response = client.post("/v1/auth/logout", headers=csrf_headers)
    assert response.status_code == 204

    assert client.get("/v1/wallet").status_code == 401
    revoked = svc.db.fetch_all("SELECT revoked_at FROM sessions")
    assert revoked and all(row["revoked_at"] is not None for row in revoked)


def test_logout_requires_csrf(client, session):
    assert client.post("/v1/auth/logout").status_code == 403


def test_mock_user_header_selects_identity(client):
    response = client.get("/v1/wallet", headers=auth_headers("bob"))
    assert response.status_code == 200
    assert response.json()["user_id"] == "bob"


# ---------------------------------------------------------------------------
# production mode
# ---------------------------------------------------------------------------


def _production_settings(tmp_path) -> Settings:
    return make_settings(
        tmp_path,
        env="production",
        auth_mode="jwt",
        sandbox_api_token="",
        session_secret="z" * 48,
        cookie_secure=True,
        jwt_secret=JWT_SECRET,
        jwt_algorithms=("HS256",),
        payment_provider="alipay",
        alipay=alipay_settings(),
    )


def _jwt(sub: str = "bob", *, ttl: int = 300, secret: str = JWT_SECRET) -> str:
    return pyjwt.encode({"sub": sub, "exp": now_ts() + ttl}, secret, algorithm="HS256")


def test_mock_auth_is_refused_in_production(tmp_path):
    with pytest.raises(ConfigError):
        make_settings(
            tmp_path,
            env="production",
            auth_mode="mock",
            cookie_secure=True,
            session_secret="z" * 48,
            payment_provider="alipay",
            alipay=alipay_settings(),
        )


def test_insecure_cookie_is_refused_in_production(tmp_path):
    with pytest.raises(ConfigError):
        make_settings(
            tmp_path,
            env="production",
            auth_mode="jwt",
            sandbox_api_token="",
            session_secret="z" * 48,
            cookie_secure=False,
            jwt_secret=JWT_SECRET,
            jwt_algorithms=("HS256",),
            payment_provider="alipay",
            alipay=alipay_settings(),
        )


def test_production_jwt_authentication(tmp_path):
    settings = _production_settings(tmp_path)
    with TestClient(create_app(settings)) as client:
        ok = client.get("/v1/wallet", headers={"Authorization": f"Bearer {_jwt()}"})
        assert ok.status_code == 200, ok.text
        assert ok.json()["user_id"] == "bob"

        expired = client.get(
            "/v1/wallet", headers={"Authorization": f"Bearer {_jwt(ttl=-10)}"}
        )
        assert expired.status_code == 401

        forged = client.get(
            "/v1/wallet",
            headers={"Authorization": f"Bearer {_jwt(secret='wrong-secret-that-is-long-enough-32b')}"},
        )
        assert forged.status_code == 401


def test_mock_confirm_is_disabled_outside_sandbox(tmp_path):
    settings = _production_settings(tmp_path)
    with TestClient(create_app(settings)) as client:
        response = client.post(
            "/v1/payments/mock/confirm",
            json={"order_id": "ord_missing", "outcome": "success"},
            headers={"Authorization": f"Bearer {_jwt()}"},
        )
        assert response.status_code == 404


def test_production_session_cookie_is_secure(tmp_path):
    settings = _production_settings(tmp_path)
    with TestClient(create_app(settings)) as client:
        headers = {"Authorization": f"Bearer {_jwt()}"}
        ticket = client.post("/v1/auth/ticket", headers=headers).json()["ticket"]
        exchange = client.post("/v1/auth/exchange", json={"ticket": ticket})
        assert exchange.status_code == 200
        assert "secure" in exchange.headers["set-cookie"].lower()