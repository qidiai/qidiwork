"""SQLite access layer.

Design notes:
* WAL journal, ``synchronous=NORMAL`` and a busy timeout are enabled so a
  single file database can serve concurrent readers plus serialised writers.
* Every write goes through :meth:`Database.transaction`, which issues
  ``BEGIN IMMEDIATE``. That takes the write lock up front, which is what makes
  the "read balance, then decrement" patterns below race-free instead of
  read-modify-write races.
* One connection per operation keeps the layer thread safe (FastAPI runs sync
  endpoints in a thread pool).
"""

from __future__ import annotations

import sqlite3
import threading
from contextlib import contextmanager
from pathlib import Path
from typing import Iterator

SCHEMA_PATH = Path(__file__).with_name("schema.sql")


class Database:
    def __init__(self, path: str | Path, *, busy_timeout_ms: int = 5000) -> None:
        self.path = str(path)
        if self.path in {":memory:", ""} or "mode=memory" in self.path:
            # Every operation opens its own connection, so an anonymous in-memory
            # database would be empty per call. Use a temp file instead.
            raise ValueError(
                "Database requires an on-disk path; ':memory:' cannot be shared "
                "across the per-operation connections"
            )
        self._busy_timeout_ms = int(busy_timeout_ms)
        self._init_lock = threading.Lock()
        self._initialised = False

    # -- connection management ------------------------------------------------
    def _connect(self) -> sqlite3.Connection:
        conn = sqlite3.connect(
            self.path,
            timeout=self._busy_timeout_ms / 1000,
            isolation_level=None,  # we manage BEGIN/COMMIT explicitly
            check_same_thread=False,
        )
        conn.row_factory = sqlite3.Row
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(f"PRAGMA busy_timeout = {self._busy_timeout_ms}")
        return conn

    def initialise(self) -> None:
        with self._init_lock:
            if self._initialised:
                return
            if self.path != ":memory:":
                Path(self.path).parent.mkdir(parents=True, exist_ok=True)
            conn = self._connect()
            try:
                conn.execute("PRAGMA journal_mode = WAL")
                conn.execute("PRAGMA synchronous = NORMAL")
                conn.executescript(SCHEMA_PATH.read_text(encoding="utf-8"))
            finally:
                conn.close()
            self._initialised = True

    @contextmanager
    def reader(self) -> Iterator[sqlite3.Connection]:
        self.initialise()
        conn = self._connect()
        try:
            yield conn
        finally:
            conn.close()

    @contextmanager
    def transaction(self) -> Iterator[sqlite3.Connection]:
        """Serialised write transaction. Commits on exit, rolls back on error."""
        self.initialise()
        conn = self._connect()
        try:
            conn.execute("BEGIN IMMEDIATE")
            yield conn
            conn.execute("COMMIT")
        except BaseException:
            try:
                conn.execute("ROLLBACK")
            except sqlite3.Error:  # pragma: no cover - rollback of a dead tx
                pass
            raise
        finally:
            conn.close()

    # -- convenience ---------------------------------------------------------
    def fetch_one(self, sql: str, params: tuple | dict = ()) -> sqlite3.Row | None:
        with self.reader() as conn:
            return conn.execute(sql, params).fetchone()

    def fetch_all(self, sql: str, params: tuple | dict = ()) -> list[sqlite3.Row]:
        with self.reader() as conn:
            return list(conn.execute(sql, params).fetchall())