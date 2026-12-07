# QidiWork 充值中心（pay.qidiai.ltd）

`website/qidi-pay/` 是独立部署的充值子站，纯静态 HTML/CSS/JS，不依赖构建工具与前端框架。
它只负责三件事：用一次性票据换 HttpOnly 会话、展示双额度与套餐、走沙箱支付并回跳 QidiWork。

- 本文档只描述充值子站；仓库其他模块（包括 `gui/`、`services/`、CI 与 `CHANGELOG`）也有并行修复，未在本文展开。
- 不接真实支付：支付确认接口固定为 `POST /v1/payments/mock/confirm`。
- 契约对齐 `services/payment-sandbox` 的实际实现（字段、状态与响应外包一层）。
- 会话只靠服务端下发的 HttpOnly Cookie；`csrf_token` 仅允许保存到 sessionStorage 固定键
  `qidi_pay_csrf`（登录页写入、首页恢复，随标签页关闭删除），所有变更请求（POST）携带
  `X-CSRF-Token`；禁止保存任何会话凭证、JWT 或登录票据。

## 目录结构

```
website/qidi-pay/
├── index.html                     # 首页：双额度 + 三类套餐 + 订单面板
├── login/index.html               # /login#ticket=... 登录回调（fragment）
├── success/index.html             # /success?order_id=... 支付结果与深链回跳
├── assets/
│   ├── api.js                     # HTTP 客户端、响应契约校验、深链构造
│   ├── pay.js                     # 三个页面的控制器（纯 DOM，无框架）
│   └── pay.css
├── test-site.mjs                  # Node 静态契约 + 行为契约测试
├── deploy/payment-sandbox.nginx.example
└── README.md
```

## 本地预览

推荐用同源沙箱脚本一次启动「静态网页 + `/api` 反代」，浏览器只看到 8787 一个源，
会话 Cookie 无需跨域：

```bash
# 终端 1：支付服务
cd services/payment-sandbox
python -m payment_sandbox.main --env-file .env

# 终端 2：网页 + /api -> 127.0.0.1:8088
python services/payment-sandbox/scripts/serve-sandbox.py
# 首页
open http://127.0.0.1:8787/
# 登录回调：ticket 放在 fragment，由页面脚本读取（不会发给服务器）
open "http://127.0.0.1:8787/login#ticket=dev-ticket"
# 支付结果页
open "http://127.0.0.1:8787/success?order_id=order_9001"
```

脚本直接按目录返回 `/login`、`/success` 的 `index.html`，不会 301 丢查询串；
也支持用 `python -m http.server` 手工预览，但静态服务器对 `/login` 会 301 到
`/login/` 并丢弃查询串（fragment 不受影响）。

联调时把 `window.__QIDI_PAY_API__` 指向本地 mock 服务即可，默认请求同源 `/api`：

```html
<script>window.__QIDI_PAY_API__ = 'http://127.0.0.1:8090';</script>
```

（跨域基址会自动使用 `credentials: 'include'`，后端需返回
`Access-Control-Allow-Origin: <页面源>`、`Access-Control-Allow-Credentials: true`，
并在预检响应中允许 `Content-Type` 与 `X-CSRF-Token` 请求头；
生产环境必须使用 HTTPS，见下方 CSP 与部署说明。）

## 页面流程

1. QidiWork 打开 `https://pay.qidiai.ltd/login#ticket=<一次性票据>`。
2. 页面从 `location.hash` 读取 ticket（**不读 query**），`POST /v1/auth/exchange`；
   服务端下发 HttpOnly Cookie 并返回 `csrf_token`。随后页面用
   `history.replaceState` 把 fragment 从地址栏抹掉，再 `location.replace('/')`，
   票据随即作废；`csrf_token` 写入 sessionStorage 固定键 `qidi_pay_csrf`，
   首页创建客户端时从该键恢复 CSRF。
3. 首页并行请求 `GET /v1/wallet` 与 `GET /v1/recharge/packages`，渲染使用量额度、项目次数与三类套餐
   （套餐的 `usage` / `project` / `combo` 分组由到账额度推断）。
4. 点击套餐 → `POST /v1/recharge/orders`（带幂等键与 `X-CSRF-Token`）→ 展示订单号（回退为 `id`）、金额、状态。
5. 点击「模拟支付成功 / 失败 / 过期」→ `POST /v1/payments/mock/confirm`（`outcome=success|fail|expire`），
   接口只返回 `MockConfirmResponse`，页面随后 `GET /v1/recharge/orders/{id}` 拿最新订单。
6. 支付成功 → 「查看支付结果」进入 `/success?order_id=...`，展示到账额度与「返回 QidiWork」深链
   `qidiwork://recharge/return?order_id=...`；App 未自动刷新时提示稍后在 App 内手动刷新。

失败、过期、取消都有明确文案与「刷新订单状态 / 重新下单」入口。

## API 契约

所有请求与响应均为 JSON，路径前缀由 `window.__QIDI_PAY_API__` 决定，默认 `/api`。
金额单位为分（integer），额度为非负整数。

### `POST /v1/auth/exchange`

