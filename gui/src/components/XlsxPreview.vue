<script setup lang="ts">
// 中区 xlsx 预览 Tab:office_read_file 取字节 → 交给 Web Worker 里的
// SheetJS 解析(主线程零 xlsx 运行时依赖)→ 回传截断后的单元格文本 →
// 纯 DOM 建表(安全边界见 services/sheetPreview.ts 头注)。
import { ref, nextTick, onMounted, onUnmounted } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { base64ToBytes } from "../services/bytes";
import {
  MAX_SHEET_COLS,
  MAX_SHEET_ROWS,
  XLSX_MAX_BYTES,
  XLSX_WORKER_TIMEOUT_MS,
  renderSheetTable,
  type SheetWorkerReply,
  type SheetWorkerRequest,
} from "../services/sheetPreview";
import { openPreviewArtifact, type ArtifactRef } from "../composables/useOffice";
import { pushSystem } from "../composables/useAgent";

const props = defineProps<{ artifact: ArtifactRef }>();

type Phase =
  | { kind: "loading" }
  | { kind: "parsing" }
  | { kind: "too-large"; message: string }
  | { kind: "error"; message: string }
  | { kind: "done" };

const phase = ref<Phase>({ kind: "loading" });
const sheetNames = ref<string[]>([]);
const activeSheet = ref("");
const truncated = ref(false);
const sheetLoading = ref(false);
const containerRef = ref<HTMLElement | null>(null);

// worker 由组件实例持有:卸载即 terminate,worker 内的 workbook 随之释放。
let worker: Worker | null = null;
// requestId 单递增,parse/sheet 共用;latestSheetId 用于丢弃过期响应。
let requestSeq = 0;
let latestSheetId = 0;
const pending = new Map<
  number,
  {
    resolve: (reply: SheetWorkerReply) => void;
    reject: (e: Error) => void;
    timer: ReturnType<typeof setTimeout>;
  }
>();

/** 拒绝所有挂起请求并清掉看门狗(避免终态后 UI 永久等待)。 */
function rejectPending(message: string): void {
  const entries = [...pending.values()];
  pending.clear();
  for (const entry of entries) {
    clearTimeout(entry.timer);
    entry.reject(new Error(message));
  }
}

/** 回收解析线程:解绑回调并 terminate(worker 内的 workbook 是最大一块内存)。 */
function recycleWorker(): void {
  const w = worker;
  worker = null;
  rejectPending("解析线程已终止");
  if (!w) return;
  w.onmessage = null;
  w.onerror = null;
  w.onmessageerror = null;
  w.terminate();
}

function failPending(message: string): void {
  rejectPending(message);
  // onerror/onmessageerror 一律落 error 相位,不静默挂住 UI
  phase.value = { kind: "error", message };
  // 线程已不可信:立即回收,不把 workbook 内存留到组件卸载(体检 P2)。
  recycleWorker();
}

function startWorker(): Worker {
  const w = new Worker(
    new URL("../services/sheetPreview.worker.ts", import.meta.url),
    { type: "module" },
  );
  w.onmessage = (event: MessageEvent<SheetWorkerReply>) => {
    const reply = event.data;
    const entry = pending.get(reply.id);
    // 未知 requestId(含已过期的切换请求)直接忽略
    if (!entry) return;
    pending.delete(reply.id);
    clearTimeout(entry.timer);
    entry.resolve(reply);
  };
  w.onerror = (event) => failPending(event.message || "解析线程异常");
  w.onmessageerror = () => failPending("无法读取解析线程的消息");
  return w;
}

