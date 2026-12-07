//! 办公工作台数据面(方案 v2 P1):任务工作区扫描、产物卡片、fsnotify
//! 实时监听、系统打开(扩展名白名单 + 路径约束)。
//!
//! 数据契约与 office-artifact 技能(card.py)完全对齐:
//! `~/.qidi/office-workspaces/<task>/manifest.json` → `{task, artifacts:[...]}`。
//! GUI 对 manifest **只读**。“仅从面板移除/删除文件”的隐藏登记写在同一
//! 任务目录的 sidecar `<task>/.qidiwork-hidden.json`，避免与 card.py 的
//! 并发 read-modify-write 抢写 manifest 造成丢更新。

pub mod watch;

/// 标书导出 P0a(T1):模板与底座(数据模型 / docx 包 / 模板生成器)。
pub mod bid;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// 系统打开的扩展名白名单(k3 M1 审计定稿:只收路径参数 + 白名单,
/// 不暴露通用 exec)。均为办公交付格式,调用系统默认程序(WPS/浏览器)。
/// manifest 大小上限(4 MiB)。
pub const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;

pub const OPEN_ALLOWED_EXTENSIONS: &[&str] = &[
    "docx", "doc", "xlsx", "xls", "pptx", "ppt", "pdf", "png", "jpg", "jpeg", "html", "md",
    "markdown", "txt",
];

/// 预览读取(office_read_file)专用白名单:在系统打开白名单上剔除 html。
/// html 字节进入 webview 即潜在 XSS(k3 放宽审计 W3):html 交给
/// 系统浏览器在 file:// 域打开(office_open),不进 webview。
pub const PREVIEW_READ_EXTENSIONS: &[&str] = &[
    "docx", "doc", "xlsx", "xls", "pptx", "ppt", "pdf", "png", "jpg", "jpeg", "md", "txt",
];

pub const MAX_DOCUMENT_BYTES: usize = 32 * 1024 * 1024;
const MAX_DOCUMENT_BASE64_BYTES: usize = MAX_DOCUMENT_BYTES.div_ceil(3) * 4;
const MAX_DOCUMENT_SESSION_BYTES: usize = 64;
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pdf", "txt", "md", "csv",
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ImportedDocument {
    pub name: String,
    pub path: String,
    pub size: u64,
}

fn validate_document_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty()
        || name.len() > 255
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c.is_control() || "/\\:<>\"|?*".contains(c))
    {
        return Err("资料名必须是合法的单文件名".into());
    }
    let device = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    let numbered_device = device
        .strip_prefix("COM")
        .or_else(|| device.strip_prefix("LPT"));
    if ["CON", "PRN", "AUX", "NUL", "CLOCK$", "CONIN$", "CONOUT$"].contains(&device.as_str())
        || numbered_device.is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    {
        return Err("资料名不能是保留设备名".into());
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !DOCUMENT_EXTENSIONS.contains(&ext.as_str()) {
        return Err("不支持的资料格式".into());
    }
    Ok(())
}

fn document_session_component(session_id: &str) -> Result<String, String> {
    if session_id.is_empty() || session_id.len() > MAX_DOCUMENT_SESSION_BYTES {
        return Err("会话 ID 长度必须为 1–64 字节".into());
    }
    // 小写十六进制在 Windows 大小写不敏感目录上也不会混淆会话。
    let mut encoded = String::with_capacity(session_id.len() * 2);
    for byte in session_id.bytes() {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 15) as usize] as char);
    }
    Ok(encoded)
}

fn reject_document_link(meta: &std::fs::Metadata) -> Result<(), String> {
    let linked = meta.file_type().is_symlink();
    #[cfg(windows)]
    let linked = {
        use std::os::windows::fs::MetadataExt;
        linked || meta.file_attributes() & 0x400 != 0 // 包括 junction/reparse point。
    };
    if linked {
        return Err("资料路径不能包含符号链接或重解析点".into());
    }
    Ok(())
}

fn document_cwd(cwd: &Path) -> Result<PathBuf, String> {
    use std::path::Component;
    if !cwd.is_absolute() || !is_local_absolute(cwd) {
        return Err("会话工作目录必须是本地绝对路径".into());
    }
    let mut part = PathBuf::new();
    for component in cwd.components() {
        match component {
            Component::ParentDir => return Err("会话工作目录不能包含 ..".into()),
            Component::Prefix(_) => {
                part.push(component.as_os_str());
                continue;
            }
            _ => part.push(component.as_os_str()),
        }
        let meta =
            std::fs::symlink_metadata(&part).map_err(|e| format!("检查工作目录失败: {e}"))?;
        reject_document_link(&meta)?;
        if !meta.is_dir() {
            return Err("会话工作目录路径不是目录".into());
        }
    }
    let canonical = std::fs::canonicalize(cwd).map_err(|e| format!("解析工作目录失败: {e}"))?;
    if !canonical.is_absolute() || !is_local_absolute(&canonical) {
        return Err("会话工作目录必须解析为本地绝对路径".into());
    }
    Ok(canonical)
}

fn checked_document_entry(
    path: &Path,
    root: &Path,
) -> Result<(PathBuf, std::fs::Metadata), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("检查资料路径失败: {e}"))?;
    reject_document_link(&meta)?;
    // Windows 长短路径都保留扩展前缀，避免同一目录因表示不同而误判越界。
    let canonical = std::fs::canonicalize(path).map_err(|e| format!("解析资料路径失败: {e}"))?;
    if !is_local_absolute(&canonical) || !canonical.starts_with(root) {
        return Err("资料路径超出会话目录".into());
    }
    Ok((canonical, meta))
}

fn document_directory(
    cwd: &Path,
    session_id: &str,
    create: bool,
) -> Result<Option<PathBuf>, String> {
    let session = document_session_component(session_id)?;
    let root = document_cwd(cwd)?;
    let mut dir = root.clone();
    for component in ["参考资料", session.as_str()] {
        dir.push(component);
        match std::fs::symlink_metadata(&dir) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                match std::fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(format!("创建资料目录失败: {e}")),
                }
            }
            Err(e) => return Err(format!("检查资料目录失败: {e}")),
        }
        let (canonical, meta) = checked_document_entry(&dir, &root)?;
        if !meta.is_dir() {
            return Err("资料目录被普通文件占用".into());
        }
        dir = canonical;
    }
    Ok(Some(dir))
}

fn decode_document(data: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    if data.len() > MAX_DOCUMENT_BASE64_BYTES {
        return Err("资料 base64 超过 32 MiB 编码上限".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| "资料不是有效的原始 base64".to_string())?;
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err("单份资料不能超过 32 MiB".into());
    }
    Ok(bytes)
}

