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

    // 公钥一旦提供就必须合法:严格 base64 + 32 字节 + 合法 Ed25519 压缩点,
    // 与 tools/release/validate-update-key.py 同一门禁。非法时直接 panic,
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
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    // 与 Python 预检一致:拒绝身份点(全零前缀的弱公钥)。
    let mut identity = [0u8; 32];
    identity[0] = 1;
    if arr == identity {
        return Err("公钥是 Ed25519 身份点(弱密钥),拒绝使用".to_string());
    }
    ed25519_dalek::VerifyingKey::from_bytes(&arr)
        .map_err(|e| format!("不是合法 Ed25519 公钥({e})"))?;
    Ok(())
}
