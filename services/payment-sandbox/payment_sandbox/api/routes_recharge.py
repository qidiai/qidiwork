"""Recharge catalogue and order endpoints."""

from __future__ import annotations

from fastapi import APIRouter, Depends, Header, Query, Response

from ..auth import Principal
from ..schemas import (
    CreateOrderRequest,
    CreateOrderResponse,
    OrderListResponse,
    OrderModel,
    PackageListResponse,
)
from .deps import IDEMPOTENCY_HEADER, Services, get_principal, get_services

router = APIRouter(prefix="/v1/recharge", tags=["recharge"])


@router.get("/packages", response_model=PackageListResponse)
def list_packages(services: Services = Depends(get_services)) -> PackageListResponse:
    """Public catalogue: prices are integer cents, credits are integers."""
    settings = services.settings
    return PackageListResponse(currency=settings.currency, items=list(settings.packages))


@router.post("/orders", response_model=CreateOrderResponse)
def create_order(
    payload: CreateOrderRequest,
    response: Response,
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
    idempotency_header: str | None = Header(default=None, alias=IDEMPOTENCY_HEADER),
) -> CreateOrderResponse:
    key = idempotency_header or payload.idempotency_key
    result = services.orders.create_order(
        principal.user_id, payload.package_id, idempotency_key=key
    )
    response.status_code = 201 if result.created else 200
    return CreateOrderResponse(order=result.order, created=result.created)


@router.get("/orders", response_model=OrderListResponse)
def list_orders(
    limit: int = Query(default=20, ge=1, le=100),
    offset: int = Query(default=0, ge=0),
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> OrderListResponse:
    items, has_more = services.orders.list_orders(
        principal.user_id, limit=limit, offset=offset
    )
    return OrderListResponse(items=items, has_more=has_more)


@router.get("/orders/{order_id}", response_model=OrderModel)
def read_order(
    order_id: str,
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> OrderModel:
    return services.orders.get_order(principal.user_id, order_id)


@router.post("/orders/{order_id}/cancel", response_model=OrderModel)
def cancel_order(
    order_id: str,
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> OrderModel:
    return services.orders.cancel_order(principal.user_id, order_id)