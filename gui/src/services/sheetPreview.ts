// xlsx 预览的协议层 + DOM 层:主线程零 xlsx 运行时依赖,解析全部在
// sheetPreview.worker.ts 里跑,字节经 transfer 交接(T5b1)。
// 本文件只用 `import type` 引用 core 的结果类型,不得值导入(规格)。
import type { SheetRowsResult } from "./sheetPreviewCore";

/** 单 sheet 渲染上限:标书级大表(C_big 审计样本)全量入 DOM 会拖垮
 * webview,超限部分截断并提示"用系统程序打开"看全量。
 * 与 sheetPreviewCore.ts 的同名常量必须一致(core 禁止相对导入,故两处
 * 各写一份;gui/tests/check-xlsx-worker.mjs 断言相等)。 */
export const MAX_SHEET_ROWS = 500;
export const MAX_SHEET_COLS = 100;

/** 工作簿字节上限:与后端 office_read_file 的 PREVIEW_MAX_BYTES(32MB)
 * 一致。invoke 时作为 maxBytes 传下去让后端读数前短路,解码后再复核一次。 */
export const XLSX_MAX_BYTES = 32 * 1024 * 1024;

/** 解析线程单请求超时(毫秒):SheetJS 解压是同步的,worker 内无法自中断,
 * 由主线程看门狗超时后 terminate 并拒绝挂起请求(恶意/超大工作簿兜底)。 */
export const XLSX_WORKER_TIMEOUT_MS = 20_000;

/** Worker 协议:单个递增 requestId,parse/sheet 共用一条通道。 */
export interface ParseRequest {
  id: number;
  kind: "parse";
  bytes: ArrayBuffer;
}

export interface SheetRequest {
  id: number;
  kind: "sheet";
  name: string;
}

export type SheetWorkerRequest = ParseRequest | SheetRequest;

export interface ParsedReply {
  id: number;
  kind: "parsed";
  names: string[];
}

export type SheetReply = { id: number; kind: "sheet" } & SheetRowsResult;

/** 错误载荷固定为 string:结构化错误对象跨线程不可靠(异常实例会退化)。 */
export interface WorkerErrorReply {
  id: number;
  kind: "error";
  message: string;
}

export type SheetWorkerReply = ParsedReply | SheetReply | WorkerErrorReply;

/** 把 worker 回传的单元格文本建成 DOM 表格。一律 textContent 写入,
 * 禁用 innerHTML:恶意工作簿里的 HTML/公式文本不会成为标记。
 * 只允许 replaceChildren(清空/替换),不拼 HTML 字符串。 */
export function renderSheetTable(
  rows: readonly (readonly string[])[],
  container: HTMLElement,
): void {
  const table = document.createElement("table");
  table.className = "sheet-table";
  for (const row of rows) {
    const tr = document.createElement("tr");
    for (const cell of row) {
      const td = document.createElement("td");
      td.textContent = cell;
      tr.appendChild(td);
    }
    table.appendChild(tr);
  }
  container.replaceChildren(table);
}
