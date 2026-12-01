//! 设置面(方案 v2 P2 发布阻塞项):读写 `~/.qidi/config.toml` 的模型
//! 选择(`[models].default`)与模型 API key(`[model.<id>].api_key`),
//! 并读写授权程度档位(`[ui].permission_mode` + 智能自动 allow 规则组)。
//!
//! 纪律(照 cf-pager config_toml_edit 先例):
//! - toml_edit 保格式编辑,不碰文件里其他任何内容;
//! - 文件存在但解析失败 → 拒绝读写(绝不覆盖用户的坏文件);
//! - 写入走临时文件 + 原子 rename;
//! - API key 只进不出:读取接口永不回传密钥明文,仅回传 has_api_key。
//!
//! 已知取舍(T4b):本模块已引入 `<config.toml>.lock` 跨进程排他锁(fs2),
//! GUI 多实例之间串行化读改写,消除 GUI 实例并发保存丢配置窗口(审计 C11)。
//!
//! **残余风险(已在审计报告 C11 登记)**:内核/TUI 等**非合作写者**不取
//! 该锁,仍可能在 GUI 持锁期间改写 config.toml。为把窗口压到最小,设置
//! 写操作在原子 rename 前**重读当前文件并与原始内容比较**,若被非合作
//! 写者改动则最多重试 3 次完整读改写,持续冲突返回错误(绝不覆盖对方
//! 写入)。"重读通过 → rename"之间的极短窗口内非合作写者再写入仍可能被
//! 覆盖——该残留不可消除,属取舍,登记于审计报告。GUI 自身实例间已由锁
//! 完全互斥,不再存在丢失更新窗口。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fs2::FileExt;
use serde::Serialize;

/// config.toml 路径(与内核/TUI 同一数据面,方案 D7)。
pub fn config_path(home: &Path) -> PathBuf {
    home.join(".qidi").join("config.toml")
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelOption {
    /// `[model.<id>]` 的 id(下拉框的值)。
    pub id: String,
    /// frontmatter 式 name 字段,缺省回落 id。
    pub name: String,
    pub base_url: Option<String>,
    pub has_api_key: bool,
}

/// 任务运行预算(提醒阈值)的合法取值(秒)。30/60/120/240/480 分钟。
/// 预算到期**不终止任务**,仅发一次 `PromptBudgetExceeded` 提醒。
pub const PROMPT_TIMEOUT_ENUM: [u64; 5] = [1800, 3600, 7200, 14400, 28800];

/// 任务运行预算默认值(30 分钟)。缺失/非法/越界一律回退到此。
pub const DEFAULT_PROMPT_TIMEOUT_SECS: u64 = 1800;

/// 校验秒数是否在合法枚举内(仅接受 1800/3600/7200/14400/28800)。
pub fn is_valid_prompt_timeout(secs: u64) -> bool {
    PROMPT_TIMEOUT_ENUM.contains(&secs)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettingsInfo {
    /// 当前 `[models].default`(可能指向内置模型,不在 models 列表中)。
    pub default_model: Option<String>,
    pub models: Vec<ModelOption>,
    /// `[ui].permission_mode` 原样透传;缺省/无法解析时为 None(前端回退谨慎询问)。
    pub permission_mode: Option<String>,
    /// `[permission].allow` 是否恰为智能自动只读规则组(见 [`SMART_AUTO_RULES`])。
    pub smart_auto_rules_active: bool,
    /// `[ui].prompt_timeout_secs`:任务运行预算(提醒阈值,秒)。
    /// 缺失、非整数、负数、0、越界或 `[ui]` 非标准表 → 回退 [`DEFAULT_PROMPT_TIMEOUT_SECS`]。
    pub prompt_timeout_secs: u64,
}

/// 读取设置。文件不存在 → 空列表;解析失败 → Err(拒绝猜测)。
pub fn read_settings(path: &Path) -> Result<SettingsInfo, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SettingsInfo {
                default_model: None,
                models: Vec::new(),
                permission_mode: None,
                smart_auto_rules_active: false,
                prompt_timeout_secs: DEFAULT_PROMPT_TIMEOUT_SECS,
            });
        }
        Err(e) => return Err(format!("读取 {} 失败: {e}", path.display())),
    };
    let doc: toml_edit::DocumentMut = content
        .parse()
        .map_err(|e| format!("{} 不是有效 TOML,拒绝读取: {e}", path.display()))?;

    let default_model = doc
        .get("models")
        .and_then(|i| i.get("default"))
        .and_then(|i| i.as_str())
        .map(str::to_string);

    let mut models = Vec::new();
    // 仅列出标准表:内联表(m = { … })与 dotted-key 定义的模型跳过——
    // 下拉框只提供可安全编辑 api_key 的条目(k3 审计 N3)
    if let Some(table) = doc.get("model").and_then(|i| i.as_table()) {
        for (id, item) in table {
            let Some(entry) = item.as_table() else {
                continue; // 非标准表(内联表等)不在下拉框提供编辑
            };
            let str_field = |key: &str| entry.get(key).and_then(|i| i.as_str()).map(str::to_string);
            models.push(ModelOption {
                id: id.to_string(),
                name: str_field("name").unwrap_or_else(|| id.to_string()),
                base_url: str_field("base_url"),
                has_api_key: entry
                    .get("api_key")
                    .and_then(|i| i.as_str())
                    .is_some_and(|k| !k.is_empty()),
            });
        }
    }
    models.sort_by(|a, b| a.id.cmp(&b.id));
    let permission_mode = doc
        .get("ui")
        .and_then(|i| i.get("permission_mode"))
        .and_then(|i| i.as_str())
        .map(str::to_string);
    let smart_auto_rules_active = read_smart_rules_active(&doc);
    let prompt_timeout_secs = read_prompt_timeout(&doc);
    Ok(SettingsInfo {
        default_model,
        models,
        permission_mode,
        smart_auto_rules_active,
        prompt_timeout_secs,
    })
}

