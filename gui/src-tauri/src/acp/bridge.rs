//! ACP 会话桥:在 [`AgentTransport`] 之上实现 initialize / session/new /
//! session/prompt / session/cancel / session/load 与流式 `session/update`
//! 转发、权限审批回路、请求级超时(k3 M2 审计衔接缺口:超时不依赖传输层)。
//!
//! 事件模型:`BridgeEvent` 走 broadcast(展示流,多订阅者);
//! 协议入站行走 M2 定稿的可靠 mpsc(桥是唯一消费者,不丢帧)。
//!
//! 审计定稿(k3 M3):
//! - 权限回路的 optionId / sessionId 均做校验,未知会话的帧不入库不透传;
//! - 断连时对挂起权限回 `cancelled` 应答后再清理;
//! - initialize 校验 `result.protocolVersion`,不匹配即失败;
//! - 路由循环内不 await 写队列(防御性拒绝走 best-effort 后台任务);
//! - 权限请求无限等待显式应答或生命周期清理;等待期间暂停对应会话的
//!   prompt 运行预算,不自动允许、拒绝或取消;
//! - 注意任务运行预算(T5a)≠ 取消:预算到期只发一次
//!   [`BridgeEvent::PromptBudgetExceeded`] 提醒,绝不终止任务、不再产生
//!   `timeout/disconnected`;agent 侧仍在跑,真正中断需配合
//!   `session/cancel`(M4 编排)。
//! - 断连契约(T5a):唯一断连错误字符串为 `error: disconnected`,由
//!   `Ok(Err((-1, _)))`(on_exit/agent 已断开)与 oneshot 通道关闭映射而来;
//!   其他 RPC 错误保持 `error: {code} {message}`。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::acp::jsonrpc::{self, ACP_PROTOCOL_VERSION, ERR_METHOD_NOT_FOUND, Incoming};
use crate::transport::{AgentTransport, ExitInfo, TransportError};

/// 单个 RPC 的默认超时。session/prompt 的回合可能跑很久,单独放宽。
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
/// 任务运行预算默认值(30 分钟;T5a:仅为**提醒阈值**,不再终止任务)。
const PROMPT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// 展示流(桥 → 前端转发任务)的 broadcast 容量。256 在长回合密集
/// session/update 下易被追平 → Lagged 丢帧,最坏丢 TurnCompleted 使
/// 前端 busy 永久卡住(见 useAgent.ts 头部注释)。提到 1024 降低触发
/// 概率;残余丢帧仍由 QueueLagged 告警兜底。
const EVENT_CAPACITY: usize = 1024;

/// 桥事件(转发给前端 / 测试断言)。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BridgeEvent {
    /// agent 的流式更新(session/update 的 update 字段原样透传,
    /// 前端按 update.sessionUpdate 分类渲染:M4)。
    SessionUpdate {
        session_id: String,
        update: serde_json::Value,
    },
    /// 权限审批请求。前端弹窗后经 `resolve_permission` / `cancel_permission`
    /// 回填。
    PermissionRequest {
        request_id: u64,
        session_id: String,
        /// 桥实例代次:重连/重启后旧实例的迟到事件据此丢弃(体检 P1-1)。
        generation: u64,
        /// 规范中的工具调用摘要(原样透传,供展示)。
        tool_call: serde_json::Value,
        options: serde_json::Value,
    },
    /// A pending permission request became void: the bridge dropped its pending
    /// table (bridge restart / agent exit), the turn that asked for it has
    /// ended, the session was removed, or explicit cancellation succeeded.
    /// Permission waiting itself never emits a timeout event.
    ///
    /// `request_id` scope of validity (wire format retained):
    /// - `Some(id)`: only that entry is void; the frontend must NOT clear `busy`.
    /// - `None` (bridge_restart / turn_ended / session_removed / cancelled): the whole
    ///   session's pending set is gone; no id is re-sent because once the
    ///   connection or the turn is gone the kernel side id is dead too (see
    ///   the pending-interaction semantics in the kernel). The frontend clears
    ///   the session's queue.
    PermissionCancelled {
        session_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
        /// 桥实例代次(同 [`BridgeEvent::PermissionRequest`])。
        generation: u64,
        reason: String,
    },
    /// agent 传输断开(崩溃/被杀)。恢复编排:`reconnect`。
    Disconnected {
        code: Option<i32>,
        success: bool,
    },
    /// 一个回合结束(session/prompt 的应答)。
    TurnCompleted {
        session_id: String,
        stop_reason: String,
    },
    /// 任务运行预算到期提醒(T5a):**不终止任务**,仅提醒一次;
    /// 桥继续等待真实 `session/prompt` 应答,回合最终以 `TurnCompleted` 收尾。
    /// `budget_secs` 为本回合启动时采用的预算(秒)。
    PromptBudgetExceeded {
        session_id: String,
        budget_secs: u64,
    },
    /// 回合用量(session/prompt 应答的 `_meta` 原样透传:usage 为全回合
    /// token/成本汇总,modelUsage 键为实际使用的模型 id)。仅成功应答
    /// 携带。原样透传而非镜像成强类型:内核字段演进不破坏 GUI,前端
    /// 按 feature-detect 宽松解析(双 casing 兼容)。
    TurnUsage {
        session_id: String,
        meta: serde_json::Value,
    },
    /// 会话模型状态(session/new / session/load 应答 models 字段与
    /// set_model/model_changed 回显)。state 为内核 SessionModelState
    /// 原样透传:{ currentModelId, availableModels:[{modelId,name}] }。
    ModelState {
        session_id: String,
        state: serde_json::Value,
    },
    /// 会话恢复结果(重 spawn 后)。
    SessionRestored {
        session_id: String,
    },
    SessionRestoreFailed {
        session_id: String,
        error: String,
    },
    /// 展示流拥堵告警:桥 → 前端的转发任务订阅滞后超过 [`EVENT_CAPACITY`]
    /// 而丢帧(`RecvError::Lagged`)。由转发任务回灌进 broadcast 再透传给
    /// 前端;前端据此提示「任务状态可能不同步」,不做自动探活(ACP 无
    /// status RPC,方案审计裁决)。无 session_id:拥堵是桥级现象。
    QueueLagged {
        dropped: u64,
    },
    /// 回合中运行态用量(每次 model call 结束一帧,内核 prompt ledger
    /// 快照投影)。覆盖式语义:前端直接替换展示值,绝不累加;回合末权威
    /// `turn_usage` 到达后由前端清场。仅在线面板消费,不落盘不回放。
    UsageUpdate {
        session_id: String,
        input_tokens: u64,
        output_tokens: u64,
        model_calls: u64,
        num_turns: u64,
    },
}

/// `session/prompt` 图片块载荷(前端 composer 附件)。字段名走 camelCase,
/// 与 ACP `ImageContent` 线上格式一致(`mimeType`);`data` 为去前缀的 base64。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagePayload {
    /// base64 编码(无 `data:<mime>;base64,` 前缀)。
    pub data: String,
    /// MIME 类型(image/png | image/jpeg | image/webp | image/gif)。
    pub mime_type: String,
}

#[derive(Debug, Clone)]
struct SessionRecord {
    id: String,
    cwd: PathBuf,
    /// 绑定的办公任务工作区名(session/new|load 透传的 `office_task`)。
    /// 留档用于 prompt 时前置产物登记硬指令(见 `decorate_prompt`)。
    office_task: Option<String>,
}

/// 在途权限请求的登记项。
#[derive(Debug, Clone)]
struct PermissionEntry {
    session_id: String,
    /// agent 给出的全部合法选项 id,回填时校验。
    option_ids: Vec<String>,
    /// 已向内核发出应答、等待发送结果。期间条目仍留在账本里、预算保持暂停:
    /// 重复点击报"正在提交";发送失败回到可重试状态(体检 P1-1)。
    responding: bool,
}

/// 审批和 prompt 预算的唯一账本。通知只唤醒等待者,不承载计时状态。
#[derive(Default)]
struct PermissionLedger {
    permissions: HashMap<u64, PermissionEntry>,
    prompts: HashMap<u64, PromptBudget>,
}

struct PromptBudget {
    session_id: String,
    remaining: Duration,
    running_since: Option<Instant>,
    changed: watch::Sender<()>,
    /// 是否已发过预算到期提醒(T5a:确保只提醒一次)。
    exceeded: bool,
    /// 本回合启动时采用的预算(秒,原值快照;PromptBudgetExceeded 事件透传)。
    budget_secs: u64,
}

impl PermissionLedger {
    fn has_permission(&self, session_id: &str) -> bool {
        self.permissions
            .values()
            .any(|entry| entry.session_id == session_id)
    }

    fn pause(&mut self, session_id: &str, now: Instant) -> Vec<watch::Sender<()>> {
        self.prompts
            .values_mut()
            .filter(|budget| budget.session_id == session_id)
            .filter_map(|budget| {
                let start = budget.running_since.take()?;
                budget.remaining = budget.remaining.saturating_sub(now.duration_since(start));
                Some(budget.changed.clone())
            })
            .collect()
    }

    fn resume(&mut self, session_id: &str, now: Instant) -> Vec<watch::Sender<()>> {
        if self.has_permission(session_id) {
            return Vec::new();
        }
        self.prompts
            .values_mut()
            .filter(|budget| budget.session_id == session_id && budget.running_since.is_none())
            .map(|budget| {
                budget.running_since = Some(now);
                budget.changed.clone()
            })
            .collect()
    }

    fn take_permissions(&mut self, session_id: &str) -> Vec<(u64, PermissionEntry)> {
        let ids: Vec<_> = self
            .permissions
            .iter()
            .filter(|(_, entry)| entry.session_id == session_id)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| self.permissions.remove(&id).map(|entry| (id, entry)))
            .collect()
    }

    fn take_prompts(&mut self, session_id: &str) -> Vec<u64> {
        let ids: Vec<_> = self
            .prompts
            .iter()
            .filter(|(_, budget)| budget.session_id == session_id)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.prompts.remove(id);
        }
        ids
    }
}

/// 必须在释放账本锁后调用,发送与 await 均不进入账本临界区。
fn wake_prompts(notifications: Vec<watch::Sender<()>>) {
    for changed in notifications {
        changed.send_replace(());
    }
}

/// 在途 RPC 应答回传通道。
type PendingTx = oneshot::Sender<Result<serde_json::Value, (i64, String)>>;

/// 桥实例代次计数器:每次 attach 分配一个新值,前端据此丢弃旧实例的迟到事件。
static BRIDGE_GENERATION_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct AcpBridge {
    transport: Arc<dyn AgentTransport>,
    next_id: AtomicU64,
    initialized: AtomicBool,
    /// 本实例代次(单调递增;重连 = 新实例 = 新代次)。
    generation: u64,
    /// 我方在途请求:id → 应答回传。
    pending: Arc<Mutex<HashMap<u64, PendingTx>>>,
    /// 审批和 prompt 预算共锁;普通 RPC 表与此锁不嵌套。
    permission_ledger: Mutex<PermissionLedger>,
    event_tx: broadcast::Sender<BridgeEvent>,
    sessions: Mutex<Vec<SessionRecord>>,
    /// 每会话最近一次模型状态(内核应答原样缓存;查询走 model_state)。
    model_states: Mutex<HashMap<String, serde_json::Value>>,
    /// 任务运行预算(提醒阈值,秒)。T5a:原子读改写,`set_prompt_timeout_secs`
    /// 只影响**之后启动**的回合(正在跑的回合沿用创建时快照)。
    prompt_timeout_secs: AtomicU64,
    /// 内核停止门:agent_stop 置位后拒绝新回合,直到停止流程放弃/桥被替换。
    /// 与 `permission_ledger` 的加锁顺序共同消除"检查无在途 → 新 prompt 插入"
    /// 的竞态(体检 P0-2)。
    stopping: AtomicBool,
}

