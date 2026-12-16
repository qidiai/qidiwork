//! 标书体检闭环（评分响应 + 废标核对 + 资料授权 + 可读报告）。
//!
//! 输入（项目目录内，均可选）：
//! - `bid.project.json`（已有清单；新增 `project_id` / `client` / `bid_deadline`）
//! - `bid.scoring.json`（评分项 + 废标项）
//! - `bid.materials.json`（人员/证书/业绩资料库）
//! - `bid.authorizations.json`（跨项目复用授权记录）
//!
//! 输出：`标书体检报告.md` + 可序列化 `HealthReport`。
//!
//! 硬规则：跨项目复用资料必须有显式授权记录；没有记录 = 待授权 = 报告不通过。
//! 本模块不解析招标文件，评分表由 agent/人工先产出 JSON。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use super::model::{days_from_ymd, ymd_from_days};
use super::path_guard::{FileKind, resolve_project_file};
use super::project::{self, ProjectManifest};
use super::{BidError, BidResult};

pub const SCORING_FILE: &str = "bid.scoring.json";
pub const MATERIALS_FILE: &str = "bid.materials.json";
pub const AUTHORIZATIONS_FILE: &str = "bid.authorizations.json";
pub const DEFAULT_REPORT_FILE: &str = "标书体检报告.md";

