"""Authentication: bootstrap identity, one-time tickets, cookie sessions.

Flow (as used by the desktop GUI):

1. ``POST /v1/auth/ticket`` with the user's API credential (mock token in
   sandbox, JWT in production) returns a short-lived single-use ticket.
   Only the SHA-256 of the ticket is stored.
2. ``POST /v1/auth/exchange`` redeems the ticket for an HttpOnly session
   cookie plus a CSRF token. The cookie value is signed with itsdangerous and
   the session row itself is revocable server side.

Separating ticket from session keeps the bearer credential out of the browser
and out of any redirect URL.
"""

from __future__ import annotations

import hashlib
import hmac
import secrets
from dataclasses import dataclass
from typing import Any, Literal

from itsdangerous import BadSignature, SignatureExpired, URLSafeTimedSerializer

from .config import Settings
from .errors import AuthError, ConfigError
from .db import Database
from .utils import now_ts

SESSION_SALT = "payment-sandbox-session"

PrincipalMethod = Literal["bearer", "session"]


@dataclass(frozen=True)
class Principal:
    user_id: str
    method: PrincipalMethod
    session_id: str | None = None
    csrf_token: str | None = None


@dataclass(frozen=True)
class SessionGrant:
    session_id: str
    cookie_value: str
    csrf_token: str
    expires_at: int


def _hash_ticket(raw: str) -> str:
    return hashlib.sha256(raw.encode("utf-8")).hexdigest()


class AuthService:
    def __init__(self, settings: Settings, db: Database) -> None:
        self._settings = settings
        self._db = db
        self._serializer = URLSafeTimedSerializer(settings.session_secret, salt=SESSION_SALT)
        self._jwk_client: Any = None

    # -- bearer identity -----------------------------------------------------
    def authenticate_bearer(self, authorization: str | None, mock_user: str | None) -> Principal:
        if not authorization or not authorization.lower().startswith("bearer "):
            raise AuthError("Missing bearer credential")
        token = authorization[7:].strip()
        if not token:
            raise AuthError("Empty bearer credential")

        if self._settings.auth_mode == "mock":
            if not hmac.compare_digest(token, self._settings.sandbox_api_token):
                raise AuthError("Invalid sandbox token")
            requested = (mock_user or "").strip()
            user_id = requested or self._settings.default_mock_user
            if not _valid_user_id(user_id):
                raise AuthError("Invalid X-Mock-User value")
            return Principal(user_id=user_id, method="bearer")

        claims = self._decode_jwt(token)
        subject = claims.get("sub")
        if not isinstance(subject, str) or not _valid_user_id(subject):
            raise AuthError("JWT subject is missing or malformed")
        return Principal(user_id=subject, method="bearer")

    def _decode_jwt(self, token: str) -> dict[str, Any]:
        import jwt as pyjwt  # imported lazily to keep sandbox startup light

        options = {"require": ["exp", "sub"]}
        kwargs: dict[str, Any] = {
            "algorithms": list(self._settings.jwt_algorithms),
            "options": options,
        }
        if self._settings.jwt_audience:
            kwargs["audience"] = self._settings.jwt_audience
        if self._settings.jwt_issuer:
            kwargs["issuer"] = self._settings.jwt_issuer

        try:
            if self._settings.jwt_jwks_url:
                if self._jwk_client is None:
                    self._jwk_client = pyjwt.PyJWKClient(self._settings.jwt_jwks_url)
                signing_key = self._jwk_client.get_signing_key_from_jwt(token)
                return pyjwt.decode(token, signing_key.key, **kwargs)
            key = self._settings.jwt_public_key or self._settings.jwt_secret
            if not key:
                raise ConfigError("No JWT verification key configured")
            return pyjwt.decode(token, key, **kwargs)
        except ConfigError:
            raise
        except Exception as exc:  # PyJWTError and transport failures alike
            raise AuthError(f"Invalid bearer token: {exc}") from exc

    # -- tickets -------------------------------------------------------------
    def issue_ticket(self, user_id: str) -> tuple[str, int]:
        raw = secrets.token_urlsafe(32)
        issued = now_ts()
        expires_at = issued + self._settings.ticket_ttl_seconds
        with self._db.transaction() as conn:
            conn.execute(
                "INSERT INTO auth_tickets (ticket_hash, user_id, created_at, expires_at, used_at)"
                " VALUES (?, ?, ?, ?, NULL)",
                (_hash_ticket(raw), user_id, issued, expires_at),
            )
            # Opportunistic cleanup; keeps the table bounded without a cron job.
            conn.execute(
                "DELETE FROM auth_tickets WHERE expires_at < ?", (issued - 86400,)
            )
        return raw, expires_at

    def redeem_ticket(self, raw_ticket: str) -> str:
        digest = _hash_ticket(raw_ticket.strip())
        current = now_ts()
        with self._db.transaction() as conn:
            row = conn.execute(
                "SELECT user_id, expires_at, used_at FROM auth_tickets WHERE ticket_hash = ?",
                (digest,),
            ).fetchone()
            if row is None or row["used_at"] is not None or row["expires_at"] <= current:
                raise AuthError("Ticket is invalid, expired or already used")
            updated = conn.execute(
                "UPDATE auth_tickets SET used_at = ? WHERE ticket_hash = ? AND used_at IS NULL",
                (current, digest),
            )
            if updated.rowcount != 1:  # pragma: no cover - BEGIN IMMEDIATE guards this
                raise AuthError("Ticket is invalid, expired or already used")
            return str(row["user_id"])

    # -- sessions ------------------------------------------------------------
    def create_session(self, user_id: str) -> SessionGrant:
        session_id = f"ses_{secrets.token_urlsafe(24)}"
        csrf_token = secrets.token_urlsafe(24)
        issued = now_ts()
        expires_at = issued + self._settings.session_ttl_seconds
        cookie_value = self._serializer.dumps({"sid": session_id})
        with self._db.transaction() as conn:
            conn.execute(
                "INSERT INTO sessions (id, user_id, csrf_token, created_at, expires_at, revoked_at)"
                " VALUES (?, ?, ?, ?, ?, NULL)",
                (session_id, user_id, csrf_token, issued, expires_at),
            )
            conn.execute("DELETE FROM sessions WHERE expires_at < ?", (issued - 86400,))
        return SessionGrant(
            session_id=session_id,
            cookie_value=cookie_value,
            csrf_token=csrf_token,
            expires_at=expires_at,
        )

    def resolve_session(self, cookie_value: str | None) -> Principal | None:
        if not cookie_value:
            return None
        try:
            data = self._serializer.loads(
                cookie_value, max_age=self._settings.session_ttl_seconds
            )
        except (BadSignature, SignatureExpired):
            return None
        session_id = data.get("sid") if isinstance(data, dict) else None
        if not isinstance(session_id, str) or not session_id:
            return None
        row = self._db.fetch_one(
            "SELECT user_id, csrf_token, expires_at, revoked_at FROM sessions WHERE id = ?",
            (session_id,),
        )
        if row is None or row["revoked_at"] is not None or row["expires_at"] <= now_ts():
            return None
        return Principal(
            user_id=str(row["user_id"]),
            method="session",
            session_id=session_id,
            csrf_token=str(row["csrf_token"]),
        )

    def revoke_session(self, session_id: str) -> None:
        with self._db.transaction() as conn:
            conn.execute(
                "UPDATE sessions SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
                (now_ts(), session_id),
            )


def _valid_user_id(value: str) -> bool:
    return 1 <= len(value) <= 128 and all(
        char.isalnum() or char in "._:@-+" for char in value
    )