/// 读取 `[ui].prompt_timeout_secs`,严格校验枚举(1800/3600/7200/14400/28800)。
/// 缺失、非整数、负数、0、越界或 `[ui]` 非标准表 → 回退 [`DEFAULT_PROMPT_TIMEOUT_SECS`]。
fn read_prompt_timeout(doc: &toml_edit::DocumentMut) -> u64 {
    doc.get("ui")
        .and_then(|i| i.as_table())
        .and_then(|ui| ui.get("prompt_timeout_secs"))
        .and_then(|i| i.as_integer())
        .filter(|v| *v >= 0)
        .map(|v| v as u64)
        .filter(|v| is_valid_prompt_timeout(*v))
        .unwrap_or(DEFAULT_PROMPT_TIMEOUT_SECS)
}

/// `[permission].allow` 是否恰为智能自动只读规则组(逐元素比对,顺序与
/// 内容都要一致;用户手工改过的 allow 不算,回显不说谎)。
fn read_smart_rules_active(doc: &toml_edit::DocumentMut) -> bool {
    doc.get("permission")
        .and_then(|i| i.get("allow"))
        .and_then(|i| i.as_array())
        .is_some_and(|items| {
            items.len() == SMART_AUTO_RULES.len()
                && items
                    .iter()
                    .zip(SMART_AUTO_RULES)
                    .all(|(v, e)| v.as_str() == Some(e))
        })
}

/// 设置写通用循环:T4b 核心。持 `<config.toml>.lock` 排他锁 → 读当前内容 →
/// 闭包改(内存)→ 原子 rename 前重读当前文件并与原始内容比较 → 一致则
/// 原子写回;被非合作写者改动则最多重试 3 次完整读改写,持续冲突返回错误。
///
/// 锁在读取前获取、持有到原子写回完成,故 GUI 实例间串行化;非合作写者
/// 的残余风险见模块顶部注释(已在审计报告 C11 登记)。
fn locked_read_modify_write<F>(path: &Path, f: F) -> Result<(), String>
where
    F: Fn(&str) -> Result<String, String>,
{
    // 锁前先创建父目录(锁文件必须能落地)。
    let _lock = SettingsLock::acquire(path)?;
    let mut original = read_config_content(path)?;
    for attempt in 0..=3 {
        let new_content = f(&original)?;
        // 原子 rename 前重读当前文件并与原始内容比较(冲突检测)。
        let current = read_config_content(path)?;
        if current == original {
            atomic_write(path, &new_content)?;
            return Ok(());
        }
        // 非合作写者改动了文件:重新读、重新改。
        if attempt == 3 {
            return Err("config.toml 持续被其他进程修改,放弃写入(避免覆盖对方改动)".to_string());
        }
        original = current;
    }
    Err("config.toml 写入重试耗尽".to_string())
}

/// 读 config.toml 文本;NotFound → 空串(文件不存在即视为空配置)。
fn read_config_content(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(c) => Ok(c),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("读取 {} 失败: {e}", path.display())),
    }
}

/// `<config.toml>.lock` 路径(持久锁文件,与目标同目录)。
fn lock_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(".lock");
    PathBuf::from(p)
}

/// 跨进程排他锁的 RAII 持有者(fs2)。锁文件本身持久保留(不随写删除,
/// 避免删锁文件与并发持锁者的竞态);Drop 时释放。
struct SettingsLock {
    file: std::fs::File,
}

impl SettingsLock {
    fn acquire(path: &Path) -> Result<SettingsLock, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 {} 失败: {e}", parent.display()))?;
        }
        let lp = lock_path(path);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lp)
            .map_err(|e| format!("打开锁文件 {} 失败: {e}", lp.display()))?;
        file.lock_exclusive()
            .map_err(|e| format!("加锁 {} 失败: {e}", lp.display()))?;
        Ok(SettingsLock { file })
    }
}

impl Drop for SettingsLock {
    fn drop(&mut self) {
        // 显式调用 fs2::FileExt::unlock(而非 std 1.89+ 的固有 File::unlock),
        // 保证与 lock_exclusive(同 trait)配对;MSRV 1.85 下也一致。
        if let Err(e) = FileExt::unlock(&self.file) {
            tracing::warn!(error = %e, "释放设置锁失败");
        }
    }
}

/// 临时文件名:pid + 原子序号,保证同进程(多线程)与跨进程(pid 不同)唯一。
fn tmp_path(path: &Path, seq: u64) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(format!(".tmp.{}-{seq}", std::process::id()));
    PathBuf::from(p)
}

