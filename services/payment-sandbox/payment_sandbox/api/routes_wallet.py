"""Wallet endpoint."""

from __future__ import annotations

from fastapi import APIRouter, Depends

from ..auth import Principal
from ..schemas import WalletResponse
from .deps import Services, get_principal, get_services

router = APIRouter(prefix="/v1", tags=["wallet"])


@router.get("/wallet", response_model=WalletResponse)
def read_wallet(
    principal: Principal = Depends(get_principal),
    services: Services = Depends(get_services),
) -> WalletResponse:
    return services.wallet.get(principal.user_id)