//! 统一路径守卫（T4c）：章节/图片相对路径的安全解析。
//!
//! 契约见 `docs/施工规格-P1-2-3-4-2026-11-16.md` §A 与 T4c 规格。所有相对路径（章节文件、
//! 图片）一律经 [`resolve_project_file`] 解析，杜绝路径穿越 / 逃逸 / 悬空符号链接。

use std::path::{Path, PathBuf};

use super::{BidError, BidResult};

/// 守卫目标种类（错误文案区分图片 / 章节文件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// Markdown 图片引用 `![图注](相对路径)`。
    Image,
    /// 项目清单 `chapters` 里的章节文件相对路径。
    Chapter,
}

impl FileKind {
    fn label(self) -> &'static str {
        match self {
            FileKind::Image => "图片",
            FileKind::Chapter => "章节文件",
        }
    }
}

/// Windows 保留设备名（不区分大小写，含扩展名如 `CON.txt` 也算）。
const WINDOWS_RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 统一路径守卫：把 `raw`（相对路径）安全解析到 `base_dir` 内的文件。
///
/// - 所有平台把 `/` 与 `\` 都视为分隔符；
/// - 拒绝空路径、绝对路径、UNC、设备命名空间、盘符/冒号/ADS、`..`、Windows 保留设备名；
/// - 允许 `.` 与普通相对段；
/// - `dunce::canonicalize` 解析后必须 `starts_with(base)` 且为文件；
/// - 缺文件返回 `Ok(None)` 前，确认最近存在祖先 canonicalize 后仍在 base 内且为目录；
///   悬空 symlink、逃逸 symlink 目录下的缺文件、symlink loop、非目录祖先均 Err。
pub fn resolve_project_file(
    base_dir: &Path,
    raw: &str,
    kind: FileKind,
) -> BidResult<Option<PathBuf>> {
    let label = kind.label();

    // --- 1. 语法校验 ---
    if let Some(reason) = validate_path_syntax(raw) {
        return Err(BidError::new(format!(
            "{label}路径非法: {raw}（{reason}）；请改为项目内相对路径，不得包含 ..、绝对路径、UNC、设备名或盘符"
        )));
    }

    // --- 2. base 必须是目录 ---
    let canon_base = dunce::canonicalize(base_dir).map_err(|e| {
        BidError::new(format!(
            "{label}基准目录无法解析: {}（{e}）；请确认基准目录存在且可访问",
            base_dir.display()
        ))
    })?;
    if !canon_base.is_dir() {
        return Err(BidError::new(format!(
            "{label}基准目录不是目录: {}；请指向一个有效的项目目录",
            base_dir.display()
        )));
    }

    // --- 3. 拼接候选（统一分隔符）---
    let candidate = join_relative(base_dir, raw);

    // --- 4. 候选自身探测：Ok → 现有处理；Err(NotFound) → 祖先行走；Err(other) → 立即 Err ---
    let cand_meta = match std::fs::symlink_metadata(&candidate) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 候选不存在 → 进入第 5 节祖先探测
            let mut probe = candidate.as_path();
            let mut ancestor: Option<PathBuf> = None;
            loop {
                if std::fs::symlink_metadata(probe).is_ok() {
                    ancestor = Some(probe.to_path_buf());
                    break;
                }
                match probe.parent() {
                    Some(p) if p == probe => break,
                    Some(p) => probe = p,
                    None => break,
                }
            }
            let Some(ancestor) = ancestor else {
                return Err(BidError::new(format!(
                    "{label}路径无法定位祖先目录: {raw}；请确认父目录存在"
                )));
            };
            return resolve_missing_candidate(&canon_base, raw, label, ancestor);
        }
        Err(e) => {
            return Err(BidError::new(format!(
                "{label}无法访问候选路径: {}（{e}）；请检查路径权限或父目录是否存在",
                candidate.display()
            )));
        }
    };
    if cand_meta.is_symlink() {
        // 解析 symlink 目标；loop / 悬空 → canonicalize 报错
        let canon = dunce::canonicalize(&candidate).map_err(|e| {
            BidError::new(format!(
                "{label}符号链接无法解析: {raw}（{e}）；请修复该符号链接的悬空目标或循环 {}",
                candidate.display()
            ))
        })?;
        if !canon.starts_with(&canon_base) {
            return Err(BidError::new(format!(
                "{label}符号链接逃逸出项目目录: {raw} → {}；请将符号链接指向项目内",
                canon.display()
            )));
        }
        if !canon.is_file() {
            return Err(BidError::new(format!(
                "{label}符号链接目标不是文件: {raw} → {}；请将符号链接指向普通文件",
                canon.display()
            )));
        }
        return Ok(Some(canon));
    }
    if cand_meta.is_file() {
        let canon = dunce::canonicalize(&candidate).map_err(|e| {
            BidError::new(format!(
                "{label}路径解析失败: {raw}（{e}）；请检查文件权限 {}",
                candidate.display()
            ))
        })?;
        if !canon.starts_with(&canon_base) {
            return Err(BidError::new(format!(
                "{label}路径逃逸出项目目录: {raw} → {}；请将文件放在项目内",
                canon.display()
            )));
        }
        return Ok(Some(canon));
    }
    // 是目录或其它 → 不是合法文件
    Err(BidError::new(format!(
        "{label}不是文件: {raw}；请将路径指向一个文件而非目录"
    )))
}

