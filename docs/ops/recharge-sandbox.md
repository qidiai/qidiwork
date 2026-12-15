# 充值入口与沙箱联调（GUI）

本文说明桌面端充值入口如何连本地 `services/payment-sandbox` 与独立充值网页
`website/qidi-pay`，以及从沙箱走到生产前必须补齐的事项。

> **当前发布状态（0.1.17，0.1.16 起隐藏）**：GUI 设置页的「充值 / 查看额度」入口已默认隐藏（`gui/src/composables/useRecharge.ts` 的 `RECHARGE_ENTRY_ENABLED = false`），因为 `pay.qidiai.ltd` 生产站点、真实支付前端与商户凭据均未就绪（域名当前无法解析）。0.1.15 曾保留暴露，普通用户点击会连本机沙箱失败；隐藏期间外部 `qidiwork://recharge/return?...` 回跳同样被忽略（见 §5）。真实支付完成验收后改回 `true` 并在发布环境注入正式 `QIDI_PAYMENT_API_URL` / `QIDI_PAYMENT_WEB_URL` 即可恢复。上线前须完成 §8 与 `qidiwork-docs/交接/2026-12-15-充值生产化评估.md`。

本文档只描述充值子系统：GUI（Rust 命令、弹窗、深链监听）、
`services/payment-sandbox`（CORS、同源联调脚本、测试）、`website/qidi-pay`
（fragment 票据）及其 CI/部署相关内容。仓库其他模块（包括 `lib.rs`、
`commands.rs`、CLI、CHANGELOG 及其他功能）也有并行修复，未在本文展开。

## 1. 组成与数据流

```
GUI (Rust: recharge.rs)
  ├─ GET  {QIDI_PAYMENT_API_URL}/v1/wallet          读取双额度
  ├─ POST {QIDI_PAYMENT_API_URL}/v1/auth/ticket     用 Bearer 换一次性票据
  └─ 打开 {QIDI_PAYMENT_WEB_URL}/login#ticket=...   系统浏览器（fragment）
                │
                ▼
website/qidi-pay  ── 从 location.hash 读 ticket ──► POST /v1/auth/exchange
                │                                     ↳ HttpOnly 会话 Cookie
                │                                     ↳ replaceState 清除 fragment
                ▼
        支付完成 /success → qidiwork://recharge/return?order_id=...
                │
                ▼
GUI 深链监听 → recharge_refresh → 刷新额度 + pushSystem 提示
```

纪律：

- access token、sandbox token、一次性票据**只存在于 Rust 侧**；前端只拿到
  `{user_id, usage_credits, project_credits, version, updated_at, sandbox}` 与
  `{opened, expires_at}`。
- 票据只出现在「Rust → 系统浏览器」跳转 URL 的 **fragment** 中：fragment
  不发给服务器，因此不会进入 nginx access log、Referer 或任何服务端日志；
  网页交换成功后立刻 `history.replaceState` 抹掉地址栏里的 fragment。
- 所有服务地址都经 `url::Url` 真解析校验：非 loopback 必须 HTTPS，拒绝内嵌
  凭据、查询串、锚点。

## 2. 启动沙箱服务

```bash
cd services/payment-sandbox
python -m venv .venv && . .venv/bin/activate      # Windows: .venv\Scripts\activate
pip install -e ".[dev]"

cp .env.example .env
python -c "import secrets; print(secrets.token_urlsafe(32))"   # 写入 SANDBOX_API_TOKEN
python -m payment_sandbox.main --env-file .env
```

确认：

```bash
curl -s http://127.0.0.1:8088/v1/health
```

默认监听 `127.0.0.1:8088`，sandbox 模式下 OpenAPI 文档在
`http://127.0.0.1:8088/docs`。

## 3. 启动充值网页（推荐：单端口同源）

`services/payment-sandbox/scripts/serve-sandbox.py` 只用标准库，在 8787 同时
提供静态站点与 `/api` 反代（去掉 `/api` 前缀转发到 `127.0.0.1:8088`），
浏览器只看到 `http://127.0.0.1:8787` 一个源，HttpOnly Cookie 同源生效，
无需 CORS：

```bash
python services/payment-sandbox/scripts/serve-sandbox.py
# 可调参数：
#   --port 8787 --host 127.0.0.1 --api http://127.0.0.1:8088 \
#   --web-root website/qidi-pay
```

