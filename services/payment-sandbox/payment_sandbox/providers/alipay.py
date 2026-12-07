"""Alipay adapter (official ``alipay-sdk-python``).

Structure only: the SDK is imported lazily, so this module can be imported (and
unit tested with a fake client) on a machine where the merchant SDK is not
installed. Nothing here opens a network connection unless a request is made
through the real SDK client.
"""

from __future__ import annotations

from typing import Any, Mapping
from urllib.parse import parse_qsl

from ..config import AlipaySettings
from ..errors import CallbackVerificationError, ProviderError
from ..utils import now_ts
from .base import (
    CallbackEvent,
    CheckoutRequest,
    CheckoutResult,
    ProviderNotConfigured,
    QueryResult,
    RefundResult,
    cents_to_yuan,
    yuan_to_cents,
)

# Alipay trade_status -> normalised status. WAIT_BUYER_PAY and anything unknown
# is treated as "not final" and returns None.
TRADE_STATUS_MAP = {
    "TRADE_SUCCESS": "paid",
    "TRADE_FINISHED": "paid",
    "TRADE_CLOSED": "failed",
}
ALIPAY_SUCCESS_CODE = "10000"


class AlipayProvider:
    name = "alipay"

    def __init__(self, settings: AlipaySettings, *, client: Any | None = None) -> None:
        self._settings = settings
        self._client = client

    # -- construction --------------------------------------------------------
    def _gateway(self) -> Any:
        if self._client is None:
            try:
                from alipay import AliPay  # type: ignore[import-not-found]
            except ImportError as exc:  # pragma: no cover - depends on env
                raise ProviderNotConfigured(
                    "alipay-sdk-python is not installed; run "
                    '`pip install "alipay-sdk-python>=3.3,<4"`'
                ) from exc
            self._client = AliPay(
                appid=self._settings.app_id,
                app_notify_url=self._settings.notify_url,
                app_private_key_string=self._settings.app_private_key,
                alipay_public_key_string=self._settings.alipay_public_key,
                sign_type="RSA2",
                debug=self._settings.debug,
            )
        return self._client

    # -- gateway surface -----------------------------------------------------
    def create_checkout(self, request: CheckoutRequest) -> CheckoutResult:
        minutes = max(1, (request.expires_at - now_ts()) // 60)
        params = {
            "out_trade_no": request.order_id,
            "total_amount": cents_to_yuan(request.amount_cents),
            "subject": request.subject,
            "notify_url": self._settings.notify_url,
            "timeout_express": f"{minutes}m",
        }
        if request.return_url or self._settings.return_url:
            params["return_url"] = request.return_url or self._settings.return_url
        try:
            order_string = self._gateway().api_alipay_trade_page_pay(**params)
        except ProviderNotConfigured:
            raise
        except Exception as exc:
            raise ProviderError(f"Alipay checkout creation failed: {exc}") from exc
        return CheckoutResult(
            provider=self.name,
            kind="redirect",
            provider_order_id=request.order_id,
            payload={
                "url": f"{self._settings.gateway}?{order_string}",
                "method": "GET",
                "gateway": self._settings.gateway,
            },
        )

    def verify_callback(self, body: bytes, headers: Mapping[str, str]) -> CallbackEvent:
        fields = dict(
            parse_qsl(body.decode("utf-8", errors="replace"), keep_blank_values=True)
        )
        signature = fields.pop("sign", None)
        fields.pop("sign_type", None)
        if not signature:
            raise CallbackVerificationError("Alipay notification is not signed")
        try:
            verified = bool(self._gateway().verify(fields, signature))
        except ProviderNotConfigured:
            raise
        except Exception as exc:
            raise CallbackVerificationError(f"Alipay signature check failed: {exc}") from exc
        if not verified:
            raise CallbackVerificationError("Alipay signature verification failed")

        trade_status = fields.get("trade_status", "")
        status = TRADE_STATUS_MAP.get(trade_status)
        if status is None:
            raise CallbackVerificationError(f"Unhandled Alipay trade_status: {trade_status!r}")
        try:
            amount_cents = yuan_to_cents(fields.get("total_amount", ""))
        except ValueError as exc:
            raise CallbackVerificationError(f"Alipay total_amount invalid: {exc}") from exc

        order_id = fields.get("out_trade_no", "")
        trade_no = fields.get("trade_no")
        if not order_id:
            raise CallbackVerificationError("Alipay notification has no out_trade_no")
        event_id = fields.get("notify_id") or f"{trade_no or order_id}:{trade_status}"
        return CallbackEvent(
            provider=self.name,
            event_id=event_id,
            order_id=order_id,
            status=status,
            amount_cents=amount_cents,
            currency="CNY",
            provider_order_id=trade_no,
            merchant_id=fields.get("app_id") or self._settings.app_id,
            raw=body.decode("utf-8", errors="replace"),
        )

    def query_order(self, order_id: str, provider_order_id: str | None = None) -> QueryResult:
        try:
            response = self._gateway().api_alipay_trade_query(out_trade_no=order_id)
        except Exception as exc:
            raise ProviderError(f"Alipay query failed: {exc}") from exc
        status = TRADE_STATUS_MAP.get(response.get("trade_status", ""), "pending")
        amount = response.get("total_amount")
        return QueryResult(
            provider=self.name,
            order_id=order_id,
            status=status,
            amount_cents=yuan_to_cents(amount) if amount else None,
            provider_order_id=response.get("trade_no", provider_order_id),
        )

    def refund(
        self,
        order_id: str,
        provider_order_id: str | None,
        amount_cents: int,
        reason: str | None = None,
    ) -> RefundResult:
        params = {
            "out_trade_no": order_id,
            "refund_amount": cents_to_yuan(amount_cents),
            "out_request_no": f"rf_{order_id}",
        }
        if reason:
            params["refund_reason"] = reason
        try:
            response = self._gateway().api_alipay_trade_refund(**params)
        except Exception as exc:
            raise ProviderError(f"Alipay refund failed: {exc}") from exc
        accepted = str(response.get("code", "")) == ALIPAY_SUCCESS_CODE
        return RefundResult(
            provider=self.name,
            order_id=order_id,
            refund_id=str(response.get("trade_no") or provider_order_id or order_id),
            amount_cents=amount_cents,
            accepted=accepted,
        )