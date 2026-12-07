#!/usr/bin/env python3
"""本地同源充值沙箱：单端口 8787 = 静态充值网页 + `/api` 反代到 payment-sandbox。

为什么需要它：
- 充值网页默认请求同源 `/api`，HttpOnly 会话 Cookie 不需要跨域即可生效；
- `services/payment-sandbox` 默认监听 `127.0.0.1:8088`，本脚本在 8787 上把
  `/api/v1/...` 去掉 `/api` 前缀后转发过去，浏览器只看到 8787 一个源；
- 与生产 nginx 的 `/api/` 反代行为一致，避免本地用两个端口踩 CORS。

用法：
    python services/payment-sandbox/scripts/serve-sandbox.py
    # 另开终端启动支付服务：
    python -m payment_sandbox.main --env-file services/payment-sandbox/.env

可选参数：
    --host 127.0.0.1       监听地址
    --port 8787            网页端口（生产子域同款端口）
    --api http://127.0.0.1:8088   payment-sandbox 基址
    --web-root website/qidi-pay   静态站点目录

只依赖 Python 标准库，不需要安装任何额外包。
"""

from __future__ import annotations

import argparse
import json
import mimetypes
import sys
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

REPO_ROOT = Path(__file__).resolve().parents[3]
DEFAULT_WEB_ROOT = REPO_ROOT / "website" / "qidi-pay"
DEFAULT_API_URL = "http://127.0.0.1:8088"

# 目录式 URL（/login、/success）直接返回对应 index.html，不做 301：
# /success?order_id=... 的查询串不能在跳转中丢失。登录票据走 fragment，
# 本来就不会发给服务器，这里只保证路径可达。
DIRECT_INDEX = {
    "/": "index.html",
    "/index.html": "index.html",
    "/login": "login/index.html",
    "/login/": "login/index.html",
    "/success": "success/index.html",
    "/success/": "success/index.html",
}

# 逐跳头不能转发（RFC 7230 §6.1）。
HOP_BY_HOP = {
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
}

STATIC_CONTENT_TYPES = {
    ".html": "text/html; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".mjs": "text/javascript; charset=utf-8",
    ".json": "application/json; charset=utf-8",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".ico": "image/x-icon",
}


class SandboxServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(
        self,
        address: tuple[str, int],
        web_root: Path,
        api_host: str,
        api_port: int,
        api_scheme: str,
    ) -> None:
        self.web_root = web_root.resolve()
        self.api_host = api_host
        self.api_port = api_port
        self.api_scheme = api_scheme
        super().__init__(address, SandboxHandler)