/// 临时文件唯一序号(进程内原子递增;pid 已保证跨进程不撞)。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 原子落盘(T4b):同目录唯一临时文件(pid+原子序号,`create_new(true)`),
/// `AlreadyExists` 递增重试;仅成功创建后记录 ownership;写/刷/替换失败才
/// 清理;`sync_all` 错误上抛(防断电零字节)。rename 原子替换目标。
fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建 {} 失败: {e}", parent.display()))?;
    }
    let mut owned_tmp: Option<PathBuf> = None;
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = tmp_path(path, seq);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        match opts.open(&tmp) {
            Ok(mut f) => {
                // 成功创建,记录 ownership(后续失败据此清理)。
                owned_tmp = Some(tmp.clone());
                if let Err(e) = f.write_all(content.as_bytes()) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("写入临时文件失败: {e}"));
                }
                if let Err(e) = f.sync_all() {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("刷盘临时文件失败: {e}"));
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建临时文件失败: {e}")),
        }
    }
    let Some(tmp) = owned_tmp else {
        return Err("无法创建唯一临时文件(重试耗尽)".to_string());
    };
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("原子替换失败: {e}")
    })?;
    Ok(())
}

/// 写 `[models].default`(纯内存修改,不落盘)。`[models]` 已存在但不是
/// 标准表时拒绝覆盖——静默改写用户配置违反"绝不覆盖"纪律(k3 审计 W2)。
fn apply_default(doc: &mut toml_edit::DocumentMut, model_id: &str) -> Result<(), String> {
    if doc.get("models").and_then(|i| i.as_table()).is_some() {
        // [models] 已是标准表,直接写入 default
    } else if doc.get("models").is_some() {
        return Err("[models] 已存在但不是标准表,拒绝覆盖;请手工修复该段".to_string());
    } else {
        doc["models"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    doc["models"]["default"] = toml_edit::value(model_id);
    Ok(())
}

/// 保存:设 `[models].default`,可选写 `[model.<id>].api_key`。
/// model_id 必须已存在于 `[model.*]`(只改定义过的模型,不代建)。
pub fn save_settings(
    path: &Path,
    model_id: &str,
    api_key: Option<&str>,
) -> Result<(), String> {
    locked_read_modify_write(path, |content| {
        let mut doc: toml_edit::DocumentMut = content
            .parse()
            .map_err(|e| format!("{} 不是有效 TOML,拒绝覆盖: {e}", path.display()))?;

        // model_id 存在性校验:不存在的模型不代建、不写 default(防手滑写坏配置)
        let Some(models) = doc.get_mut("model").and_then(|i| i.as_table_mut()) else {
            return Err("config.toml 中没有 [model.*] 定义,无可选模型".to_string());
        };
        if !models.contains_key(model_id) {
            return Err(format!("模型 {model_id} 未在 config.toml 中定义"));
        }

        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            let Some(entry) = models.get_mut(model_id).and_then(|i| i.as_table_mut()) else {
                return Err(format!(
                    "模型 {model_id} 的配置不是标准表,拒绝写入 api_key"
                ));
            };
            entry["api_key"] = toml_edit::value(key);
        }

        apply_default(&mut doc, model_id)?;
        Ok(doc.to_string())
    })
}

/// 仅设 `[models].default`,**不要求**该 id 已定义于 `[model.*]`。
///
/// 与 [`save_settings`] 语义不同:后者面向"改一个本地已定义的模型(可顺带
/// 写 api_key)",故校验本地存在性防手滑;本函数面向引导页——Step 3 列的是
/// 服务端 `/v1/models` 目录里的模型,内核 `resolve_default_model` 拿
/// `[models].default` 去**服务端 catalog** 匹配(先按条目 key,再按 `model`
/// 字段),本地 `[model.*]` 只是可选覆盖。用 save_settings 写服务端 id 会
/// 一律得到"模型 X 未在 config.toml 中定义",引导第三步因此全废。
pub fn set_default_model(path: &Path, model_id: &str) -> Result<(), String> {
    let model_id = model_id.trim();
    if model_id.is_empty() {
        return Err("模型 id 不能为空".to_string());
    }
    let model_id = model_id.to_string();
    locked_read_modify_write(path, |content| {
        let mut doc: toml_edit::DocumentMut = content
            .parse()
            .map_err(|e| format!("{} 不是有效 TOML,拒绝覆盖: {e}", path.display()))?;
        apply_default(&mut doc, &model_id)?;
        Ok(doc.to_string())
    })
}

/// 智能自动档放行的只读规则组(写入 `[permission].allow`,每项为裸工具名
/// = 该工具全通配;五项均在内核 cf-workspace `rules.rs::tool_name_to_filter`
/// 白名单内,由 `resolution.rs::parse_toml_permission_section` 的紧凑数组
/// 语法解析)。
pub const SMART_AUTO_RULES: [&str; 5] = ["Read", "Grep", "Glob", "WebSearch", "WebFetch"];

/// 设置授权程度档位(设置面「授权程度」,T3)。
///
/// - `ask`   → `permission_mode = "default"`,移除智能自动规则块;
/// - `smart` → `permission_mode = "default"`,写入只读 allow 规则组;
/// - `trust` → `permission_mode = "always-approve"`,移除智能自动规则块。
///
/// 未知档位在读文件/落盘前直接 Err,文件原样不动。生效时机(双层):
/// allow 规则对之后启动的会话生效(cf-shell spawn.rs 逐会话解析),
/// permission_mode 对之后启动的内核进程生效(permissions.rs 启动读取)。
pub fn set_permission_level(path: &Path, level: &str) -> Result<(), String> {
    let mode = permission_mode_for_level(level)?.to_string();
    locked_read_modify_write(path, |content| {
        let mut doc: toml_edit::DocumentMut = content
            .parse()
            .map_err(|e| format!("{} 不是有效 TOML,拒绝覆盖: {e}", path.display()))?;

        // [ui].permission_mode:档位写值;[ui] 非标准表时拒绝静默改写
        let ui = doc
            .entry("ui")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
        let Some(ui) = ui.as_table_like_mut() else {
            return Err("[ui] 已存在但不是标准表,拒绝覆盖;请手工修复该段".to_string());
        };
        ui.insert("permission_mode", toml_edit::value(mode.as_str()));

        // [permission].allow:smart 写入只读规则组;ask/trust 移除规则块
        if level == "smart" {
            let permission = doc
                .entry("permission")
                .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
            let Some(permission) = permission.as_table_like_mut() else {
                return Err("[permission] 已存在但不是标准表,拒绝覆盖;请手工修复该段".to_string());
            };
            // 就地改造已存在的 allow 数组:保留键值 Item 及其 decor(键前注释),
            // 整体 insert 会丢弃旧 Item 的 decor,导致用户注释丢失。
            if let Some(existing) = permission.get_mut("allow") {
                if let Some(arr) = existing.as_array_mut() {
                    arr.clear();
                    for rule in SMART_AUTO_RULES {
                        arr.push(rule);
                    }
                } else {
                    return Err(
                        "[permission].allow 已存在但不是数组,拒绝覆盖;请手工修复该键".to_string(),
                    );
                }
            } else {
                let mut arr = toml_edit::Array::new();
                for rule in SMART_AUTO_RULES {
                    arr.push(rule);
                }
                permission.insert("allow", toml_edit::value(arr));
            }
        } else if let Some(permission) = doc.get_mut("permission") {
            // 无 [permission] 段时无需清理
            let Some(permission) = permission.as_table_like_mut() else {
                return Err("[permission] 已存在但不是标准表,拒绝覆盖;请手工修复该段".to_string());
            };
            permission.remove("allow");
        }

        Ok(doc.to_string())
    })
}

/// 档位 → `[ui].permission_mode` 取值;未知档位在此拒绝(落盘前)。
fn permission_mode_for_level(level: &str) -> Result<&'static str, String> {
    match level {
        "ask" | "smart" => Ok("default"),
        "trust" => Ok("always-approve"),
        other => Err(format!("未知授权档位: {other}")),
    }
}