/// 把办公任务绑定合入 params 的官方扩展通道 `_meta`(契约:`_meta.office_task`,
/// snake_case)。未绑定 → params 原样返回(不落键,与旧版逐字一致);已有
/// `_meta` 对象时**合入**而非覆盖(保留其它 `_meta` 键)。
/// 不放顶层:ACP 的 NewSessionRequest/LoadSessionRequest 为 camelCase +
/// `#[non_exhaustive]` 且无 `deny_unknown_fields`(agent-client-protocol-schema
/// 0.11.4 `agent.rs:905` / `:1078`),顶层未知键会被内核静默丢弃。
/// 取权限请求的合法选项 id 列表,供 [`AcpBridge::resolve_permission`] 校验。
///
/// 键必须是 ACP 线上格式的 `optionId`(agent-client-protocol-schema 0.11.4
/// `client.rs:584` 的 `PermissionOption` 为 `rename_all="camelCase"`,字段
/// `option_id`)。写成 `id` 会让本列表恒空,于是每次「允许」都被判为非法选项
/// ——错误只以中文提示一闪,界面上看像按钮失灵。
fn option_ids_of(params: &serde_json::Value) -> Vec<String> {
    params
        .get("options")
        .and_then(|o| o.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|o| o.get("optionId").and_then(|i| i.as_str()))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// 构造并发送一条权限结果应答(`result.outcome.{outcome,optionId}`)。
/// 通用于显式选择与生命周期清理,调用前必须先释放账本锁。
fn send_permission_outcome_on(
    transport: &dyn AgentTransport,
    request_id: u64,
    session_id: &str,
    outcome: &str,
    option_id: Option<&str>,
) -> Result<(), String> {
    let mut outcome_value = serde_json::json!({ "outcome": outcome });
    if let Some(oid) = option_id {
        outcome_value["optionId"] = serde_json::Value::String(oid.to_string());
    }
    let resp =
        jsonrpc::success_response(request_id, serde_json::json!({ "outcome": outcome_value }));
    transport
        .send(resp.to_string())
        .map_err(|e| format!("发送权限应答失败: {e}"))?;
    tracing::info!(request_id, %session_id, %outcome, ?option_id, "权限已回填");
    Ok(())
}

/// 解析 `_x.ai/usage_update` 扩展通知 params。线上键为 camelCase
/// (内核 emit_usage_update 投影),桥层转 snake_case 强类型元组供
/// [`BridgeEvent::UsageUpdate`] 使用;任一键缺失/类型不符 → `None`
/// (畸形帧不进前端,记日志丢弃)。
fn parse_usage_update(params: &serde_json::Value) -> Option<(String, u64, u64, u64, u64)> {
    let session_id = params.get("sessionId")?.as_str()?.to_string();
    let input_tokens = params.get("inputTokens")?.as_u64()?;
    let output_tokens = params.get("outputTokens")?.as_u64()?;
    let model_calls = params.get("modelCalls")?.as_u64()?;
    let num_turns = params.get("numTurns")?.as_u64()?;
    Some((
        session_id,
        input_tokens,
        output_tokens,
        model_calls,
        num_turns,
    ))
}

fn with_office_task_meta(
    mut params: serde_json::Value,
    office_task: Option<&str>,
) -> serde_json::Value {
    let Some(task) = office_task else {
        return params;
    };
    if task.trim().is_empty() {
        return params;
    }
    let Some(root) = params.as_object_mut() else {
        return params;
    };
    let meta = root.entry("_meta").or_insert_with(|| serde_json::json!({}));
    if !meta.is_object() {
        // 畸形 _meta(非对象):重建为空对象,避免静默丢绑定
        *meta = serde_json::json!({});
    }
    if let Some(meta_obj) = meta.as_object_mut() {
        meta_obj.insert(
            "office_task".to_string(),
            serde_json::Value::String(task.to_string()),
        );
    }
    params
}

/// `initialize` 请求参数(握手 + 客户端能力 + 扩展 `_meta`)。
///
/// `_meta.bufferingSettings`:内核仅在客户端 initialize 传入此项时才启用
/// chunk 合并——`acp_agent.rs` 读 `arguments.meta.bufferingSettings`(缺省即
/// "Buffering disabled: always send immediately")。wire 键名**必须 `_meta`**:
/// 第三方 schema crate 全局 `#[serde(rename = "_meta")]`,顶层未知字段会被
/// 静默丢弃(`session/new` 的 office_task 探针已实证此坑)。字段 camelCase
/// `maxItems`/`maxBytes`/`maxDurationMs`——对应
/// `update_chunk_merge::BufferingSettings`(`#[serde(rename_all = "camelCase")]`,
/// 默认 100/2048/10)。显式传值 = 与内核默认一致,激活合并同时固定行为。
/// 与 `clientCapabilities` 平级;未声明 fs / terminal 能力:agent 的文件
/// 操作走其自有工具(GUI 不经 ACP 提供客户端文件访问,缩小攻击面,方案 v2 §D4)。
fn initialize_params() -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "clientCapabilities": {
            // 未声明 fs / terminal 能力(见上)
        },
        "_meta": {
            "bufferingSettings": {
                "maxItems": 100,
                "maxBytes": 2048,
                "maxDurationMs": 10
            }
        }
    })
}

impl AcpBridge {
    /// 挂到传输层:取走行接收端(唯一消费者)并启动路由循环。
    /// 返回的桥同时是事件源(`subscribe`)。
    ///
    /// 使用默认任务运行预算(30 分钟)。测试与既有调用保持此语义;
    /// 生产路径经 [`AcpBridge::attach_with_timeout`] 传入用户配置的预算。
    pub fn attach(transport: Arc<dyn AgentTransport>) -> Result<Arc<Self>, TransportError> {
        Self::attach_with_timeout(transport, PROMPT_TIMEOUT)
    }

