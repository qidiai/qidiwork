"""Mock payment provider.

Simulates a gateway end to end *without any network access*:

* ``create_checkout`` returns a signed token that carries the order id, the
  amount and the currency, so the sandbox confirm endpoint cannot be tricked
  into crediting a different amount.
* ``verify_callback`` decodes that token and maps the requested outcome
  (success / fail / expire) onto the normalised callback event, exactly like a
  real gateway notification would.
* Repeating the same confirm produces the same ``event_id`` and therefore
  exercises the duplicate-callback path in the callback service.
"""

from __future__ import annotations

import hashlib
import json
from typing import Any, Mapping

from itsdangerous import BadSignature, SignatureExpired, URLSafeTimedSerializer

from ..errors import CallbackVerificationError
from ..utils import now_ts
from .base import (
    CallbackEvent,
    CheckoutRequest,
    CheckoutResult,
    QueryResult,
    RefundResult,
)

MOCK_SALT = "mock-checkout"
OUTCOME_TO_STATUS = {"success": "paid", "fail": "failed", "expire": "expired"}


class MockPaymentProvider:
    name = "mock"

    def __init__(
        self,
        *,
        secret: str,
        merchant_id: str = "mock-merchant",
        currency: str = "CNY",
        token_ttl_seconds: int = 1800,
    ) -> None:
        self._serializer = URLSafeTimedSerializer(secret, salt=MOCK_SALT)
        self._merchant_id = merchant_id
        self._currency = currency
        self._ttl = token_ttl_seconds
        self._statuses: dict[str, str] = {}
        self._provider_order_ids: dict[str, str] = {}

    # -- gateway surface -----------------------------------------------------
    def create_checkout(self, request: CheckoutRequest) -> CheckoutResult:
        token = self._serializer.dumps(
            {
                "order_id": request.order_id,
                "amount_cents": request.amount_cents,
                "currency": request.currency,
                "user_id": request.user_id,
            }
        )
        provider_order_id = f"mock_{request.order_id}"
        self._provider_order_ids[request.order_id] = provider_order_id
        self._statuses.setdefault(request.order_id, "pending")
        return CheckoutResult(
            provider=self.name,
            kind="mock",
            provider_order_id=provider_order_id,
            payload={
                "token": token,
                "confirm_path": "/v1/payments/mock/confirm",
                "required_fields": {"order_id": request.order_id, "outcome": "success"},
                "expires_at": request.expires_at,
            },
        )

    def verify_callback(self, body: bytes, headers: Mapping[str, str]) -> CallbackEvent:
        try:
            payload = json.loads(body.decode("utf-8") or "{}")
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise CallbackVerificationError("Mock callback body is not JSON") from exc
        token = payload.get("token")
        if not isinstance(token, str) or not token:
            raise CallbackVerificationError("Mock callback is missing the checkout token")
        try:
            data: dict[str, Any] = self._serializer.loads(token, max_age=self._ttl)
        except SignatureExpired as exc:
            raise CallbackVerificationError("Mock checkout token expired") from exc
        except BadSignature as exc:
            raise CallbackVerificationError("Mock checkout token signature invalid") from exc

        outcome = str(payload.get("outcome", "success")).lower()
        if outcome not in OUTCOME_TO_STATUS:
            raise CallbackVerificationError(f"Unknown mock outcome: {outcome}")
        status = OUTCOME_TO_STATUS[outcome]
        order_id = str(data["order_id"])
        self._statuses[order_id] = status

        event_id = hashlib.sha256(f"{token}:{status}".encode("utf-8")).hexdigest()[:40]
        return CallbackEvent(
            provider=self.name,
            event_id=event_id,
            order_id=order_id,
            status=status,
            amount_cents=int(data["amount_cents"]),
            currency=str(data["currency"]),
            provider_order_id=self._provider_order_ids.get(order_id, f"mock_{order_id}"),
            merchant_id=self._merchant_id,
            paid_at=now_ts() if status == "paid" else None,
            raw=body.decode("utf-8", errors="replace"),
        )

    def query_order(self, order_id: str, provider_order_id: str | None = None) -> QueryResult:
        return QueryResult(
            provider=self.name,
            order_id=order_id,
            status=self._statuses.get(order_id, "pending"),
            provider_order_id=provider_order_id or self._provider_order_ids.get(order_id),
        )

    def refund(
        self,
        order_id: str,
        provider_order_id: str | None,
        amount_cents: int,
        reason: str | None = None,
    ) -> RefundResult:
        refund_id = f"mockrefund_{hashlib.sha256(f'{order_id}:{amount_cents}'.encode()).hexdigest()[:16]}"
        return RefundResult(
            provider=self.name,
            order_id=order_id,
            refund_id=refund_id,
            amount_cents=amount_cents,
            accepted=True,
        )