// ---------------------------------------------------------------------------
// 输入模型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScoringFile {
    pub items: Vec<ScoringItem>,
    pub disqualification: Vec<DisqualificationItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScoringItem {
    pub id: String,
    pub category: String,
    pub title: String,
    pub max_score: f32,
    pub criteria: String,
    pub response: ResponseRef,
    /// 该评分项引用的资料 id（与章节内 `<!-- 资料: M01 -->` 合并）
    pub materials: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ResponseRef {
    /// 精确章节文件（相对项目根，如 `chapters/03-施工方案.md`）
    pub chapter: Option<String>,
    /// 章节标题（如 `3.2 施工部署`；允许省编号）
    pub section: Option<String>,
    /// 章节内必须出现的关键词
    pub keywords: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DisqualificationItem {
    pub id: String,
    pub title: String,
    pub check: String,
    /// 人工确认已核对（也可用章节内 `<!-- 废标: D01 -->`）
    pub checked: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaterialsFile {
    pub items: Vec<MaterialItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaterialItem {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub source_project: String,
    /// `project`（默认）或 `shared`；两者跨项目都必须有授权记录。
    pub scope: String,
    pub authorized_projects: Vec<String>,
    pub fields: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Authorization {
    pub material_id: String,
    pub from_project: String,
    pub to_project: String,
    pub authorized_by: String,
    pub authorized_at: String,
    pub scope: String,
    /// `YYYY-MM-DD`；空 = 不限期
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
}

// ---------------------------------------------------------------------------
// 报告模型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ProjectInfo {
    pub id: String,
    pub title: String,
    pub client: String,
    pub bid_deadline: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScoringRow {
    pub id: String,
    pub category: String,
    pub title: String,
    pub max_score: f32,
    pub chapter: String,
    pub section: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScoringReport {
    pub configured: bool,
    pub total: usize,
    pub responded: usize,
    pub partial: usize,
    pub missing: usize,
    pub items: Vec<ScoringRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisqualificationRow {
    pub id: String,
    pub title: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisqualificationReport {
    pub total: usize,
    pub checked: usize,
    pub missing: usize,
    pub items: Vec<DisqualificationRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaterialRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub source_project: String,
    pub used_in: Vec<String>,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaterialsReport {
    pub total: usize,
    pub authorized: usize,
    pub pending: usize,
    pub missing: usize,
    pub items: Vec<MaterialRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StructureReport {
    pub ok: bool,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    pub project: ProjectInfo,
    pub scoring: ScoringReport,
    pub disqualification: DisqualificationReport,
    pub materials: MaterialsReport,
    pub structure: StructureReport,
    pub ok: bool,
    pub generated_at: String,
}

// ---------------------------------------------------------------------------
// 分析入口
// ---------------------------------------------------------------------------

pub fn analyze(dir: &Path) -> BidResult<HealthReport> {
    let manifest = project::load_manifest(dir)?;
    // 缺失/不可读的章节不再直接 Err:进入结构问题,报告仍可读(体检 P0-4)。
    let (chapters, mut chapter_problems) = load_chapters(dir, &manifest)?;
    let scoring = load_optional::<ScoringFile>(dir, SCORING_FILE)?.unwrap_or_default();
    let materials = load_optional::<MaterialsFile>(dir, MATERIALS_FILE)?.unwrap_or_default();
    let authorizations =
        load_optional::<Vec<Authorization>>(dir, AUTHORIZATIONS_FILE)?.unwrap_or_default();

    let current_project = current_project_key(&manifest);
    let today = today_local_string();

    let scoring_report = analyze_scoring(&scoring.items, &chapters);
    let disq_report = analyze_disqualification(&scoring.disqualification, &chapters);
    let material_report = analyze_materials(
        &materials.items,
        &authorizations,
        &chapters,
        &scoring.items,
        &current_project,
        &today,
    );
    let mut problems = project::validate_project(dir)?;
    problems.append(&mut chapter_problems);
    let structure = StructureReport {
        ok: problems.is_empty(),
        problems: problems.clone(),
    };

    let scoring_ok =
        !scoring_report.configured || (scoring_report.missing == 0 && scoring_report.partial == 0);
    let materials_ok = material_report.pending == 0 && material_report.missing == 0;
    let ok = scoring_ok && disq_report.missing == 0 && materials_ok && structure.ok;

    Ok(HealthReport {
        project: ProjectInfo {
            id: current_project,
            title: manifest.title,
            client: manifest.client.unwrap_or_default(),
            bid_deadline: manifest.bid_deadline.unwrap_or_default(),
        },
        scoring: scoring_report,
        disqualification: disq_report,
        materials: material_report,
        structure,
        ok,
        generated_at: now_string(),
    })
}

/// 记录一次跨项目资料复用授权；写 `bid.authorizations.json`。
///
/// 这是用户明确确认授权后的落盘动作。未授权调用不应发生；调用方负责
/// 在 UI/对话里取得用户确认。
///
/// 硬约束（体检 P0-4）：
/// - 来源项目必须非空且与资料库一致；本项目自有资料不接受"跨项目授权"；
/// - 资料 `scope` 必须是 `project` / `shared`，未知值 fail-closed；
/// - `expires_at` 严格按 `YYYY-MM-DD` 解析（日历真实存在）且不得早于本地今天；
/// - 只**追加**，不删除历史记录；读—改—写全程持跨进程锁，最终原子替换。
pub fn authorize_material(
    dir: &Path,
    material_id: &str,
    authorized_by: &str,
    scope: &str,
    expires_at: Option<String>,
) -> BidResult<()> {
    if material_id.trim().is_empty() {
        return Err(BidError::new("资料编号为空"));
    }
    if authorized_by.trim().is_empty() {
        return Err(BidError::new("请填写授权人"));
    }
    let material_id = material_id.trim();
    let today = today_local_string();
    let today_days = days_from_ymd(&today).unwrap_or(i64::MAX);
    let expires_at = match expires_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) => {
            let days = days_from_ymd(raw).ok_or_else(|| {
                BidError::new(format!("授权到期日格式非法（需 YYYY-MM-DD）: {raw}"))
            })?;
            if days < today_days {
                return Err(BidError::new(format!("授权到期日已过期: {raw}")));
            }
            Some(raw.to_string())
        }
    };

    let manifest = project::load_manifest(dir)?;
    let materials = load_optional::<MaterialsFile>(dir, MATERIALS_FILE)?.unwrap_or_default();
    let material = materials
        .items
        .iter()
        .find(|m| m.id == material_id)
        .ok_or_else(|| BidError::new(format!("资料库中没有 {material_id}")))?;
    if material_scope(material).is_none() {
        return Err(BidError::new(format!(
            "资料 {material_id} 的 scope 非法（只能是 project / shared）: {}",
            material.scope
        )));
    }
    let from_project = material.source_project.trim();
    if from_project.is_empty() {
        return Err(BidError::new(format!(
            "资料 {material_id} 未填写来源项目，无法确认授权来源"
        )));
    }
    let to_project = current_project_key(&manifest);
    if from_project == to_project {
        return Err(BidError::new(format!(
            "资料 {material_id} 属于本项目自有资料，无需跨项目授权"
        )));
    }

    let auth_path = dir.join(AUTHORIZATIONS_FILE);
    // 跨进程锁 + 追加式写入:并发/崩溃都不会丢历史授权轨迹。
    let _lock = AuthorizationsLock::acquire(&auth_path)?;
    let mut auths: Vec<Authorization> = if auth_path.exists() {
        serde_json::from_str(&std::fs::read_to_string(&auth_path)?)
            .map_err(|e| BidError::new(format!("解析 {AUTHORIZATIONS_FILE} 失败: {e}")))?
    } else {
        Vec::new()
    };

    let scope_text = if scope.trim().is_empty() {
        "仅用于本项目投标文件".to_string()
    } else {
        scope.trim().to_string()
    };
    // 幂等只看**最新**记录:同一三元组早先有效、后来被撤销时,旧记录不能
    // 让本次重新授权变成空操作(否则撤销状态永远无法覆盖)。
    let duplicate = latest_authorization_index(&auths, material_id, from_project, &to_project)
        .map(|i| &auths[i])
        .is_some_and(|a| {
            a.revoked_at
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
                && a.expires_at == expires_at
                && a.scope == scope_text
                && a.authorized_by.trim() == authorized_by.trim()
        });
    if duplicate {
        return Ok(());
    }

    auths.push(Authorization {
        material_id: material_id.to_string(),
        from_project: from_project.to_string(),
        to_project,
        authorized_by: authorized_by.trim().to_string(),
        authorized_at: now_string(),
        scope: scope_text,
        expires_at,
        revoked_at: None,
    });
    write_json_atomic(&auth_path, &auths)
}

/// 撤销一次跨项目资料复用授权；追加一条「已撤销」记录到
/// `bid.authorizations.json`。
///
/// 语义：
/// - 只**追加**，不修改历史；最新记录（按 `authorized_at` / 文件顺序）带
///   `revoked_at`，因此 [`authorization_verdict`] 会把该资料重新判为待授权；
/// - 与 [`authorize_material`] 共用跨进程锁与原子写；
/// - 最新记录已经是撤销态 → 幂等 `Ok(())`，不重复追加；
/// - 没有可撤销的授权记录 → 明确报错（不会凭空创建记录）。
///
/// `revoked_by` 为空时记为 `revoke`（审计字段 `authorized_by` 不允许空串）。
pub fn revoke_authorization(
    dir: &Path,
    material_id: &str,
    revoked_by: Option<&str>,
) -> BidResult<()> {
    if material_id.trim().is_empty() {
        return Err(BidError::new("资料编号为空"));
    }
    let material_id = material_id.trim();
    let manifest = project::load_manifest(dir)?;
    let materials = load_optional::<MaterialsFile>(dir, MATERIALS_FILE)?.unwrap_or_default();
    let material = materials
        .items
        .iter()
        .find(|m| m.id == material_id)
        .ok_or_else(|| BidError::new(format!("资料库中没有 {material_id}")))?;
    if material_scope(material).is_none() {
        return Err(BidError::new(format!(
            "资料 {material_id} 的 scope 非法（只能是 project / shared）: {}",
            material.scope
        )));
    }
    let from_project = material.source_project.trim();
    if from_project.is_empty() {
        return Err(BidError::new(format!(
            "资料 {material_id} 未填写来源项目，无法撤销授权"
        )));
    }
    let to_project = current_project_key(&manifest);
    if from_project == to_project {
        return Err(BidError::new(format!(
            "资料 {material_id} 属于本项目自有资料，没有跨项目授权可撤销"
        )));
    }

    let auth_path = dir.join(AUTHORIZATIONS_FILE);
    let _lock = AuthorizationsLock::acquire(&auth_path)?;
    let mut auths: Vec<Authorization> = if auth_path.exists() {
        serde_json::from_str(&std::fs::read_to_string(&auth_path)?)
            .map_err(|e| BidError::new(format!("解析 {AUTHORIZATIONS_FILE} 失败: {e}")))?
    } else {
        Vec::new()
    };

    let Some(idx) = latest_authorization_index(&auths, material_id, from_project, &to_project)
    else {
        return Err(BidError::new(format!(
            "资料 {material_id} 在 {from_project} → {to_project} 上没有授权记录可撤销"
        )));
    };
    let already_revoked = !auths[idx]
        .revoked_at
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if already_revoked {
        return Ok(());
    }

    let now = now_string();
    auths.push(Authorization {
        material_id: material_id.to_string(),
        from_project: from_project.to_string(),
        to_project,
        authorized_by: revoked_by
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("revoke")
            .to_string(),
        authorized_at: now.clone(),
        scope: "已撤销".to_string(),
        expires_at: None,
        revoked_at: Some(now),
    });
    write_json_atomic(&auth_path, &auths)
}

/// 授权文件跨进程锁(GUI 多实例 / CLI 并发追加都必须串行)。
struct AuthorizationsLock {
    file: std::fs::File,
}

impl AuthorizationsLock {
    fn acquire(auth_path: &Path) -> BidResult<Self> {
        let mut lp = auth_path.as_os_str().to_os_string();
        lp.push(".lock");
        let lp = PathBuf::from(lp);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lp)
            .map_err(|e| BidError::new(format!("打开授权锁文件 {} 失败: {e}", lp.display())))?;
        file.lock_exclusive()
            .map_err(|e| BidError::new(format!("加锁 {} 失败: {e}", lp.display())))?;
        Ok(Self { file })
    }
}

impl Drop for AuthorizationsLock {
    fn drop(&mut self) {
        // 显式用 fs2::FileExt::unlock,与 lock_exclusive 同 trait 配对。
        if let Err(e) = FileExt::unlock(&self.file) {
            tracing::warn!(error = %e, "释放授权文件锁失败");
        }
    }
}

static AUTH_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 唯一临时文件 + `sync_all` + rename:崩溃时不会留下半截 JSON。
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> BidResult<()> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| BidError::new(format!("授权记录序列化失败: {e}")))?;
    let parent = path
        .parent()
        .ok_or_else(|| BidError::new("授权文件缺少父目录"))?;
    // 0.1.18 R-14：与 write_report_atomic_to 同款链接防护——写授权 JSON 前
    // 拒绝父目录或目标文件是符号链接/重解析点，避免本地竞态下把
    // bid.authorizations.json 写到链接目标。
    if std::fs::symlink_metadata(parent).is_ok_and(|m| is_link_or_reparse(&m)) {
        return Err(BidError::new(format!(
            "项目目录不能是符号链接或重解析点: {}",
            parent.display()
        )));
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| is_link_or_reparse(&m)) {
        return Err(BidError::new(format!(
            "授权文件路径不能是符号链接或重解析点: {}",
            path.display()
        )));
    }
    let seq = AUTH_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| AUTHORIZATIONS_FILE.to_string());
    let tmp = parent.join(format!(".{file_name}.tmp.{}.{}", std::process::id(), seq));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(format!("{json}\n").as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(BidError::new(format!("写入 {} 失败: {e}", path.display())));
    }
    Ok(())
}

/// 路径元数据是否指向符号链接/Windows 重解析点（junction 等）。
fn is_link_or_reparse(meta: &std::fs::Metadata) -> bool {
    let linked = meta.file_type().is_symlink();
    #[cfg(windows)]
    let linked = {
        use std::os::windows::fs::MetadataExt;
        linked || meta.file_attributes() & 0x400 != 0
    };
    linked
}

static REPORT_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 原子写体检报告：同目录唯一临时文件 + `sync_all` + rename。
///
/// 写前拒绝报告路径本身或其父目录是符号链接/重解析点（防止把报告写到
/// 链接目标、或跟随链接覆盖任意文件）。失败时清理临时文件，不留半截报告。
pub fn write_report_atomic(dir: &Path, markdown: &str) -> BidResult<PathBuf> {
    write_report_atomic_to(&dir.join(DEFAULT_REPORT_FILE), markdown)
}

/// 同 [`write_report_atomic`]，但写到调用方指定的绝对/相对路径
/// （CLI `report -o <path>` 复用同一套原子写与链接防护）。
pub fn write_report_atomic_to(path: &Path, markdown: &str) -> BidResult<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if std::fs::symlink_metadata(parent).is_ok_and(|m| is_link_or_reparse(&m)) {
        return Err(BidError::new(format!(
            "项目目录不能是符号链接或重解析点: {}",
            parent.display()
        )));
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| is_link_or_reparse(&m)) {
        return Err(BidError::new(format!(
            "体检报告路径不能是符号链接或重解析点: {}",
            path.display()
        )));
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_REPORT_FILE.to_string());
    let seq = REPORT_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.tmp.{}.{}", std::process::id(), seq));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(markdown.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(BidError::new(format!("写入体检报告失败: {e}")));
    }
    Ok(path.to_path_buf())
}

/// 失败原因（CLI 的 `REPORT FAIL <...>` 用）。
pub fn failure_reasons(report: &HealthReport) -> Vec<String> {
    let mut out = Vec::new();
    let missing: Vec<&str> = report
        .scoring
        .items
        .iter()
        .filter(|i| i.status == "missing")
        .map(|i| i.id.as_str())
        .collect();
    if !missing.is_empty() {
        out.push(format!("评分缺项:{}", missing.join(",")));
    }
    let partial: Vec<&str> = report
        .scoring
        .items
        .iter()
        .filter(|i| i.status == "partial")
        .map(|i| i.id.as_str())
        .collect();
    if !partial.is_empty() {
        out.push(format!("部分响应:{}", partial.join(",")));
    }
    let disq: Vec<&str> = report
        .disqualification
        .items
        .iter()
        .filter(|i| i.status != "checked")
        .map(|i| i.id.as_str())
        .collect();
    if !disq.is_empty() {
        out.push(format!("废标未核对:{}", disq.join(",")));
    }
    let pending: Vec<&str> = report
        .materials
        .items
        .iter()
        .filter(|m| m.status == "pending_authorization")
        .map(|m| m.id.as_str())
        .collect();
    if !pending.is_empty() {
        out.push(format!("资料待授权:{}", pending.join(",")));
    }
    let missing_materials: Vec<&str> = report
        .materials
        .items
        .iter()
        .filter(|m| m.status == "missing")
        .map(|m| m.id.as_str())
        .collect();
    if !missing_materials.is_empty() {
        out.push(format!("资料缺失:{}", missing_materials.join(",")));
    }
    if !report.structure.ok {
        out.push(format!("结构问题:{}", report.structure.problems.len()));
    }
    out
}

// ---------------------------------------------------------------------------
// 评分项
// ---------------------------------------------------------------------------

fn analyze_scoring(items: &[ScoringItem], chapters: &[ChapterText]) -> ScoringReport {
    let configured = !items.is_empty();
    let mut rows = Vec::with_capacity(items.len());
    let (mut responded, mut partial, mut missing) = (0usize, 0usize, 0usize);

    for item in items {
        if let Some(ch) = chapters
            .iter()
            .find(|c| html_markers(&c.text, "响应:").iter().any(|x| x == &item.id))
        {
            responded += 1;
            rows.push(ScoringRow {
                id: item.id.clone(),
                category: item.category.clone(),
                title: item.title.clone(),
                max_score: item.max_score,
                chapter: ch.rel.clone(),
                section: String::new(),
                status: "responded".to_string(),
                detail: "显式标记".to_string(),
            });
            continue;
        }

        let candidates: Vec<&ChapterText> = match item.response.chapter.as_deref() {
            Some(want) => chapters
                .iter()
                .filter(|c| chapter_matches(&c.rel, want))
                .collect(),
            None => chapters.iter().collect(),
        };
        if candidates.is_empty() {
            missing += 1;
            rows.push(row_for(item, "", "", "missing", "未找到对应章节"));
            continue;
        }

        // 同一章节必须同时满足 section(标题)与全部 keywords:旧实现把 section
        // 与 keywords 分别对所有章节 `any`,允许"A 章标题 + B 章关键词"拼凑
        // 命中(体检 P1-3)。
        let section_ok = item
            .response
            .section
            .as_deref()
            .map(|s| candidates.iter().any(|c| contains_heading(&c.body, s)))
            .unwrap_or(true);
        let hits = item
            .response
            .keywords
            .iter()
            .filter(|k| candidates.iter().any(|c| c.body.contains(k.as_str())))
            .count();
        let keywords_ok = item.response.keywords.is_empty() || hits == item.response.keywords.len();
        let matched = candidates.iter().find(|c| {
            let section_here = item
                .response
                .section
                .as_deref()
                .map(|s| contains_heading(&c.body, s))
                .unwrap_or(true);
            let keywords_here = item
                .response
                .keywords
                .iter()
                .all(|k| c.body.contains(k.as_str()));
            section_here && keywords_here
        });

        let has_signal =
            item.response.section.is_some() || item.response.chapter.is_some() || hits > 0;
        let (status, detail, chapter_rel) = if let Some(ch) = matched {
            ("responded", "章节/关键词命中".to_string(), ch.rel.clone())
        } else if has_signal {
            let mut why = Vec::new();
            if !section_ok {
                why.push("小节标题未命中".to_string());
            }
            if !keywords_ok {
                why.push(format!("关键词 {}/{}", hits, item.response.keywords.len()));
            }
            // section 与 keywords 各自都能命中、但不在同一章节时,原因不在上面两项
            if why.is_empty() {
                why.push("小节与关键词不在同一章节".to_string());
            }
            ("partial", why.join("；"), String::new())
        } else {
            ("missing", "章节/关键词均未命中".to_string(), String::new())
        };

        match status {
            "responded" => responded += 1,
            "partial" => partial += 1,
            _ => missing += 1,
        }
        rows.push(row_for(item, &chapter_rel, "", status, &detail));
    }

    ScoringReport {
        configured,
        total: items.len(),
        responded,
        partial,
        missing,
        items: rows,
    }
}

fn row_for(
    item: &ScoringItem,
    chapter: &str,
    section: &str,
    status: &str,
    detail: &str,
) -> ScoringRow {
    ScoringRow {
        id: item.id.clone(),
        category: item.category.clone(),
        title: item.title.clone(),
        max_score: item.max_score,
        chapter: chapter.to_string(),
        section: if section.is_empty() {
            item.response.section.clone().unwrap_or_default()
        } else {
            section.to_string()
        },
        status: status.to_string(),
        detail: detail.to_string(),
    }
}

/// 小节标题匹配:**只看标题行**(Markdown `#` 标题节点)。
///
/// 旧实现搜索整章文本,正文里顺带提到小节名也算命中,造成"评分项假通过"
/// (体检 P1-3)。标题之外的内容不足以证明该小节已响应。
fn contains_heading(text: &str, section: &str) -> bool {
    let want = section.trim();
    if want.is_empty() {
        return true;
    }
    let stripped = strip_numbering(want);
    text.lines().any(|line| {
        let line = line.trim_start();
        if !line.starts_with('#') {
            return false;
        }
        let heading = line.trim_start_matches('#').trim();
        heading.contains(want) || (!stripped.is_empty() && heading.contains(stripped))
    })
}

fn strip_numbering(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '、' || c == ' ')
}

// ---------------------------------------------------------------------------
// 废标项
// ---------------------------------------------------------------------------

fn analyze_disqualification(
    items: &[DisqualificationItem],
    chapters: &[ChapterText],
) -> DisqualificationReport {
    let mut rows = Vec::with_capacity(items.len());
    let (mut checked, mut missing) = (0usize, 0usize);
    for item in items {
        let found = chapters
            .iter()
            .any(|c| html_markers(&c.text, "废标:").iter().any(|x| x == &item.id));
        if item.checked || found {
            checked += 1;
            rows.push(DisqualificationRow {
                id: item.id.clone(),
                title: item.title.clone(),
                status: "checked".to_string(),
                detail: if item.checked {
                    "人工确认".to_string()
                } else {
                    "章节标记".to_string()
                },
            });
        } else {
            missing += 1;
            rows.push(DisqualificationRow {
                id: item.id.clone(),
                title: item.title.clone(),
                status: "missing".to_string(),
                detail: "未标记已核对".to_string(),
            });
        }
    }
    DisqualificationReport {
        total: items.len(),
        checked,
        missing,
        items: rows,
    }
}

// ---------------------------------------------------------------------------
// 资料与授权
// ---------------------------------------------------------------------------

/// 资料库内 `scope` 的合法取值：`project`（默认）或 `shared`。
/// 未知/空以外的值一律视为非法，报告与授权两侧都 fail-closed。
fn material_scope(material: &MaterialItem) -> Option<&'static str> {
    match material.scope.trim() {
        "" | "project" => Some("project"),
        "shared" => Some("shared"),
        _ => None,
    }
}

