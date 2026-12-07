"""Configuration.

Everything is sourced from environment variables (optionally via a ``.env``
file loaded by the entrypoint). Secrets never have defaults that could be
mistaken for production credentials, and the production mode refuses to start
without explicit key material.
"""

from __future__ import annotations

import hashlib
import json
import os
from dataclasses import dataclass
from pathlib import Path

from .errors import ConfigError
from .schemas import RechargePackage

DEFAULT_PACKAGES_PATH = Path(__file__).with_name("resources") / "packages.json"
MIN_SECRET_LENGTH = 32


def _get(name: str, default: str | None = None) -> str | None:
    value = os.environ.get(name)
    if value is None:
        return default
    value = value.strip()
    return value or default


def _get_int(name: str, default: int) -> int:
    raw = _get(name)
    if raw is None:
        return default
    try:
        return int(raw)
    except ValueError as exc:
        raise ConfigError(f"{name} must be an integer, got {raw!r}") from exc


def _get_bool(name: str, default: bool) -> bool:
    raw = _get(name)
    if raw is None:
        return default
    lowered = raw.lower()
    if lowered in {"1", "true", "yes", "on"}:
        return True
    if lowered in {"0", "false", "no", "off"}:
        return False
    raise ConfigError(f"{name} must be a boolean, got {raw!r}")


def _get_list(name: str, default: tuple[str, ...]) -> tuple[str, ...]:
    raw = _get(name)
    if raw is None:
        return default
    return tuple(item.strip() for item in raw.split(",") if item.strip())


@dataclass(frozen=True)
class AlipaySettings:
    app_id: str
    app_private_key: str
    alipay_public_key: str
    notify_url: str
    return_url: str | None = None
    gateway: str = "https://openapi.alipay.com/gateway.do"
    debug: bool = False


@dataclass(frozen=True)
class WechatSettings:
    mchid: str
    appid: str
    cert_serial_no: str
    private_key: str
    api_v3_key: str
    notify_url: str


