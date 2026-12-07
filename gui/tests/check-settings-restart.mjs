// 静态契约(P1-11):设置保存后不得再承诺"下一条任务自动重启"——
// 仅保存不会停止内核,sendTask 也不会重启。文案必须明确需手动重启。
// 运行:node gui/tests/check-settings-restart.mjs
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';

const gui = fileURLToPath(new URL('../', import.meta.url));
const src = fs
  .readFileSync(path.join(gui, 'src/components/SettingsModal.vue'), 'utf8')
  .replace(/\r\n/g, '\n');

assert.ok(!/下一条任务发送时自动重启/.test(src), '不得再承诺下一条任务自动重启');
// 仅保存分支不得出现"自动重启"承诺(save(true) 分支显式 stop 后的说明不在此列)
const manualBranch = src.slice(src.indexOf('} else {', src.indexOf('if (restart)')));
assert.ok(
  !/自动.*重启/.test(manualBranch.slice(0, manualBranch.indexOf('emit("close")'))),
  '仅保存分支不得暗示自动重启',
);
assert.ok(/保存并重启内核/.test(src), '必须保留显式重启入口');
assert.ok(/仅保存不会自动重启/.test(src), '提示必须说明仅保存不会自动重启');
assert.ok(
  /需点「保存并重启内核」\(或重启应用\)后生效/.test(src),
  '仅保存分支必须提示手动重启',
);

console.log('OK: 设置保存文案不再承诺自动重启,明确需手动重启');