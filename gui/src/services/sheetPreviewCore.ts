// SheetJS 解析核心:纯函数 + 零 DOM,只在 Web Worker(以及 Node 测试)里
// 执行。规格 T5b1:主 UI 线程不再运行时引入 xlsx,本文件是唯一与 xlsx
// 打交道的模块;除 xlsx 外禁止任何相对导入(worker 只依赖这里)。
//
// zip bomb 防护在解析前预检 ZIP 中央目录(条目数 / 总解压尺寸 / 压缩比 /
// worksheet 条目数);维度无法在不解压的前提下可靠预检,故以总解压尺寸
// 上限 + 截断(MAX_SHEET_ROWS/COLS)fail-closed。500×100=5 万 td 仍在
// 主线程同步建 DOM,取消只到 worker.terminate + 主线程超时兜底。
import * as XLSX from "xlsx";
import type { WorkBook, WorkSheet } from "xlsx";

/** 单 sheet 渲染上限:标书级大表(C_big 审计样本)全量入 DOM 会拖垮
 * webview,超限部分截断并提示"用系统程序打开"看全量。
 * 与 services/sheetPreview.ts 的同名常量必须一致:两侧不允许互相值导入,
 * 故各写一份,tests/check-xlsx-worker.mjs 断言两者相等。 */
export const MAX_SHEET_ROWS = 500;
export const MAX_SHEET_COLS = 100;

/** 原型链危险键:工作表名来自文件本身。除了 hasOwnProperty 之外还要拒
 * 这类名字,否则 wb.Sheets["__proto__"] 会拿到 Object.prototype
 * (防御纵深;SheetJS 0.20.2+ 已修解析期原型污染,见官方 advisories)。 */
const UNSAFE_SHEET_NAME = /^(__proto__|constructor|prototype)$/;

export interface SheetRowsResult {
  /** 实际回传的单元格文本(最多 MAX_SHEET_ROWS × MAX_SHEET_COLS 个)。 */
  rows: string[][];
  /** 整表数据区行数(含起始行偏移,不受截断影响)。 */
  totalRows: number;
  /** 整表数据区列数(含起始列偏移,不受截断影响)。 */
  totalCols: number;
  /** 是否因 MAX_SHEET_ROWS/MAX_SHEET_COLS 截断。 */
  truncated: boolean;
}

export interface ParsedWorkbook {
  names: string[];
  wb: WorkBook;
}

/** 工作表名是否落在原型链危险键上(过滤与取值两处共用同一判定)。 */
export function isUnsafeSheetName(name: string): boolean {
  return UNSAFE_SHEET_NAME.test(name);
}

/** 过滤危险工作表名。SheetNames 直接来自文件,不能原样交给 UI。 */
export function filterSheetNames(names: readonly string[]): string[] {
  return names.filter((name) => !UNSAFE_SHEET_NAME.test(name));
}

/** ZIP 预检上限(zip bomb fail-closed)。xlsx 是 ZIP;xls/BIFF 不是,预检跳过。 */
export const XLSX_MAX_ZIP_ENTRIES = 4096;
export const XLSX_MAX_TOTAL_UNCOMPRESSED = 128 * 1024 * 1024;
export const XLSX_MAX_COMPRESSION_RATIO = 1000;
export const XLSX_MAX_WORKSHEETS = 256;

const EOCD_SIG = 0x06054b50;
const CENTRAL_SIG = 0x02014b50;

function u16(bytes: Uint8Array, off: number): number {
  return bytes[off]! | (bytes[off + 1]! << 8);
}

function u32(bytes: Uint8Array, off: number): number {
  return (
    (bytes[off]! |
      (bytes[off + 1]! << 8) |
      (bytes[off + 2]! << 16) |
      (bytes[off + 3]! << 24)) >>>
    0
  );
}

function findEocd(bytes: Uint8Array): number {
  if (bytes.length < 22) return -1;
  const lowest = Math.max(0, bytes.length - 22 - 0xffff);
  for (let i = bytes.length - 22; i >= lowest; i--) {
    if (u32(bytes, i) === EOCD_SIG) return i;
  }
  return -1;
}

/**
 * 解析前预检 ZIP central directory(xlsx/zip 容器)。
 *
 * - 条目数、总解压字节数、单条目压缩比、worksheet 条目数超限 → 抛错。
 * - 非 ZIP 字节(如 .xls BIFF)直接返回,交给 SheetJS 处理。
 * - 无法可靠预检 sheet 维度:解析/截断阶段限制 MAX_SHEET_ROWS/COLS,
 *   总解压尺寸上限同时覆盖维度爆炸的伤害面。
 */
