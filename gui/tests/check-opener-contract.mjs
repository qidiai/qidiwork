#!/usr/bin/env node
// F-3 静态防回退契约(0.1.18):前端不得重新引入 @tauri-apps/plugin-opener,
// 也不得放宽 opener 权限;外部打开统一走后端窄命令。
//
// 覆盖:
// 1. gui/package.json 与 gui/package-lock.json 不含 @tauri-apps/plugin-opener;
// 2. gui/src 不含 plugin-opener / openUrl / openPath / plugin:opener 引用;
// 3. capabilities/*.json 未授予 opener:allow-open-url / opener:allow-open-path;
// 4. lib.rs 在 invoke_handler 中注册 open_external_url / open_login_uri / open_bid_report;
// 5. commands.rs 定义 open_external_url / open_bid_report,auth.rs 定义 open_login_uri;
// 6. RECHARGE_ENTRY_ENABLED 开关与门控仍存在(值不强制;深链绑定/弹窗门控细节
//    由 gui/tests/check-recharge-contract.mjs 断言,本脚本不重复)。
//
// 用法:node gui/tests/check-opener-contract.mjs

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const guiDir = fileURLToPath(new URL("../", import.meta.url));
const repoRoot = path.dirname(guiDir);

function read(relative) {
  return fs.readFileSync(path.join(repoRoot, relative), "utf8").replace(/\r\n/g, "\n");
}

function readJson(relative) {
  return JSON.parse(read(relative));
}

function walk(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walk(full, out);
    else out.push(full);
  }
  return out;
}

function section(name, fn) {
  try {
    fn();
    console.log(`✓ ${name}`);
  } catch (error) {
    console.error(`✗ ${name}`);
    throw error;
  }
}

// ------------------------------------------ 1. 前端依赖不引入 plugin-opener

section("package.json 与 package-lock.json 不含 @tauri-apps/plugin-opener", () => {
  const pkgText = read("gui/package.json");
  assert.ok(
    !pkgText.includes("@tauri-apps/plugin-opener"),
    "gui/package.json 不得包含 @tauri-apps/plugin-opener(0.1.16 起前端不再直接打开外部链接)",
  );
  const pkg = JSON.parse(pkgText);
  for (const field of [
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
  ]) {
    const deps = pkg[field] ?? {};
    assert.ok(
      !Object.keys(deps).some((name) => name.includes("plugin-opener")),
      `gui/package.json ${field} 不得包含 plugin-opener`,
    );
  }

  const lockText = read("gui/package-lock.json");
  assert.ok(
    !lockText.includes("@tauri-apps/plugin-opener"),
    "gui/package-lock.json 不得残留 @tauri-apps/plugin-opener",
  );
  assert.ok(
    !lockText.includes("plugin-opener"),
    "gui/package-lock.json 不得出现任何 plugin-opener 包条目",
  );
});

// ------------------------------------------------- 2. 前端源码不引用 opener

section("gui/src 无 plugin-opener / openUrl / openPath 引用", () => {
  const files = walk(path.join(guiDir, "src"));
  assert.ok(files.length > 0, "gui/src 下未找到任何文件");

  const forbidden = [
    ["plugin-opener", /plugin-opener/],
    ["plugin:opener", /plugin:opener/i],
    ["openUrl", /\bopenUrl\b/],
    ["openPath", /\bopenPath\b/],
  ];

  // 按源码原文检查(含注释):当前 gui/src 连注释也没有这三个 token。
  // 已知非命中项:plugin-deep-link 的 onOpenUrl(词边界不匹配)、
  // rel="noopener" 与注释里的泛称 opener;它们都不是 opener 插件引用。
  for (const file of files) {
    const source = fs.readFileSync(file, "utf8");
    const label = path.relative(repoRoot, file);
    for (const [name, pattern] of forbidden) {
      assert.ok(!pattern.test(source), `${label}: 不得引用 ${name}`);
    }
  }
});

// ----------------------------------------------------- 3. opener 权限收紧