/// cwd 只能来自桥登记;调用方须在阻塞线程执行。
pub fn import_document(
    cwd: &Path,
    session_id: &str,
    name: &str,
    data: &str,
) -> Result<ImportedDocument, String> {
    use std::io::Write as _;
    validate_document_name(name)?;
    if name.len() > 240 {
        return Err("导入资料名不能超过 240 字节(须为重名编号留空)".into());
    }
    document_session_component(session_id)?;
    let bytes = decode_document(data)?;
    let dir = document_directory(cwd, session_id, true)?.ok_or("资料目录不存在")?;
    let original = Path::new(name);
    let stem = original
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("非法资料名")?;
    let ext = original
        .extension()
        .and_then(|s| s.to_str())
        .ok_or("非法资料扩展名")?;
    for index in 1..=10_000 {
        let name = if index == 1 {
            name.to_string()
        } else {
            format!("{stem} ({index}).{ext}")
        };
        let path = dir.join(&name);
        // 每次尝试都复查父目录;create_new 原子拒绝覆盖和最终文件链接。
        document_cwd(&dir)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                reject_document_link(&meta)?;
                if !meta.is_file() {
                    return Err("同名资料路径不是普通文件".into());
                }
                checked_document_entry(&path, &dir)?;
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("检查同名资料失败: {e}")),
        }
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                checked_document_entry(&path, &dir)?;
                continue;
            }
            Err(e) => return Err(format!("创建资料文件失败: {e}")),
        };
        let result = (|| {
            file.write_all(&bytes)
                .map_err(|e| format!("写入资料失败: {e}"))?;
            file.sync_all().map_err(|e| format!("保存资料失败: {e}"))?;
            document_cwd(&dir)?;
            let (canonical, meta) = checked_document_entry(&path, &dir)?;
            if !meta.is_file() || meta.len() != bytes.len() as u64 {
                return Err("资料文件在写入期间发生变化".into());
            }
            Ok(ImportedDocument {
                name,
                path: dunce::simplified(&canonical)
                    .to_str()
                    .ok_or("资料路径不是 UTF-8")?
                    .to_string(),
                size: meta.len(),
            })
        })();
        drop(file);
        if result.is_err() && document_cwd(&dir).is_ok() {
            // 仅清理本次 create_new 成功的文件,不沿被替换的目录链接删除。
            if let Err(e) = std::fs::remove_file(&path) {
                tracing::warn!(path = %path.display(), error = %e, "清理未完成资料失败");
            }
        }
        return result;
    }
    Err("同名资料数量过多".into())
}

/// 只枚举当前会话资料,不读写成果 manifest。
pub fn list_documents(cwd: &Path, session_id: &str) -> Result<Vec<ImportedDocument>, String> {
    let Some(dir) = document_directory(cwd, session_id, false)? else {
        return Ok(Vec::new());
    };
    let mut documents = Vec::new();
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("枚举资料失败: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("读取资料目录项失败: {e}"))?;
        document_cwd(&dir)?;
        let (canonical, meta) = checked_document_entry(&entry.path(), &dir)?;
        if !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_document_name(&name).is_err() {
            continue;
        }
        documents.push(ImportedDocument {
            name,
            path: dunce::simplified(&canonical)
                .to_str()
                .ok_or("资料路径不是 UTF-8")?
                .to_string(),
            size: meta.len(),
        });
    }
    documents.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(documents)
}

/// 产物卡片(与 card.py / TUI ArtifactBlock 的 manifest schema 对齐)。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtifactCard {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub mtime: f64,
    pub registered_at: f64,
    pub skill: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceInfo {
    /// 工作区名(office-workspaces 下的子目录名,即 --task 值)。
    pub name: String,
    pub artifact_count: usize,
}

/// office-workspaces 根目录。
pub fn workspaces_root(home: &Path) -> PathBuf {
    home.join(".qidi").join("office-workspaces")
}

/// 扫描全部任务工作区(子目录,无论是否已有 manifest)。
pub fn list_workspaces(root: &Path) -> Vec<WorkspaceInfo> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for entry in entries.flatten() {
        // 与 checked_task_dir 同一边界:链接/junction 目录不作为工作区列出
        // (否则面板会把根外目录当成本地工作区)。
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if reject_document_link(&meta).is_err() || !meta.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let artifact_count = match visible_artifacts(root, &name) {
            Ok(artifacts) => artifacts.len(),
            Err(e) => {
                // sidecar 损坏/超限/IO 错误:不能静默显示 0(会被误读成
                // “工作区空了”)。记录错误留证,计数回退到原始 manifest。
                tracing::error!(task = %name, error = %e, "读取隐藏登记失败,计数回退为原始 manifest");
                read_manifest(root, &name).map(|a| a.len()).unwrap_or(0)
            }
        };
        list.push(WorkspaceInfo {
            name,
            artifact_count,
        });
    }
    list.sort_by(|a, b| a.name.cmp(&b.name));
    list
}

/// 解析某个任务的 manifest.json(**原始登记,不经 sidecar 过滤**)。
/// 文件不存在 → Ok(空);损坏 → Err。
/// task 名是路径拼接边界:拒绝分隔符 `/` `\`、盘符冒号 `:`、`.`、`..`
/// 与空白名(见 `manifest_path`)。
///
/// 面板展示请用 [`visible_artifacts`];这里保留原始登记是为了让
/// “打开/打开文件夹/删除”仍能按 task+name 解析到被隐藏的条目。
pub fn read_manifest(root: &Path, task: &str) -> Result<Vec<ArtifactCard>, String> {
    let path = manifest_path(root, task)?;
    // 大小上限:异常大的 manifest 视为异常,拒绝解析(防 DoS)
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > MAX_MANIFEST_BYTES
    {
        return Err(format!(
            "manifest 超过 {}MB 上限,拒绝解析",
            MAX_MANIFEST_BYTES / (1024 * 1024)
        ));
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("读取 {} 失败: {e}", path.display())),
    };
    #[derive(serde::Deserialize)]
    struct ManifestFile {
        #[serde(default)]
        artifacts: Vec<ArtifactCard>,
    }
    let manifest: ManifestFile =
        serde_json::from_str(&raw).map_err(|e| format!("解析 {} 失败: {e}", path.display()))?;
    Ok(manifest.artifacts)
}

static ATOMIC_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// GUI 侧隐藏登记互斥锁:同一个 sidecar 的读—改—写必须串行,
/// 否则并发命令会互相覆盖已隐藏条目。
static HIDDEN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// GUI 侧隐藏登记文件(放在任务工作区内,card.py 从不读写它)。
const HIDDEN_FILE_NAME: &str = ".qidiwork-hidden.json";

fn manifest_path(root: &Path, task: &str) -> Result<PathBuf, String> {
    match checked_task_dir(root, task)? {
        // 目录存在:一律落在 canonical 任务目录下,链接/越界已在上面拒绝。
        Some(dir) => Ok(dir.join("manifest.json")),
        // 目录尚不存在(还没有登记):沿用校验过任务名的字面拼接。
        None => Ok(root.join(task).join("manifest.json")),
    }
}

/// 任务名边界:只允许单个路径分量,拒绝分隔符/盘符/`.`/`..`/空白。
fn validate_task_name(task: &str) -> Result<(), String> {
    if task.contains(['/', '\\', ':']) || matches!(task, "." | "..") || task.trim().is_empty() {
        return Err(format!("非法 task 名: {task}"));
    }
    Ok(())
}

/// 任务目录统一边界入口(体检 P1-5):read/manifest/hidden/remove/list/delete 全部
/// 经由这里取任务目录,禁止再"只校验 task 字符串就拼路径"。
///
/// - 任务名必须是单个合法路径分量;
/// - 目录存在时不得是符号链接 / junction / 其它 reparse point;
/// - canonicalize 后必须是工作区根的**直接子目录**(等值或越界都拒绝)。
///
/// 目录不存在 → `Ok(None)`,调用方按"尚无登记"处理,不替用户创建目录。
pub fn checked_task_dir(root: &Path, task: &str) -> Result<Option<PathBuf>, String> {
    validate_task_name(task)?;
    let dir = root.join(task);
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("检查任务目录失败: {e}")),
    };
    // 先拒绝链接再判目录类型:符号链接指向目录时 is_dir() 为 false,
    // 顺序反了会给出误导性的"被普通文件占用"。
    reject_document_link(&meta)?;
    if !meta.is_dir() {
        return Err(format!("任务目录被普通文件占用: {}", dir.display()));
    }
    let canonical_root = dunce::canonicalize(root).map_err(|e| format!("工作区根解析失败: {e}"))?;
    let canonical = dunce::canonicalize(&dir).map_err(|e| format!("任务目录解析失败: {e}"))?;
    if canonical.parent() != Some(canonical_root.as_path()) {
        return Err(format!(
            "路径越界:{} 不是 {} 的直接子目录",
            canonical.display(),
            canonical_root.display()
        ));
    }
    Ok(Some(canonical))
}

