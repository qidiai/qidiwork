"""Shared FastAPI dependencies and the service container."""

from __future__ import annotations

import hmac
from dataclasses import dataclass

from fastapi import Depends, Request

from ..auth import AuthService, Principal
from ..callbacks import CallbackService
from ..config import Settings
from ..db import Database
from ..errors import ForbiddenError
from ..orders import OrderService
from ..project_credits import ProjectCreditService
from ..providers import PaymentProvider, build_provider
from ..wallet import WalletService

SAFE_METHODS = frozenset({"GET", "HEAD", "OPTIONS"})

MOCK_USER_HEADER = "x-mock-user"
CSRF_HEADER = "x-csrf-token"
IDEMPOTENCY_HEADER = "idempotency-key"


@dataclass(frozen=True)
class Services:
    settings: Settings
    db: Database
    provider: PaymentProvider
    auth: AuthService
    wallet: WalletService
    orders: OrderService
    project_credits: ProjectCreditService
    callbacks: CallbackService


def build_services(settings: Settings, *, db: Database | None = None) -> Services:
    database = db or Database(settings.database_path)
    provider = build_provider(settings)
    wallet = WalletService(database)
    return Services(
        settings=settings,
        db=database,
        provider=provider,
        auth=AuthService(settings, database),
        wallet=wallet,
        orders=OrderService(database, settings, provider),
        project_credits=ProjectCreditService(database, wallet),
        callbacks=CallbackService(database, settings, provider),
    )


def get_services(request: Request) -> Services:
    return request.app.state.services


def get_settings(request: Request) -> Settings:
    return request.app.state.services.settings


def get_principal(
    request: Request, services: Services = Depends(get_services)
) -> Principal:
    """Resolve the caller and enforce anti-CSRF rules for state changes.

    Session cookies are ambient credentials, so mutating requests that ride on
    a session must present the matching ``X-CSRF-Token`` and, when the browser
    supplies an ``Origin`` header, that origin must be allow-listed. Bearer
    requests carry no ambient credential and are exempt.
    """
    cookie = request.cookies.get(services.settings.cookie_name)
    principal = services.auth.resolve_session(cookie) if cookie else None
    if principal is None:
        principal = services.auth.authenticate_bearer(
            request.headers.get("authorization"), request.headers.get(MOCK_USER_HEADER)
        )
    if request.method not in SAFE_METHODS:
        _enforce_mutation_guards(request, principal, services.settings)
    return principal


def _enforce_mutation_guards(
    request: Request, principal: Principal, settings: Settings
) -> None:
    origin = request.headers.get("origin")
    # 生产环境的 cors_allowed_origins 已过滤掉非 https 源，这里与之共用，
    # 保证「CORS 响应头」与「变更请求准入」口径一致。
    if origin and origin not in settings.cors_allowed_origins:
        raise ForbiddenError(f"Origin not allowed: {origin}")
    if principal.method == "session":
        presented = request.headers.get(CSRF_HEADER)
        expected = principal.csrf_token
        if not presented or not expected or not hmac.compare_digest(presented, expected):
            raise ForbiddenError("CSRF token missing or invalid")


def set_session_cookie(response, settings: Settings, *, value: str, max_age: int) -> None:
    response.set_cookie(
        key=settings.cookie_name,
        value=value,
        max_age=max_age,
        httponly=True,
        samesite="lax",
        secure=settings.cookie_secure,
        path="/",
    )