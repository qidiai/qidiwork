"""Gateway callback processing.

The callback path is the only place credits are granted. It is built around
three guarantees:

1. **Signature first.** ``provider.verify_callback`` must validate the
   signature before any database work; failures raise 400 and the gateway
   retries.
2. **Event deduplication.** ``payment_events`` has a unique
   ``(provider, event_id)`` index. The insert, the order status transition and
   the wallet update all happen in one ``BEGIN IMMEDIATE`` transaction, so a
   duplicate or concurrent notification cannot credit twice.
3. **Amount/currency/merchant matching.** A notification whose amount,
   currency, order id or merchant does not match the stored order is recorded
   and acknowledged *without* granting credits (production should alert on the
   ``outcome`` column rather than silently retrying).
"""

from __future__ import annotations

import sqlite3
from dataclasses import dataclass
from typing import Mapping

from .config import Settings
from .db import Database
from .errors import NotFoundError
from .providers.base import CallbackEvent, PaymentProvider
from .utils import now_ts

# Outcomes that stopped before any credit was applied.
UNPROCESSED_OUTCOMES = {
    "duplicate",
    "unknown_order",
    "amount_mismatch",
    "currency_mismatch",
    "merchant_mismatch",
    "provider_mismatch",
    "order_not_payable",
    "already_paid",
    "race",
    "ignored_status",
}


@dataclass(frozen=True)
class CallbackOutcome:
    outcome: str
    order_status: str | None = None
    credited_usage_credits: int = 0
    credited_project_credits: int = 0

    @property
    def duplicate(self) -> bool:
        return self.outcome == "duplicate"


