"""QIDI payment sandbox: recharge orders, credit ledger, project reservations.

The package is import-safe without any merchant SDK; only the adapters in
:mod:`payment_sandbox.providers.alipay` / ``.wechat`` import the official SDKs,
and only lazily on first use.
"""

from __future__ import annotations

__all__ = ["__version__", "create_app"]

__version__ = "0.1.0"


def create_app(*args, **kwargs):  # pragma: no cover - thin re-export
    from .api.app import create_app as _create_app

    return _create_app(*args, **kwargs)