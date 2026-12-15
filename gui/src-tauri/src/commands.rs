//! Tauri IPC 命令层:agent 子进程生命周期(M2)+ ACP 会话(M3)。
//!
//! 事件契约(前端,M4 消费):
//!
//! - `agent-exit`:agent 进程退出(ExitInfo)
//! - `acp-event`:BridgeEvent(serde tag=type),含 session_update /
//!   permission_request / disconnected / turn_completed / session_restored
//!
//! 命令契约:`session_start` / `session_prompt` / `session_cancel` /
//! `permission_respond` / `permission_cancel` / `agent_recover`(崩溃恢复)。
//!
//! 锁序约束(k3 M3 审计 §6):AgentState 与 BridgeState 两把 tokio 锁
//! **禁止嵌套持有**——所有路径都是"短锁克隆/取出 Arc 后立即释放"或
//! "跨 spawn 全程持锁但锁内不取另一把"。改动任何启动/恢复路径前先核对本约束。M2 的行级命令
//! (`agent_send`/`agent-line`)已由 ACP 桥取代,移除。
//! 例外:`BridgeState::lifecycle` 是最外层门,门内才取 inner,反向禁止。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::acp::{AcpBridge, BridgeEvent, ImagePayload, reconnect};
use crate::office::{self, ArtifactCard, WorkspaceInfo, watch::ManifestWatch};
use crate::persist::{self, PersistedSession};
use crate::process::{AgentProcess, SpawnConfig};
use crate::settings;
use crate::skills;
use crate::skills_package;
use crate::transport::AgentTransport;

/// 全局 agent 句柄。None = 未启动/已退出。
/// 用 tokio Mutex(而非 std):启动需要跨 spawn 全程持锁,
/// 防止并发调用双开 agent 进程(自查发现)。
#[derive(Default)]
pub struct AgentState {
    inner: tokio::sync::Mutex<Option<Arc<AgentProcess>>>,
}

/// 全局 ACP 桥。None = 未 attach(与 agent 生命周期 1:1,断开即失效)。
/// generation:每次替换桥递增;事件转发任务捕获创建时的代际,发射前
/// 校验——旧桥断连/收尾事件晚到时被静默丢弃,防前端代际混淆
/// (k3 M3 审计 §5)。
pub struct BridgeState {
    inner: tokio::sync::Mutex<Option<Arc<AcpBridge>>>,
    generation: std::sync::atomic::AtomicU64,
    /// 会话生命周期门:永远最外层,门内仍禁止同时持有 AgentState.inner 与 BridgeState.inner。
    lifecycle: tokio::sync::Mutex<()>,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            inner: tokio::sync::Mutex::new(None),
            generation: std::sync::atomic::AtomicU64::new(0),
            lifecycle: tokio::sync::Mutex::new(()),
        }
    }
}

impl BridgeState {
    fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn next_generation(&self) -> u64 {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentStatusInfo {
    pub running: bool,
    pub pid: Option<u32>,
    pub uptime_secs: Option<u64>,
}

fn status_of(proc: Option<&Arc<AgentProcess>>) -> AgentStatusInfo {
    match proc {
        Some(p) => AgentStatusInfo {
            running: p.is_running(),
            pid: p.pid(),
            uptime_secs: Some(p.uptime().as_secs()),
        },
        None => AgentStatusInfo {
            running: false,
            pid: None,
            uptime_secs: None,
        },
    }
}

/// 确保 agent 子进程在运行(幂等),并挂好退出监控。
async fn ensure_agent(app: &AppHandle, state: &AgentState) -> Result<Arc<AgentProcess>, String> {
    let mut guard = state.inner.lock().await;
    if let Some(p) = guard.as_ref() {
        if p.is_running() {
            return Ok(Arc::clone(p));
        }
    }

    let home = app.path().home_dir().ok();
    let resource_dir = app.path().resource_dir().ok();
    let process = AgentProcess::spawn(SpawnConfig::default_agent(home, resource_dir.as_deref()))
        .await
        .map_err(String::from)?;

    // 退出转发 + 状态清理:agent 崩溃后 GUI 可感知(bridge 侧另发
    // Disconnected 事件;恢复编排见 agent_recover)。
    let exit_task_proc = Arc::clone(&process);
    let exit_app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut rx = exit_task_proc.subscribe_exit();
        let info = loop {
            match rx.recv().await {
                Ok(info) => break info,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        };
        let _ = exit_app.emit("agent-exit", info);
        if let Ok(mut guard) = exit_app.state::<AgentState>().inner.try_lock()
            && guard
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(p, &exit_task_proc))
        {
            *guard = None;
        }
    });

    *guard = Some(Arc::clone(&process));
    tracing::info!(pid = process.pid(), "agent 子进程已就绪");
    Ok(process)
}

/// 事件代际门:只有来自当前桥代际的事件才可处理/发射。
fn event_generation_is_current(current: u64, event_generation: u64) -> bool {
    current == event_generation
}

/// 把桥事件转成前端 payload(附带桥代际);旧代际返回 None。
///
/// 代际字段供前端做单调水位防御;旧事件在这里就被丢弃,绝不透传
/// (体检 P1-3:检查必须发生在 `recv().await` 返回之后)。
fn forwardable_payload(
    event: &BridgeEvent,
    bridge_generation: u64,
    current_generation: u64,
) -> Option<serde_json::Value> {
    if !event_generation_is_current(current_generation, bridge_generation) {
        return None;
    }
    let mut payload = serde_json::to_value(event).ok()?;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "generation".to_string(),
            serde_json::Value::from(bridge_generation),
        );
    }
    Some(payload)
}