/// 授权记录的判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthVerdict {
    /// 没有覆盖该三元组的记录
    Missing,
    /// 最新记录已撤销（早先的有效记录不复活）
    Revoked,
    Valid,
    Expired(String),
    /// `expires_at` 不是合法的 `YYYY-MM-DD`
    InvalidExpiry(String),
}

/// 同一 `material_id + from_project + to_project` 三元组的最新记录下标。
///
/// 追加式历史不删除旧记录，判定必须**先取最新**再解释其 `revoked_at`/
/// `expires_at`；先过滤撤销再取最新会让"有效授权 → 后继撤销"里的旧有效
/// 记录复活。`authorized_at` 精度只到秒，同秒时用文件顺序（后写入者胜）
/// 作为确定性次序。
fn latest_authorization_index(
    authorizations: &[Authorization],
    material_id: &str,
    from_project: &str,
    to_project: &str,
) -> Option<usize> {
    authorizations
        .iter()
        .enumerate()
        .filter(|(_, a)| {
            a.material_id.trim() == material_id
                && a.from_project.trim() == from_project
                && a.to_project.trim() == to_project
        })
        .max_by(|(i, x), (j, y)| {
            x.authorized_at
                .trim()
                .cmp(y.authorized_at.trim())
                .then_with(|| i.cmp(j))
        })
        .map(|(i, _)| i)
}