    /// 挂到传输层并指定任务运行预算(提醒阈值,秒)。
    /// 见 [`AcpBridge::attach`];预算仅对**之后启动**的回合生效。
    pub fn attach_with_timeout(
        transport: Arc<dyn AgentTransport>,
        prompt_timeout: Duration,
    ) -> Result<Arc<Self>, TransportError> {
        let line_rx = transport.take_line_receiver()?;
        let (event_tx, _) = broadcast::channel(EVENT_CAPACITY);
        let bridge = Arc::new(Self {
            transport,
            next_id: AtomicU64::new(1),
            initialized: AtomicBool::new(false),
            generation: BRIDGE_GENERATION_SEQ.fetch_add(1, Ordering::Relaxed),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_ledger: Mutex::new(PermissionLedger::default()),
            event_tx,
            sessions: Mutex::new(Vec::new()),
            model_states: Mutex::new(HashMap::new()),
            prompt_timeout_secs: AtomicU64::new(prompt_timeout.as_secs()),
            stopping: AtomicBool::new(false),
        });

        let router = Arc::clone(&bridge);
        tokio::spawn(async move {
            router.route_loop(line_rx).await;
        });

        // 退出监控:agent 断开 → 通知订阅方 + 清理在途请求。
        let watcher = Arc::clone(&bridge);
        tokio::spawn(async move {
            let mut rx = watcher.transport.subscribe_exit();
            let info = loop {
                match rx.recv().await {
                    Ok(info) => break info,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            };
            watcher.on_exit(info);
        });

        Ok(bridge)
    }

    /// 当前任务运行预算(秒)。原子读,供调试/测试。
    pub fn prompt_timeout_secs(&self) -> u64 {
        self.prompt_timeout_secs.load(Ordering::Relaxed)
    }

    /// 进入停止流程:此后新回合一律拒绝,直到调用方放弃或桥被替换。
    /// 与 [`AcpBridge::in_flight_prompts`] 配合构成 agent_stop 的硬门禁。
    pub fn begin_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// 停止流程放弃(仍有在途回合,未真正停止):恢复接受新回合。
    pub fn cancel_stop(&self) {
        self.stopping.store(false, Ordering::SeqCst);
    }

    /// 在途回合数(已登记、尚未收到 `session/prompt` 应答)。
    pub fn in_flight_prompts(&self) -> usize {
        self.permission_ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .prompts
            .len()
    }

    /// 更新任务运行预算(秒)。只影响**之后启动**的回合;
    /// 正在运行的回合沿用创建时快照(见 [`AcpBridge::prompt`])。
    pub fn set_prompt_timeout_secs(&self, secs: u64) {
        self.prompt_timeout_secs.store(secs, Ordering::Relaxed);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BridgeEvent> {
        self.event_tx.subscribe()
    }

    pub fn is_running(&self) -> bool {
        self.transport.is_running()
    }

    /// 注册时记录的会话(M3 恢复编排用)。
    /// 三元组含绑定的 office_task(reconnect 时原样带回 session/load)。
    pub fn sessions(&self) -> Vec<(String, PathBuf, Option<String>)> {
        self.sessions
            .lock()
            .map(|s| {
                s.iter()
                    .map(|r| (r.id.clone(), r.cwd.clone(), r.office_task.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn session_known(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .map(|s| s.iter().any(|r| r.id == session_id))
            .unwrap_or(false)
    }

    /// 遗忘单个会话(未知/已删 → false):移除登记、模型缓存与待批权限,出锁后 best-effort 回 cancelled。
    pub fn forget_session(&self, session_id: &str) -> bool {
        let dropped = {
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !sessions.iter().any(|r| r.id == session_id) {
                None
            } else {
                sessions.retain(|r| r.id != session_id);
                let _ = self
                    .model_states
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(session_id);
                let mut ledger = self
                    .permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let permissions = ledger.take_permissions(session_id);
                let prompts = ledger.take_prompts(session_id);
                Some((permissions, prompts))
            }
        };
        let Some((permissions, prompts)) = dropped else {
            return false;
        };
        self.remove_pending_prompts(prompts);
        self.finish_permissions(permissions, "session_removed", true);
        true
    }

    /// known 检查与发射同处一把 sessions 锁:forget 之后迟到的事件不再上屏。
    fn send_event_if_known(&self, session_id: &str, event: BridgeEvent) -> bool {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !sessions.iter().any(|r| r.id == session_id) {
            return false;
        }
        let _ = self.event_tx.send(event);
        true
    }

    /// 协议级断连收尾。顺序即契约:先收尾在途 RPC,再对挂起权限回
    /// `cancelled`,最后广播 Disconnected(k3 M3 审计 §2,防前端双结局)。
    /// 全同步(收尾只做 best-effort 发送),监控任务直接调用。
    fn on_exit(&self, info: ExitInfo) {
        // 1) 在途 RPC 全部按错误收尾
        let pending: Vec<_> = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain()
            .collect();
        let permissions = {
            let mut ledger = self
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ledger.prompts.clear();
            ledger.permissions.drain().collect()
        };
        for (_, tx) in pending {
            let _ = tx.send(Err((-1, "agent 已断开".into())));
        }
        // 2) 出锁后回 cancelled(best-effort),整会话队列失效。
        self.finish_permissions(permissions, "bridge_restart", true);
        // 3) 最后广播断连
        let _ = self.event_tx.send(BridgeEvent::Disconnected {
            code: info.code,
            success: info.success,
        });
    }

    /// 路由循环:入站行 → 应答关联 / 事件 / 防御性拒绝。
    /// 循环内 **绝不 await 写队列**(k3 M3 审计 §1:写队列满会冻结全部
    /// 入站分发)——需要写时走 `send_best_effort`。
    async fn route_loop(&self, mut line_rx: mpsc::Receiver<String>) {
        while let Some(line) = line_rx.recv().await {
            let Some(incoming) = jsonrpc::parse_incoming(&line) else {
                tracing::warn!(line = %line, "无法解析的入站行,忽略");
                continue;
            };
            match incoming {
                Incoming::Response { id, result } => {
                    let tx = self
                        .pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&id);
                    match tx {
                        Some(tx) => {
                            let _ = tx.send(result);
                        }
                        None => tracing::debug!(id, "收到无主应答(对端超时后晚到),忽略"),
                    }
                }
                Incoming::Notification { method, params } if method == "session/update" => {
                    let session_id = params
                        .get("sessionId")
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string();
                    // 未知会话的更新不入前端(防串话,k3 M3 审计 §3)。
                    // 注:session/load 的历史重放发生在登记前,同样被丢弃——
                    // 恢复场景前端以 SessionRestored 为准重拉状态。
                    let update = params
                        .get("update")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    if !self.send_event_if_known(
                        &session_id,
                        BridgeEvent::SessionUpdate {
                            session_id: session_id.clone(),
                            update,
                        },
                    ) {
                        tracing::warn!(%session_id, "未知会话的 update,丢弃");
                    }
                }
                Incoming::Notification { method, params }
                    if method == "x.ai/session_notification" =>
                {
                    // 模型切换回显(update.model_changed):同步缓存并广播,
                    // 前端状态栏随其他客户端/内核内部的切换刷新。
                    let session_id = params
                        .get("sessionId")
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    let update = params.get("update");
                    let is_model_changed = update
                        .and_then(|u| u.get("sessionUpdate"))
                        .and_then(|t| t.as_str())
                        == Some("model_changed");
                    if is_model_changed {
                        if let Some(mid) = update
                            .and_then(|u| u.get("model_id"))
                            .and_then(|m| m.as_str())
                        {
                            // 回显通知不携带档位变更的权威值(发起方自身被内核门控),
                            // 档位由本端 set_model 就地 patch,故此处 effort 传 None。
                            if self
                                .patch_current_model_if_known(session_id, mid, None)
                                .is_none()
                            {
                                tracing::warn!(%session_id, "已移除会话的模型回显,忽略");
                            }
                        }
                    }
                }
                Incoming::Notification { method, params } if method == "_x.ai/usage_update" => {
                    // 回合中运行态用量:纯转发(瞬态帧,不入库不回放)。
                    // 未知会话直接丢,与 session/update 同语义(防串话)。
                    if let Some((session_id, input_tokens, output_tokens, model_calls, num_turns)) =
                        parse_usage_update(&params)
                    {
                        let known = self.send_event_if_known(
                            &session_id,
                            BridgeEvent::UsageUpdate {
                                session_id: session_id.clone(),
                                input_tokens,
                                output_tokens,
                                model_calls,
                                num_turns,
                            },
                        );
                        if !known {
                            tracing::debug!(%session_id, "未知会话的 usage_update,丢弃");
                        }
                    } else {
                        tracing::debug!(?params, "畸形的 x.ai/usage_update,丢弃");
                    }
                }
                Incoming::Request { id, method, params } => {
                    self.handle_agent_request(id, method, params);
                }
                Incoming::Notification { method, params } => {
                    tracing::debug!(method, ?params, "未处理的 agent 通知,忽略");
                }
            }
        }
        // line_rx 关闭:transport 被弃(M2 kill_on_drop 语义),无需动作。
    }

    /// agent 请求:权限审批走事件回路;fs/terminal 未在 initialize 声明,
    /// 规范上不应出现,出现则防御性拒绝(best-effort,不阻塞路由)。
    fn handle_agent_request(&self, id: u64, method: String, params: serde_json::Value) {
        if method == "session/request_permission" {
            let session_id = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let option_ids = option_ids_of(&params);
            // known 检查、在途登记与发射同处一锁:删除后不得再弹过期审批。
            let accepted = {
                let sessions = self
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !sessions.iter().any(|r| r.id == session_id) {
                    false
                } else {
                    let notifications = {
                        let mut ledger = self
                            .permission_ledger
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        ledger.permissions.insert(
                            id,
                            PermissionEntry {
                                session_id: session_id.clone(),
                                option_ids,
                                responding: false,
                            },
                        );
                        // 首条审批同步结算;重叠审批的 running_since 已为 None。
                        ledger.pause(&session_id, Instant::now())
                    };
                    wake_prompts(notifications);
                    let _ = self.event_tx.send(BridgeEvent::PermissionRequest {
                        request_id: id,
                        session_id: session_id.clone(),
                        generation: self.generation,
                        tool_call: params
                            .get("toolCall")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                        options: params
                            .get("options")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                    });
                    true
                }
            };
            if !accepted {
                tracing::warn!(%session_id, "未知会话的权限请求,拒绝");
                self.send_best_effort(jsonrpc::error_response(id, -32602, "未知会话"));
                return;
            }
            return;
        }
        tracing::warn!(method = %method, "agent 请求了未声明的能力,拒绝");
        self.send_best_effort(jsonrpc::error_response(
            id,
            ERR_METHOD_NOT_FOUND,
            &format!("未支持的方法: {method}"),
        ));
    }

    /// 后台尽力发送:路由循环与断连收尾专用(写队列满仅记日志)。
    fn send_best_effort(&self, msg: serde_json::Value) {
        let transport = Arc::clone(&self.transport);
        tokio::spawn(async move {
            if let Err(e) = transport.send(msg.to_string()) {
                tracing::warn!("best-effort 发送失败(忽略): {e}");
            }
        });
    }

    /// 前端回填权限选择。optionId 必须是 agent 给出的合法选项,否则 Err
    /// 且条目保留(可重试)。发送期间条目进入 `responding`(重复响应报错);
    /// 只有应答真的发出去才移除条目并恢复预算——发送失败时条目与暂停状态
    /// 都必须保留,否则用户重试会得到"不存在或已响应"(体检 P1-1)。
    pub fn resolve_permission(&self, request_id: u64, option_id: &str) -> Result<(), String> {
        let session_id = {
            let mut ledger = self
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = ledger.permissions.get_mut(&request_id) else {
                return Err(format!("权限请求 {request_id} 不存在或已响应"));
            };
            if entry.responding {
                return Err(format!("权限请求 {request_id} 正在提交，请稍候"));
            }
            if !entry.option_ids.iter().any(|o| o == option_id) {
                return Err(format!(
                    "非法选项 {option_id},合法选项:{:?}",
                    entry.option_ids
                ));
            }
            entry.responding = true;
            entry.session_id.clone()
        };

        match self.send_permission_outcome(request_id, &session_id, "selected", Some(option_id)) {
            Ok(()) => {
                self.finish_responding_permission(request_id, &session_id);
                Ok(())
            }
            Err(e) => {
                // 发送失败:回到可应答状态,预算继续暂停(条目仍在账本里)。
                if let Some(entry) = self
                    .permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .permissions
                    .get_mut(&request_id)
                {
                    entry.responding = false;
                }
                Err(format!("权限应答发送失败,可重试: {e}"))
            }
        }
    }

    /// 应答成功后的收尾:移除条目 → 恢复该会话预算。两步同处一锁,避免
    /// "条目已移除、预算仍暂停"的中间态被并发响应观察到。
    fn finish_responding_permission(&self, request_id: u64, session_id: &str) {
        let notifications = {
            let mut ledger = self
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ledger.permissions.remove(&request_id);
            ledger.resume(session_id, Instant::now())
        };
        wake_prompts(notifications);
    }

    /// 用户取消权限对话框(前端关弹窗场景,k3 M3 审计 §3-P2)。
    /// 与 [`AcpBridge::resolve_permission`] 同样的 responding/失败回滚语义。
    pub fn cancel_permission(&self, request_id: u64) -> Result<(), String> {
        let session_id = {
            let mut ledger = self
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = ledger.permissions.get_mut(&request_id) else {
                return Err(format!("权限请求 {request_id} 不存在或已响应"));
            };
            if entry.responding {
                return Err(format!("权限请求 {request_id} 正在提交，请稍候"));
            }
            entry.responding = true;
            entry.session_id.clone()
        };

        match self.send_permission_outcome(request_id, &session_id, "cancelled", None) {
            Ok(()) => {
                self.finish_responding_permission(request_id, &session_id);
                Ok(())
            }
            Err(e) => {
                if let Some(entry) = self
                    .permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .permissions
                    .get_mut(&request_id)
                {
                    entry.responding = false;
                }
                Err(format!("权限取消应答发送失败,可重试: {e}"))
            }
        }
    }

    /// 桥内在回合结束时清理,外部转发器的重复调用仍为幂等。
    /// 内核已结束回合,不再向它发送权限应答;返回被移除的审批数。
    pub fn expire_permissions_for_session(&self, session_id: &str, reason: &str) -> usize {
        let (permissions, notifications) = {
            let mut ledger = self
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let permissions = ledger.take_permissions(session_id);
            let notifications = ledger.resume(session_id, Instant::now());
            (permissions, notifications)
        };
        wake_prompts(notifications);
        let count = permissions.len();
        self.finish_permissions(permissions, reason, false);
        count
    }

    fn remove_pending_prompts(&self, ids: Vec<u64>) {
        let removed: Vec<_> = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ids.into_iter()
                .filter_map(|id| pending.remove(&id))
                .collect()
        };
        // 出锁后关闭应答通道,唤醒被删除/结束的 prompt 等待者。
        drop(removed);
    }

    fn finish_permissions(
        &self,
        permissions: Vec<(u64, PermissionEntry)>,
        reason: &str,
        reply: bool,
    ) {
        for (id, entry) in permissions {
            if reply {
                if let Err(e) =
                    self.send_permission_outcome(id, &entry.session_id, "cancelled", None)
                {
                    tracing::warn!(request_id = id, "权限清理应答发送失败(忽略): {e}");
                }
            }
            let _ = self.event_tx.send(BridgeEvent::PermissionCancelled {
                session_id: entry.session_id,
                request_id: None,
                generation: self.generation,
                reason: reason.to_string(),
            });
        }
    }

    /// 每次唤醒先标记通知版本,再在同一账本锁内检查最新预算。
    /// sleep 只是唤醒来源,旧 deadline 或被合并的 watch 通知都不能决定超时。
    ///
    /// T5a 语义:预算到期**不终止任务**,只发一次 [`BridgeEvent::PromptBudgetExceeded`]
    /// 提醒(经 `exceeded` 标记确保单次),随后继续等待真实 `session/prompt` 应答;
    /// 回合不再因预算到期而超时。返回 `Err(())` 仅当预算账目被生命周期清理
    /// (forget/断连)摘除——此时通道也已关闭,上游按断连契约映射。
    async fn wait_prompt(
        &self,
        id: u64,
        mut rx: oneshot::Receiver<Result<serde_json::Value, (i64, String)>>,
        mut changed: watch::Receiver<()>,
    ) -> Result<Result<serde_json::Value, (i64, String)>, ()> {
        loop {
            changed.borrow_and_update();
            let (emit_exceeded, deadline) = {
                let mut ledger = self
                    .permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(budget) = ledger.prompts.get_mut(&id) else {
                    return rx.try_recv().map_err(|_| ());
                };
                match budget.running_since {
                    Some(start) => {
                        let deadline = start + budget.remaining;
                        if Instant::now() >= deadline {
                            if budget.exceeded {
                                // 已提醒过:不再设 deadline,永不因预算超时;
                                // 只等真实应答或生命周期清理。
                                (None, None)
                            } else {
                                // 首次到期:标记,出锁后发一次提醒,继续等应答。
                                budget.exceeded = true;
                                (Some((budget.session_id.clone(), budget.budget_secs)), None)
                            }
                        } else {
                            (None, Some(deadline))
                        }
                    }
                    None => (None, None),
                }
            };
            if let Some((session_id, budget_secs)) = emit_exceeded {
                // 出锁后发提醒(known 检查 + 事件流),不阻塞路由。
                let _ = self.send_event_if_known(
                    &session_id,
                    BridgeEvent::PromptBudgetExceeded {
                        session_id: session_id.clone(),
                        budget_secs,
                    },
                );
                tracing::info!(%session_id, budget_secs, "任务运行预算已到期,仅提醒不终止");
                // 继续循环:此时 exceeded=true,不再设 deadline → 等应答。
                continue;
            }
            tokio::select! {
                biased;
                result = &mut rx => return result.map_err(|_| ()),
                _ = changed.changed() => {},
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {},
            }
        }
    }

    fn send_permission_outcome(
        &self,
        request_id: u64,
        session_id: &str,
        outcome: &str,
        option_id: Option<&str>,
    ) -> Result<(), String> {
        send_permission_outcome_on(
            self.transport.as_ref(),
            request_id,
            session_id,
            outcome,
            option_id,
        )
    }

    /// 发起一个 RPC 并等待应答(带请求级超时)。
    async fn rpc(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, tx);

        let msg = jsonrpc::request(id, method, params);
        // known 检查与发送同处一锁(出锁后才 await 应答):通过检查后不得再被删除。
        let gate_session = if method == "session/set_model" {
            msg.get("params")
                .and_then(|p| p.get("sessionId"))
                .and_then(|s| s.as_str())
                .map(str::to_string)
        } else {
            None
        };
        let send_result = match gate_session {
            Some(session_id) => {
                let sessions = self
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let known = sessions.iter().any(|r| r.id == session_id);
                if known {
                    let result = self.transport.send(msg.to_string());
                    drop(sessions);
                    result
                } else {
                    drop(sessions);
                    self.pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&id);
                    return Err(format!("会话 {session_id} 未登记或已删除"));
                }
            }
            None => self.transport.send(msg.to_string()),
        };
        if let Err(e) = send_result {
            // 发送失败必须清掉在途项:transport 半死时 on_exit 不会来,
            // 残留即泄漏(k3 M3 审计 §1)。
            self.pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&id);
            return Err(format!("发送 {method} 失败: {e}"));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err((code, message)))) => Err(format!("{method} 失败 [{code}]: {message}")),
            Ok(Err(_recv)) => Err(format!("{method} 应答通道关闭(agent 断开)")),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&id);
                Err(format!("{method} 超时({timeout:?})"))
            }
        }
    }

    /// 协议握手 + 版本协商(k3 M3 审计 §4:agent 升级协议属静默错误源)。
    async fn initialize(&self) -> Result<serde_json::Value, String> {
        let params = initialize_params();
        let result = self.rpc("initialize", params, RPC_TIMEOUT).await?;
        let version = result.get("protocolVersion").and_then(|v| v.as_u64());
        if version != Some(ACP_PROTOCOL_VERSION as u64) {
            return Err(format!(
                "ACP 协议版本不匹配:期望 {ACP_PROTOCOL_VERSION},agent 报告 {version:?}"
            ));
        }
        Ok(result)
    }

    /// 幂等初始化:已成功过 initialize 则直接返回(重 spawn 的新桥才会
    /// 真正执行协议握手;版本校验失败不置位)。
    pub async fn ensure_initialized(&self) -> Result<(), String> {
        if self.initialized.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.initialize().await?;
        self.initialized.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub async fn new_session(
        &self,
        cwd: PathBuf,
        office_task: Option<String>,
    ) -> Result<String, String> {
        // 办公任务绑定透传:官方扩展通道 _meta.office_task(仅绑定时落键;
        // 顶层不放——内核 camelCase 结构体会静默丢弃顶层未知键)。
        let params = with_office_task_meta(
            serde_json::json!({"cwd": cwd.to_string_lossy(), "mcpServers": []}),
            office_task.as_deref(),
        );
        let result = self.rpc("session/new", params, RPC_TIMEOUT).await?;
        let session_id = result
            .get("sessionId")
            .and_then(|s| s.as_str())
            .ok_or_else(|| format!("session/new 应答缺少 sessionId: {result}"))?
            .to_string();
        self.cache_model_state(&session_id, &result);
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(SessionRecord {
                id: session_id.clone(),
                cwd,
                office_task,
            });
        Ok(session_id)
    }

    /// 恢复既有会话(重 spawn 后)。成功即重新登记。
    /// 注:load 期间的历史重放(session/update)发生在登记前,会被路由
    /// 循环按未知会话丢弃——恢复场景前端以 SessionRestored 为准。
    pub async fn load_session(
        &self,
        session_id: &str,
        cwd: PathBuf,
        office_task: Option<String>,
    ) -> Result<(), String> {
        // 与 session/new 同一契约:绑定的办公任务工作区名走 _meta.office_task
        // (未绑定不落键;已有 _meta 时合入,不覆盖其它键)。
        let params = with_office_task_meta(
            serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.to_string_lossy(),
                "mcpServers": []
            }),
            office_task.as_deref(),
        );
        self.rpc("session/load", params, RPC_TIMEOUT)
            .await
            .map(|result| self.cache_model_state(session_id, &result))?;
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(SessionRecord {
                id: session_id.to_string(),
                cwd,
                office_task,
            });
        Ok(())
    }

    /// 单会话恢复完成通知(session_resume 用):事件经 ensure_bridge 的
    /// 转发链到前端,前端切 active sessionId。
    /// 会话已删除时不发射(否则前端会把刚删掉的会话切回来)。
    pub fn notify_session_restored(&self, session_id: &str) {
        self.send_event_if_known(
            session_id,
            BridgeEvent::SessionRestored {
                session_id: session_id.to_string(),
            },
        );
    }

    /// 补发会话恢复失败事件(恢复链订阅建立后使用,见 commands.rs agent_recover;
    /// k3 交叉审计 W3:reconnect 内的原发射发生在订阅前,会被 broadcast 丢弃)。
    pub fn notify_session_restore_failed(&self, session_id: &str, error: &str) {
        let _ = self.event_tx.send(BridgeEvent::SessionRestoreFailed {
            session_id: session_id.to_string(),
            error: error.to_string(),
        });
    }

    /// 展示流拥堵告警回灌(转发任务遇 `RecvError::Lagged` 时调用):把
    /// [`BridgeEvent::QueueLagged`] 发进同一 broadcast,下一轮被转发任务
    /// 取出并透传给前端。`broadcast::Sender::send` 非阻塞(容量满只丢最旧
    /// 帧、不阻塞、不借出 receiver),故无死锁风险。
    pub fn notify_queue_lagged(&self, dropped: u64) {
        let _ = self.event_tx.send(BridgeEvent::QueueLagged { dropped });
    }

    /// 会话绑定的办公任务工作区名(未登记/未绑定 → None)。
    fn office_task_of(&self, session_id: &str) -> Option<String> {
        let guard = self.sessions.lock().ok()?;
        guard
            .iter()
            .find(|r| r.id == session_id)
            .and_then(|r| r.office_task.clone())
    }

    /// prompt 拼装:绑定会话前置一行产物登记硬指令(注入点 = prompt 组装处,
    /// 与 ACP session/prompt 的文本块同路下发,不进前端可见转录)。
    /// 未绑定会话原文返回(与旧版逐字一致)。
    fn decorate_prompt(&self, session_id: &str, text: &str) -> String {
        match self.office_task_of(session_id) {
            Some(task) => {
                // Audit hardening: strip quotes/control chars so a workspace
                // name cannot break the directive structure.
                let clean: String = task
                    .chars()
                    .filter(|c| *c != '"' && !c.is_control())
                    .collect();
                if clean.is_empty() {
                    return text.to_string();
                }
                format!(
                    "[系统指令] 本次会话产物登记一律调用 card.py 时使用 --task \"{clean}\" 参数。\n{text}"
                )
            }
            None => text.to_string(),
        }
    }

    /// 发起回合:立即返回,回合完成经 [`BridgeEvent::TurnCompleted`] 通知
    /// (GUI 调用不应阻塞数分钟)。`self: &Arc<Self>` 以便等待任务克隆桥。
    /// 仅累计非审批运行时间;任务运行预算(T5a)耗尽 ≠ 取消,只发一次
    /// [`BridgeEvent::PromptBudgetExceeded`] 提醒,agent 仍在跑,真正中断需
    /// `cancel`(M4 编排)。预算取创建时快照,`set_prompt_timeout_secs` 的
    /// 修改只影响之后启动的回合。
    pub fn prompt(
        self: &Arc<Self>,
        session_id: &str,
        text: &str,
        images: &[ImagePayload],
    ) -> Result<(), String> {
        // decorate_prompt 内部取 sessions 锁,须在下面的临界区之前完成。
        let text = self.decorate_prompt(session_id, text);
        let blocks = build_prompt_blocks(&text, images)?;
        let params = serde_json::json!({
            "sessionId": session_id,
            "prompt": blocks
        });
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let (changed, changes) = watch::channel(());
        {
            // known 检查、在途登记与发送同处一锁:否则通过检查后被 forget,请求仍会下发。
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !sessions.iter().any(|r| r.id == session_id) {
                return Err(format!("会话 {session_id} 未登记或已删除"));
            }
            self.pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(id, tx);

            {
                let mut ledger = self
                    .permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // 与 agent_stop 的停止门同锁:置位后在这里立刻拒绝,消除
                // "agent_stop 检查无在途 → 本 prompt 恰好插入"的竞态。
                if self.stopping.load(Ordering::SeqCst) {
                    drop(ledger);
                    self.pending
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&id);
                    return Err("内核正在停止,拒绝新的回合".to_string());
                }
                let running_since = if ledger.has_permission(session_id) {
                    None
                } else {
                    Some(Instant::now())
                };
                // 预算快照:只对本回合生效(原子预算的后续修改不影响已在跑的回合)。
                let budget_secs = self.prompt_timeout_secs.load(Ordering::Relaxed);
                ledger.prompts.insert(
                    id,
                    PromptBudget {
                        session_id: session_id.to_string(),
                        remaining: Duration::from_secs(budget_secs),
                        running_since,
                        changed,
                        exceeded: false,
                        budget_secs,
                    },
                );
            }
            let msg = jsonrpc::request(id, "session/prompt", params);
            if let Err(e) = self.transport.send(msg.to_string()) {
                self.permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .prompts
                    .remove(&id);
                self.pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&id);
                return Err(format!("发送 session/prompt 失败: {e}"));
            }
        }

        let this = Arc::clone(self);
        let session = session_id.to_string();
        tokio::spawn(async move {
            let result = this.wait_prompt(id, rx, changes).await;
            this.permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .prompts
                .remove(&id);
            this.remove_pending_prompts(vec![id]);
            this.expire_permissions_for_session(&session, "turn_ended");
            match result {
                Ok(Ok(result)) => {
                    let stop = result
                        .get("stopReason")
                        .and_then(|s| s.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    // 先 usage 后 completed:前端在 completed 时把用量挂到
                    // 刚完成的 assistant 消息并累计(见 useAgent.ts)。
                    // _meta 无 schema 上限,畸形内核可塞出巨帧:超限丢弃
                    // (防御纵深,k3 审计 W2,GUI 用量显示降级为缺失)
                    let meta = result
                        .get("_meta")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    if !meta.is_null() {
                        if serde_json::to_string(&meta).map_or(false, |s| s.len() <= 64 * 1024) {
                            this.send_event_if_known(
                                &session,
                                BridgeEvent::TurnUsage {
                                    session_id: session.clone(),
                                    meta,
                                },
                            );
                        } else {
                            tracing::warn!(%session, "session/prompt _meta 超过 64KB,丢弃用量透传");
                        }
                    }
                    this.send_event_if_known(
                        &session,
                        BridgeEvent::TurnCompleted {
                            session_id: session.clone(),
                            stop_reason: stop,
                        },
                    );
                }
                Ok(Err((code, message))) => {
                    // 断连契约(T5a):`(-1, _)`(on_exit/agent 已断开)映射为
                    // `error: disconnected`;其余 RPC 错误保持 `error: {code} {message}`。
                    if code == -1 {
                        tracing::warn!(%session, "session/prompt 应答指示 agent 断开");
                        this.send_event_if_known(
                            &session,
                            BridgeEvent::TurnCompleted {
                                session_id: session.clone(),
                                stop_reason: "error: disconnected".into(),
                            },
                        );
                    } else {
                        tracing::error!(%session, code, %message, "session/prompt 失败");
                        this.send_event_if_known(
                            &session,
                            BridgeEvent::TurnCompleted {
                                session_id: session.clone(),
                                stop_reason: format!("error: {code} {message}"),
                            },
                        );
                    }
                }
                Err(()) => {
                    // 预算账目被生命周期清理(forget/断连)摘除 → oneshot 通道
                    // 关闭,按断连契约映射为 `error: disconnected`(T5a:预算到期
                    // 不再产生 Err,此分支仅剩真实断连/删除场景)。
                    tracing::warn!(%session, "session/prompt 应答通道关闭(agent 断开)");
                    this.send_event_if_known(
                        &session,
                        BridgeEvent::TurnCompleted {
                            session_id: session.clone(),
                            stop_reason: "error: disconnected".into(),
                        },
                    );
                }
            }
        });
        Ok(())
    }

    pub fn cancel(&self, session_id: &str) -> Result<(), String> {
        let note = jsonrpc::notification(
            "session/cancel",
            serde_json::json!({"sessionId": session_id}),
        );
        self.transport
            .send(note.to_string())
            .map_err(|e| format!("发送 session/cancel 失败: {e}"))?;
        // 发送失败原样保留审批/预算;成功只清审批,恢复原 prompt 的剩余预算。
        let (permissions, notifications) = {
            let mut ledger = self
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let permissions = ledger.take_permissions(session_id);
            let notifications = ledger.resume(session_id, Instant::now());
            (permissions, notifications)
        };
        wake_prompts(notifications);
        self.finish_permissions(permissions, "cancelled", true);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn permission_wait_counts(&self) -> (usize, usize, usize) {
        let (permissions, prompts) = {
            let ledger = self
                .permission_ledger
                .try_lock()
                .expect("账本锁不得跨发送持有");
            (ledger.permissions.len(), ledger.prompts.len())
        };
        (
            permissions,
            prompts,
            self.pending.try_lock().expect("RPC 锁不得跨发送持有").len(),
        )
    }

    /// 测试在不调度 router/prompt task 的临界时序内调用真实入站处理器。
    /// 供 `gui/tests/permission-wait-bridge.rs`(check-acp-lifecycle.mjs 的
    /// 独立 harness)使用;lib 单体测试不需要它,故显式允许 dead_code。
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn permission_without_polling(&self, id: u64, session_id: &str) {
        self.handle_agent_request(
            id,
            "session/request_permission".into(),
            serde_json::json!({
                "sessionId": session_id,
                "options": [{"optionId": "allow", "kind": "allow_once"}]
            }),
        );
    }

    /// 从 session/new|load 应答缓存 models 字段并透传给前端(缺字段=旧内核
    /// 或未启用该 ACP 不稳定面,静默跳过,前端降级用到合模型上报)。
    fn cache_model_state(&self, session_id: &str, result: &serde_json::Value) {
        let Some(state) = result.get("models") else {
            return;
        };
        if let Ok(mut m) = self.model_states.lock() {
            m.insert(session_id.to_string(), state.clone());
        }
        let _ = self.event_tx.send(BridgeEvent::ModelState {
            session_id: session_id.to_string(),
            state: state.clone(),
        });
    }

    /// 把 currentModelId 更新为 model_id 并广播;无缓存时以最小状态建一条
    /// (availableModels 为空,前端仅展示 id)。`effort` 为 Some 时一并把档位
    /// 写进该模型 meta(内核 set_model 应答只回 model id、不回档位,强度下拉
    /// 据缓存刷新)。返回更新后的快照;已删除(未登记)→ None,不写缓存不发射。
    fn patch_current_model_if_known(
        &self,
        session_id: &str,
        model_id: &str,
        effort: Option<&str>,
    ) -> Option<serde_json::Value> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !sessions.iter().any(|r| r.id == session_id) {
            return None;
        }
        let state = {
            let mut guard = self
                .model_states
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = guard
                .entry(session_id.to_string())
                .or_insert_with(|| serde_json::json!({"availableModels": []}));
            if let Some(obj) = entry.as_object_mut() {
                obj.insert(
                    "currentModelId".to_string(),
                    serde_json::Value::String(model_id.to_string()),
                );
                if let Some(effort) = effort {
                    patch_model_effort(obj, model_id, effort);
                }
            }
            entry.clone()
        };
        let _ = self.event_tx.send(BridgeEvent::ModelState {
            session_id: session_id.to_string(),
            state: state.clone(),
        });
        Some(state)
    }

    /// 最近一次缓存的会话模型状态(无则 None;由 session_models 命令查询)。
    pub fn model_state(&self, session_id: &str) -> Option<serde_json::Value> {
        self.model_states
            .lock()
            .ok()
            .and_then(|m| m.get(session_id).cloned())
    }

    /// 热切换会话模型(session/set_model,同会话立即生效,不重启内核)。
    /// `effort`:可选思考强度档位,经官方扩展通道 `_meta.reasoningEffort` 下发
    /// (键名与内核 `model_switch.rs` 读取一致);仅 `Some` 时落键,`None` 时
    /// params 与旧版逐字一致(不落 `_meta`)。
    pub async fn set_model(
        &self,
        session_id: &str,
        model_id: &str,
        effort: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        if !self.session_known(session_id) {
            return Err(format!("会话 {session_id} 未登记或已删除"));
        }
        let mut params = serde_json::json!({"sessionId": session_id, "modelId": model_id});
        if let Some(effort) = effort {
            params["_meta"] = serde_json::json!({ "reasoningEffort": effort });
        }
        self.rpc("session/set_model", params, RPC_TIMEOUT).await?;
        // 应答后复查登记:等待期间被 forget 的会话不得因迟到应答重建缓存。
        self.patch_current_model_if_known(session_id, model_id, effort)
            .ok_or_else(|| format!("会话 {session_id} 已删除,丢弃迟到的模型应答"))
    }
}

