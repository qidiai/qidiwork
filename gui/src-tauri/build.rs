// 构建脚本级 lint 放行:release 缺更新公钥必须 fail-closed,构建脚本用 panic
// 中断发布链(而非 process::exit),语义不改变。
#![allow(clippy::panic)]

use std::env;

fn main() {
    // 更新链公钥(fail-closed):release 构建缺公钥直接失败,防未验证安装包被
    // 当作"可信"产物发布/运行。开发/调试 profile 不因缺公钥失败(本地可测)。
    let profile = env::var("PROFILE").unwrap_or_default();
    let pubkey = env::var("QIDIWORK_UPDATER_PUBKEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if profile == "release" && pubkey.is_none() {
        panic!(
            "release 构建必须配置 QIDIWORK_UPDATER_PUBKEY(32 字节 Ed25519 公钥的 base64), \
             否则更新链会以 verified=false 放行安装包,违反 fail-closed。\
             请注入该环境变量后重新构建。"
        );
    }

    // 公钥一旦提供就必须合法:规范标准 base64 + 32 字节 + 合法且规范的
    // Ed25519 压缩点(y < p)+ 非小阶点(拒绝身份点 / order 2/4/8),与
    // tools/release/validate-update-key.py 同一门禁。非法时直接 panic,
    // 避免绕过 build_release.ps1 直接构建时把坏公钥带进产物(B 端永远验签失败)。
    if let Some(pk) = &pubkey {
        if let Err(reason) = validate_pubkey(pk) {
            panic!("QIDIWORK_UPDATER_PUBKEY 不合法: {reason}");
        }
        println!("cargo:rustc-env=QIDIWORK_UPDATER_PUBKEY={pk}");
    }

    println!("cargo:rerun-if-env-changed=QIDIWORK_UPDATER_PUBKEY");
    println!("cargo:rerun-if-env-changed=PROFILE");

    tauri_build::build()
}

fn validate_pubkey(raw: &str) -> Result<(), String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|e| format!("不是标准 base64({e})"))?;
    if bytes.len() != 32 {
        return Err(format!("解码后应为 32 字节,实际 {} 字节", bytes.len()));
    }
    // 规范 base64:base64 0.22 的 STANDARD 已拒绝非标准字母表/填充,这里再按
    // Python 的 b64encode 回写口径逐字节比对,兜住非规范填充位/填充。
    let reencoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    if reencoded != raw {
        return Err("base64 编码非规范(填充位/字母表/填充不符合标准)".to_string());
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    // y < p:压缩点把 y 存为 255 位小端数,最高位是 x 的符号位。y >= 2^255-19
    // 是非规范编码(dalek 会隐式约简成另一个合法点,如 y=p+3),必须在解码前拒绝。
    if !is_canonical_y(&arr) {
        return Err("y 坐标非规范(y >= 2^255 - 19)".to_string());
    }
    let vk = ed25519_dalek::VerifyingKey::from_bytes(&arr)
        .map_err(|e| format!("不是合法 Ed25519 公钥({e})"))?;
    // 拒绝全部小阶点(身份点 / order 2/4/8),与 Python 的 8*P == O 同口径。
    if vk.is_weak() {
        return Err("公钥是弱密钥(小阶点:身份点或 order 2/4/8),拒绝使用".to_string());
    }
    Ok(())
}

/// 判断压缩公钥里的 y 是否 < p = 2^255 - 19(小端编码,最高位为 x 符号位)。
fn is_canonical_y(bytes: &[u8; 32]) -> bool {
    use std::cmp::Ordering;

    // p 的小端字节:ed ff ff ... ff 7f
    const P: [u8; 32] = [
        0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ];
    let mut y = *bytes;
    y[31] &= 0x7f; // 去掉 x 符号位
    for i in (0..32).rev() {
        match y[i].cmp(&P[i]) {
            Ordering::Less => return true,
            Ordering::Greater => return false,
            Ordering::Equal => {}
        }
    }
    false // y == p 也是非规范
}