export function preflightWorkbookBytes(bytes: Uint8Array): void {
  if (bytes.length < 4 || bytes[0] !== 0x50 || bytes[1] !== 0x4b) return;
  const eocd = findEocd(bytes);
  if (eocd < 0) throw new Error("工作表文件损坏:未找到 ZIP 中央目录");
  const total = u16(bytes, eocd + 10);
  const cdOffset = u32(bytes, eocd + 16);
  if (total === 0xffff || cdOffset === 0xffffffff) {
    throw new Error("工作表文件使用了 zip64 扩展,超出预览上限");
  }
  if (total > XLSX_MAX_ZIP_ENTRIES) {
    throw new Error(`工作表 ZIP 条目数 ${total} 超过上限 ${XLSX_MAX_ZIP_ENTRIES}`);
  }
  let p = cdOffset;
  let totalUncompressed = 0;
  let worksheets = 0;
  for (let i = 0; i < total; i++) {
    if (p + 46 > bytes.length || u32(bytes, p) !== CENTRAL_SIG) {
      throw new Error("工作表文件损坏:ZIP 中央目录条目签名不匹配");
    }
    const flags = u16(bytes, p + 8);
    if (flags & 0x1) throw new Error("工作表文件条目已加密,不支持预览");
    const compressed = u32(bytes, p + 20);
    const uncompressed = u32(bytes, p + 24);
    const nameLen = u16(bytes, p + 28);
    const extraLen = u16(bytes, p + 30);
    const commentLen = u16(bytes, p + 32);
    if (p + 46 + nameLen > bytes.length) {
      throw new Error("工作表文件损坏:ZIP 条目名越界");
    }
    const name = new TextDecoder().decode(
      bytes.subarray(p + 46, p + 46 + nameLen),
    );
    if (/^xl\/worksheets\/sheet[^/]*\.xml$/i.test(name)) worksheets++;
    if (uncompressed > 0) {
      if (compressed === 0 || uncompressed / compressed > XLSX_MAX_COMPRESSION_RATIO) {
        throw new Error(`工作表条目压缩比异常,已拒绝:${name}`);
      }
    }
    totalUncompressed += uncompressed;
    if (totalUncompressed > XLSX_MAX_TOTAL_UNCOMPRESSED) {
      throw new Error(
        `工作表解压总尺寸超过 ${XLSX_MAX_TOTAL_UNCOMPRESSED / (1024 * 1024)} MiB 上限`,
      );
    }
    p += 46 + nameLen + extraLen + commentLen;
  }
  if (worksheets > XLSX_MAX_WORKSHEETS) {
    throw new Error(`工作表数量 ${worksheets} 超过上限 ${XLSX_MAX_WORKSHEETS}`);
  }
}

/** 解析工作簿字节。workbook 只在 worker 内持有,terminate 即释放。 */
export function parseWorkbookBytes(bytes: Uint8Array): ParsedWorkbook {
  preflightWorkbookBytes(bytes);
  const wb = XLSX.read(bytes, { type: "array" });
  return { names: filterSheetNames(wb.SheetNames), wb };
}

/** 抽取指定 sheet 的前 MAX 行/列单元格文本。维度语义:
 * totalRows/totalCols 是整表数据区尺寸(含起始偏移),rows.length 是
 * 回传行数;缺 !ref 的空 sheet 回传全空结果。 */
export function extractSheetRows(
  wb: WorkBook,
  sheetName: string,
): SheetRowsResult {
  if (UNSAFE_SHEET_NAME.test(sheetName)) {
    throw new Error("非法工作表名");
  }
  const sheets = wb.Sheets as
    | Record<string, WorkSheet | undefined>
    | undefined;
  const ws =
    sheets && Object.prototype.hasOwnProperty.call(sheets, sheetName)
      ? sheets[sheetName]
      : undefined;
  if (!ws) throw new Error(`工作表 ${sheetName} 不存在`);
  const ref = typeof ws["!ref"] === "string" ? ws["!ref"] : "";
  if (!ref) {
    return { rows: [], totalRows: 0, totalCols: 0, truncated: false };
  }
  const total = XLSX.utils.decode_range(ref);
  const totalRows = total.e.r - total.s.r + 1;
  const totalCols = total.e.c - total.s.c + 1;
  // 上限基于数据区起始行偏移:起始行本身就 >MAX 的 sheet 不能算出
  // e < s 的非法 range(k3 补充审计)
  const endRow = Math.min(total.e.r, total.s.r + MAX_SHEET_ROWS - 1);
  const endCol = Math.min(total.e.c, total.s.c + MAX_SHEET_COLS - 1);
  // range 截断在解析侧完成:只物化 MAX 行/列,不为超大表建全量数组
  const grid = XLSX.utils.sheet_to_json<string[]>(ws, {
    header: 1,
    raw: false,
    defval: "",
    blankrows: true,
    range: { s: { r: total.s.r, c: total.s.c }, e: { r: endRow, c: endCol } },
  });
  return {
    rows: grid,
    totalRows,
    totalCols,
    truncated: total.e.r > endRow || total.e.c > endCol,
  };
}