/// 挂桥事件转发任务。`prelude` 在订阅建立后执行(recover 用来补发恢复结果)。
///
/// 代际校验放在 `recv().await` 返回之后、任何处理/emit 之前:替换桥后,
/// 旧桥队列里已取出或晚到的事件不会被发射(体检 P1-3)。
fn spawn_bridge_event_forwarder<F>(
    app: AppHandle,
    bridge: Arc<AcpBridge>,
    generation: u64,
    prelude: F,
) where
    F: FnOnce(&AcpBridge) + Send + 'static,
{
    tauri::async_runtime::spawn(async move {
        let mut rx = bridge.subscribe();
        prelude(&bridge);
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let current = app.state::<BridgeState>().generation();
                    if !event_generation_is_current(current, generation) {
                        break; // 桥已被替换:本转发任务退役
                    }
                    if let BridgeEvent::TurnCompleted { session_id, .. } = &event {
                        // Turn-terminal linkage (permission fix 2, trigger B):
                        // a permission request still pending when its turn ends
                        // can never be answered. Drop it from the pending table
                        // and report it as PermissionCancelled so the frontend
                        // closes the dialog and clears a stuck busy flag.
                        bridge.expire_permissions_for_session(session_id, "turn_ended");
                    }
                    // 再读一次:记录/清权限期间桥可能已被替换,旧事件不得上屏。
                    let current = app.state::<BridgeState>().generation();
                    let Some(payload) = forwardable_payload(&event, generation, current) else {
                        break;
                    };
                    let _ = app.emit("acp-event", payload);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(dropped = n, "acp-event 订阅滞后");
                    // 丢帧可能吞掉 TurnCompleted → 前端 busy 卡住(P0-2)。
                    // 回灌 QueueLagged 进同一 broadcast,下一轮被本任务转发给
                    // 前端提示「状态可能不同步」。broadcast::send 非阻塞,无死锁。
                    bridge.notify_queue_lagged(n);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// 确保桥存在且 attach 在当前 transport 上,并挂好事件转发。
async fn ensure_bridge(
    app: &AppHandle,
    agent: &Arc<AgentProcess>,
    state: &BridgeState,
) -> Result<Arc<AcpBridge>, String> {
    let mut guard = state.inner.lock().await;
    if let Some(b) = guard.as_ref() {
        if b.is_running() {
            return Ok(Arc::clone(b));
        }
        // 旧桥挂在已死的 transport 上:弃用(其会话清单由 recover 续接)。
        *guard = None;
    }

    // T5a:创建桥时读取用户配置的任务运行预算(提醒阈值,秒)。
    // 读取失败/非法值由 settings::read_settings 回退到默认 1800 秒。
    let budget_secs = app
        .path()
        .home_dir()
        .ok()
        .and_then(|home| {
            settings::read_settings(&settings::config_path(&home))
                .ok()
                .map(|s| s.prompt_timeout_secs)
        })
        .unwrap_or(settings::DEFAULT_PROMPT_TIMEOUT_SECS);

    let bridge = AcpBridge::attach_with_timeout(
        Arc::clone(agent) as Arc<dyn AgentTransport>,
        std::time::Duration::from_secs(budget_secs),
    )
    .map_err(|e| e.to_string())?;

    // 桥事件 → Tauri 事件(前端唯一入口);代际校验在 recv 返回后执行,
    // 旧桥晚到事件(断连收尾等)在替换后不再透传。
    let generation = state.next_generation();
    spawn_bridge_event_forwarder(app.clone(), Arc::clone(&bridge), generation, |_| {});

    *guard = Some(Arc::clone(&bridge));
    Ok(bridge)
}

/// 启动 agent 子进程(幂等)。事件:退出 → `agent-exit`。
/// (行级 `agent-line` 事件已由 M3 的 `acp-event` 取代。)
#[tauri::command]
pub async fn agent_start(
    app: AppHandle,
    state: State<'_, AgentState>,
) -> Result<AgentStatusInfo, String> {
    let process = ensure_agent(&app, &state).await?;
    Ok(status_of(Some(&process)))
}

/// 终止 agent(整树)并等待退出。桥随进程失效(BridgeState 清理由
/// 下次 ensure_bridge 的 is_running 判定完成)。
#[tauri::command]
pub async fn agent_stop(
    agent: State<'_, AgentState>,
    bridge: State<'_, BridgeState>,
) -> Result<AgentStatusInfo, String> {
    let _lifecycle = bridge.lifecycle.lock().await;
    // 在途 prompt 硬门禁(体检 P0-2):有任一会话在跑回合时拒绝停止内核,
    // 后台任务不能被设置页的"保存并重启"静默杀掉。先置停止门再数在途,
    // 新 prompt 在停止门置位后会被 AcpBridge::prompt 拒绝。
    let current = bridge.inner.lock().await.clone();
    if let Some(b) = current {
        b.begin_stop();
        let in_flight = b.in_flight_prompts();
        if in_flight > 0 {
            b.cancel_stop();
            return Err(format!(
                "仍有 {in_flight} 个回合正在执行,已拒绝重启内核;请等任务完成或先停止任务"
            ));
        }
    }
    bridge.inner.lock().await.take();
    let proc = agent.inner.lock().await.take();
    match proc {
        Some(p) => {
            p.shutdown().await;
            Ok(status_of(None))
        }
        None => Ok(status_of(None)),
    }
}

#[tauri::command]
pub async fn agent_status(state: State<'_, AgentState>) -> Result<AgentStatusInfo, String> {
    let guard = state.inner.lock().await;
    Ok(status_of(guard.as_ref()))
}

/// 默认工作区目录名:cwd 未指定时,内核会话落到 `<home>/Documents/<此名>`。
/// 前端 useAgent.ts 的 `DEFAULT_WORKSPACE_NAME` 与之对齐(默认会话的绑定工作区名)。
const DEFAULT_WORKSPACE_DIR: &str = "QidiWork";

/// 用户主目录兜底解析(无新增依赖):Windows 取 `USERPROFILE`,类 Unix 取 `HOME`,
/// 少数环境仅有 `HOMEDRIVE`+`HOMEPATH`。
/// 首选仍走 tauri 的 `app.path().home_dir()`(与本文件其余办公路径同一来源),
/// 仅在其失败时回退到这里。
fn home_dir_from_env() -> Option<PathBuf> {
    for key in ["USERPROFILE", "HOME"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(PathBuf::from(v));
            }
        }
    }
    match (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        (Ok(d), Ok(p)) if !d.trim().is_empty() && !p.trim().is_empty() => {
            Some(PathBuf::from(format!("{}{}", d.trim(), p.trim())))
        }
        _ => None,
    }
}

/// 会话工作目录解析结果(见 [`resolve_session_cwd`])。
struct ResolvedSessionCwd {
    /// 实际下发给 session/new 的目录。
    path: PathBuf,
    /// cwd 未显式指定,走的是默认工作区。
    default_workspace: bool,
    /// 默认工作区创建失败,已回退 `%TEMP%\QidiWork`(需向用户报告)。
    fallback_to_temp: bool,
}

/// 校验显式/持久化 cwd 必须是**本地绝对路径**(start/resume/recover 统一入口)。
///
/// 拒绝:相对路径、UNC(`\\server\share`)、VerbatimUNC(`\\?\UNC\...`)、
/// 设备命名空间(`\\.\`、`\\?\GLOBALROOT` 等)、路径中的 `..` 分量,以及
/// 已存在的 cwd 本身是符号链接/重解析点(junction 等,防目录逃逸)。
/// 不做存在性强制:session/new 之后由内核校验目录可访问。
fn validate_local_absolute_cwd(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("会话工作目录为空".to_string());
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!("会话工作目录必须是绝对路径: {trimmed}"));
    }
    use std::path::Component;
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("会话工作目录不得包含 .. 分量: {trimmed}"));
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let prefix = path.components().next();
        match prefix {
            Some(Component::Prefix(p)) => match p.kind() {
                // 仅接受本地盘符(C:\, \\?\C:\)。UNC / VerbatimUNC / 设备命名空间拒绝。
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {}
                _ => {
                    return Err(format!(
                        "会话工作目录必须是本地绝对路径(拒绝 UNC/设备路径): {trimmed}"
                    ));
                }
            },
            _ => {
                return Err(format!("会话工作目录必须是带盘符的本地绝对路径: {trimmed}"));
            }
        }
    }
    if std::fs::symlink_metadata(&path).is_ok_and(|m| is_reparse_or_symlink(&m)) {
        return Err(format!("会话工作目录不能是符号链接或重解析点: {trimmed}"));
    }
    Ok(path)
}

/// 路径元数据是否指向符号链接/Windows 重解析点。
fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    let linked = meta.file_type().is_symlink();
    #[cfg(windows)]
    let linked = {
        use std::os::windows::fs::MetadataExt;
        linked || meta.file_attributes() & 0x400 != 0
    };
    linked
}

/// 解析会话工作目录:显式 cwd(去空白后非空)先经本地绝对路径校验后原样使用;
/// 否则生成默认工作区 `<home>/Documents/QidiWork` 并 `create_dir_all`。主目录
/// 缺失或创建失败时回退 `%TEMP%\QidiWork`(`fallback_to_temp = true`)。
///
/// 内核契约(cf-shell `agent/mvp_agent/acp_agent.rs::new_session`):`session/new`
/// 的 `cwd` 必填且**必须绝对**——`AbsPathBuf::new` 对相对/空路径报 `invalid_params`。
/// 故这里绝不回退到 `"."`(旧代码在主目录解析失败时会这样做,会被内核拒绝)。
fn resolve_session_cwd(
    explicit: Option<&str>,
    home: Option<&Path>,
) -> Result<ResolvedSessionCwd, String> {
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(ResolvedSessionCwd {
                path: validate_local_absolute_cwd(trimmed)?,
                default_workspace: false,
                fallback_to_temp: false,
            });
        }
    }
    let temp_workspace = || std::env::temp_dir().join(DEFAULT_WORKSPACE_DIR);
    let Some(home) = home else {
        let path = temp_workspace();
        let _ = std::fs::create_dir_all(&path);
        // 默认工作区虽然是程序生成的,仍与显式 cwd 走同一套本地绝对路径校验:
        // 盘符/权限异常导致生成非法路径时明确失败,而不是把坏 cwd 交给内核。
        validate_generated_cwd(&path).map_err(|e| {
            format!("无法生成合法的默认工作区（%TEMP%\\{DEFAULT_WORKSPACE_DIR}）: {e}")
        })?;
        return Ok(ResolvedSessionCwd {
            path,
            default_workspace: true,
            fallback_to_temp: true,
        });
    };
    let primary = home.join("Documents").join(DEFAULT_WORKSPACE_DIR);
    if std::fs::create_dir_all(&primary).is_ok() && validate_generated_cwd(&primary).is_ok() {
        return Ok(ResolvedSessionCwd {
            path: primary,
            default_workspace: true,
            fallback_to_temp: false,
        });
    }
    // 主路径创建失败(权限/盘符不可用等):回退 %TEMP%\QidiWork 并报告。
    let path = temp_workspace();
    let _ = std::fs::create_dir_all(&path);
    validate_generated_cwd(&path).map_err(|e| {
        format!("默认工作区不可用，且 %TEMP%\\{DEFAULT_WORKSPACE_DIR} 也不合法: {e}")
    })?;
    Ok(ResolvedSessionCwd {
        path,
        default_workspace: true,
        fallback_to_temp: true,
    })
}