class SandboxHandler(BaseHTTPRequestHandler):
    server_version = "QidiRechargeSandbox/1.0"

    # ---- 路由 ---------------------------------------------------------
    def do_GET(self) -> None:  # noqa: N802 (http.server API)
        self._route("GET")

    def do_HEAD(self) -> None:  # noqa: N802
        self._route("HEAD")

    def do_POST(self) -> None:  # noqa: N802
        self._route("POST")

    def do_OPTIONS(self) -> None:  # noqa: N802
        self._route("OPTIONS")

    def _route(self, method: str) -> None:
        parts = urlsplit(self.path)
        raw_path = parts.path or "/"
        if raw_path == "/api" or raw_path.startswith("/api/"):
            self._proxy(method, parts)
            return
        if method not in {"GET", "HEAD"}:
            self.send_error(405, "static site only accepts GET/HEAD")
            return
        self._serve_static(method, raw_path)

    # ---- 静态站点 ------------------------------------------------------
    def _serve_static(self, method: str, raw_path: str) -> None:
        relative = DIRECT_INDEX.get(raw_path)
        if relative is None:
            relative = raw_path.lstrip("/")
        candidate = (self.server.web_root / relative).resolve()
        if (
            not candidate.is_relative_to(self.server.web_root)
            or not candidate.is_file()
        ):
            self.send_error(404, "not found")
            return

        body = candidate.read_bytes()
        content_type = STATIC_CONTENT_TYPES.get(candidate.suffix.lower())
        if content_type is None:
            content_type = mimetypes.guess_type(candidate.name)[0] or "application/octet-stream"
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        # HTML 不缓存，避免旧的票据页/结果页被浏览器复用。
        if content_type.startswith("text/html"):
            self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.end_headers()
        if method != "HEAD":
            self.wfile.write(body)

    # ---- /api 反代 -----------------------------------------------------
    def _proxy(self, method: str, parts) -> None:
        target = parts.path[len("/api") :] or "/"
        if parts.query:
            target = f"{target}?{parts.query}"

        length_header = self.headers.get("Content-Length")
        body = None
        if length_header:
            try:
                body = self.rfile.read(int(length_header))
            except ValueError:
                self.send_error(400, "invalid Content-Length")
                return

        headers = {}
        for key, value in self.headers.items():
            lowered = key.lower()
            if lowered in HOP_BY_HOP or lowered == "host":
                continue
            headers[key] = value

        connection_cls = (
            HTTPConnection if self.server.api_scheme == "http" else None
        )
        if connection_cls is None:
            self._send_json(
                502,
                {
                    "error": {
                        "code": "sandbox_proxy_https_unsupported",
                        "message": "serve-sandbox 只做本地 http 反代；生产请用 nginx。",
                    }
                },
            )
            return

        connection = connection_cls(
            self.server.api_host, self.server.api_port, timeout=30
        )
        try:
            connection.request(method, target, body=body, headers=headers)
            response = connection.getresponse()
            payload = response.read()
        except OSError as exc:
            self._send_json(
                502,
                {
                    "error": {
                        "code": "sandbox_api_unreachable",
                        "message": (
                            f"无法连接 payment-sandbox {self.server.api_host}:"
                            f"{self.server.api_port}（{exc}）。请先在 "
                            "services/payment-sandbox 下启动 "
                            "`python -m payment_sandbox.main --env-file .env`。"
                        ),
                    }
                },
            )
            return
        finally:
            connection.close()

        self.send_response(response.status)
        for key, value in response.getheaders():
            lowered = key.lower()
            if lowered in HOP_BY_HOP or lowered in {"content-length", "server", "date"}:
                continue
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        if method != "HEAD":
            self.wfile.write(payload)

    def _send_json(self, status: int, document: dict) -> None:
        payload = json.dumps(document, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    # ---- 日志：只记方法与路径，不记 query（订单号等参数不进终端历史）----
    def log_request(self, code="-", size="-") -> None:
        path = urlsplit(self.path).path
        sys.stderr.write(
            f"[serve-sandbox] {self.command} {path} -> {code}\n"
        )


def _parse_api_url(raw: str) -> tuple[str, str, int]:
    parts = urlsplit(raw)
    if parts.scheme not in {"http", "https"}:
        raise SystemExit(f"--api 只支持 http/https，收到: {raw}")
    host = parts.hostname
    if not host:
        raise SystemExit(f"--api 缺少主机名: {raw}")
    port = parts.port or (443 if parts.scheme == "https" else 80)
    return parts.scheme, host, port


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(
        description="Recharge website + /api reverse proxy on one origin."
    )
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8787)
    parser.add_argument("--api", default=DEFAULT_API_URL)
    parser.add_argument(
        "--web-root",
        default=str(DEFAULT_WEB_ROOT),
        help="website/qidi-pay 目录（默认按仓库位置推断）",
    )
    args = parser.parse_args(argv)

    web_root = Path(args.web_root).resolve()
    if not (web_root / "index.html").is_file():
        raise SystemExit(f"--web-root 下缺少 index.html: {web_root}")

    scheme, api_host, api_port = _parse_api_url(args.api)
    server = SandboxServer(
        (args.host, args.port), web_root, api_host, api_port, scheme
    )
    print(
        f"[serve-sandbox] 网页: http://{args.host}:{args.port}/  "
        f"(root={web_root})",
        file=sys.stderr,
    )
    print(
        f"[serve-sandbox] /api -> {scheme}://{api_host}:{api_port}",
        file=sys.stderr,
    )
    print(
        "[serve-sandbox] GUI 配置: QIDI_PAYMENT_WEB_URL="
        f"http://{args.host}:{args.port}  QIDI_PAYMENT_API_URL="
        f"{scheme}://{api_host}:{api_port}",
        file=sys.stderr,
    )
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()