@dataclass(frozen=True)
class Settings:
    env: str = "sandbox"
    host: str = "127.0.0.1"
    port: int = 8088
    database_path: str = "var/payment-sandbox.db"

    # identity
    auth_mode: str = "mock"
    sandbox_api_token: str = ""
    default_mock_user: str = "sandbox-user"
    session_secret: str = ""
    session_ttl_seconds: int = 12 * 3600
    ticket_ttl_seconds: int = 300
    cookie_name: str = "qsid"
    cookie_secure: bool = False
    allowed_origins: tuple[str, ...] = (
        "http://localhost:8000",
        "http://127.0.0.1:8000",
        "http://localhost:5173",
        "http://127.0.0.1:5173",
        # 本地充值网页(website/qidi-pay)与生产充值子域:默认允许,
        # 便于同源代理之外直接跨域联调;生产侧只保留 https 源。
        "http://localhost:8787",
        "http://127.0.0.1:8787",
        "https://pay.qidiai.ltd",
    )

    # jwt
    jwt_secret: str | None = None
    jwt_public_key: str | None = None
    jwt_jwks_url: str | None = None
    jwt_algorithms: tuple[str, ...] = ("RS256", "ES256")
    jwt_issuer: str | None = None
    jwt_audience: str | None = None

    # catalogue / orders
    currency: str = "CNY"
    packages: tuple[RechargePackage, ...] = ()
    order_ttl_seconds: int = 1800
    checkout_return_url: str | None = None

    # providers
    payment_provider: str = "mock"
    provider_secret: str = ""
    mock_merchant_id: str = "mock-merchant"
    alipay: AlipaySettings | None = None
    wechat: WechatSettings | None = None

    # ---- derived -----------------------------------------------------------
    @property
    def is_sandbox(self) -> bool:
        return self.env == "sandbox"

    @property
    def pkgs_by_id(self) -> dict[str, RechargePackage]:
        return {pkg.id: pkg for pkg in self.packages}

    @property
    def mock_endpoints_enabled(self) -> bool:
        """Mock payment endpoints exist only in an explicit sandbox."""
        return self.is_sandbox and self.payment_provider == "mock"

    @property
    def cors_allowed_origins(self) -> tuple[str, ...]:
        """CORS 白名单：生产只回显 https 源，与 Secure Cookie 保持一致。

        沙箱允许本地 http 回环源（8787 静态站直连 8088 API）；生产环境
        即使误配了 ``http://...`` 也会被过滤掉，浏览器拿不到 CORS 响应头。
        """
        if self.is_sandbox:
            return self.allowed_origins
        return tuple(
            origin for origin in self.allowed_origins if origin.startswith("https://")
        )

    @property
    def expected_merchant_id(self) -> str | None:
        """Merchant identifier a callback must carry, per active provider."""
        if self.payment_provider == "mock":
            return self.mock_merchant_id
        if self.payment_provider == "alipay" and self.alipay is not None:
            return self.alipay.app_id
        if self.payment_provider == "wechat" and self.wechat is not None:
            return self.wechat.mchid
        return None

    # ---- construction ------------------------------------------------------
    @classmethod
    def from_env(cls) -> "Settings":
        env = (_get("PAYMENT_ENV", "sandbox") or "sandbox").lower()
        if env not in {"sandbox", "production"}:
            raise ConfigError("PAYMENT_ENV must be 'sandbox' or 'production'")

        sandbox_token = _get("SANDBOX_API_TOKEN", "") or ""
        auth_mode = (_get("AUTH_MODE", "mock" if env == "sandbox" else "jwt") or "").lower()
        session_secret = _get("SESSION_SECRET", "") or ""
        if not session_secret:
            if env == "sandbox" and sandbox_token:
                # Deterministic in sandbox only, so a dev restart keeps cookies valid.
                session_secret = hashlib.sha256(f"session:{sandbox_token}".encode()).hexdigest()
            else:
                raise ConfigError(
                    "SESSION_SECRET is required (>=32 chars). Generate one with "
                    '`python -c "import secrets; print(secrets.token_urlsafe(32))"`.'
                )

        packages, currency = _load_packages()

        settings = cls(
            env=env,
            host=_get("HOST", "127.0.0.1") or "127.0.0.1",
            port=_get_int("PORT", 8088),
            database_path=_get("DATABASE_PATH", "var/payment-sandbox.db") or "var/payment-sandbox.db",
            auth_mode=auth_mode,
            sandbox_api_token=sandbox_token,
            default_mock_user=_get("DEFAULT_MOCK_USER", "sandbox-user") or "sandbox-user",
            session_secret=session_secret,
            session_ttl_seconds=_get_int("SESSION_TTL_SECONDS", 12 * 3600),
            ticket_ttl_seconds=_get_int("TICKET_TTL_SECONDS", 300),
            cookie_name=_get("COOKIE_NAME", "qsid") or "qsid",
            cookie_secure=_get_bool("COOKIE_SECURE", env != "sandbox"),
            allowed_origins=_get_list("ALLOWED_ORIGINS", cls.allowed_origins),
            jwt_secret=_get("JWT_SECRET"),
            jwt_public_key=_get("JWT_PUBLIC_KEY"),
            jwt_jwks_url=_get("JWT_JWKS_URL"),
            jwt_algorithms=_get_list("JWT_ALGORITHMS", ("RS256", "ES256")),
            jwt_issuer=_get("JWT_ISSUER"),
            jwt_audience=_get("JWT_AUDIENCE"),
            currency=currency,
            packages=packages,
            order_ttl_seconds=_get_int("ORDER_TTL_SECONDS", 1800),
            checkout_return_url=_get("CHECKOUT_RETURN_URL"),
            payment_provider=(_get("PAYMENT_PROVIDER", "mock") or "mock").lower(),
            provider_secret=_get("PROVIDER_SECRET", "") or "",
            mock_merchant_id=_get("MOCK_MERCHANT_ID", "mock-merchant") or "mock-merchant",
            alipay=_load_alipay(),
            wechat=_load_wechat(),
        )
        settings.validate()
        return settings

    def validate(self) -> None:
        if self.auth_mode not in {"mock", "jwt"}:
            raise ConfigError("AUTH_MODE must be 'mock' or 'jwt'")
        if self.auth_mode == "mock" and not self.is_sandbox:
            raise ConfigError(
                "AUTH_MODE=mock is sandbox-only; production must use AUTH_MODE=jwt"
            )
        if self.auth_mode == "mock" and len(self.sandbox_api_token) < 16:
            raise ConfigError(
                "SANDBOX_API_TOKEN must be set (>=16 chars) when AUTH_MODE=mock"
            )
        if self.auth_mode == "jwt":
            if not (self.jwt_jwks_url or self.jwt_public_key or self.jwt_secret):
                raise ConfigError(
                    "AUTH_MODE=jwt requires JWT_JWKS_URL, JWT_PUBLIC_KEY or JWT_SECRET"
                )
        if len(self.session_secret) < MIN_SECRET_LENGTH:
            raise ConfigError(f"SESSION_SECRET must be at least {MIN_SECRET_LENGTH} chars")
        if not self.is_sandbox and not self.cookie_secure:
            raise ConfigError("COOKIE_SECURE must be true in production")
        if self.payment_provider not in {"mock", "alipay", "wechat"}:
            raise ConfigError("PAYMENT_PROVIDER must be 'mock', 'alipay' or 'wechat'")
        if self.payment_provider == "alipay" and self.alipay is None:
            raise ConfigError("PAYMENT_PROVIDER=alipay requires ALIPAY_* settings")
        if self.payment_provider == "wechat" and self.wechat is None:
            raise ConfigError("PAYMENT_PROVIDER=wechat requires WECHAT_* settings")
        if not self.is_sandbox and self.payment_provider == "mock":
            raise ConfigError("PAYMENT_PROVIDER=mock is not allowed when PAYMENT_ENV=production")
        if self.ticket_ttl_seconds <= 0 or self.ticket_ttl_seconds > 900:
            raise ConfigError("TICKET_TTL_SECONDS must be between 1 and 900")
        if not self.packages:
            raise ConfigError("Recharge catalogue is empty")
        ids = [pkg.id for pkg in self.packages]
        if len(ids) != len(set(ids)):
            raise ConfigError("Recharge catalogue contains duplicate package ids")

    @property
    def signing_secret(self) -> str:
        """Secret used for mock checkout tokens."""
        return self.provider_secret or self.session_secret


