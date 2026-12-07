"""Wallet reads and the small helpers shared by the credit writers."""

from __future__ import annotations

import sqlite3

from .db import Database
from .schemas import WalletResponse
from .utils import iso, now_ts


class WalletService:
    def __init__(self, db: Database) -> None:
        self._db = db

    def ensure(self, conn: sqlite3.Connection, user_id: str, at: int | None = None) -> None:
        """Create an empty wallet on first touch (caller owns the transaction)."""
        timestamp = at if at is not None else now_ts()
        conn.execute(
            "INSERT OR IGNORE INTO wallets"
            " (user_id, usage_credits, project_credits, version, created_at, updated_at)"
            " VALUES (?, 0, 0, 0, ?, ?)",
            (user_id, timestamp, timestamp),
        )

    def get_row(self, user_id: str) -> sqlite3.Row:
        row = self._db.fetch_one("SELECT * FROM wallets WHERE user_id = ?", (user_id,))
        if row is not None:
            return row
        with self._db.transaction() as conn:  # first touch creates the wallet
            self.ensure(conn, user_id)
        created = self._db.fetch_one("SELECT * FROM wallets WHERE user_id = ?", (user_id,))
        assert created is not None
        return created

    def get(self, user_id: str) -> WalletResponse:
        return to_wallet_response(self.get_row(user_id))


def to_wallet_response(row: sqlite3.Row) -> WalletResponse:
    return WalletResponse(
        user_id=str(row["user_id"]),
        usage_credits=int(row["usage_credits"]),
        project_credits=int(row["project_credits"]),
        version=int(row["version"]),
        updated_at=iso(int(row["updated_at"])) or "",
    )