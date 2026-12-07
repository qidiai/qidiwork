"""ASGI entrypoint and CLI."""

from __future__ import annotations

import argparse
import os

from .api.app import create_app
from .config import Settings, load_env_file


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description="QIDI payment sandbox service")
    parser.add_argument(
        "--env-file",
        default=os.environ.get("ENV_FILE", ".env"),
        help="Optional .env file (existing environment variables win).",
    )
    parser.add_argument("--host", default=None)
    parser.add_argument("--port", type=int, default=None)
    args = parser.parse_args(argv)

    load_env_file(args.env_file)
    settings = Settings.from_env()
    host = args.host or settings.host
    port = args.port or settings.port

    import uvicorn

    uvicorn.run(create_app(settings), host=host, port=port)


if __name__ == "__main__":  # pragma: no cover
    main()