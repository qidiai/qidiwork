#!/usr/bin/env node
// 充值入口契约检查(静态 + 纯函数行为)。
//
// 覆盖:
// 1. 深链格式 qidiwork://recharge/return?order_id=... 与充值网页契约一致,
//    解析器拒绝非法订单号/错误主机/错误路径;
// 2. 前端源码不出现 localStorage/sessionStorage 保存 token/JWT/ticket 的写法,
//    也不出现 JWT/密钥字面量;
// 3. invoke 命令参数使用 camelCase(orderId ↔ Rust order_id);
// 4. 沙箱身份标识(QIDI_PAYMENT_SANDBOX_TOKEN / X-Mock-User / sandbox 标记)
//    与插件/权限配置齐全;
// 5. 票据不进入返回体或日志。
// 6. 充值入口开关 RECHARGE_ENTRY_ENABLED 同时门控深链绑定与弹窗渲染,
//    隐藏期间外部回跳被忽略(不刷新额度、不弹窗)。
//
// 用法:node gui/tests/check-recharge-contract.mjs

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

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
    else if (/\.(ts|vue|js|mjs)$/.test(entry.name)) out.push(full);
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

async function sectionAsync(name, fn) {
  try {
    await fn();
    console.log(`✓ ${name}`);
  } catch (error) {
    console.error(`✗ ${name}`);
    throw error;
  }
}

// ---------------------------------------------------------------- 1. 深链

const linkModule = await import(
  pathToFileURL(path.join(guiDir, "src/services/rechargeLink.ts")).href
);

section("深链格式与解析器", () => {
  assert.equal(linkModule.RECHARGE_RETURN_URL, "qidiwork://recharge/return");
  assert.equal(
    linkModule.parseRechargeReturn("qidiwork://recharge/return?order_id=ord_9001"),
    "ord_9001",
  );
  // 尾斜杠、连字符/下划线订单号都接受。
  assert.equal(
    linkModule.parseRechargeReturn("qidiwork://recharge/return/?order_id=QW-2026_12"),
    "QW-2026_12",
  );
  // 非法形状一律拒绝。
  assert.equal(linkModule.parseRechargeReturn("qidiwork://recharge/return"), null);
  assert.equal(
    linkModule.parseRechargeReturn("qidiwork://recharge/return?order_id=ord%209001"),
    null,
  );
  assert.equal(
    linkModule.parseRechargeReturn("qidiwork://recharge/return?order_id=" + "a".repeat(65)),
    null,
  );
  assert.equal(
    linkModule.parseRechargeReturn("https://evil.example/recharge/return?order_id=ord_1"),
    null,
  );
  assert.equal(
    linkModule.parseRechargeReturn("qidiwork://other/return?order_id=ord_1"),
    null,
  );
  assert.equal(
    linkModule.parseRechargeReturn("qidiwork://recharge/other?order_id=ord_1"),
    null,
  );
  assert.equal(
    linkModule.parseRechargeReturn("qidiwork://user@recharge/return?order_id=ord_1"),
    null,
  );
  assert.equal(linkModule.parseRechargeReturn(""), null);
});

section("充值网页使用同一深链契约", () => {
  const api = read("website/qidi-pay/assets/api.js");
  assert.ok(api.includes("qidiwork://recharge/return"), "充值网页缺少深链前缀");
  assert.ok(api.includes("order_id"), "充值网页深链缺少 order_id 参数");
});

// ------------------------------------------------ 1b. 深链去重（可执行）

/**
 * 加载真实的 useRecharge.ts 进行行为测试。
 *
 * Node 的类型擦除要求显式扩展名,而源码里的 `../services/rechargeLink`
 * 是无扩展名的 Vue/Vite 写法;这里把 import 行换成等价桩(真实的解析器
 * 仍从 rechargeLink.ts 加载),其余逻辑原样执行。
 */