/// 校验程序生成的默认工作区路径；与显式 cwd 用同一套规则。
fn validate_generated_cwd(path: &Path) -> Result<(), String> {
    validate_local_absolute_cwd(&path.to_string_lossy()).map(|_| ())
}

/// `session_start` 应答:实际工作目录 + 默认工作区标记(前端据此提示用户)。
#[derive(Serialize)]
pub struct SessionStartInfo {
    pub session_id: String,
    /// 实际用于本会话的 cwd(session/new 收到的绝对路径)。
    pub cwd: String,
    /// 是否使用了默认工作区(cwd 未显式指定)。
    pub default_workspace: bool,
    /// 默认工作区创建失败,已回退 `%TEMP%\QidiWork`。
    pub fallback_to_temp: bool,
}

/// 开启(或恢复)一个 ACP 会话:确保 agent + 桥 + initialize,
/// 然后 session/new。返回实际 sessionId 与工作目录。
/// `cwd` 缺省/空白 → 默认工作区 `<home>/Documents/QidiWork`(零摩擦:无需
/// 先选目录即可对话);显式 cwd 原样使用。
/// `office_task`:绑定的办公任务工作区名(前端按当前工作区/cwd 目录名取值),
/// 随 session/new 透传给内核并落入登记簿(续接/恢复时按它还原绑定)。
#[tauri::command]
pub async fn session_start(
    app: AppHandle,
    agent: State<'_, AgentState>,
    bridge: State<'_, BridgeState>,
    cwd: Option<String>,
    office_task: Option<String>,
) -> Result<SessionStartInfo, String> {
    let _lifecycle = bridge.lifecycle.lock().await;
    let process = ensure_agent(&app, &agent).await?;
    let bridge = ensure_bridge(&app, &process, &bridge).await?;
    bridge.ensure_initialized().await?;
    let home = app.path().home_dir().ok().or_else(home_dir_from_env);
    let resolved = resolve_session_cwd(cwd.as_deref(), home.as_deref())?;
    if resolved.fallback_to_temp {
        tracing::warn!(
            dir = %resolved.path.display(),
            "默认工作区创建失败,已回退 %TEMP%\\QidiWork"
        );
    }
    let cwd = resolved.path;
    let session_id = bridge.new_session(cwd.clone(), office_task.clone()).await?;
    let cwd_str = cwd.to_string_lossy().into_owned();
    // 会话登记落盘(k3 M3 审计登记项:GUI 重启后可续接)。
    if let Ok(dir) = app.path().app_data_dir() {
        if let Err(e) = persist::upsert_session(
            &dir,
            PersistedSession {
                session_id: session_id.clone(),
                cwd: cwd_str.clone(),
                title: None,
                task: office_task,
            },
        ) {
            tracing::warn!(%session_id, error = %e, "会话登记落盘失败");
        }
    }
    Ok(SessionStartInfo {
        session_id,
        cwd: cwd_str,
        default_workspace: resolved.default_workspace,
        fallback_to_temp: resolved.fallback_to_temp,
    })
}

async fn registered_document_cwd(
    bridge: &BridgeState,
    session_id: &str,
) -> Result<PathBuf, String> {
    let b = bridge.inner.lock().await.clone().ok_or("桥未就绪")?;
    b.sessions()
        .into_iter()
        .find(|(id, _, _)| id == session_id)
        .map(|(_, cwd, _)| cwd)
        .ok_or_else(|| "会话未登记".to_string())
}

/// 导入资料:不接受前端 cwd 或原文件路径。
#[tauri::command]
pub async fn session_import_document(
    bridge: State<'_, BridgeState>,
    session_id: String,
    name: String,
    data: String,
) -> Result<office::ImportedDocument, String> {
    let cwd = registered_document_cwd(&bridge, &session_id).await?;
    tauri::async_runtime::spawn_blocking(move || {
        office::import_document(&cwd, &session_id, &name, &data)
    })
    .await
    .map_err(|e| format!("导入资料任务失败: {e}"))?
}

#[tauri::command]
pub async fn session_documents(
    bridge: State<'_, BridgeState>,
    session_id: String,
) -> Result<Vec<office::ImportedDocument>, String> {
    let cwd = registered_document_cwd(&bridge, &session_id).await?;
    tauri::async_runtime::spawn_blocking(move || office::list_documents(&cwd, &session_id))
        .await
        .map_err(|e| format!("枚举资料任务失败: {e}"))?
}

/// 发起回合:立即返回;流式更新与回合结束经 `acp-event` 推送。
/// `images`:可选图片附件(base64 + mimeType,composer 附图);缺省/`null`/空数组
/// 均视为无图,与文本一同下发多块 prompt。
///
/// 注:规格要求参数加 `#[serde(default)]`——Tauri v2 命令宏按参数逐个
/// `CommandArg` 反序列化(非 serde 结构体),不支持参数级 serde 属性
/// (实测报 `cannot find attribute serde`);故用 Tauri 惯用的
/// `Option<Vec<_>>` 达成同一「缺省即空」的向后兼容语义。
#[tauri::command]
pub async fn session_prompt(
    bridge: State<'_, BridgeState>,
    session_id: String,
    text: String,
    images: Option<Vec<ImagePayload>>,
) -> Result<(), String> {
    let images = images.unwrap_or_default();
    let b = bridge.inner.lock().await.clone();
    match b {
        Some(b) if b.is_running() => b.prompt(&session_id, &text, &images),
        _ => Err("桥未就绪(agent 未运行或已断开)".into()),
    }
}

#[tauri::command]
pub async fn session_cancel(
    bridge: State<'_, BridgeState>,
    session_id: String,
) -> Result<(), String> {
    let b = bridge.inner.lock().await.clone();
    match b {
        Some(b) if b.is_running() => b.cancel(&session_id),
        _ => Err("桥未就绪".into()),
    }
}

/// 会话模型状态查询(桥缓存的 session/new|load 应答 models 字段原样透传;
/// 无缓存返回 null,前端降级用到合模型上报)。
#[tauri::command]
pub async fn session_models(
    bridge: State<'_, BridgeState>,
    session_id: String,
) -> Result<serde_json::Value, String> {
    let b = bridge.inner.lock().await.clone();
    match b {
        Some(b) if b.is_running() => Ok(b
            .model_state(&session_id)
            .unwrap_or(serde_json::Value::Null)),
        _ => Err("桥未就绪(agent 未运行或已断开)".into()),
    }
}

/// 会话内热切换模型(session/set_model):当前会话后续回合立即生效,
/// 不重启内核。`effort`:可选思考强度档位(经 `_meta.reasoningEffort` 透传,
/// 仅 `Some` 时落键)。返回切换后的模型状态;内核拒绝(allowed_models 门禁/
/// harness 不兼容等)时报错原文。
#[tauri::command]
pub async fn session_set_model(
    bridge: State<'_, BridgeState>,
    session_id: String,
    model_id: String,
    effort: Option<String>,
) -> Result<serde_json::Value, String> {
    let b = bridge.inner.lock().await.clone();
    match b {
        Some(b) if b.is_running() => b.set_model(&session_id, &model_id, effort.as_deref()).await,
        _ => Err("桥未就绪(agent 未运行或已断开)".into()),
    }
}

/// 回填权限审批选择(前端弹窗的结果)。
#[tauri::command]
pub async fn permission_respond(
    bridge: State<'_, BridgeState>,
    request_id: u64,
    option_id: String,
) -> Result<(), String> {
    let b = bridge.inner.lock().await.clone();
    match b {
        Some(b) => b.resolve_permission(request_id, &option_id),
        None => Err("桥未就绪".into()),
    }
}

/// 用户取消权限对话框(非选择式关闭)。
#[tauri::command]
pub async fn permission_cancel(
    bridge: State<'_, BridgeState>,
    request_id: u64,
) -> Result<(), String> {
    let b = bridge.inner.lock().await.clone();
    match b {
        Some(b) => b.cancel_permission(request_id),
        None => Err("桥未就绪".into()),
    }
}

