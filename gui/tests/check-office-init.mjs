// 静态契约:xlsx 之外的办公初始化(P1-10)不得因一次失败永久毒化。
// 运行:node gui/tests/check-office-init.mjs
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';

const gui = fileURLToPath(new URL('../', import.meta.url));
const read = (relative) =>
  fs.readFileSync(path.join(gui, relative), 'utf8').replace(/\r\n/g, '\n');

const office = read('src/composables/useOffice.ts');
const artifact = read('src/components/ArtifactPanel.vue');
const sidebar = read('src/components/WorkspaceSidebar.vue');

// 1) bound 必须在 listen + 首次扫描之后才置位
const boundAt = office.indexOf('bound = true');
const listenAt = office.indexOf('await listen<');
const scanAt = office.indexOf('await refreshWorkspaces()');
assert.ok(boundAt >= 0, 'initOffice 必须设置 bound');
assert.ok(listenAt >= 0 && scanAt >= 0, 'initOffice 必须先建立监听并首次扫描');
assert.ok(boundAt > listenAt, 'bound 不得在 listen 前置位');
assert.ok(boundAt > scanAt, 'bound 不得在首次扫描前置位');

// 2) 失败必须解绑半成品监听并复位(可重试)
assert.ok(/catch\s*\(e\)[\s\S]{0,400}unlisten\(\)/.test(office), '失败分支必须解绑监听');
assert.ok(office.includes('initInFlight = null'), '失败/完成后必须清空 in-flight 锁');
assert.ok(!/^\s*bound = true;\s*$/m.test(office.split('export function initOffice')[0]), '模块顶层不得前置 bound');

// 3) 两个调用点必须各自 catch,任一失败不拖垮另一条初始化链
assert.ok(/initOffice\(\)\.catch/.test(artifact), 'ArtifactPanel 必须独立 catch initOffice');
assert.ok(
  /try\s*\{\s*await initOffice\(\)/.test(sidebar),
  'WorkspaceSidebar 必须 try/catch initOffice',
);

console.log('OK: initOffice 成功后才置位 / 失败可重试 / 两个调用点独立 catch');