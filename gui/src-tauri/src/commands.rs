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

/// 纯路径形态校验:必须是**本地绝对路径**(不做任何文件系统访问)。
///
/// 拒绝:空串、相对路径、路径中的 `..` 分量、UNC(`\\server\share`)、
/// VerbatimUNC(`\\?\UNC\...`)、设备命名空间(`\\.\`、`\\?\GLOBALROOT` 等)、
/// 盘符相对(`C:foo`)与无盘符绝对路径(`\foo`)。Windows 仅接受本地盘符
/// (`C:\`、`\\?\C:\`)。
///
/// 只做字符串/分量判断,不调用 canonicalize / symlink_metadata 等,因此对
/// 被控输入(UNC 等)不会触发 SMB 或设备解析。`label` 仅用于错误文案。
/// 供会话 cwd、标书体检/授权与报告打开等入口复用。
fn validate_local_absolute_path(raw: &str, label: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label}为空"));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!("{label}必须是绝对路径: {trimmed}"));
    }
    use std::path::Component;
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{label}不得包含 .. 分量: {trimmed}"));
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
                        "{label}必须是本地绝对路径(拒绝 UNC/设备路径): {trimmed}"
                    ));
                }
            },
            _ => {
                return Err(format!("{label}必须是带盘符的本地绝对路径: {trimmed}"));
            }
        }
    }
    Ok(path)
}

/// 校验显式/持久化 cwd 必须是**本地绝对路径**(start/resume/recover 统一入口)。
///
/// 先做纯路径预检(见 [`validate_local_absolute_path`]),再拒绝已存在的 cwd
/// 本身是符号链接/重解析点(junction 等,防目录逃逸)。
/// 不做存在性强制:session/new 之后由内核校验目录可访问。
fn validate_local_absolute_cwd(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    let path = validate_local_absolute_path(trimmed, "会话工作目录")?;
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

/// 校验 `path` 是已存在的**目录**，且本身不是符号链接/Windows 重解析点。
///
/// 调用方须先完成本地绝对路径预检(见 [`validate_local_absolute_path`])，
/// 保证此处不会对 UNC/设备路径触发文件系统解析。`label` 仅用于错误文案。
fn ensure_dir_not_link(path: &Path, label: &str) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("{label}不存在或不可访问({}): {e}", path.display()))?;
    if is_reparse_or_symlink(&meta) {
        return Err(format!(
            "{label}不能是符号链接或重解析点: {}",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!("{label}不是目录: {}", path.display()));
    }
    Ok(())
}

/// 标书体检三个入口(`report` / `authorize` / `revoke`)的项目目录口径：
/// 本地绝对路径 + 已存在目录 + 非符号链接/重解析点。
///
/// 与 `open_bid_report` 的项目目录校验保持一致：纯路径预检先拒绝
/// UNC/设备/相对路径(不触发 SMB/设备解析)，再拒绝项目目录自身是
/// 符号链接/junction，避免把链接目录交给体检读取或授权文件落盘。
fn validate_bid_project_dir(raw: &str) -> Result<PathBuf, String> {
    let path = validate_local_absolute_path(raw, "项目目录")?;
    ensure_dir_not_link(&path, "项目目录")?;
    Ok(path)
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
    // R-2：项目目录必须先过本地绝对路径 + 非链接/重解析点校验，再进入体检与报告落盘。
    let dir = validate_bid_project_dir(&project_dir)?;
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
    // R-2：与体检入口同一口径校验项目目录，避免授权记录写到链接/UNC 项目目录。
    let dir = validate_bid_project_dir(&project_dir)?;
    if material_id.trim().is_empty() {
        return Err("资料编号为空".to_string());
    }
    if authorized_by.trim().is_empty() {
        return Err("请填写授权人".to_string());
    }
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
    // R-2：与体检/授权入口同一口径校验项目目录，避免撤销记录写到链接/UNC 项目目录。
    let dir = validate_bid_project_dir(&project_dir)?;
    if material_id.trim().is_empty() {
        return Err("资料编号为空".to_string());
    }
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

/// 要求 `path` 是已存在的**常规文件**，且本身不是符号链接/Windows 重解析点。
///
/// 用 `symlink_metadata`（不解引用）检查：链接即使指向常规文件也拒绝，
/// 避免 `is_file()` / canonicalize 把"经链接指向别处"误判为合法。`label`
/// 仅用于错误文案。
fn ensure_regular_file_not_link(path: &Path, label: &str) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("{label}不存在或不可访问({}): {e}", path.display()))?;
    if is_reparse_or_symlink(&meta) {
        return Err(format!(
            "{label}不能是符号链接或重解析点: {}",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!("{label}不是常规文件: {}", path.display()));
    }
    Ok(())
}

