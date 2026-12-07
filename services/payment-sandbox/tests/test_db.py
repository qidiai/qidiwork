"""Storage layer invariants: WAL enabled, full schema present, no memory DBs."""

from __future__ import annotations

import pytest

from payment_sandbox.db import Database

REQUIRED_TABLES = {
    "wallets",
    "recharge_orders",
    "payment_events",
    "credit_transactions",
    "project_credit_reservations",
    "auth_tickets",
    "sessions",
}


def test_memory_path_is_rejected():
    with pytest.raises(ValueError):
        Database(":memory:")


def test_wal_and_schema_are_initialised(tmp_path):
    db = Database(tmp_path / "wal.db")
    db.initialise()
    with db.reader() as conn:
        journal_mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
        tables = {
            row[0]
            for row in conn.execute("SELECT name FROM sqlite_master WHERE type = 'table'")
        }
    assert journal_mode.lower() == "wal"
    assert REQUIRED_TABLES <= tables


def test_credit_balances_cannot_go_negative(tmp_path):
    """The CHECK constraints back up the service-level guards."""
    import sqlite3

    db = Database(tmp_path / "checks.db")
    db.initialise()
    with db.transaction() as conn:
        conn.execute(
            "INSERT INTO wallets (user_id, usage_credits, project_credits, version,"
            " created_at, updated_at) VALUES ('u', 0, 0, 0, 0, 0)"
        )
    with pytest.raises(sqlite3.IntegrityError):
        with db.transaction() as conn:
            conn.execute(
                "UPDATE wallets SET project_credits = -1 WHERE user_id = 'u'"
            )