class CallbackService:
    def __init__(self, db: Database, settings: Settings, provider: PaymentProvider) -> None:
        self._db = db
        self._settings = settings
        self._provider = provider

    def handle(self, provider_name: str, body: bytes, headers: Mapping[str, str]) -> CallbackOutcome:
        if provider_name != self._provider.name:
            raise NotFoundError(f"No active payment provider named {provider_name!r}")
        event = self._provider.verify_callback(body, headers)
        return self.apply(event)

    def apply(self, event: CallbackEvent) -> CallbackOutcome:
        if event.provider != self._provider.name:
            return CallbackOutcome("provider_mismatch")
        with self._db.transaction() as conn:
            if not self._record_event(conn, event):
                return CallbackOutcome("duplicate")

            order = conn.execute(
                "SELECT * FROM recharge_orders WHERE id = ?", (event.order_id,)
            ).fetchone()
            if order is None:
                return self._finish(conn, event.event_id, "unknown_order")
            if order["provider"] != event.provider:
                return self._finish(conn, event.event_id, "provider_mismatch")
            if event.amount_cents != int(order["amount_cents"]):
                return self._finish(conn, event.event_id, "amount_mismatch")
            if event.currency != order["currency"]:
                return self._finish(conn, event.event_id, "currency_mismatch")
            expected_merchant = self._settings.expected_merchant_id
            if expected_merchant and event.merchant_id and event.merchant_id != expected_merchant:
                return self._finish(conn, event.event_id, "merchant_mismatch")

            if event.status == "paid":
                return self._apply_paid(conn, event, order)
            if event.status in ("failed", "expired"):
                return self._apply_terminal(conn, event, order)
            return self._finish(conn, event.event_id, "ignored_status")

    # -- internals -----------------------------------------------------------
    def _record_event(self, conn: sqlite3.Connection, event: CallbackEvent) -> bool:
        cursor = conn.execute(
            "INSERT OR IGNORE INTO payment_events (provider, event_id, order_id, status,"
            " amount_cents, currency, signature_ok, processed, outcome, raw_payload, created_at)"
            " VALUES (?, ?, ?, ?, ?, ?, 1, 0, NULL, ?, ?)",
            (
                event.provider,
                event.event_id,
                event.order_id,
                event.status,
                event.amount_cents,
                event.currency,
                event.raw,
                now_ts(),
            ),
        )
        return cursor.rowcount == 1

    def _apply_paid(
        self, conn: sqlite3.Connection, event: CallbackEvent, order: sqlite3.Row
    ) -> CallbackOutcome:
        if order["status"] == "paid":
            return self._finish(conn, event.event_id, "already_paid", order_status="paid")
        if order["status"] not in ("created", "pending"):
            return self._finish(
                conn, event.event_id, "order_not_payable", order_status=order["status"]
            )
        ledger = conn.execute(
            "SELECT 1 FROM credit_transactions WHERE order_id = ?", (order["id"],)
        ).fetchone()
        if ledger is not None:  # pragma: no cover - status would already be paid
            return self._finish(conn, event.event_id, "already_paid", order_status="paid")

        paid_at = event.paid_at or now_ts()
        updated = conn.execute(
            "UPDATE recharge_orders SET status = 'paid',"
            " provider_order_id = COALESCE(?, provider_order_id), paid_at = ?, updated_at = ?"
            " WHERE id = ? AND status IN ('created', 'pending')",
            (event.provider_order_id, paid_at, paid_at, order["id"]),
        )
        if updated.rowcount != 1:  # pragma: no cover - guarded by BEGIN IMMEDIATE
            return self._finish(conn, event.event_id, "race", order_status=order["status"])

        usage_delta = int(order["usage_credits"])
        project_delta = int(order["project_credits"])
        conn.execute(
            "INSERT OR IGNORE INTO wallets"
            " (user_id, usage_credits, project_credits, version, created_at, updated_at)"
            " VALUES (?, 0, 0, 0, ?, ?)",
            (order["user_id"], paid_at, paid_at),
        )
        wallet = conn.execute(
            "SELECT usage_credits, project_credits FROM wallets WHERE user_id = ?",
            (order["user_id"],),
        ).fetchone()
        balance_usage = int(wallet["usage_credits"]) + usage_delta
        balance_project = int(wallet["project_credits"]) + project_delta
        conn.execute(
            "UPDATE wallets SET usage_credits = ?, project_credits = ?,"
            " version = version + 1, updated_at = ? WHERE user_id = ?",
            (balance_usage, balance_project, paid_at, order["user_id"]),
        )
        conn.execute(
            "INSERT INTO credit_transactions (user_id, order_id, reservation_id, kind,"
            " usage_delta, project_delta, balance_usage, balance_project, created_at)"
            " VALUES (?, ?, NULL, 'recharge', ?, ?, ?, ?, ?)",
            (
                order["user_id"],
                order["id"],
                usage_delta,
                project_delta,
                balance_usage,
                balance_project,
                paid_at,
            ),
        )
        self._finish(
            conn, event.event_id, "credited", order_status="paid", processed=True
        )
        return CallbackOutcome(
            "credited",
            order_status="paid",
            credited_usage_credits=usage_delta,
            credited_project_credits=project_delta,
        )

    def _apply_terminal(
        self, conn: sqlite3.Connection, event: CallbackEvent, order: sqlite3.Row
    ) -> CallbackOutcome:
        if order["status"] not in ("created", "pending"):
            return self._finish(
                conn, event.event_id, "order_not_payable", order_status=order["status"]
            )
        new_status = "failed" if event.status == "failed" else "expired"
        conn.execute(
            "UPDATE recharge_orders SET status = ?, updated_at = ?"
            " WHERE id = ? AND status IN ('created', 'pending')",
            (new_status, now_ts(), order["id"]),
        )
        self._finish(conn, event.event_id, f"order_{new_status}", order_status=new_status)
        return CallbackOutcome(f"order_{new_status}", order_status=new_status)

    def _finish(
        self,
        conn: sqlite3.Connection,
        event_id: str,
        outcome: str,
        *,
        order_status: str | None = None,
        processed: bool = False,
    ) -> CallbackOutcome:
        conn.execute(
            "UPDATE payment_events SET outcome = ?, processed = ?"
            " WHERE provider = ? AND event_id = ?",
            (outcome, 1 if processed else 0, self._provider.name, event_id),
        )
        return CallbackOutcome(outcome, order_status=order_status)