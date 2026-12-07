"""Shared fixtures. Run with: python -m pytest services/payment-sandbox -q"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

SERVICE_ROOT = Path(__file__).resolve().parents[1]
if str(SERVICE_ROOT) not in sys.path:
    sys.path.insert(0, str(SERVICE_ROOT))

from fastapi.testclient import TestClient  # noqa: E402

from payment_sandbox.api.app import create_app  # noqa: E402
from payment_sandbox.api.deps import Services  # noqa: E402
from payment_sandbox.config import AlipaySettings, Settings  # noqa: E402
from payment_sandbox.schemas import RechargePackage  # noqa: E402
from payment_sandbox.utils import now_ts  # noqa: E402

SANDBOX_TOKEN = "test-sandbox-token-0123456789abcdef"
JWT_SECRET = "jwt-test-secret-0123456789abcdef0123456789"

PACKAGES = (
    RechargePackage(
        id="starter",
        name="Starter",
        amount_cents=990,
        usage_credits=100,
        project_credits=2,
        plan="trial",
        plan_days=30,
    ),
    RechargePackage(
        id="standard",
        name="Standard",
        amount_cents=4900,
        usage_credits=600,
        project_credits=10,
    ),
)


def make_settings(tmp_path: Path, **overrides) -> Settings:
    values = {
        "env": "sandbox",
        "database_path": str(tmp_path / "payment.db"),
        "auth_mode": "mock",
        "sandbox_api_token": SANDBOX_TOKEN,
        "default_mock_user": "sandbox-user",
        "session_secret": "s" * 48,
        "ticket_ttl_seconds": 300,
        "session_ttl_seconds": 3600,
        "cookie_secure": False,
        "payment_provider": "mock",
        "provider_secret": "p" * 48,
        "order_ttl_seconds": 1800,
        "packages": PACKAGES,
    }
    values.update(overrides)
    settings = Settings(**values)
    settings.validate()
    return settings


def alipay_settings() -> AlipaySettings:
    return AlipaySettings(
        app_id="2021000000000000",
        app_private_key="stub-private-key",
        alipay_public_key="stub-public-key",
        notify_url="https://pay.invalid/v1/payments/callbacks/alipay",
        return_url="https://pay.invalid/recharge/result",
        gateway="https://openapi-sandbox.dl.alipaydev.com/gateway.do",
    )


def auth_headers(user: str = "alice") -> dict[str, str]:
    return {"Authorization": f"Bearer {SANDBOX_TOKEN}", "X-Mock-User": user}


def bearer(user: str) -> dict[str, str]:
    return auth_headers(user)


def execute(svc: Services, sql: str, params: tuple = ()) -> None:
    with svc.db.transaction() as conn:
        conn.execute(sql, params)


def set_wallet(svc: Services, user: str, *, usage: int = 0, project: int = 0) -> None:
    now = now_ts()
    with svc.db.transaction() as conn:
        conn.execute(
            "INSERT INTO wallets (user_id, usage_credits, project_credits, version, created_at,"
            " updated_at) VALUES (?, ?, ?, 0, ?, ?)"
            " ON CONFLICT(user_id) DO UPDATE SET usage_credits = excluded.usage_credits,"
            " project_credits = excluded.project_credits",
            (user, usage, project, now, now),
        )


@pytest.fixture
def settings(tmp_path: Path) -> Settings:
    return make_settings(tmp_path)


@pytest.fixture
def app(settings: Settings):
    return create_app(settings)


@pytest.fixture
def client(app):
    with TestClient(app) as test_client:
        yield test_client


@pytest.fixture
def svc(app) -> Services:
    return app.state.services


@pytest.fixture
def headers() -> dict[str, str]:
    return auth_headers()


@pytest.fixture
def session(client, headers) -> tuple[str, dict[str, str]]:
    """Open a cookie session and return (csrf_token, headers)."""
    ticket_response = client.post("/v1/auth/ticket", headers=headers)
    assert ticket_response.status_code == 200, ticket_response.text
    exchange = client.post(
        "/v1/auth/exchange", json={"ticket": ticket_response.json()["ticket"]}
    )
    assert exchange.status_code == 200, exchange.text
    return exchange.json()["csrf_token"], {"X-CSRF-Token": exchange.json()["csrf_token"]}