/// 缺文件祖先校验：最近存在祖先 canonicalize 后必须在 base 内且为目录，否则 Err。
fn resolve_missing_candidate(
    canon_base: &Path,
    raw: &str,
    label: &str,
    ancestor: PathBuf,
) -> BidResult<Option<PathBuf>> {
    // 祖先若是 symlink，必须 canonicalize 成功、仍在项目内且为目录（否则 Err）
    let canon_ancestor = if std::fs::symlink_metadata(&ancestor)
        .map(|md| md.is_symlink())
        .unwrap_or(false)
    {
        let canon = dunce::canonicalize(&ancestor).map_err(|e| {
            BidError::new(format!(
                "{label}符号链接祖先目录无法解析: {}（{e}）；请修复或移除该悬空符号链接",
                ancestor.display()
            ))
        })?;
        if !canon.starts_with(canon_base) {
            return Err(BidError::new(format!(
                "{label}符号链接祖先目录逃逸出项目: {raw} → {}；请将符号链接指向项目内目录",
                canon.display()
            )));
        }
        if !canon.is_dir() {
            return Err(BidError::new(format!(
                "{label}符号链接祖先目录不是目录: {raw} → {}；请将符号链接指向目录而非文件",
                canon.display()
            )));
        }
        canon
    } else {
        dunce::canonicalize(&ancestor).map_err(|e| {
            BidError::new(format!(
                "{label}祖先目录无法解析: {}（{e}）；请检查目录权限",
                ancestor.display()
            ))
        })?
    };
    if !canon_ancestor.is_dir() {
        return Err(BidError::new(format!(
            "{label}最近存在祖先不是目录: {raw} → {}；请确认父目录为目录",
            canon_ancestor.display()
        )));
    }
    if !canon_ancestor.starts_with(canon_base) {
        return Err(BidError::new(format!(
            "{label}缺文件所在祖先目录逃逸出项目: {raw} → {}；请将文件放在项目内",
            canon_ancestor.display()
        )));
    }
    Ok(None)
}

/// 语法校验：返回 `Some(原因)` 表示非法；`None` 表示合法相对路径。
fn validate_path_syntax(raw: &str) -> Option<&'static str> {
    if raw.trim().is_empty() {
        return Some("路径为空或仅空白");
    }
    // 绝对/根路径：以 `/` 或 `\` 开头（覆盖 UNC `\server\share`、设备命名空间 `\?\`、盘符根）
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Some("绝对/根路径");
    }
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg == ".." {
            return Some("包含父级目录 ..");
        }
        if seg.contains(':') {
            return Some("包含盘符或冒号（ADS）");
        }
        if is_windows_reserved_name(seg) {
            return Some("Windows 保留设备名");
        }
    }
    None
}

/// Windows 保留设备名（`CON`/`PRN`/`AUX`/`NUL`/`COM1..9`/`LPT1..9`，含扩展名版本）。
/// 段名先 trim 尾随空格/点（`con ` / `nul.txt ` 等仍算保留名）。
fn is_windows_reserved_name(seg: &str) -> bool {
    let trimmed = seg.trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    WINDOWS_RESERVED.iter().any(|r| *r == stem.to_ascii_uppercase())
}

