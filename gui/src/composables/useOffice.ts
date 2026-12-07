// 办公工作台状态:工作区列表 + 当前任务产物卡片。
// 数据面来自 commands.rs:office_scan / office_artifacts / office_open /
// office_watch_start;实时刷新走 office-event(manifest 变更推送)。
import { ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export interface WorkspaceInfo {
  name: string;
  artifact_count: number;
}

export interface ArtifactCard {
  path: string;
  name: string;
  size: number;
  mtime: number;
  registered_at: number;
  skill: string;
  note: string;
  /** 卡片所属任务工作区(switchTask 拉取时写入;操作必须用它,不得回退全局)。 */
  task?: string;
}

/**
 * 产物稳定引用:`task + path + registered_at`。
 * 同一任务允许存在多个同名产物(不同路径/登记时刻),**只传 name 会让后端
 * 取到另一份**(预览/打开/删除都受影响,体检 P0-3)。所有针对具体产物的
 * 命令必须携带完整引用;后端仅在唯一匹配时兼容旧 name-only。
 */
export interface ArtifactRef {
  task: string;
  path: string;
  registered_at: number;
}

/** 卡片 → 稳定引用(缺 task/path 视为编程错误,直接抛)。 */
export function artifactRef(card: ArtifactCard): ArtifactRef {
  if (!card.task) throw new Error("产物卡片缺少所属任务,无法定位产物");
  if (!card.path) throw new Error("产物卡片缺少路径,无法定位产物");
  return { task: card.task, path: card.path, registered_at: card.registered_at };
}

/** 引用里只有 path:取末段文件名用于标题/提示。 */
export function fileNameOf(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

/** 统一调用形态:task/path/registeredAt 三元组(后端 locator 优先使用)。 */
function artifactArgs(ref: ArtifactRef) {
  return { task: ref.task, path: ref.path, registeredAt: ref.registered_at };
}

const workspaces = ref<WorkspaceInfo[]>([]);
const currentTask = ref("");
const artifacts = ref<ArtifactCard[]>([]);
/** 最近一次产物拉取的失败原因(切换成功清空;拉取失败且仍为当前序号时写入)。 */
const taskError = ref("");
/** 任务切换序号:每次 switchTask 递增,陈旧响应/失败据此丢弃,不覆盖新视图。 */
let taskSwitchSeq = 0;
let bound = false;
/** 并发 init 复用同一 promise:失败后必须解除,允许重试(体检 P1-10)。 */
let initInFlight: Promise<void> | null = null;

async function refreshWorkspaces(): Promise<void> {
  workspaces.value = await invoke<WorkspaceInfo[]>("office_scan");
}

/** 应用启动时调用一次(幂等):启动 manifest 监听 + 首次扫描。
 *
 * `bound` 只在监听与首次扫描都成功后才置位;任一步失败都会解绑已建立的
 * 监听并复位,调用方可以安全重试(体检 P1-10:前置 bound 会永久毒化初始化)。
 * 并发调用复用同一 in-flight promise,避免重复绑定事件。
 */
export function initOffice(): Promise<void> {
  if (bound) return Promise.resolve();
  if (initInFlight) return initInFlight;
  initInFlight = (async () => {
    let unlisten: UnlistenFn | null = null;
    try {
      await invoke("office_watch_start");
      // 事件是"失效通知"(k3 P1a 审计 §4):收到后重拉,天然消除
      // 快照与拉取的乱序覆盖。当前 task 重拉产物;工作区计数全量刷新。
      unlisten = await listen<{ task: string }>("office-event", (e) => {
        void (async () => {
          if (e.payload.task === currentTask.value) {
            await switchTask(currentTask.value);
          }
          await refreshWorkspaces();
        })();
      });
      await refreshWorkspaces();
      if (workspaces.value.length > 0 && !currentTask.value) {
        await switchTask(workspaces.value[0].name);
      }
      void unlisten; // 监听与应用同生命周期,句柄无需显式释放
      bound = true;
    } catch (e) {
      // 失败复位:解绑半成品监听,下次调用可重新初始化
      if (unlisten) {
        try {
          unlisten();
        } catch {
          /* 已失效的句柄忽略 */
        }
      }
      throw e;
    } finally {
      initInFlight = null;
    }
  })();
  return initInFlight;
}

/** 切换当前查看的工作区(产物视图)。同任务刷新不清空,不覆盖新产物视图。
 * 内部捕获错误不 throw:失败时若仍为当前序号则清空产物并写 taskError。 */
export async function switchTask(name: string): Promise<void> {
  const seq = ++taskSwitchSeq;
  const prev = currentTask.value;
  // 与切换前不同或切换前为空 → 立即清空(避免旧任务产物残留);同任务刷新保留。
  if (name !== prev || !prev) {
    currentTask.value = name;
    artifacts.value = [];
  }
  try {
    const cards = await invoke<ArtifactCard[]>("office_artifacts", { task: name });
    if (seq !== taskSwitchSeq) return; // 陈旧响应直接丢弃
    artifacts.value = cards.map((c) => ({ ...c, task: name }));
    taskError.value = "";
  } catch (e) {
    if (seq !== taskSwitchSeq) return; // 陈旧失败不写错误
    artifacts.value = [];
    taskError.value = `加载任务「${name}」成果失败：${String(e)}`;
  }
}

/** 当前查看的工作区名(会话绑定取值:新建会话时优先复用它);空 = 未选。 */
export function currentWorkspaceName(): string {
  return currentTask.value;
}

/** 删除任务工作区(含目录内全部产物,后端有根约束;不可恢复)。
 * 删除的是当前工作区时,自动切到剩余的第一个。 */
export async function deleteWorkspace(name: string): Promise<void> {
  await invoke("office_delete_workspace", { task: name });
  await refreshWorkspaces();
  if (currentTask.value === name) {
    currentTask.value = "";
    artifacts.value = [];
    if (workspaces.value.length > 0) {
      await switchTask(workspaces.value[0].name);
    }
  }
}

/** 用系统默认程序打开产物(白名单+路径约束在 Rust 侧)。 */
export async function openArtifact(card: ArtifactCard): Promise<void> {
  // office_open 按 task+path+registered_at 服务端重读 manifest 校验,
  // 不接受裸路径——传 card.path 会被拒绝。
  // 操作必须使用卡片所属 task,不得回退全局 currentTask(旧卡片在新任务下串号)。
  await invoke("office_open", artifactArgs(artifactRef(card)));
}

/** 在系统文件管理器中定位产物。 */
export async function revealArtifact(card: ArtifactCard): Promise<void> {
  await invoke("office_reveal_artifact", artifactArgs(artifactRef(card)));
}

/** 仅从面板移除登记（GUI sidecar 隐藏），保留磁盘文件。
 * 不论 invoke 成败都重拉：后端可能已经写入隐藏登记后才失败
 * （例如“删除文件”写登记成功、删文件失败），面板必须反映真实状态。 */
export async function removeArtifact(card: ArtifactCard): Promise<void> {
  const ref = artifactRef(card);
  try {
    await invoke("office_remove_artifact", artifactArgs(ref));
  } finally {
    if (currentTask.value === ref.task) await switchTask(ref.task);
  }
}

/** 删除实际文件并隐藏面板登记（manifest 不写）。 */
export async function deleteArtifact(card: ArtifactCard): Promise<void> {
  const ref = artifactRef(card);
  try {
    await invoke("office_delete_artifact", artifactArgs(ref));
  } finally {
    if (currentTask.value === ref.task) await switchTask(ref.task);
  }
}

/** 预览降级路径:按完整产物引用唤起系统程序。 */
export async function openPreviewArtifact(ref: ArtifactRef): Promise<void> {
  await invoke("office_open", artifactArgs(ref));
}

export function useOfficeState() {
  return { workspaces, currentTask, artifacts, taskError };
}