/// `<task>/.qidiwork-hidden.json`:与 manifest 同目录,task 名同样做路径边界校验。
fn hidden_path(root: &Path, task: &str) -> Result<PathBuf, String> {
    Ok(manifest_path(root, task)?.with_file_name(HIDDEN_FILE_NAME))
}

/// sidecar 里的一条隐藏登记:按 manifest 条目的真实三元组记录,
/// card.py 用新 `registered_at` 重新登记同一文件时会自然重新可见。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct HiddenEntry {
    name: String,
    path: String,
    registered_at: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HiddenFile {
    #[serde(default)]
    hidden: Vec<HiddenEntry>,
}

/// 读取 sidecar。文件不存在视为空;损坏/超限/IO 错误一律报错,
/// 不静默按空处理(否则一次“移除”就会抹掉全部已有隐藏登记)。
fn read_hidden(path: &Path) -> Result<HiddenFile, String> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            if meta.len() > MAX_MANIFEST_BYTES {
                return Err(format!(
                    "{HIDDEN_FILE_NAME} 超过 {}MB 上限,拒绝解析",
                    MAX_MANIFEST_BYTES / (1024 * 1024)
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HiddenFile::default()),
        Err(e) => return Err(format!("读取 {HIDDEN_FILE_NAME} 失败: {e}")),
    }
    let raw =
        std::fs::read_to_string(path).map_err(|e| format!("读取 {HIDDEN_FILE_NAME} 失败: {e}"))?;
    serde_json::from_str(&raw)
        .map_err(|e| format!("{HIDDEN_FILE_NAME} 已损坏(保留原文件供排查): {e}"))
}

/// 原子替换 sidecar:同目录临时文件 + rename,避免读到半截 JSON。
fn write_hidden(path: &Path, hidden: &HiddenFile) -> Result<(), String> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .ok_or_else(|| "隐藏登记缺少父目录".to_string())?;
    let seq = ATOMIC_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".qidiwork-hidden.tmp.{}.{}",
        std::process::id(),
        seq
    ));
    let bytes = serde_json::to_vec_pretty(hidden)
        .map_err(|e| format!("序列化 {HIDDEN_FILE_NAME} 失败: {e}"))?;
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入 {} 失败: {e}", path.display()));
    }
    Ok(())
}

fn is_hidden(hidden: &HiddenFile, card: &ArtifactCard) -> bool {
    hidden.hidden.iter().any(|h| {
        h.name == card.name && h.path == card.path && h.registered_at == card.registered_at
    })
}

/// 右侧面板可见的登记:manifest 减去 sidecar 中三元组命中的条目。
/// `office_artifacts` / `list_workspaces` 都走这里,面板永远只看已登记成果。
pub fn visible_artifacts(root: &Path, task: &str) -> Result<Vec<ArtifactCard>, String> {
    let cards = read_manifest(root, task)?;
    let hidden = read_hidden(&hidden_path(root, task)?)?;
    Ok(cards
        .into_iter()
        .filter(|card| !is_hidden(&hidden, card))
        .collect())
}

/// 稳定的产物引用：`task + path + registered_at`。
///
/// 同一任务下允许存在两个同名产物（不同路径/不同登记时刻），因此**只按
/// name 定位是不安全的**：预览可能读到另一份，删除可能删错文件（体检 P0-3）。
/// 新调用方一律携带完整三元组；旧调用方只能传 name 时，仅在 manifest 中
/// **唯一匹配**才放行，否则报歧义错误要求刷新卡片。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ArtifactLocator {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub registered_at: Option<f64>,
    #[serde(default)]
    pub name: Option<String>,
}

/// 按完整引用（优先）或旧 name-only（仅唯一匹配）定位 manifest 条目。
pub fn locate_artifact(
    root: &Path,
    task: &str,
    locator: &ArtifactLocator,
) -> Result<ArtifactCard, String> {
    let cards = read_manifest(root, task)?;
    match (locator.path.as_deref(), locator.registered_at) {
        (Some(path), Some(registered_at)) => cards
            .into_iter()
            .find(|c| c.path == path && c.registered_at == registered_at)
            .ok_or_else(|| {
                format!(
                    "产物引用已失效（{path}@{registered_at}）:可能已被重新登记或移除，请刷新成果列表"
                )
            }),
        (None, None) => {
            let name = locator
                .name
                .as_deref()
                .ok_or_else(|| "缺少产物引用:需 path+registered_at（或唯一 name）".to_string())?;
            let mut matched: Vec<ArtifactCard> =
                cards.into_iter().filter(|c| c.name == name).collect();
            match matched.len() {
                1 => Ok(matched.remove(0)),
                0 => Err(format!("产物 {name} 未登记于任务 {task}")),
                count => Err(format!(
                    "任务 {task} 有 {count} 个同名产物 {name},无法按名称唯一定位;请携带完整引用 path+registered_at"
                )),
            }
        }
        _ => Err("产物引用不完整:path 与 registered_at 必须同时提供".to_string()),
    }
}

/// 已登记路径的“形态”校验:本地绝对路径 + 系统打开白名单扩展名。
/// 不要求文件存在——文件可能已缺失或条目已被隐藏,但相对路径/UNC/
/// 非白名单扩展名必须拒绝;存在性留到真正打开/删除时再查。
fn validate_registered_path(path: &str) -> Result<(), String> {
    let candidate = Path::new(path);
    if !candidate.is_absolute() {
        return Err(format!("manifest 登记了相对路径,拒绝: {path}"));
    }
    if !is_local_absolute(candidate) {
        return Err(format!("仅允许本地盘符路径,拒绝: {path}"));
    }
    let ext = candidate
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !OPEN_ALLOWED_EXTENSIONS.contains(&ext.as_str()) {
        return Err(format!("扩展名 .{ext} 不在白名单内,拒绝处理"));
    }
    Ok(())
}

/// 从右侧面板移除一个已登记产物。
///
/// `delete_file=false` 只在 sidecar 隐藏当前登记,磁盘文件保留;
/// `true` 还会删除实际文件。顺序固定:校验路径 → 写 sidecar → 删文件。
/// 删文件失败时 sidecar 已生效(面板已移除),错误向上抛给前端提示。
///
/// 定位走 [`locate_artifact`]:完整三元组优先,旧 name-only 仅唯一匹配放行,
/// 避免同名产物被移除/删除错条目。
///
/// **manifest 全程只读**:card.py 仍在并发 read-modify-write 它,
/// GUI 写回会丢更新。
pub fn remove_artifact(
    root: &Path,
    task: &str,
    locator: &ArtifactLocator,
    delete_file: bool,
) -> Result<(), String> {
    let card = locate_artifact(root, task, locator)?;
    validate_registered_path(&card.path)?;
    // 删除才要求文件存在;只隐藏时文件已缺失也允许清理登记。
    let target = if delete_file {
        Some(open_allowed(&card.path)?)
    } else {
        None
    };

    let sidecar = hidden_path(root, task)?;
    {
        let _guard = HIDDEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut hidden = read_hidden(&sidecar)?;
        let entry = HiddenEntry {
            name: card.name,
            path: card.path,
            registered_at: card.registered_at,
        };
        if !hidden.hidden.contains(&entry) {
            hidden.hidden.push(entry);
        }
        write_hidden(&sidecar, &hidden)?;
    }

    if let Some(path) = target {
        std::fs::remove_file(&path)
            .map_err(|e| format!("已从面板移除登记，但删除文件失败：{e}"))?;
    }
    Ok(())
}