/// 崩溃恢复:重 spawn agent + initialize + 逐会话 session/load。
/// 返回成功恢复的会话数;单会话失败不拖垮其余(经 SessionRestoreFailed
/// 事件上报)。恢复语义见方案 v2 §D2。
#[tauri::command]
pub async fn agent_recover(
    app: AppHandle,
    agent: State<'_, AgentState>,
    bridge: State<'_, BridgeState>,
) -> Result<usize, String> {
    let _lifecycle = bridge.lifecycle.lock().await;
    // 会话清单以磁盘为准(进程内旧桥可能已丢);两处合并去重。
    let data_dir = app.path().app_data_dir().ok();
    let mut sessions: Vec<(String, PathBuf, Option<String>)> = {
        let guard = bridge.inner.lock().await;
        guard.as_ref().map(|b| b.sessions()).unwrap_or_default()
    };
    if let Some(dir) = &data_dir {
        // T4b(审计 C15):load_sessions 读失败原样上抛——恢复失败不再删登记,
        // 读错误也不再被当空列表。损坏文件已由 load_sessions 改名留证并返回 Err。
        for s in persist::load_sessions(dir)
            .map_err(|e| format!("读取会话登记失败(保留登记不删): {e}"))?
        {
            // cwd 校验(k3 M4 审计 §3 + P1-4):统一本地绝对路径校验;不存在/非目录
            // 或 UNC/设备/重解析点的登记项跳过。
            let cwd = match validate_local_absolute_cwd(&s.cwd) {
                Ok(p) if p.is_dir() => p,
                Ok(_) => {
                    tracing::warn!(session_id = %s.session_id, cwd = %s.cwd, "持久化会话 cwd 无效,跳过");
                    continue;
                }
                Err(e) => {
                    tracing::warn!(session_id = %s.session_id, cwd = %s.cwd, error = %e, "持久化会话 cwd 非法,跳过");
                    continue;
                }
            };
            let entry = (s.session_id, cwd, s.task);
            if !sessions.iter().any(|(id, _, _)| *id == entry.0) {
                sessions.push(entry);
            }
        }
    }

    let process = ensure_agent(&app, &agent).await?;
    // 重连沿用用户配置的运行预算(不能退回默认 1800 秒,体检 P2)。
    let budget_secs = app
        .path()
        .home_dir()
        .ok()
        .and_then(|home| {
            settings::read_settings(&settings::config_path(&home))
                .ok()
                .map(|s| s.prompt_timeout_secs)
        })
        .unwrap_or(settings::DEFAULT_PROMPT_TIMEOUT_SECS);
    let (new_bridge, restored, failed) = reconnect(
        Arc::clone(&process) as Arc<dyn AgentTransport>,
        sessions,
        std::time::Duration::from_secs(budget_secs),
    )
    .await?;
    // T4b(审计 C15):恢复失败**不再**从磁盘移除登记——失败可能只是瞬时
    // 服务端/网络问题,下次 recover 仍可重试;仅明确永久不存在或用户删除
    // 才移除。failed 仍用于前端事件上报。
    for (id, err) in &failed {
        tracing::warn!(session_id = %id, error = %err, "会话恢复失败(保留磁盘登记以便重试)");
    }

    // 挂事件转发(带新代际:替换后旧桥晚到事件被丢弃,k3 M3 审计 §5)。
    let generation = bridge.next_generation();

    // W3 补发用克隆:转发任务在 subscribe 之后重发恢复结果——reconnect 内的
    // 原发射早于订阅建立,被 broadcast 丢弃。此处用克隆而非 move:restored 与
    // failed 仍要供返回值 restored.len() 与上面的磁盘移除循环使用。
    let restored_ids = restored.clone();
    let failed_ids = failed.clone();
    spawn_bridge_event_forwarder(app.clone(), Arc::clone(&new_bridge), generation, move |b| {
        // 订阅已建立,补发恢复结果(reconnect 期间无订阅者,原发已丢;双发对前端幂等)
        for id in &restored_ids {
            b.notify_session_restored(id);
        }
        for (id, err) in &failed_ids {
            b.notify_session_restore_failed(id, err);
        }
    });

    *bridge.inner.lock().await = Some(Arc::clone(&new_bridge));
    Ok(restored.len())
}

/// 退出路径的同步清理(main 的 ExitRequested 钩子调用):
/// Job Object terminate 是同步整树回收,不等待进程完全退出
/// (应用退出场景下由内核兜底,方案 v2 §D4)。
pub fn terminate_current(state: &AgentState) {
    // 退出钩子是同步上下文:try_lock 失败(正被启动流程持有)时
    // 依赖 Job Object kill-on-close 兜底,不阻塞退出。
    if let Ok(guard) = state.inner.try_lock()
        && let Some(p) = guard.as_ref()
    {
        p.terminate();
    }
}

/// 办公工作台状态:watcher 句柄(单实例)。root 由首次调用方决定。
#[derive(Default)]
pub struct OfficeState {
    watch: tokio::sync::Mutex<Option<Arc<ManifestWatch>>>,
}

/// 办公数据面挂载点:扫描 + 启动 manifest 监听(幂等)。前端在应用
/// 初始化时调用一次;每次 manifest 变更经 `office-event` 推送
/// {task, artifacts}(变更后即时重读,卡片实时刷新,方案 v2 P1)。
#[tauri::command]
pub async fn office_watch_start(
    app: AppHandle,
    state: State<'_, OfficeState>,
) -> Result<(), String> {
    let mut guard = state.watch.lock().await;
    if guard.is_some() {
        return Ok(());
    }
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    let root = office::workspaces_root(&home);
    let _ = std::fs::create_dir_all(&root);

    let watch_root = root.clone();
    let office_app = app.clone();
    let watch = ManifestWatch::start(watch_root, move |task| {
        // 失效通知而非快照(k3 P1a 审计 §4:事件与拉取乱序时,
        // 快照可能用过期数据覆盖新数据;前端收到后自行重拉)
        let _ = office_app.emit("office-event", serde_json::json!({ "task": task }));
    })
    .map_err(|e| e.to_string())?;
    *guard = Some(Arc::new(watch));
    tracing::info!(root = %root.display(), "office manifest 监听已启动");
    Ok(())
}

/// 工作区列表(左区)。
#[tauri::command]
pub async fn office_scan(app: AppHandle) -> Result<Vec<WorkspaceInfo>, String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    Ok(office::list_workspaces(&office::workspaces_root(&home)))
}

/// 技能列表(左区「常用技能」)。只读扫描 ~/.qidi/skills/*/SKILL.md
/// frontmatter;真正的技能执行与权限审批都在 agent 内核侧。
#[tauri::command]
pub async fn skills_list(app: AppHandle) -> Result<Vec<skills::SkillInfo>, String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    Ok(skills::list_skills(&skills::skills_root(&home)))
}

/// 一键安装官方技能包(R8):下载官方 zip → 落 %TEMP% → 解压到
/// `~/.qidi/skills/`,已存在的同名技能目录整组跳过(不覆盖用户数据)。
/// 返回 `{installed: 新增技能目录数, path: 技能根目录}`。
#[tauri::command]
pub async fn install_skills_package(
    app: AppHandle,
) -> Result<skills_package::InstallReport, String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    let root = skills::skills_root(&home);
    let added = skills_package::download_and_extract(&root).await?;
    tracing::info!(installed = added.len(), path = %root.display(), "官方技能包安装完成");
    Ok(skills_package::InstallReport {
        installed: added.len(),
        path: root.to_string_lossy().into_owned(),
    })
}

/// 设置读取(设置面):当前默认模型 + [model.*] 可选项。
/// 永不回传 api_key 明文,只回传 has_api_key。
#[tauri::command]
pub async fn settings_read(app: AppHandle) -> Result<settings::SettingsInfo, String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    settings::read_settings(&settings::config_path(&home))
}

/// 设置保存(设置面):设 [models].default = model_id;api_key 非空时
/// 一并写入该模型的 [model.<id>].api_key。内核在下次启动时生效。
#[tauri::command]
pub async fn settings_save(
    app: AppHandle,
    model_id: String,
    api_key: Option<String>,
) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    settings::save_settings(&settings::config_path(&home), &model_id, api_key.as_deref())
}

/// 引导页专用:只设 [models].default,**不要求**该 id 已在本地 [model.*]
/// 定义(服务端目录里的模型由内核向服务端 catalog 匹配)。
#[tauri::command]
pub async fn settings_set_default_model(app: AppHandle, model_id: String) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    settings::set_default_model(&settings::config_path(&home), &model_id)
}

/// 新建模型定义(首次运行引导):写入 [model.<id>](model/base_url/name
/// +可选 api_key);无默认模型时自动指向它。内核下次启动生效。
#[tauri::command]
pub async fn settings_create_model(
    app: AppHandle,
    id: String,
    model: String,
    base_url: String,
    name: Option<String>,
    api_key: Option<String>,
) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    settings::create_model(
        &settings::config_path(&home),
        &id,
        &model,
        &base_url,
        name.as_deref(),
        api_key.as_deref(),
    )
}

