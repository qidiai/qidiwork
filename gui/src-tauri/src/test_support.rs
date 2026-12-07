//! 单元测试共享辅助(仅 `cfg(test)`)。
//!
//! Windows 下创建符号链接需要开发者模式/管理员权限;早期测试在无权限时
//! 直接打印 SKIP 后 return,会形成"假绿"。这里统一:
//! - 目录场景优先用无需提权的 junction(`mklink /J`);
//! - 确实需要文件/悬空目录符号链接的场景,跳过必须计数,并在
//!   `QIDIWORK_STRICT_SYMLINK_TESTS=1`(发布门禁)时直接失败。

use std::sync::atomic::{AtomicUsize, Ordering};

static SKIPPED_PERMISSION_TESTS: AtomicUsize = AtomicUsize::new(0);

/// 因缺少符号链接权限跳过测试。发布门禁设置环境变量后,skip 变成 panic。
pub(crate) fn skip_permission_test(label: &str) {
    let count = SKIPPED_PERMISSION_TESTS.fetch_add(1, Ordering::Relaxed) + 1;
    if std::env::var("QIDIWORK_STRICT_SYMLINK_TESTS").as_deref() == Ok("1") {
        panic!("{label}: 需要 Windows 符号链接权限,发布门禁禁止跳过(累计 {count} 个 skip)");
    }
    eprintln!("SKIP(权限,累计 {count}): {label}");
}

/// 已因权限跳过的测试数(供测试/诊断读取)。
#[allow(dead_code)]
pub(crate) fn skipped_permission_tests() -> usize {
    SKIPPED_PERMISSION_TESTS.load(Ordering::Relaxed)
}

/// 创建目录 junction(无需开发者模式/管理员权限,目标必须存在)。
/// 返回是否创建成功。
#[cfg(windows)]
pub(crate) fn create_junction(link: &std::path::Path, target: &std::path::Path) -> bool {
    std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