/// 解析已登记产物并返回规范化路径，供“打开文件夹”使用。
pub fn reveal_artifact_path(
    root: &Path,
    task: &str,
    locator: &ArtifactLocator,
) -> Result<PathBuf, String> {
    let card = locate_artifact(root, task, locator)?;
    validate_registered_path(&card.path)?;
    // 实际定位到 Explorer 需要文件存在。
    open_allowed(&card.path)
}

/// Windows:仅本地盘符绝对路径(Disk/VerbatimDisk 前缀)。
/// UNC(\\host\share)会经 ShellExecute/SMB 触发 NTLM 认证造成哈希外泄,
/// 设备路径(\\.\)不可预测(k3 放宽审计 W2)。
#[cfg(windows)]
fn is_local_absolute(p: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        p.components().next(),
        Some(Component::Prefix(pre))
            if matches!(pre.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    )
}

/// 非 Windows:常规绝对路径。
#[cfg(not(windows))]
fn is_local_absolute(p: &Path) -> bool {
    matches!(p.components().next(), Some(std::path::Component::RootDir))
}

/// 预览读取/系统打开的放行门(k3 M1 审计 §IPC 定稿 + 2026-09-12 放宽):
/// ① **manifest 调解**——调用方只传 (task, name),服务端重读根内的
/// manifest.json 解析出路径,webview 永远不能传裸路径;② 扩展名白名单,
/// **以 canonicalize 之后的扩展名为准**(k3 放宽审计 W1:先查扩展名可被
/// 符号链接绕过——`x.docx` → 指向 `payload.exe`,系统打开即执行);
/// ③ canonicalize 后必须解析为本地盘符绝对路径(拒 UNC/设备/相对路径,W2)。
/// 原"落在 workspaces 根内"约束对读取/打开**已移除**:真实技能把交付物
/// 写在用户项目目录(如 E:\合肥方案\…)并登记原路径,根约束会拒绝全部
/// 真实产物(冒烟实测)。**删除**(office_delete_workspace)仍保留根约束。
pub fn open_allowed(path: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(path);
    if !candidate.is_absolute() {
        return Err(format!("manifest 登记了相对路径,拒绝: {path}"));
    }
    if !candidate.exists() {
        return Err(format!("文件不存在: {path}"));
    }
    // 先解析符号链接/规范化,再对**最终路径**做白名单与盘符校验
    let canonical = dunce::canonicalize(candidate).map_err(|e| format!("路径解析失败: {e}"))?;
    if !is_local_absolute(&canonical) {
        return Err(format!("仅允许本地盘符路径,拒绝: {}", canonical.display()));
    }
    let ext = canonical
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !OPEN_ALLOWED_EXTENSIONS.contains(&ext.as_str()) {
        return Err(format!("扩展名 .{ext} 不在白名单内,拒绝打开"));
    }
    Ok(canonical)
}

/// 预览读取(office_read_file)专用:在系统打开门之上剔除 html。
pub fn open_allowed_for_read(path: &str) -> Result<PathBuf, String> {
    let canonical = open_allowed(path)?;
    let ext = canonical
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !PREVIEW_READ_EXTENSIONS.contains(&ext.as_str()) {
        return Err(format!("扩展名 .{ext} 不支持网页预览,请用系统程序打开"));
    }
    Ok(canonical)
}

/// 用系统默认程序打开文件。
/// 经 tauri-plugin-opener(ShellExecuteW 语义),**不经过 cmd.exe**——
/// `cmd /c start` 对文件名做二次解析,& % ^ 等元字符即命令注入
/// (k3 P1a 审计 P0)。错误必须上抛,前端才能把“查看文件”失败提示给用户。
pub fn open_in_system(path: &Path) -> Result<(), String> {
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("打开失败:路径非 UTF-8: {path:?}"))?;
    tauri_plugin_opener::open_path(path_str, None::<&str>)
        .map_err(|e| format!("系统打开失败: {path_str}: {e}"))
}