/// 设置授权程度档位(设置面「授权程度」):ask/smart/trust,未知档位报错且不落盘。
/// 生效时机:规则块对之后启动的会话生效;permission_mode 对之后启动的内核进程生效。
#[tauri::command]
pub async fn settings_set_permission_level(app: AppHandle, level: String) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    settings::set_permission_level(&settings::config_path(&home), &level)
}

/// 设置任务运行预算(提醒阈值,秒;T5a)。只接受枚举秒数
/// (1800/3600/7200/14400/28800);保存成功则更新当前桥的原子预算,
/// 仅影响**之后启动**的回合(正在跑的回合沿用创建时快照)。
#[tauri::command]
pub async fn settings_set_prompt_timeout(
    app: AppHandle,
    bridge: State<'_, BridgeState>,
    secs: u64,
) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    settings::set_prompt_timeout_secs(&settings::config_path(&home), secs)?;
    // 保存成功后更新当前桥的原子预算(若桥存在)。仅影响下次 prompt。
    // 用 await 拿锁(不用 try_lock):锁被占用时不得静默跳过桥更新就返回 Ok。
    // 锁内只做 set_prompt_timeout_secs,不跨 await 持锁。
    let guard = bridge.inner.lock().await;
    if let Some(b) = guard.as_ref() {
        b.set_prompt_timeout_secs(secs);
    }
    drop(guard);
    Ok(())
}

/// 历史会话清单(侧栏「历史会话」)。
#[tauri::command]
pub async fn sessions_history(app: AppHandle) -> Result<Vec<PersistedSession>, String> {
    let dir = app.path().app_data_dir().ok().ok_or("无法解析数据目录")?;
    persist::load_sessions(&dir).map_err(|e| format!("读取会话登记失败: {e}"))
}

/// 记录会话标题(前端在会话首条 prompt 后调用;截断在前端做)。
#[tauri::command]
pub async fn session_set_title(
    app: AppHandle,
    bridge: State<'_, BridgeState>,
    session_id: String,
    title: String,
) -> Result<(), String> {
    let _lifecycle = bridge.lifecycle.lock().await;
    let dir = app.path().app_data_dir().ok().ok_or("无法解析数据目录")?;
    persist::set_title(&dir, &session_id, &title).map_err(|e| format!("标题记录失败: {e}"))
}

/// 恢复单个历史会话:ensure agent/桥 → session/load;SessionRestored
/// 事件经既有转发到前端切换 active sessionId(界面消息不回放,历史
/// 上下文在 agent 侧续接)。
#[tauri::command]
pub async fn session_resume(
    app: AppHandle,
    agent: State<'_, AgentState>,
    bridge: State<'_, BridgeState>,
    session_id: String,
) -> Result<(), String> {
    let _lifecycle = bridge.lifecycle.lock().await;
    let dir = app.path().app_data_dir().ok().ok_or("无法解析数据目录")?;
    let s = persist::load_sessions(&dir)
        .map_err(|e| format!("读取会话登记失败: {e}"))?
        .into_iter()
        .find(|s| s.session_id == session_id)
        .ok_or("会话未登记")?;
    let cwd = validate_local_absolute_cwd(&s.cwd)?;
    if !cwd.is_dir() {
        return Err(format!("会话工作目录已失效: {}", s.cwd));
    }
    let process = ensure_agent(&app, &agent).await?;
    let b = ensure_bridge(&app, &process, &bridge).await?;
    b.ensure_initialized().await?;
    if b.sessions().iter().any(|(id, _, _)| id == &session_id) {
        // 已在本桥也要发事件:前端只在收到 SessionRestored 时切 active
        // sessionId,早退不发会让点击静默无效(k3 审计)
        b.notify_session_restored(&session_id);
        return Ok(());
    }
    // 登记簿的绑定随 session/load 一并还原(office_task;续接后产物面板跟着走)
    b.load_session(&session_id, cwd, s.task).await?;
    b.notify_session_restored(&session_id);
    Ok(())
}

/// 删除单条历史会话登记。archive=true 时把该条追加进
/// `<data_dir>/sessions-archive-<时间戳>.json`(读现有数组→push→写回,
/// 不存在则新建;时间戳照 clear_sessions 的毫秒格式);随后从登记簿移除。
/// 只删登记:原文件与内核转录都保留;删除成功后从桥上遗忘该会话(先尽力
/// `cancel` 进行中的回合,`cancel` 仅尽力通知,不代表内核已完全停止)。
///
/// T4b:归档+删除全部在 `delete_session_with_archive` 的锁内完成,不再在
/// 锁外做读改写;未登记返回错误,桥内状态保持原样。
#[tauri::command]
pub async fn session_delete(
    app: AppHandle,
    bridge: State<'_, BridgeState>,
    session_id: String,
    archive: bool,
) -> Result<String, String> {
    let _lifecycle = bridge.lifecycle.lock().await;
    let dir = app.path().app_data_dir().ok().ok_or("无法解析数据目录")?;
    // 锁内完成归档+删除并返回被删记录;失败(含 NotFound)时桥内原样。
    let _entry = persist::delete_session_with_archive(&dir, &session_id, archive)
        .map_err(|e| format!("删除失败: {e}"))?;
    let b = bridge.inner.lock().await.clone();
    if let Some(b) = b {
        let _ = b.cancel(&session_id);
        b.forget_session(&session_id);
    }
    let short: String = session_id.chars().take(8).collect();
    Ok(format!("已删除会话记录「{short}」(原文件与内核转录保留)"))
}

/// 历史会话数量(启动自动连接的判断依据)。
#[tauri::command]
pub async fn sessions_count(app: AppHandle) -> Result<usize, String> {
    let dir = app.path().app_data_dir().ok().ok_or("无法解析数据目录")?;
    persist::load_sessions(&dir)
        .map(|l| l.len())
        .map_err(|e| format!("读取会话登记失败: {e}"))
}

/// 清空历史会话登记;archive=true 时先改名留档。仅清 GUI 登记簿,
/// agent 侧对话内容不动;登记清空成功后把这些会话从桥内一并遗忘。
#[tauri::command]
pub async fn sessions_clear(
    app: AppHandle,
    bridge: State<'_, BridgeState>,
    archive: bool,
) -> Result<String, String> {
    let _lifecycle = bridge.lifecycle.lock().await;
    let dir = app.path().app_data_dir().ok().ok_or("无法解析数据目录")?;
    // T4b:clear_sessions 在锁内返回实际清空的 ID 列表,commands 据此清理
    // 桥内状态(不再在锁外自行 load 读改写)。
    let (registered, report) =
        persist::clear_sessions(&dir, archive).map_err(|e| format!("清空失败: {e}"))?;
    let b = bridge.inner.lock().await.clone();
    if let Some(b) = b {
        for id in &registered {
            let _ = b.cancel(id);
            b.forget_session(id);
        }
    }
    Ok(report)
}

/// 删除任务工作区(含目录内全部产物文件,不可恢复)。校验链统一走
/// [`office::checked_task_dir`]:task 名合法 → 目录不是链接/junction →
/// canonicalize 后必须是 workspaces 根的**直接子目录**(等值/越界都拒绝,
/// 防 task="." 删光整个根,k3 审计 P1)。
#[tauri::command]
pub async fn office_delete_workspace(app: AppHandle, task: String) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    let root = office::workspaces_root(&home);
    let canonical =
        office::checked_task_dir(&root, &task)?.ok_or_else(|| format!("工作区不存在: {task}"))?;
    std::fs::remove_dir_all(&canonical).map_err(|e| format!("删除失败: {e}"))
}

/// 指定任务的产物卡片(右区;切换工作区/初始拉取)。
/// 只返回已登记且未被 GUI 隐藏的条目(sidecar 过滤,见 visible_artifacts)。
#[tauri::command]
pub async fn office_artifacts(app: AppHandle, task: String) -> Result<Vec<ArtifactCard>, String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    office::visible_artifacts(&office::workspaces_root(&home), &task)
}

/// 用系统默认程序打开产物。签名是 `task + 完整产物引用(path+registered_at)`,
/// 旧前端只传 `name` 时**仅唯一匹配**放行(体检 P0-3):服务端重读 manifest,
/// 仅放行**已登记**的产物路径,再过扩展名白名单 + 本地盘符约束。
#[tauri::command]
pub async fn office_open(
    app: AppHandle,
    task: String,
    path: Option<String>,
    registered_at: Option<f64>,
    name: Option<String>,
) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    let root = office::workspaces_root(&home);
    let card = office::locate_artifact(
        &root,
        &task,
        &office::ArtifactLocator {
            path,
            registered_at,
            name,
        },
    )?;
    let canonical = office::open_allowed(&card.path)?;
    // 系统打开失败必须上抛,前端才能提示(不再静默 fire-and-forget)。
    office::open_in_system(&canonical)
}