section("capability 未授予 opener:allow-open-url / opener:allow-open-path", () => {
  const capabilityFiles = walk(path.join(guiDir, "src-tauri", "capabilities")).filter((file) =>
    file.endsWith(".json"),
  );
  assert.ok(capabilityFiles.length > 0, "gui/src-tauri/capabilities 下未找到任何 .json");

  for (const file of capabilityFiles) {
    const label = path.relative(repoRoot, file);
    const capability = JSON.parse(fs.readFileSync(file, "utf8").replace(/\r\n/g, "\n"));
    assert.ok(
      Array.isArray(capability.permissions),
      `${label} 缺少 permissions 数组`,
    );
    const identifiers = capability.permissions.map((permission) =>
      typeof permission === "string" ? permission : (permission?.identifier ?? ""),
    );

    assert.ok(
      !identifiers.includes("opener:allow-open-url"),
      `${label}: 不得授予 opener:allow-open-url(外部链接走 open_external_url / open_login_uri)`,
    );
    assert.ok(
      !identifiers.includes("opener:allow-open-path"),
      `${label}: 不得授予 opener:allow-open-path(体检报告走 open_bid_report)`,
    );

    const openerPermissions = identifiers.filter(
      (identifier) => typeof identifier === "string" && identifier.startsWith("opener:"),
    );
    assert.deepEqual(
      openerPermissions,
      [],
      `${label}: 不得再放开任何 opener:* 权限: ${openerPermissions.join(", ")}`,
    );
  }
});

// ---------------------------------------------------- 4. lib.rs 注册窄命令

section("lib.rs 注册 open_external_url / open_login_uri / open_bid_report", () => {
  const lib = read("gui/src-tauri/src/lib.rs");
  const handler = lib.match(
    /invoke_handler\s*\(\s*tauri::generate_handler!\s*\[([\s\S]*?)\]\s*\)/,
  );
  assert.ok(handler, "lib.rs 未找到 invoke_handler(tauri::generate_handler![...])");

  const registered = handler[1]
    .split(",")
    .map((entry) => entry.trim())
    .filter(Boolean);

  for (const [entry, command] of [
    ["commands::open_external_url", "open_external_url"],
    ["auth::open_login_uri", "open_login_uri"],
    ["commands::open_bid_report", "open_bid_report"],
  ]) {
    assert.ok(
      registered.includes(entry),
      `lib.rs 的 invoke_handler 未注册 ${entry}(前端 invoke("${command}") 将失败)`,
    );
  }
});

// ------------------------------------------------- 5. Rust 侧命令定义

section("commands.rs / auth.rs 定义三个后端窄命令", () => {
  const commands = read("gui/src-tauri/src/commands.rs");
  const auth = read("gui/src-tauri/src/auth.rs");

  assert.ok(
    /#\[tauri::command\]\s*pub\s+async\s+fn\s+open_external_url\s*\(\s*url:\s*String\s*\)\s*->\s*Result<\(\)\s*,\s*String>/.test(
      commands,
    ),
    "commands.rs 缺少 #[tauri::command] open_external_url(url: String) -> Result<(), String>",
  );
  assert.ok(
    /#\[tauri::command\]\s*pub\s+async\s+fn\s+open_bid_report\s*\(\s*project_dir:\s*String\s*,\s*report_path:\s*String\s*\)\s*->\s*Result<\(\)\s*,\s*String>/.test(
      commands,
    ),
    "commands.rs 缺少 #[tauri::command] open_bid_report(project_dir: String, report_path: String) -> Result<(), String>",
  );
  assert.ok(
    /#\[tauri::command\]\s*pub\s+async\s+fn\s+open_login_uri\s*\(\s*uri:\s*String\s*\)\s*->\s*Result<\(\)\s*,\s*String>/.test(
      auth,
    ),
    "auth.rs 缺少 #[tauri::command] open_login_uri(uri: String) -> Result<(), String>",
  );
});

// ---------------------------------------------------- 6. 充值入口门控存在

section("RECHARGE_ENTRY_ENABLED 门控仍存在(值不强制)", () => {
  const recharge = read("gui/src/composables/useRecharge.ts");
  assert.ok(
    /export const RECHARGE_ENTRY_ENABLED\s*=\s*(?:true|false)\s*;/.test(recharge),
    "useRecharge.ts 应导出布尔开关 RECHARGE_ENTRY_ENABLED(true/false 均可)",
  );
  const app = read("gui/src/App.vue");
  assert.ok(
    app.includes("RECHARGE_ENTRY_ENABLED"),
    "App.vue 应引用 RECHARGE_ENTRY_ENABLED 作为入口门控",
  );
  // 深链绑定是否严格包在 if (RECHARGE_ENTRY_ENABLED) 内、RechargeModal 是否
  // v-if="RECHARGE_ENTRY_ENABLED && rechargeOpen",由 check-recharge-contract.mjs
  // 逐项断言,此处不重复。
});

console.log("\nopener 契约检查通过。");