- 首页：`http://127.0.0.1:8787/`
- 登录回调：`http://127.0.0.1:8787/login#ticket=...`（脚本直接返回
  `login/index.html`，不 301；ticket 在 fragment，由页面脚本读取）
- 支付结果：`http://127.0.0.1:8787/success?order_id=...`
- 终端日志只记方法与路径，不打印查询串。

如果坚持用 `python -m http.server 8787` 或把网页部署在别的源：

- 必须让 `window.__QIDI_PAY_API__` 指向 `http://127.0.0.1:8088`；
- payment-sandbox 已内置 CORS 白名单（默认 `http://127.0.0.1:8787`、
  `http://localhost:8787`、`https://pay.qidiai.ltd`），回显精确 Origin +
  `Access-Control-Allow-Credentials: true`，预检允许 `Content-Type`、
  `X-CSRF-Token`、`Idempotency-Key`；白名单外 Origin 无 CORS 响应头，
  变更请求还会被 403 拦下；
- 自定义端口/域名要同步改 `ALLOWED_ORIGINS`（逗号分隔）。

## 4. GUI 配置

GUI 从**进程环境变量**读取配置（不是 `config.toml`）：

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `QIDI_PAYMENT_API_URL` | `http://127.0.0.1:8088` | 支付服务基址 |
| `QIDI_PAYMENT_WEB_URL` | `http://127.0.0.1:8787` | 充值网页基址 |
| `QIDI_PAYMENT_SANDBOX_TOKEN` | 空 | 仅本地沙箱使用，须与 `.env` 的 `SANDBOX_API_TOKEN` 一致 |

身份选择规则：

- **沙箱模式**：API 基址是本机回环（`127.0.0.1` / `localhost` / `::1`）**且**
  `QIDI_PAYMENT_SANDBOX_TOKEN` 非空 → `Authorization: Bearer <sandbox token>`
  + `X-Mock-User: <auth.json 当前 scope 的 user_id>`。
- **生产模式**：其余情况（含远端地址误配 sandbox token）→ 使用
  `auth.json` 里 QIDI JWT。sandbox token 绝不会发往远端。

地址校验：

- 只接受 `http` / `https`；非 loopback 主机必须 `https://`；
- 不得带内嵌凭据（`user:pass@`）、查询串或 `#锚点`；
- 末尾 `/` 会被规范化去掉。

启动 GUI（PowerShell 示例）：

```powershell
$env:QIDI_PAYMENT_API_URL = "http://127.0.0.1:8088"
$env:QIDI_PAYMENT_WEB_URL = "http://127.0.0.1:8787"
$env:QIDI_PAYMENT_SANDBOX_TOKEN = "<与 .env 的 SANDBOX_API_TOKEN 相同>"
cd gui
npm run tauri dev
```

## 5. 深链

- 协议：`qidiwork://recharge/return?order_id=<1-64 位 [A-Za-z0-9_-]>`
- 安装包（NSIS）会按 `gui/src-tauri/tauri.conf.json` 的
  `plugins.deep-link.desktop.schemes = ["qidiwork"]` 注册协议。
- 开发态未经过安装器，`lib.rs` 在 setup 里调用 `register_all()` 兜底注册；
  失败只告警，不影响其他功能。
- Windows/Linux 的「应用已运行」回跳依赖 `tauri-plugin-single-instance` 的
  `deep-link` feature：第二实例把 URL 转发给已运行实例，再触发
  `deep-link://new-url`。
- 前端（`useRecharge.ts`）监听该事件，并用 `getCurrent()` 补查一次冷启动 URL；
  同一 `order_id` 的重复回调只刷新一次，非法参数只提示「已忽略」。
- capability 已加 `deep-link:default`（仅 `get_current`），没有放开注册/注销命令。
- **入口隐藏期间深链回跳被忽略**：`RECHARGE_ENTRY_ENABLED = false` 时，
  `App.vue` 不调用 `bindRechargeReturn`、也不渲染 `RechargeModal`。此时外部
  `qidiwork://recharge/return?order_id=...` 不会触发 `recharge_refresh`，不会
  弹窗，也不会出现「充值页面已返回」提示（静默忽略，不报错）。把开关改回
  `true` 后恢复本节与 §6 所述监听、刷新、弹窗行为；`useRecharge.ts` 中的
  解析与去重逻辑始终保留，只有 App 层绑定与渲染受开关门控。