/// 在系统文件管理器中定位产物。Windows 使用 Explorer 的 `/select,`，
/// 其他平台退化为打开父目录。路径必须由 manifest 调解后再传入。
pub fn reveal_in_system(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg("/select,")
            .arg(path)
            .spawn()
            .map_err(|e| format!("打开文件夹失败: {e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let parent = path.parent().ok_or_else(|| "产物没有父目录".to_string())?;
        let parent_str = parent
            .to_str()
            .ok_or_else(|| "产物目录不是 UTF-8".to_string())?;
        tauri_plugin_opener::open_path(parent_str, None::<&str>)
            .map_err(|e| format!("打开文件夹失败: {e}"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::fs;

    fn fresh_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qidi-office-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn documents_chinese_names_do_not_overwrite_and_reload_from_disk() {
        let root = fresh_root("documents-chinese");
        let first = import_document(&root, "session", "报告.docx", "5Lit5paH").unwrap();
        let second = import_document(&root, "session", "报告.docx", "bmV3").unwrap();
        assert_eq!(first.name, "报告.docx");
        assert_eq!(first.size, 6);
        assert_eq!(second.name, "报告 (2).docx");
        assert_ne!(first.path, second.path);
        assert_eq!(fs::read(&first.path).unwrap(), "中文".as_bytes());
        assert_eq!(fs::read(&second.path).unwrap(), b"new");
        assert!(Path::new(&first.path).is_absolute());
        assert!(Path::new(&first.path).starts_with(dunce::canonicalize(&root).unwrap()));
        let dir = Path::new(&first.path).parent().unwrap();
        fs::write(dir.join("manifest.json"), "not a manifest").unwrap();
        fs::write(dir.join("ignore.exe"), "x").unwrap();
        fs::create_dir(dir.join("folder.txt")).unwrap();
        fs::write(&second.path, b"updated").unwrap();
        let listed = list_documents(&root, "session").unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.contains(&first));
        assert_eq!(
            listed.iter().find(|d| d.name == second.name).unwrap().size,
            7
        );
        assert_eq!(
            fs::read(dir.join("manifest.json")).unwrap(),
            b"not a manifest"
        );
        assert!(!root.join("manifest.json").exists());
    }

    #[test]
    fn documents_reject_invalid_names_and_extensions() {
        let root = fresh_root("documents-names");
        for name in [
            "",
            " ",
            ".",
            "..",
            "../a.txt",
            "a/b.txt",
            "a\\b.txt",
            "C:\\a.txt",
            "a:stream.txt",
            "a\0.txt",
            "a\n.txt",
            "a\u{7f}.txt",
            "a?.txt",
            "a*.txt",
            "a<.txt",
            "a>.txt",
            "a|.txt",
            "a\".txt",
            "a.txt.",
            "a.txt ",
            "CON.txt",
            "con.docx",
            "PRN.pdf",
            "aux.csv",
            "NUL.xlsx",
            "CON .txt",
            "COM1.txt",
            "com9.doc",
            "LPT1.ppt",
            "lpt9.pptx",
            "COM¹.txt",
            "LPT².txt",
            "CONIN$.txt",
            "CONOUT$.txt",
            "CLOCK$.txt",
            "a.exe",
            "a.html",
            "a.png",
            "a.zip",
            "a",
            "a.docx.exe",
        ] {
            assert!(
                import_document(&root, "s", name, "eA==").is_err(),
                "{name:?}"
            );
        }
        assert!(import_document(&root, "s", &format!("{}.txt", "a".repeat(237)), "eA==").is_err());
        assert!(!root.join("参考资料").exists());
        for ext in DOCUMENT_EXTENSIONS {
            assert!(validate_document_name(&format!("资料.{}", ext.to_uppercase())).is_ok());
        }
        let name = format!("{}.txt", "a".repeat(236));
        import_document(&root, "s", &name, "eA==").unwrap();
        import_document(&root, "s", &name, "eA==").unwrap();
        assert_eq!(list_documents(&root, "s").unwrap().len(), 2);
    }

    #[test]
    fn documents_validate_base64_before_creating_files() {
        let root = fresh_root("documents-base64");
        for data in [
            "???",
            "data:text/plain;base64,eA==",
            "eA=",
            "eA==\n",
            "____",
        ] {
            assert!(import_document(&root, "s", "a.txt", data).is_err());
        }
        assert!(!root.join("参考资料").exists());
        assert!(decode_document("").unwrap().is_empty());
    }

    #[test]
    fn documents_enforce_encoded_and_decoded_size_limits() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        {
            let oversized = "A".repeat(MAX_DOCUMENT_BASE64_BYTES + 1);
            assert!(
                decode_document(&oversized)
                    .unwrap_err()
                    .contains("编码上限")
            );
        }
        {
            let encoded = STANDARD.encode(vec![0; MAX_DOCUMENT_BYTES]);
            assert_eq!(decode_document(&encoded).unwrap().len(), MAX_DOCUMENT_BYTES);
        }
        {
            // 32 MiB + 1 与边界值的编码长度相同,必须有解码后校验。
            let encoded = STANDARD.encode(vec![0; MAX_DOCUMENT_BYTES + 1]);
            assert_eq!(encoded.len(), MAX_DOCUMENT_BASE64_BYTES);
            assert!(decode_document(&encoded).unwrap_err().contains("单份资料"));
        }
    }

    #[test]
    fn documents_are_isolated_by_session_and_cwd() {
        let root = fresh_root("documents-isolation");
        let other = fresh_root("documents-other-cwd");
        assert!(list_documents(&root, "missing").unwrap().is_empty());
        assert!(!root.join("参考资料").exists());
        let a = import_document(&root, "A/../会话", "资料.csv", "YQ==").unwrap();
        let b = import_document(&root, "a/../会话", "资料.csv", "Yg==").unwrap();
        assert_ne!(a.path.to_lowercase(), b.path.to_lowercase());
        assert_eq!(list_documents(&root, "A/../会话").unwrap(), vec![a]);
        assert_eq!(list_documents(&root, "a/../会话").unwrap(), vec![b]);
        assert!(list_documents(&other, "A/../会话").unwrap().is_empty());
        for id in ["".to_string(), "x".repeat(MAX_DOCUMENT_SESSION_BYTES + 1)] {
            assert!(import_document(&root, &id, "a.txt", "eA==").is_err());
            assert!(list_documents(&root, &id).is_err());
        }
    }

    #[test]
    fn documents_reject_invalid_cwd_and_directory_file_collisions() {
        let root = fresh_root("documents-cwd");
        for cwd in [
            Path::new("."),
            Path::new("relative"),
            Path::new("C:relative"),
        ] {
            assert!(import_document(cwd, "s", "a.txt", "eA==").is_err());
            assert!(list_documents(cwd, "s").is_err());
        }
        #[cfg(windows)]
        for cwd in [r"\\server\share", r"\\?\UNC\server\share", r"\\.\C:\"] {
            assert!(list_documents(Path::new(cwd), "s").is_err());
        }
        fs::write(root.join("参考资料"), "keep").unwrap();
        assert!(import_document(&root, "s", "a.txt", "eA==").is_err());
        assert!(list_documents(&root, "s").is_err());
        assert_eq!(fs::read(root.join("参考资料")).unwrap(), b"keep");
    }

    #[cfg(any(unix, windows))]
    fn document_test_symlink(target: &Path, link: &Path, directory: bool) -> bool {
        #[cfg(unix)]
        let result = {
            let _ = directory;
            std::os::unix::fs::symlink(target, link)
        };
        #[cfg(windows)]
        let result = if directory {
            // 目录场景优先 junction(无需提权);目标不存在时才回退 symlink_dir。
            if crate::test_support::create_junction(link, target) {
                return true;
            }
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        };
        #[cfg(windows)]
        if result
            .as_ref()
            .is_err_and(|e| e.raw_os_error() == Some(1314))
        {
            crate::test_support::skip_permission_test("office documents symlink");
            return false;
        }
        result.unwrap();
        true
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn documents_reject_symlink_directories_at_every_level() {
        let outside = fresh_root("documents-link-outside");
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        fs::create_dir(outside.join("nested")).unwrap();
        for level in ["cwd", "ancestor", "references", "session"] {
            let root = fresh_root(&format!("documents-link-{level}"));
            let (cwd, link) = match level {
                "cwd" => (root.join("alias"), root.join("alias")),
                "ancestor" => (root.join("alias/nested"), root.join("alias")),
                "references" => (root.clone(), root.join("参考资料")),
                _ => {
                    fs::create_dir(root.join("参考资料")).unwrap();
                    (
                        root.clone(),
                        root.join("参考资料")
                            .join(document_session_component("s").unwrap()),
                    )
                }
            };
            if !document_test_symlink(&outside, &link, true) {
                return;
            }
            assert!(
                import_document(&cwd, "s", "a.txt", "eA==").is_err(),
                "{level}"
            );
            assert!(list_documents(&cwd, "s").is_err(), "{level}");
            assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
            assert!(!outside.join("a.txt").exists());
            assert!(!outside.join("参考资料").exists());
        }
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn documents_reject_symlink_files_including_dangling_links() {
        let outside = fresh_root("documents-file-link-outside");
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        for target in ["keep.txt", "missing.txt"] {
            let root = fresh_root(&format!("documents-file-link-{target}"));
            let dir = document_directory(&root, "s", true).unwrap().unwrap();
            if !document_test_symlink(&outside.join(target), &dir.join("a.txt"), false) {
                return;
            }
            assert!(import_document(&root, "s", "a.txt", "eA==").is_err());
            assert!(list_documents(&root, "s").is_err());
            assert!(!dir.join("a (2).txt").exists());
        }
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
        assert!(!outside.join("missing.txt").exists());
    }

    fn write_manifest(root: &Path, task: &str, artifacts: serde_json::Value) {
        let dir = root.join(task);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&artifacts).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn list_workspaces_sorted_with_counts() {
        let root = fresh_root("list");
        write_manifest(
            &root,
            "bbb",
            serde_json::json!({"task":"bbb","artifacts":[
                {"path":"x.docx","name":"x.docx","size":1,"mtime":1.0,"registered_at":2.0,"skill":"s","note":""},
                {"path":"y.xlsx","name":"y.xlsx","size":1,"mtime":1.0,"registered_at":2.0,"skill":"s","note":""}
            ]}),
        );
        write_manifest(
            &root,
            "aaa",
            serde_json::json!({"task":"aaa","artifacts":[]}),
        );
        fs::create_dir_all(root.join("no-manifest")).unwrap();
        fs::write(root.join("a-file.txt"), "x").unwrap(); // 文件不算工作区

        let list = list_workspaces(&root);
        let names: Vec<&str> = list.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["aaa", "bbb", "no-manifest"]);
        assert_eq!(
            list.iter()
                .find(|w| w.name == "bbb")
                .unwrap()
                .artifact_count,
            2
        );
    }

    #[test]
    fn read_manifest_rejects_path_traversal() {
        let root = fresh_root("traverse");
        assert!(read_manifest(&root, "../other").is_err());
        assert!(read_manifest(&root, "a\\b").is_err());
        assert!(read_manifest(&root, "..").is_err());
        assert!(read_manifest(&root, ".").is_err());
        assert!(read_manifest(&root, "C:").is_err());
        assert!(read_manifest(&root, "").is_err());
    }

    #[test]
    fn read_manifest_missing_is_empty() {
        let root = fresh_root("missing");
        assert!(read_manifest(&root, "nope").unwrap().is_empty());
    }

    fn artifact_json(path: &Path, name: &str, registered_at: f64) -> serde_json::Value {
        serde_json::json!({
            "path": path.to_str().unwrap(),
            "name": name,
            "size": 4,
            "mtime": 1.0,
            "registered_at": registered_at,
            "skill": "office",
            "note": ""
        })
    }

    fn sidecar_path(root: &Path, task: &str) -> PathBuf {
        root.join(task).join(".qidiwork-hidden.json")
    }

    /// 旧调用形态:只给 name(仅唯一匹配时放行)。
    fn by_name(name: &str) -> ArtifactLocator {
        ArtifactLocator {
            name: Some(name.to_string()),
            ..ArtifactLocator::default()
        }
    }

    /// 新调用形态:task+path+registered_at 完整引用。
    fn by_ref(path: &Path, registered_at: f64) -> ArtifactLocator {
        ArtifactLocator {
            path: Some(path.to_string_lossy().to_string()),
            registered_at: Some(registered_at),
            name: None,
        }
    }

    // ---- P0-3:同名产物消歧 / 陈旧引用 / 重复三元组 ----

    #[test]
    fn same_name_artifacts_resolve_by_full_reference() {
        let root = fresh_root("same-name-locate");
        let first = root.join("报告.docx");
        let second = root.join("sub/报告.docx");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(&first, "one").unwrap();
        fs::write(&second, "two").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [
                    artifact_json(&first, "报告.docx", 10.0),
                    artifact_json(&second, "报告.docx", 20.0)
                ]
            }),
        );

        // 完整引用各自命中各自的条目
        let a = locate_artifact(&root, "default", &by_ref(&first, 10.0)).unwrap();
        let b = locate_artifact(&root, "default", &by_ref(&second, 20.0)).unwrap();
        assert_eq!(a.path, first.to_string_lossy());
        assert_eq!(b.path, second.to_string_lossy());
        assert_ne!(a.path, b.path);
    }

    #[test]
    fn name_only_is_rejected_when_duplicates_exist() {
        let root = fresh_root("same-name-ambiguous");
        let first = root.join("报告.docx");
        let second = root.join("sub/报告.docx");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(&first, "one").unwrap();
        fs::write(&second, "two").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [
                    artifact_json(&first, "报告.docx", 10.0),
                    artifact_json(&second, "报告.docx", 20.0)
                ]
            }),
        );

        let err = locate_artifact(&root, "default", &by_name("报告.docx")).unwrap_err();
        assert!(err.contains("同名产物"), "err={err}");
        // 删除入口同样必须拒绝,不能按名称删掉第一份
        let err = remove_artifact(&root, "default", &by_name("报告.docx"), true).unwrap_err();
        assert!(err.contains("同名产物"), "err={err}");
        assert!(first.exists() && second.exists(), "歧义引用不得删任何文件");
    }

    #[test]
    fn stale_reference_is_rejected() {
        let root = fresh_root("same-name-stale");
        let path = root.join("报告.docx");
        fs::write(&path, "one").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&path, "报告.docx", 10.0)]
            }),
        );

        // 陈旧 registered_at(文件被重新登记过)必须报失效,而不是落到别的条目
        let err = locate_artifact(&root, "default", &by_ref(&path, 9.0)).unwrap_err();
        assert!(err.contains("引用已失效"), "err={err}");
        // 陈旧 path 同理
        let other = root.join("旧路径.docx");
        let err = locate_artifact(&root, "default", &by_ref(&other, 10.0)).unwrap_err();
        assert!(err.contains("引用已失效"), "err={err}");
    }

    #[test]
    fn partial_reference_is_rejected() {
        let root = fresh_root("partial-exclusive");
        let path = root.join("报告.docx");
        fs::write(&path, "one").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&path, "报告.docx", 10.0)]
            }),
        );

        // 只给 path 或只给 registered_at 都不足以唯一定位
        let only_path = ArtifactLocator {
            path: Some(path.to_string_lossy().to_string()),
            registered_at: None,
            name: None,
        };
        assert!(locate_artifact(&root, "default", &only_path).is_err());
        let only_ts = ArtifactLocator {
            path: None,
            registered_at: Some(10.0),
            name: None,
        };
        assert!(locate_artifact(&root, "default", &only_ts).is_err());
        // 什么都没有
        assert!(locate_artifact(&root, "default", &ArtifactLocator::default()).is_err());
    }

    #[test]
    fn duplicate_triplets_are_consistent_across_operations() {
        let root = fresh_root("duplicate-triplet");
        let path = root.join("报告.docx");
        fs::write(&path, "one").unwrap();
        // card.py 重复登记同一三元组(旧样本文档确实出现过):两条都能被
        // 完整引用定位,按名称定位因歧义被拒。
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [
                    artifact_json(&path, "报告.docx", 10.0),
                    artifact_json(&path, "报告.docx", 10.0)
                ]
            }),
        );
        let found = locate_artifact(&root, "default", &by_ref(&path, 10.0)).unwrap();
        assert_eq!(found.path, path.to_string_lossy());
        assert!(locate_artifact(&root, "default", &by_name("报告.docx")).is_err());

        // sidecar 以三元组为键:重复登记的同一条产物一起隐藏(它们本就是同一
        // 个产物,不应该留下一份"半可见"的副本)。
        remove_artifact(&root, "default", &by_ref(&path, 10.0), false).unwrap();
        let visible = visible_artifacts(&root, "default").unwrap();
        assert_eq!(visible.len(), 0, "重复三元组命中同一条 sidecar 登记");
    }

    // ---- P1-5:任务目录统一边界(canonical + reparse point) ----

    #[test]
    fn task_dir_must_be_real_directory_and_single_component() {
        let root = fresh_root("task-dir-boundary");
        fs::write(root.join("not-a-dir"), "x").unwrap();
        let err = read_manifest(&root, "not-a-dir").unwrap_err();
        assert!(err.contains("普通文件占用"), "err={err}");
        assert!(read_manifest(&root, "../outside").is_err());
        assert!(checked_task_dir(&root, "sub/dir").is_err());
        // 目录缺失 = 尚无登记:读空,不报错也不创建
        assert!(read_manifest(&root, "ghost").unwrap().is_empty());
        assert!(checked_task_dir(&root, "ghost").unwrap().is_none());
        assert!(!root.join("ghost").exists(), "边界检查不得创建目录");
    }

    #[test]
    fn linked_task_dir_is_rejected_everywhere() {
        let root = fresh_root("linked-task");
        let outside =
            std::env::temp_dir().join(format!("qidi-office-linked-outside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("manifest.json"), "{\"artifacts\":[]}").unwrap();
        let link = root.join("evil");
        #[cfg(windows)]
        let created_ok = crate::test_support::create_junction(&link, &outside)
            || std::os::windows::fs::symlink_dir(&outside, &link).is_ok();
        #[cfg(not(windows))]
        let created_ok = std::os::unix::fs::symlink(&outside, &link).is_ok();
        if !created_ok {
            // 目录场景 junction 本应无需提权;仍失败时计数,发布门禁会失败。
            crate::test_support::skip_permission_test("office linked task dir");
            let _ = fs::remove_dir_all(&outside);
            return;
        }

        let err = read_manifest(&root, "evil").unwrap_err();
        assert!(
            err.contains("符号链接") || err.contains("重解析点"),
            "err={err}"
        );
        assert!(visible_artifacts(&root, "evil").is_err());
        assert!(checked_task_dir(&root, "evil").is_err());
        assert!(
            remove_artifact(&root, "evil", &by_name("x.md"), false).is_err(),
            "链接任务目录不得作为写入目标"
        );
        let names: Vec<String> = list_workspaces(&root).into_iter().map(|w| w.name).collect();
        assert!(
            !names.contains(&"evil".to_string()),
            "链接目录不得列为工作区"
        );
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn hide_artifact_writes_sidecar_without_touching_manifest() {
        let root = fresh_root("hide-sidecar");
        let file = root.join("report.md");
        fs::write(&file, "keep").unwrap();
        let manifest = serde_json::json!({
            "task": "default",
            "custom": {"keep": true},
            "artifacts": [artifact_json(&file, "report.md", 2.0)]
        });
        write_manifest(&root, "default", manifest.clone());

        remove_artifact(&root, "default", &by_name("report.md"), false).unwrap();

        assert!(file.exists(), "仅从面板移除不能删除磁盘文件");
        let raw = fs::read_to_string(root.join("default/manifest.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
            manifest,
            "manifest 必须保持 GUI 未写入的原样"
        );
        let sidecar: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(sidecar_path(&root, "default")).unwrap())
                .unwrap();
        assert_eq!(sidecar["hidden"][0]["name"], "report.md");
        assert_eq!(sidecar["hidden"][0]["path"], file.to_str().unwrap());
        assert_eq!(sidecar["hidden"][0]["registered_at"], 2.0);
        assert!(visible_artifacts(&root, "default").unwrap().is_empty());
        let count = list_workspaces(&root)
            .iter()
            .find(|w| w.name == "default")
            .unwrap()
            .artifact_count;
        assert_eq!(count, 0, "工作区计数也必须过滤隐藏登记");
    }

    #[test]
    fn re_registration_with_new_registered_at_becomes_visible_again() {
        let root = fresh_root("hide-reregister");
        let file = root.join("report.md");
        fs::write(&file, "keep").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&file, "report.md", 2.0)]
            }),
        );
        remove_artifact(&root, "default", &by_name("report.md"), false).unwrap();
        assert!(visible_artifacts(&root, "default").unwrap().is_empty());

        // card.py 重新登记同一文件(新 registered_at):三元组不再命中,重新可见。
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&file, "report.md", 3.0)]
            }),
        );
        let visible = visible_artifacts(&root, "default").unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].registered_at, 3.0);
        assert!(file.exists(), "隐藏登记不得影响磁盘文件");

        let hidden = read_hidden(&sidecar_path(&root, "default")).unwrap();
        assert!(
            hidden.hidden.iter().any(|h| h.registered_at == 2.0),
            "旧三元组必须保留在 sidecar 中"
        );
    }

    #[test]
    fn hidden_matches_name_path_and_registered_at_triple() {
        let root = fresh_root("hide-triple");
        let first = root.join("first").join("a.md");
        let second = root.join("second").join("a.md");
        fs::create_dir_all(first.parent().unwrap()).unwrap();
        fs::create_dir_all(second.parent().unwrap()).unwrap();
        fs::write(&first, "x").unwrap();
        fs::write(&second, "x").unwrap();

        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [
                    artifact_json(&first, "a.md", 2.0),
                    artifact_json(&second, "a.md", 2.0)
                ]
            }),
        );
        // 两个同名不同路径:必须用完整引用定位,不能按名称歧义隐藏。
        remove_artifact(&root, "default", &by_ref(&first, 2.0), false).unwrap();

        let visible = visible_artifacts(&root, "default").unwrap();
        assert_eq!(visible.len(), 1, "同名不同路径的登记不能一起隐藏");
        assert_eq!(visible[0].path, second.to_str().unwrap());

        // 被隐藏的那条以新 registered_at 重新登记 → 重新可见。
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [
                    artifact_json(&first, "a.md", 5.0),
                    artifact_json(&second, "a.md", 2.0)
                ]
            }),
        );
        assert_eq!(visible_artifacts(&root, "default").unwrap().len(), 2);
    }

    #[test]
    fn delete_artifact_removes_file_but_keeps_manifest() {
        let root = fresh_root("artifact-delete");
        let file = root.join("report.docx");
        fs::write(&file, "delete").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&file, "report.docx", 2.0)]
            }),
        );

        remove_artifact(&root, "default", &by_name("report.docx"), true).unwrap();

        assert!(!file.exists(), "删除文件模式必须移除实际文件");
        assert_eq!(
            read_manifest(&root, "default").unwrap().len(),
            1,
            "manifest 不得被 GUI 写回"
        );
        assert!(visible_artifacts(&root, "default").unwrap().is_empty());
    }

    #[test]
    fn delete_file_failure_still_hides_and_reports_error() {
        let root = fresh_root("artifact-delete-fail");
        // 目录占用白名单扩展名:remove_file 必然失败,用于验证 sidecar 先落地。
        let dir = root.join("locked.docx");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("child.txt"), "x").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&dir, "locked.docx", 2.0)]
            }),
        );

        let err = remove_artifact(&root, "default", &by_name("locked.docx"), true).unwrap_err();
        assert!(err.contains("删除文件失败"), "{err}");
        assert!(dir.exists(), "删除失败时目录必须原样保留");
        let hidden = read_hidden(&sidecar_path(&root, "default")).unwrap();
        assert_eq!(hidden.hidden.len(), 1, "删文件失败前 sidecar 必须已生效");
        assert!(visible_artifacts(&root, "default").unwrap().is_empty());
    }

    #[test]
    fn corrupt_hidden_file_is_reported_not_treated_as_empty() {
        let root = fresh_root("hidden-corrupt");
        let file = root.join("report.md");
        fs::write(&file, "x").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&file, "report.md", 2.0)]
            }),
        );
        let sidecar = sidecar_path(&root, "default");
        fs::write(&sidecar, b"{not json").unwrap();

        let err = visible_artifacts(&root, "default").unwrap_err();
        assert!(err.contains("损坏"), "{err}");
        assert!(remove_artifact(&root, "default", &by_name("report.md"), false).is_err());
        assert_eq!(
            fs::read(&sidecar).unwrap(),
            b"{not json",
            "损坏文件必须原样保留供排查"
        );
        assert_eq!(
            read_manifest(&root, "default").unwrap().len(),
            1,
            "manifest 不受 sidecar 损坏影响"
        );
    }

    #[test]
    fn list_workspaces_falls_back_to_raw_count_when_sidecar_corrupt() {
        let root = fresh_root("hidden-list-corrupt");
        let file = root.join("report.md");
        fs::write(&file, "x").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&file, "report.md", 2.0)]
            }),
        );
        let sidecar = sidecar_path(&root, "default");
        fs::write(&sidecar, b"{broken").unwrap();

        let count = list_workspaces(&root)
            .iter()
            .find(|w| w.name == "default")
            .unwrap()
            .artifact_count;
        assert_eq!(
            count, 1,
            "sidecar 损坏时不得静默计 0,必须回退原始 manifest 数量"
        );
        assert_eq!(
            fs::read(&sidecar).unwrap(),
            b"{broken",
            "损坏 sidecar 必须原样保留供排查"
        );
    }

    #[test]
    fn oversized_hidden_file_is_rejected() {
        let root = fresh_root("hidden-oversize");
        write_manifest(
            &root,
            "default",
            serde_json::json!({"task":"default","artifacts":[]}),
        );
        let sidecar = sidecar_path(&root, "default");
        fs::write(&sidecar, vec![b' '; MAX_MANIFEST_BYTES as usize + 1]).unwrap();

        let err = visible_artifacts(&root, "default").unwrap_err();
        assert!(err.contains("上限"), "{err}");
    }

    #[test]
    fn missing_hidden_file_means_nothing_hidden() {
        let root = fresh_root("hidden-missing");
        let file = root.join("report.md");
        fs::write(&file, "x").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&file, "report.md", 2.0)]
            }),
        );

        assert_eq!(visible_artifacts(&root, "default").unwrap().len(), 1);
        assert!(remove_artifact(&root, "default", &by_name("missing.md"), false).is_err());
        assert!(
            !sidecar_path(&root, "default").exists(),
            "未命中登记不得创建 sidecar"
        );
    }

    #[test]
    fn hidden_registration_still_validates_path_form() {
        let root = fresh_root("hidden-form");
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [serde_json::json!({
                    "path": "relative/report.md", "name": "report.md", "size": 4,
                    "mtime": 1.0, "registered_at": 2.0, "skill": "office", "note": ""
                })]
            }),
        );
        assert!(
            remove_artifact(&root, "default", &by_name("report.md"), false).is_err(),
            "相对路径必须拒绝"
        );

        let evil = root.join("payload.exe");
        fs::write(&evil, "x").unwrap();
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&evil, "payload.exe", 2.0)]
            }),
        );
        assert!(
            remove_artifact(&root, "default", &by_name("payload.exe"), false).is_err(),
            "非白名单扩展名必须拒绝"
        );

        // 文件缺失:隐藏仍可用(只要求路径形态合法)。
        let missing = root.join("missing.md");
        write_manifest(
            &root,
            "default",
            serde_json::json!({
                "task": "default",
                "artifacts": [artifact_json(&missing, "missing.md", 2.0)]
            }),
        );
        remove_artifact(&root, "default", &by_name("missing.md"), false).unwrap();
        assert!(visible_artifacts(&root, "default").unwrap().is_empty());
        assert!(!missing.exists());
    }

    #[test]
    fn concurrent_hides_are_serialized_without_lost_updates() {
        let root = fresh_root("hidden-concurrency");
        let mut artifacts = Vec::new();
        for index in 0..8 {
            let name = format!("f{index}.md");
            let path = root.join(&name);
            fs::write(&path, "x").unwrap();
            artifacts.push(artifact_json(&path, &name, 2.0));
        }
        write_manifest(
            &root,
            "default",
            serde_json::json!({"task":"default","artifacts": artifacts}),
        );

        let root = std::sync::Arc::new(root);
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let root = root.clone();
                std::thread::spawn(move || {
                    remove_artifact(&root, "default", &by_name(&format!("f{index}.md")), false)
                        .unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let hidden = read_hidden(&sidecar_path(&root, "default")).unwrap();
        assert_eq!(hidden.hidden.len(), 8, "并发隐藏不得丢更新");
        assert!(visible_artifacts(&root, "default").unwrap().is_empty());
    }

    #[test]
    fn markdown_extension_is_system_open_only() {
        let root = fresh_root("markdown-ext");
        let note = root.join("notes.markdown");
        fs::write(&note, "# t").unwrap();
        assert!(
            open_allowed(note.to_str().unwrap()).is_ok(),
            "markdown 必须在系统打开白名单内"
        );
        assert!(
            open_allowed_for_read(note.to_str().unwrap()).is_err(),
            "markdown 不进网页预览白名单"
        );
    }

    /// schema 回归(k3 P1a 审计 §3):fixture 直接取 card.py 真实产出的
    /// manifest(mtime/registered_at 为 float 秒,skill/note 可空)。
    #[test]
    fn real_card_py_manifest_parses() {
        let root = fresh_root("schema");
        let real = r#"{
 "task": "default",
 "artifacts": [
  {
   "path": "C:/Users/ASUS/.qidi/office-workspaces/default/office-e2e-report.txt",
   "name": "office-e2e-report.txt",
   "size": 43,
   "mtime": 1788624239.6703873,
   "registered_at": 1788624244.6703873,
   "skill": "office-tools",
   "note": ""
  },
  {
   "path": "C:/Users/ASUS/.qidi/office-workspaces/default/函.docx",
   "name": "函.docx",
   "size": 38000,
   "mtime": 1788624244.5,
   "registered_at": 1788624245.1,
   "skill": "bid-write",
   "note": "高亮"
  }
 ]
}"#;
        fs::create_dir_all(root.join("default")).unwrap();
        fs::write(root.join("default").join("manifest.json"), real).unwrap();
        // 显式允许:回归测试锚点——真实 schema 若解析失败,测试必须 panic
        #[allow(clippy::expect_used)]
        let cards = read_manifest(&root, "default").expect("真实 schema 必须可解析");
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].skill, "office-tools");
        assert!((cards[0].mtime - 1788624239.6703873).abs() < 1e-9);
        assert_eq!(cards[1].name, "函.docx", "中文文件名");
        assert_eq!(cards[1].note, "高亮");
    }

    #[test]
    fn open_allowed_enforces_extension_and_allows_registered_out_of_root() {
        let root = fresh_root("open");
        let inside = root.join("report.docx");
        fs::write(&inside, "x").unwrap();
        let inside_txt = root.join("notes.txt");
        fs::write(&inside_txt, "x").unwrap();
        // 真实技能把交付物写在项目目录并登记原路径(2026-09-12 放宽):
        // 根外的白名单格式文件必须放行(manifest 调解是信任边界)
        let outside_dir = std::env::temp_dir().join(format!("qidi-outside-{}", std::process::id()));
        fs::create_dir_all(&outside_dir).unwrap();
        let outside = outside_dir.join("deliverable.docx");
        fs::write(&outside, "x").unwrap();
        let wrong_ext = root.join("archive.zip");
        fs::write(&wrong_ext, "x").unwrap();

        assert!(open_allowed(inside.to_str().unwrap()).is_ok());
        assert!(open_allowed(inside_txt.to_str().unwrap()).is_ok());
        assert!(
            open_allowed(wrong_ext.to_str().unwrap()).is_err(),
            "zip 不在白名单"
        );
        assert!(
            open_allowed(outside.to_str().unwrap()).is_ok(),
            "根外白名单格式放行(真实交付物路径)"
        );
        assert!(open_allowed(root.join("nope.docx").to_str().unwrap()).is_err());
    }

    #[test]
    fn open_allowed_rejects_relative_and_read_rejects_html() {
        let root = fresh_root("open2");
        // 相对路径拒绝(k3 放宽审计 W2:按 GUI 进程 CWD 解析不可预测)
        assert!(open_allowed("some/relative/report.md").is_err());

        // html:系统打开放行,预览读取拒绝(W3:html 字节进 webview=潜在 XSS)
        let page = root.join("page.html");
        fs::write(&page, "<p>x</p>").unwrap();
        assert!(open_allowed(page.to_str().unwrap()).is_ok());
        assert!(open_allowed_for_read(page.to_str().unwrap()).is_err());

        // md:两条链都放行
        let notes = root.join("notes.md");
        fs::write(&notes, "# t").unwrap();
        assert!(open_allowed_for_read(notes.to_str().unwrap()).is_ok());
    }
}