# ---------------------------------------------------------------------------
# Catalogue loading
# ---------------------------------------------------------------------------


def _load_packages() -> tuple[tuple[RechargePackage, ...], str]:
    inline = _get("PACKAGES_JSON")
    if inline:
        try:
            document = json.loads(inline)
        except json.JSONDecodeError as exc:
            raise ConfigError(f"PACKAGES_JSON is not valid JSON: {exc}") from exc
        return _parse_catalogue(document, source="PACKAGES_JSON")

    raw_path = _get("PACKAGES_PATH")
    path = Path(raw_path) if raw_path else DEFAULT_PACKAGES_PATH
    if not path.exists():
        raise ConfigError(f"Recharge catalogue not found at {path}")
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise ConfigError(f"{path} is not valid JSON: {exc}") from exc
    return _parse_catalogue(document, source=str(path))


def _parse_catalogue(
    document: object, *, source: str
) -> tuple[tuple[RechargePackage, ...], str]:
    if not isinstance(document, dict):
        raise ConfigError(f"{source}: expected a JSON object")
    currency = str(document.get("currency", "CNY"))
    items = document.get("packages")
    if not isinstance(items, list) or not items:
        raise ConfigError(f"{source}: 'packages' must be a non-empty list")
    try:
        packages = tuple(
            RechargePackage.model_validate({**item, "currency": item.get("currency", currency)})
            for item in items
        )
    except Exception as exc:  # pydantic ValidationError
        raise ConfigError(f"{source}: invalid package definition: {exc}") from exc
    return packages, currency


def _load_alipay() -> AlipaySettings | None:
    app_id = _get("ALIPAY_APP_ID")
    private_key = _get("ALIPAY_APP_PRIVATE_KEY")
    public_key = _get("ALIPAY_PUBLIC_KEY")
    notify_url = _get("ALIPAY_NOTIFY_URL")
    if not any([app_id, private_key, public_key, notify_url]):
        return None
    if not all([app_id, private_key, public_key, notify_url]):
        raise ConfigError(
            "Alipay requires ALIPAY_APP_ID, ALIPAY_APP_PRIVATE_KEY, "
            "ALIPAY_PUBLIC_KEY and ALIPAY_NOTIFY_URL"
        )
    return AlipaySettings(
        app_id=app_id,
        app_private_key=private_key,
        alipay_public_key=public_key,
        notify_url=notify_url,
        return_url=_get("ALIPAY_RETURN_URL"),
        gateway=_get("ALIPAY_GATEWAY", "https://openapi.alipay.com/gateway.do")
        or "https://openapi.alipay.com/gateway.do",
        debug=_get_bool("ALIPAY_DEBUG", False),
    )


def _load_wechat() -> WechatSettings | None:
    values = {
        "mchid": _get("WECHAT_MCHID"),
        "appid": _get("WECHAT_APPID"),
        "cert_serial_no": _get("WECHAT_CERT_SERIAL_NO"),
        "private_key": _get("WECHAT_PRIVATE_KEY"),
        "api_v3_key": _get("WECHAT_API_V3_KEY"),
        "notify_url": _get("WECHAT_NOTIFY_URL"),
    }
    present = [key for key, value in values.items() if value]
    if not present:
        return None
    missing = [key for key, value in values.items() if not value]
    if missing:
        raise ConfigError(f"WeChat requires all WECHAT_* settings; missing {', '.join(missing)}")
    return WechatSettings(**values)  # type: ignore[arg-type]


def load_env_file(path: str | Path) -> None:
    """Minimal ``.env`` loader: ``KEY=VALUE`` lines, ``#`` comments.

    Existing process environment always wins, so production deployments can
    inject secrets without a file.
    """
    env_path = Path(path)
    if not env_path.exists():
        return
    for line in env_path.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#") or "=" not in stripped:
            continue
        key, _, value = stripped.partition("=")
        key = key.strip()
        value = value.strip().strip('"').strip("'")
        if key and key not in os.environ:
            os.environ[key] = value