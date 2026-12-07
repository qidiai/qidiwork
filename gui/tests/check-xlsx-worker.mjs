// T5b1 校验:xlsx 解析已移入 Web Worker,主线程零 xlsx 运行时依赖。
// 运行:node gui/tests/check-xlsx-worker.mjs
// (Node >=22.18 默认开启类型剥离,不需要 --experimental-strip-types)
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import assert from 'node:assert/strict';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createHash } from 'node:crypto';

const [major, minor] = process.versions.node.split('.').map(Number);
if (major < 22 || (major === 22 && minor < 18)) {
  console.log(`SKIP: 需要 Node >=22.18 的类型剥离(当前 ${process.versions.node})`);
  process.exit(0);
}

const gui = fileURLToPath(new URL('../', import.meta.url));
const sources = [
  'src/services/sheetPreviewCore.ts',
  'src/services/sheetPreview.worker.ts',
  'src/services/sheetPreview.ts',
  'src/components/XlsxPreview.vue',
];
const read = (relative) =>
  fs.readFileSync(path.join(gui, relative), 'utf8').replace(/\r\n/g, '\n');
for (const relative of sources) {
  console.log(`${relative} SHA256 ${createHash('sha256').update(fs.readFileSync(path.join(gui, relative))).digest('hex')}`);
}
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'qidi-xlsx-worker-'));
console.log(`夹具落盘目录:${dir}`);

// ---- 分层静态断言:主线程不得运行时引入 xlsx ----
const protocolSrc = read('src/services/sheetPreview.ts');
const coreSrc = read('src/services/sheetPreviewCore.ts');
const workerSrc = read('src/services/sheetPreview.worker.ts');
const componentSrc = read('src/components/XlsxPreview.vue');