/// 授权记录是否覆盖 `material_id + from_project + to_project`。
///
/// 只看 `authorized_at` 最新的那条（同秒按文件顺序后写入者胜）：
/// 先取最新，再判断撤销/过期，避免"有效授权 → 后继撤销"被旧记录复活。
fn authorization_verdict(
    authorizations: &[Authorization],
    material_id: &str,
    from_project: &str,
    to_project: &str,
    today: &str,
) -> AuthVerdict {
    let Some(idx) =
        latest_authorization_index(authorizations, material_id, from_project, to_project)
    else {
        return AuthVerdict::Missing;
    };
    let auth = &authorizations[idx];
    if !auth
        .revoked_at
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        return AuthVerdict::Revoked;
    }
    let expiry = auth.expires_at.as_deref().map(str::trim).unwrap_or("");
    if expiry.is_empty() {
        return AuthVerdict::Valid;
    }
    let Some(expiry_days) = days_from_ymd(expiry) else {
        return AuthVerdict::InvalidExpiry(expiry.to_string());
    };
    // today 由 today_local_string() 生成，必定合法；解析失败按"过期"处理更安全，
    // 但这里用 i64::MAX 的相反语义会放行，故显式取 Err 分支 → 过期。
    let today_days = days_from_ymd(today).unwrap_or(i64::MIN);
    if expiry_days >= today_days {
        AuthVerdict::Valid
    } else {
        AuthVerdict::Expired(expiry.to_string())
    }
}

#[allow(clippy::too_many_arguments)]
fn analyze_materials(
    library: &[MaterialItem],
    authorizations: &[Authorization],
    chapters: &[ChapterText],
    scoring: &[ScoringItem],
    current_project: &str,
    today: &str,
) -> MaterialsReport {
    let mut used: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for ch in chapters {
        for id in html_markers(&ch.text, "资料:") {
            used.entry(id).or_default().insert(ch.rel.clone());
        }
    }
    for item in scoring {
        for id in &item.materials {
            used.entry(id.clone())
                .or_default()
                .insert(format!("评分项 {}", item.id));
        }
    }

    let by_id: HashMap<&str, &MaterialItem> = library.iter().map(|m| (m.id.as_str(), m)).collect();
    let mut rows = Vec::with_capacity(used.len());
    let (mut authorized, mut pending, mut missing) = (0usize, 0usize, 0usize);

    for (id, locations) in used {
        let Some(material) = by_id.get(id.as_str()) else {
            missing += 1;
            rows.push(MaterialRow {
                id: id.clone(),
                name: String::new(),
                kind: String::new(),
                source_project: String::new(),
                used_in: locations.into_iter().collect(),
                status: "missing".to_string(),
                detail: "资料库中没有该条目".to_string(),
            });
            continue;
        };

        let own_project = !material.source_project.trim().is_empty()
            && material.source_project.trim() == current_project;
        let scope_ok = material_scope(material).is_some();
        let listed = material
            .authorized_projects
            .iter()
            .any(|p| p.trim() == current_project);

        // 跨项目复用:必须由授权记录本身证明(material_id + from_project +
        // to_project + revoked_at + expires_at),`authorized_projects` 只是
        // 资料库内的声明,不能单独放行(体检 P0-4)。
        let verdict = if own_project || !scope_ok {
            AuthVerdict::Missing
        } else {
            authorization_verdict(
                authorizations,
                &id,
                material.source_project.trim(),
                current_project,
                today,
            )
        };

        // scope 校验优先于"自有资料"判定:未知 scope 一律 fail-closed,
        // 不看来源项目是否等于本项目(边界值不能被 `own_project` 短路放行)。
        let (status, detail) = if !scope_ok {
            (
                "pending_authorization",
                format!(
                    "资料 scope 非法（{}）,视为未授权",
                    if material.scope.trim().is_empty() {
                        "未填写"
                    } else {
                        material.scope.trim()
                    }
                ),
            )
        } else if own_project {
            ("authorized", "本项目自有资料".to_string())
        } else if material.source_project.trim().is_empty() {
            (
                "pending_authorization",
                "来源项目未填写,无法判定归属（按未授权处理）".to_string(),
            )
        } else {
            match verdict {
                AuthVerdict::Valid => ("authorized", "授权记录有效".to_string()),
                AuthVerdict::Revoked => (
                    "pending_authorization",
                    "最新授权记录已撤销（早期有效记录不复活）".to_string(),
                ),
                AuthVerdict::Expired(date) => {
                    ("pending_authorization", format!("授权记录已于 {date} 过期"))
                }
                AuthVerdict::InvalidExpiry(raw) => (
                    "pending_authorization",
                    format!("授权到期日格式非法（{raw}）,视为未授权"),
                ),
                AuthVerdict::Missing if listed => (
                    "pending_authorization",
                    format!(
                        "来源项目「{}」仅在资料库声明授权项目,缺少授权记录",
                        material.source_project.trim()
                    ),
                ),
                AuthVerdict::Missing => (
                    "pending_authorization",
                    format!(
                        "来源项目「{}」，未找到本项目授权记录",
                        material.source_project.trim()
                    ),
                ),
            }
        };
        match status {
            "authorized" => authorized += 1,
            _ => pending += 1,
        }
        rows.push(MaterialRow {
            id: id.clone(),
            name: material.name.clone(),
            kind: material.kind.clone(),
            source_project: material.source_project.clone(),
            used_in: locations.into_iter().collect(),
            status: status.to_string(),
            detail,
        });
    }

    MaterialsReport {
        total: rows.len(),
        authorized,
        pending,
        missing,
        items: rows,
    }
}

