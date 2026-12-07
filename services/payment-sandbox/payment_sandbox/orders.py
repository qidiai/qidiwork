"""Recharge order lifecycle.

State machine::

    created ──checkout ok──> pending ──paid──> paid
       │                       │
       │                       ├──cancel──> cancelled
       ├──provider error──> failed
       └──ttl elapsed──────────┴──────────> expired

``paid`` is only ever reached through :mod:`payment_sandbox.callbacks`, which
credits the wallet in the same transaction that flips the status.
"""

from __future__ import annotations

import json
import sqlite3
from dataclasses import dataclass
from typing import Any

from .config import Settings
from .db import Database
from .errors import ConflictError, NotFoundError, ProviderError
from .providers.base import CheckoutRequest, PaymentProvider, ProviderNotConfigured
from .schemas import CheckoutInfo, OrderModel, RechargePackage
from .utils import new_id, now_ts


@dataclass(frozen=True)
class CreateOrderResult:
    order: OrderModel
    created: bool


class OrderService:
    def __init__(self, db: Database, settings: Settings, provider: PaymentProvider) -> None:
        self._db = db
        self._settings = settings
        self._provider = provider
        self._packages: dict[str, RechargePackage] = settings.pkgs_by_id

    # -- read paths ----------------------------------------------------------
    def expire_stale(self, *, now: int | None = None) -> int:
        current = now if now is not None else now_ts()
        candidate = self._db.fetch_one(
            "SELECT 1 FROM recharge_orders WHERE status IN ('created', 'pending')"
            " AND expires_at <= ? LIMIT 1",
            (current,),
        )
        if candidate is None:
            return 0  # hot path: reads stay read-only
        with self._db.transaction() as conn:
            cursor = conn.execute(
                "UPDATE recharge_orders SET status = 'expired', updated_at = ?"
                " WHERE status IN ('created', 'pending') AND expires_at <= ?",
                (current, current),
            )
            return cursor.rowcount

    def get_order(self, user_id: str, order_id: str) -> OrderModel:
        self.expire_stale()
        row = self._db.fetch_one(
            "SELECT * FROM recharge_orders WHERE id = ? AND user_id = ?", (order_id, user_id)
        )
        if row is None:
            raise NotFoundError("Order not found")
        return self._to_model(row)

    def list_orders(
        self, user_id: str, *, limit: int = 20, offset: int = 0
    ) -> tuple[list[OrderModel], bool]:
        self.expire_stale()
        rows = self._db.fetch_all(
            "SELECT * FROM recharge_orders WHERE user_id = ?"
            " ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            (user_id, limit + 1, offset),
        )
        has_more = len(rows) > limit
        return [self._to_model(row) for row in rows[:limit]], has_more

    # -- write paths ---------------------------------------------------------
    def create_order(
        self,
        user_id: str,
        package_id: str,
        *,
        idempotency_key: str | None = None,
    ) -> CreateOrderResult:
        package = self._packages.get(package_id)
        if package is None:
            raise NotFoundError(f"Unknown package: {package_id}")

        if idempotency_key:
            existing = self._find_by_idempotency(user_id, idempotency_key)
            if existing is not None:
                return CreateOrderResult(self._to_model(existing), False)

        order_id = new_id("ord")
        now = now_ts()
        expires_at = now + self._settings.order_ttl_seconds
        try:
            with self._db.transaction() as conn:
                conn.execute(
                    "INSERT INTO recharge_orders (id, user_id, package_id, amount_cents, currency,"
                    " usage_credits, project_credits, plan, plan_days, provider, provider_order_id,"
                    " checkout_payload, idempotency_key, status, created_at, updated_at, expires_at,"
                    " paid_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, ?, 'created', ?, ?, ?,"
                    " NULL)",
                    (
                        order_id,
                        user_id,
                        package.id,
                        package.amount_cents,
                        package.currency,
                        package.usage_credits,
                        package.project_credits,
                        package.plan,
                        package.plan_days,
                        self._provider.name,
                        idempotency_key,
                        now,
                        now,
                        expires_at,
                    ),
                )
        except sqlite3.IntegrityError:
            if idempotency_key:
                existing = self._find_by_idempotency(user_id, idempotency_key)
                if existing is not None:
                    return CreateOrderResult(self._to_model(existing), False)
            raise

        checkout, provider_order_id = self._create_checkout(
            order_id, user_id, package, expires_at
        )
        with self._db.transaction() as conn:
            conn.execute(
                "UPDATE recharge_orders SET status = 'pending', provider_order_id = ?,"
                " checkout_payload = ?, updated_at = ? WHERE id = ? AND status = 'created'",
                (
                    provider_order_id,
                    json.dumps(checkout.payload, ensure_ascii=False, sort_keys=True),
                    now_ts(),
                    order_id,
                ),
            )
        row = self._db.fetch_one("SELECT * FROM recharge_orders WHERE id = ?", (order_id,))
        if row is None:  # pragma: no cover - insert above guarantees this
            raise NotFoundError("Order vanished after creation")
        return CreateOrderResult(self._to_model(row), True)

    def cancel_order(self, user_id: str, order_id: str) -> OrderModel:
        self.expire_stale()
        with self._db.transaction() as conn:
            row = conn.execute(
                "SELECT * FROM recharge_orders WHERE id = ? AND user_id = ?",
                (order_id, user_id),
            ).fetchone()
            if row is None:
                raise NotFoundError("Order not found")
            if row["status"] == "cancelled":
                return self._to_model(row)  # idempotent
            if row["status"] not in ("created", "pending"):
                raise ConflictError(f"Order in status {row['status']!r} cannot be cancelled")
            conn.execute(
                "UPDATE recharge_orders SET status = 'cancelled', updated_at = ?"
                " WHERE id = ? AND status IN ('created', 'pending')",
                (now_ts(), order_id),
            )
            updated = conn.execute(
                "SELECT * FROM recharge_orders WHERE id = ?", (order_id,)
            ).fetchone()
            assert updated is not None
            return self._to_model(updated)

    # -- internals -----------------------------------------------------------
    def _create_checkout(
        self, order_id: str, user_id: str, package: RechargePackage, expires_at: int
    ) -> tuple[CheckoutInfo, str | None]:
        request = CheckoutRequest(
            order_id=order_id,
            amount_cents=package.amount_cents,
            currency=package.currency,
            subject=f"QIDI {package.name}",
            user_id=user_id,
            expires_at=expires_at,
            return_url=self._settings.checkout_return_url,
        )
        try:
            result = self._provider.create_checkout(request)
        except (ProviderNotConfigured, ProviderError) as exc:
            self._mark_failed(order_id)
            raise ProviderError(f"Unable to create checkout: {exc}") from exc
        except Exception as exc:  # defensive: never leave an order in 'created'
            self._mark_failed(order_id)
            raise ProviderError(f"Unable to create checkout: {exc}") from exc

        kind = result.kind if result.kind in ("mock", "redirect") else "redirect"
        checkout = CheckoutInfo(provider=result.provider, kind=kind, payload=dict(result.payload))
        return checkout, result.provider_order_id

    def _mark_failed(self, order_id: str) -> None:
        with self._db.transaction() as conn:
            conn.execute(
                "UPDATE recharge_orders SET status = 'failed', updated_at = ?"
                " WHERE id = ? AND status = 'created'",
                (now_ts(), order_id),
            )

    def _find_by_idempotency(self, user_id: str, key: str) -> sqlite3.Row | None:
        return self._db.fetch_one(
            "SELECT * FROM recharge_orders WHERE user_id = ? AND idempotency_key = ?",
            (user_id, key),
        )

    def _checkout(self, row: sqlite3.Row) -> CheckoutInfo | None:
        raw = row["checkout_payload"]
        if not raw:
            return None
        try:
            payload: dict[str, Any] = json.loads(raw)
        except json.JSONDecodeError:  # pragma: no cover - we always write valid JSON
            return None
        kind = "mock" if row["provider"] == "mock" else "redirect"
        return CheckoutInfo(provider=str(row["provider"]), kind=kind, payload=payload)

    def _to_model(self, row: sqlite3.Row) -> OrderModel:
        return OrderModel.from_row(row, checkout=self._checkout(row))