function send(request: SheetWorkerRequest): Promise<SheetWorkerReply> {
  const w = worker;
  if (!w) return Promise.reject(new Error("解析线程不可用"));
  return new Promise<SheetWorkerReply>((resolve, reject) => {
    // 主线程看门狗:worker 内 SheetJS 同步解析无法自中断,超时即 terminate,
    // 防止恶意/超大工作簿让预览永久转圈。
    const timer = setTimeout(() => {
      if (!pending.has(request.id)) return;
      pending.delete(request.id);
      reject(
        new Error(
          `工作表解析超时（>${Math.round(XLSX_WORKER_TIMEOUT_MS / 1000)} 秒），已终止解析线程`,
        ),
      );
      recycleWorker();
    }, XLSX_WORKER_TIMEOUT_MS);
    pending.set(request.id, { resolve, reject, timer });
    // parse 带 transfer:字节所有权移交 worker,主线程不再持有副本
    if (request.kind === "parse") w.postMessage(request, [request.bytes]);
    else w.postMessage(request);
  });
}

function isTooLarge(message: string): boolean {
  return message.includes("超过预览上限") || message.includes("超过 32 MiB");
}

/** 字节数 → 人类可读大小(超限提示展示实际大小用)。 */
function formatBytes(size: number): string {
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
  return `${(size / (1024 * 1024)).toFixed(1)} MB`;
}

async function load(): Promise<void> {
  phase.value = { kind: "loading" };
  sheetNames.value = [];
  activeSheet.value = "";
  truncated.value = false;
  try {
    // 重复加载(手动刷新/重挂载前的兜底)先回收旧线程,避免双 worker 泄漏。
    recycleWorker();
    worker = startWorker();
    const b64 = await invoke<string>("office_read_file", {
      task: props.artifact.task,
      path: props.artifact.path,
      registeredAt: props.artifact.registered_at,
      // 后端在读文件前短路超大文件(max_bytes 恒被钳制在 32MB 内)
      maxBytes: XLSX_MAX_BYTES,
    });
    const bytes = base64ToBytes(b64);
    // 先复核长度再 transfer:transfer 会把源 buffer 的 byteLength 归零,
    // 校验必须发生在归零之前,否则超限字节会绕过检查
    if (bytes.byteLength > XLSX_MAX_BYTES) {
      phase.value = {
        kind: "too-large",
        message: `文件 ${formatBytes(bytes.byteLength)} 超过预览上限 ${formatBytes(XLSX_MAX_BYTES)}`,
      };
      return;
    }
    phase.value = { kind: "parsing" };
    const reply = await send({
      id: ++requestSeq,
      kind: "parse",
      bytes: bytes.buffer,
    });
    if (reply.kind === "error") throw new Error(reply.message);
    if (reply.kind !== "parsed") throw new Error("解析线程返回了意外的响应");
    sheetNames.value = reply.names;
    if (sheetNames.value.length === 0) {
      phase.value = { kind: "error", message: "工作簿不含任何工作表" };
      return;
    }
    // 先切 done 让 v-else 分支(含容器)挂载,再请求首个 sheet
    phase.value = { kind: "done" };
    await nextTick();
    await showSheet(sheetNames.value[0]!);
  } catch (e) {
    const message = String(e);
    // 后端 precheck 的报错已带实际大小("文件 NMB 超过预览上限 32MB")
    if (isTooLarge(message)) {
      phase.value = { kind: "too-large", message };
      return;
    }
    phase.value = { kind: "error", message };
  }
}

async function showSheet(name: string): Promise<void> {
  if (!worker) return;
  const id = ++requestSeq;
  latestSheetId = id;
  // 切 sheet 时旧表保留(container 不动),响应到达才更新 activeSheet 与表格
  sheetLoading.value = true;
  try {
    const reply = await send({ id, kind: "sheet", name });
    // 过期响应:期间已切到别的 sheet(或已卸载),丢弃
    if (id !== latestSheetId) return;
    if (reply.kind === "error") throw new Error(reply.message);
    if (reply.kind !== "sheet") throw new Error("解析线程返回了意外的响应");
    if (!containerRef.value) return;
    activeSheet.value = name;
    truncated.value = reply.truncated;
    renderSheetTable(reply.rows, containerRef.value);
  } catch (e) {
    if (id !== latestSheetId) return;
    phase.value = { kind: "error", message: String(e) };
  } finally {
    if (id === latestSheetId) sheetLoading.value = false;
  }
}