pub(crate) fn current_project_key(manifest: &ProjectManifest) -> String {
    manifest
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(manifest.title.trim())
        .to_string()
}

// ---------------------------------------------------------------------------
// 章节文本
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ChapterText {
    rel: String,
    /// 原始章节文本（显式标记 `<!-- 响应: S01 -->` 等只在注释里）。
    text: String,
    /// 剥离 HTML 注释后的正文：标题/关键词匹配只看正文，防止把注释里的
    /// 假标题、假关键词当成已响应。
    body: String,
}

fn load_chapters(
    dir: &Path,
    manifest: &ProjectManifest,
) -> BidResult<(Vec<ChapterText>, Vec<String>)> {
    // 章节清单本身解析失败(显式列表里缺文件 / 目录为空 / 路径越界)也不再
    // 让整份体检 Err:作为结构问题上报,其余检查继续(体检 P0-4)。
    let paths = match project::chapter_paths(dir, manifest) {
        Ok(paths) => paths,
        Err(e) => return Ok((Vec::new(), vec![e.0])),
    };
    let root = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut out = Vec::with_capacity(paths.len());
    let mut problems = Vec::new();
    for path in paths {
        let rel = path
            .strip_prefix(&root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));
        // 缺章节不再让整份体检直接失败:记进结构问题,报告其余部分照常产出。
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let body = strip_html_comments(&text);
                out.push(ChapterText { rel, text, body });
            }
            Err(e) => problems.push(format!("章节文件缺失或不可读: {rel}（{e}）")),
        }
    }
    Ok((out, problems))
}

fn chapter_matches(rel: &str, want: &str) -> bool {
    let rel = rel.replace('\\', "/");
    let want = want.replace('\\', "/");
    let rel = rel.trim_start_matches("./");
    let want = want.trim_start_matches("./");
    rel == want || rel.ends_with(&format!("/{want}")) || want.ends_with(&format!("/{rel}"))
}

// ---------------------------------------------------------------------------
// 注释标记与工具
// ---------------------------------------------------------------------------

/// 剥离 HTML 注释，返回只含正文的文本。
///
/// 显式标记必须从注释里提取（[`html_markers`]）；但标题与关键词匹配只能
/// 看正文——否则注释里写一句 `<!-- 3.2 施工部署 流水施工 -->` 就能伪造
/// 评分已响应。未闭合的注释从 `<!--` 起全部剥离（fail-closed）。
fn strip_html_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        match after.find("-->") {
            Some(end) => rest = &after[end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// `<!-- 响应: S01 -->` / `<!-- 资料: M01,M02 -->` / `<!-- 废标: D01 -->`
fn html_markers(text: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        let after = &rest[start + 4..];
        let Some(end) = after.find("-->") else {
            break;
        };
        let body = after[..end].trim();
        if let Some(value) = body.strip_prefix(key) {
            for id in value.split(|c: char| c == ',' || c == '，' || c.is_whitespace()) {
                let id = id.trim();
                if !id.is_empty() {
                    out.push(id.to_string());
                }
            }
        }
        rest = &after[end + 3..];
    }
    out
}

fn marker_id(kind: &str, id: &str) -> String {
    format!("<!-- {kind}: {id} -->")
}

pub(crate) fn now_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = ymd_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 本地日历日 `YYYY-MM-DD`。
///
/// 授权到期按**用户本地日期**判定：用 UTC 会让 UTC+8 用户在每天 08:00 前
/// 把"今天到期"误判成已过期（体检 P0-4）。
pub(crate) fn today_local_string() -> String {
    #[cfg(windows)]
    {
        // SAFETY: GetLocalTime 无参数、按文档恒成功,只向栈上结构体写入本地时间。
        #[allow(unsafe_code)]
        let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay)
    }
    #[cfg(not(windows))]
    {
        now_string()[..10].to_string()
    }
}

fn load_optional<T: for<'de> Deserialize<'de>>(dir: &Path, file: &str) -> BidResult<Option<T>> {
    let path = dir.join(file);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| BidError::new(format!("读取 {file} 失败: {e}")))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| BidError::new(format!("解析 {file} 失败: {e}")))
}

/// 章节内显式引用检查（供测试/未来 CLI 使用）
#[allow(dead_code)]
pub fn chapter_mentions(dir: &Path, manifest: &ProjectManifest, id: &str) -> BidResult<bool> {
    let (chapters, _problems) = load_chapters(dir, manifest)?;
    let marker = marker_id("资料", id);
    Ok(chapters.iter().any(|c| c.text.contains(&marker)))
}

/// 兼容旧调用：把相对章节路径解析成可读文本。
#[allow(dead_code)]
pub fn load_chapter_file(dir: &Path, rel: &str) -> BidResult<PathBuf> {
    resolve_project_file(dir, rel, FileKind::Chapter)?
        .ok_or_else(|| BidError::new(format!("章节文件不存在: {rel}")))
}

// ---------------------------------------------------------------------------
// Markdown 报告
// ---------------------------------------------------------------------------