/// session/prompt 图片 MIME 白名单(与内核图片处理面一致;其余一律拒绝)。
const ALLOWED_IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
/// 单张图片解码后字节上限(前端已按 10MB 校验,此处防御纵深)。
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// 组装 `session/prompt` 的 prompt 块数组(ACP ContentBlock 线上格式):
/// 文本块在前(`text` 非空时),图片块随后(每图 `{"type":"image","data","mimeType"}`)。
/// 文本为空且无图片 → Err(空 prompt 无意义);MIME 非白名单 / 单图超限 → Err。
fn build_prompt_blocks(
    text: &str,
    images: &[ImagePayload],
) -> Result<Vec<serde_json::Value>, String> {
    let mut blocks: Vec<serde_json::Value> = Vec::new();
    if !text.is_empty() {
        blocks.push(serde_json::json!({"type": "text", "text": text}));
    }
    for img in images {
        if !ALLOWED_IMAGE_MIMES.contains(&img.mime_type.as_str()) {
            return Err(format!(
                "不支持的图片类型 {}:仅支持 png/jpeg/webp/gif",
                img.mime_type
            ));
        }
        // base64 长度 → 近似解码字节数(4 字符 ≈ 3 字节),超限拒绝。
        if img.data.len().saturating_mul(3) / 4 > MAX_IMAGE_BYTES {
            return Err(format!(
                "图片超过 {}MB 上限",
                MAX_IMAGE_BYTES / (1024 * 1024)
            ));
        }
        blocks.push(serde_json::json!({
            "type": "image",
            "data": img.data,
            "mimeType": img.mime_type
        }));
    }
    if blocks.is_empty() {
        return Err("prompt 为空:需提供文本或至少一张图片".to_string());
    }
    Ok(blocks)
}

