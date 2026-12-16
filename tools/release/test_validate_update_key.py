#!/usr/bin/env python3
"""tools/release/validate-update-key.py 的自测(纯 stdlib,不联网)。

覆盖:合法 RFC 8032 / 生产 Emmi2 公钥、环境变量缺失/为空、非 base64、
内部空白、非规范 base64 填充位、长度错误、URL-safe 字母表、非规范 y 编码
(y=p / p+1 / p+3)、身份点、全部 8 个小阶点(order 2/4/8)、首尾空白裁剪
集合与 Rust `str::trim()` 对齐(U+001C–U+001F 包裹拒绝、Rust 认的 Unicode
空白容忍)、
命令行 --key/--env/退出码。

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

# 生产更新公钥(0.1.15 起,见 docs/ops/updater.md §11)。
PROD_PUBKEY_B64 = "Emmi2NzeKgdGLCy93wHoUgQlJEwtztu4y+lK3SPEebU="

_P = 2**255 - 19
# 非规范 y:y = p+1(7v////...)与 y = p+3(8P////...)。后者约简后是合法非弱点
# y=3,专门证明 y < p 门禁不是靠小阶点检查兜底。
NON_CANONICAL_Y_P1_B64 = base64.b64encode((_P + 1).to_bytes(32, "little")).decode(
    "ascii"
)
NON_CANONICAL_Y_P3_B64 = base64.b64encode((_P + 3).to_bytes(32, "little")).decode(
    "ascii"
)

# 8 阶挠子群:单位元(上面的 IDENTITY_B64)+ 1 个 order 2 + 2 个 order 4 +
# 4 个 order 8 = 8 个点。order 8 样本由非挠曲线点乘基群阶 L 投影得到
# (k=1,3,5,7 倍);order 4 为 y=0、x=±sqrt(-1) 的两个符号编码。
ORDER2_B64 = base64.b64encode((_P - 1).to_bytes(32, "little")).decode("ascii")
ORDER4_B64 = (
    base64.b64encode(bytes(32)).decode("ascii"),
    base64.b64encode(b"\x00" * 31 + b"\x80").decode("ascii"),
)
ORDER8_B64 = (
    "xxdqcD1N2E+6PAt2DRBnDyogU/osOczGTsf9d5KsA3o=",
    "JuiVj8KyJ7BFw/SJ8u+Y8NXfrAXTxjM5sTgCiG1T/AU=",
    "JuiVj8KyJ7BFw/SJ8u+Y8NXfrAXTxjM5sTgCiG1T/IU=",
    "xxdqcD1N2E+6PAt2DRBnDyogU/osOczGTsf9d5KsA/o=",
)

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
def production_emmi2_key_accepted() -> None:
    ok, message = validate_update_key.validate(PROD_PUBKEY_B64)
    assert ok, message
    assert "32" in message


@case
def surrounding_whitespace_tolerated() -> None:
    # PowerShell 里 `$env:X = "..."` 可能带尾随换行,与 Rust 侧的 trim 保持一致。
    ok, message = validate_update_key.validate(f"  {RFC8032_PUBKEY_B64}\n")
    assert ok, message


@case
def rust_trim_whitespace_set_matches_build_rs() -> None:
    # 与 Rust str::trim()(char::is_whitespace,Unicode White_Space)同口径:
    # 25 个码位;U+001C–U+001F 是 Python isspace() 多出来的分隔符,Rust 不裁剪。
    expected = {
        chr(cp)
        for cp in (
            *range(0x09, 0x0E),
            0x20,
            0x85,
            0xA0,
            0x1680,
            *range(0x2000, 0x200B),
            0x2028,
            0x2029,
            0x202F,
            0x205F,
            0x3000,
        )
    }
    assert len(expected) == 25
    assert set(validate_update_key.RUST_WHITESPACE_CHARS) == expected
    for cp in (0x1C, 0x1D, 0x1E, 0x1F):
        assert chr(cp) not in expected

    # 对照:集合内的 Unicode 空白在首尾仍被容忍(与 Rust trim() 一致)。
    for ch in ("\t", "\r\n", "\u00a0", "\u1680", "\u2028", "\u3000"):
        ok, message = validate_update_key.validate(f"{ch}{PROD_PUBKEY_B64}{ch}")
        assert ok, f"Rust 空白 {ch!r} 应被容忍: {message}"


@case
def rust_untrimmed_separator_wrapping_emmi2_rejected() -> None:
    # F-2 残余边界(U+001C–U+001F):Python 默认 strip() 会把它们当空白裁掉,
    # Rust trim() 不会。两侧必须都拒绝,不能 Python 判合法而 build.rs 判非法。
    for cp in (0x1C, 0x1D, 0x1E, 0x1F):
        sep = chr(cp)
        for label, value in (
            ("leading", sep + PROD_PUBKEY_B64),
            ("trailing", PROD_PUBKEY_B64 + sep),
            ("both", sep + PROD_PUBKEY_B64 + sep),
        ):
            ok, message = validate_update_key.validate(value)
            assert not ok, f"U+{cp:04X} {label} 包裹的 Emmi2 不应通过"
            assert "空白" in message, f"U+{cp:04X} {label}: {message}"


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
def internal_whitespace_rejected() -> None:
    value = RFC8032_PUBKEY_B64[:10] + " " + RFC8032_PUBKEY_B64[10:]
    ok, message = validate_update_key.validate(value)
    assert not ok
    assert "空白" in message


@case
def non_canonical_base64_padding_bits_rejected() -> None:
    # 32 字节 base64 的最后一个数据字符带 2 个未使用位;把值改大 1 仍是合法
    # 字符、b64decode 也解出同一串字节,但不是规范编码,必须拒绝。
    alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    idx = alphabet.index(RFC8032_PUBKEY_B64[-2])
    assert idx % 4 == 0, "RFC 8032 样本的尾部位应全 0"
    mutated = RFC8032_PUBKEY_B64[:-2] + alphabet[idx + 1] + "="
    assert base64.b64decode(mutated) == RFC8032_PUBKEY_RAW
    ok, message = validate_update_key.validate(mutated)
    assert not ok
    assert "非规范" in message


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
    # y = p / p+1 / p+3 都是非规范编码,字节串本身仍是 32 字节。
    for value, label in (
        (base64.b64encode(_P.to_bytes(32, "little")).decode("ascii"), "y=p"),
        (NON_CANONICAL_Y_P1_B64, "y=p+1"),
        (NON_CANONICAL_Y_P3_B64, "y=p+3"),
    ):
        ok, message = validate_update_key.validate(value)
        assert not ok, f"{label} 不应通过"
        assert "非规范" in message, f"{label}: {message}"


@case
def identity_point_rejected() -> None:
    ok, message = validate_update_key.validate(IDENTITY_B64)
    assert not ok
    assert "身份点" in message


@case
def non_canonical_x_sign_rejected() -> None:
    # y = 1 时 x 只能为 0,符号位必须为 0;把最高位置 1 是非规范编码。
    value = base64.b64encode(b"\x01" + b"\x00" * 30 + b"\x80").decode("ascii")
    ok, message = validate_update_key.validate(value)
    assert not ok
    assert "符号位" in message, message


@case
def small_order_2_4_8_points_rejected() -> None:
    # 身份点之外的全部 7 个挠点(8 阶挠子群共 8 个点)。
    ok, message = validate_update_key.validate(ORDER2_B64)
    assert not ok, "order 2 不应通过"
    assert "弱密钥" in message, message
    for value in ORDER4_B64:
        ok, message = validate_update_key.validate(value)
        assert not ok, f"order 4 不应通过: {value}"
        assert "弱密钥" in message, message
    for value in ORDER8_B64:
        ok, message = validate_update_key.validate(value)
        assert not ok, f"order 8 不应通过: {value}"
        assert "弱密钥" in message, message


@case
def torsion_samples_cover_eight_distinct_points() -> None:
    # 防止样本重复导致漏测:8 个编码互不相同,且都解出 32 字节。
    torsions = (
        IDENTITY_B64,
        ORDER2_B64,
        *ORDER4_B64,
        *ORDER8_B64,
    )
    assert len(set(torsions)) == 8
    for value in torsions:
        assert len(base64.b64decode(value)) == 32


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

    # 1C 分隔符包裹必须失败(不能因 Python strip() 默认行为而放行,否则
    # 校验器会放行 build.rs 拒绝的公钥)。
    env["QIDIWORK_UPDATER_PUBKEY"] = "\x1c" + RFC8032_PUBKEY_B64
    wrapped = subprocess.run(
        [sys.executable, str(SCRIPT)], capture_output=True, text=True, env=env
    )
    assert wrapped.returncode == 1, wrapped
    assert "FAIL" in wrapped.stderr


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