pub fn render_markdown(report: &HealthReport) -> String {
    let mut s = String::new();
    s.push_str(&format!("# 标书体检报告：{}\n\n", report.project.title));
    s.push_str(&format!("- 项目编号：{}\n", or_dash(&report.project.id)));
    s.push_str(&format!("- 招标人：{}\n", or_dash(&report.project.client)));
    s.push_str(&format!(
        "- 截止时间：{}\n",
        or_dash(&report.project.bid_deadline)
    ));
    s.push_str(&format!("- 生成时间：{}\n", report.generated_at));
    s.push_str(&format!(
        "- 总体结论：**{}**\n\n",
        if report.ok { "通过" } else { "不通过" }
    ));

    s.push_str("## 一、评分响应矩阵\n\n");
    if !report.scoring.configured {
        s.push_str("> 未配置 `bid.scoring.json`，本项跳过。\n\n");
    } else {
        s.push_str(&format!(
            "共 {} 项：已响应 {}，部分响应 {}，缺项 {}。\n\n",
            report.scoring.total,
            report.scoring.responded,
            report.scoring.partial,
            report.scoring.missing
        ));
        s.push_str("| 编号 | 评分项 | 分值 | 对应章节 | 状态 | 说明 |\n");
        s.push_str("|---|---|---:|---|---|---|\n");
        for row in &report.scoring.items {
            s.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} |\n",
                esc(&row.id),
                esc(&row.title),
                score(row.max_score),
                esc(&row.chapter),
                status_scoring(&row.status),
                esc(&row.detail)
            ));
        }
        s.push('\n');
    }

    s.push_str("## 二、废标项核对\n\n");
    if report.disqualification.total == 0 {
        s.push_str("> 未配置废标项。\n\n");
    } else {
        s.push_str("| 编号 | 条款 | 状态 | 说明 |\n|---|---|---|---|\n");
        for row in &report.disqualification.items {
            s.push_str(&format!(
                "| {} | {} | {} | {} |\n",
                esc(&row.id),
                esc(&row.title),
                if row.status == "checked" {
                    "已核对"
                } else {
                    "未核对"
                },
                esc(&row.detail)
            ));
        }
        s.push('\n');
    }

    s.push_str("## 三、资料引用与授权\n\n");
    if report.materials.total == 0 {
        s.push_str("> 未发现资料引用。\n\n");
    } else {
        s.push_str(&format!(
            "共引用 {} 项：已授权 {}，待授权 {}，资料缺失 {}。\n\n",
            report.materials.total,
            report.materials.authorized,
            report.materials.pending,
            report.materials.missing
        ));
        s.push_str("| 资料 | 类型 | 来源项目 | 引用位置 | 授权状态 | 说明 |\n");
        s.push_str("|---|---|---|---|---|---|\n");
        for row in &report.materials.items {
            s.push_str(&format!(
                "| {} {} | {} | {} | {} | {} | {} |\n",
                esc(&row.id),
                if row.name.is_empty() {
                    String::new()
                } else {
                    format!("（{}）", esc(&row.name))
                },
                esc(&row.kind),
                esc(&row.source_project),
                esc(&row.used_in.join("；")),
                status_material(&row.status),
                esc(&row.detail)
            ));
        }
        s.push('\n');
    }

    s.push_str("## 四、结构问题\n\n");
    if report.structure.ok {
        s.push_str("结构校验通过。\n\n");
    } else {
        for p in &report.structure.problems {
            s.push_str(&format!("- {}\n", p));
        }
        s.push('\n');
    }

    s.push_str("## 五、结论与下一步\n\n");
    let reasons = failure_reasons(report);
    if reasons.is_empty() {
        s.push_str("- 可以进入导出/复核环节。\n");
    } else {
        s.push_str("必须处理：\n\n");
        for r in reasons {
            s.push_str(&format!("- {r}\n"));
        }
    }
    if report.scoring.partial > 0 {
        s.push_str("- 部分响应项建议人工复核，确认内容真正覆盖评分标准。\n");
    }
    if report.materials.pending > 0 {
        s.push_str("- 跨项目资料复用需取得授权并在 `bid.authorizations.json` 留痕后再导出。\n");
    }
    s.push('\n');
    s
}

fn or_dash(s: &str) -> &str {
    if s.trim().is_empty() { "—" } else { s }
}