/// 仅从右侧面板移除产物登记(GUI sidecar 隐藏),磁盘文件保留。
#[tauri::command]
pub async fn office_remove_artifact(
    app: AppHandle,
    task: String,
    path: Option<String>,
    registered_at: Option<f64>,
    name: Option<String>,
) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    office::remove_artifact(
        &office::workspaces_root(&home),
        &task,
        &office::ArtifactLocator {
            path,
            registered_at,
            name,
        },
        false,
    )
}

/// 删除已登记产物：先写 sidecar 隐藏登记，再删除实际文件。
#[tauri::command]
pub async fn office_delete_artifact(
    app: AppHandle,
    task: String,
    path: Option<String>,
    registered_at: Option<f64>,
    name: Option<String>,
) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    office::remove_artifact(
        &office::workspaces_root(&home),
        &task,
        &office::ArtifactLocator {
            path,
            registered_at,
            name,
        },
        true,
    )
}

/// 在系统文件管理器中定位已登记产物。
#[tauri::command]
pub async fn office_reveal_artifact(
    app: AppHandle,
    task: String,
    path: Option<String>,
    registered_at: Option<f64>,
    name: Option<String>,
) -> Result<(), String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    let root = office::workspaces_root(&home);
    let canonical = office::reveal_artifact_path(
        &root,
        &task,
        &office::ArtifactLocator {
            path,
            registered_at,
            name,
        },
    )?;
    office::reveal_in_system(&canonical)
}