async function loadRechargeComposable() {
  const source = read("gui/src/composables/useRecharge.ts");
  const body = source.replace(/^import .*;$/gm, "");
  const parserUrl = pathToFileURL(
    path.join(guiDir, "src/services/rechargeLink.ts"),
  ).href;
  const stubs = [
    `import { parseRechargeReturn } from ${JSON.stringify(parserUrl)};`,
    "const ref = (value) => ({ value });",
    "const invoke = () => { throw new Error('invoke unavailable in contract check'); };",
    "const getCurrent = async () => [];",
    "const onOpenUrl = async () => () => {};",
  ].join("\n");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "qidi-recharge-"));
  const file = path.join(dir, "useRecharge.ts");
  fs.writeFileSync(file, `${stubs}\n${body}`, "utf8");
  try {
    const url = `${pathToFileURL(file).href}?v=${Date.now()}-${Math.random()}`;
    return await import(url);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

const flushMicrotasks = () => new Promise((resolve) => setTimeout(resolve, 0));

{
  const recharge = await loadRechargeComposable();
  const link = (id) => `qidiwork://recharge/return?order_id=${id}`;

  try {
    await sectionAsync("深链去重：失败可重试，成功后才去重", async () => {
      const calls = [];
      const invalid = [];
      let shouldFail = true;
      const handlers = {
        onReturn: async (orderId) => {
          calls.push(orderId);
          if (shouldFail) throw new Error("refresh failed");
        },
        onInvalid: () => invalid.push(true),
      };
      const retryId = "ord_retry_1";

      recharge.dispatchReturnUrls([link(retryId)], handlers);
      await flushMicrotasks();
      assert.deepEqual(calls, [retryId], "首次回跳应调用 onReturn");
      assert.equal(
        recharge.handledOrderIds.has(retryId),
        false,
        "失败不得记入 handledOrderIds",
      );

      // 失败后同一订单再次回跳必须允许重试。
      recharge.dispatchReturnUrls([link(retryId)], handlers);
      await flushMicrotasks();
      assert.deepEqual(calls, [retryId, retryId], "失败后应允许同一订单重试");

      shouldFail = false;
      recharge.dispatchReturnUrls([link(retryId)], handlers);
      await flushMicrotasks();
      assert.deepEqual(calls, [retryId, retryId, retryId], "成功后应完成一次刷新");
      assert.equal(recharge.handledOrderIds.has(retryId), true, "成功后应记入去重集合");

      // 成功后的重复回跳不再触发。
      recharge.dispatchReturnUrls([link(retryId)], handlers);
      await flushMicrotasks();
      assert.equal(calls.length, 3, "已成功的订单不得重复刷新");

      // 非法 URL 只走 onInvalid。
      recharge.dispatchReturnUrls(["qidiwork://recharge/return?order_id=bad id"], handlers);
      assert.equal(invalid.length, 1, "非法深链应回调 onInvalid");
      assert.equal(calls.length, 3);
    });

    await sectionAsync("深链去重：同批次重复/并发只触发一次", async () => {
      const calls = [];
      let release;
      const handlers = {
        onReturn: (orderId) => {
          calls.push(orderId);
          return new Promise((resolve) => {
            release = resolve;
          });
        },
      };
      const id = "ord_concurrent_1";
      recharge.dispatchReturnUrls([link(id), link(id)], handlers);
      await flushMicrotasks();
      assert.deepEqual(calls, [id], "处理中的订单不得被同批重复 URL 再次触发");
      release();
      await flushMicrotasks();
      assert.equal(recharge.handledOrderIds.has(id), true);
    });

    await sectionAsync("App 回跳 handler：首次刷新失败后同一深链可再次刷新", async () => {
      const refreshCalls = [];
      const opened = [];
      const notices = [];
      let shouldFail = true;
      const deps = {
        refresh: async (orderId) => {
          refreshCalls.push(orderId);
          if (shouldFail) throw new Error("network down");
          return {
            user_id: "u_1",
            usage_credits: 10,
            project_credits: 2,
            version: 1,
            updated_at: "2026-12-07T00:00:00Z",
            sandbox: true,
          };
        },
        open: (wallet) => opened.push(wallet),
        notify: (message) => notices.push(message),
      };
      const handlers = { onReturn: (orderId) => recharge.handleRechargeReturn(orderId, deps) };
      const id = "ord_app_retry_1";

      recharge.dispatchReturnUrls([link(id)], handlers);
      await flushMicrotasks();
      assert.deepEqual(refreshCalls, [id], "首次回跳应真实调用刷新依赖");
      assert.equal(
        recharge.handledOrderIds.has(id),
        false,
        "刷新失败不得把订单记为 handled（否则同一深链无法重试）",
      );

      shouldFail = false;
      recharge.dispatchReturnUrls([link(id)], handlers);
      await flushMicrotasks();
      assert.deepEqual(
        refreshCalls,
        [id, id],
        "首次失败后同一深链必须再次调用 recharge_refresh",
      );
      assert.equal(recharge.handledOrderIds.has(id), true, "成功后应记入去重集合");
      assert.ok(
        opened.some((wallet) => wallet && wallet.project_credits === 2),
        "成功后应打开充值弹窗并带入额度",
      );
      assert.ok(notices.some((message) => message.includes("失败")), "失败应提示用户");
    });
  } finally {
    recharge.handledOrderIds.clear();
  }
}

// ------------------------------------------------ 1c. App handler 不吞错

section("App 深链 handler 复用共享实现且失败重新抛出", () => {
  const app = read("gui/src/App.vue");
  assert.ok(
    /refreshAfterRecharge\(orderId,\s*\{\s*notify:\s*pushSystem\s*\}\)/.test(app),
    "App.vue 必须把深链交给 useRecharge 的共享 handler",
  );
  assert.ok(
    !app.includes("refreshRechargeWallet(orderId)"),
    "App.vue 不应再内联刷新逻辑（避免自己 catch 吞错）",
  );
  const composable = read("gui/src/composables/useRecharge.ts");
  const start = composable.indexOf("export async function handleRechargeReturn");
  assert.ok(start >= 0, "useRecharge 缺少 handleRechargeReturn");
  const handler = composable.slice(start, start + 1200);
  assert.ok(/catch[\s\S]*?throw e;/.test(handler), "handler 失败必须重新抛出，供去重层重试");
});

// ------------------------------------------------ 1d. 票据只走 fragment

section("票据只走 URL fragment", () => {
  const rust = read("gui/src-tauri/src/recharge.rs");
  assert.ok(
    /set_fragment\(Some\(&format!\("ticket=/.test(rust),
    "build_login_url 必须把 ticket 放进 fragment",
  );
  assert.ok(rust.includes("url.set_query(None)"), "登录 URL 不得携带 ticket 查询串");

  const pay = read("website/qidi-pay/assets/pay.js");
  assert.ok(
    pay.includes("api.parseLoginTicket(locate.hash)"),
    "登录页必须从 location.hash 解析 ticket",
  );
  assert.ok(
    !/URLSearchParams\(locate\.search[^)]*\)\.get\('ticket'\)/.test(pay),
    "登录页不得再从 query 读取 ticket",
  );
  assert.ok(
    pay.includes("clearLoginFragment"),
    "交换成功后必须清除 fragment",
  );

  const api = read("website/qidi-pay/assets/api.js");
  assert.ok(api.includes("function parseLoginTicket"), "api.js 缺少 fragment 票据解析");

  // nginx 双保险:access log 不记录 URI/args。
  const nginx = read("website/qidi-pay/deploy/payment-sandbox.nginx.example");
  const format = nginx.match(/log_format\s+qidi_pay_safe([\s\S]*?);/);
  assert.ok(format, "nginx 示例缺少 qidi_pay_safe 日志格式");
  assert.ok(
    !/\$(?:request_uri|args|request)\b/.test(format[1]),
    "access log 不得记录请求 URI 或 args",
  );
  assert.ok(
    /access_log\s+\S+\s+qidi_pay_safe/.test(nginx),
    "nginx 示例未启用 qidi_pay_safe access log",
  );
});

// ---------------------------------------------------- 2. 前端凭证卫生

section("前端不落盘任何 token/JWT", () => {
  const files = walk(path.join(guiDir, "src"));
  const storageSecret =
    /(?:localStorage|sessionStorage)\s*\.\s*(?:setItem|getItem)\s*\(\s*["'`][^"'`]*(?:token|jwt|secret|ticket|api[_-]?key)/i;
  const jwtLiteral = /eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}/;
  const keyLiteral = /sk-[A-Za-z0-9]{20,}/;
  const bearerLiteral = /Authorization\s*:\s*["'`]\s*Bearer/i;
  const tokenIdentifiers = /\b(access_token|refresh_token|sandbox_token|SANDBOX_API_TOKEN)\b/;

  for (const file of files) {
    const source = fs.readFileSync(file, "utf8");
    const label = path.relative(repoRoot, file);
    assert.ok(!storageSecret.test(source), `${label}: 不得把凭证写入 Storage`);
    assert.ok(!jwtLiteral.test(source), `${label}: 出现疑似 JWT 字面量`);
    assert.ok(!keyLiteral.test(source), `${label}: 出现疑似 API Key 字面量`);
    assert.ok(!bearerLiteral.test(source), `${label}: 前端不得自行拼 Bearer 头`);
    assert.ok(!tokenIdentifiers.test(source), `${label}: 前端不得出现 token 标识符`);
  }
});

section("充值弹窗与命令封装不含票据", () => {
  const modal = read("gui/src/components/RechargeModal.vue");
  const composable = read("gui/src/composables/useRecharge.ts");
  for (const [label, source] of [
    ["RechargeModal.vue", modal],
    ["useRecharge.ts", composable],
  ]) {
    assert.ok(!/\bticket\b/i.test(source), `${label}: 前端不得接触 ticket`);
    assert.ok(!/order_id\s*:/.test(source), `${label}: invoke 参数必须用 camelCase`);
  }
});

// --------------------------------------------------------- 3. 命令参数

section("invoke 参数 camelCase + Rust snake_case", () => {
  const composable = read("gui/src/composables/useRecharge.ts");
  assert.ok(
    /invoke<RechargeWallet>\("recharge_refresh",\s*orderId\s*\?\s*\{\s*orderId\s*\}\s*:\s*\{\}\)/.test(
      composable,
    ),
    "recharge_refresh 必须用 { orderId } 调用",
  );
  assert.ok(
    /invoke<RechargeCheckout>\("recharge_checkout"\)/.test(composable),
    "recharge_checkout 调用缺失",
  );

  const rust = read("gui/src-tauri/src/recharge.rs");
  assert.ok(/pub async fn recharge_wallet\(/.test(rust), "缺少 recharge_wallet 命令");
  assert.ok(/pub async fn recharge_refresh\(/.test(rust), "缺少 recharge_refresh 命令");
  assert.ok(/order_id:\s*Option<String>/.test(rust), "Rust 侧应使用 order_id");
  assert.ok(/pub async fn recharge_checkout\(/.test(rust), "缺少 recharge_checkout 命令");

  const lib = read("gui/src-tauri/src/lib.rs");
  assert.ok(lib.includes("recharge::recharge_wallet"), "lib.rs 未注册 recharge_wallet");
  assert.ok(lib.includes("recharge::recharge_refresh"), "lib.rs 未注册 recharge_refresh");
  assert.ok(lib.includes("recharge::recharge_checkout"), "lib.rs 未注册 recharge_checkout");
  assert.ok(lib.includes("tauri_plugin_deep_link::init()"), "lib.rs 未注册深链插件");
});

// ------------------------------------------------------------ 4. 沙箱

section("沙箱身份标识与提示", () => {
  const rust = read("gui/src-tauri/src/recharge.rs");
  assert.ok(rust.includes("QIDI_PAYMENT_SANDBOX_TOKEN"), "缺少 sandbox token env");
  assert.ok(rust.includes('"X-Mock-User"'), "缺少 X-Mock-User 头");
  assert.ok(rust.includes("QIDI_PAYMENT_API_URL"), "缺少 API URL env");
  assert.ok(rust.includes("QIDI_PAYMENT_WEB_URL"), "缺少 Web URL env");
  assert.ok(/pub sandbox:\s*bool/.test(rust), "WalletInfo 缺少 sandbox 标记");
  assert.ok(/wallet\.sandbox\s*=\s*auth\.sandbox/.test(rust), "未回填 sandbox 标记");
  assert.ok(/401 \| 403/.test(rust) && rust.includes("重新登录"), "401 未提示重新登录");

  const modal = read("gui/src/components/RechargeModal.vue");
  assert.ok(modal.includes("wallet?.sandbox"), "充值弹窗未展示沙箱标识");
  assert.ok(modal.includes("沙箱"), "充值弹窗缺少沙箱提示文案");
});

section("票据不进入响应体或日志", () => {
  const rust = read("gui/src-tauri/src/recharge.rs");
  const checkout = rust.match(/pub struct CheckoutInfo \{([\s\S]*?)\n\}/);
  assert.ok(checkout, "未找到 CheckoutInfo");
  assert.ok(!/ticket/i.test(checkout[1]), "CheckoutInfo 不得包含 ticket 字段");

  const tracingLines = rust
    .split("\n")
    .filter((line) => line.includes("tracing::"));
  assert.ok(tracingLines.length > 0, "缺少票据签发的脱敏日志");
  for (const line of tracingLines) {
    assert.ok(!/ticket|bearer|login_url|access_token|sandbox_token/i.test(line), `日志泄漏凭据: ${line.trim()}`);
  }

  // ticket 必须仍经独立结构承载(不 Serialize),避免误把整包透传前端。
  assert.ok(!/struct TicketGrant[\s\S]{0,200}Serialize/.test(rust), "TicketGrant 不得可序列化");
});

// ------------------------------------------------------- 5. 配置与权限

section("插件、权限与打包配置", () => {
  const pkg = readJson("gui/package.json");
  assert.ok(
    pkg.dependencies["@tauri-apps/plugin-deep-link"],
    "package.json 缺少 @tauri-apps/plugin-deep-link",
  );

  const cargo = read("gui/src-tauri/Cargo.toml");
  assert.ok(
    /tauri-plugin-deep-link\s*=\s*"2\.6\.3"/.test(cargo),
    "Cargo.toml 缺少 tauri-plugin-deep-link 2.6.3",
  );
  assert.ok(
    /tauri-plugin-single-instance\s*=\s*\{[^}]*deep-link/.test(cargo),
    "single-instance 未启用 deep-link 转发",
  );

  const conf = readJson("gui/src-tauri/tauri.conf.json");
  const schemes = conf?.plugins?.["deep-link"]?.desktop?.schemes ?? [];
  assert.ok(schemes.includes("qidiwork"), "tauri.conf.json 未注册 qidiwork 协议");

  const capability = readJson("gui/src-tauri/capabilities/default.json");
  assert.ok(
    capability.permissions.includes("deep-link:default"),
    "capability 缺少 deep-link:default",
  );
  assert.ok(
    !capability.permissions.includes("opener:allow-open-url"),
    "capability 不应再授予前端 opener:allow-open-url（0.1.16 起走 open_external_url 等后端窄命令）",
  );
  assert.ok(
    !capability.permissions.includes("opener:allow-open-path"),
    "capability 不应再授予前端 opener:allow-open-path（体检报告走 open_bid_report 后端窄命令）",
  );
});

section("App.vue 绑定深链并渲染弹窗", () => {
  const app = read("gui/src/App.vue");
  assert.ok(app.includes("bindRechargeReturn"), "App.vue 未绑定充值深链");
  assert.ok(app.includes("refreshAfterRecharge"), "App.vue 未在回跳后刷新额度");
  assert.ok(app.includes("<RechargeModal"), "App.vue 未渲染充值弹窗");
  assert.ok(app.includes("rechargeOpen"), "App.vue 未管理弹窗开关");
});

section("充值入口开关同时门控深链绑定与弹窗渲染", () => {
  const app = read("gui/src/App.vue");
  const composable = read("gui/src/composables/useRecharge.ts");

  // 开关由 useRecharge 导出，true/false 均可；契约只约束门控关系，
  // 这样恢复入口时只需改开关值，不必改测试。
  assert.ok(
    /export const RECHARGE_ENTRY_ENABLED\s*=\s*(?:true|false);/.test(composable),
    "useRecharge 应导出布尔开关 RECHARGE_ENTRY_ENABLED",
  );
  assert.ok(
    /import\s*\{[\s\S]*?\bRECHARGE_ENTRY_ENABLED\b[\s\S]*?\}\s*from\s*["']\.\/composables\/useRecharge["']/.test(
      app,
    ),
    "App.vue 必须从 useRecharge 引入 RECHARGE_ENTRY_ENABLED",
  );

  // 深链绑定必须包在 if (RECHARGE_ENTRY_ENABLED) 分支内，且 enabled=true 时
  // 仍交给 handleRechargeReturn 并保留 onInvalid 兜底（行为不变）。
  const guard = app.match(
    /if\s*\(\s*RECHARGE_ENTRY_ENABLED\s*\)\s*\{\s*void\s*\(async\s*\(\)\s*=>\s*\{([\s\S]*?)\n\s*\}\)\(\);/,
  );
  assert.ok(guard, "App.vue 未用 if (RECHARGE_ENTRY_ENABLED) 门控深链绑定");
  assert.ok(
    guard[1].includes("bindRechargeReturn("),
    "bindRechargeReturn 必须在 RECHARGE_ENTRY_ENABLED 分支内绑定",
  );
  assert.ok(
    /onReturn:\s*handleRechargeReturn/.test(guard[1]),
    "enabled=true 时回跳仍应交给 handleRechargeReturn（行为不变）",
  );
  assert.ok(
    /onInvalid:/.test(guard[1]),
    "enabled=true 时仍应保留非法深链提示",
  );
  // 反向保护：全文件只能有一个 bindRechargeReturn 调用点，确保隐藏期间没有
  // 开关之外的裸绑定。
  assert.equal(
    (app.match(/\bbindRechargeReturn\(/g) ?? []).length,
    1,
    "bindRechargeReturn 只能有一个调用点（严格位于开关分支内）",
  );

  // 弹窗渲染同样受开关控制：v-if 必须同时包含开关与 rechargeOpen。
  const modalTag = app.match(/<RechargeModal\b[^>]*\/>/)?.[0] ?? "";
  assert.ok(modalTag, "App.vue 未渲染充值弹窗");
  assert.ok(
    /\bv-if="RECHARGE_ENTRY_ENABLED\s*&&\s*rechargeOpen"/.test(modalTag),
    "RechargeModal 必须以 RECHARGE_ENTRY_ENABLED && rechargeOpen 渲染",
  );
  assert.ok(
    !/<RechargeModal\b[^>]*\bv-if="rechargeOpen"/.test(app),
    "不得在开关未开启时直接按 rechargeOpen 渲染充值弹窗",
  );
});

console.log("\n充值契约检查通过。");
