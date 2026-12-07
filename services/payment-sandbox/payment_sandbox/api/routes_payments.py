"""Gateway callback endpoints and the sandbox-only mock confirm endpoint."""

from __future__ import annotations

import json

from fastapi import APIRouter, Depends, Request
from fastapi.responses import JSONResponse, PlainTextResponse

from ..auth import Principal
from ..errors import CallbackVerificationError, ConflictError, NotFoundError
from ..schemas import MockConfirmRequest, MockConfirmResponse
from .deps import Services, get_principal, get_services

router = APIRouter(prefix="/v1/payments", tags=["payments"])

ALIPAY_ACK = "success"
ALIPAY_REJECT = "failure"


@router.post("/callbacks/alipay", include_in_schema=True)
async def alipay_callback(
    request: Request, services: Services = Depends(get_services)
) -> PlainTextResponse:
    """Alipay asynchronous notification (form-encoded, RSA2 signed)."""
    body = await request.body()
    try:
        services.callbacks.handle("alipay", body, dict(request.headers))
    except CallbackVerificationError as exc:
        # Alipay retries until it sees the literal "success" body.
        return PlainTextResponse(ALIPAY_REJECT, status_code=400, headers={"x-error": str(exc)})
    except NotFoundError:
        return PlainTextResponse(ALIPAY_REJECT, status_code=404)
    return PlainTextResponse(ALIPAY_ACK)


@router.post("/callbacks/wechat", include_in_schema=True)
async def wechat_callback(
    request: Request, services: Services = Depends(get_services)
) -> JSONResponse:
    """WeChat Pay v3 notification (JSON with signature headers)."""
    body = await request.body()
    try:
        services.callbacks.handle("wechat", body, dict(request.headers))
    except CallbackVerificationError as exc:
        return JSONResponse(
            {"code": "FAIL", "message": str(exc)}, status_code=400
        )
    except NotFoundError:
        return JSONResponse({"code": "FAIL", "message": "provider not enabled"}, status_code=404)
    return JSONResponse({"code": "SUCCESS", "message": "OK"})


@router.post("/mock/confirm", response_model=MockConfirmResponse)
def mock_confirm(
    payload: MockConfirmRequest,
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> MockConfirmResponse:
    """Sandbox only: simulate the shopper completing (or failing) the payment.

    The endpoint reuses the signed checkout token, so it exercises the exact
    same verification and crediting path as a real gateway callback.
    """
    if not services.settings.mock_endpoints_enabled:
        raise NotFoundError("Mock payment endpoints are disabled")

    order = services.orders.get_order(principal.user_id, payload.order_id)
    token = _checkout_token(services, order.id, principal.user_id)
    body = json.dumps({"token": token, "outcome": payload.outcome}).encode("utf-8")
    outcome = services.callbacks.handle("mock", body, {})

    refreshed = services.orders.get_order(principal.user_id, order.id)
    wallet = services.wallet.get(principal.user_id)
    return MockConfirmResponse(
        order_id=order.id,
        outcome=outcome.outcome,
        order_status=refreshed.status,
        duplicate=outcome.duplicate,
        usage_credits=outcome.credited_usage_credits,
        project_credits=outcome.credited_project_credits,
        wallet=wallet,
    )


def _checkout_token(services: Services, order_id: str, user_id: str) -> str:
    row = services.db.fetch_one(
        "SELECT checkout_payload FROM recharge_orders WHERE id = ? AND user_id = ?",
        (order_id, user_id),
    )
    if row is None:  # pragma: no cover - caller already resolved the order
        raise NotFoundError("Order not found")
    raw = row["checkout_payload"]
    if not raw:
        raise ConflictError("Order has no checkout payload")
    try:
        token = json.loads(raw).get("token")
    except json.JSONDecodeError as exc:  # pragma: no cover - written by us
        raise ConflictError("Order checkout payload is corrupt") from exc
    if not isinstance(token, str) or not token:
        raise ConflictError("Order was not created with the mock provider")
    return token