/// 校验并返回可打开的体检报告路径：必须是 `project_dir/标书体检报告.md` 的
/// 规范化结果，且项目目录、报告文件与报告路径均不得是符号链接/重解析点。
///
/// 顺序：先做纯路径预检（[`validate_local_absolute_path`]），再检查项目目录
/// 自身不是链接，随后 canonicalize 项目目录并**只**把固定报告文件名拼到该
/// 规范化目录上（不 canonicalize `expected`）；再检查报告文件/报告路径非常规
/// 文件/链接，最后才 canonicalize 报告路径并做三项等值校验（完整路径、父目录、
/// 文件名）。这样即使预检之后报告被替换成指向项目外 `.cmd` 的链接，`actual`
/// 也会落到链接目标而无法等于 `expected`，不会出现旧实现那样"两侧同时
/// canonicalize 到外部目标"而放行的情况。
///
/// 残余窗口：`actual = canonicalize(report_path)` 之后到系统 opener 按路径
/// 打开 `actual` 之前，报告文件仍可能被替换为符号链接/重解析点；纯路径
/// opener API 无法消除该窗口。祖先目录是 junction 时也不在本函数检查范围
/// （只拒绝项目目录自身是链接）。
pub fn resolve_bid_report_path(project_dir: &str, report_path: &str) -> Result<PathBuf, String> {
    let dir = project_dir.trim();
    let report = report_path.trim();
    if dir.is_empty() {
        return Err("项目目录为空".to_string());
    }
    if report.is_empty() {
        return Err("报告路径为空".to_string());
    }
    // 1) 纯路径预检：本地绝对路径，拒绝相对/..、UNC/VerbatimUNC/设备路径。
    let dir_path = validate_local_absolute_path(dir, "项目目录")?;
    let report_path_buf = validate_local_absolute_path(report, "报告路径")?;

    // 2) 项目目录本身不得是符号链接/junction（否则“项目目录”可整体指向别处）。
    ensure_dir_not_link(&dir_path, "项目目录")?;

    // 3) 先规范化项目目录；`expected` 由规范化目录 + 固定文件名拼出，**不做
    //    canonicalize**，避免报告被替换为外部链接时两侧同时落到外部目标。
    let canonical_dir =
        std::fs::canonicalize(&dir_path).map_err(|e| format!("项目目录无效: {e}"))?;
    let expected = canonical_dir.join(office::bid::audit::DEFAULT_REPORT_FILE);

    // 4) 固定的报告文件与前端传入的报告路径都必须是常规文件且非链接/重解析点。
    ensure_regular_file_not_link(&expected, "标书体检报告")?;
    ensure_regular_file_not_link(&report_path_buf, "报告路径")?;

    // 5) 预检全部通过后才 canonicalize 报告路径：父目录必须等于规范化项目
    //    目录，文件名必须等于固定报告名。Windows 文件系统大小写不敏感，
    //    磁盘上的 `标书体检报告.MD` 也应可打开（0.1.17 旧逻辑可开）；因此
    //    Windows 下文件名按 ASCII 大小写不敏感比较。expected 仍由规范化
    //    目录 + 固定名构造、不 canonicalize，避免链接被同时解析到外部。
    let actual =
        std::fs::canonicalize(&report_path_buf).map_err(|e| format!("报告文件无效: {e}"))?;
    let actual_name_ok = match actual.file_name().and_then(|n| n.to_str()) {
        Some(name) if cfg!(windows) => {
            name.eq_ignore_ascii_case(office::bid::audit::DEFAULT_REPORT_FILE)
        }
        Some(name) => name == office::bid::audit::DEFAULT_REPORT_FILE,
        None => false,
    };
    if actual.parent() != Some(canonical_dir.as_path()) || !actual_name_ok {
        return Err("只允许打开项目目录下的标书体检报告".to_string());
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

    /// 测试临时目录（Drop 时递归清理；断言失败也不留垃圾）。
    /// 所有链接/目标都建在同一临时根下，清理不会触及根之外的任何路径。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("qidiwork-open-report-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 创建**文件**符号链接；Windows 无权限(1314)时走统一 skip 计数并返回 false，
    /// 其他失败（环境异常）直接 panic，不静默假绿。
    #[cfg(windows)]
    fn symlink_file_or_skip(link: &Path, target: &Path, label: &str) -> bool {
        match std::os::windows::fs::symlink_file(target, link) {
            Ok(()) => true,
            Err(e) if e.raw_os_error() == Some(1314) => {
                crate::test_support::skip_permission_test(label);
                false
            }
            Err(e) => panic!("{label}: 创建文件符号链接失败: {e}"),
        }
    }

    /// 创建**文件**符号链接；其他失败直接 panic，不静默假绿。
    #[cfg(unix)]
    fn symlink_file_or_skip(link: &Path, target: &Path, label: &str) -> bool {
        match std::os::unix::fs::symlink(target, link) {
            Ok(()) => true,
            Err(e) => panic!("{label}: 创建文件符号链接失败: {e}"),
        }
    }

    /// 创建**目录**符号链接/junction（Windows 优先 junction，无需提权）。
    /// 无法创建时走统一 skip 计数并返回 false。
    #[cfg(windows)]
    fn symlink_dir_or_skip(link: &Path, target: &Path, label: &str) -> bool {
        if crate::test_support::create_junction(link, target) {
            return true;
        }
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        crate::test_support::skip_permission_test(label);
        false
    }

    /// 创建**目录**符号链接；失败直接 panic，不静默假绿。
    #[cfg(unix)]
    fn symlink_dir_or_skip(link: &Path, target: &Path, label: &str) -> bool {
        match std::os::unix::fs::symlink(target, link) {
            Ok(()) => true,
            Err(e) => panic!("{label}: 创建目录符号链接失败: {e}"),
        }
    }

    #[test]
    fn bid_report_path_must_be_project_report_file() {
        let root = TempDir::new("basic");
        let dir = root.path().join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let report = dir.join(office::bid::audit::DEFAULT_REPORT_FILE);
        std::fs::write(&report, "# report").unwrap();
        let resolved =
            resolve_bid_report_path(&dir.to_string_lossy(), &report.to_string_lossy()).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&report).unwrap());
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(
            resolved.parent(),
            Some(canonical_dir.as_path()),
            "解析结果父目录必须是规范化后的项目目录"
        );
        assert_eq!(
            resolved.file_name().and_then(|n| n.to_str()),
            Some(office::bid::audit::DEFAULT_REPORT_FILE),
            "解析结果文件名必须是固定报告名"
        );
        // 词法上带 `.` 的报告路径也应 canonicalize 到同一个 expected（expected 不做 canonicalize）。
        let dotted = dir.join(".").join(office::bid::audit::DEFAULT_REPORT_FILE);
        assert_eq!(
            resolve_bid_report_path(&dir.to_string_lossy(), &dotted.to_string_lossy()).unwrap(),
            std::fs::canonicalize(&report).unwrap(),
            "非规范词法路径应解析到同一 canonical 报告路径"
        );

        let other = dir.join("other.md");
        std::fs::write(&other, "x").unwrap();
        let err =
            resolve_bid_report_path(&dir.to_string_lossy(), &other.to_string_lossy()).unwrap_err();
        assert!(
            err.contains("只允许打开项目目录下"),
            "项目目录内非默认报告文件应被身份校验拒绝: {err}"
        );

        let outside = root.path().join("outside.md");
        std::fs::write(&outside, "x").unwrap();
        let err = resolve_bid_report_path(&dir.to_string_lossy(), &outside.to_string_lossy())
            .unwrap_err();
        assert!(
            err.contains("只允许打开项目目录下"),
            "项目目录外文件应被身份校验拒绝: {err}"
        );

        // 项目目录不是目录（是普通文件）时拒绝。
        let file_as_dir = root.path().join("not-a-dir");
        std::fs::write(&file_as_dir, "x").unwrap();
        assert!(
            resolve_bid_report_path(&file_as_dir.to_string_lossy(), &report.to_string_lossy())
                .is_err(),
            "项目目录是文件时应拒绝"
        );

        let _ = std::fs::remove_file(&report);
        assert!(
            resolve_bid_report_path(&dir.to_string_lossy(), &report.to_string_lossy()).is_err(),
            "报告缺失时应拒绝"
        );

        // 报告位置被目录占用（非常规文件）时拒绝。
        std::fs::create_dir_all(&report).unwrap();
        assert!(
            resolve_bid_report_path(&dir.to_string_lossy(), &report.to_string_lossy()).is_err(),
            "报告位置是目录时应拒绝"
        );
    }

    /// R-11（0.1.18 审计）：Windows 大小写不敏感文件系统下，磁盘报告名为
    /// `标书体检报告.MD` 时，`expected` 固定为 `.md` 不应误拒（0.1.17 旧逻辑可开）。
    #[cfg(windows)]
    #[test]
    fn bid_report_path_accepts_uppercase_extension_case_insensitive() {
        let root = TempDir::new("upper-ext");
        let dir = root.path().join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let upper = dir.join("标书体检报告.MD");
        std::fs::write(&upper, "# report").unwrap();
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();
        for report in [dir.join("标书体检报告.md"), upper.clone()] {
            let resolved =
                resolve_bid_report_path(&dir.to_string_lossy(), &report.to_string_lossy()).unwrap();
            assert_eq!(resolved.parent(), Some(canonical_dir.as_path()));
            assert!(
                resolved
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("标书体检报告.md"),
                "大小写变体应解析回同一报告文件"
            );
        }
    }

    /// F-1 核心：项目目录下的默认报告文件若是指向项目外 `.cmd` 的符号链接，
    /// 必须被拒绝（旧实现 canonicalize 后与自身比较，会放行并交给系统 opener）。
    #[test]
    fn bid_report_rejects_symlinked_report_file() {
        let root = TempDir::new("report-link");
        let proj = root.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let report = proj.join(office::bid::audit::DEFAULT_REPORT_FILE);
        let evil_cmd = outside.join("evil.cmd");
        std::fs::write(&evil_cmd, "@echo pwned").unwrap();
        if !symlink_file_or_skip(&report, &evil_cmd, "bid report symlink to outside cmd") {
            return;
        }

        let err = resolve_bid_report_path(&proj.to_string_lossy(), &report.to_string_lossy())
            .unwrap_err();
        assert!(
            err.contains("符号链接") || err.contains("重解析点"),
            "指向项目外 .cmd 的报告链接应被拒绝: {err}"
        );
        assert!(
            !err.contains("只允许打开项目目录下"),
            "应在链接预检阶段拒绝，而不是 canonicalize 比较: {err}"
        );
        // 显式传链接指向的真实目标（项目外 .cmd）也不能作为报告路径打开。
        assert!(
            resolve_bid_report_path(&proj.to_string_lossy(), &evil_cmd.to_string_lossy()).is_err(),
            "项目外 .cmd 不得作为报告路径"
        );
    }

    /// 报告路径本身是符号链接（指向项目外 `.txt` 或指向项目内合法报告）也拒绝：
    /// 报告路径必须是常规文件，不允许经链接间接指向。
    #[test]
    fn bid_report_rejects_symlinked_report_path() {
        let root = TempDir::new("report-path-link");
        let proj = root.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let report = proj.join(office::bid::audit::DEFAULT_REPORT_FILE);
        std::fs::write(&report, "# report").unwrap();

        let evil_txt = outside.join("evil.txt");
        std::fs::write(&evil_txt, "not a report").unwrap();
        let link_outside = proj.join("alias-outside.md");
        if !symlink_file_or_skip(
            &link_outside,
            &evil_txt,
            "bid report path symlink to outside txt",
        ) {
            return;
        }
        let err = resolve_bid_report_path(&proj.to_string_lossy(), &link_outside.to_string_lossy())
            .unwrap_err();
        assert!(
            err.contains("符号链接") || err.contains("重解析点"),
            "指向项目外 .txt 的报告路径链接应被拒绝: {err}"
        );

        let link_inside = proj.join("alias-inside.md");
        if !symlink_file_or_skip(
            &link_inside,
            &report,
            "bid report path symlink to inside report",
        ) {
            return;
        }
        let err = resolve_bid_report_path(&proj.to_string_lossy(), &link_inside.to_string_lossy())
            .unwrap_err();
        assert!(
            err.contains("符号链接") || err.contains("重解析点"),
            "指向项目内报告的符号链接路径同样应被拒绝: {err}"
        );
    }

    /// 项目目录本身是符号链接/junction 时拒绝（即使目录内报告是常规文件）。
    #[test]
    fn bid_report_rejects_linked_project_dir() {
        let root = TempDir::new("project-dir-link");
        let target = root.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        let report = target.join(office::bid::audit::DEFAULT_REPORT_FILE);
        std::fs::write(&report, "# report").unwrap();
        let alias = root.path().join("alias");
        if !symlink_dir_or_skip(&alias, &target, "bid report project dir junction") {
            return;
        }

        // junction/symlink 目录入口一律拒绝。
        let alias_report = alias.join(office::bid::audit::DEFAULT_REPORT_FILE);
        let err =
            resolve_bid_report_path(&alias.to_string_lossy(), &alias_report.to_string_lossy())
                .unwrap_err();
        assert!(
            err.contains("项目目录") && (err.contains("符号链接") || err.contains("重解析点")),
            "项目目录是链接时应拒绝: {err}"
        );
        // 报告路径写成真实目标同样不因项目目录别名被 canonicalize 放行。
        let err = resolve_bid_report_path(&alias.to_string_lossy(), &report.to_string_lossy())
            .unwrap_err();
        assert!(
            err.contains("项目目录") && (err.contains("符号链接") || err.contains("重解析点")),
            "项目目录别名不得被 canonicalize 放行: {err}"
        );
        // 对照：真实项目目录 + 真实报告可通过。
        assert!(
            resolve_bid_report_path(&target.to_string_lossy(), &report.to_string_lossy()).is_ok(),
            "真实项目目录应通过"
        );
    }

    /// 本地绝对路径预检：相对路径、`..`、UNC、`\\?\UNC`、设备命名空间一律拒绝，
    /// 且必须在任何文件系统访问之前拒绝（UNC 不触发 SMB；错误不是 OS 错误文案）。
    #[test]
    fn bid_report_rejects_unc_device_parent_and_relative_paths() {
        let valid_report = if cfg!(windows) {
            r"C:\proj\标书体检报告.md"
        } else {
            "/proj/标书体检报告.md"
        };
        for bad_dir in [
            r"\\server\share",
            r"\\?\UNC\server\share",
            r"\\.\C:\Windows",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1",
            "relative/proj",
            ".",
            "..",
        ] {
            let err = resolve_bid_report_path(bad_dir, valid_report).unwrap_err();
            assert!(
                err.contains("项目目录"),
                "应以项目目录预检错误拒绝 {bad_dir}: {err}"
            );
            assert!(
                !err.contains("无效") && !err.contains("不存在") && !err.contains("不可访问"),
                "应在路径预检阶段拒绝，不得落到文件系统访问: {bad_dir} -> {err}"
            );
        }

        let root = TempDir::new("precheck");
        let proj = root.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let report = proj.join(office::bid::audit::DEFAULT_REPORT_FILE);
        std::fs::write(&report, "# report").unwrap();
        let valid_dir = proj.to_string_lossy().to_string();
        let parent_escape = proj.join("..").join("evil.md");
        #[allow(unused_mut)]
        let mut bad_reports = vec![
            r"\\server\share\evil.md".to_string(),
            r"\\?\UNC\server\share\evil.md".to_string(),
            r"\\.\C:\Windows\win.ini".to_string(),
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\evil.md".to_string(),
            "relative/report.md".to_string(),
            ".".to_string(),
            "..".to_string(),
            parent_escape.to_string_lossy().to_string(),
        ];
        #[cfg(windows)]
        {
            // 盘符相对(C:report.md)与无盘符绝对路径(\report.md)也必须拒绝。
            bad_reports.push(r"C:report.md".to_string());
            bad_reports.push(r"\report.md".to_string());
        }
        for bad_report in bad_reports {
            let err = resolve_bid_report_path(&valid_dir, &bad_report).unwrap_err();
            assert!(
                err.contains("报告路径"),
                "应以报告路径预检错误拒绝 {bad_report}: {err}"
            );
            assert!(
                !err.contains("无效") && !err.contains("不存在") && !err.contains("不可访问"),
                "应在路径预检阶段拒绝，不得落到文件系统访问: {bad_report} -> {err}"
            );
        }
        // 对照：合法路径在同一夹具下通过。
        assert!(
            resolve_bid_report_path(&valid_dir, &report.to_string_lossy()).is_ok(),
            "合法项目目录与报告路径应通过"
        );
    }

    /// R-2：体检/授权/撤销三个入口共用同一项目目录口径：必须是本地绝对路径 +
    /// 已存在目录 + 非符号链接/重解析点。UNC/设备/相对路径在纯路径预检阶段
    /// 拒绝（不触发文件系统解析），三个命令都不得进入体检/落盘。
    #[tokio::test]
    async fn bid_health_commands_reject_untrusted_project_dirs() {
        let mut bad_dirs = vec![
            r"\\server\share".to_string(),
            r"\\?\UNC\server\share".to_string(),
            r"\\.\C:\Windows".to_string(),
            r"\\?\GLOBALROOT\Device\HarddiskVolume1".to_string(),
            "relative/proj".to_string(),
            ".".to_string(),
            "..".to_string(),
        ];
        #[cfg(windows)]
        {
            bad_dirs.push(r"C:proj".to_string());
            bad_dirs.push(r"\proj".to_string());
            bad_dirs.push(r"C:\proj\..\evil".to_string());
        }
        for bad in &bad_dirs {
            let err = validate_bid_project_dir(bad).unwrap_err();
            assert!(
                err.contains("项目目录"),
                "应以项目目录预检错误拒绝 {bad}: {err}"
            );
            assert!(
                !err.contains("不存在") && !err.contains("不可访问") && !err.contains("无效"),
                "应在路径预检阶段拒绝，不得落到文件系统访问: {bad} -> {err}"
            );

            let e1 = bid_health_report(bad.clone())
                .await
                .err()
                .unwrap_or_else(|| panic!("bid_health_report 应拒绝 {bad}"));
            let e2 = bid_health_authorize(
                bad.clone(),
                "M01".to_string(),
                "测试人".to_string(),
                "project".to_string(),
                None,
            )
            .await
            .unwrap_err();
            let e3 = bid_health_revoke_authorization(bad.clone(), "M01".to_string(), None)
                .await
                .unwrap_err();
            for err in [e1, e2, e3] {
                assert!(
                    err.contains("项目目录"),
                    "三个体检入口都应以项目目录错误拒绝 {bad}: {err}"
                );
                assert!(
                    !err.contains("不存在") && !err.contains("不可访问") && !err.contains("无效"),
                    "三个体检入口都应在路径预检阶段拒绝 {bad}: {err}"
                );
            }
        }
    }

    /// R-2：项目目录自身是 junction/符号链接时，report/authorize/revoke 三个入口
    /// 都拒绝；对照的真实目标目录仍是合法绝对路径，可正常进入体检。
    #[tokio::test]
    async fn bid_health_commands_reject_linked_project_dir() {
        let root = TempDir::new("health-dir-link");
        let target = root.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("bid.project.json"), r#"{"title":"测试标书"}"#).unwrap();
        let alias = root.path().join("alias");
        if !symlink_dir_or_skip(&alias, &target, "bid health project dir junction") {
            return;
        }

        let alias_str = alias.to_string_lossy().to_string();
        let err = validate_bid_project_dir(&alias_str).unwrap_err();
        assert!(
            err.contains("项目目录") && (err.contains("符号链接") || err.contains("重解析点")),
            "helper 应拒绝链接项目目录: {err}"
        );
        let e1 = bid_health_report(alias_str.clone())
            .await
            .err()
            .unwrap_or_else(|| panic!("bid_health_report 应拒绝链接项目目录"));
        let e2 = bid_health_authorize(
            alias_str.clone(),
            "M01".to_string(),
            "测试人".to_string(),
            "project".to_string(),
            None,
        )
        .await
        .unwrap_err();
        let e3 = bid_health_revoke_authorization(alias_str.clone(), "M01".to_string(), None)
            .await
            .unwrap_err();
        for err in [e1, e2, e3] {
            assert!(
                err.contains("项目目录") && (err.contains("符号链接") || err.contains("重解析点")),
                "链接项目目录应被拒绝: {err}"
            );
        }

        // 对照：真实目标目录必须仍可通过体检（不影响正常绝对路径）。
        let target_str = target.to_string_lossy().to_string();
        let res = bid_health_report(target_str)
            .await
            .expect("真实项目目录应通过体检");
        assert!(
            PathBuf::from(&res.report_path).is_file(),
            "体检报告应落盘到真实项目目录"
        );
    }

    /// R-2：项目目录是普通文件或不存在时明确拒绝，不把错误留给体检/写盘内部。
    #[tokio::test]
    async fn bid_health_commands_require_existing_directory() {
        let root = TempDir::new("health-dir-shape");
        let file = root.path().join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        let file_str = file.to_string_lossy().to_string();
        let err = validate_bid_project_dir(&file_str).unwrap_err();
        assert!(
            err.contains("项目目录") && err.contains("不是目录"),
            "普通文件应被拒绝: {err}"
        );
        let err = bid_health_report(file_str)
            .await
            .err()
            .unwrap_or_else(|| panic!("bid_health_report 应拒绝普通文件项目目录"));
        assert!(
            err.contains("项目目录") && err.contains("不是目录"),
            "report 应拒绝普通文件: {err}"
        );

        let missing = root.path().join("missing");
        let missing_str = missing.to_string_lossy().to_string();
        let err = validate_bid_project_dir(&missing_str).unwrap_err();
        assert!(
            err.contains("项目目录") && err.contains("不存在"),
            "缺失目录应被明确拒绝: {err}"
        );
        let err = bid_health_authorize(
            missing_str,
            "M01".to_string(),
            "测试人".to_string(),
            "project".to_string(),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("项目目录") && err.contains("不存在"),
            "authorize 应拒绝缺失目录: {err}"
        );
    }

    /// R-2：合法本地绝对路径的项目目录不被误伤；三个入口都能通过目录校验，
    /// report 落盘成功，authorize/revoke 进入磁盘状态复核。
    #[tokio::test]
    async fn bid_health_commands_accept_valid_absolute_project_dir() {
        let root = TempDir::new("health-valid");
        let proj = root.path().join("proj");
        std::fs::create_dir_all(proj.join("chapters")).unwrap();
        std::fs::write(
            proj.join("bid.project.json"),
            r#"{"title":"测试标书","project_id":"P-test"}"#,
        )
        .unwrap();
        std::fs::write(
            proj.join("chapters").join("01-概述.md"),
            "# 测试标书\n\n## 工程概况\n\n正文。\n",
        )
        .unwrap();
        let dir = proj.to_string_lossy().to_string();
        assert_eq!(validate_bid_project_dir(&dir).unwrap(), proj);

        let res = bid_health_report(dir.clone())
            .await
            .expect("合法绝对路径应通过体检");
        let report_path = proj.join(office::bid::audit::DEFAULT_REPORT_FILE);
        assert_eq!(PathBuf::from(&res.report_path), report_path);
        assert!(
            std::fs::read_to_string(&report_path).is_ok_and(|s| !s.is_empty()),
            "体检报告应落盘且非空"
        );

        let err = bid_health_authorize(
            dir.clone(),
            "M-not-exist".to_string(),
            "测试人".to_string(),
            "project".to_string(),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("本次体检未发现资料"),
            "合法目录应进入授权复核（而不是被目录校验拦截）: {err}"
        );

        let err = bid_health_revoke_authorization(dir, "M-not-exist".to_string(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("本次体检未发现资料"),
            "合法目录应进入撤销复核（而不是被目录校验拦截）: {err}"
        );
    }

    /// `open_bid_report` 入口可接受路径（端到端校验段）：合法项目目录 + 默认报告
    /// 文件应通过命令所用的解析函数并得到 canonical 报告路径；系统 opener 调用
    /// 不在单测中执行（避免真的打开外部应用）。
    #[test]
    fn open_bid_report_accepts_valid_project_report_path_without_opening() {
        let root = TempDir::new("open-e2e");
        let proj = root.path().join("项目目录");
        std::fs::create_dir_all(&proj).unwrap();
        let report = proj.join(office::bid::audit::DEFAULT_REPORT_FILE);
        std::fs::write(&report, "# 标书体检报告\n").unwrap();

        // 与 open_bid_report 收到的两个 String 参数同形；命令第一步即调用本函数。
        let project_dir = proj.to_string_lossy().to_string();
        let report_path = report.to_string_lossy().to_string();
        let resolved = resolve_bid_report_path(&project_dir, &report_path)
            .expect("合法项目报告路径应被 open_bid_report 接受");
        assert_eq!(resolved, std::fs::canonicalize(&report).unwrap());
        assert_eq!(
            resolved.file_name().and_then(|n| n.to_str()),
            Some(office::bid::audit::DEFAULT_REPORT_FILE)
        );
        assert!(resolved.is_absolute() && resolved.is_file());
    }
}