手工验证深链（PowerShell）：

```powershell
Start-Process "qidiwork://recharge/return?order_id=ord_9001"
```

预期：GUI 前台弹出充值弹窗，会话区出现「充值页面已返回（订单 ord_9001）」与
刷新后的额度提示；重复执行同一 URL 不会重复刷屏。

## 6. 沙箱 E2E

1. 启动 payment-sandbox 与充值网页，设置三个环境变量后启动 GUI。
2. 设置 → 账号区 →「💳 充值 / 查看额度」：弹窗显示 `使用量额度` / `项目次数`，
   并出现「当前连接本地沙箱服务」提示。
3. 点「去充值」：系统浏览器打开
   `http://127.0.0.1:8787/login#ticket=...`，页面从 fragment 换会话、清除 fragment 后进入首页。
4. 首页选套餐 → 创建订单 →「模拟支付成功」→ 进入结果页。
5. 结果页点「返回 QidiWork」→ 深链回跳 → 弹窗自动打开并刷新额度。
   也可手工模拟入账：

   ```bash
   BASE=http://127.0.0.1:8088
   H="Authorization: Bearer $SANDBOX_API_TOKEN"
   curl -s -X POST $BASE/v1/payments/mock/confirm -H "$H" \
     -H 'content-type: application/json' \
     -d '{"order_id":"ord_9001","outcome":"success"}'
   ```

6. 弹窗点「刷新」，确认 `usage_credits` / `project_credits` 已到账。

## 7. 故障排查

| 现象 | 排查 |
| --- | --- |
| 「未登录:请先登录 QIDI 账号」 | 生产模式需要 `~/.qidi/auth.json` 当前 scope 的 token；先在设置里登录 |
| 401/403 +「重新登录」 | JWT 过期，或 sandbox token 与 `.env` 不一致 |
| 「无法连接读取额度」 | 服务未启动/端口不是 8088；检查 `QIDI_PAYMENT_API_URL` |
| 「QIDI_PAYMENT_WEB_URL 在非本机地址必须使用 https」 | 生产域名必须 HTTPS 基址 |
| 浏览器打开 404 | `QIDI_PAYMENT_WEB_URL` 未指向 `website/qidi-pay` 的部署根 |
| 深链没有回到应用 | 协议未注册（安装包/`register_all` 失败）；确认没有其他实例占用 |
| 深链回跳无任何反应、不弹充值窗 | 0.1.16 默认 `RECHARGE_ENTRY_ENABLED = false`，入口隐藏期间深链被有意忽略；恢复入口后才会监听并刷新额度 |
| 回跳后额度未变 | 支付回调尚未入账；在弹窗点「刷新」或查 `/v1/wallet` |

## 8. 上生产前必须完成

1. `QIDI_PAYMENT_API_URL` / `QIDI_PAYMENT_WEB_URL` 换成 HTTPS 正式域名
   （如 `https://pay.qidiai.ltd`），并确认证书链可用。
2. **不要**在生产环境设置 `QIDI_PAYMENT_SANDBOX_TOKEN`；生产身份使用
   QIDI JWT（服务端配置 JWKS/issuer/audience）。
3. 支付服务关闭 mock provider，接入真实商户回调、退款与对账；`/v1/payments/mock/confirm`
   必须在生产不可用。
4. CORS/Origin 白名单已内置（默认含 `https://pay.qidiai.ltd`，生产会自动
   过滤非 https 源）；仍需按正式域名复核 `ALLOWED_ORIGINS`、`COOKIE_SECURE=true`、
   CSP 与 `connect-src`。
5. 深链协议随正式安装包注册；升级/卸载路径需要验证旧协议项被正确替换。
6. 票据、订单、回调日志按支付与等保要求留存并脱敏；确认 GUI 日志不含票据。
   nginx 示例使用 `qidi_pay_safe` access log（不记 URI/args），票据又只走
   fragment，两层保证 ticket 不落日志。
7. 真实收款前完成 ICP/支付资质/隐私政策/发票与客服流程（见
   `website/qidi-pay/README.md` 的合规清单）。
