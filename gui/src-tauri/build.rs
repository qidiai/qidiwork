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

    // 配置了公钥才显式注入 option_env!(QIDIWORK_UPDATER_PUBKEY);未配置则不传,
    // 让 option_env! 返回 None(下载仍可进行,运行阶段一律拒绝)。
    if let Some(pk) = &pubkey {
        println!("cargo:rustc-env=QIDIWORK_UPDATER_PUBKEY={pk}");
    }

    println!("cargo:rerun-if-env-changed=QIDIWORK_UPDATER_PUBKEY");
    println!("cargo:rerun-if-env-changed=PROFILE");

    tauri_build::build()
}
