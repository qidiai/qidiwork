"""Provider-neutral payment gateway contract.

Each provider adapter implements the same four operations so the order
service and callback service never branch on the merchant. Money is always
integer cents on our side; adapters are responsible for the string/float
formatting their gateway demands.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Mapping, Protocol, runtime_checkable


class ProviderNotConfigured(RuntimeError):
    """Raised when an adapter cannot be constructed (missing SDK/credentials)."""


@dataclass(frozen=True)
class CheckoutRequest:
    order_id: str
    amount_cents: int
    currency: str
    subject: str
    user_id: str
    expires_at: int
    return_url: str | None = None


@dataclass(frozen=True)
class CheckoutResult:
    provider: str
    kind: str  # "mock" | "redirect"
    payload: dict[str, Any] = field(default_factory=dict)
    provider_order_id: str | None = None


@dataclass(frozen=True)
class CallbackEvent:
    """Normalised, signature-verified gateway notification."""

    provider: str
    event_id: str
    order_id: str
    status: str  # paid | failed | expired | refunded
    amount_cents: int
    currency: str
    provider_order_id: str | None = None
    merchant_id: str | None = None
    paid_at: int | None = None
    raw: str = ""


@dataclass(frozen=True)
class QueryResult:
    provider: str
    order_id: str
    status: str
    amount_cents: int | None = None
    provider_order_id: str | None = None


@dataclass(frozen=True)
class RefundResult:
    provider: str
    order_id: str
    refund_id: str
    amount_cents: int
    accepted: bool


@runtime_checkable
class PaymentProvider(Protocol):
    name: str

    def create_checkout(self, request: CheckoutRequest) -> CheckoutResult: ...

    def verify_callback(
        self, body: bytes, headers: Mapping[str, str]
    ) -> CallbackEvent: ...

    def query_order(self, order_id: str, provider_order_id: str | None = None) -> QueryResult: ...

    def refund(
        self,
        order_id: str,
        provider_order_id: str | None,
        amount_cents: int,
        reason: str | None = None,
    ) -> RefundResult: ...


def cents_to_yuan(cents: int) -> str:
    """Format integer cents as the ``12.34`` decimal string gateways expect."""
    if cents < 0:
        raise ValueError("amount must not be negative")
    whole, fraction = divmod(int(cents), 100)
    return f"{whole}.{fraction:02d}"


def yuan_to_cents(value: str | int | float) -> int:
    """Parse a gateway decimal string into integer cents without float drift."""
    from decimal import Decimal, InvalidOperation

    try:
        amount = Decimal(str(value))
    except (InvalidOperation, ValueError) as exc:
        raise ValueError(f"invalid amount: {value!r}") from exc
    cents = amount * 100
    if cents != cents.to_integral_value():
        raise ValueError(f"amount has sub-cent precision: {value!r}")
    return int(cents)