fn score(v: f32) -> String {
    if v <= 0.0 {
        "—".to_string()
    } else if (v.fract()).abs() < f32::EPSILON {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

fn status_scoring(s: &str) -> &str {
    match s {
        "responded" => "已响应",
        "partial" => "部分响应",
        _ => "缺项",
    }
}

fn status_material(s: &str) -> &str {
    match s {
        "authorized" => "已授权",
        "missing" => "资料缺失",
        _ => "待授权",
    }
}

fn esc(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qidi-bid-audit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_json(dir: &Path, name: &str, value: serde_json::Value) {
        fs::write(
            dir.join(name),
            serde_json::to_string_pretty(&value).unwrap(),
        )
        .unwrap();
    }

    fn write_chapter(dir: &Path, body: &str) {
        fs::create_dir_all(dir.join("chapters")).unwrap();
        fs::write(dir.join("chapters/01-施工方案.md"), body).unwrap();
    }

    fn base_project(tag: &str) -> PathBuf {
        let dir = temp_dir(tag);
        write_json(
            &dir,
            "bid.project.json",
            serde_json::json!({
                "title": "测试标书",
                "project_id": "P2",
                "client": "测试招标人",
                "bid_deadline": "2026-12-20"
            }),
        );
        write_chapter(
            &dir,
            "## 施工部署\n\n流水施工。\n\n<!-- 响应: S01 -->\n<!-- 资料: M01 -->\n<!-- 废标: D01 -->\n",
        );
        write_json(
            &dir,
            "bid.scoring.json",
            serde_json::json!({
                "items": [
                    {"id":"S01","title":"施工部署完整","max_score":5,"response":{"keywords":["流水施工"]}},
                    {"id":"S02","title":"安全措施","max_score":3,"response":{"keywords":["安全"]}}
                ],
                "disqualification": [
                    {"id":"D01","title":"保证金","check":"已附"}
                ]
            }),
        );
        write_json(
            &dir,
            "bid.materials.json",
            serde_json::json!({
                "items": [
                    {"id":"M01","type":"personnel","name":"项目经理 张三","source_project":"P1","scope":"project"}
                ]
            }),
        );
        write_json(&dir, "bid.authorizations.json", serde_json::json!([]));
        dir
    }

    #[test]
    fn detects_missing_scoring_and_pending_authorization() {
        let dir = base_project("missing");
        let report = analyze(&dir).unwrap();
        assert_eq!(report.scoring.total, 2);
        assert_eq!(report.scoring.responded, 1);
        assert_eq!(report.scoring.missing, 1);
        assert_eq!(report.disqualification.checked, 1);
        assert_eq!(report.materials.pending, 1);
        assert!(!report.ok);
        let md = render_markdown(&report);
        assert!(md.contains("S02"));
        assert!(md.contains("待授权"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn passes_after_markers_and_authorization() {
        let dir = base_project("pass");
        write_chapter(
            &dir,
            "## 施工部署\n\n流水施工。\n\n<!-- 响应: S01 -->\n<!-- 响应: S02 -->\n\n## 安全措施\n\n安全第一。\n\n<!-- 资料: M01 -->\n<!-- 废标: D01 -->\n",
        );
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06","expires_at":"2099-12-31"}
            ]),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.scoring.responded, 2);
        assert_eq!(report.materials.authorized, 1);
        assert!(report.ok);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 有效授权被后继撤销后,早先的有效记录不得复活(P0)。
    #[test]
    fn revoked_latest_authorization_blocks_old_valid_record() {
        let dir = base_project("revoked-after-valid");
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06","expires_at":"2099-12-31"},
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-07","revoked_at":"2026-12-07"}
            ]),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(
            report.materials.pending, 1,
            "最新记录已撤销,旧有效记录不得复活"
        );
        assert!(!report.ok);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `revoke_authorization` 追加撤销记录后，报告回到待授权；再次撤销幂等。
    #[test]
    fn revoke_authorization_appends_revocation_and_is_idempotent() {
        let dir = base_project("revoke-fn");
        authorize_material(&dir, "M01", "李四", "仅用于本项目投标文件", None).unwrap();
        assert_eq!(analyze(&dir).unwrap().materials.authorized, 1);

        revoke_authorization(&dir, "M01", Some("王五")).unwrap();
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.pending, 1, "撤销后应回到待授权");
        assert_eq!(report.materials.authorized, 0);
        assert!(!report.ok);

        let raw = fs::read_to_string(dir.join("bid.authorizations.json")).unwrap();
        let auths: Vec<Authorization> = serde_json::from_str(&raw).unwrap();
        assert_eq!(auths.len(), 2, "授权 + 撤销各一条");
        assert!(auths[0].revoked_at.is_none());
        assert!(auths[1].revoked_at.as_deref().map(str::trim).is_some());
        assert_eq!(auths[1].authorized_by, "王五");

        // 幂等：最新已是撤销态，不再追加。
        revoke_authorization(&dir, "M01", None).unwrap();
        let raw = fs::read_to_string(dir.join("bid.authorizations.json")).unwrap();
        let auths: Vec<Authorization> = serde_json::from_str(&raw).unwrap();
        assert_eq!(auths.len(), 2, "重复撤销不得重复追加");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 没有授权记录时撤销必须明确报错，不得凭空造记录。
    #[test]
    fn revoke_without_authorization_errors() {
        let dir = base_project("revoke-none");
        let err = revoke_authorization(&dir, "M01", None)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("没有授权记录"), "{err}");
        let raw = fs::read_to_string(dir.join("bid.authorizations.json")).unwrap();
        let auths: Vec<Authorization> = serde_json::from_str(&raw).unwrap();
        assert!(auths.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// `write_report_atomic_to` 支持自定义输出路径，且同样不残留临时文件。
    #[test]
    fn write_report_atomic_to_custom_path() {
        let dir = temp_dir("report-to");
        let out = dir.join("custom").join("体检.md");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        let path = write_report_atomic_to(&out, "# 自定义\n").unwrap();
        assert_eq!(path, out);
        assert_eq!(fs::read_to_string(&out).unwrap(), "# 自定义\n");
        let leftovers: Vec<_> = fs::read_dir(out.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "不得残留临时文件");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 撤销后重新授权:新记录必须追加并生效(幂等不能看历史有效记录)。
    #[test]
    fn reauthorize_after_revoke_appends_and_unblocks() {
        let dir = base_project("reauthorize");
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06","expires_at":"2099-12-31"},
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-07","revoked_at":"2026-12-07"}
            ]),
        );
        authorize_material(&dir, "M01", "李四", "仅用于本项目投标文件", None).unwrap();
        let raw = fs::read_to_string(dir.join("bid.authorizations.json")).unwrap();
        let auths: Vec<Authorization> = serde_json::from_str(&raw).unwrap();
        assert_eq!(auths.len(), 3, "撤销后重新授权必须追加新记录");
        assert!(auths[2].revoked_at.is_none());
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.authorized, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 幂等只看最新记录:最新是相同有效授权时不追加。
    #[test]
    fn reauthorize_same_latest_valid_is_idempotent() {
        let dir = base_project("idempotent-latest");
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06","expires_at":"2099-12-31","scope":"仅用于本项目投标文件"}
            ]),
        );
        authorize_material(
            &dir,
            "M01",
            "李四",
            "仅用于本项目投标文件",
            Some("2099-12-31".into()),
        )
        .unwrap();
        let raw = fs::read_to_string(dir.join("bid.authorizations.json")).unwrap();
        let auths: Vec<Authorization> = serde_json::from_str(&raw).unwrap();
        assert_eq!(auths.len(), 1, "最新已是相同有效授权,不得重复追加");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_authorization_is_pending() {
        let dir = base_project("expired");
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2020-01-01","expires_at":"2000-01-01"}
            ]),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.pending, 1);
        assert!(!report.ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_project_material_is_authorized_without_log() {
        let dir = base_project("own");
        write_json(
            &dir,
            "bid.materials.json",
            serde_json::json!({
                "items": [
                    {"id":"M01","type":"personnel","name":"项目经理 张三","source_project":"P2","scope":"project"}
                ]
            }),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.authorized, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_material_is_reported() {
        let dir = base_project("missing-material");
        write_chapter(
            &dir,
            "## 施工部署\n\n流水施工。\n\n<!-- 响应: S01 -->\n<!-- 资料: M99 -->\n<!-- 废标: D01 -->\n",
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.missing, 1);
        assert!(!report.ok);
        assert!(
            failure_reasons(&report)
                .iter()
                .any(|r| r.contains("资料缺失:M99"))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn section_numbering_is_tolerated() {
        let dir = base_project("section");
        write_chapter(
            &dir,
            "## 施工部署\n\n流水施工。\n\n<!-- 资料: M01 -->\n<!-- 废标: D01 -->\n",
        );
        write_json(
            &dir,
            "bid.scoring.json",
            serde_json::json!({
                "items": [
                    {"id":"S01","title":"施工部署","max_score":5,"response":{"section":"3.2 施工部署","keywords":["流水施工"]}}
                ],
                "disqualification": [{"id":"D01","title":"保证金","checked":true}]
            }),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.scoring.responded, 1);
        assert!(report.scoring.items[0].status == "responded");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn authorization_is_written_and_unblocks_material() {
        let dir = base_project("authorize");
        authorize_material(
            &dir,
            "M01",
            "李四",
            "测试授权",
            Some("2099-12-31".to_string()),
        )
        .unwrap();
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.pending, 0);
        assert_eq!(report.materials.authorized, 1);
        let raw = fs::read_to_string(dir.join(AUTHORIZATIONS_FILE)).unwrap();
        assert!(raw.contains("李四"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn authorization_requires_known_material() {
        let dir = base_project("authorize-unknown");
        let err = authorize_material(&dir, "M99", "李四", "测试", None).unwrap_err();
        assert!(err.to_string().contains("M99"));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- P0-4：授权 fail-closed 与追加式落盘 ----

    #[test]
    fn empty_source_project_is_fail_closed() {
        let dir = base_project("empty-source");
        write_json(
            &dir,
            "bid.materials.json",
            serde_json::json!({
                "items": [
                    {"id":"M01","type":"personnel","name":"张三","source_project":"","scope":"project"}
                ]
            }),
        );
        // 即使有"看似覆盖"的授权记录,来源为空也无法确认归属 → 未授权
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06"}
            ]),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.pending, 1, "空来源必须 fail-closed");
        assert_eq!(report.materials.authorized, 0);
        assert!(!report.ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_expiry_date_is_fail_closed() {
        let dir = base_project("invalid-expiry");
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06","expires_at":"not-a-date"}
            ]),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.pending, 1, "非法到期日不得放行");
        assert!(report.materials.items[0].detail.contains("格式非法"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn authorization_must_match_from_project() {
        let dir = base_project("from-project");
        // 记录的来源项目与资料库不一致(资料来自 P1,记录写 P9)
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P9","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06"}
            ]),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.pending, 1, "来源项目不一致不得放行");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoked_authorization_does_not_authorize() {
        let dir = base_project("revoked");
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06","revoked_at":"2026-12-07"}
            ]),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.pending, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_material_scope_is_fail_closed() {
        let dir = base_project("unknown-scope");
        write_json(
            &dir,
            "bid.materials.json",
            serde_json::json!({
                "items": [
                    {"id":"M01","type":"personnel","name":"张三","source_project":"P1","scope":"secret"}
                ]
            }),
        );
        write_json(
            &dir,
            "bid.authorizations.json",
            serde_json::json!([
                {"material_id":"M01","from_project":"P1","to_project":"P2","authorized_by":"李四","authorized_at":"2026-12-06"}
            ]),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.pending, 1, "未知 scope 必须 fail-closed");
        assert!(report.materials.items[0].detail.contains("scope 非法"));
        // 授权写入同样拒绝未知 scope
        let err = authorize_material(&dir, "M01", "李四", "测试", None).unwrap_err();
        assert!(err.to_string().contains("scope 非法"), "err={err}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 自有资料也不能绕过 scope 校验:未知 scope 一律 fail-closed。
    #[test]
    fn own_project_with_unknown_scope_is_still_fail_closed() {
        let dir = base_project("own-bad-scope");
        write_json(
            &dir,
            "bid.materials.json",
            serde_json::json!({
                "items": [
                    {"id":"M01","type":"personnel","name":"张三","source_project":"P2","scope":"secret"}
                ]
            }),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(
            report.materials.authorized, 0,
            "未知 scope 不得按自资料放行"
        );
        assert_eq!(report.materials.pending, 1);
        assert!(report.materials.items[0].detail.contains("scope 非法"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn authorize_appends_history_instead_of_replacing() {
        let dir = base_project("append-history");
        authorize_material(&dir, "M01", "李四", "第一次", Some("2099-12-31".into())).unwrap();
        authorize_material(&dir, "M01", "王五", "第二次", Some("2098-12-31".into())).unwrap();
        let raw = fs::read_to_string(dir.join(AUTHORIZATIONS_FILE)).unwrap();
        let auths: Vec<Authorization> = serde_json::from_str(&raw).unwrap();
        assert_eq!(auths.len(), 2, "再次授权必须追加,不得删除历史: {raw}");
        assert!(auths.iter().any(|a| a.authorized_by == "李四"));
        assert!(auths.iter().any(|a| a.authorized_by == "王五"));
        // 仍然有效(最新一条未过期)
        let report = analyze(&dir).unwrap();
        assert_eq!(report.materials.authorized, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn authorize_is_idempotent_for_identical_record() {
        let dir = base_project("idempotent");
        authorize_material(&dir, "M01", "李四", "同一范围", Some("2099-12-31".into())).unwrap();
        authorize_material(&dir, "M01", "李四", "同一范围", Some("2099-12-31".into())).unwrap();
        let auths: Vec<Authorization> =
            serde_json::from_str(&fs::read_to_string(dir.join(AUTHORIZATIONS_FILE)).unwrap())
                .unwrap();
        assert_eq!(auths.len(), 1, "完全相同的记录不重复追加");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn authorize_rejects_invalid_or_past_expiry() {
        let dir = base_project("bad-expiry");
        let err =
            authorize_material(&dir, "M01", "李四", "测试", Some("2099-13-45".into())).unwrap_err();
        assert!(err.to_string().contains("格式非法"), "err={err}");
        let err =
            authorize_material(&dir, "M01", "李四", "测试", Some("2000-01-01".into())).unwrap_err();
        assert!(err.to_string().contains("已过期"), "err={err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn authorize_rejects_empty_source_and_own_project() {
        let dir = base_project("bad-source");
        write_json(
            &dir,
            "bid.materials.json",
            serde_json::json!({
                "items": [
                    {"id":"M01","type":"personnel","name":"张三","source_project":"","scope":"project"}
                ]
            }),
        );
        let err = authorize_material(&dir, "M01", "李四", "测试", None).unwrap_err();
        assert!(err.to_string().contains("来源项目"), "err={err}");

        // 本项目自有资料不需要(也不允许)跨项目授权
        write_json(
            &dir,
            "bid.materials.json",
            serde_json::json!({
                "items": [
                    {"id":"M01","type":"personnel","name":"张三","source_project":"P2","scope":"project"}
                ]
            }),
        );
        let err = authorize_material(&dir, "M01", "李四", "测试", None).unwrap_err();
        assert!(err.to_string().contains("无需跨项目授权"), "err={err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_chapter_becomes_structure_problem() {
        let dir = base_project("missing-chapter");
        // 显式章节列表里有一份不存在的文件:体检不能直接 Err
        write_json(
            &dir,
            "bid.project.json",
            serde_json::json!({
                "title": "测试标书",
                "project_id": "P2",
                "chapters": ["chapters/01-施工方案.md", "chapters/09-不存在.md"]
            }),
        );
        let report = analyze(&dir).expect("缺章节不应让体检失败");
        assert!(!report.structure.ok);
        assert!(
            report
                .structure
                .problems
                .iter()
                .any(|p| p.contains("09-不存在")),
            "problems={:?}",
            report.structure.problems
        );
        assert!(!report.ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn section_and_keywords_must_match_same_chapter() {
        let dir = base_project("cross-chapter");
        // A 章标题命中 section,B 章正文含关键词:不得拼凑成"已响应"(P1-3)。
        fs::write(
            dir.join("chapters/01-施工方案.md"),
            "## 施工部署\n\n本章只讲部署。\n",
        )
        .unwrap();
        fs::write(
            dir.join("chapters/02-其他.md"),
            "## 安全措施\n\n这里提到流水施工。\n",
        )
        .unwrap();
        write_json(
            &dir,
            "bid.scoring.json",
            serde_json::json!({
                "items": [
                    {"id":"S01","title":"施工部署完整","max_score":5,
                     "response":{"section":"施工部署","keywords":["流水施工"]}}
                ],
                "disqualification": []
            }),
        );
        write_json(&dir, "bid.authorizations.json", serde_json::json!([]));
        let report = analyze(&dir).unwrap();
        assert_eq!(report.scoring.responded, 0, "跨章节拼凑不得算已响应");
        assert_eq!(report.scoring.partial, 1);
        assert!(!report.ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_chapter_section_and_keywords_still_respond() {
        let dir = base_project("same-chapter");
        fs::write(
            dir.join("chapters/01-施工方案.md"),
            "## 施工部署\n\n流水施工,分段推进。\n",
        )
        .unwrap();
        write_json(
            &dir,
            "bid.scoring.json",
            serde_json::json!({
                "items": [
                    {"id":"S01","title":"施工部署完整","max_score":5,
                     "response":{"section":"施工部署","keywords":["流水施工"]}}
                ],
                "disqualification": []
            }),
        );
        write_json(&dir, "bid.authorizations.json", serde_json::json!([]));
        let report = analyze(&dir).unwrap();
        assert_eq!(report.scoring.responded, 1);
        assert_eq!(report.scoring.items[0].chapter, "chapters/01-施工方案.md");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn section_matches_only_heading_lines() {
        let dir = base_project("section-body");
        // 小节名只出现在正文里,没有对应标题:不得算命中(P1-3)。
        fs::write(
            dir.join("chapters/01-施工方案.md"),
            "## 工程概况\n\n本节包含施工部署与流水施工的说明。\n",
        )
        .unwrap();
        write_json(
            &dir,
            "bid.scoring.json",
            serde_json::json!({
                "items": [
                    {"id":"S01","title":"施工部署","max_score":5,
                     "response":{"section":"施工部署","keywords":["流水施工"]}}
                ],
                "disqualification": []
            }),
        );
        write_json(&dir, "bid.authorizations.json", serde_json::json!([]));
        let report = analyze(&dir).unwrap();
        assert_eq!(report.scoring.responded, 0, "正文提及小节名不算命中");
        assert_eq!(report.scoring.partial, 1);
        assert!(report.scoring.items[0].detail.contains("小节标题未命中"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// HTML 注释里的标题/关键词不得伪造"已响应"(只认显式标记)。
    #[test]
    fn html_comment_text_cannot_fake_scoring_response() {
        let dir = base_project("comment-fake");
        write_chapter(
            &dir,
            "正文没有任何相关内容。\n\n<!-- 施工部署 流水施工 -->\n",
        );
        write_json(
            &dir,
            "bid.scoring.json",
            serde_json::json!({
                "items": [
                    {"id":"S01","title":"施工部署","max_score":5,
                     "response":{"section":"施工部署","keywords":["流水施工"]}}
                ],
                "disqualification": []
            }),
        );
        let report = analyze(&dir).unwrap();
        assert_ne!(
            report.scoring.items[0].status, "responded",
            "注释内的标题/关键词不得算作响应: {:?}",
            report.scoring.items[0]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 报告落盘走原子替换,内容完整且不残留临时文件。
    #[test]
    fn write_report_atomic_replaces_without_temp_leftovers() {
        let dir = temp_dir("report-atomic");
        let path = write_report_atomic(&dir, "# 报告\n\n正文\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "# 报告\n\n正文\n");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "不得残留临时文件");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_keyword_is_not_ok() {
        let dir = base_project("partial");
        write_chapter(
            &dir,
            "## 施工部署\n\n流水施工。\n\n<!-- 资料: M01 -->\n<!-- 废标: D01 -->\n",
        );
        write_json(
            &dir,
            "bid.scoring.json",
            serde_json::json!({
                "items": [
                    {"id":"S01","title":"施工部署","max_score":5,"response":{"keywords":["流水施工","不存在的词"]}}
                ],
                "disqualification": [{"id":"D01","title":"保证金","checked":true}]
            }),
        );
        let report = analyze(&dir).unwrap();
        assert_eq!(report.scoring.partial, 1);
        assert!(!report.ok);
        assert!(
            failure_reasons(&report)
                .iter()
                .any(|r| r.contains("部分响应:S01"))
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
