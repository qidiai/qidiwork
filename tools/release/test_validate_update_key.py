#!/usr/bin/env python3
"""tools/release/validate-update-key.py 的自测(纯 stdlib,不联网)。

覆盖:合法 RFC 8032 公钥、环境变量缺失/为空、非 base64、长度错误、
URL-safe 字母表、非规范 y 编码、身份点、命令行 --key/--env/退出码。

用法:
    python tools/release/test_validate_update_key.py
全部通过退出码 0;任一失败打印 FAIL 并退出码 1。
"""

from __future__ import annotations

import base64
import importlib.util
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "validate-update-key.py"

spec = importlib.util.spec_from_file_location("validate_update_key", SCRIPT)
validate_update_key = importlib.util.module_from_spec(spec)
spec.loader.exec_module(validate_update_key)  # type: ignore[attr-defined]

# RFC 8032 §7.1 TEST 1 的 Ed25519 公钥(32 字节 raw)。
RFC8032_PUBKEY_RAW = bytes.fromhex(
    "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
)
RFC8032_PUBKEY_B64 = base64.b64encode(RFC8032_PUBKEY_RAW).decode("ascii")
IDENTITY_B64 = base64.b64encode(b"\x01" + b"\x00" * 31).decode("ascii")

CASES = []


def case(fn):
    CASES.append((fn.__name__, fn))
    return fn


@case
def valid_rfc8032_key() -> None:
    ok, message = validate_update_key.validate(RFC8032_PUBKEY_B64)
    assert ok, message
    assert "32" in message


@case
def surrounding_whitespace_tolerated() -> None:
    # PowerShell 里 `$env:X = "..."` 可能带尾随换行,与 Rust 侧的 trim 保持一致。
    ok, message = validate_update_key.validate(f"  {RFC8032_PUBKEY_B64}\n")
    assert ok, message


@case
def missing_env_rejected() -> None:
    ok, message = validate_update_key.validate(None)
    assert not ok
    assert "未设置" in message


@case
def empty_key_rejected() -> None:
    for value in ("", "   "):
        ok, message = validate_update_key.validate(value)
        assert not ok, f"空值不应通过: {value!r}"
        assert "为空" in message


@case
def non_base64_rejected() -> None:
    ok, message = validate_update_key.validate("not-a-base64-key!!")
    assert not ok
    assert "base64" in message


@case
def url_safe_alphabet_rejected() -> None:
    # 把标准表里的 '+' '/' 换成 '-' '_' 后长度仍是 32 字节,但字母表不对。
    raw = b"\xfb" * 32
    url_safe = base64.urlsafe_b64encode(raw).decode("ascii")
    assert url_safe != base64.b64encode(raw).decode("ascii")
    ok, message = validate_update_key.validate(url_safe)
    assert not ok
    assert "base64" in message


@case
def wrong_length_rejected() -> None:
    for raw in (b"\x01" * 31, b"\x01" * 33):
        value = base64.b64encode(raw).decode("ascii")
        ok, message = validate_update_key.validate(value)
        assert not ok, f"{len(raw)} 字节不应通过"
        assert "31" in message or "33" in message


@case
def non_canonical_y_rejected() -> None:
    # y = p 是非规范编码(应等价于 y = 0),字节串本身仍是 32 字节。
    p = 2**255 - 19
    value = base64.b64encode(p.to_bytes(32, "little")).decode("ascii")
    ok, message = validate_update_key.validate(value)
    assert not ok
    assert "非规范" in message


@case
def identity_point_rejected() -> None:
    ok, message = validate_update_key.validate(IDENTITY_B64)
    assert not ok
    assert "身份点" in message


@case
def cli_exit_codes_and_env() -> None:
    env = dict(os.environ)
    env.pop("QIDIWORK_UPDATER_PUBKEY", None)

    missing = subprocess.run(
        [sys.executable, str(SCRIPT)], capture_output=True, text=True, env=env
    )
    assert missing.returncode == 1, missing
    assert "FAIL" in missing.stderr

    env["QIDIWORK_UPDATER_PUBKEY"] = RFC8032_PUBKEY_B64
    good = subprocess.run(
        [sys.executable, str(SCRIPT)], capture_output=True, text=True, env=env
    )
    assert good.returncode == 0, good.stderr
    assert "OK" in good.stdout

    # --env 指定其它变量名;--key 优先于环境变量。
    env["OTHER_UPDATER_PUBKEY"] = RFC8032_PUBKEY_B64
    alias = subprocess.run(
        [sys.executable, str(SCRIPT), "--env", "OTHER_UPDATER_PUBKEY"],
        capture_output=True,
        text=True,
        env=env,
    )
    assert alias.returncode == 0, alias.stderr

    override = subprocess.run(
        [sys.executable, str(SCRIPT), "--key", IDENTITY_B64],
        capture_output=True,
        text=True,
        env=env,
    )
    assert override.returncode == 1
    assert "身份点" in override.stderr


def main() -> int:
    failures = 0
    for name, fn in CASES:
        try:
            fn()
            print(f"PASS {name}")
        except AssertionError as exc:
            failures += 1
            print(f"FAIL {name}: {exc}")
    print(f"{len(CASES) - failures}/{len(CASES)} passed")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())