/// 把 `raw` 按段拼到 `base`（统一 `/` 与 `\`，过滤空段）。
fn join_relative(base: &Path, raw: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for seg in raw.split(['/', '\\']).filter(|s| !s.is_empty()) {
        path.push(seg);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_with_asset(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qidi-bid-guard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn relative_path_resolves() {
        let dir = base_with_asset("rel");
        std::fs::write(dir.join("img.png"), b"x").unwrap();
        let p = resolve_project_file(&dir, "img.png", FileKind::Image).unwrap();
        assert!(p.is_some(), "相对路径应解析成功");
        let canon = dunce::canonicalize(&dir.join("img.png")).unwrap();
        assert_eq!(p.unwrap(), canon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_path_syntax_matrix() {
        let dir = base_with_asset("matrix");
        std::fs::write(dir.join("ok.png"), b"x").unwrap();
        // 允许：反斜杠分隔、普通段
        assert!(resolve_project_file(&dir, "ok.png", FileKind::Image).unwrap().is_some());
        // 反斜杠分隔 + 嵌套目录（存在）→ 解析成功
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/b/ok.png"), b"x").unwrap();
        assert!(
            resolve_project_file(&dir, r"a\b\ok.png", FileKind::Image).unwrap().is_some(),
            "反斜杠嵌套相对路径应解析成功"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_dotdot_unc_ads_device() {
        let dir = base_with_asset("reject");
        for bad in [
            "../x.png",
            "a/../x.png",
            r"\\server\share\x.png",
            r"\\?\C:\x.png",
            r"C:\x.png",
            "C:x.png",
            "a:b.png",
            "con.png",
            "nul.txt",
            "aux",
            "/x.png",
            r"\x.png",
            "",
        ] {
            assert!(
                resolve_project_file(&dir, bad, FileKind::Image).is_err(),
                "{bad} 应被拒绝"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R1-6：Windows 路径拒绝矩阵（盘符正斜杠 / UNC / 设备命名空间 / 纯空白 / 尾随空格设备名）。
    #[test]
    fn windows_rejection_matrix_extended() {
        let dir = base_with_asset("matrix2");
        for bad in [
            r"C:/x.png",                 // 盘符 + 正斜杠
            "//server/share/x.png",      // 双正斜杠 UNC
            r"\\.\x.png",                // 设备命名空间 \\.\
            r"\\?\UNC\server\share\x.png", // \\?\UNC 设备命名空间
            "   ",                       // 纯空白
            "\t\n",                      // 制表/换行空白
            "con ",                      // 尾随空格设备名
            "nul.txt ",                  // 尾随空格 + 扩展名设备名
            "aux.",                      // 尾随点设备名
        ] {
            assert!(
                resolve_project_file(&dir, bad, FileKind::Image).is_err(),
                "{bad:?} 应被拒绝"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_returns_none_when_ancestor_inside() {
        let dir = base_with_asset("missing");
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        let r = resolve_project_file(&dir, "assets/nope.png", FileKind::Image).unwrap();
        assert!(r.is_none(), "缺文件应返回 None");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 创建 Windows symlink/junction；返回是否真正创建成功（status.success）。
    #[cfg(windows)]
    fn create_link(link: &Path, target: &Path, args: &[&str]) -> bool {
        let mut full: Vec<String> = vec!["cmd".to_string(), "/C".to_string(), "mklink".to_string()];
        full.extend(args.iter().map(|s| s.to_string()));
        full.push(link.to_str().unwrap().to_string());
        full.push(target.to_str().unwrap().to_string());
        match std::process::Command::new("cmd").args(&full).output() {
            Ok(out) => out.status.success(),
            Err(e) => {
                eprintln!("path_guard: 创建链接命令执行失败: {e}");
                false
            }
        }
    }

    #[test]
    fn dangling_symlink_is_err() {
        let dir = base_with_asset("dangling");
        #[cfg(windows)]
        {
            if !create_link(&dir.join("dangling.png"), Path::new("missing-target.png"), &[]) {
                crate::test_support::skip_permission_test("path_guard dangling file symlink");
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::symlink;
            let _ = symlink(Path::new("missing-target.png"), &dir.join("dangling.png"));
        }
        let r = resolve_project_file(&dir, "dangling.png", FileKind::Image);
        assert!(r.is_err(), "悬空 symlink 应 Err: {:?}", r);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R2-5：候选父路径是文件 → Err（非 NotFound 错误不被降级为 Ok(None)）。
    #[test]
    fn ancestor_is_file_not_downgraded() {
        let dir = base_with_asset("ancestor-file");
        // assets 是文件而非目录 → "assets/nope.png" 的最近存在祖先是文件
        std::fs::write(dir.join("assets"), b"x").unwrap();
        let r = resolve_project_file(&dir, "assets/nope.png", FileKind::Image);
        assert!(r.is_err(), "父路径是文件应 Err（不被降级为缺图）");
        let msg = r.as_ref().unwrap_err().to_string();
        assert!(
            msg.contains("不是目录"),
            "错误应指明祖先不是目录: {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R1-2：悬空 symlink 目录下的缺文件 → Err（祖先 symlink 无法 canonicalize）。
    #[test]
    fn dangling_symlink_dir_missing_file_is_err() {
        let dir = base_with_asset("dangling-dir");
        let link = dir.join("assets");
        #[cfg(windows)]
        {
            if !create_link(&link, &dir.join("nonexistent-target"), &["/D"]) {
                crate::test_support::skip_permission_test("path_guard dangling dir symlink");
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::symlink;
            let _ = symlink(dir.join("nonexistent-target"), &link);
        }
        let r = resolve_project_file(&dir, "assets/missing.png", FileKind::Image);
        assert!(r.is_err(), "悬空 symlink 目录下的缺文件应 Err: {:?}", r);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 逃逸 symlink 目录下的缺文件 → Err（目录 junction/symlink 指向项目外）。
    #[test]
    fn escape_symlink_dir_missing_file_is_err() {
        let dir = base_with_asset("escape");
        let outside =
            std::env::temp_dir().join(format!("qidi-bid-guard-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        let link = dir.join("link");
        #[cfg(windows)]
        {
            if !create_link(&link, &outside, &["/J"]) {
                crate::test_support::skip_permission_test("path_guard escape dir junction");
                let _ = std::fs::remove_dir_all(&dir);
                let _ = std::fs::remove_dir_all(&outside);
                return;
            }
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::symlink;
            let _ = symlink(&outside, &link);
        }
        let r = resolve_project_file(&dir, "link/missing.png", FileKind::Image);
        assert!(r.is_err(), "逃逸 symlink 目录下的缺文件应 Err: {:?}", r);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