/// 设置任务运行预算(提醒阈值,秒)。只接受枚举秒数(1800/3600/7200/14400/28800);
/// 非法秒数在读取/落盘前直接 Err,文件原样不动。
/// 写入走 [`locked_read_modify_write`](T4b 锁 + 唯一临时文件 + 原子替换);
/// `[ui]` 已存在但不是标准表 → 拒绝并保持原文件。
/// 仅对**之后启动的回合**生效(bridge 侧原子预算在保存后更新)。
pub fn set_prompt_timeout_secs(path: &Path, secs: u64) -> Result<(), String> {
    if !is_valid_prompt_timeout(secs) {
        return Err(format!(
            "非法任务运行预算: {secs} 秒;仅允许 {:?}",
            PROMPT_TIMEOUT_ENUM
        ));
    }
    locked_read_modify_write(path, |content| {
        let mut doc: toml_edit::DocumentMut = content
            .parse()
            .map_err(|e| format!("{} 不是有效 TOML,拒绝覆盖: {e}", path.display()))?;

        let ui = doc
            .entry("ui")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
        // 只接受标准表(`[ui]`);inline table(`ui = { ... }`)虽是"表状",
        // 但改写它会破坏用户原有写法,一律拒绝。
        let Some(ui) = ui.as_table_mut() else {
            return Err("[ui] 已存在但不是标准表,拒绝覆盖;请手工修复该段".to_string());
        };
        ui.insert("prompt_timeout_secs", toml_edit::value(secs as i64));
        Ok(doc.to_string())
    })
}

