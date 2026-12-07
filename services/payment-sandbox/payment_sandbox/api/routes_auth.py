"""Bootstrap authentication endpoints: ticket exchange and session grant."""

from __future__ import annotations

from fastapi import APIRouter, Depends, Response

from ..auth import Principal
from ..schemas import ExchangeRequest, ExchangeResponse, TicketResponse
from ..utils import iso, now_ts
from .deps import Services, get_principal, get_services, set_session_cookie

router = APIRouter(prefix="/v1/auth", tags=["auth"])


@router.post("/ticket", response_model=TicketResponse)
def create_ticket(
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> TicketResponse:
    """Mint a short-lived, single-use ticket for the authenticated user."""
    ticket, expires_at = services.auth.issue_ticket(principal.user_id)
    return TicketResponse(
        ticket=ticket,
        expires_at=iso(expires_at) or "",
        expires_in=max(0, expires_at - now_ts()),
    )


@router.post("/exchange", response_model=ExchangeResponse)
def exchange_ticket(
    payload: ExchangeRequest,
    response: Response,
    services: Services = Depends(get_services),
) -> ExchangeResponse:
    """Redeem a ticket for an HttpOnly session cookie plus a CSRF token."""
    user_id = services.auth.redeem_ticket(payload.ticket)
    grant = services.auth.create_session(user_id)
    set_session_cookie(
        response,
        services.settings,
        value=grant.cookie_value,
        max_age=services.settings.session_ttl_seconds,
    )
    return ExchangeResponse(
        user_id=user_id,
        csrf_token=grant.csrf_token,
        expires_at=iso(grant.expires_at) or "",
    )


@router.post("/logout", status_code=204)
def logout(
    response: Response,
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> None:
    """Revoke the server-side session and drop the cookie."""
    if principal.session_id:
        services.auth.revoke_session(principal.session_id)
    response.delete_cookie(services.settings.cookie_name, path="/")