assert.ok(!/from\s+["']xlsx["']/.test(protocolSrc), 'sheetPreview.ts 不得 import xlsx');
// 行首锚定:注释里出现的 "import type" 字样不参与匹配
const importSources = (src) =>
  [...src.matchAll(/^import\s+(?:type\s+)?[^;]*?from\s+["']([^"']+)["']/gm)].map((m) => m[1]);
const protocolCoreImports = [
  ...protocolSrc.matchAll(/^import\s+(type\s+)?[^;]*?from\s+["']\.\/sheetPreviewCore["']/gm),
];
assert.equal(protocolCoreImports.length, 1, 'sheetPreview.ts 应恰好引用 core 一次');
assert.equal(protocolCoreImports[0][1], 'type ', 'sheetPreview.ts 引用 core 必须用 import type');
assert.ok(!/from\s+["']xlsx["']/.test(componentSrc), 'XlsxPreview.vue 不得 import xlsx');
const valueImportSources = (src) =>
  [...src.matchAll(/^import\s+(?!type\b)[^;]*?from\s+["']([^"']+)["']/gm)].map((m) => m[1]);
assert.deepEqual(valueImportSources(protocolSrc), [], 'sheetPreview.ts 不得值导入');
assert.ok(componentSrc.includes('new Worker('), 'XlsxPreview.vue 必须在 Worker 里解析');
assert.ok(!/\.innerHTML\s*=/.test(protocolSrc), 'sheetPreview.ts 禁止用 innerHTML 写内容');
assert.ok(!/\.innerHTML\s*=/.test(componentSrc), 'XlsxPreview.vue 禁止用 innerHTML 写内容');
assert.ok(componentSrc.includes('{{ MAX_SHEET_ROWS }}') && componentSrc.includes('{{ MAX_SHEET_COLS }}'), '截断文案必须引用 MAX 常量');
assert.ok(coreSrc.includes('preflightWorkbookBytes'), 'core 必须提供 ZIP 预检');
assert.ok(/parseWorkbookBytes[\s\S]*preflightWorkbookBytes/.test(coreSrc), '解析前必须先预检');
assert.ok(componentSrc.includes('XLSX_WORKER_TIMEOUT_MS'), 'worker 请求必须有主线程超时看门狗');

const coreImportSources = importSources(coreSrc);
assert.deepEqual(coreImportSources, ['xlsx', 'xlsx'], 'core 只允许 import xlsx(值 + 类型)');
const workerImportSources = importSources(workerSrc);
assert.deepEqual(workerImportSources, ['./sheetPreviewCore'], 'worker 只允许 import core');
// 三斜线 lib 指令必须出现在行首,按行首锚定判(注释里提到不算)
assert.ok(!/^\s*\/\/\/\s*<reference\b/m.test(workerSrc), 'worker 禁用 webworker 三斜线引用');

// ---- 动态断言:真实 TS 源码在 Node 下执行(core 为纯函数,无 DOM) ----
const core = await import(pathToFileURL(path.join(gui, 'src/services/sheetPreviewCore.ts')).href);
const protocol = await import(pathToFileURL(path.join(gui, 'src/services/sheetPreview.ts')).href);
const XLSX = await import('xlsx');

// 常量两处必须一致(core 禁止相对导入,只能各写一份)
assert.equal(protocol.MAX_SHEET_ROWS, core.MAX_SHEET_ROWS, 'MAX_SHEET_ROWS 两处不一致');
assert.equal(protocol.MAX_SHEET_COLS, core.MAX_SHEET_COLS, 'MAX_SHEET_COLS 两处不一致');
assert.equal(protocol.MAX_SHEET_ROWS, 500);
assert.equal(protocol.MAX_SHEET_COLS, 100);
assert.equal(protocol.XLSX_MAX_BYTES, 32 * 1024 * 1024);

// 1000×200:大表只回传 500×100,维度断言是整表尺寸
const bigRows = [];
for (let r = 0; r < 1000; r++) {
  const row = new Array(200);
  for (let c = 0; c < 200; c++) row[c] = `r${r}c${c}`;
  bigRows.push(row);
}
const bigSheet = XLSX.utils.aoa_to_sheet(bigRows);
const bigWb = XLSX.utils.book_new();
XLSX.utils.book_append_sheet(bigWb, bigSheet, '大表');
const bigBytes = new Uint8Array(XLSX.write(bigWb, { type: 'array', bookType: 'xlsx' }));
fs.writeFileSync(path.join(dir, 'big-1000x200.xlsx'), bigBytes);

const parsedBig = core.parseWorkbookBytes(bigBytes);
assert.deepEqual(parsedBig.names, ['大表'], 'parse 必须回传 sheet 名列表');
// ---- zip bomb 预检:中央目录篡改夹具(不解压即拒绝) ----
const u16 = (buf, off) => buf[off] | (buf[off + 1] << 8);
const u32 = (buf, off) => (buf[off] | (buf[off + 1] << 8) | (buf[off + 2] << 16) | (buf[off + 3] << 24)) >>> 0;
const writeU32 = (buf, off, value) => {
  buf[off] = value & 0xff;
  buf[off + 1] = (value >>> 8) & 0xff;
  buf[off + 2] = (value >>> 16) & 0xff;
  buf[off + 3] = (value >>> 24) & 0xff;
};
function findEocd(buf) {
  for (let i = buf.length - 22; i >= 0; i--) {
    if (u32(buf, i) === 0x06054b50) return i;
  }
  return -1;
}
function patchedWorkbook(patch) {
  const buf = Uint8Array.from(bigBytes);
  const eocd = findEocd(buf);
  assert.ok(eocd >= 0, '夹具必须能找到 EOCD');
  patch(buf, eocd, u32(buf, eocd + 16));
  return buf;
}
// 压缩比炸弹:小压缩字节宣称 4MiB 解压
const ratioBomb = patchedWorkbook((buf, _eocd, cd) => {
  writeU32(buf, cd + 20, 1024);
  writeU32(buf, cd + 24, 4 * 1024 * 1024);
});
assert.throws(() => core.preflightWorkbookBytes(ratioBomb), /压缩比/, '高压缩比必须拒绝');
// 总量炸弹:压缩比 1:1 但总量超 128MiB
const totalBomb = patchedWorkbook((buf, _eocd, cd) => {
  const huge = 140 * 1024 * 1024;
  writeU32(buf, cd + 20, huge);
  writeU32(buf, cd + 24, huge);
});
assert.throws(() => core.preflightWorkbookBytes(totalBomb), /总尺寸/, '总解压尺寸超限必须拒绝');
// 条目数炸弹:中央目录总条目数超上限
const entryBomb = patchedWorkbook((buf, eocd) => {
  buf[eocd + 10] = 0xff;
  buf[eocd + 11] = 0xff;
});
assert.throws(() => core.preflightWorkbookBytes(entryBomb), /zip64|条目数/, '条目数/zip64 必须拒绝');
// 合法工作簿预检通过
core.preflightWorkbookBytes(bigBytes);

const big = core.extractSheetRows(parsedBig.wb, '大表');
assert.equal(big.totalRows, 1000, 'totalRows 是整表行数');
assert.equal(big.totalCols, 200, 'totalCols 是整表列数');
assert.equal(big.rows.length, 500, 'rows 只回传 500 行');
assert.equal(big.rows.length, protocol.MAX_SHEET_ROWS);
assert.ok(big.rows.every((row) => row.length === 100), '每行只回传 100 列');
assert.equal(big.truncated, true, '1000×200 必须标记截断');
assert.equal(big.rows[0][0], 'r0c0', '首单元格文本');
assert.equal(big.rows[499][99], 'r499c99', '末单元格文本(第 500 行第 100 列)');
assert.equal(big.rows[0].length, protocol.MAX_SHEET_COLS);

// 普通 sheet 文本:经真实 xlsx 写→读,验证字符串原样回传
const textWb = XLSX.utils.book_new();
XLSX.utils.book_append_sheet(
  textWb,
  XLSX.utils.aoa_to_sheet([['名称', '数量'], ['甲', 3], ['乙', null]]),
  '文本',
);
const textBytes = new Uint8Array(XLSX.write(textWb, { type: 'array', bookType: 'xlsx' }));
const parsedText = core.parseWorkbookBytes(textBytes);
assert.deepEqual(parsedText.names, ['文本']);
const text = core.extractSheetRows(parsedText.wb, '文本');
assert.deepEqual(text.rows, [['名称', '数量'], ['甲', '3'], ['乙', '']]);
assert.equal(text.totalRows, 3);
assert.equal(text.totalCols, 2);
assert.equal(text.truncated, false);

// 空 sheet:直接构造 wb 对象,不依赖 write→parse 回读
const emptyWb = { SheetNames: ['空表'], Sheets: { 空表: {} } };
assert.deepEqual(core.extractSheetRows(emptyWb, '空表'), {
  rows: [],
  totalRows: 0,
  totalCols: 0,
  truncated: false,
});
assert.throws(() => core.extractSheetRows(emptyWb, '不存在'), /不存在/);

// 非 A1 起始:C5:E7 → total 3×3,首末单元格对齐数据区起点
const offsetWb = {
  SheetNames: ['偏移'],
  Sheets: {
    偏移: { '!ref': 'C5:E7', C5: { t: 's', v: '首格' }, E7: { t: 's', v: '末格' } },
  },
};
const offset = core.extractSheetRows(offsetWb, '偏移');
assert.equal(offset.totalRows, 3);
assert.equal(offset.totalCols, 3);
assert.equal(offset.rows.length, 3);
assert.equal(offset.rows[0][0], '首格');
assert.equal(offset.rows[2][2], '末格');
assert.equal(offset.truncated, false);

// __proto__ 过滤:直接构造 wb(字面量里的 __proto__ 不是自有属性,须用
// 无原型对象承载),验证既不拿 Object.prototype 当 sheet,也被名字过滤
const protoSheets = Object.create(null);
protoSheets['__proto__'] = { '!ref': 'A1', A1: { t: 's', v: '泄漏' } };
protoSheets['constructor'] = { '!ref': 'A1', A1: { t: 's', v: '泄漏' } };
protoSheets['正常'] = { '!ref': 'A1', A1: { t: 's', v: '可见' } };
const protoWb = { SheetNames: ['__proto__', 'constructor', '正常'], Sheets: protoSheets };
assert.equal(Object.prototype.hasOwnProperty.call(protoSheets, '__proto__'), true);
assert.deepEqual(core.filterSheetNames(protoWb.SheetNames), ['正常']);
assert.throws(() => core.extractSheetRows(protoWb, '__proto__'), /非法工作表名/);
assert.throws(() => core.extractSheetRows(protoWb, 'constructor'), /非法工作表名/);
assert.equal(core.extractSheetRows(protoWb, '正常').rows[0][0], '可见');

console.log('OK: 分层/常量/预检(zip bomb)/1000×200 截断/维度/首末单元格/空 sheet/非 A1 起始/__proto__ 过滤/普通文本 全部通过');
console.log('残余风险:');
console.log('  - sheet 维度无法在不解压时可靠预检:以中央目录总解压尺寸上限 + 500×100 截断 fail-closed');
console.log('  - worker 内 SheetJS 同步解析不能自中断:主线程 20s 看门狗 terminate 兜底');
console.log('  - 500×100=5 万 td 仍在主线程同步建 DOM;进度/细粒度取消记跟进');
