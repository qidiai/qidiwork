#!/usr/bin/env python3
"""发布前预检 `QIDIWORK_UPDATER_PUBKEY`(更新包验签公钥)。

与客户端契约(gui/src-tauri/src/updater.rs 的 verify_ed25519)对齐:
  - 公钥 = 标准 base64(解码后 **32 字节** Ed25519 raw 公钥);
  - 编译期经 `option_env!("QIDIWORK_UPDATER_PUBKEY")` 注入,为空则跳过验签。

本脚本在 build_release.ps1 最前面执行,拦下会让"发布出去的客户端永远验签
失败 / 静默降级为不验签"的错误:
  1. 环境变量缺失或为空(客户端会降级为不验签,而不是报错);
  2. 不是规范标准 base64(拒绝内部空白、URL-safe 字母表、非规范填充位/填充);
  3. 解码后不是 32 字节;
  4. 不是合法的 Ed25519 压缩点(y >= 2^255-19 非规范、模平方无解、
     x 符号位与解不一致);
  5. 公钥是小阶点/弱公钥(身份点或 order 2/4/8,即 8*P == O)。

门禁口径与 gui/src-tauri/build.rs 的 validate_pubkey 一致;首尾空白只裁剪
Rust `str::trim()` 的 Unicode White_Space 集合(共 25 个码位,不含
U+001C–U+001F 这四个分隔符——Python 的 str.strip() 默认会把它们当空白,
那样两侧的接受/拒绝集合就不一致)。

用法:
    python tools/release/validate-update-key.py                 # 读环境变量
    python tools/release/validate-update-key.py --key <b64>     # 直接给值
    python tools/release/validate-update-key.py --env OTHER_ENV

成功打印 `OK: ...` 并返回 0;失败打印 `FAIL: ...` 到 stderr 并返回 1。
纯 stdlib,不依赖 cryptography(构建机未装 Python 包也能跑)。
"""

from __future__ import annotations

import argparse
import base64
import binascii
import os
import sys

ENV_NAME = "QIDIWORK_UPDATER_PUBKEY"
KEY_LEN = 32

# Rust `str::trim()`(即 char::is_whitespace,Unicode White_Space)裁剪的码位。
# 与 Python 无参 str.strip() 的唯一差异是 U+001C–U+001F:Python 的
# str.isspace() 把这四个分隔符也算空白,而 Rust 不算。这里显式列出,保证
# 校验器与 build.rs 的接受/拒绝集合逐字符一致。
RUST_WHITESPACE_CHARS = (
    "\u0009\u000a\u000b\u000c\u000d"  # TAB / LF / VT / FF / CR
    "\u0020"  # SPACE
    "\u0085\u00a0\u1680"  # NEL / NO-BREAK SPACE / OGHAM SPACE MARK
    "\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a"
    "\u2028\u2029\u202f\u205f\u3000"
)

