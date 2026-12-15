//! 发布版本一致性门禁（P0-2）。
//!
//! 单一事实来源是本文件 `EXPECTED_VERSION` 所对应的发布版本；以下五处必须与之一致：
//! 1. `gui/src-tauri/Cargo.toml`（`qidiwork-gui`）
//! 2. `gui/src-tauri/cli/Cargo.toml`（`qidiwork-cli`）
//! 3. `gui/package.json`（npm 包）
//! 4. `gui/package-lock.json`（npm lockfile 根包）
//! 5. `gui/src-tauri/Cargo.lock`（本 workspace 两个 crate 的 lock 条目）
//!
//! 版本漂移会导致"已装用户收不到更新"或"CLI 与 GUI 版本无法对应"，
//! 因此把这条规则做成测试，避免只靠发布检查单。

use std::path::{Path, PathBuf};

/// 发布基线版本。升级版本时**只改这里**，其余五处必须同步。
const EXPECTED_VERSION: &str = "0.1.15";

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    let path = manifest_dir().join(relative);
    // Windows 检出可能把 lockfile 写成 CRLF；版本同步检查只关心文本值，
    // 统一成 LF 再匹配，避免同一份 lockfile 在不同行尾下得出相反结论。
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读取 {} 失败: {error}", path.display()))
        .replace("\r\n", "\n")
}

/// 取 TOML 里第一个 `version = "x.y.z"`（crate 清单中 `[package]` 段在最前）。
fn first_toml_version(contents: &str) -> String {
    contents
        .lines()
        .find_map(|line| line.trim().strip_prefix("version = \""))
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("未在清单中找到 version 字段"))
        .to_string()
}

/// 取 JSON 文本中第一个 `"version": "..."`。
fn first_json_version(contents: &str) -> String {
    let key = "\"version\": \"";
    contents
        .find(key)
        .map(|index| &contents[index + key.len()..])
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("未在 JSON 中找到 version 字段"))
        .to_string()
}

/// 取 lockfile 中 `packages -> ""`（根包）的 version。
fn lockfile_root_version(contents: &str) -> String {
    let root_key = "\"\": {";
    let start = contents
        .find(root_key)
        .unwrap_or_else(|| panic!("package-lock.json 缺少根包条目"));
    let tail = &contents[start..];
    let version_key = "\"version\": \"";
    let version_start = tail
        .find(version_key)
        .unwrap_or_else(|| panic!("package-lock.json 根包缺少 version"));
    tail[version_start + version_key.len()..]
        .split('"')
        .next()
        .expect("version 值")
        .to_string()
}

/// 取 Cargo.lock 中指定包名后的 version。
fn cargo_lock_version(contents: &str, package: &str) -> String {
    let header = format!("name = \"{package}\"\nversion = \"");
    let start = contents
        .find(&header)
        .unwrap_or_else(|| panic!("Cargo.lock 缺少 {package} 条目"));
    contents[start + header.len()..]
        .split('"')
        .next()
        .expect("version 值")
        .to_string()
}

fn assert_version(actual: &str, source: &Path) {
    assert_eq!(
        actual,
        EXPECTED_VERSION,
        "{} 的版本是 {actual}，应为 {EXPECTED_VERSION}（发布版本必须全局一致）",
        source.display()
    );
}

#[test]
fn gui_crate_manifest_matches_release_version() {
    let contents = read("Cargo.toml");
    assert_version(&first_toml_version(&contents), &manifest_dir().join("Cargo.toml"));
}

#[test]
fn cli_crate_manifest_matches_release_version() {
    let contents = read("cli/Cargo.toml");
    assert_version(&first_toml_version(&contents), &manifest_dir().join("cli/Cargo.toml"));
}

#[test]
fn npm_package_matches_release_version() {
    let contents = read("../package.json");
    assert_version(&first_json_version(&contents), &manifest_dir().join("../package.json"));
}

#[test]
fn npm_lockfile_matches_release_version() {
    let contents = read("../package-lock.json");
    assert_version(
        &lockfile_root_version(&contents),
        &manifest_dir().join("../package-lock.json"),
    );
}

#[test]
fn cargo_lock_matches_release_version() {
    let contents = read("Cargo.lock");
    let lock = manifest_dir().join("Cargo.lock");
    assert_version(&cargo_lock_version(&contents, "qidiwork-gui"), &lock);
    assert_version(&cargo_lock_version(&contents, "qidiwork-cli"), &lock);
}

#[test]
fn expected_version_matches_gui_crate_version() {
    // 自身版本读包环境变量，确保 EXPECTED_VERSION 没被忘记升级。
    assert_eq!(
        env!("CARGO_PKG_VERSION"),
        EXPECTED_VERSION,
        "tests/version_sync.rs 的 EXPECTED_VERSION 与 crate 版本不一致"
    );
}
