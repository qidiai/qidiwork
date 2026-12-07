"""Request/response models and the recharge catalogue model."""

from __future__ import annotations

from typing import Any, Literal

from pydantic import BaseModel, Field

from .utils import iso

# ---------------------------------------------------------------------------
# Recharge catalogue
# ---------------------------------------------------------------------------


class RechargePackage(BaseModel):
    """A purchasable credit bundle. Prices are integer cents, never floats."""

    id: str = Field(pattern=r"^[a-z0-9][a-z0-9_-]{0,63}$")
    name: str = Field(min_length=1, max_length=80)
    description: str | None = None
    amount_cents: int = Field(gt=0)
    currency: str = Field(default="CNY", min_length=3, max_length=3)
    usage_credits: int = Field(ge=0)
    project_credits: int = Field(ge=0)
    plan: str | None = None
    plan_days: int | None = Field(default=None, ge=0)


class PackageListResponse(BaseModel):
    currency: str
    items: list[RechargePackage]


# ---------------------------------------------------------------------------
# Auth
# ---------------------------------------------------------------------------


class TicketResponse(BaseModel):
    ticket: str
    expires_at: str
    expires_in: int


class ExchangeRequest(BaseModel):
    ticket: str = Field(min_length=16, max_length=256)


class ExchangeResponse(BaseModel):
    user_id: str
    csrf_token: str
    expires_at: str


# ---------------------------------------------------------------------------
# Wallet
# ---------------------------------------------------------------------------


class WalletResponse(BaseModel):
    user_id: str
    usage_credits: int
    project_credits: int
    version: int
    updated_at: str


# ---------------------------------------------------------------------------
# Orders
# ---------------------------------------------------------------------------


class CheckoutInfo(BaseModel):
    provider: str
    kind: Literal["mock", "redirect"]
    payload: dict[str, Any] = Field(default_factory=dict)


class OrderModel(BaseModel):
    id: str
    user_id: str
    package_id: str
    amount_cents: int
    currency: str
    usage_credits: int
    project_credits: int
    plan: str | None = None
    plan_days: int | None = None
    provider: str
    provider_order_id: str | None = None
    status: str
    created_at: str
    updated_at: str
    expires_at: str
    paid_at: str | None = None
    checkout: CheckoutInfo | None = None

    @classmethod
    def from_row(cls, row: Any, *, checkout: CheckoutInfo | None = None) -> "OrderModel":
        return cls(
            id=row["id"],
            user_id=row["user_id"],
            package_id=row["package_id"],
            amount_cents=row["amount_cents"],
            currency=row["currency"],
            usage_credits=row["usage_credits"],
            project_credits=row["project_credits"],
            plan=row["plan"],
            plan_days=row["plan_days"],
            provider=row["provider"],
            provider_order_id=row["provider_order_id"],
            status=row["status"],
            created_at=iso(row["created_at"]),
            updated_at=iso(row["updated_at"]),
            expires_at=iso(row["expires_at"]),
            paid_at=iso(row["paid_at"]),
            checkout=checkout,
        )


class CreateOrderRequest(BaseModel):
    package_id: str = Field(min_length=1, max_length=64)
    idempotency_key: str | None = Field(default=None, min_length=8, max_length=128)


class OrderListResponse(BaseModel):
    items: list[OrderModel]
    has_more: bool


class CreateOrderResponse(BaseModel):
    order: OrderModel
    created: bool


class MockConfirmRequest(BaseModel):
    order_id: str = Field(min_length=1, max_length=64)
    outcome: Literal["success", "fail", "expire"] = "success"


class MockConfirmResponse(BaseModel):
    order_id: str
    outcome: str
    order_status: str
    duplicate: bool
    usage_credits: int
    project_credits: int
    wallet: WalletResponse


# ---------------------------------------------------------------------------
# Project credit reservations
# ---------------------------------------------------------------------------


class ReserveRequest(BaseModel):
    request_key: str = Field(min_length=8, max_length=128)


class ReservationModel(BaseModel):
    id: str
    user_id: str
    request_key: str
    status: str
    created_at: str
    updated_at: str

    @classmethod
    def from_row(cls, row: Any) -> "ReservationModel":
        return cls(
            id=row["id"],
            user_id=row["user_id"],
            request_key=row["request_key"],
            status=row["status"],
            created_at=iso(row["created_at"]),
            updated_at=iso(row["updated_at"]),
        )


class ReservationResponse(BaseModel):
    reservation: ReservationModel
    created: bool
    wallet: WalletResponse