```json
{ "ticket": "一次性登录票据" }
```

成功 `200`：设置会话 Cookie，并返回用户与 CSRF token。

```
Set-Cookie: qsid=<opaque>; HttpOnly; SameSite=Lax; Path=/
```

```json
{
  "user_id": "u_1001",
  "csrf_token": "csrf_xxx",
  "expires_at": "2026-12-07T22:00:00+08:00"
}
```

- 会话只存在于 `HttpOnly` Cookie 中，页面脚本不读取 Cookie。
- `csrf_token` 只写入 sessionStorage 固定键 `qidi_pay_csrf`（随标签页关闭删除），
  用于登录页 → 首页的跨页恢复；除此之外不写入任何 Storage，也不保存会话凭证或登录票据。
- 后续所有 `POST` 都带 `X-CSRF-Token: <csrf_token>`；接口返回 `401` 时清除该键并提示重新登录。
- `Set-Cookie` 的 `Path=/`，`Secure` 由后端 `COOKIE_SECURE` 控制（生产必须为 true）。

| 状态 | 含义 |
| --- | --- |
| 401 | 票据无效 |
| 409 | 票据已被使用 |
| 410 | 票据过期 |

### `GET /v1/wallet`

```json
{ "usage_credits": 123456, "project_credits": 3, "updated_at": "2026-12-07T10:00:00+08:00" }
```

`updated_at` 可省略；`usage_credits` 与 `project_credits` 必须存在且为非负整数。

### `GET /v1/recharge/packages`

```json
{
  "currency": "CNY",
  "items": [
    {
      "id": "starter",
      "name": "Starter",
      "description": "Trial top-up for evaluating usage credits.",
      "amount_cents": 990,
      "currency": "CNY",
      "usage_credits": 1000,
      "project_credits": 2,
      "plan": "trial",
      "plan_days": 30
    }
  ]
}
```

- 金额字段是 `amount_cents`（整数分），不是 `price_cents`。
- 服务端没有 `kind` / `badge`；页面按到账额度推断分组：
  `usage_credits>0 && project_credits>0` → `combo`（组合包），
  仅 `usage_credits>0` → `usage`（使用量包），仅 `project_credits>0` → `project`（项目次数包）。
- 两类额度不能同时为 0；`currency` 逐项可缺省，缺省时使用响应顶层 `currency`（再回退 `CNY`）。

### `POST /v1/recharge/orders`

```json
{ "package_id": "starter", "idempotency_key": "d0f2..." }
```

成功 `201`（幂等重放返回 `200`），响应为 `{ order, created }`：

```json
{
  "order": {
    "id": "ord_9001",
    "user_id": "u_1001",
    "package_id": "starter",
    "amount_cents": 990,
    "currency": "CNY",
    "usage_credits": 1000,
    "project_credits": 2,
    "status": "pending",
    "provider": "mock",
    "created_at": "2026-12-07T10:00:00+08:00",
    "updated_at": "2026-12-07T10:00:00+08:00",
    "expires_at": "2026-12-07T10:15:00+08:00",
    "paid_at": null
  },
  "created": true
}
```

- `order.id` 必须匹配 `^[A-Za-z0-9_-]{1,64}$`（深链参数校验）。
- 订单没有 `order_no` / `credits` 字段：页面回退用 `id` 作为订单号，
  并从顶层 `usage_credits` / `project_credits` 构造“本单到账”文案。
- `status` 取值：`created` / `pending` / `paid` / `failed` / `cancelled` / `expired`
  （`created` 只是极短瞬态，页面按 `pending` 展示）。

### `GET /v1/recharge/orders/{order_id}`

返回**扁平**的 `OrderModel`（与上面 `order` 对象同构，没有外层 `order` 包裹），
用于结果页展示、手动刷新与「确认支付后取最新状态」。
`parseOrder` 同时兼容扁平响应与 `{ "order": { ... } }`。

### `POST /v1/payments/mock/confirm`

```json
{ "order_id": "ord_9001", "outcome": "success" }
```

`outcome` 为 `success` / `fail` / `expire`。响应是 `MockConfirmResponse`（不是订单）：

```json
{
  "order_id": "ord_9001",
  "outcome": "credited",
  "order_status": "paid",
  "duplicate": false,
  "usage_credits": 1000,
  "project_credits": 2,
  "wallet": {
    "user_id": "u_1001",
    "usage_credits": 1000,
    "project_credits": 2,
    "version": 1,
    "updated_at": "2026-12-07T10:00:05+08:00"
  }
}
```

提交后页面必须再 `GET /v1/recharge/orders/{id}` 获取最新订单状态。
该接口仅用于沙箱，生产环境必须由支付机构异步回调驱动订单状态。

## 配置与安全约束

