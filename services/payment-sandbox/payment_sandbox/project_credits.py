"""Project credit reservations.

A project credit is consumed *before* the work starts: ``reserve`` atomically
decrements the wallet and records a reservation, the caller later either
``confirm``s (work completed, credit spent) or ``release``s (work failed, credit
refunded). Both transitions are guarded by the reservation status inside a
single write transaction, so retries are idempotent and the balance can never
go negative.
"""

from __future__ import annotations

import sqlite3

from .db import Database
from .errors import ConflictError, InsufficientCreditsError, NotFoundError
from .utils import new_id, now_ts
from .wallet import WalletService, to_wallet_response
from .schemas import ReservationModel, ReservationResponse


class ProjectCreditService:
    def __init__(self, db: Database, wallet: WalletService) -> None:
        self._db = db
        self._wallet = wallet

    def reserve(self, user_id: str, request_key: str) -> ReservationResponse:
        created = False
        with self._db.transaction() as conn:
            existing = self._find_by_key(conn, user_id, request_key)
            if existing is not None:
                row = existing
            else:
                self._wallet.ensure(conn, user_id)
                updated = conn.execute(
                    "UPDATE wallets SET project_credits = project_credits - 1,"
                    " version = version + 1, updated_at = ?"
                    " WHERE user_id = ? AND project_credits >= 1",
                    (now_ts(), user_id),
                )
                if updated.rowcount != 1:
                    raise InsufficientCreditsError("No project credits available")
                reservation_id = new_id("rsv")
                conn.execute(
                    "INSERT INTO project_credit_reservations"
                    " (id, user_id, request_key, status, created_at, updated_at)"
                    " VALUES (?, ?, ?, 'reserved', ?, ?)",
                    (reservation_id, user_id, request_key, now_ts(), now_ts()),
                )
                row = conn.execute(
                    "SELECT * FROM project_credit_reservations WHERE id = ?", (reservation_id,)
                ).fetchone()
                assert row is not None
                wallet = conn.execute(
                    "SELECT * FROM wallets WHERE user_id = ?", (user_id,)
                ).fetchone()
                conn.execute(
                    "INSERT INTO credit_transactions (user_id, order_id, reservation_id, kind,"
                    " usage_delta, project_delta, balance_usage, balance_project, created_at)"
                    " VALUES (?, NULL, ?, 'reservation_debit', 0, -1, ?, ?, ?)",
                    (
                        user_id,
                        reservation_id,
                        int(wallet["usage_credits"]),
                        int(wallet["project_credits"]),
                        now_ts(),
                    ),
                )
                created = True
            wallet_row = conn.execute(
                "SELECT * FROM wallets WHERE user_id = ?", (user_id,)
            ).fetchone()
        assert wallet_row is not None
        return ReservationResponse(
            reservation=ReservationModel.from_row(row),
            created=created,
            wallet=to_wallet_response(wallet_row),
        )

    def confirm(self, user_id: str, reservation_id: str) -> ReservationModel:
        return self._transition(user_id, reservation_id, target="confirmed")

    def release(self, user_id: str, reservation_id: str) -> ReservationModel:
        return self._transition(user_id, reservation_id, target="released")

    # -- internals -----------------------------------------------------------
    def _transition(self, user_id: str, reservation_id: str, *, target: str) -> ReservationModel:
        with self._db.transaction() as conn:
            row = conn.execute(
                "SELECT * FROM project_credit_reservations WHERE id = ? AND user_id = ?",
                (reservation_id, user_id),
            ).fetchone()
            if row is None:
                raise NotFoundError("Reservation not found")
            if row["status"] == target:
                return ReservationModel.from_row(row)  # idempotent replay
            if row["status"] != "reserved":
                raise ConflictError(
                    f"Reservation is {row['status']!r}; cannot transition to {target!r}"
                )
            conn.execute(
                "UPDATE project_credit_reservations SET status = ?, updated_at = ?"
                " WHERE id = ? AND status = 'reserved'",
                (target, now_ts(), reservation_id),
            )
            if target == "released":
                self._refund_credit(conn, user_id, reservation_id)
            updated = conn.execute(
                "SELECT * FROM project_credit_reservations WHERE id = ?", (reservation_id,)
            ).fetchone()
            assert updated is not None
            return ReservationModel.from_row(updated)

    def _refund_credit(
        self, conn: sqlite3.Connection, user_id: str, reservation_id: str
    ) -> None:
        self._wallet.ensure(conn, user_id)
        wallet = conn.execute(
            "SELECT usage_credits, project_credits FROM wallets WHERE user_id = ?", (user_id,)
        ).fetchone()
        balance_usage = int(wallet["usage_credits"])
        balance_project = int(wallet["project_credits"]) + 1
        conn.execute(
            "UPDATE wallets SET project_credits = ?, version = version + 1, updated_at = ?"
            " WHERE user_id = ?",
            (balance_project, now_ts(), user_id),
        )
        conn.execute(
            "INSERT INTO credit_transactions (user_id, order_id, reservation_id, kind,"
            " usage_delta, project_delta, balance_usage, balance_project, created_at)"
            " VALUES (?, NULL, ?, 'reservation_release', 0, 1, ?, ?, ?)",
            (user_id, reservation_id, balance_usage, balance_project, now_ts()),
        )

    @staticmethod
    def _find_by_key(
        conn: sqlite3.Connection, user_id: str, request_key: str
    ) -> sqlite3.Row | None:
        return conn.execute(
            "SELECT * FROM project_credit_reservations WHERE user_id = ? AND request_key = ?",
            (user_id, request_key),
        ).fetchone()