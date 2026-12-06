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
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::model::ymd_from_days;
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
    let chapters = load_chapters(dir, &manifest)?;
    let scoring = load_optional::<ScoringFile>(dir, SCORING_FILE)?.unwrap_or_default();
    let materials = load_optional::<MaterialsFile>(dir, MATERIALS_FILE)?.unwrap_or_default();
    let authorizations =
        load_optional::<Vec<Authorization>>(dir, AUTHORIZATIONS_FILE)?.unwrap_or_default();

    let current_project = current_project_key(&manifest);
    let today = today_string();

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
    let problems = project::validate_project(dir)?;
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

    let manifest = project::load_manifest(dir)?;
    let materials_path = dir.join(MATERIALS_FILE);
    let materials: MaterialsFile = if materials_path.exists() {
        serde_json::from_str(&std::fs::read_to_string(&materials_path)?)
            .map_err(|e| BidError::new(format!("解析 {MATERIALS_FILE} 失败: {e}")))?
    } else {
        MaterialsFile::default()
    };
    let material = materials
        .items
        .iter()
        .find(|m| m.id == material_id)
        .ok_or_else(|| BidError::new(format!("资料库中没有 {material_id}")))?;

    let auth_path = dir.join(AUTHORIZATIONS_FILE);
    let mut auths: Vec<Authorization> = if auth_path.exists() {
        serde_json::from_str(&std::fs::read_to_string(&auth_path)?)
            .map_err(|e| BidError::new(format!("解析 {AUTHORIZATIONS_FILE} 失败: {e}")))?
    } else {
        Vec::new()
    };

    let to_project = current_project_key(&manifest);
    auths.retain(|a| !(a.material_id == material_id && a.to_project == to_project));
    auths.push(Authorization {
        material_id: material_id.to_string(),
        from_project: material.source_project.clone(),
        to_project,
        authorized_by: authorized_by.trim().to_string(),
        authorized_at: now_string(),
        scope: if scope.trim().is_empty() {
            "仅用于本项目投标文件".to_string()
        } else {
            scope.trim().to_string()
        },
        expires_at: expires_at
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        revoked_at: None,
    });
    let json = serde_json::to_string_pretty(&auths)
        .map_err(|e| BidError::new(format!("授权记录序列化失败: {e}")))?;
    std::fs::write(&auth_path, format!("{json}\n"))?;
    Ok(())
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

        let section_ok = item
            .response
            .section
            .as_deref()
            .map(|s| candidates.iter().any(|c| contains_section(&c.text, s)))
            .unwrap_or(true);
        let hits = item
            .response
            .keywords
            .iter()
            .filter(|k| candidates.iter().any(|c| c.text.contains(k.as_str())))
            .count();
        let keywords_ok = item.response.keywords.is_empty() || hits == item.response.keywords.len();

        let has_signal =
            item.response.section.is_some() || item.response.chapter.is_some() || hits > 0;
        let (status, detail, chapter_rel) = if section_ok && keywords_ok {
            let ch = item
                .response
                .chapter
                .as_deref()
                .and_then(|want| chapters.iter().find(|c| chapter_matches(&c.rel, want)))
                .map(|c| c.rel.as_str())
                .unwrap_or("");
            ("responded", "章节/关键词命中".to_string(), ch.to_string())
        } else if has_signal {
            let mut why = Vec::new();
            if !section_ok {
                why.push("小节标题未命中".to_string());
            }
            if !keywords_ok {
                why.push(format!("关键词 {}/{}", hits, item.response.keywords.len()));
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

fn contains_section(text: &str, section: &str) -> bool {
    let want = section.trim();
    if want.is_empty() {
        return true;
    }
    if text.contains(want) {
        return true;
    }
    let stripped = strip_numbering(want);
    if !stripped.is_empty() && text.contains(stripped) {
        return true;
    }
    text.lines().any(|line| {
        let line = line.trim_start_matches('#').trim();
        line.contains(want) || (!stripped.is_empty() && line.contains(stripped))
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

        let own_project = material.source_project.trim() == current_project
            || material.source_project.trim().is_empty();
        let listed = material
            .authorized_projects
            .iter()
            .any(|p| p.trim() == current_project);
        let logged = authorizations.iter().any(|a| {
            a.material_id == *id
                && a.to_project.trim() == current_project
                && a.revoked_at.is_none()
                && a.expires_at
                    .as_deref()
                    .map(|d| d.trim().is_empty() || d.trim() >= today)
                    .unwrap_or(true)
        });

        let (status, detail) = if own_project {
            ("authorized", "本项目自有资料".to_string())
        } else if listed {
            ("authorized", "资料条目已声明授权项目".to_string())
        } else if logged {
            ("authorized", "授权记录有效".to_string())
        } else {
            (
                "pending_authorization",
                format!(
                    "来源项目「{}」，未找到本项目授权记录",
                    if material.source_project.is_empty() {
                        "未填写"
                    } else {
                        material.source_project.as_str()
                    }
                ),
            )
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
    text: String,
}

fn load_chapters(dir: &Path, manifest: &ProjectManifest) -> BidResult<Vec<ChapterText>> {
    let paths = project::chapter_paths(dir, manifest)?;
    let root = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let text = std::fs::read_to_string(&path)
            .map_err(|_| BidError::new(format!("章节文件不存在: {}", path.display())))?;
        let rel = path
            .strip_prefix(&root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));
        out.push(ChapterText { rel, text });
    }
    Ok(out)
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

fn today_string() -> String {
    now_string()[..10].to_string()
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
    let chapters = load_chapters(dir, manifest)?;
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
