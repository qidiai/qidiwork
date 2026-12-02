// xlsx 解析 Worker:SheetJS 的重活(解压 + 全表遍历)离开主 UI 线程。
// 规格 T5b1:只 import core;协议类型在文件内本地声明(不 import
// services/sheetPreview.ts,避免把 DOM 层拖进 worker);不写 webworker
// lib 的三斜线引用,self 用最小接口断言取用。
import { extractSheetRows, parseWorkbookBytes } from "./sheetPreviewCore";

interface ParseRequest {
  id: number;
  kind: "parse";
  bytes: ArrayBuffer;
}

interface SheetRequest {
  id: number;
  kind: "sheet";
  name: string;
}

type IncomingMessage = ParseRequest | SheetRequest;

interface ParsedReply {
  id: number;
  kind: "parsed";
  names: string[];
}

interface SheetReply {
  id: number;
  kind: "sheet";
  rows: string[][];
  totalRows: number;
  totalCols: number;
  truncated: boolean;
}

interface ErrorReply {
  id: number;
  kind: "error";
  message: string;
}

type Reply = ParsedReply | SheetReply | ErrorReply;

const scope = self as unknown as {
  postMessage(message: Reply): void;
  onmessage: ((event: { data: IncomingMessage }) => void) | null;
};

// workbook 只在 worker 内持有:主线程 terminate() 即整体释放。
let workbook: ReturnType<typeof parseWorkbookBytes>["wb"] | null = null;
// requestId 由主线程单调递增;非递增(重复/过期)请求直接忽略。
let lastId = 0;

function post(reply: Reply): void {
  scope.postMessage(reply);
}

function fail(id: number, error: unknown): void {
  post({
    id,
    kind: "error",
    message: error instanceof Error ? error.message : String(error),
  });
}

scope.onmessage = (event) => {
  const message = event.data;
  if (!message || typeof message.id !== "number") return;
  const id = message.id;
  // 未知/重复/过期 requestId:忽略(不回包,主线程不应再等它)
  if (!Number.isInteger(id) || id <= lastId) return;
  lastId = id;
  try {
    if (message.kind === "parse") {
      if (!(message.bytes instanceof ArrayBuffer)) {
        throw new Error("工作簿字节无效");
      }
      const parsed = parseWorkbookBytes(new Uint8Array(message.bytes));
      workbook = parsed.wb;
      post({ id, kind: "parsed", names: parsed.names });
      return;
    }
    if (message.kind === "sheet") {
      // sheet 先于 parse(含 parse 失败)是明确错误,不能静默返回空表
      if (!workbook) throw new Error("尚未解析工作簿");
      const result = extractSheetRows(workbook, message.name);
      post({
        id,
        kind: "sheet",
        rows: result.rows,
        totalRows: result.totalRows,
        totalCols: result.totalCols,
        truncated: result.truncated,
      });
      return;
    }
    throw new Error("未知请求类型");
  } catch (e) {
    fail(id, e);
  }
};
