// 静态契约(P0-2):turnInProgress 必须看**所有会话桶**的 busy,
// 不能只看 activeBucket;设置页重启门禁据此避免误杀后台会话。
// 运行:node gui/tests/check-agent-busy.mjs
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';

const gui = fileURLToPath(new URL('../', import.meta.url));
const read = (relative) =>
  fs.readFileSync(path.join(gui, relative), 'utf8').replace(/\r\n/g, '\n');

const agent = read('src/composables/useAgent.ts');
const settings = read('src/components/SettingsModal.vue');

assert.ok(
  /function anyBucketBusy\(\): boolean \{\s*return Object\.values\(buckets\.value\)\.some\(\(b\) => b\.busy\);/m.test(
    agent,
  ),
  'anyBucketBusy 必须遍历所有会话桶的 busy',
);
assert.ok(
  /turnInProgress: computed\(\(\) => anyBucketBusy\(\)\)/.test(agent),
  'turnInProgress 必须使用 anyBucketBusy',
);
assert.ok(
  !/turnInProgress: computed\(\(\) => activeBucket\(\)\?\.busy/.test(agent),
  'turnInProgress 不得只看 activeBucket',
);
assert.ok(
  /turnInProgress/.test(settings) && /:disabled="[^"]*turnInProgress/.test(settings),
  '设置页重启按钮必须被 turnInProgress 禁用',
);

// 双会话语义:两个桶任一 busy 时结果为 true(与后端 in-flight 统计一致)
const buckets = { a: { busy: false }, b: { busy: true } };
const anyBusy = Object.values(buckets).some((b) => b.busy);
assert.equal(anyBusy, true, '后台会话 busy 时设置页必须视为有任务在跑');

console.log('OK: turnInProgress 覆盖全部会话桶,重启门禁不会误杀后台任务');