async function openInSystem(): Promise<void> {
  try {
    await openPreviewArtifact(props.artifact);
  } catch (e) {
    pushSystem(`打开失败:${String(e)}`);
  }
}

onMounted(load);
onUnmounted(() => {
  // 终止线程释放 workbook;挂起请求统一 reject(避免 await 永久悬挂)。
  recycleWorker();
});
</script>

<template>
  <div class="xlsx-preview">
    <div v-if="phase.kind === 'loading'" class="center-hint">正在加载预览…</div>
    <div v-else-if="phase.kind === 'parsing'" class="center-hint">
      正在解析工作簿…
    </div>
    <div v-else-if="phase.kind === 'too-large'" class="center-hint">
      <p class="fallback-title">工作簿超出预览上限</p>
      <p class="fallback-desc">{{ phase.message }}</p>
      <button class="open-btn" @click="openInSystem">用系统程序打开</button>
    </div>
    <div v-else-if="phase.kind === 'error'" class="center-hint">
      <p class="fallback-title">预览加载失败</p>
      <p class="fallback-desc">{{ phase.message }}</p>
      <button class="open-btn" @click="openInSystem">用系统程序打开</button>
    </div>
    <template v-else>
      <div class="sheet-bar">
        <button
          v-for="s in sheetNames"
          :key="s"
          class="sheet-tab"
          :class="{ active: s === activeSheet }"
          @click="showSheet(s)"
        >
          {{ s }}
        </button>
      </div>
      <div v-if="truncated" class="trunc-hint">
        仅预览前 {{ MAX_SHEET_ROWS }} 行 × {{ MAX_SHEET_COLS }} 列,完整内容请用系统程序打开
      </div>
      <div v-if="sheetLoading" class="render-hint">正在渲染工作表…</div>
      <div ref="containerRef" class="sheet-container"></div>
    </template>
  </div>
</template>

<style scoped>
.xlsx-preview {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
}

.center-hint {
  flex: 1;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 8px;
  color: var(--text-secondary);
  padding: 24px;
  text-align: center;
}

.fallback-title {
  font-size: 16px;
  font-weight: 600;
  color: var(--text-primary);
  margin: 0;
}

.fallback-desc {
  font-size: var(--font-size-sm);
  margin: 0;
  max-width: 420px;
  word-break: break-all;
}

.open-btn {
  margin-top: 8px;
  padding: 8px 24px;
  background: var(--accent);
  color: #fff;
  border: none;
  border-radius: var(--radius);
  cursor: pointer;
  font-size: var(--font-size-sm);
}

.open-btn:hover {
  filter: brightness(1.1);
}

.sheet-bar {
  display: flex;
  gap: 4px;
  padding: 6px 12px;
  border-bottom: 1px solid var(--border);
  overflow-x: auto;
  flex: none;
}

.sheet-tab {
  border: 1px solid var(--border);
  background: var(--bg-panel);
  border-radius: var(--radius);
  padding: 4px 12px;
  font-size: var(--font-size-sm);
  color: var(--text-secondary);
  cursor: pointer;
  white-space: nowrap;
}

.sheet-tab.active {
  background: var(--bg-active);
  color: var(--text-primary);
  font-weight: 600;
}

.trunc-hint,
.render-hint {
  padding: 6px 12px;
  font-size: var(--font-size-sm);
  border-bottom: 1px solid var(--border);
  flex: none;
}

.trunc-hint {
  color: var(--warning, #b58900);
}

.render-hint {
  color: var(--text-secondary);
}

.sheet-container {
  flex: 1;
  min-height: 0;
  overflow: auto;
  padding: 8px;
}
</style>

<style>
/* 表格样式不能 scoped:表格是命令式 DOM 创建的,不带 scope 属性 */
.sheet-table {
  border-collapse: collapse;
  font-size: var(--font-size-sm);
}

.sheet-table td {
  border: 1px solid var(--border);
  padding: 3px 8px;
  white-space: nowrap;
  max-width: 320px;
  overflow: hidden;
  text-overflow: ellipsis;
}
</style>