/// 预览读取上限:标书正文 1-2MB 级,留足余量;超限引导走系统打开。
const PREVIEW_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// 预览读取产物字节(base64 返回)。与 office_open 同一道校验链:
/// manifest 已登记 → 扩展名白名单 → 本地盘符约束(read 链另剔除 html,
/// 见 open_allowed_for_read),另加大小上限。
/// `max_bytes` 允许调用方收紧上限(如 md 预览 2MB),在后端读文件前
/// 短路(k3 审计 Note5:避免超大文件白走 base64 IPC 传输+解码);
/// 上限恒被钳制在 PREVIEW_MAX_BYTES 内,不会放大。
#[tauri::command]
pub async fn office_read_file(
    app: AppHandle,
    task: String,
    path: Option<String>,
    registered_at: Option<f64>,
    name: Option<String>,
    max_bytes: Option<u64>,
) -> Result<String, String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    let root = office::workspaces_root(&home);
    // 与 office_open 同一套定位/校验链:同名产物必须靠完整引用消歧,
    // 否则预览会读到另一份同名文件(体检 P0-3)。
    let card = office::locate_artifact(
        &root,
        &task,
        &office::ArtifactLocator {
            path,
            registered_at,
            name,
        },
    )?;
    let canonical = office::open_allowed_for_read(&card.path)?;
    let limit = max_bytes
        .unwrap_or(PREVIEW_MAX_BYTES)
        .min(PREVIEW_MAX_BYTES);
    // 32MB 级读入 + base64 编码是重阻塞活,移到阻塞线程池执行,
    // 避免拖慢同进程的其他 IPC 命令(W6,step 交叉审计遗留项)。
    tauri::async_runtime::spawn_blocking(move || {
        // 预检给出带实际大小的明确错误;强制上限由下方 take() 保证——
        // metadata 与读取之间文件可能被替换膨胀,读后再验一次(deepseek 审计 W1)。
        let size = std::fs::metadata(&canonical)
            .map_err(|e| format!("读取元数据失败: {e}"))?
            .len();
        if size > limit {
            return Err(format!(
                "文件 {}MB 超过预览上限 {}MB",
                size / (1024 * 1024),
                limit / (1024 * 1024)
            ));
        }
        use std::io::Read as _;
        let file = std::fs::File::open(&canonical).map_err(|e| format!("打开文件失败: {e}"))?;
        let mut bytes = Vec::with_capacity(size as usize);
        file.take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("读取失败: {e}"))?;
        if bytes.len() as u64 > limit {
            return Err(format!(
                "文件在读取期间增长,超过预览上限 {}MB",
                limit / (1024 * 1024)
            ));
        }
        use base64::Engine as _;
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    })
    .await
    .map_err(|e| {
        // panic 与普通 join 失败分开记录,便于定位(step 审计 W1)
        match &e {
            tauri::Error::JoinError(je) if je.is_panic() => {
                tracing::error!("office_read_file 阻塞任务 panic");
                "预览读取内部错误".to_string()
            }
            _ => format!("预览读取任务失败: {e}"),
        }
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 独占的临时基目录(避免并发测试互踩);返回尚未创建的路径。
    fn unique_temp(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qidiwork-cmd-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 规格核心:session_start 的 cwd=None 分支 → 创建 `<home>/Documents/QidiWork`
    /// 并返回该路径(而非旧的 `"."` / 主目录本身)。
    #[test]
    fn default_cwd_creates_documents_workspace_and_returns_path() {
        let home = unique_temp("home");
        let resolved = resolve_session_cwd(None, Some(&home)).unwrap();
        assert!(resolved.default_workspace, "cwd=None 应判定为默认工作区");
        assert!(!resolved.fallback_to_temp, "正常主目录不应回退 TEMP");
        assert_eq!(
            resolved.path,
            home.join("Documents").join(DEFAULT_WORKSPACE_DIR)
        );
        assert!(
            resolved.path.is_dir(),
            "默认工作区目录应被 create_dir_all 创建"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 空/纯空白 cwd 与 None 同义(前端可能传 "" 或 "  ")。
    #[test]
    fn blank_cwd_treated_as_default_workspace() {
        let home = unique_temp("home-blank");
        let resolved = resolve_session_cwd(Some("   "), Some(&home)).unwrap();
        assert!(resolved.default_workspace);
        assert!(!resolved.fallback_to_temp);
        assert_eq!(
            resolved.path,
            home.join("Documents").join(DEFAULT_WORKSPACE_DIR)
        );
        assert!(resolved.path.is_dir());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 显式 cwd(去首尾空白)原样使用,不创建、不标记默认。
    #[test]
    fn explicit_cwd_used_verbatim_and_not_marked_default() {
        let home = unique_temp("home-explicit");
        let raw = if cfg!(windows) {
            "  C:\\proj\\x  "
        } else {
            "  /proj/x  "
        };
        let expected = if cfg!(windows) {
            "C:\\proj\\x"
        } else {
            "/proj/x"
        };
        let resolved = resolve_session_cwd(Some(raw), Some(&home)).unwrap();
        assert!(!resolved.default_workspace);
        assert!(!resolved.fallback_to_temp);
        assert_eq!(resolved.path, PathBuf::from(expected));
    }

    /// P1-4:显式 cwd 的本地绝对路径边界(start/resume/recover 同一校验函数)。
    #[test]
    fn explicit_cwd_rejects_unc_device_and_parent_components() {
        for bad in [
            "relative/dir",
            ".",
            "..",
            "/a/../b",
            r"C:\a\..\b",
            r"\\server\share",
            r"\\?\UNC\server\share",
            r"\\.\C:\Windows",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1",
        ] {
            assert!(
                validate_local_absolute_cwd(bad).is_err(),
                "应拒绝非本地绝对路径: {bad}"
            );
        }
        let ok = if cfg!(windows) {
            r"C:\proj\x"
        } else {
            "/proj/x"
        };
        assert!(validate_local_absolute_cwd(ok).is_ok());
    }

    /// 无主目录 → 回退 `%TEMP%\QidiWork`,并置 fallback_to_temp 供前端报告。
    #[test]
    fn missing_home_falls_back_to_temp_workspace() {
        let resolved = resolve_session_cwd(None, None).unwrap();
        assert!(resolved.default_workspace);
        assert!(resolved.fallback_to_temp, "无主目录应回退 TEMP");
        assert_eq!(
            resolved.path,
            std::env::temp_dir().join(DEFAULT_WORKSPACE_DIR)
        );
    }

    /// 程序生成的默认工作区也必须通过本地绝对路径校验（与显式 cwd 同一规则）：
    /// 合法绝对目录放行，相对/非法路径明确失败，不把坏 cwd 交给内核。
    #[test]
    fn generated_default_cwd_is_validated() {
        assert!(
            validate_generated_cwd(&std::env::temp_dir()).is_ok(),
            "TEMP 是合法本地绝对路径"
        );
        assert!(
            validate_generated_cwd(Path::new("relative/QidiWork")).is_err(),
            "相对目录必须被拒绝"
        );
    }

    /// 正常默认工作区生成后同样能通过最终校验（回归：不能只对显式 cwd 校验）。
    #[test]
    fn default_workspace_path_passes_local_absolute_validation() {
        let home = unique_temp("home-validate");
        let resolved = resolve_session_cwd(None, Some(&home)).unwrap();
        let text = resolved.path.to_string_lossy().to_string();
        assert!(
            validate_local_absolute_cwd(&text).is_ok(),
            "默认工作区必须是合法本地绝对路径: {text}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 环境变量兜底契约:解析出的主目录(若有)必须是绝对路径——
    /// 内核只接受绝对 cwd,相对主目录会让默认工作区被 session/new 拒绝。
    #[test]
    fn home_dir_from_env_is_absolute_when_present() {
        if let Some(home) = home_dir_from_env() {
            assert!(home.is_absolute(), "主目录应为绝对路径: {home:?}");
        }
    }

    /// P1-3:代际门在事件已从 recv 取出后才判定,旧代际必须被丢弃。
    #[test]
    fn stale_bridge_generation_is_not_forwarded() {
        let event = BridgeEvent::TurnCompleted {
            session_id: "sess-1".to_string(),
            stop_reason: "end_turn".to_string(),
        };
        assert!(event_generation_is_current(2, 2));
        assert!(!event_generation_is_current(3, 2));
        assert!(
            forwardable_payload(&event, 2, 3).is_none(),
            "旧桥事件不得生成前端 payload"
        );
        let payload = forwardable_payload(&event, 3, 3).expect("当前代际应转发");
        assert_eq!(payload["type"], "turn_completed");
        assert_eq!(payload["generation"], 3, "事件必须携带桥代际");
    }

    #[test]
    fn bridge_generation_is_monotonic() {
        let state = BridgeState::default();
        let a = state.next_generation();
        let b = state.next_generation();
        assert!(b > a);
        assert_eq!(state.generation(), b);
    }
}

/// 标书导出(P0a):模板 OOXML 填充。只写 .docx,不写 manifest(单写者=card.py)。
#[tauri::command]
pub async fn bid_export_docx(
    app: tauri::AppHandle,
    request: crate::office::bid::model::BidExportRequest,
) -> Result<crate::office::bid::model::BidExportResult, String> {
    let style_id = request
        .style_id
        .clone()
        .unwrap_or_else(|| crate::office::bid::paths::DEFAULT_STYLE_ID.to_string());
    let max_pages = request.max_pages;
    let tpl = crate::office::bid::paths::resolve_template_path(&app, &style_id)?;
    if request.output_path.trim().is_empty() {
        return Err("输出路径为空".to_string());
    }
    let out = PathBuf::from(&request.output_path);
    let out_display = out.display().to_string();
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // 实测页数放在同一个 blocking 闭包里：测量本身是阻塞的（WPS COM，≤90s），
    // 且失败只降级不阻断——没测到页数不代表导出失败。
    let (stats, bytes, measured) = tauri::async_runtime::spawn_blocking(move || {
        let (stats, bytes) = office::bid::fill::export(&request, &tpl, &out)?;
        let measured = office::bid::pages::measure(&out).ok();
        Ok::<_, crate::office::bid::BidError>((stats, bytes, measured))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    let (pages, words, over_max_pages) = office::bid::pages::summarize(measured, max_pages);
    Ok(crate::office::bid::model::BidExportResult {
        path: out_display,
        bytes,
        chapters: stats.chapters,
        paragraphs: stats.paragraphs,
        tables: stats.tables,
        figures: stats.figures,
        pages,
        words,
        over_max_pages,
    })
}

/// 标书产物结构校验:样式/页面/模板残留(不查业务计数)
#[tauri::command]
pub async fn bid_check_docx(
    path: String,
) -> Result<crate::office::bid::verify::VerifyReport, String> {
    let p = path;
    tauri::async_runtime::spawn_blocking(move || office::bid::verify::verify(Path::new(&p), None))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}
/// Markdown → docx 导出(P1-3 前端「导出标书」弹窗)。
///
/// 与 CLI `bid-export --md` 同一终点:读 md → 以 md 父目录为图片基准解析
/// → 走应用资源目录里的默认模板(`DEFAULT_STYLE_ID`)填充导出。
/// `number`:是否自动编号(B.2 的 `--no-number` 复选框取反),None 视为开。
/// `max_pages`:页数红线(可选),None 不设限;超限只在结果里标记,不阻断导出。
#[tauri::command]
pub async fn bid_export_md(
    app: AppHandle,
    md_path: String,
    out_path: String,
    number: Option<bool>,
    max_pages: Option<u32>,
) -> Result<crate::office::bid::model::BidExportResult, String> {
    if md_path.trim().is_empty() {
        return Err("Markdown 路径为空".to_string());
    }
    if out_path.trim().is_empty() {
        return Err("输出路径为空".to_string());
    }
    let src = std::fs::read_to_string(&md_path)
        .map_err(|e| format!("读 Markdown 文件失败 {md_path}: {e}"))?;
    // 图片相对路径按 Markdown 文件所在目录解析(规格 P1-1 §1)
    let md = PathBuf::from(&md_path);
    let base_dir = md.parent().map(Path::to_path_buf).unwrap_or_default();
    let (title, chapters) =
        office::bid::markdown::parse_markdown_with(&src, &base_dir, number.unwrap_or(true))
            .map_err(|e| e.to_string())?;
    let tpl =
        office::bid::paths::resolve_template_path(&app, office::bid::paths::DEFAULT_STYLE_ID)?;
    let out = PathBuf::from(&out_path);
    let out_display = out.display().to_string();
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let req = crate::office::bid::model::BidExportRequest {
        title,
        chapters,
        output_path: out_path.clone(),
        style_id: None,
        figure_width_cm: None,
        max_pages,
    };
    let (stats, bytes, measured) = tauri::async_runtime::spawn_blocking(move || {
        let (stats, bytes) = office::bid::fill::export(&req, &tpl, &out)?;
        let measured = office::bid::pages::measure(&out).ok();
        Ok::<_, crate::office::bid::BidError>((stats, bytes, measured))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    let (pages, words, over_max_pages) = office::bid::pages::summarize(measured, max_pages);
    Ok(crate::office::bid::model::BidExportResult {
        path: out_display,
        bytes,
        chapters: stats.chapters,
        paragraphs: stats.paragraphs,
        tables: stats.tables,
        figures: stats.figures,
        pages,
        words,
        over_max_pages,
    })
}

/// 标书体检结果：报告 + 落盘路径 + Markdown 原文。
#[derive(Serialize)]
pub struct BidHealthResult {
    pub report: crate::office::bid::audit::HealthReport,
    pub report_path: String,
    pub report_markdown: String,
}

/// 标书体检：评分响应 + 废标核对 + 资料授权 + 结构问题。
#[tauri::command]
pub async fn bid_health_report(project_dir: String) -> Result<BidHealthResult, String> {
    if project_dir.trim().is_empty() {
        return Err("项目目录为空".to_string());
    }
    let dir = PathBuf::from(project_dir);
    tauri::async_runtime::spawn_blocking(move || {
        let report = office::bid::audit::analyze(&dir)?;
        let markdown = office::bid::audit::render_markdown(&report);
        let path = office::bid::audit::write_report_atomic(&dir, &markdown)?;
        Ok::<_, crate::office::bid::BidError>(BidHealthResult {
            report,
            report_path: path.display().to_string(),
            report_markdown: markdown,
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// 记录一次跨项目资料复用授权；写 `bid.authorizations.json`。
///
/// 这是用户明确点击“确认授权”后的落盘动作；未授权不得调用。
#[tauri::command]
pub async fn bid_health_authorize(
    project_dir: String,
    material_id: String,
    authorized_by: String,
    scope: String,
    expires_at: Option<String>,
) -> Result<(), String> {
    if project_dir.trim().is_empty() {
        return Err("项目目录为空".to_string());
    }
    if material_id.trim().is_empty() {
        return Err("资料编号为空".to_string());
    }
    if authorized_by.trim().is_empty() {
        return Err("请填写授权人".to_string());
    }
    let dir = PathBuf::from(project_dir);
    tauri::async_runtime::spawn_blocking(move || {
        // 授权前用当前磁盘状态复核:该资料必须真的处于"待授权"。
        // 前端可能拿的是旧报告(切换过项目目录),后端不能信任它(体检 P0-4)。
        let report = office::bid::audit::analyze(&dir)?;
        let row = report
            .materials
            .items
            .iter()
            .find(|m| m.id == material_id)
            .ok_or_else(|| {
                crate::office::bid::BidError::new(format!(
                    "本次体检未发现资料 {material_id} 的引用,请重新体检后再授权"
                ))
            })?;
        if row.status != "pending_authorization" {
            return Err(crate::office::bid::BidError::new(format!(
                "资料 {material_id} 当前状态为 {}，无需授权",
                row.status
            )));
        }
        office::bid::audit::authorize_material(
            &dir,
            &material_id,
            &authorized_by,
            &scope,
            expires_at,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// 撤销一次跨项目资料复用授权；向 `bid.authorizations.json` 追加撤销记录。
///
/// 与授权同理，后端按磁盘当前状态复核该资料**当前确实处于已授权**，
/// 不信任前端旧报告；撤销后由调用方刷新体检报告。
#[tauri::command]
pub async fn bid_health_revoke_authorization(
    project_dir: String,
    material_id: String,
    revoked_by: Option<String>,
) -> Result<(), String> {
    if project_dir.trim().is_empty() {
        return Err("项目目录为空".to_string());
    }
    if material_id.trim().is_empty() {
        return Err("资料编号为空".to_string());
    }
    let dir = PathBuf::from(project_dir);
    tauri::async_runtime::spawn_blocking(move || {
        let report = office::bid::audit::analyze(&dir)?;
        let row = report
            .materials
            .items
            .iter()
            .find(|m| m.id == material_id)
            .ok_or_else(|| {
                crate::office::bid::BidError::new(format!(
                    "本次体检未发现资料 {material_id} 的引用，请重新体检后再撤销"
                ))
            })?;
        if row.status != "authorized" {
            return Err(crate::office::bid::BidError::new(format!(
                "资料 {material_id} 当前状态为 {}，没有可撤销的授权",
                row.status
            )));
        }
        office::bid::audit::revoke_authorization(&dir, &material_id, revoked_by.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// 下载 GUI 更新包到 `%TEMP%\qidiwork-update\`(施工规格 2026-11-17 §U.3)。
///
/// 流式写盘 + 边写边算 sha256(不整包进内存),超限 / 摘要不符 / 验签失败
/// 一律删除已下载文件并 Err;`sig` 是清单里的 base64 Ed25519 签名,
/// 签名对象为 sha256 的 **32 字节原始摘要**。成功后把下载结果写入
/// [`crate::updater::UpdateRegistry`](fail-closed 链:运行阶段据此核验)。
#[tauri::command]
pub async fn download_gui_update(
    version: String,
    url: String,
    sha256: String,
    sig: Option<String>,
    registry: State<'_, crate::updater::UpdateRegistry>,
) -> Result<crate::updater::DownloadedUpdate, String> {
    let update =
        crate::updater::download_update_versioned(&url, &sha256, sig.as_deref(), &version).await?;
    // 登记可信记录(覆盖旧记录;键规范化失败不影响已下载文件,只上抛)
    let record = crate::updater::VerifiedUpdate {
        path: update.path.clone(),
        sha256: update.sha256.clone(),
        bytes: update.bytes,
        verified: update.verified,
        version,
    };
    registry.record(&update.path, record)?;
    Ok(update)
}

/// 打开**固定的**官方发布页(不接受前端传入的 URL)。
///
/// 更新失败时的回退入口:旧实现把清单里的原始 URL 直接交系统 opener,
/// 被篡改的清单可以返回 `file:`/自定义协议/任意站点,绕过应用内 SHA-256、
/// Ed25519 与登记簿校验(体检 P0-5)。这里把"打开哪个地址"钉死在 Rust 常量,
/// 前端只负责触发。
#[tauri::command]
pub async fn open_release_page(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt as _;
    app.opener()
        .open_url(crate::updater::RELEASE_PAGE_URL, None::<&str>)
        .map_err(|e| format!("打开发布页失败: {e}"))
}

/// 校验外部链接 scheme：仅允许 http/https/mailto（与前端 Markdown 链接白名单一致）。
///
/// 0.1.16 起前端不再持有 plugin-opener 的 open-url/open-path 能力（P0-5 收窄），
/// 所有外部打开统一走本命令；拒绝 `file:`、自定义协议、无 scheme 的裸路径。
pub fn validate_external_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("链接为空".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("链接格式无效: {e}"))?;
    match parsed.scheme() {
        "http" | "https" | "mailto" => Ok(trimmed.to_string()),
        other => Err(format!("不支持的链接协议: {other}")),
    }
}

/// 打开外部链接（仅 http/https/mailto）。
#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    let url = validate_external_url(&url)?;
    tauri_plugin_opener::open_url(&url, None::<&str>).map_err(|e| format!("打开链接失败: {e}"))
}

/// 校验并返回可打开的体检报告路径：必须是 `project_dir/标书体检报告.md` 的
/// 规范化结果，且为常规文件；拒绝项目目录之外或经链接指向别处的路径。
pub fn resolve_bid_report_path(project_dir: &str, report_path: &str) -> Result<PathBuf, String> {
    let dir = project_dir.trim();
    let report = report_path.trim();
    if dir.is_empty() {
        return Err("项目目录为空".to_string());
    }
    if report.is_empty() {
        return Err("报告路径为空".to_string());
    }
    let dir_path = std::fs::canonicalize(dir).map_err(|e| format!("项目目录无效: {e}"))?;
    let expected = std::fs::canonicalize(dir_path.join(office::bid::audit::DEFAULT_REPORT_FILE))
        .map_err(|e| format!("报告文件无效: {e}"))?;
    let actual =
        std::fs::canonicalize(report).map_err(|e| format!("报告文件无效: {e}"))?;
    if actual != expected {
        return Err("只允许打开项目目录下的标书体检报告".to_string());
    }
    if !actual.is_file() {
        return Err("报告文件不存在或不是文件".to_string());
    }
    Ok(actual)
}

/// 打开标书体检报告（仅允许项目目录下的默认报告文件）。
#[tauri::command]
pub async fn open_bid_report(project_dir: String, report_path: String) -> Result<(), String> {
    let path = resolve_bid_report_path(&project_dir, &report_path)?;
    let path = path.to_string_lossy().to_string();
    tauri_plugin_opener::open_path(path, None::<&str>).map_err(|e| format!("打开报告失败: {e}"))
}

/// 运行已下载的安装程序(fail-closed 链)。
///
/// 仅允许 `%TEMP%\qidiwork-update\` 下直接存放的 `.exe`,且必须命中
/// [`crate::updater::UpdateRegistry`] 中 `verified=true`、重哈希一致的可信记录;
/// 后端独立拒绝,不依赖前端禁用。
#[tauri::command]
pub async fn run_downloaded_update(
    path: String,
    registry: State<'_, crate::updater::UpdateRegistry>,
) -> Result<(), String> {
    crate::updater::run_downloaded_update(&path, &registry).await
}

#[cfg(test)]
mod opener_narrow_tests {
    use super::*;

    #[test]
    fn external_url_allows_only_http_https_mailto() {
        for ok in [
            "https://example.com/a?b=1",
            "http://example.com",
            "mailto:user@example.com",
        ] {
            assert!(validate_external_url(ok).is_ok(), "应允许: {ok}");
        }
        for bad in [
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "qidiwork://recharge/return?order_id=x",
            "ftp://example.com/a",
            r"C:\Windows\win.ini",
            "",
        ] {
            assert!(validate_external_url(bad).is_err(), "应拒绝: {bad}");
        }
    }

    #[test]
    fn bid_report_path_must_be_project_report_file() {
        let dir =
            std::env::temp_dir().join(format!("qidiwork-open-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let report = dir.join(office::bid::audit::DEFAULT_REPORT_FILE);
        std::fs::write(&report, "# report").unwrap();
        let resolved =
            resolve_bid_report_path(&dir.to_string_lossy(), &report.to_string_lossy()).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&report).unwrap());

        let other = dir.join("other.md");
        std::fs::write(&other, "x").unwrap();
        assert!(
            resolve_bid_report_path(&dir.to_string_lossy(), &other.to_string_lossy()).is_err(),
            "项目目录内非默认报告文件应拒绝"
        );

        let outside =
            std::env::temp_dir().join(format!("qidiwork-open-outside-{}.md", std::process::id()));
        std::fs::write(&outside, "x").unwrap();
        assert!(
            resolve_bid_report_path(&dir.to_string_lossy(), &outside.to_string_lossy()).is_err(),
            "项目目录外文件应拒绝"
        );

        let _ = std::fs::remove_file(&report);
        assert!(
            resolve_bid_report_path(&dir.to_string_lossy(), &report.to_string_lossy()).is_err(),
            "报告缺失时应拒绝"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
    }
}
