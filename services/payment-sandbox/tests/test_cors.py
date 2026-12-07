"""CORS: 充值网页跨域直连 API 的白名单、凭证与预检行为。"""

from __future__ import annotations

from fastapi.testclient import TestClient

from payment_sandbox.api.app import create_app
from payment_sandbox.config import Settings

from .conftest import JWT_SECRET, alipay_settings, make_settings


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


def test_default_origins_cover_local_site_and_production_domain(tmp_path):
    settings = make_settings(tmp_path)
    assert "http://127.0.0.1:8787" in settings.cors_allowed_origins
    assert "http://localhost:8787" in settings.cors_allowed_origins
    assert "https://pay.qidiai.ltd" in settings.cors_allowed_origins


def test_preflight_allows_whitelisted_origin_with_credentials(client):
    response = client.options(
        "/v1/recharge/orders",
        headers={
            "Origin": "http://127.0.0.1:8787",
            "Access-Control-Request-Method": "POST",
            "Access-Control-Request-Headers": "content-type,x-csrf-token",
        },
    )
    assert response.status_code == 200, response.text
    assert response.headers["access-control-allow-origin"] == "http://127.0.0.1:8787"
    assert response.headers["access-control-allow-credentials"] == "true"
    allowed_methods = response.headers["access-control-allow-methods"]
    assert "POST" in allowed_methods
    allowed_headers = response.headers["access-control-allow-headers"].lower()
    assert "content-type" in allowed_headers
    assert "x-csrf-token" in allowed_headers


def test_simple_request_echoes_origin_only_when_allowed(client):
    allowed = client.get("/v1/health", headers={"Origin": "https://pay.qidiai.ltd"})
    assert allowed.status_code == 200
    assert allowed.headers["access-control-allow-origin"] == "https://pay.qidiai.ltd"
    assert allowed.headers["access-control-allow-credentials"] == "true"

    denied = client.get("/v1/health", headers={"Origin": "https://evil.example"})
    assert denied.status_code == 200
    assert "access-control-allow-origin" not in denied.headers


def test_preflight_rejects_unknown_origin(client):
    response = client.options(
        "/v1/recharge/orders",
        headers={
            "Origin": "https://evil.example",
            "Access-Control-Request-Method": "POST",
        },
    )
    assert response.status_code == 400
    assert "access-control-allow-origin" not in response.headers


def test_production_filters_plain_http_origins(tmp_path):
    settings = _production_settings(tmp_path)
    # 生产只保留 https 源，即使默认列表里有本地 http 回环地址。
    assert settings.cors_allowed_origins == ("https://pay.qidiai.ltd",)

    with TestClient(create_app(settings)) as client:
        secure = client.get("/v1/health", headers={"Origin": "https://pay.qidiai.ltd"})
        assert secure.headers["access-control-allow-origin"] == "https://pay.qidiai.ltd"

        insecure = client.get("/v1/health", headers={"Origin": "http://127.0.0.1:8787"})
        assert "access-control-allow-origin" not in insecure.headers