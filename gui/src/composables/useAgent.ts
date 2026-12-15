// Agent/桥状态中心:M2 传输 + M3 ACP 桥的前端单向镜像。
// 事件契约来自 commands.rs:acp-event(BridgeEvent,serde tag=type)/ agent-exit。
// 可靠性分层(k3 审计 W3 厘清):传输层→桥入站为可靠 mpsc 单消费者,
// 协议帧不丢;桥→前端是 broadcast 展示流,转发任务滞后超 EVENT_CAPACITY
// 会 Lagged 丢帧(Rust 侧记日志并回灌 queue_lagged)——丢 TurnUsage 仅缺
// 用量 chip,丢 TurnCompleted 会 busy 卡住,收到 queue_lagged 时提示用户
// 「状态可能不同步」,用户可用「中止」恢复。
//
// 多会话分桶(2026-09-12):每会话独立 messages/busy/queue,事件按
// session_id 路由到桶,后台会话的流式更新不丢。回合进行中仍可输入:
// 新消息进该会话的 queue,回合结束自动 FIFO 续跑;「立即插入」= 取消
// 当前回合并立即续跑队列(qidicode TUI 的两次 Enter 语义)。中止则
// 连同队列一起清空(除非正处于「立即插入」的取消路径)。桥层本就按
// session 多路复用(prompt 独立等应答、事件带 session_id),后端零改动。
import { computed, ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { initNotifyPermission, isWindowFocused, notify, notifyThrottled } from "../services/notify";
import { parseUsageMeta, accumulateUsage, emptySessionUsage, type UsageInfo, type SessionUsage } from "../services/usage";
import { currentWorkspaceName, switchTask } from "./useOffice";
import { forgetDocuments } from "./useOfficeFiles";

export interface ToolCallItem {
  toolCallId: string;
  title: string;
  status: string;
  raw: unknown;
}

export interface ChatMessage {
  id: number;
  role: "user" | "assistant" | "system";
  content: string;
  /** 模型思考过程(agent_thought_chunk 流式累积;渲染为可折叠块) */
  thought?: string;
  toolCalls: ToolCallItem[];
  done: boolean;
  /** 本回合用量(turn_usage 事件在 turn_completed 前到达时挂载) */
  usage?: UsageInfo;
  /** 历史回放消息(R5 续接回放):与实时消息样式区分,只读、不参与实时流 */
  replay?: boolean;
}

/** 随消息下发的图片附件(base64 无前缀 + MIME;与 bridge ImagePayload 对齐)。 */
export interface PromptImage {
  /** base64 编码(无 `data:<mime>;base64,` 前缀)。 */
  data: string;
  /** MIME 类型(image/png | image/jpeg | image/webp | image/gif)。 */
  mimeType: string;
}

/** 排队中的用户消息(回合进行中提交,回合结束自动续跑)。 */
export interface QueuedMessage {
  id: number;
  text: string;
  /** 随消息排队的图片附件(有图时一并续跑,避免静默丢弃)。 */
  images?: PromptImage[];
}

export interface PermissionState {
  requestId: number;
  sessionId: string;
  title: string;
  /** ACP `PermissionOption` 原样透传,键为 camelCase `optionId`。 */
  options: { optionId: string; name: string; kind?: string }[];
}

/** 侧栏「任务会话」条目:活动会话的运行态快照。 */
export interface SessionListItem {
  id: string;
  busy: boolean;
  queued: number;
  title: string;
}

/** session_start 应答(与 commands.rs `SessionStartInfo` 对齐):实际工作目录 +
 * 是否走默认工作区(cwd 未指定 → `<home>/Documents/QidiWork`)。
 * `fallback_to_temp` = 默认工作区创建失败已回退 %TEMP%(提示用户)。 */
interface SessionStartInfo {
  session_id: string;
  cwd: string;
  default_workspace: boolean;
  fallback_to_temp: boolean;
}

interface AcpEvent {
  type: string;
  session_id?: string;
  update?: { sessionUpdate?: string; content?: { text?: string }; toolCallId?: string; title?: string; status?: string; [k: string]: unknown };
  request_id?: number;
  /**
   * 桥实例代次(permission_request / permission_cancelled 携带)。
   * 重连会产生新桥;旧实例的迟到权限事件必须按代次丢弃(体检 P1-1)。
   */
  generation?: number;
  tool_call?: { title?: string };
  /** 桥原样透传的 ACP `PermissionOption`,键为 camelCase `optionId`。 */
  options?: { optionId: string; name: string; kind?: string }[];
  stop_reason?: string;
  /**
   * permission_cancelled 事件:权限失效原因(bridge_restart | turn_ended | timeout)。
   * 带上 request_id 时只失效该条(超时);不带表示整会话失效。
   */
  reason?: string;
  session_restored?: never;
  error?: string;
  /** turn_usage 事件:session/prompt 应答 _meta 原样透传(桥层) */
  meta?: unknown;
  /** prompt_budget_exceeded 事件:任务运行预算到期(仅提醒,不终止) */
  budget_secs?: number;
  /** usage_update 事件:回合中运行态用量快照(桥层转发,覆盖式不累加) */
  input_tokens?: number;
  output_tokens?: number;
  model_calls?: number;
  num_turns?: number;
  /** model_state 事件:内核 SessionModelState 原样透传(桥层) */
  state?: unknown;
  /** queue_lagged 事件:展示流拥堵时丢弃的帧数(桥层回灌) */
  dropped?: number;
}

/** 思考强度档位(内核 meta.reasoningEfforts 单元素;id=菜单键,value=线上规范值)。 */
export interface ModelEffortOption {
  id: string;
  value: string;
  label: string;
  description?: string;
  default?: boolean;
}

/** 可选模型(内核 SessionModelState.availableModels 单元素 + 扩展 meta)。 */
export interface ModelInfo {
  modelId: string;
  name: string;
  /** 内核 meta.supportsReasoningEffort(缺省 false)。 */
  supportsReasoningEffort: boolean;
  /** 内核 meta.reasoningEfforts(档位菜单;空数组=不支持/未提供)。 */
  reasoningEfforts: ModelEffortOption[];
  /** 内核 meta.reasoningEffort(当前档位;"" = 未设置)。 */
  reasoningEffort: string;
}

/** 会话模型状态(session/new|load 应答的 models 字段,内核原样)。 */
export interface ModelState {
  currentModelId: string;
  availableModels: ModelInfo[];
}

/** 解析单个档位选项(内核序列化为对象;兼容 bare canonical string 形态)。 */
function parseEffortOption(raw: unknown): ModelEffortOption | null {
  if (typeof raw === "string") {
    return raw ? { id: raw, value: raw, label: raw } : null;
  }
  if (!raw || typeof raw !== "object") return null;
  const o = raw as {
    id?: unknown;
    value?: unknown;
    label?: unknown;
    description?: unknown;
    default?: unknown;
  };
  const value = typeof o.value === "string" ? o.value : "";
  if (!value) return null;
  const id = typeof o.id === "string" && o.id ? o.id : value;
  const label = typeof o.label === "string" && o.label ? o.label : id;
  const opt: ModelEffortOption = { id, value, label };
  if (typeof o.description === "string") opt.description = o.description;
  if (o.default === true) opt.default = true;
  return opt;
}

/** 内核未下发档位清单时的内置菜单(与 cf-pager EFFORT_LEVELS 同源,顺序一致)。 */
const BUILTIN_EFFORT_OPTIONS: ModelEffortOption[] = [
  { id: "xhigh", value: "xhigh", label: "极高" },
  { id: "high", value: "high", label: "高" },
  { id: "medium", value: "medium", label: "中" },
  { id: "low", value: "low", label: "低" },
];

/** 解析单个模型(含内核扩展 meta:ACP `ModelInfo.meta` 线上键为 `_meta`)。 */
function parseModelInfo(raw: unknown): ModelInfo {
  const mm = (raw ?? {}) as { modelId?: unknown; name?: unknown; _meta?: unknown };
  const modelId = String(mm.modelId ?? "");
  const name = typeof mm.name === "string" && mm.name ? mm.name : modelId;
  const meta =
    mm._meta && typeof mm._meta === "object" ? (mm._meta as Record<string, unknown>) : {};
  const supportsReasoningEffort = meta.supportsReasoningEffort === true;
  const reasoningEfforts = Array.isArray(meta.reasoningEfforts)
    ? meta.reasoningEfforts
        .map(parseEffortOption)
        .filter((o): o is ModelEffortOption => !!o)
    : [];
  return {
    modelId,
    name,
    supportsReasoningEffort,
    // 支持但服务端没给清单 → 用内置档位,与 TUI 的回落规则一致;
    // 否则下拉因清单为空而隐藏,用户看不到任何入口。
    reasoningEfforts:
      supportsReasoningEffort && !reasoningEfforts.length
        ? BUILTIN_EFFORT_OPTIONS
        : reasoningEfforts,
    reasoningEffort: typeof meta.reasoningEffort === "string" ? meta.reasoningEffort : "",
  };
}

/** 宽松解析内核模型状态(字段缺失/形态异常一律降级为 null,不抛错)。 */
export function parseModelState(v: unknown): ModelState | null {
  if (!v || typeof v !== "object") return null;
  const o = v as { currentModelId?: unknown; availableModels?: unknown };
  const current = typeof o.currentModelId === "string" ? o.currentModelId : "";
  const available = Array.isArray(o.availableModels)
    ? o.availableModels.map(parseModelInfo).filter((m) => m.modelId)
    : [];
  if (!current && !available.length) return null;
  return { currentModelId: current, availableModels: available };
}

/** 内核 chat_history.jsonl 单条原始消息(Anthropic 消息格式)。 */
interface RawTranscriptMessage {
  type?: string;
  content?: unknown;
  summary?: unknown;
  tool_calls?: unknown;
  [k: string]: unknown;
}

/** transcript 命令返回页(字段名与 Rust 结构一致,serde snake_case)。 */
interface TranscriptPage {
  messages: RawTranscriptMessage[];
  total_messages: number;
  truncated: boolean;
  missing: boolean;
  loaded_upto: number;
  size_bytes: number;
}

/** 单会话回放状态(折叠横幅 + 翻页游标)。 */
export interface ReplayState {
  /** 该会话的工作目录(定位内核转录文件所需) */
  cwd: string;
  /** summary.json 报告的消息总数(横幅「共 N 条」) */
  total: number;
  /** 已回放进转录区的条数 */
  loaded: number;
  /** 当前最早已加载行的全局行号(0 = 已到文件头) */
  earliest: number;
  /** 前面已无更多历史(横幅消失) */
  fullyLoaded: boolean;
  /** 正在拉取更早消息 */
  loading: boolean;
  /** 会话文件字节数(>10MB 时「加载全部」先确认) */
  sizeBytes: number;
}

/** 单会话桶:界面转录 + 回合状态 + 排队消息。 */
interface SessionBucket {
  id: string;
  messages: ChatMessage[];
  busy: boolean;
  queue: QueuedMessage[];
  /** 「立即插入」已请求取消:turn(cancelled) 到达时保留队列并直接续跑 */
  flushing: boolean;
  /** 首条 prompt 已回写标题(恢复的会话为 true,不覆盖登记簿) */
  titleRecorded: boolean;
  title: string;
  /** 待挂载的回合用量(turn_usage 先于 turn_completed 到达) */
  pendingUsage: UsageInfo | null;
  /** 回合中运行态用量快照(usage_update 流式覆盖;回合末权威值到达即清场) */
  runningUsage: UsageInfo | null;
  /** 会话累计用量(token/成本/模型清单) */
  usage: SessionUsage;
  /** 内核报告的模型状态(未拿到前为 null,状态栏降级用到合上报) */
  modelState: ModelState | null;
  /** 续接/崩溃恢复时的历史回放状态(未回放为 null) */
  replay: ReplayState | null;
  /** 本会话最近一次回合失败原因(默认空串;回合错误可见,避免多会话串扰) */
  lastError: string;
}

const buckets = ref<Record<string, SessionBucket>>({});
const activeId = ref<string>("");
/** 最近一次成功新建的会话 id(仅 startSession 写入;恢复/切换不动)。 */
const lastCreatedSessionId = ref<string>("");
const connected = ref(false);
/** 恢复超时竞态墓碑:前端 pending 匹配 session_restored/session_restore_failed,
 * 迟到的不匹配事件整体忽略,不切活动会话、不建桶、不回放、不同步工作区。 */
const pendingRestore = ref<{ id: string; canceled: boolean } | null>(null);
let messageId = 0;
let listenersBound = false;

/** 权限请求 FIFO:多会话并发审批时排队展示,不互相覆盖。 */
const permissionQueue = ref<PermissionState[]>([]);

/** 删除在途 / 已删除的会话 id:界面据此中止准备、堵住新发送与迟到事件。 */
const deletingSessionIds = ref<Set<string>>(new Set());
const removedSessionIds = ref<Set<string>>(new Set());

/** 已见过的桥实例代次(只增不减):旧桥的迟到事件一律丢弃。 */
let bridgeGeneration = 0;

/** 是否存在任一会话在跑回合(含后台会话)。设置页重启内核的门禁必须
 * 看全部 bucket,只看当前会话会误杀后台任务(体检 P0-2)。 */
function anyBucketBusy(): boolean {
  return Object.values(buckets.value).some((b) => b.busy);
}

/** 同 id 删除去重:在途即复用同一 promise,绝不重复请求后端。 */
const deleteInFlight = new Map<string, Promise<string>>();

/** 会话是否正在删除或已删除(空 id 的兜底桶不参与生命周期)。 */
function isSessionBlocked(id: string | undefined | null): boolean {
  return !!id && (deletingSessionIds.value.has(id) || removedSessionIds.value.has(id));
}

/** 会话创建前的系统提示(如自动连接失败):暂存,首个桶创建时补挂。 */
let pendingSystem: ChatMessage[] = [];

function newSystemMessage(content: string): ChatMessage {
  return { id: ++messageId, role: "system", content, toolCalls: [], done: true };
}

function ensureBucket(id: string): SessionBucket {
  if (!buckets.value[id]) {
    buckets.value[id] = {
      id,
      messages: [],
      busy: false,
      queue: [],
      flushing: false,
      titleRecorded: false,
      title: "",
      pendingUsage: null,
      runningUsage: null,
      usage: emptySessionUsage(),
      modelState: null,
      replay: null,
      lastError: "",
    };
    // 先建桶再补挂暂存消息,保证响应式(读回代理再改)
    const bucket = buckets.value[id]!;
    if (pendingSystem.length) {
      bucket.messages.push(...pendingSystem);
      pendingSystem = [];
    }
  }
  return buckets.value[id]!;
}

function bucketOf(id: string | undefined | null): SessionBucket | null {
  if (!id) return null;
  return buckets.value[id] ?? null;
}

function activeBucket(): SessionBucket | null {
  return bucketOf(activeId.value);
}

/** 指定会话的系统提示(进对应桶的转录)。 */
function pushBucketSystem(bucket: SessionBucket, text: string): void {
  bucket.messages.push(newSystemMessage(text));
}

/** 全局系统提示:进当前活动会话;无会话时暂存,待首个会话创建补挂。 */
export function pushSystem(text: string): void {
  const bucket = activeBucket();
  if (bucket) {
    pushBucketSystem(bucket, text);
  } else {
    pendingSystem.push(newSystemMessage(text));
  }
}

/** 权限相关提示只落请求所属会话:删除中/已删除不提示,也不串写到当前视图。 */
function pushPermissionNotice(sessionId: string, text: string): void {
  if (isSessionBlocked(sessionId)) return;
  const bucket = bucketOf(sessionId);
  if (bucket) pushBucketSystem(bucket, text);
  else if (!sessionId || sessionId === activeId.value) pushSystem(text);
}

/**
 * 当前流式 assistant 消息:**跳过系统提示**往前找。
 *
 * 流式回合中途可能插入系统消息(权限失效通知/错误提示等);若按"最后一条"
 * 判断,后续 chunk 会另起一条 assistant 消息,把一次回复拆成两段(体检 P2)。
 * 用户消息/已完成回复仍然阻断:它们意味着新回合,不能续写。
 */
function activeAssistantMessage(bucket: SessionBucket) {
  for (let i = bucket.messages.length - 1; i >= 0; i--) {
    const message = bucket.messages[i]!;
    if (message.role === "system") continue;
    return message.role === "assistant" && !message.done ? message : null;
  }
  return null;
}

function pushAssistantChunk(bucket: SessionBucket, text: string) {
  const last = activeAssistantMessage(bucket);
  if (last) {
    last.content += text;
  } else {
    bucket.messages.push({
      id: ++messageId,
      role: "assistant",
      content: text,
      thought: "",
      toolCalls: [],
      done: false,
    });
  }
}

/** 思考过程流式累积(agent_thought_chunk)。 */
function pushThoughtChunk(bucket: SessionBucket, text: string): void {
  const last = activeAssistantMessage(bucket);
  if (last) {
    last.thought = (last.thought ?? "") + text;
  } else {
    bucket.messages.push({
      id: ++messageId,
      role: "assistant",
      content: "",
      thought: text,
      toolCalls: [],
      done: false,
    });
  }
}

/** 最近一条 assistant 消息(跳过系统提示);工具调用沿用原归属语义(含已完成)。 */
function lastAssistantMessage(bucket: SessionBucket) {
  for (let i = bucket.messages.length - 1; i >= 0; i--) {
    const message = bucket.messages[i]!;
    if (message.role === "system") continue;
    return message.role === "assistant" ? message : null;
  }
  return null;
}

function upsertToolCall(bucket: SessionBucket, update: NonNullable<AcpEvent["update"]>) {
  // 流中间的 system 提示不能导致工具调用更新丢失
  const last = lastAssistantMessage(bucket);
  if (!last) return;
  const id = String(update.toolCallId ?? update.title ?? "tool");
  const title = String(update.title ?? "工具调用");
  const status = String(update.status ?? "pending");
  const existing = last.toolCalls.find((t) => t.toolCallId === id);
  if (existing) {
    existing.title = title;
    existing.status = status;
    existing.raw = update;
  } else {
    last.toolCalls.push({ toolCallId: id, title, status, raw: update });
  }
}

// ------------------------------------------------------- 会话转录回放(R5) --
//
// 续接(session_resume)/ 崩溃恢复(agent_recover)成功后,内核只在自身侧续接
// 上下文,界面默认从新消息开始。这里直读内核会话文件回放最近若干条,并把更早
// 消息折叠成顶部横幅(需要时「加载全部」)。一切失败静默降级,不阻断续接。

/** 续接时回放的尾部条数。 */
const REPLAY_TAIL_LIMIT = 50;
/** 「加载全部」前的大文件确认阈值(10MB)。 */
const REPLAY_CONFIRM_BYTES = 10 * 1024 * 1024;

/** session_id → cwd 缓存(登记簿字段;回放定位文件所需)。 */
const sessionCwd = new Map<string, string>();

/** session_id → 绑定的办公任务工作区名(登记簿 task 字段;产物面板同步所需)。 */
const sessionTask = new Map<string, string>();

/** 登记某会话的 cwd(续接点击处已知,免去额外拉取)。 */
export function rememberSessionCwd(id: string, cwd: string): void {
  // 已删除会话不再接受登记:迟到快照不得重建缓存
  if (!id || !cwd || removedSessionIds.value.has(id)) return;
  sessionCwd.set(id, cwd);
}

/** 登记某会话的办公工作区绑定(新建/续接点击处已知,免去额外拉取)。 */
export function rememberSessionBinding(id: string, task?: string | null): void {
  if (!id || !task || removedSessionIds.value.has(id)) return;
  sessionTask.set(id, task);
}

/** 恢复超时竞态墓碑:取消当前 pending(sessionId 匹配才置 canceled,不清空 pending,
 * 由随后的 session_restored 事件清空)。超时/失败时由调用方调用。 */
export function cancelSessionResume(sessionId: string): void {
  if (pendingRestore.value && pendingRestore.value.id === sessionId) {
    pendingRestore.value.canceled = true;
  }
}

/** 发起会话续接:先立前端 pending 墓碑再 invoke session_resume,确保任何
 * session_restored 事件都必须匹配本次请求;IPC 失败则取消墓碑后原样抛出。 */
export async function beginSessionResume(sessionId: string): Promise<void> {
  pendingRestore.value = { id: sessionId, canceled: false };
  try {
    await invoke("session_resume", { sessionId });
  } catch (e) {
    cancelSessionResume(sessionId);
    throw e;
  }
}

/** 登记簿整表加载一次(并发去重:崩溃恢复会同时抛多个 session_restored)。 */
let registryLoading: Promise<void> | null = null;
async function ensureRegistryLoaded(): Promise<void> {
  if (!registryLoading) {
    registryLoading = (async () => {
      try {
        const list = await invoke<
          { session_id: string; cwd: string; task?: string | null }[]
        >("sessions_history");
        for (const h of list) {
          // await 边界:已删除会话的迟到快照不得重建 cwd/绑定缓存
          if (removedSessionIds.value.has(h.session_id)) continue;
          sessionCwd.set(h.session_id, h.cwd);
          if (h.task) sessionTask.set(h.session_id, h.task);
        }
      } catch {
        /* 登记簿读取失败:回放/绑定同步降级为不可用 */
      } finally {
        registryLoading = null;
      }
    })();
  }
  await registryLoading;
}

/** 取会话 cwd:先查缓存,未命中则拉一次登记簿(失败静默,回退 null)。 */
async function cwdFor(id: string): Promise<string | null> {
  if (!id || removedSessionIds.value.has(id)) return null;
  const cached = sessionCwd.get(id);
  if (cached) return cached;
  await ensureRegistryLoaded();
  if (removedSessionIds.value.has(id)) return null;
  return sessionCwd.get(id) ?? null;
}

/** 取会话绑定的办公工作区名:先查缓存,未命中则拉一次登记簿(失败静默)。 */
async function taskFor(id: string): Promise<string | null> {
  if (!id || removedSessionIds.value.has(id)) return null;
  const cached = sessionTask.get(id);
  if (cached) return cached;
  await ensureRegistryLoaded();
  if (removedSessionIds.value.has(id)) return null;
  return sessionTask.get(id) ?? null;
}

/** 活动会话切换时:按登记簿绑定把产物面板切到该会话的工作区(会话 → 面板
 * 单向同步)。无绑定/读取失败保持现状,不打扰用户当前视图。 */
async function syncWorkspaceForSession(id: string): Promise<void> {
  if (!id || isSessionBlocked(id)) return;
  try {
    const task = await taskFor(id);
    // await 边界:已删/已切走时不得回调,避免旧任务的同步抢走新视图
    if (!task || activeId.value !== id || isSessionBlocked(id)) return;
    await switchTask(task);
  } catch {
    /* 面板同步失败:保持现状,不阻断会话切换 */
  }
}

/** 内核原始消息抽取纯文本(user 的 content 可能是 content-blocks 数组)。 */
function rawText(raw: RawTranscriptMessage): string {
  const c = raw.content;
  if (typeof c === "string") return c;
  if (Array.isArray(c)) {
    const parts: string[] = [];
    for (const block of c) {
      if (!block || typeof block !== "object") continue;
      const b = block as { type?: string; text?: unknown };
      if (b.type === "text" && typeof b.text === "string") parts.push(b.text);
    }
    return parts.join("");
  }
  return "";
}

/** 内核原始消息 → 前端 ChatMessage。
 * 只回放 user/assistant(system/reasoning/tool_result 等内部类型跳过,避免刷屏);
 * 纯工具调用的 assistant 回合渲染为一行工具摘要,不重建权限管道。 */
function rawToChatMessage(raw: RawTranscriptMessage): ChatMessage | null {
  const role = raw.type;
  if (role !== "user" && role !== "assistant") return null;
  const content = rawText(raw);
  if (!content.trim()) {
    if (role === "assistant" && Array.isArray(raw.tool_calls) && raw.tool_calls.length) {
      const names = raw.tool_calls
        .map((t) => String((t as { name?: unknown })?.name ?? "工具"))
        .join("、");
      return {
        id: ++messageId,
        role,
        content: `🔧 调用工具:${names}`,
        toolCalls: [],
        done: true,
        replay: true,
      };
    }
    return null;
  }
  return { id: ++messageId, role, content, toolCalls: [], done: true, replay: true };
}

/** 把原始消息数组转成可渲染的 ChatMessage 列表(过滤掉跳过的类型)。 */
function toReplayMessages(raws: RawTranscriptMessage[]): ChatMessage[] {
  const out: ChatMessage[] = [];
  for (const raw of raws) {
    const m = rawToChatMessage(raw);
    if (m) out.push(m);
  }
  return out;
}

/** 回放目标是否仍有效(桶仍在册且未被删除):await 边界用来丢弃迟到结果。 */
function isReplayTargetValid(bucket: SessionBucket): boolean {
  return bucketOf(bucket.id) === bucket && !isSessionBlocked(bucket.id);
}

/** 回放某会话最近若干条历史(续接/恢复成功后调用,失败静默降级)。 */
async function injectReplay(bucket: SessionBucket, cwd: string): Promise<void> {
  let page: TranscriptPage;
  try {
    page = await invoke<TranscriptPage>("session_transcript_tail", {
      sessionId: bucket.id,
      cwd,
      limit: REPLAY_TAIL_LIMIT,
    });
  } catch (e) {
    if (isReplayTargetValid(bucket)) pushBucketSystem(bucket, `历史消息回放不可用:${String(e)}`);
    return;
  }
  // await 边界:会话已被删/换桶则丢弃回放结果,不复活转录
  if (!isReplayTargetValid(bucket)) return;
  const msgs = toReplayMessages(page.messages ?? []);
  if (page.missing || !msgs.length) {
    pushBucketSystem(
      bucket,
      `会话 ${bucket.id} 已恢复(未找到可回放的历史记录,本次界面从新消息开始)。`,
    );
    return;
  }
  // 回放消息按原顺序置于转录区顶部,再补一条分界提示
  bucket.messages = msgs.concat(bucket.messages);
  bucket.replay = {
    cwd,
    total: page.total_messages,
    // 「已加载最近 N 条」按窗口内加载的原始消息数计(与 limit 对齐;内部类型
    // 不渲染,故可见气泡数可能少于 N)
    loaded: page.messages.length,
    earliest: page.loaded_upto,
    fullyLoaded: page.loaded_upto === 0,
    loading: false,
    sizeBytes: page.size_bytes,
  };
  pushBucketSystem(
    bucket,
    `已回放该会话最近 ${page.messages.length} 条历史消息(历史上下文已在内核侧续接)。`,
  );
}

/** 续接/恢复成功后:解析 cwd 并回放(无 cwd 时降级为提示)。 */
async function replayRestored(bucket: SessionBucket): Promise<void> {
  const cwd = await cwdFor(bucket.id);
  if (!isReplayTargetValid(bucket)) return;
  if (!cwd) {
    pushBucketSystem(
      bucket,
      `会话 ${bucket.id} 已恢复(历史上下文已在内核侧续接;本次界面从新消息开始)。`,
    );
    return;
  }
  await injectReplay(bucket, cwd);
}

/** 「加载全部」:一次拉齐当前窗口之前的全部历史,并序合并到转录区顶部。
 * 拉齐后横幅消失(fullyLoaded);>10MB 的文件确认在组件层先做。 */
export async function loadEarlierMessages(): Promise<void> {
  const bucket = activeBucket();
  const r = bucket?.replay;
  if (!bucket || !r || r.loading || r.fullyLoaded) return;
  if (r.earliest <= 0) {
    r.fullyLoaded = true;
    return;
  }
  r.loading = true;
  try {
    const page = await invoke<TranscriptPage>("session_transcript_earlier", {
      sessionId: bucket.id,
      cwd: r.cwd,
      before: r.earliest,
      limit: r.earliest,
    });
    // await 边界:会话已被删/换桶则丢弃结果(不与 activeBucket 的 r 混写)
    if (!isReplayTargetValid(bucket)) return;
    const msgs = toReplayMessages(page.messages ?? []);
    bucket.messages = msgs.concat(bucket.messages);
    r.loaded += page.messages.length;
    r.earliest = page.loaded_upto;
    r.fullyLoaded = true;
  } catch (e) {
    if (isReplayTargetValid(bucket)) pushBucketSystem(bucket, `加载更早消息失败:${String(e)}`);
  } finally {
    r.loading = false;
  }
}

/** 会话文件是否超过「加载全部」确认阈值。 */
export function replayNeedsConfirm(): boolean {
  const r = activeBucket()?.replay;
  return !!r && r.sizeBytes > REPLAY_CONFIRM_BYTES;
}

async function onAcpEvent(ev: AcpEvent) {
  // 已删除会话的迟到事件(恢复/权限/模型/费用/错误/回放)一律丢弃,防止复活。
  if (ev.session_id && removedSessionIds.value.has(ev.session_id)) return;
  // 桥代次隔离(体检 P1-1/P1-3):重连后旧桥实例的迟到事件一律丢弃。
  // 后端转发任务在 await 返回后、处理/发射前校验代次,并在每条事件上附带
  // 代次;这里再做一层单调水位防御,更小的即陈旧。
  if (typeof ev.generation === "number") {
    if (ev.generation < bridgeGeneration) return;
    bridgeGeneration = ev.generation;
  }
  switch (ev.type) {
    case "session_update": {
      // 事件按 session_id 入桶:后台会话的流式更新持续累积,切回可见
      const bucket = bucketOf(ev.session_id);
      if (!bucket) break;
      if (ev.update?.sessionUpdate === "agent_message_chunk") {
        pushAssistantChunk(bucket, ev.update.content?.text ?? "");
      } else if (ev.update?.sessionUpdate === "agent_thought_chunk") {
        // 思考过程可见(P2 反馈):用户能看到推理与数据来源,方向不对可及时中止
        pushThoughtChunk(bucket, ev.update.content?.text ?? "");
      } else if (ev.update?.sessionUpdate === "tool_call" || ev.update?.sessionUpdate === "tool_call_update") {
        upsertToolCall(bucket, ev.update);
      }
      // plan 等其余更新类型 M4 暂不渲染
      break;
    }
    case "permission_request": {
      const request: PermissionState = {
        requestId: ev.request_id ?? 0,
        sessionId: ev.session_id ?? "",
        title: ev.tool_call?.title ?? "agent 请求权限",
        options: ev.options ?? [],
      };
      // 删除中的请求入队保留(删除失败后重新可见),但不可显示/应答,也不提醒。
      permissionQueue.value.push(request);
      if (isPermissionVisible(request) && !isWindowFocused()) {
        // 失焦时系统提醒,办公用户切走窗口也不错过审批(P2);同 title 节流
        notifyThrottled(request.title, "QIDI 办公工作台", "等待权限审批,点击窗口处理。");
      }
      break;
    }
    case "permission_cancelled": {
      // 权限失效上行:桥重启(agent 退出)/回合终止/超时后旧条目已无法应答,本地必须清掉(否则僵尸对话框)。
      // 带 request_id(超时)→ 只移除那一条;
      // 不带(bridge_restart | turn_ended)→ 整会话权限失效。
      // **不得在这里解除 busy/flushing**(体检 P1-1):回合的结束必须由
      // TurnCompleted 统一收尾,否则 permission_cancelled 先到会把「立即插入」
      // 队列在 cancelled 完成事件到达前清空,排队消息凭空消失。
      const sid = ev.session_id ?? "";
      const rid = ev.request_id;
      permissionQueue.value = permissionQueue.value.filter((p) =>
        rid === undefined ? p.sessionId !== sid : !(p.sessionId === sid && p.requestId === rid)
      );
      // 删除中/已删除不提示:失效是删除的预期结果,不能把错误写进当前视图
      pushPermissionNotice(sid, `权限已失效：${ev.reason ?? "unknown"}`);
      break;
    }
    case "usage_update": {
      // 回合中运行态用量:每次 model call 一帧,覆盖式替换(绝不累加);
      // 只服务 busy 桶(回合进行中),回合末权威 turn_usage 到达即清场。
      const bucket = bucketOf(ev.session_id);
      if (!bucket || !bucket.busy) break;
      bucket.runningUsage = {
        inputTokens: ev.input_tokens ?? 0,
        outputTokens: ev.output_tokens ?? 0,
        totalTokens: (ev.input_tokens ?? 0) + (ev.output_tokens ?? 0),
        modelCalls: ev.model_calls ?? 0,
        costUsdTicks: null,
        costPartial: false,
        incomplete: false,
        turns: ev.num_turns ?? 0,
        models: [],
      };
      break;
    }
    case "turn_usage": {
      // 回合用量:先暂存桶上,turn_completed 时挂到刚完成的 assistant
      // 消息并累加进会话累计(桥层保证 usage 先于 completed 发出)
      const bucket = bucketOf(ev.session_id);
      if (!bucket) break;
      bucket.pendingUsage = parseUsageMeta(ev.meta);
      bucket.runningUsage = null;
      break;
    }
    case "turn_completed": {
      const bucket = bucketOf(ev.session_id);
      if (!bucket) break;
      bucket.busy = false;
      const wasFlushing = bucket.flushing;
      bucket.flushing = false;
      {
        const last = bucket.messages[bucket.messages.length - 1];
        if (last && last.role === "assistant") {
          last.done = true;
          if (bucket.pendingUsage) last.usage = bucket.pendingUsage;
        }
        accumulateUsage(bucket.usage, bucket.pendingUsage);
        bucket.pendingUsage = null;
        // 回合末权威 turn_usage 接管:清掉运行态快照,防流式值滞留
        bucket.runningUsage = null;
      }
      // 删除在途:只落完成态与费用(失败后不永挂 busy),不续跑、不提示、不改视图。
      if (isSessionBlocked(bucket.id)) break;
      const reason = ev.stop_reason ?? "";
      if (reason.startsWith("error:")) {
        // 回合错误可见:在 isSessionBlocked 检查之后,写入所属桶的 lastError,
        // 并补一条可见 system 消息(至少含原始 stop_reason),不再用全局 lastError。
        bucket.lastError = reason;
        pushBucketSystem(bucket, `任务出错:${reason}`);
        if (!isWindowFocused()) {
          // 出错恰是最需要召回的场景(k3 审计),失焦必通知
          notify("QIDI 办公工作台", "任务出错,点击窗口查看详情。");
        }
      } else if (reason === "cancelled" || reason === "rejected") {
        if (wasFlushing) {
          // 「立即插入」的取消:队列是用户意图,保留并立即续跑
          drain(bucket);
          break;
        }
        // 用户主动中止:连同排队消息一起清空,避免中止后突然续跑
        if (bucket.queue.length) {
          const n = bucket.queue.length;
          bucket.queue = [];
          pushBucketSystem(bucket, `已中止任务,并清空 ${n} 条排队消息。`);
        }
        break;
      } else if (!isWindowFocused()) {
        // 失焦时系统提醒任务完成(P2)
        notify("QIDI 办公工作台", "任务已完成,点击窗口查看结果。");
      }
      drain(bucket);
      break;
    }
    case "prompt_budget_exceeded": {
      // T5a:任务运行预算到期——仅提醒,不终止;回合继续在后台跑。
      // 写入所属会话可见 system 提醒,保持 busy,不改变回合完成逻辑。
      const bucket = bucketOf(ev.session_id);
      if (!bucket) break;
      const mins = Math.round((ev.budget_secs ?? 0) / 60);
      pushBucketSystem(
        bucket,
        `任务有效运行时间已超过 ${mins} 分钟预算,仍在后台继续执行。可点停止取消。`,
      );
      if (!isWindowFocused()) {
        notify("QIDI 办公工作台", `任务已超 ${mins} 分钟预算,仍在后台执行。`);
      }
      break;
    }
    case "disconnected":
      connected.value = false;
      // 全部桶停表;队列随连接失效清空(重连后续跑旧队列语义不明,宁缺)
      for (const b of Object.values(buckets.value)) {
        b.busy = false;
        b.flushing = false;
        b.queue = [];
        b.pendingUsage = null;
        b.runningUsage = null;
      }
      permissionQueue.value = [];
      {
        const bucket = activeBucket();
        pushBucketSystem(
          bucket ?? ensurePlaceholder(),
          "助手连接已断开，请点击底部「重新连接」；当前任务已中断，排队未发送的消息已清空，输入框草稿仍保留。",
        );
      }
      break;
    case "model_state": {
      const bucket = bucketOf(ev.session_id);
      const st = parseModelState(ev.state);
      if (bucket && st) bucket.modelState = st;
      break;
    }
    case "session_restored": {
      const id = ev.session_id;
      if (!id) break;
      // 恢复超时竞态墓碑:有 pending 时只处理匹配事件;匹配但已取消 → 忽略并清空;
      // 匹配且未取消 → 正常处理并清空;不匹配 → 忽略整个事件(不切会话/不建桶/
      // 不回放/不同步工作区),防迟到事件抢走当前会话。
      if (pendingRestore.value) {
        if (pendingRestore.value.id !== id) break;
        if (pendingRestore.value.canceled) {
          pendingRestore.value = null;
          break;
        }
        pendingRestore.value = null;
      }
      // 删除中/已删除不复活:不建桶、不切视图、不回放
      if (isSessionBlocked(id)) break;
      const existing = bucketOf(id);
      const bucket = ensureBucket(id);
      activeId.value = id;
      connected.value = true;
      // 恢复的会话标题已在登记簿里,首条 prompt 不覆盖
      bucket.titleRecorded = true;
      if (!existing) {
        // 新恢复的会话:回放最近历史(续接/崩溃恢复同一路径;失败静默降级)
        void replayRestored(bucket);
      }
      // 重连换桥后模型缓存是新的:补查一次,状态栏不空窗
      void refreshModelState(id);
      // 续接/恢复后按登记簿还原绑定,产物面板跟着会话走(无绑定保持现状)
      void syncWorkspaceForSession(id);
      // 桶已存在(切回活动会话)时不重放提示、不清转录,保留实时流
      break;
    }
    case "session_restore_failed": {
      // 匹配 pending 时清空墓碑;非匹配不清空(不误清另一会话的恢复)。
      if (pendingRestore.value && pendingRestore.value.id === ev.session_id) {
        pendingRestore.value = null;
      }
      const bucket = bucketOf(ev.session_id);
      const text = `会话 ${ev.session_id} 恢复失败:${ev.error ?? "未知原因"}`;
      if (bucket) pushBucketSystem(bucket, text);
      // 删除中/已删除目标不落当前视图(异步错误不能串到别的会话)
      else if (!isSessionBlocked(ev.session_id)) pushSystem(text);
      break;
    }
    case "queue_lagged": {
      // 展示流拥堵(桥转发任务滞后超容量丢帧,P0-2):丢 TurnUsage 仅缺用量
      // chip,丢 TurnCompleted 会让 busy 卡住。对正在跑的会话给系统提示。
      // 不做自动探活(ACP 无 status RPC,方案审计裁决);用户可用现有「中止」
      // 恢复(按钮在 busy 时即显示,无需额外接线)。
      const text = "⚠ 事件流拥堵，任务状态可能不同步";
      const busyBuckets = Object.values(buckets.value).filter(
        (b) => b.busy && b.id !== "" && !isSessionBlocked(b.id),
      );
      if (busyBuckets.length) {
        for (const b of busyBuckets) pushBucketSystem(b, text);
      } else {
        pushSystem(text);
      }
      break;
    }
  }
}

/** disconnected 时可能尚无任何桶:借一个兜底桶承载提示,不进会话列表。 */
function ensurePlaceholder(): SessionBucket {
  return ensureBucket("");
}

/** 队列自动续跑:回合空闲且有排队消息时发出下一条(FIFO)。 */
function drain(bucket: SessionBucket): void {
  if (bucket.busy) return;
  // 删除中/已删除不自动续跑:排队消息留给用户手动决定
  if (isSessionBlocked(bucket.id) || bucketOf(bucket.id) !== bucket) return;
  const next = bucket.queue.shift();
  if (!next) return;
  void doSend(bucket, next.text, next.images ?? []);
}

/** 实际下发一条 prompt(前置:该会话空闲)。失败时置闲并提示,队列
 * 不自动续跑(下发失败通常是连接问题,续跑会连环失败刷屏)。 */
async function doSend(
  bucket: SessionBucket,
  text: string,
  images: PromptImage[] = [],
): Promise<boolean> {
  if (isSessionBlocked(bucket.id) || bucketOf(bucket.id) !== bucket) return false;
  // 回合错误可见:下发前清空本会话上一回合的失败原因
  bucket.lastError = "";
  // 无文本仅有图片时,转录区占位显示已发送图片数(避免空气泡)
  const display = text || (images.length ? `📎 已发送 ${images.length} 张图片` : "");
  bucket.messages.push({
    id: ++messageId,
    role: "user",
    content: display,
    toolCalls: [],
    done: true,
  });
  bucket.busy = true;
  try {
    await invoke("session_prompt", { sessionId: bucket.id, text, images });
    // IPC 已受理:即使期间被删也维持 true 返回;但不再写标题/提示、不复活桶
    if (isSessionBlocked(bucket.id) || bucketOf(bucket.id) !== bucket) return true;
    // 首条 prompt 截断记为会话标题(失败不影响任务下发)
    if (!bucket.titleRecorded) {
      bucket.titleRecorded = true;
      bucket.title = Array.from(text || display).slice(0, 40).join("");
      // 标题按字符截断,避免 emoji 代理对被切半(k3 审计次要项)
      void invoke("session_set_title", {
        sessionId: bucket.id,
        title: bucket.title,
      }).catch(() => {});
    }
    return true;
  } catch (e) {
    // 目标已删/删除中:只维护仍在册的桶,不写任何失败提示
    if (bucketOf(bucket.id) !== bucket) return false;
    bucket.busy = false;
    if (isSessionBlocked(bucket.id)) return false;
    pushBucketSystem(bucket, `任务发送失败，请重试：${String(e)}`);
    return false;
  }
}

/** 应用启动时调用一次:绑定事件监听并探测内核状态。 */
export async function initAgent(): Promise<void> {
  if (listenersBound) return;
  listenersBound = true;
  const unlisteners: UnlistenFn[] = [];
  try {
    // 启动早期 IPC 可能尚未就绪:绑定失败按短退避重试(体检 P2)。
    // 已绑定的监听在重试前先解绑,避免重复订阅把事件投递两次。
    for (let attempt = 1; ; attempt++) {
      try {
        unlisteners.push(
          await listen<AcpEvent>("acp-event", (e) => onAcpEvent(e.payload)),
        );
        unlisteners.push(
          await listen<{ code: number | null }>("agent-exit", () => {
            // 进程级退出由 acp-event/disconnected 表达;此处仅兜底标记
            connected.value = false;
          }),
        );
        break;
      } catch (e) {
        for (const unlisten of unlisteners.splice(0)) {
          try {
            unlisten();
          } catch {
            /* 已失效的句柄忽略 */
          }
        }
        if (attempt >= 3) throw e;
        await new Promise((resolve) => setTimeout(resolve, 200 * attempt));
      }
    }
  } catch (e) {
    // 彻底失败必须复位,否则一次瞬时故障会让事件通道永久缺失、无法重试。
    listenersBound = false;
    throw e;
  }
  void unlisteners; // 监听与应用同生命周期,无需解绑
  void initNotifyPermission(); // 失焦系统提醒的权限,启动时请求一次
}

/** 用户最近一次显式选择的工作目录:新建/自动开会话都默认复用它。 */
const LAST_CWD_KEY = "qidi.lastCwd";

/** 默认工作区目录名(与 Rust commands.rs 的 `DEFAULT_WORKSPACE_DIR` 对齐):
 * cwd 未指定时内核会话落到 `<home>/Documents/QidiWork`,故其绑定工作区名即此。 */
const DEFAULT_WORKSPACE_NAME = "QidiWork";

/** 会话绑定的办公工作区名取值策略:优先「当前工作区」(GUI 的工作区由
 * card.py 按 --task 创建,无独立创建入口,故以用户当前查看的工作区为首选);
 * 未选工作区时回退 cwd 目录名;cwd 也未指定时落到默认工作区 QidiWork——
 * 与内核 cwd 默认同源,默认会话因此同样完成 R6 绑定(task=QidiWork)。 */
function resolveOfficeTask(cwd: string | undefined): string | undefined {
  const current = currentWorkspaceName();
  if (current) return current;
  if (cwd) {
    const base = cwd.split(/[\\/]/).filter(Boolean).pop();
    if (base) return base;
  }
  return DEFAULT_WORKSPACE_NAME;
}

/** 新建任务会话(用户点「+ 新建任务」或首次发送)。回合进行中也可开
 * 新会话:各会话桶独立,后台会话继续跑。未显式传 cwd 时复用上次选择的
 * 目录;都没选过则由内核落到默认工作区 `<home>/Documents/QidiWork`
 * (v0.1.5.1 零摩擦:无需先选目录,直接开箱即用)。
 * 新建即绑定:会话创建成功后把 task=工作区名落进登记簿(后端 upsert),
 * 并让产物面板切到该工作区。 */
export async function startSession(cwd?: string): Promise<string> {
  const dir = cwd ?? localStorage.getItem(LAST_CWD_KEY) ?? undefined;
  const officeTask = resolveOfficeTask(dir);
  const info = await invoke<SessionStartInfo>("session_start", {
    cwd: dir ?? null,
    officeTask: officeTask ?? null,
  });
  const id = info.session_id;
  if (dir) localStorage.setItem(LAST_CWD_KEY, dir);
  const bucket = ensureBucket(id);
  activeId.value = id;
  lastCreatedSessionId.value = id;
  connected.value = true;
  if (officeTask) rememberSessionBinding(id, officeTask);
  rememberSessionCwd(id, info.cwd);
  if (info.fallback_to_temp) {
    pushBucketSystem(bucket, `默认保存位置不可用，暂存到 ${info.cwd}，请及时另存成果。`);
  }
  void refreshModelState(id);
  if (officeTask) void syncWorkspaceForSession(id);
  return id;
}

/** 拉取会话模型状态入桶(session/new|load 应答由桥缓存,事件与查询双通道
 * 以最后到达者为准)。失败静默:旧内核无此面时状态栏走降级显示。 */
export async function refreshModelState(id: string): Promise<void> {
  if (isSessionBlocked(id)) return;
  const bucket = bucketOf(id);
  if (!bucket) return;
  try {
    const st = parseModelState(await invoke("session_models", { sessionId: id }));
    // await 边界再校验:会话已被删/换桶时不得写回
    if (!st || bucketOf(id) !== bucket || isSessionBlocked(id)) return;
    bucket.modelState = st;
  } catch {
    /* 桥未就绪/旧内核/目标已删:保留现状 */
  }
}

/** 会话内热切换模型(不重启内核,后续回合生效)。结果写回本桶并系统提示。 */
export async function setModel(modelId: string): Promise<boolean> {
  const bucket = activeBucket();
  if (!bucket || !connected.value || isSessionBlocked(bucket.id)) return false;
  try {
    const st = parseModelState(
      await invoke("session_set_model", { sessionId: bucket.id, modelId }),
    );
    if (bucketOf(bucket.id) !== bucket || isSessionBlocked(bucket.id)) return false;
    if (!st) return false;
    bucket.modelState = st;
    const name = st.availableModels.find((m) => m.modelId === modelId)?.name || modelId;
    pushBucketSystem(bucket, `模型已切换为「${name}」,本会话后续回合生效。`);
    return true;
  } catch (e) {
    if (bucketOf(bucket.id) !== bucket || isSessionBlocked(bucket.id)) return false;
    pushBucketSystem(bucket, `模型切换失败:${String(e)}`);
    return false;
  }
}

/** 设置当前模型的思考强度档位(内核经 `_meta.reasoningEffort` 落库,后续回合生效)。
 * 与切换模型同一 RPC(session/set_model),仅多带 effort;结果写回本桶并系统提示。 */
export async function setEffort(effort: string): Promise<boolean> {
  const bucket = activeBucket();
  const modelId = bucket?.modelState?.currentModelId;
  if (!bucket || !modelId || !connected.value || isSessionBlocked(bucket.id)) return false;
  try {
    const st = parseModelState(
      await invoke("session_set_model", { sessionId: bucket.id, modelId, effort }),
    );
    if (bucketOf(bucket.id) !== bucket || isSessionBlocked(bucket.id)) return false;
    if (!st) return false;
    bucket.modelState = st;
    const label = st.availableModels.find((m) => m.modelId === modelId)?.reasoningEfforts.find((e) => e.value === effort)?.label ?? effort;
    pushBucketSystem(bucket, `思考强度已设为「${label}」,本会话后续回合生效。`);
    return true;
  } catch (e) {
    if (bucketOf(bucket.id) !== bucket || isSessionBlocked(bucket.id)) return false;
    pushBucketSystem(bucket, `思考强度设置失败:${String(e)}`);
    return false;
  }
}

/** 发送一条任务;无会话或已断线时自动开启(断线重发=重连,原契约);
 * 回合进行中进队列(qidicode 语义)。`images` 为随消息下发的图片附件
 * (无图传空数组);纯文本调用向后兼容(sendTask("…"))。 */
export async function sendTask(text: string, images: PromptImage[] = [], targetSessionId?: string): Promise<boolean> {
  const trimmed = text.trim();
  if (!trimmed && !images.length) return false;
  let id = targetSessionId ?? activeId.value;
  // 指定目标已删/删除中:直接拒绝,既不发送也不自动建会话
  if (targetSessionId && isSessionBlocked(targetSessionId)) return false;
  if (targetSessionId && !connected.value) return false;
  if (!connected.value || !bucketOf(id)) {
    if (targetSessionId) return false;
    try {
      id = await startSession();
    } catch (e) {
      pushSystem(`暂时无法连接助手，请重试：${String(e)}`);
      return false;
    }
  }
  if (isSessionBlocked(id)) return false;
  const bucket = bucketOf(id);
  if (!bucket) return false;
  if (bucket.busy) {
    bucket.queue.push({ id: ++messageId, text: trimmed, images });
    return true;
  }
  return doSend(bucket, trimmed, images);
}

/** 逐个注销某会话的待批权限(主动通知内核/桥层清挂起表)。失败静默:注销是
 * 尽力而为——条目可能本就已失效(桥重启/内核已取消),本地队列照清。 */
async function cancelPendingPermissions(sessionId: string): Promise<void> {
  const pending = permissionQueue.value.filter((p) => p.sessionId === sessionId);
  for (const p of pending) {
    try {
      await invoke("permission_cancel", { requestId: p.requestId });
    } catch {
      /* 已失效/桥未就绪:忽略,继续注销其余条目 */
    }
  }
}

export async function cancelTurn(): Promise<void> {
  const bucket = activeBucket();
  if (!bucket) return;
  await invoke("session_cancel", { sessionId: bucket.id });
  // 内核在会话取消时会把该会话挂起的 RPC 解析为 Cancelled(Owner-scoped
  // clear,cancel_running_task_tests.rs:395),但桥层挂起表仍需同步:先逐个
  // 主动注销(尽力而为),再清前端队列,避免两侧残留僵尸条目。
  await cancelPendingPermissions(bucket.id);
  permissionQueue.value = permissionQueue.value.filter((p) => p.sessionId !== bucket.id);
}

/** 「立即插入」(两次 Enter 的第二次):取消当前回合,队列立即续跑。
 * 当前空闲时等价于直接发出队首。 */
export function flushQueueNow(): void {
  const bucket = activeBucket();
  if (!bucket || !bucket.queue.length || isSessionBlocked(bucket.id)) return;
  if (bucket.busy) {
    bucket.flushing = true;
    void invoke("session_cancel", { sessionId: bucket.id }).catch(() => {
      bucket.flushing = false;
    });
  } else {
    drain(bucket);
  }
}

/** 撤回一条排队消息。 */
export function removeQueued(id: number): void {
  const bucket = activeBucket();
  if (!bucket) return;
  bucket.queue = bucket.queue.filter((q) => q.id !== id);
}

/** 切换到指定会话(仅限已在本进程建有桶的会话,即「任务会话」)。
 * 产物面板同步跟着切(按登记簿绑定;无绑定保持现状)。
 * 返回是否完成切换:无活桶时不改任何状态并返回 false,调用方可据此给兜底反馈。 */
export function switchSession(id: string): boolean {
  // 删除中/已删除的会话不可切入(桶可能还在,但不该成为活动视图)
  if (isSessionBlocked(id)) return false;
  if (buckets.value[id]) {
    activeId.value = id;
    void syncWorkspaceForSession(id);
    return true;
  }
  return false;
}

/** 清掉某会话的全部前端痕迹(删除成功后):只动本地状态,磁盘资料副本由后端保留。 */
function forgetSessionLocal(id: string): void {
  delete buckets.value[id];
  if (activeId.value === id) {
    const fallback = Object.values(buckets.value).find(
      (b) => b.id !== "" && !isSessionBlocked(b.id),
    );
    activeId.value = fallback?.id ?? "";
    // 回落到有效会话时同步产物面板;删非活动会话不动当前视图
    if (fallback) void syncWorkspaceForSession(fallback.id);
  }
  permissionQueue.value = permissionQueue.value.filter((p) => p.sessionId !== id);
  sessionCwd.delete(id);
  sessionTask.delete(id);
  forgetDocuments(id);
}

/**
 * 清空历史成功后同步前端状态(体检 P2)。
 *
 * 后端 `sessions_clear` 只清磁盘登记与桥内会话;前端若不清,旧桶会继续接收
 * 迟到事件、僵尸权限弹窗仍在、排队消息还会被发送到已不存在的会话。
 */
export function resetSessionsAfterClear(): void {
  const ids = Object.keys(buckets.value).filter((id) => id !== "");
  for (const id of ids) forgetSessionLocal(id);
  buckets.value = {};
  activeId.value = "";
  lastCreatedSessionId.value = "";
  permissionQueue.value = [];
  permissionSubmitting.value = false;
  pendingRestore.value = null;
  // 清空后所有旧 id 都属于"已删除":迟到事件一律丢弃(代次水位不重置)
  for (const id of ids) removedSessionIds.value.add(id);
  deleteInFlight.clear();
  deletingSessionIds.value.clear();
}

/** 删除单条历史会话:同 id 在途复用同一 promise,后端成功才清本地痕迹,失败保留并交回错误。 */
export function deleteSession(sessionId: string, archive = true): Promise<string> {
  const running = deleteInFlight.get(sessionId);
  if (running) return running;
  if (removedSessionIds.value.has(sessionId)) {
    return Promise.resolve(`会话「${sessionId}」已删除`);
  }
  deletingSessionIds.value.add(sessionId);
  const task = (async (): Promise<string> => {
    try {
      const message = await invoke<string>("session_delete", { sessionId, archive });
      // 先立 removed 水位再收 deleting:中间不留可被迟到事件复活的窗口
      removedSessionIds.value.add(sessionId);
      forgetSessionLocal(sessionId);
      return message;
    } finally {
      // 成功/失败都收起「删除中」:失败后会话须恢复可用
      deletingSessionIds.value.delete(sessionId);
      deleteInFlight.delete(sessionId);
    }
  })();
  deleteInFlight.set(sessionId, task);
  return task;
}

/** 权限应答在途标志:invoke 期间为 true。两个作用:
 * (1) resolvePermission/cancelPermission 入口早退,防「提交后对话框关闭、
 *     下一个队列条目顶上」时的远程双击竞态(第二次点击会误答下一个请求);
 * (2) 经 useAgentState 暴露为 permissionSubmitting,对话框可据此把确认
 *     按钮置 disabled。 */
const permissionSubmitting = ref(false);

/** 权限请求「彻底失效」的错误特征:桥侧挂起表已无此条目(重复响应,或桥重启
 * 清空挂起表后内核侧旧 id 一并失效)。文案来源:bridge.rs
 * `权限请求 {id} 不存在或已响应`;兼容「已应答」措辞变体。 */
const PERMISSION_GONE_MARKERS = ["不存在或已响应", "不存在或已应答"];

function isPermissionGone(err: unknown): boolean {
  const text = String(err);
  return PERMISSION_GONE_MARKERS.some((m) => text.includes(m));
}

/** 该权限请求是否可见:所属会话删除中/已删除时入队保留但不展示、不应答。 */
function isPermissionVisible(p: PermissionState): boolean {
  return !isSessionBlocked(p.sessionId);
}

/** 首个可见权限请求的下标(展示、应答、计数一律以它为准)。 */
function firstVisiblePermissionIndex(): number {
  return permissionQueue.value.findIndex(isPermissionVisible);
}

/** 权限应答提交(两个入口共用):已删丢弃;PERMISSION_GONE 不重试;其余可重试失败回插队首保住请求。 */
async function submitPermission(
  p: PermissionState,
  send: () => Promise<unknown>,
): Promise<void> {
  if (permissionSubmitting.value) return;
  permissionSubmitting.value = true;
  try {
    await send();
  } catch (e) {
    // 已删除会话的请求不再回插(否则会以隐藏条目永久占用队列)
    if (removedSessionIds.value.has(p.sessionId)) return;
    if (isPermissionGone(e)) {
      pushPermissionNotice(p.sessionId, "该权限请求已失效");
      return;
    }
    permissionQueue.value.unshift(p);
    pushPermissionNotice(p.sessionId, "权限响应发送失败，已恢复对话框，请重试");
  } finally {
    permissionSubmitting.value = false;
  }
}

export function resolvePermission(optionId: string): void {
  if (permissionSubmitting.value) return;
  const index = firstVisiblePermissionIndex();
  if (index < 0) return;
  const p = permissionQueue.value.splice(index, 1)[0];
  if (!p) return;
  void submitPermission(p, () =>
    invoke("permission_respond", { requestId: p.requestId, optionId }),
  );
}

export function cancelPermission(): void {
  if (permissionSubmitting.value) return;
  const index = firstVisiblePermissionIndex();
  if (index < 0) return;
  const p = permissionQueue.value.splice(index, 1)[0];
  if (!p) return;
  void submitPermission(p, () => invoke("permission_cancel", { requestId: p.requestId }));
}

/** 待确认的权限请求条数(对话框只显示队首;>1 时提示还剩几项)。
 * 只数可见请求:删除中/已删除会话的挂起请求不参与。 */
export function pendingPermissionCount(): number {
  return permissionQueue.value.filter(isPermissionVisible).length;
}

/** 崩溃恢复(状态栏按钮)。返回恢复的会话数;-1 表示已在恢复中
 * (防重入:状态栏连点或自动连接与手动恢复并发会连环换桥丢会话,k3 审计)。 */
let recoverInFlight = false;
export async function recoverAgent(): Promise<number> {
  if (recoverInFlight) return -1;
  recoverInFlight = true;
  try {
    const n = await invoke<number>("agent_recover");
    if (n > 0) connected.value = true;
    return n;
  } finally {
    recoverInFlight = false;
  }
}

/** 启动自动连接(P2:免手动激活内核):登记簿里有会话才拉起内核并续接。 */
export async function autoConnect(): Promise<void> {
  try {
    const n = await invoke<number>("sessions_count");
    if (n > 0) await recoverAgent();
  } catch (e) {
    pushSystem(`自动连接内核失败:${String(e)}`);
  }
}

export function useAgentState() {
  return {
    messages: computed(() => activeBucket()?.messages ?? []),
    connected: computed(() => connected.value),
    sessionId: computed(() => activeId.value),
    /** 最近一次成功新建的会话 id(恢复/切换不更新)。 */
    lastCreatedSessionId: computed(() => lastCreatedSessionId.value),
    turnInProgress: computed(() => anyBucketBusy()),
    /** 队首可见请求(删除中/已删除会话的挂起请求不展示)。 */
    permission: computed(() => permissionQueue.value.find(isPermissionVisible) ?? null),
    /** 删除在途的会话 id 快照(界面据此中止该目标的媒体/文件准备)。 */
    deletingSessions: computed<string[]>(() => [...deletingSessionIds.value]),
    /** 已删除的会话 id 快照(界面据此丢弃迟到写回、清理草稿与预览 URL)。 */
    removedSessions: computed<string[]>(() => [...removedSessionIds.value]),
    /** 权限应答在途(对话框可据此禁用确认按钮,防双击竞态)。 */
    permissionSubmitting: computed(() => permissionSubmitting.value),
    /** 活动会话的排队消息(回合进行中提交,待自动续跑)。 */
    queued: computed<QueuedMessage[]>(() => activeBucket()?.queue ?? []),
    /** 活动会话累计用量(token/成本/模型)。 */
    sessionUsage: computed<SessionUsage>(() => activeBucket()?.usage ?? emptySessionUsage()),
    /** 活动会话回合中运行态用量快照(非 busy 时为 null)。 */
    runningUsage: computed<UsageInfo | null>(() => activeBucket()?.runningUsage ?? null),
    /** 活动会话的模型状态(内核应答;null=尚未拿到)。 */
    modelState: computed<ModelState | null>(() => activeBucket()?.modelState ?? null),
    /** 活动会话的历史回放状态(未回放为 null)。 */
    replay: computed<ReplayState | null>(() => activeBucket()?.replay ?? null),
    /** 全部活动会话(侧栏「任务会话」;不含 disconnected 兜底空桶)。 */
    sessionList: computed<SessionListItem[]>(() =>
      Object.values(buckets.value)
        .filter((b) => b.id !== "")
        .map((b) => ({ id: b.id, busy: b.busy, queued: b.queue.length, title: b.title })),
    ),
  };
}