/// TOML 表名安全校验:仅允许 `[A-Za-z0-9_-]`,拒绝点号/引号/空白等
/// 会改变表名解析或注入结构的字符。
fn is_safe_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 新建 `[model.<id>]`(首次运行引导,发布链审计):GUI 此前只能改
/// 已存在模型的 key,新用户没有任何模型定义时无法从零配出第一个模型。
/// 写入内核 `[model.<id>]` 字段子集:model/base_url/name(+可选 api_key)。
pub fn create_model(
    path: &Path,
    id: &str,
    model: &str,
    base_url: &str,
    name: Option<&str>,
    api_key: Option<&str>,
) -> Result<(), String> {
    if !is_safe_model_id(id) {
        return Err("模型 id 只允许字母、数字、- 和 _(不能含点号/空格/引号)".to_string());
    }
    if model.trim().is_empty() || base_url.trim().is_empty() {
        return Err("model 与 base_url 不能为空".to_string());
    }
    let id = id.to_string();
    let model = model.trim().to_string();
    let base_url = base_url.trim().to_string();
    let name = name.map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
    let api_key = api_key.map(str::trim).filter(|k| !k.is_empty()).map(str::to_string);
    locked_read_modify_write(path, |content| {
        let mut doc: toml_edit::DocumentMut = content
            .parse()
            .map_err(|e| format!("{} 不是有效 TOML,拒绝覆盖: {e}", path.display()))?;

        let models = doc
            .entry("model")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
        let Some(models) = models.as_table_like_mut() else {
            return Err("[model] 已存在但不是表,拒绝写入;请手工修复该段".to_string());
        };
        if models.contains_key(&id) {
            return Err(format!("模型 {id} 已存在,请改用其他 id 或直接编辑其 API Key"));
        }
        let mut entry = toml_edit::Table::new();
        entry["model"] = toml_edit::value(model.as_str());
        entry["base_url"] = toml_edit::value(base_url.as_str());
        let display = name.as_deref().unwrap_or(&id);
        entry["name"] = toml_edit::value(display);
        if let Some(key) = api_key.as_deref() {
            entry["api_key"] = toml_edit::value(key);
        }
        models.insert(&id, toml_edit::Item::Table(entry));

        // 尚无默认模型时,新模型即为默认(第一个模型立即可用)
        if doc
            .get("models")
            .and_then(|i| i.get("default"))
            .and_then(|i| i.as_str())
            .is_none()
        {
            apply_default(&mut doc, &id)?;
        }

        Ok(doc.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("qidiwork-settings-{tag}-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    /// 断言:无本配置文件的临时文件残留(临时文件已清理)。
    /// 新临时文件命名 `<目标文件名>.tmp.<pid>-<seq>`,以该前缀精确判定
    /// (不扫描整个 temp 目录里的无关文件)。
    fn assert_no_tmp_residue(p: &Path) {
        let dir = p.parent().unwrap();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        let prefix = format!("{name}.tmp.");
        let mut residue: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&prefix) {
                    residue.push(n);
                }
            }
        }
        assert!(residue.is_empty(), "临时文件残留: {residue:?}");
    }

    #[test]
    fn set_default_model_accepts_id_absent_from_local_table() {
        // 引导页 Step 3 的核心回归:服务端目录里的 id 不在 [model.*] 中,
        // 也必须能写进 [models].default(save_settings 会在这里报错)。
        let p = tmp_path("set-default");
        std::fs::write(
            &p,
            "# 用户注释\n[models]\ndefault = \"m1\" # 旧默认\n\n[model.m1]\nmodel = \"a\"\n",
        )
        .unwrap();
        assert!(save_settings(&p, "KIMI-K3", None).is_err(), "save_settings 仍拒绝未定义 id");
        set_default_model(&p, "  KIMI-K3  ").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# 用户注释"), "注释必须保留");
        assert!(text.contains("default = \"KIMI-K3\""), "trim 后写入: {text}");
        assert!(text.contains("[model.m1]"), "不得代建本地模型块");
        assert_eq!(read_settings(&p).unwrap().default_model.as_deref(), Some("KIMI-K3"));
        assert_no_tmp_residue(&p);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn set_default_model_creates_models_table_when_absent() {
        let p = tmp_path("set-default-new");
        std::fs::write(&p, "[model.m1]\nmodel = \"a\"\n").unwrap();
        set_default_model(&p, "auto").unwrap();
        assert_eq!(read_settings(&p).unwrap().default_model.as_deref(), Some("auto"));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn set_default_model_rejects_blank_and_missing_file() {
        let p = tmp_path("set-default-blank");
        std::fs::write(&p, "[models]\ndefault = \"m1\"\n").unwrap();
        assert!(set_default_model(&p, "   ").is_err());
        assert_eq!(read_settings(&p).unwrap().default_model.as_deref(), Some("m1"), "空 id 不得改动文件");
        // 文件不存在 → 新建(引导期用户还没跑过内核时就是这种状态)
        let fresh = tmp_path("set-default-fresh");
        set_default_model(&fresh, "GLM-5.3-FLASH").unwrap();
        assert_eq!(
            read_settings(&fresh).unwrap().default_model.as_deref(),
            Some("GLM-5.3-FLASH")
        );
        std::fs::remove_file(&fresh).ok();
    }

    #[test]
    fn set_default_model_refuses_non_table_models_section() {
        let p = tmp_path("set-default-nontable");
        std::fs::write(&p, "models = \"oops\"\n").unwrap();
        let err = set_default_model(&p, "m9").unwrap_err();
        assert!(err.contains("不是标准表"), "必须拒绝静默覆盖: {err}");
        assert!(
            std::fs::read_to_string(&p).unwrap().contains("models = \"oops\""),
            "报错后文件原样不动"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn read_lists_models_and_default() {
        let p = tmp_path("read");
        std::fs::write(
            &p,
            "[models]\ndefault = \"m2\"\n\n[model.m1]\nname = \"M One\"\nbase_url = \"https://a/v1\"\n\n[model.m2]\nmodel = \"k3\"\napi_key = \"sk-x\"\n",
        )
        .unwrap();
        let s = read_settings(&p).unwrap();
        assert_eq!(s.default_model.as_deref(), Some("m2"));
        assert_eq!(s.models.len(), 2);
        let m1 = s.models.iter().find(|m| m.id == "m1").unwrap();
        assert_eq!(m1.name, "M One");
        assert!(!m1.has_api_key);
        let m2 = s.models.iter().find(|m| m.id == "m2").unwrap();
        assert!(m2.has_api_key);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn save_sets_default_preserving_comments_and_writes_key() {
        let p = tmp_path("save");
        std::fs::write(
            &p,
            "# 顶部注释\n[models]\ndefault = \"m1\" # 旧默认\n\n[model.m1]\nmodel = \"a\"\n",
        )
        .unwrap();
        save_settings(&p, "m1", Some("  sk-new  ")).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# 顶部注释"), "注释必须保留");
        assert!(text.contains("default = \"m1\""));
        assert!(text.contains("api_key = \"sk-new\""), "trim 后写入: {text}");
        assert_no_tmp_residue(&p);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn save_rejects_unknown_model_and_leaves_file_untouched() {
        let p = tmp_path("unknown");
        let original = "[model.m1]\nmodel = \"a\"\n";
        std::fs::write(&p, original).unwrap();
        let err = save_settings(&p, "ghost", None).unwrap_err();
        assert!(err.contains("未在 config.toml 中定义"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn save_rejects_non_table_models_section() {
        let p = tmp_path("nontable");
        let original = "models = \"oops\"\n\n[model.m1]\nmodel = \"a\"\n";
        std::fs::write(&p, original).unwrap();
        let err = save_settings(&p, "m1", None).unwrap_err();
        assert!(err.contains("不是标准表"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn refuses_to_overwrite_unparseable_file() {
        let p = tmp_path("bad");
        std::fs::write(&p, "这不是 TOML [[[").unwrap();
        assert!(read_settings(&p).is_err());
        assert!(save_settings(&p, "m1", None).is_err());
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "这不是 TOML [[[",
            "坏文件必须原样保留"
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn missing_file_reads_as_empty() {
        let p = tmp_path("missing");
        let s = read_settings(&p).unwrap();
        assert!(s.models.is_empty());
        assert_eq!(s.default_model, None);
        // 空配置下保存应明确拒绝(没有可选模型)
        assert!(save_settings(&p, "m1", None).is_err());
    }

    #[test]
    fn set_permission_level_writes_three_levels() {
        let p = tmp_path("level-three");
        // ask:裸文件 → default,且无规则块
        std::fs::write(&p, "[model.m1]\nmodel = \"a\"\n").unwrap();
        set_permission_level(&p, "ask").unwrap();
        let s = read_settings(&p).unwrap();
        assert_eq!(s.permission_mode.as_deref(), Some("default"));
        assert!(!s.smart_auto_rules_active);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("allow"), "ask 不留规则块: {text}");
        assert!(text.contains("[ui]\npermission_mode = \"default\""), "{text}");

        // smart:default + 只读规则组
        set_permission_level(&p, "smart").unwrap();
        let s = read_settings(&p).unwrap();
        assert_eq!(s.permission_mode.as_deref(), Some("default"));
        assert!(s.smart_auto_rules_active);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("allow = [\"Read\", \"Grep\", \"Glob\", \"WebSearch\", \"WebFetch\"]"),
            "{text}"
        );

        // trust:always-approve,规则块移除
        set_permission_level(&p, "trust").unwrap();
        let s = read_settings(&p).unwrap();
        assert_eq!(s.permission_mode.as_deref(), Some("always-approve"));
        assert!(!s.smart_auto_rules_active);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("allow"), "trust 移除规则块: {text}");
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn set_permission_level_is_idempotent() {
        let p = tmp_path("level-idem");
        std::fs::write(&p, "[model.m1]\nmodel = \"a\"\n").unwrap();
        set_permission_level(&p, "smart").unwrap();
        let once = std::fs::read_to_string(&p).unwrap();
        set_permission_level(&p, "smart").unwrap();
        let twice = std::fs::read_to_string(&p).unwrap();
        assert_eq!(once, twice, "同档位重复写入必须逐字节一致");
        set_permission_level(&p, "ask").unwrap();
        set_permission_level(&p, "smart").unwrap();
        let back = std::fs::read_to_string(&p).unwrap();
        assert_eq!(once, back, "切走再切回必须回到同一内容");
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn set_permission_level_preserves_other_sections_and_comments() {
        let p = tmp_path("level-keep");
        std::fs::write(
            &p,
            "# 顶部注释\n[models]\ndefault = \"m1\" # 旧默认\n\n[ui]\nposition = \"center\"\n\n[permission]\n# 用户自己的注释\nallow = [\"Bash\"]\n\n[model.m1]\nmodel = \"a\"\n",
        )
        .unwrap();
        set_permission_level(&p, "smart").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# 顶部注释"), "顶部注释必须保留");
        assert!(text.contains("default = \"m1\" # 旧默认"), "default 行原样: {text}");
        assert!(text.contains("position = \"center\""), "[ui] 其他键原样: {text}");
        assert!(text.contains("# 用户自己的注释"), "[permission] 注释保留: {text}");
        assert!(
            text.contains("allow = [\"Read\", \"Grep\", \"Glob\", \"WebSearch\", \"WebFetch\"]"),
            "{text}"
        );
        assert!(!text.contains("\"Bash\""), "旧 allow 被替换为标准组: {text}");
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn set_permission_level_rejects_unknown_level_and_bad_sections() {
        // 未知档位:错误信息可读,文件原样不动(校验在读文件之前)
        let p = tmp_path("level-reject");
        let original = "models = \"oops\"\n\n[ui]\nposition = \"c\"\n";
        std::fs::write(&p, original).unwrap();
        let err = set_permission_level(&p, "yolo").unwrap_err();
        assert!(err.contains("未知授权档位"), "{err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);

        // [permission] 非标准表:拒绝且文件原样
        let p2 = tmp_path("level-nontable");
        std::fs::write(&p2, "permission = \"oops\"\n").unwrap();
        let err = set_permission_level(&p2, "smart").unwrap_err();
        assert!(err.contains("不是标准表"), "{err}");
        assert_eq!(std::fs::read_to_string(&p2).unwrap(), "permission = \"oops\"\n");

        // [ui] 非标准表:拒绝
        let p3 = tmp_path("level-uinontable");
        std::fs::write(&p3, "ui = 3\n").unwrap();
        let err = set_permission_level(&p3, "trust").unwrap_err();
        assert!(err.contains("[ui]"), "{err}");
        std::fs::remove_file(&p).ok();
        std::fs::remove_file(&p2).ok();
        std::fs::remove_file(&p3).ok();
    }

    #[test]
    fn permission_level_mapping_covers_three_levels() {
        assert_eq!(permission_mode_for_level("ask").unwrap(), "default");
        assert_eq!(permission_mode_for_level("smart").unwrap(), "default");
        assert_eq!(permission_mode_for_level("trust").unwrap(), "always-approve");
        assert!(permission_mode_for_level("").is_err());
        assert!(permission_mode_for_level("Ask").is_err());
        assert!(permission_mode_for_level("auto").is_err());
    }

    #[test]
    fn create_model_bootstraps_missing_file_and_sets_default() {
        let p = tmp_path("create-boot");
        create_model(
            &p,
            "deepseek",
            "deepseek-chat",
            "https://api.deepseek.com/v1",
            Some("DeepSeek Chat"),
            Some(" sk-test "),
        )
        .unwrap();
        let s = read_settings(&p).unwrap();
        assert_eq!(s.default_model.as_deref(), Some("deepseek"));
        let m = s.models.iter().find(|m| m.id == "deepseek").unwrap();
        assert_eq!(m.name, "DeepSeek Chat");
        assert_eq!(m.base_url.as_deref(), Some("https://api.deepseek.com/v1"));
        assert!(m.has_api_key, "trim 后的 key 应写入");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("api_key = \"sk-test\""), "{text}");
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn create_model_preserves_existing_and_does_not_clobber_default() {
        let p = tmp_path("create-keep");
        std::fs::write(&p, "# 用户注释\n[models]\ndefault = \"m1\"\n\n[model.m1]\nmodel = \"a\"\n")
            .unwrap();
        create_model(&p, "m2", "gpt-4o", "https://api.openai.com/v1", None, None).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# 用户注释"), "注释必须保留");
        assert!(text.contains("default = \"m1\""), "已有 default 不被抢改");
        let s = read_settings(&p).unwrap();
        assert!(s.models.iter().any(|m| m.id == "m2"));
        let m2 = s.models.iter().find(|m| m.id == "m2").unwrap();
        assert_eq!(m2.name, "m2", "缺省 name 回落 id");
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn create_model_rejects_bad_ids_duplicates_and_corrupt_file() {
        let p = tmp_path("create-reject");
        std::fs::write(&p, "[model.m1]\nmodel = \"a\"\n").unwrap();
        assert!(create_model(&p, "a.b", "x", "https://a/v1", None, None)
            .unwrap_err()
            .contains("只允许"));
        assert!(create_model(&p, "", "x", "https://a/v1", None, None).is_err());
        assert!(create_model(&p, "m1", "x", "https://a/v1", None, None)
            .unwrap_err()
            .contains("已存在"));
        // 非法 id/已存在拒绝后,文件原样
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[model.m1]\nmodel = \"a\"\n");
        std::fs::remove_file(&p).ok();

        let bad = tmp_path("create-badfile");
        std::fs::write(&bad, "这不是 TOML [[[").unwrap();
        assert!(create_model(&bad, "m1", "x", "https://a/v1", None, None).is_err());
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "这不是 TOML [[[");
        std::fs::remove_file(&bad).ok();
    }

    #[test]
    fn create_model_surfaces_second_model_via_read() {
        // 全链验证:从零 bootstrap → 读出 → 选第二个模型保存 default
        let p = tmp_path("create-chain");
        create_model(&p, "a1", "m-a", "https://a/v1", None, None).unwrap();
        create_model(&p, "b2", "m-b", "https://b/v1", None, Some("sk-b")).unwrap();
        save_settings(&p, "b2", None).unwrap();
        let s = read_settings(&p).unwrap();
        assert_eq!(s.default_model.as_deref(), Some("b2"));
        assert_eq!(s.models.len(), 2);
        std::fs::remove_file(&p).ok();
    }

    /// T5a:枚举校验——合法值写读回环,非法值在落盘前拒绝且文件原样。
    #[test]
    fn prompt_timeout_enum_validation() {
        assert!(is_valid_prompt_timeout(1800));
        assert!(is_valid_prompt_timeout(3600));
        assert!(is_valid_prompt_timeout(7200));
        assert!(is_valid_prompt_timeout(14400));
        assert!(is_valid_prompt_timeout(28800));
        assert!(!is_valid_prompt_timeout(0));
        assert!(!is_valid_prompt_timeout(1));
        assert!(!is_valid_prompt_timeout(1799));
        assert!(!is_valid_prompt_timeout(1801));
        assert!(!is_valid_prompt_timeout(5400));
        assert!(!is_valid_prompt_timeout(28900));
    }

    /// T5a:set_prompt_timeout_secs 写读回环,其他段/注释原样保留。
    #[test]
    fn set_prompt_timeout_roundtrip_preserves_others() {
        let p = tmp_path("pt-roundtrip");
        std::fs::write(
            &p,
            "# 顶部注释\n[models]\ndefault = \"m1\" # 旧默认\n\n[ui]\nposition = \"center\"\n",
        )
        .unwrap();
        set_prompt_timeout_secs(&p, 3600).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# 顶部注释"), "注释保留: {text}");
        assert!(text.contains("default = \"m1\" # 旧默认"), "default 原样: {text}");
        assert!(text.contains("position = \"center\""), "[ui] 其他键原样: {text}");
        assert!(text.contains("prompt_timeout_secs = 3600"), "{text}");
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 3600);
        assert_no_tmp_residue(&p);
        std::fs::remove_file(&p).ok();
    }

    /// T5a:非法秒数拒绝且文件原样不动。
    #[test]
    fn set_prompt_timeout_rejects_invalid_and_leaves_file() {
        let p = tmp_path("pt-reject");
        let original = "[ui]\nposition = \"c\"\n";
        std::fs::write(&p, original).unwrap();
        let err = set_prompt_timeout_secs(&p, 5400).unwrap_err();
        assert!(err.contains("非法"), "{err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        std::fs::remove_file(&p).ok();
    }

    /// T5a:读取默认值——缺失/非整数/负数/0/越界/[ui] 非表 → 1800。
    #[test]
    fn read_prompt_timeout_defaults_on_invalid() {
        // 缺失
        let p = tmp_path("pt-missing");
        std::fs::write(&p, "[ui]\nposition = \"c\"\n").unwrap();
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 1800);
        std::fs::remove_file(&p).ok();

        // 非整数(字符串)
        let p = tmp_path("pt-str");
        std::fs::write(&p, "[ui]\nprompt_timeout_secs = \"3600\"\n").unwrap();
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 1800);
        std::fs::remove_file(&p).ok();

        // 负数
        let p = tmp_path("pt-neg");
        std::fs::write(&p, "[ui]\nprompt_timeout_secs = -1\n").unwrap();
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 1800);
        std::fs::remove_file(&p).ok();

        // 0
        let p = tmp_path("pt-zero");
        std::fs::write(&p, "[ui]\nprompt_timeout_secs = 0\n").unwrap();
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 1800);
        std::fs::remove_file(&p).ok();

        // 越界(不在枚举内)
        let p = tmp_path("pt-out");
        std::fs::write(&p, "[ui]\nprompt_timeout_secs = 1801\n").unwrap();
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 1800);
        std::fs::remove_file(&p).ok();

        // [ui] 非标准表
        let p = tmp_path("pt-uintable");
        std::fs::write(&p, "ui = 3\n").unwrap();
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 1800);
        std::fs::remove_file(&p).ok();

        // 文件不存在
        let p = tmp_path("pt-nofile");
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 1800);
    }

    /// T5a:合法枚举值读回。
    #[test]
    fn read_prompt_timeout_accepts_enum() {
        for secs in [1800, 3600, 7200, 14400, 28800] {
            let p = tmp_path("pt-enum");
            std::fs::write(&p, format!("[ui]\nprompt_timeout_secs = {secs}\n")).unwrap();
            assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, secs);
            std::fs::remove_file(&p).ok();
        }
    }

    /// T5a:[ui] 已存在但不是标准表 → 拒绝覆盖,文件原样。
    #[test]
    fn set_prompt_timeout_rejects_non_table_ui() {
        let p = tmp_path("pt-uintable-write");
        let original = "ui = 3\n";
        std::fs::write(&p, original).unwrap();
        let err = set_prompt_timeout_secs(&p, 3600).unwrap_err();
        assert!(err.contains("[ui]"), "{err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        std::fs::remove_file(&p).ok();
    }

    /// T5a-R1:inline table(`ui = { ... }`)不是标准表 → 拒绝覆盖,文件原样。
    #[test]
    fn set_prompt_timeout_rejects_inline_table_ui() {
        let p = tmp_path("pt-inline-table");
        let original = "ui = { position = \"c\" }\n";
        std::fs::write(&p, original).unwrap();
        let err = set_prompt_timeout_secs(&p, 3600).unwrap_err();
        assert!(err.contains("[ui]"), "{err}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        assert_no_tmp_residue(&p);
        std::fs::remove_file(&p).ok();
    }

    /// T5a-R1:读取 inline table 时 `prompt_timeout_secs` 回退 1800。
    #[test]
    fn read_prompt_timeout_falls_back_on_inline_table() {
        let p = tmp_path("pt-inline-read");
        std::fs::write(&p, "ui = { position = \"c\" }\n").unwrap();
        assert_eq!(read_settings(&p).unwrap().prompt_timeout_secs, 1800);
        std::fs::remove_file(&p).ok();
    }
}
