"""FastAPI application factory."""

from __future__ import annotations

from fastapi import FastAPI, Request
from fastapi.encoders import jsonable_encoder
from fastapi.exceptions import RequestValidationError
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import JSONResponse

from ..config import Settings
from ..errors import AppError
from . import (
    routes_auth,
    routes_payments,
    routes_project_credits,
    routes_recharge,
    routes_wallet,
)
from .deps import Services, build_services

ROUTERS = (
    routes_auth.router,
    routes_wallet.router,
    routes_recharge.router,
    routes_payments.router,
    routes_project_credits.router,
)


def create_app(settings: Settings | None = None, *, services: Services | None = None) -> FastAPI:
    settings = settings or Settings.from_env()
    container = services or build_services(settings)

    app = FastAPI(
        title="QIDI Payment Sandbox",
        version="0.1.0",
        summary="Sandboxed recharge, credit ledger and project-credit reservations.",
        docs_url="/docs" if settings.is_sandbox else None,
        redoc_url=None,
    )
    app.state.settings = settings
    app.state.services = container

    # 显式白名单 CORS：充值网页(8787 / pay.qidiai.ltd)跨域直连 API 时需要
    # 携带 HttpOnly 会话 Cookie + X-CSRF-Token / Idempotency-Key。
    # 不在白名单的 Origin 不会拿到 Access-Control-Allow-* 响应头；变更请求
    # 还会被 get_principal 的 Origin 校验以 403 拦下（双保险）。
    app.add_middleware(
        CORSMiddleware,
        allow_origins=list(settings.cors_allowed_origins),
        allow_credentials=True,
        allow_methods=["GET", "HEAD", "POST", "OPTIONS"],
        allow_headers=[
            "Accept",
            "Authorization",
            "Content-Type",
            "Idempotency-Key",
            "X-CSRF-Token",
        ],
        max_age=600,
    )

    for router in ROUTERS:
        app.include_router(router)

    app.add_exception_handler(AppError, _app_error_handler)  # type: ignore[arg-type]
    app.add_exception_handler(  # type: ignore[arg-type]
        RequestValidationError, _validation_error_handler
    )

    @app.get("/v1/health", tags=["ops"])
    def health() -> dict[str, object]:
        return {
            "status": "ok",
            "env": settings.env,
            "provider": settings.payment_provider,
            "mock_endpoints": settings.mock_endpoints_enabled,
        }

    return app


async def _app_error_handler(request: Request, exc: AppError) -> JSONResponse:
    return JSONResponse({"error": exc.to_dict()}, status_code=exc.status_code)


async def _validation_error_handler(
    request: Request, exc: RequestValidationError
) -> JSONResponse:
    return JSONResponse(
        {
            "error": {
                "code": "validation_error",
                "message": "Request validation failed",
                "details": jsonable_encoder(exc.errors()),
            }
        },
        status_code=422,
    )