/// 把档位写进缓存状态里 `model_id` 对应模型的 `_meta.reasoningEffort`(仅当该
/// 模型已声明 `supportsReasoningEffort` 时;找不到模型 / 不支持则原样不改)。
fn patch_model_effort(
    state: &mut serde_json::Map<String, serde_json::Value>,
    model_id: &str,
    effort: &str,
) {
    let Some(models) = state
        .get_mut("availableModels")
        .and_then(|v| v.as_array_mut())
    else {
        return;
    };
    for model in models.iter_mut() {
        let Some(model) = model.as_object_mut() else {
            continue;
        };
        if model.get("modelId").and_then(|v| v.as_str()) != Some(model_id) {
            continue;
        }
        let supports = model
            .get("_meta")
            .and_then(|v| v.get("supportsReasoningEffort"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !supports {
            return;
        }
        let meta = model
            .entry("_meta")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(meta) = meta.as_object_mut() {
            meta.insert(
                "reasoningEffort".to_string(),
                serde_json::Value::String(effort.to_string()),
            );
        }
        return;
    }
}

/// 断开后的重 spawn 编排(M3 崩溃恢复,方案 v2 §D2):
/// spawn 新 agent → initialize → 逐会话 session/load;
/// 加载失败的单会话经 `SessionRestoreFailed` 上报,不拖垮其余会话。
/// 返回 (新桥, 恢复成功的会话 id, 失败清单 [(id, 错误)])。
pub async fn reconnect(
    transport: Arc<dyn AgentTransport>,
    sessions: Vec<(String, PathBuf, Option<String>)>,
    prompt_timeout: Duration,
) -> Result<(Arc<AcpBridge>, Vec<String>, Vec<(String, String)>), String> {
    // 预算随重连一起恢复:用调用方(设置项)传进来的值,不能退回默认 1800 秒,
    // 否则用户配置的超时在每次重连后静默失效(体检 P2)。
    let bridge =
        AcpBridge::attach_with_timeout(transport, prompt_timeout).map_err(|e| e.to_string())?;
    bridge.initialize().await?;
    bridge.initialized.store(true, Ordering::Relaxed);
    let mut restored = Vec::new();
    let mut failed = Vec::new();
    for (id, cwd, office_task) in sessions {
        match bridge.load_session(&id, cwd, office_task).await {
            Ok(()) => {
                let _ = bridge.event_tx.send(BridgeEvent::SessionRestored {
                    session_id: id.clone(),
                });
                restored.push(id);
            }
            Err(e) => {
                let _ = bridge.event_tx.send(BridgeEvent::SessionRestoreFailed {
                    session_id: id.clone(),
                    error: e.clone(),
                });
                failed.push((id, e));
            }
        }
    }
    Ok((bridge, restored, failed))
}

/// TransportError 的显示便捷转换(供 commands 层 map)。
impl From<TransportError> for String {
    fn from(e: TransportError) -> Self {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 线上形状(ACP camelCase `optionId`):两个合法选项都要取到。
    #[test]
    fn option_ids_read_the_camel_case_wire_key() {
        let params = serde_json::json!({
            "sessionId": "s",
            "options": [
                {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-once", "name": "Reject once", "kind": "reject_once"}
            ]
        });
        assert_eq!(
            option_ids_of(&params),
            vec!["allow-once".to_string(), "reject-once".to_string()]
        );
    }

    /// 回归锁定:曾按 `id` 取值,列表恒空 → 每次点「允许」都判非法选项,
    /// 界面表现为按钮失灵。缺 options / 空数组同样得空列表。
    #[test]
    fn option_ids_ignore_the_wrong_key() {
        let wrong = serde_json::json!({
            "options": [{"id": "allow", "name": "允许", "kind": "allow_once"}]
        });
        assert!(option_ids_of(&wrong).is_empty());
        assert!(option_ids_of(&serde_json::json!({"sessionId": "s"})).is_empty());
        assert!(option_ids_of(&serde_json::json!({"options": []})).is_empty());
    }

    /// 绑定会话:office_task 落在 `_meta` 通道,顶层不落键(内核会丢弃顶层未知键)。
    #[test]
    fn office_task_goes_into_meta_not_top_level() {
        let params = with_office_task_meta(
            serde_json::json!({"cwd": "C:\\ws", "mcpServers": []}),
            Some("写标书"),
        );
        assert_eq!(
            params,
            serde_json::json!({
                "cwd": "C:\\ws",
                "mcpServers": [],
                "_meta": {"office_task": "写标书"}
            })
        );
        assert!(
            params.get("office_task").is_none(),
            "顶层不得出现 office_task: {params}"
        );
    }

    /// 未绑定:params 与旧版逐字一致(无 _meta 键)。
    #[test]
    fn unbound_params_carry_no_meta_key() {
        let params =
            with_office_task_meta(serde_json::json!({"cwd": "C:\\ws", "mcpServers": []}), None);
        assert_eq!(
            params,
            serde_json::json!({"cwd": "C:\\ws", "mcpServers": []})
        );
        assert!(params.get("_meta").is_none());
    }

    /// 已有 _meta 时合入:保留其它键,只新增 office_task(不覆盖)。
    #[test]
    fn office_task_merges_into_existing_meta() {
        let params = with_office_task_meta(
            serde_json::json!({"cwd": "C:\\ws", "_meta": {"keep": 1}}),
            Some("周报"),
        );
        assert_eq!(params["_meta"]["keep"], serde_json::json!(1));
        assert_eq!(params["_meta"]["office_task"], serde_json::json!("周报"));
    }

    /// P0-1:initialize params 携带 `_meta.bufferingSettings`(激活内核 chunk
    /// 合并;camelCase 三键齐全,平级于 clientCapabilities 而非顶层)。
    #[test]
    fn initialize_params_activate_buffering() {
        let params = initialize_params();
        // wire 键名必须是 `_meta`(顶层未知字段会被内核静默丢弃)
        let bs = &params["_meta"]["bufferingSettings"];
        assert_eq!(bs["maxItems"], serde_json::json!(100), "params={params}");
        assert_eq!(bs["maxBytes"], serde_json::json!(2048), "params={params}");
        assert_eq!(
            bs["maxDurationMs"],
            serde_json::json!(10),
            "params={params}"
        );
        // 与 clientCapabilities 平级,且 protocolVersion 仍在顶层
        assert_eq!(
            params["protocolVersion"],
            serde_json::json!(ACP_PROTOCOL_VERSION)
        );
        assert!(params.get("clientCapabilities").is_some());
        // bufferingSettings 不得落在顶层(内核只认 _meta 通道)
        assert!(
            params.get("bufferingSettings").is_none(),
            "顶层不得出现 bufferingSettings: {params}"
        );
    }

    /// P0-2:QueueLagged 的 serde 形状(前端按 `type` tag + `dropped` 解析)。
    #[test]
    fn queue_lagged_serializes_to_type_tag() {
        let v = serde_json::to_value(BridgeEvent::QueueLagged { dropped: 7 }).unwrap();
        assert_eq!(v, serde_json::json!({"type": "queue_lagged", "dropped": 7}));
    }

    /// PermissionCancelled serde shape: the frontend parses the `type` tag plus
    /// `session_id` / `reason`; the bridge_restart and turn_ended triggers share
    /// this exact shape, and `request_id` is omitted when absent (whole-session
    /// invalidation) so the frontend keeps the "clear the session queue" path.
    #[test]
    fn permission_cancelled_serializes_to_type_tag() {
        let v = serde_json::to_value(BridgeEvent::PermissionCancelled {
            session_id: "sess-1".to_string(),
            request_id: None,
            generation: 3,
            reason: "bridge_restart".to_string(),
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "type": "permission_cancelled",
                "session_id": "sess-1",
                "generation": 3,
                "reason": "bridge_restart"
            })
        );
    }

    /// The turn_ended trigger uses the same shape with a different reason.
    #[test]
    fn permission_cancelled_turn_ended_reason() {
        let v = serde_json::to_value(BridgeEvent::PermissionCancelled {
            session_id: "sess-2".to_string(),
            request_id: None,
            generation: 4,
            reason: "turn_ended".to_string(),
        })
        .unwrap();
        assert_eq!(v["type"], serde_json::json!("permission_cancelled"));
        assert_eq!(v["session_id"], serde_json::json!("sess-2"));
        assert_eq!(v["reason"], serde_json::json!("turn_ended"));
        assert!(v.get("request_id").is_none(), "None 不得出现在线上: {v}");
    }

    /// 保留既有单条失效事件的序列化契约;不代表桥仍会生成审批超时。
    #[test]
    fn permission_cancelled_timeout_carries_request_id() {
        let v = serde_json::to_value(BridgeEvent::PermissionCancelled {
            session_id: "sess-3".to_string(),
            request_id: Some(42),
            generation: 5,
            reason: "timeout".to_string(),
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "type": "permission_cancelled",
                "session_id": "sess-3",
                "generation": 5,
                "request_id": 42,
                "reason": "timeout"
            })
        );
    }

    fn img(data: &str, mime: &str) -> ImagePayload {
        ImagePayload {
            data: data.to_string(),
            mime_type: mime.to_string(),
        }
    }

    /// 纯文本:单文本块(与旧版逐字一致)。
    #[test]
    fn prompt_blocks_text_only() {
        let blocks = build_prompt_blocks("写周报", &[]).unwrap();
        assert_eq!(
            blocks,
            vec![serde_json::json!({"type": "text", "text": "写周报"})]
        );
    }

    /// 纯图(空文本):仅图片块,camelCase `mimeType`。
    #[test]
    fn prompt_blocks_image_only() {
        let images = vec![img("QUJD", "image/png")];
        let blocks = build_prompt_blocks("", &images).unwrap();
        assert_eq!(
            blocks,
            vec![serde_json::json!({"type": "image", "data": "QUJD", "mimeType": "image/png"})]
        );
    }

    /// 图文混合:文本块在前,图片块随后(顺序即契约)。
    #[test]
    fn prompt_blocks_mixed_text_then_images() {
        let images = vec![img("QUJD", "image/png"), img("REVG", "image/jpeg")];
        let blocks = build_prompt_blocks("看图", &images).unwrap();
        assert_eq!(
            blocks,
            vec![
                serde_json::json!({"type": "text", "text": "看图"}),
                serde_json::json!({"type": "image", "data": "QUJD", "mimeType": "image/png"}),
                serde_json::json!({"type": "image", "data": "REVG", "mimeType": "image/jpeg"}),
            ]
        );
    }

    /// 超限拒绝:单图解码后 > 10MB → Err。
    #[test]
    fn prompt_blocks_reject_oversize_image() {
        let big = "A".repeat(MAX_IMAGE_BYTES / 3 * 4 + 8);
        let images = vec![img(&big, "image/png")];
        let err = build_prompt_blocks("x", &images).expect_err("超限图片必须拒绝");
        assert!(err.contains("10MB"), "err={err}");
    }

    /// MIME 白名单外拒绝(bmp 等)。
    #[test]
    fn prompt_blocks_reject_bad_mime() {
        let images = vec![img("QUJD", "image/bmp")];
        let err = build_prompt_blocks("x", &images).expect_err("非白名单 MIME 必须拒绝");
        assert!(err.contains("image/bmp"), "err={err}");
    }

    /// 全空拒绝(空文本 + 无图片)。
    #[test]
    fn prompt_blocks_reject_empty() {
        assert!(build_prompt_blocks("", &[]).is_err());
    }

    /// parse_usage_update:线上 camelCase 键正确映射成桥层 snake_case 元组;
    /// 缺键 / 类型不符 → None(畸形帧丢弃,不进前端)。
    #[test]
    fn usage_update_parses_to_event() {
        let params = serde_json::json!({
            "sessionId": "sess-1",
            "inputTokens": 11,
            "outputTokens": 7,
            "modelCalls": 3,
            "numTurns": 2,
        });
        assert_eq!(
            parse_usage_update(&params),
            Some(("sess-1".to_string(), 11, 7, 3, 2))
        );
        assert!(parse_usage_update(&serde_json::json!({"sessionId": "s"})).is_none());
        assert!(
            parse_usage_update(&serde_json::json!({
                "sessionId": "s",
                "inputTokens": "11",
                "outputTokens": 7,
                "modelCalls": 1,
                "numTurns": 1
            }))
            .is_none()
        );
        // 序列化形状:snake_case type tag + snake_case 字段(前端按此解析)。
        let v = serde_json::to_value(BridgeEvent::UsageUpdate {
            session_id: "s".into(),
            input_tokens: 1,
            output_tokens: 2,
            model_calls: 3,
            num_turns: 4,
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "type": "usage_update",
                "session_id": "s",
                "input_tokens": 1,
                "output_tokens": 2,
                "model_calls": 3,
                "num_turns": 4
            })
        );
    }

    /// 行传输 mock:测试向 `line_tx` 推 agent→桥 帧,桥经
    /// take_line_receiver 消费(唯一消费者契约)。
    struct MockTransport {
        lines: std::sync::Mutex<Option<mpsc::Receiver<String>>>,
    }

    impl AgentTransport for MockTransport {
        fn send(&self, _line: String) -> Result<(), TransportError> {
            Ok(())
        }
        fn take_line_receiver(&self) -> Result<mpsc::Receiver<String>, TransportError> {
            self.lines
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .ok_or(TransportError::Closed)
        }
        fn subscribe_exit(&self) -> broadcast::Receiver<ExitInfo> {
            let (_tx, rx) = broadcast::channel::<ExitInfo>(1);
            rx
        }
        fn is_running(&self) -> bool {
            true
        }
        fn terminate(&self) {}
        fn shutdown(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    /// 未知会话的 usage_update 不得上屏:send_event_if_known 丢弃,事件流
    /// 收不到任何帧(防串话,与 session/update 同语义)。
    #[tokio::test]
    async fn usage_update_unknown_session_dropped() {
        use tokio::time::{Duration, timeout};
        let (line_tx, line_rx) = mpsc::channel::<String>(16);
        let transport = Arc::new(MockTransport {
            lines: std::sync::Mutex::new(Some(line_rx)),
        });
        let bridge = AcpBridge::attach(transport).expect("attach");
        assert!(bridge.sessions().is_empty(), "前置:无登记会话");
        let mut events = bridge.subscribe();
        line_tx
            .send(
                r#"{"jsonrpc":"2.0","method":"_x.ai/usage_update","params":{"sessionId":"ghost","inputTokens":11,"outputTokens":7,"modelCalls":1,"numTurns":1}}"#
                    .to_string(),
            )
            .await
            .expect("send line");
        // route_loop 异步消费该帧;若错误转发,事件必在窗口内到达。
        let got = timeout(Duration::from_millis(100), events.recv()).await;
        assert!(
            got.is_err(),
            "未知会话的 usage_update 必须被丢弃,不得上屏: {got:?}"
        );
    }

    /// 已知会话的 usage_update 必须转发上屏:直接登记会话后订阅事件流,
    /// 发送线上真实格式帧(方法名带前导下划线 `_x.ai/usage_update`),
    /// 断言窗口内收到完整 UsageUpdate(此测试用真实方法名,
    /// 能抓住 arm 方法串漏写下划线的回归)。
    #[tokio::test]
    async fn usage_update_known_session_forwarded() {
        use tokio::time::{Duration, timeout};
        let (line_tx, line_rx) = mpsc::channel::<String>(16);
        let transport = Arc::new(MockTransport {
            lines: std::sync::Mutex::new(Some(line_rx)),
        });
        let bridge = AcpBridge::attach(transport).expect("attach");
        bridge
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(SessionRecord {
                id: "s1".to_string(),
                cwd: PathBuf::from("."),
                office_task: None,
            });
        let mut events = bridge.subscribe();
        line_tx
            .send(
                r#"{"jsonrpc":"2.0","method":"_x.ai/usage_update","params":{"sessionId":"s1","inputTokens":11,"outputTokens":7,"modelCalls":1,"numTurns":1}}"#
                    .to_string(),
            )
            .await
            .expect("send line");
        let got = timeout(Duration::from_millis(100), events.recv()).await;
        match got {
            Ok(Ok(BridgeEvent::UsageUpdate {
                session_id,
                input_tokens,
                output_tokens,
                model_calls,
                num_turns,
            })) => {
                assert_eq!(session_id, "s1");
                assert_eq!(input_tokens, 11);
                assert_eq!(output_tokens, 7);
                assert_eq!(model_calls, 1);
                assert_eq!(num_turns, 1);
            }
            other => panic!("已知会话的 usage_update 应转发上屏: {other:?}"),
        }
    }

    /// P0-2:停止门与在途回合统计覆盖**所有会话**(后台会话也算),
    /// 置位后新 prompt 立即拒绝,避免设置页重启误杀后台任务。
    #[tokio::test]
    async fn stop_gate_counts_all_sessions_and_rejects_new_prompts() {
        let (_line_tx, line_rx) = mpsc::channel::<String>(16);
        let transport = Arc::new(MockTransport {
            lines: std::sync::Mutex::new(Some(line_rx)),
        });
        let bridge = AcpBridge::attach(transport).expect("attach");
        {
            let mut sessions = bridge
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for id in ["s1", "s2"] {
                sessions.push(SessionRecord {
                    id: id.to_string(),
                    cwd: PathBuf::from("."),
                    office_task: None,
                });
            }
        }
        bridge.prompt("s1", "任务一", &[]).expect("prompt s1");
        bridge.prompt("s2", "任务二", &[]).expect("prompt s2");
        assert_eq!(
            bridge.in_flight_prompts(),
            2,
            "两个会话的在途回合都必须被统计"
        );

        bridge.begin_stop();
        assert!(
            bridge.prompt("s1", "停止中", &[]).is_err(),
            "停止门置位后必须拒绝新回合"
        );
        assert_eq!(bridge.in_flight_prompts(), 2);
        bridge.cancel_stop();
        assert!(
            bridge.prompt("s1", "恢复", &[]).is_ok(),
            "放弃停止后应恢复接受新回合"
        );
    }

    /// 权限无截止机制:只允许显式应答或生命周期清理。
    /// 虚拟时间的长等待/竞争回归在独立源码 harness 中执行。
    mod permission_wait {
        #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

        use super::super::*;
        use crate::transport::{AgentTransport, ExitInfo, TransportError};
        use std::path::PathBuf;
        use std::sync::Arc;
        use tokio::sync::{broadcast, mpsc};

        /// 记录型 mock:喂入站行的同时收集桥下发到 agent 的帧。
        struct RecordingTransport {
            lines: std::sync::Mutex<Option<mpsc::Receiver<String>>>,
            sent: std::sync::Mutex<Vec<String>>,
        }

        impl RecordingTransport {
            fn sent_frames(&self) -> Vec<serde_json::Value> {
                self.sent
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .map(|line| serde_json::from_str(line).expect("下发帧必须是合法 JSON"))
                    .collect()
            }
        }

        impl AgentTransport for RecordingTransport {
            fn send(&self, line: String) -> Result<(), TransportError> {
                self.sent
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(line);
                Ok(())
            }
            fn take_line_receiver(&self) -> Result<mpsc::Receiver<String>, TransportError> {
                self.lines
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .ok_or(TransportError::Closed)
            }
            fn subscribe_exit(&self) -> broadcast::Receiver<ExitInfo> {
                let (_tx, rx) = broadcast::channel::<ExitInfo>(1);
                rx
            }
            fn is_running(&self) -> bool {
                true
            }
            fn terminate(&self) {}
            fn shutdown(
                &self,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
        }

        /// 可注入写失败的 mock:验证"发送失败不丢条目、不恢复预算"。
        struct FlakyTransport {
            lines: std::sync::Mutex<Option<mpsc::Receiver<String>>>,
            sent: std::sync::Mutex<Vec<String>>,
            fail_next: std::sync::atomic::AtomicBool,
        }

        impl FlakyTransport {
            fn sent_frames(&self) -> Vec<serde_json::Value> {
                self.sent
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .map(|line| serde_json::from_str(line).expect("下发帧必须是合法 JSON"))
                    .collect()
            }
        }

        impl AgentTransport for FlakyTransport {
            fn send(&self, line: String) -> Result<(), TransportError> {
                if self
                    .fail_next
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(TransportError::Closed);
                }
                self.sent
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(line);
                Ok(())
            }
            fn take_line_receiver(&self) -> Result<mpsc::Receiver<String>, TransportError> {
                self.lines
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .ok_or(TransportError::Closed)
            }
            fn subscribe_exit(&self) -> broadcast::Receiver<ExitInfo> {
                let (_tx, rx) = broadcast::channel::<ExitInfo>(1);
                rx
            }
            fn is_running(&self) -> bool {
                true
            }
            fn terminate(&self) {}
            fn shutdown(
                &self,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
        }

        fn boot_flaky() -> (Arc<AcpBridge>, Arc<FlakyTransport>, mpsc::Sender<String>) {
            let (line_tx, line_rx) = mpsc::channel::<String>(16);
            let transport = Arc::new(FlakyTransport {
                lines: std::sync::Mutex::new(Some(line_rx)),
                sent: std::sync::Mutex::new(Vec::new()),
                fail_next: std::sync::atomic::AtomicBool::new(false),
            });
            let bridge = AcpBridge::attach(transport.clone()).expect("attach");
            bridge
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(SessionRecord {
                    id: "s1".to_string(),
                    cwd: PathBuf::from("."),
                    office_task: None,
                });
            (bridge, transport, line_tx)
        }

        #[tokio::test]
        async fn send_failure_keeps_entry_and_pauses_budget() {
            let (bridge, transport, lines) = boot_flaky();
            // 回合正在跑(已运行 1s)时弹出审批 → 预算被暂停。
            insert_budget(
                &bridge,
                1,
                "s1",
                Duration::from_secs(5),
                Some(Instant::now() - Duration::from_secs(1)),
            );
            register(&bridge, &lines, 21, allow_and_reject()).await;

            // 第一次应答发送失败:条目必须保留(可重试),预算继续暂停。
            transport
                .fail_next
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let err = bridge.resolve_permission(21, "allow-once").unwrap_err();
            assert!(err.contains("可重试"), "err={err}");
            assert_eq!(
                bridge.permission_wait_counts(),
                // (权限条目, 预算账目, RPC 在途):审批条目与预算都必须保留
                (1, 1, 0),
                "发送失败不得把权限条目摘掉"
            );
            {
                let ledger = bridge
                    .permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let budget = ledger.prompts.get(&1).expect("预算账目仍在");
                assert!(
                    budget.running_since.is_none(),
                    "发送失败后预算必须保持暂停(否则白送运行时间)"
                );
            }

            // 重试成功:条目移除、预算恢复、只下发一帧。
            bridge.resolve_permission(21, "allow-once").unwrap();
            assert_eq!(transport.sent_frames().len(), 1);
            // 权限条目已移除,预算账目保留(继续计时)
            assert_eq!(bridge.permission_wait_counts(), (0, 1, 0));
            {
                let ledger = bridge
                    .permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let budget = ledger.prompts.get(&1).expect("预算账目仍在");
                assert!(budget.running_since.is_some(), "成功后预算必须恢复计时");
            }
            // 重复响应报错(不再尝试第二次下发)
            assert!(bridge.resolve_permission(21, "reject-once").is_err());
            assert!(bridge.cancel_permission(21).is_err());
            assert_eq!(transport.sent_frames().len(), 1);
        }

        #[test]
        fn responding_entry_rejects_duplicate_response() {
            let bridge = blank();
            bridge
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .permissions
                .insert(
                    31,
                    PermissionEntry {
                        session_id: "s1".to_string(),
                        option_ids: vec!["allow-once".to_string()],
                        responding: true,
                    },
                );
            let err = bridge.resolve_permission(31, "allow-once").unwrap_err();
            assert!(err.contains("正在提交"), "err={err}");
            let err = bridge.cancel_permission(31).unwrap_err();
            assert!(err.contains("正在提交"), "err={err}");
            assert_eq!(
                bridge.permission_wait_counts(),
                (1, 0, 0),
                "提交中的条目不能被重复响应移除"
            );
        }

        #[test]
        fn cancel_send_failure_keeps_entry_retryable() {
            let bridge = blank();
            bridge
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .permissions
                .insert(
                    41,
                    PermissionEntry {
                        session_id: "s1".to_string(),
                        option_ids: vec!["allow-once".to_string()],
                        responding: false,
                    },
                );
            // blank() 的 transport 恒成功:这里只校验"提交中"标志在失败后可回滚,
            // 真实失败路径由 send_failure_keeps_entry_and_pauses_budget 覆盖。
            bridge.cancel_permission(41).unwrap();
            assert_eq!(bridge.permission_wait_counts(), (0, 0, 0));
            assert!(bridge.cancel_permission(41).is_err());
        }

        /// 使用普通 attach 并登记会话 `s1`。
        fn boot() -> (
            Arc<AcpBridge>,
            Arc<RecordingTransport>,
            mpsc::Sender<String>,
        ) {
            let (line_tx, line_rx) = mpsc::channel::<String>(16);
            let transport = Arc::new(RecordingTransport {
                lines: std::sync::Mutex::new(Some(line_rx)),
                sent: std::sync::Mutex::new(Vec::new()),
            });
            let bridge = AcpBridge::attach(transport.clone()).expect("attach");
            bridge
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(SessionRecord {
                    id: "s1".to_string(),
                    cwd: PathBuf::from("."),
                    office_task: None,
                });
            (bridge, transport, line_tx)
        }

        /// 线上形状的 `session/request_permission`(camelCase optionId/kind)。
        fn permission_frame(id: u64, options: serde_json::Value) -> String {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "s1",
                    "toolCall": {"title": "cargo test"},
                    "options": options
                }
            })
            .to_string()
        }

        fn allow_and_reject() -> serde_json::Value {
            serde_json::json!([
                {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-once", "name": "Reject once", "kind": "reject_once"}
            ])
        }

        async fn register(
            bridge: &AcpBridge,
            lines: &mpsc::Sender<String>,
            id: u64,
            options: serde_json::Value,
        ) {
            let mut events = bridge.subscribe();
            lines.send(permission_frame(id, options)).await.unwrap();
            assert!(
                matches!(events.recv().await.unwrap(), BridgeEvent::PermissionRequest { request_id, .. } if request_id == id)
            );
        }

        #[tokio::test]
        async fn explicit_rejection_selects_only_requested_option() {
            let (bridge, transport, lines) = boot();
            register(&bridge, &lines, 7, allow_and_reject()).await;
            assert!(transport.sent_frames().is_empty());
            bridge.resolve_permission(7, "reject-once").unwrap();
            let frames = transport.sent_frames();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0]["result"]["outcome"]["optionId"], "reject-once");
            assert!(bridge.resolve_permission(7, "allow-once").is_err());
        }

        #[tokio::test]
        async fn explicit_resolution_has_no_second_response() {
            let (bridge, transport, lines) = boot();
            register(&bridge, &lines, 9, allow_and_reject()).await;
            bridge.resolve_permission(9, "allow-once").unwrap();
            assert!(bridge.cancel_permission(9).is_err());
            assert!(bridge.resolve_permission(9, "reject-once").is_err());
            assert_eq!(transport.sent_frames().len(), 1);
            assert_eq!(
                transport.sent_frames()[0]["result"]["outcome"]["optionId"],
                "allow-once"
            );
            assert_eq!(bridge.permission_wait_counts(), (0, 0, 0));
        }

        #[tokio::test]
        async fn no_reject_option_requires_explicit_cancellation() {
            let (bridge, transport, lines) = boot();
            register(
                &bridge,
                &lines,
                11,
                serde_json::json!([
                    {"optionId": "allow-once", "kind": "allow_once"}
                ]),
            )
            .await;
            assert!(transport.sent_frames().is_empty());
            assert!(bridge.resolve_permission(11, "reject-once").is_err());
            bridge.cancel_permission(11).unwrap();
            assert_eq!(
                transport.sent_frames()[0]["result"]["outcome"],
                serde_json::json!({"outcome":"cancelled"})
            );
            assert_eq!(bridge.permission_wait_counts(), (0, 0, 0));
        }

        #[tokio::test]
        async fn option_kinds_never_trigger_automatic_selection() {
            for options in [
                allow_and_reject(),
                serde_json::json!([{"optionId":"allow", "kind":"allow_always"}]),
                serde_json::json!([]),
                serde_json::json!([{"optionId":"reject", "kind":"reject_always"}]),
            ] {
                let (bridge, transport, lines) = boot();
                register(&bridge, &lines, 12, options).await;
                assert!(transport.sent_frames().is_empty());
                assert_eq!(bridge.permission_wait_counts(), (1, 0, 0));
                assert_eq!(bridge.expire_permissions_for_session("s1", "turn_ended"), 1);
                assert_eq!(bridge.expire_permissions_for_session("s1", "turn_ended"), 0);
                assert!(transport.sent_frames().is_empty());
                assert!(bridge.resolve_permission(12, "allow").is_err());
            }
        }

        /// 不 spawn 后台任务的空桥:纯算术测试不必依赖 Tokio runtime。
        fn blank() -> Arc<AcpBridge> {
            let (_tx, rx) = mpsc::channel::<String>(1);
            let transport = Arc::new(RecordingTransport {
                lines: std::sync::Mutex::new(Some(rx)),
                sent: std::sync::Mutex::new(Vec::new()),
            });
            let line_rx = transport.take_line_receiver().expect("取入站通道");
            let bridge = Arc::new(AcpBridge {
                transport,
                next_id: AtomicU64::new(1),
                initialized: AtomicBool::new(false),
                generation: BRIDGE_GENERATION_SEQ.fetch_add(1, Ordering::Relaxed),
                pending: Arc::new(Mutex::new(HashMap::new())),
                permission_ledger: Mutex::new(PermissionLedger::default()),
                event_tx: broadcast::channel(EVENT_CAPACITY).0,
                sessions: Mutex::new(Vec::new()),
                model_states: Mutex::new(HashMap::new()),
                prompt_timeout_secs: AtomicU64::new(PROMPT_TIMEOUT.as_secs()),
                stopping: AtomicBool::new(false),
            });
            drop(line_rx);
            bridge
        }

        /// 手工造一条 prompt 预算账目:不启动真实 agent 也能验证暂停/恢复算术。
        fn insert_budget(
            bridge: &AcpBridge,
            id: u64,
            session_id: &str,
            remaining: Duration,
            running_since: Option<Instant>,
        ) -> watch::Sender<()> {
            let (tx, _) = watch::channel(());
            bridge
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .prompts
                .insert(
                    id,
                    PromptBudget {
                        session_id: session_id.to_string(),
                        remaining,
                        running_since,
                        changed: tx.clone(),
                        exceeded: false,
                        budget_secs: remaining.as_secs(),
                    },
                );
            tx
        }

        #[test]
        fn pause_charges_elapsed_time_and_stops_the_clock() {
            let bridge = blank();
            let now = Instant::now();
            // 起跑点回拨 1s:已运行 1s,剩余应为 3s − 1s。
            insert_budget(
                &bridge,
                1,
                "s1",
                Duration::from_secs(3),
                Some(now - Duration::from_secs(1)),
            );

            bridge
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pause("s1", now);

            let (remaining, running_since) = {
                let ledger = bridge
                    .permission_ledger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let budget = ledger.prompts.get(&1).expect("暂停不应摘掉预算账目");
                (budget.remaining, budget.running_since)
            };
            // 剩余 = 3s − (暂停点 − 起跑点):已运行部分被扣掉,不是整段白跑。
            assert!(
                remaining >= Duration::from_millis(1600),
                "剩余应约 2s,实际 {}ms",
                remaining.as_millis()
            );
            assert!(
                remaining <= Duration::from_millis(2060),
                "剩余不得超过已扣除前值,实际 {}ms",
                remaining.as_millis()
            );
            assert_eq!(running_since, None, "暂停后计时必须停摆");
        }

        #[test]
        fn resume_keeps_remaining_budget_and_needs_no_permission() {
            let bridge = blank();
            insert_budget(&bridge, 1, "s1", Duration::from_millis(500), None);

            let resumed = bridge
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .resume("s1", Instant::now());
            assert_eq!(resumed.len(), 1, "恢复必须唤醒等待者");

            let mut ledger = bridge
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let budget = ledger.prompts.get(&1).expect("恢复不应摘掉预算账目");
            // 恢复是接着剩余预算跑,不是把 PROMPT_TIMEOUT 重新发一遍。
            assert_eq!(budget.remaining, Duration::from_millis(500));
            assert!(budget.running_since.is_some(), "恢复后必须重新起表");

            ledger.prompts.clear();
            ledger.permissions.insert(
                7,
                PermissionEntry {
                    session_id: "s1".to_string(),
                    option_ids: vec!["allow-once".to_string()],
                    responding: false,
                },
            );
            ledger.prompts.insert(
                2,
                PromptBudget {
                    session_id: "s1".to_string(),
                    remaining: Duration::from_millis(500),
                    running_since: None,
                    changed: watch::channel(()).0,
                    exceeded: false,
                    budget_secs: 1800,
                },
            );
            assert!(
                ledger.resume("s1", Instant::now()).is_empty(),
                "同会话还有权限在途时恢复不得起表"
            );
            assert_eq!(
                ledger.prompts.get(&2).expect("账目仍在").running_since,
                None
            );
        }

        /// 起一条 80ms 剩余预算、尚未启动计时的 `wait_prompt`。
        /// 返回任务句柄与两端发送端(由调用方持有,才不会提前闭合应答/唤醒通道)。
        fn begin_wait(
            bridge: &Arc<AcpBridge>,
        ) -> (
            tokio::task::JoinHandle<Result<Result<serde_json::Value, (i64, String)>, ()>>,
            oneshot::Sender<Result<serde_json::Value, (i64, String)>>,
            watch::Sender<()>,
        ) {
            let (tx, rx) = oneshot::channel();
            let (changed_tx, changed) = watch::channel(());
            insert_budget(bridge, 1, "s1", Duration::from_millis(80), None);
            let task = tokio::spawn({
                let bridge = bridge.clone();
                async move { bridge.wait_prompt(1, rx, changed).await }
            });
            (task, tx, changed_tx)
        }

        #[tokio::test]
        async fn paused_budget_never_times_out_until_resumed() {
            let bridge = blank();
            let timeout = Duration::from_secs(2);

            // 暂停中:remaining 80ms 已远超实际等待,预算不得提前超时。
            let (mut task, tx, changed_tx) = begin_wait(&bridge);
            let parked = tokio::time::timeout(timeout, &mut task).await;
            assert!(
                matches!(parked, Err(_)),
                "暂停中的预算(80ms)已远超,却仍完成了等待"
            );
            task.abort();
            drop(tx);
            drop(changed_tx);

            let (mut task, tx, changed_tx) = begin_wait(&bridge);
            let notifications = bridge
                .permission_ledger
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .resume("s1", Instant::now());
            wake_prompts(notifications);
            let finished = tokio::time::timeout(timeout, &mut task).await;
            // T5a:预算到期只发一次提醒,不终止任务;wait_prompt 继续等待应答,
            // 不会因剩余 80ms 预算超时报 Err(())。任务应仍挂起(等待真实应答)。
            assert!(
                matches!(finished, Err(_)),
                "预算到期后 wait_prompt 必须继续等待应答,不得超时返回 Err"
            );
            task.abort();
            drop((tx, changed_tx));
        }
    }
}
