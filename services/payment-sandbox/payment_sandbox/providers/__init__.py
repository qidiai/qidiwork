"""Provider registry.

Only the provider named by ``PAYMENT_PROVIDER`` is instantiated. The mock
provider is the default everywhere; official adapters are constructed lazily so
missing merchant credentials or SDKs cannot break a sandbox deployment.
"""

from __future__ import annotations

from ..config import Settings
from ..errors import ConfigError
from .alipay import AlipayProvider
from .base import (
    CallbackEvent,
    CheckoutRequest,
    CheckoutResult,
    PaymentProvider,
    ProviderNotConfigured,
    QueryResult,
    RefundResult,
)
from .mock import MockPaymentProvider
from .wechat import WechatProvider

__all__ = [
    "CallbackEvent",
    "CheckoutRequest",
    "CheckoutResult",
    "MockPaymentProvider",
    "PaymentProvider",
    "ProviderNotConfigured",
    "QueryResult",
    "RefundResult",
    "build_provider",
]


def build_provider(settings: Settings) -> PaymentProvider:
    if settings.payment_provider == "mock":
        return MockPaymentProvider(
            secret=settings.signing_secret,
            merchant_id=settings.mock_merchant_id,
            currency=settings.currency,
            token_ttl_seconds=max(settings.order_ttl_seconds, 60),
        )
    if settings.payment_provider == "alipay":
        if settings.alipay is None:  # pragma: no cover - guarded by Settings.validate
            raise ConfigError("Alipay provider selected without ALIPAY_* settings")
        return AlipayProvider(settings.alipay)
    if settings.payment_provider == "wechat":
        if settings.wechat is None:  # pragma: no cover - guarded by Settings.validate
            raise ConfigError("WeChat provider selected without WECHAT_* settings")
        return WechatProvider(settings.wechat)
    raise ConfigError(f"Unsupported PAYMENT_PROVIDER: {settings.payment_provider!r}")