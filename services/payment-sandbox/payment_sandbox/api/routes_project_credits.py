"""Project credit reservation endpoints."""

from __future__ import annotations

from fastapi import APIRouter, Depends, Response

from ..auth import Principal
from ..schemas import ReservationModel, ReservationResponse, ReserveRequest
from .deps import Services, get_principal, get_services

router = APIRouter(prefix="/v1/project-credits", tags=["project-credits"])


@router.post("/reserve", response_model=ReservationResponse)
def reserve(
    payload: ReserveRequest,
    response: Response,
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> ReservationResponse:
    """Atomically hold one project credit. Replaying ``request_key`` is a no-op."""
    result = services.project_credits.reserve(principal.user_id, payload.request_key)
    response.status_code = 201 if result.created else 200
    return result


@router.post("/{reservation_id}/confirm", response_model=ReservationModel)
def confirm(
    reservation_id: str,
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> ReservationModel:
    return services.project_credits.confirm(principal.user_id, reservation_id)


@router.post("/{reservation_id}/release", response_model=ReservationModel)
def release(
    reservation_id: str,
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> ReservationModel:
    return services.project_credits.release(principal.user_id, reservation_id)