# Ed25519 域参数(curve25519: y^2 = x^2 + 1 + d*x^2*y^2, p = 2^255 - 19)。
_P = 2**255 - 19
_D = (-121665 * pow(121666, _P - 2, _P)) % _P
_SQRT_M1 = pow(2, (_P - 1) // 4, _P)

# ---- 8 阶挠子群判定(扩展坐标,纯 stdlib) ----
# 曲线: -x^2 + y^2 = 1 + d*x^2*y^2(a = -1)。
# 扩展坐标 (X:Y:Z:T) 满足 x = X/Z、y = Y/Z、T = X*Y/Z;
# 加法用 a = -1 的完备公式,可直接用于倍点。


def _edwards_add(p1: tuple[int, int, int, int], p2: tuple[int, int, int, int]):
    """扩展坐标下的 twisted Edwards 点加法(a = -1 完备公式)。"""
    x1, y1, z1, t1 = p1
    x2, y2, z2, t2 = p2
    a = ((y1 - x1) * (y2 - x2)) % _P
    b = ((y1 + x1) * (y2 + x2)) % _P
    c = (2 * _D * t1 * t2) % _P
    d = (2 * z1 * z2) % _P
    e = (b - a) % _P
    f = (d - c) % _P
    g = (d + c) % _P
    h = (b + a) % _P
    return ((e * f) % _P, (g * h) % _P, (f * g) % _P, (e * h) % _P)


def _edwards_mul_by_cofactor(point: tuple[int, int, int, int]):
    """8*P:连续倍点三次。8*P == O 当且仅当 P 属于 8 阶挠子群。"""
    for _ in range(3):
        point = _edwards_add(point, point)
    return point


def _edwards_is_identity(point: tuple[int, int, int, int]) -> bool:
    """射影坐标下是否为无穷远/单位元 (0:1:1:0)。"""
    x, y, z, _t = point
    return x % _P == 0 and (y - z) % _P == 0


def _is_valid_ed25519_public_key(raw: bytes) -> tuple[bool, str]:
    """校验 32 字节是否为合法、规范且非小阶的 Ed25519 压缩公钥。"""
    if len(raw) != KEY_LEN:
        return False, f"解码后长度是 {len(raw)} 字节,应为 {KEY_LEN}"

    encoded = int.from_bytes(raw, "little")
    # 最高位是 x 的符号位,其余 255 位是 y。
    sign = encoded >> 255
    y = encoded & ((1 << 255) - 1)

    # 非规范编码:y >= p 时不同字节串会映射到同一个点了,解码必须拒绝。
    if y >= _P:
        return False, "y 坐标非规范编码(y >= 2^255 - 19)"

    # 身份点(0, 1)编码为 01 00 ... 00:合法点但作为验签公钥是弱密钥。
    if y == 1 and sign == 0:
        return False, "公钥是 Ed25519 身份点(全零弱密钥),拒绝使用"

    u = (y * y - 1) % _P
    v = (_D * y * y + 1) % _P

    # x = sqrt(u/v);按 RFC 8032 §5.1.3 用 x = u*v^3*(u*v^7)^((p-5)/8) 求根。
    x = (u * pow(v, 3, _P) * pow(u * pow(v, 7, _P) % _P, (_P - 5) // 8, _P)) % _P
    if (x * x * v - u) % _P != 0:
        x = (x * _SQRT_M1) % _P
        if (x * x * v - u) % _P != 0:
            return False, "不是合法的 Ed25519 压缩点(模平方无解)"

    if x == 0 and sign == 1:
        return False, "x 符号位与解不一致(非规范编码)"

    # RFC 8032:按符号位取 x(奇数 x 对应 sign = 1)。
    if (x & 1) != sign:
        x = (-x) % _P

    # 拒绝全部 8 个小阶点(身份点已在上面单独拦下,这里覆盖 order 2/4/8)。
    point = (x, y, 1, (x * y) % _P)
    if _edwards_is_identity(_edwards_mul_by_cofactor(point)):
        return False, "公钥是弱密钥(小阶点:order 2/4/8,8*P 为单位元),拒绝使用"

    return True, ""


def _decode_std_base64(value: str) -> tuple[bytes | None, str]:
    """严格解码标准 base64:拒绝内部空白、URL-safe 字母表与非规范填充。"""
    if any(ch.isspace() for ch in value):
        return None, "含空白/换行(base64 不应有内部空白)"

    try:
        raw = base64.b64decode(value, validate=True)
    except (binascii.Error, ValueError) as exc:
        return None, f"不是标准 base64:{exc}"

    # b64encode 回写必须逐字节相等:挡住 padding 位非 0、`-_` 表等变体。
    if base64.b64encode(raw).decode("ascii") != value:
        return None, "base64 编码非规范(填充位或字母表不符合标准)"

    return raw, ""


def validate(value: str | None) -> tuple[bool, str]:
    """校验公钥字符串;返回 (是否通过, 说明)。"""
    if value is None:
        return False, f"未设置环境变量 {ENV_NAME}(客户端会静默跳过验签)"

    # 只裁剪 Rust trim() 认的空白:U+001C–U+001F 留在原串里,随后被
    # _decode_std_base64 的 isspace() 检查拒绝(与 build.rs 一样判非法)。
    key = value.strip(RUST_WHITESPACE_CHARS)
    if not key:
        return False, f"{ENV_NAME} 为空(客户端会静默跳过验签)"

    raw, reason = _decode_std_base64(key)
    if raw is None:
        return False, reason

    ok, reason = _is_valid_ed25519_public_key(raw)
    if not ok:
        return False, reason

    return True, f"{ENV_NAME} 合法:base64 解码 {KEY_LEN} 字节,合法 Ed25519 公钥"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="校验更新包验签公钥(base64 编码的 32 字节 Ed25519 公钥)",
    )
    parser.add_argument("--key", help="直接传入公钥值(优先于环境变量)")
    parser.add_argument(
        "--env",
        default=ENV_NAME,
        help=f"读取的环境变量名(默认 {ENV_NAME})",
    )
    args = parser.parse_args(argv)

    value = args.key if args.key is not None else os.environ.get(args.env)
    ok, message = validate(value)
    if ok:
        print(f"OK: {message}")
        return 0
    print(f"FAIL: {message}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
