"""Environment-driven configuration: catalogue loading and safety validation."""

from __future__ import annotations

import json

import pytest

from payment_sandbox.config import Settings, load_env_file
from payment_sandbox.errors import ConfigError

ENV_KEYS = (
    "PAYMENT_ENV",
    "DATABASE_PATH",
    "HOST",
    "PORT",
    "SANDBOX_API_TOKEN",
    "AUTH_MODE",
    "DEFAULT_MOCK_USER",
    "SESSION_SECRET",
    "SESSION_TTL_SECONDS",
    "TICKET_TTL_SECONDS",
    "COOKIE_NAME",
    "COOKIE_SECURE",
    "ALLOWED_ORIGINS",
    "ORDER_TTL_SECONDS",
    "CHECKOUT_RETURN_URL",
    "PACKAGES_JSON",
    "PACKAGES_PATH",
    "PAYMENT_PROVIDER",
    "PROVIDER_SECRET",
    "MOCK_MERCHANT_ID",
    "JWT_SECRET",
    "JWT_PUBLIC_KEY",
    "JWT_JWKS_URL",
    "JWT_ALGORITHMS",
    "JWT_ISSUER",
    "JWT_AUDIENCE",
    "ALIPAY_APP_ID",
    "ALIPAY_APP_PRIVATE_KEY",
    "ALIPAY_PUBLIC_KEY",
    "ALIPAY_NOTIFY_URL",
    "ALIPAY_RETURN_URL",
    "ALIPAY_GATEWAY",
    "ALIPAY_DEBUG",
    "WECHAT_MCHID",
    "WECHAT_APPID",
    "WECHAT_CERT_SERIAL_NO",
    "WECHAT_PRIVATE_KEY",
    "WECHAT_API_V3_KEY",
    "WECHAT_NOTIFY_URL",
)

SANDBOX_TOKEN = "config-test-token-0123456789abcdef"


@pytest.fixture
def clean_env(monkeypatch):
    for key in ENV_KEYS:
        monkeypatch.delenv(key, raising=False)
    return monkeypatch


def test_default_catalogue_is_loaded(clean_env):
    clean_env.setenv("SANDBOX_API_TOKEN", SANDBOX_TOKEN)
    settings = Settings.from_env()
    assert settings.env == "sandbox"
    assert settings.auth_mode == "mock"
    assert settings.payment_provider == "mock"
    assert settings.cookie_secure is False
    assert settings.mock_endpoints_enabled is True

    packages = settings.pkgs_by_id
    assert "starter" in packages
    starter = packages["starter"]
    assert starter.amount_cents == 990
    assert isinstance(starter.amount_cents, int)
    assert starter.usage_credits == 1000
    assert starter.project_credits == 2
    assert starter.plan == "trial"
    assert starter.plan_days == 30
    assert settings.expected_merchant_id == "mock-merchant"
    # no session secret supplied: sandbox derives one from the token
    assert len(settings.session_secret) >= 32


def test_inline_catalogue_overrides_file(clean_env):
    clean_env.setenv("SANDBOX_API_TOKEN", SANDBOX_TOKEN)
    clean_env.setenv(
        "PACKAGES_JSON",
        json.dumps(
            {
                "currency": "USD",
                "packages": [
                    {
                        "id": "tiny",
                        "name": "Tiny",
                        "amount_cents": 100,
                        "usage_credits": 10,
                        "project_credits": 1,
                        "plan": "trial",
                        "plan_days": 7,
                    }
                ],
            }
        ),
    )
    settings = Settings.from_env()
    assert settings.currency == "USD"
    assert [pkg.id for pkg in settings.packages] == ["tiny"]
    assert settings.pkgs_by_id["tiny"].amount_cents == 100


def test_float_prices_are_rejected(clean_env):
    clean_env.setenv("SANDBOX_API_TOKEN", SANDBOX_TOKEN)
    clean_env.setenv(
        "PACKAGES_JSON",
        json.dumps(
            {
                "packages": [
                    {"id": "bad", "name": "Bad", "amount_cents": "9.90", "usage_credits": 1}
                ]
            }
        ),
    )
    with pytest.raises(ConfigError):
        Settings.from_env()


def test_mock_mode_requires_sandbox_token(clean_env):
    clean_env.setenv("PAYMENT_ENV", "sandbox")
    with pytest.raises(ConfigError):
        Settings.from_env()


def test_ticket_ttl_is_bounded(clean_env):
    clean_env.setenv("SANDBOX_API_TOKEN", SANDBOX_TOKEN)
    clean_env.setenv("TICKET_TTL_SECONDS", "3600")
    with pytest.raises(ConfigError):
        Settings.from_env()


def test_production_requires_explicit_secret(clean_env):
    clean_env.setenv("PAYMENT_ENV", "production")
    clean_env.setenv("AUTH_MODE", "jwt")
    clean_env.setenv("JWT_SECRET", "j" * 40)
    with pytest.raises(ConfigError):
        Settings.from_env()


def test_production_refuses_mock_provider(clean_env):
    clean_env.setenv("PAYMENT_ENV", "production")
    clean_env.setenv("AUTH_MODE", "jwt")
    clean_env.setenv("JWT_SECRET", "j" * 40)
    clean_env.setenv("SESSION_SECRET", "s" * 40)
    with pytest.raises(ConfigError):
        Settings.from_env()


def test_broken_catalogue_path_is_reported(clean_env, tmp_path):
    clean_env.setenv("SANDBOX_API_TOKEN", SANDBOX_TOKEN)
    bad = tmp_path / "packages.json"
    bad.write_text("{not json", encoding="utf-8")
    clean_env.setenv("PACKAGES_PATH", str(bad))
    with pytest.raises(ConfigError):
        Settings.from_env()


def test_env_file_does_not_override_process_env(clean_env, tmp_path):
    env_file = tmp_path / ".env"
    env_file.write_text(
        "# comment\n"
        'PAYMENT_ENV="sandbox"\n'
        "SANDBOX_API_TOKEN=from-file\n"
        "MALFORMED LINE\n",
        encoding="utf-8",
    )
    clean_env.setenv("SANDBOX_API_TOKEN", "from-process")
    load_env_file(env_file)
    import os

    assert os.environ["SANDBOX_API_TOKEN"] == "from-process"
    assert os.environ["PAYMENT_ENV"] == "sandbox"