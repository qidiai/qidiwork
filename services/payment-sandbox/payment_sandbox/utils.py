"""Small helpers: UTC clock, identifiers, timestamp formatting."""

from __future__ import annotations

import secrets
import time
from datetime import datetime, timezone


def now_ts() -> int:
    """Current UTC time as integer epoch seconds (all DB timestamps use this)."""
    return int(time.time())


def new_id(prefix: str) -> str:
    """Collision-resistant identifier such as ``ord_1a2b3c...``."""
    return f"{prefix}_{secrets.token_hex(12)}"


def iso(ts: int | None) -> str | None:
    """Render an epoch-second timestamp as ISO-8601 UTC (``...Z``)."""
    if ts is None:
        return None
    return datetime.fromtimestamp(int(ts), tz=timezone.utc).isoformat().replace("+00:00", "Z")