| 项目 | 约束 |
| --- | --- |
| API 基址 | 默认同源 `/api`，可用 `window.__QIDI_PAY_API__` 覆盖（建议 HTTPS 绝对地址） |
| 会话 | 仅 HttpOnly Cookie（`Path=/`），脚本不读 Cookie；不使用 localStorage |
| CSRF | `csrf_token` 仅存 sessionStorage 固定键 `qidi_pay_csrf`（随标签页关闭删除）；所有 `POST` 携带 `X-CSRF-Token`；401 时清除 |
| 禁止落盘 | 不保存会话、JWT、ticket 或任何其他 Storage 键 |
| 票据传递 | 登录链接使用 `/login#ticket=...`：fragment 不发给服务器，不进 nginx access log / Referer；交换成功后立即 `history.replaceState` 清除 |
| CORS | 跨域直连时后端只回显白名单 Origin（默认含 `http://127.0.0.1:8787`、`http://localhost:8787`、`https://pay.qidiai.ltd`），`Access-Control-Allow-Credentials: true`，生产只保留 https 源 |
| 渲染 | 服务端文本一律 `textContent` 写入，无 `innerHTML` / `eval` / `document.write` |
| 深链 | 订单号先做白名单校验，参数用 `URLSearchParams` 构造，App 侧仍需二次校验 |
| CSP | 页面 meta 声明 `default-src 'self'`；跨域 API 需同步放宽 `connect-src`（建议也在 nginx 下发响应头） |
| 索引 | 页面带 `noindex`，不对搜索引擎与外部站点暴露 |

## 测试

```bash
node website/qidi-pay/test-site.mjs
```

覆盖：

- 三页节点、双额度、三类套餐、深链锚点、CSP、同源资源与 `noindex`。
- 源码只允许 sessionStorage 固定键 `qidi_pay_csrf`；禁止 `localStorage` / `document.cookie` 写入 / `innerHTML` / `eval` / JWT 等。
- HTTP 客户端默认基址、跨域凭证、CSRF 固定键跨页恢复与 401 清除、POST 带 `X-CSRF-Token`、错误映射与响应契约校验。
- 登录票据成功、缺失、失效、网络失败；首页额度与套餐渲染；下单、成功/失败/过期、订单过期。
- 确认支付后强制 `GET` 最新订单；`items` + `amount_cents`、推断 `kind`、扁平订单兼容。
- 结果页已支付、失败、过期、缺订单号、非法订单号、会话失效。

## 部署（示例）

```bash
sudo mkdir -p /var/www/qidi-pay
sudo rsync -a --delete website/qidi-pay/index.html website/qidi-pay/login website/qidi-pay/success website/qidi-pay/assets /var/www/qidi-pay/
sudo cp website/qidi-pay/deploy/payment-sandbox.nginx.example /etc/nginx/sites-available/pay.qidiai.ltd
# 修改证书路径、后端地址后启用
sudo ln -s /etc/nginx/sites-available/pay.qidiai.ltd /etc/nginx/sites-enabled/
sudo nginx -t && sudo systemctl reload nginx
```

`pay.qidiai.ltd` 的 DNS 解析、证书签发（如 certbot）与 `/api/` 反向代理见
`deploy/payment-sandbox.nginx.example`。该示例是独立文件，不参与现有门户部署脚本。

### 路由与缓存

- `/login`、`/login/`、`/success`、`/success/` 直接返回对应目录首页，不做 301，
  避免 `?order_id=` 在跳转时丢失（示例配置已内置）；登录票据走 fragment，
  本来就由浏览器本地解析，服务器不做任何 ticket 查询串处理。
- HTML 不缓存：`expires -1`（等价 no-cache），避免票据页与结果页被缓存。
- 访问日志使用 `qidi_pay_safe` 格式：只记 `$request_method` / 状态码 / 字节数 /
  耗时，不记 `$request_uri`、`$args` 或 `$request`，与 fragment 方案形成双保险。
- 示例配置不在 `location` 内使用 `add_header`，否则会覆盖 server 级安全响应头；
  `assets/*` 用 `expires 1h` 短缓存，发布时用查询串或文件名哈希刷新。

## 备案与合规注意事项

1. **ICP 备案**：`pay.qidiai.ltd` 属于独立子域，需在主体备案下完成域名接入；若对公网提供经营性收费服务，
   需评估是否办理经营性 ICP 许可。
2. **支付资质**：真实收款必须由持牌支付机构或银行提供，平台不得自行归集资金；本仓库仅实现沙箱流程，
   上线前需完成商户签约、退款/对账/发票流程与风控规则。
3. **等保与日志**：订单、支付流水、登录票据使用记录按支付机构与等保要求留存（通常不少于 6 个月），
   日志中对票据、Cookie、手机号等敏感字段脱敏。
4. **个人信息保护**：只收集充值必需信息；Cookie 属于登录所必需，需在隐私政策中说明用途与保存期限；
   当前页面未接入第三方统计脚本。
5. **未成年人/实名**：如涉及未成年人充值或大额支付，需补充实名、限额与退款通道。
6. **内容合规**：页面文案、价格与优惠活动需与实际服务一致，避免虚假宣传；保留客服与投诉入口。

## 回滚

充值子站与桌面端解耦，回滚只需把 nginx 的 `root` 指回上一版本目录（或恢复上一份
`/etc/nginx/sites-available/pay.qidiai.ltd` 备份）并 reload；不影响 `www.qidiai.ltd` 门户与 App 更新。