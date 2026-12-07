# QIDI 充值沙箱服务（services/payment-sandbox）

独立、可独立部署的充值 / 额度服务。默认运行在 **sandbox** 模式：不连任何真实商户、
不发起任何外部网络请求，用 MockPaymentProvider 完整走通「下单 → 支付回调 → 入账」链路。

- 技术栈：Python 3.10+ / FastAPI / SQLite（stdlib `sqlite3`）/ pytest
- 金额一律 **整数分**（cent），额度一律 **整数**，不使用浮点
- SQLite 开启 WAL + `BEGIN IMMEDIATE` 事务；订单入账、项目次数扣减均幂等
- 支付宝 / 微信官方 SDK 只做**可选适配器**（懒加载 + 注入 client），单元测试全部使用假 client，不联网

> 生产环境的真实商户接入、订阅生效、对账、告警等尚未实现，清单见文末「上生产前必须完成」。

## 目录结构

```
services/payment-sandbox/
├── pyproject.toml / requirements.txt / .env.example
├── payment_sandbox/
│   ├── config.py            # 全部配置来自 env，生产模式强校验
│   ├── db.py / schema.sql   # WAL、事务、全部表与幂等唯一索引
│   ├── auth.py              # ticket（只存 hash、一次性、5 分钟）、会话 cookie、CSRF
│   ├── orders.py            # 订单状态机与幂等创建
│   ├── callbacks.py         # 回调验签后的唯一入账入口
│   ├── project_credits.py   # 项目次数 reserve / confirm / release
│   ├── wallet.py            # 余额读取与响应映射
│   ├── providers/           # base 协议 + mock + alipay + wechat 适配器
│   └── api/                 # FastAPI 应用、依赖、路由
└── tests/                   # 86 个用例，覆盖文末「测试」矩阵
```

## 本地启动

```bash
cd services/payment-sandbox
python -m venv .venv && . .venv/bin/activate      # Windows: .venv\Scripts\activate
pip install -e ".[dev]"

cp .env.example .env
python -c "import secrets; print(secrets.token_urlsafe(32))"   # 写入 SANDBOX_API_TOKEN
python -m payment_sandbox.main --env-file .env
# 打开 http://127.0.0.1:8088/docs （仅 sandbox 暴露 OpenAPI 文档）
```

启动日志出现 `Uvicorn running on http://127.0.0.1:8088` 即可。数据库默认落在
`var/payment-sandbox.db`（含 `-wal` / `-shm`，已 gitignore）。

## 沙箱 E2E（curl）

```bash
BASE=http://127.0.0.1:8088
TOKEN=$SANDBOX_API_TOKEN          # .env 里的值
H="Authorization: Bearer $TOKEN"

# 1) 用 bearer 换一次性 ticket
TICKET=$(curl -s -X POST $BASE/v1/auth/ticket -H "$H" | python -c "import sys,json;print(json.load(sys.stdin)['ticket'])")

# 2) ticket 换 HttpOnly 会话 cookie（响应体里带 csrf_token）
curl -s -c cookies.txt -X POST $BASE/v1/auth/exchange \
  -H 'content-type: application/json' -d "{\"ticket\":\"$TICKET\"}"

# 3) 钱包 / 套餐
curl -s -b cookies.txt $BASE/v1/wallet
curl -s $BASE/v1/recharge/packages

# 4) 下单（也可用 Cookie 会话 + X-CSRF-Token，见下）
ORDER=$(curl -s -X POST $BASE/v1/recharge/orders -H "$H" -H 'content-type: application/json' \
  -d '{"package_id":"starter"}' | python -c "import sys,json;print(json.load(sys.stdin)['order']['id'])")

# 5) 模拟支付成功（仅 sandbox 存在此端点）
curl -s -X POST $BASE/v1/payments/mock/confirm -H "$H" -H 'content-type: application/json' \
  -d "{\"order_id\":\"$ORDER\",\"outcome\":\"success\"}"

# 6) 再查钱包：usage_credits=1000, project_credits=2（重复 confirm 返回 duplicate=true 且不再加额度）
curl -s -b cookies.txt $BASE/v1/wallet

# 7) 项目次数：reserve → confirm / release
RES=$(curl -s -X POST $BASE/v1/project-credits/reserve -H "$H" -H 'content-type: application/json' \
  -d '{"request_key":"project-run-0001"}' | python -c "import sys,json;print(json.load(sys.stdin)['reservation']['id'])")
curl -s -X POST $BASE/v1/project-credits/$RES/confirm -H "$H"
```

使用 Cookie 会话做状态变更时，必须同时带上交换票据时返回的 `csrf_token`：

```bash
curl -s -b cookies.txt -X POST $BASE/v1/recharge/orders \
  -H 'content-type: application/json' -H "X-CSRF-Token: $CSRF" \
  -d '{"package_id":"starter"}'
```

`X-Mock-User: alice` 可切换 mock 身份（仅 `AUTH_MODE=mock`，用于多人联调）。

## API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| POST | `/v1/auth/ticket` | bearer → 短时一次性 ticket（默认 300s，只存 SHA-256） |
| POST | `/v1/auth/exchange` | ticket → HttpOnly 会话 cookie + csrf_token |
| POST | `/v1/auth/logout` | 吊销服务端会话并清除 cookie（需 CSRF） |
| GET | `/v1/wallet` | 余额（usage_credits / project_credits / version） |
| GET | `/v1/recharge/packages` | 套餐目录（整数分） |
| POST | `/v1/recharge/orders` | 创建订单；`Idempotency-Key` 头或 body `idempotency_key` |
| GET | `/v1/recharge/orders` | 订单列表（limit/offset） |
| GET | `/v1/recharge/orders/{id}` | 订单详情（含 checkout 载荷） |
| POST | `/v1/recharge/orders/{id}/cancel` | 取消（幂等，仅 created/pending） |
| POST | `/v1/payments/callbacks/alipay` | 支付宝异步通知（表单 + RSA2 验签） |
| POST | `/v1/payments/callbacks/wechat` | 微信 v3 通知（JSON + 签名头） |
| POST | `/v1/payments/mock/confirm` | **仅 sandbox** 模拟支付（success/fail/expire） |
| POST | `/v1/project-credits/reserve` | 原子扣 1 次项目额度并建 reservation |
| POST | `/v1/project-credits/{id}/confirm` | 确认消耗（幂等） |
| POST | `/v1/project-credits/{id}/release` | 释放并退回 1 次（幂等） |
| GET | `/v1/health` | 存活探针（env / provider / mock_endpoints） |

错误统一为 `{"error": {"code": "...", "message": "...", "details": ...}}`。
常用 code：`unauthenticated`(401)、`forbidden`(403，CSRF/Origin)、`not_found`(404)、
`conflict`(409)、`insufficient_project_credits`(409)、`callback_verification_failed`(400)。

## 数据模型与不变式

| 表 | 作用 |
| --- | --- |
| `wallets` | `usage_credits` / `project_credits` / `version`（乐观并发版本号），CHECK 保证非负 |
| `recharge_orders` | 订单本身即价格快照；`UNIQUE(user_id, idempotency_key)` |
| `payment_events` | 原始回调 + 处理结果；`UNIQUE(provider, event_id)` 是重复回调的硬闸门 |
| `credit_transactions` | 额度流水；`order_id` 唯一 + `(reservation_id, kind)` 唯一 |
| `project_credit_reservations` | `UNIQUE(user_id, request_key)`，状态 reserved/confirmed/released |
| `auth_tickets` / `sessions` | ticket 仅存 hash；会话可服务端吊销 |

- 订单状态机：`created → pending → paid | failed | cancelled | expired`；`paid` 只能由
  `callbacks.py` 在**同一个事务**里写 `credit_transactions` + 更新 `wallets` 达成。
- 回调校验链：验签 → 事件去重 → 订单存在/归属 → provider/金额/币种/商户号匹配 → 状态迁移。
  金额或商户不符时**记录但不入账**（`payment_events.outcome` 留痕，生产需接告警）。
- 项目次数：`UPDATE ... WHERE project_credits >= 1` 保证不会为负；终态迁移幂等。

## 配置（全部来自环境变量，见 `.env.example`）

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `PAYMENT_ENV` | `sandbox` | `sandbox` / `production` |
| `DATABASE_PATH` | `var/payment-sandbox.db` | SQLite 文件路径 |
| `SANDBOX_API_TOKEN` | — | **mock 模式必填**，≥16 字符 |
| `AUTH_MODE` | sandbox=`mock`, prod=`jwt` | `mock` 禁用于 production |
| `SESSION_SECRET` | sandbox 由 token 派生 | 生产必填 ≥32 字符 |
| `TICKET_TTL_SECONDS` | `300` | 1–900 |
| `SESSION_TTL_SECONDS` | `43200` | 会话有效期 |
| `COOKIE_SECURE` | sandbox=false / prod=true | 生产必须 true |
| `ALLOWED_ORIGINS` | localhost:8000/5173 | 状态变更请求的 Origin 白名单 |
| `PACKAGES_PATH` / `PACKAGES_JSON` | `resources/packages.json` | 套餐外置，价格整数分 |
| `ORDER_TTL_SECONDS` | `1800` | 未支付订单过期时间 |
| `PAYMENT_PROVIDER` | `mock` | `mock` / `alipay` / `wechat`（生产禁用 mock） |
| `MOCK_MERCHANT_ID` | `mock-merchant` | mock 回调商户号 |
| `ALIPAY_*` | — | `ALIPAY_APP_ID` / `APP_PRIVATE_KEY` / `PUBLIC_KEY` / `NOTIFY_URL` 等 |
| `WECHAT_*` | — | `WECHAT_MCHID` / `APPID` / `CERT_SERIAL_NO` / `PRIVATE_KEY` / `API_V3_KEY` / `NOTIFY_URL` |
| `JWT_*` | — | `JWT_JWKS_URL` 或 `JWT_PUBLIC_KEY`/`JWT_SECRET`，以及 `ISSUER`/`AUDIENCE`/`ALGORITHMS` |

密钥只从环境读取，`.env` 与 `var/` 已加入 `.gitignore`；仓库内不允许出现真实密钥。

## 测试

```bash
python -m pytest services/payment-sandbox -q     # 在仓库根目录执行
```

覆盖矩阵：ticket 一次性/过期/hash 存储/并发只成功一次；会话 cookie 属性（HttpOnly/SameSite/Secure）；
登出吊销会话；
CSRF 与 Origin；JWT（生产）；创建/查询/取消订单；幂等创建；模拟支付成功；重复回调不重复入账
（含 8 线程并发）；金额/币种/商户号不符拒绝；订单过期与已取消不可支付；项目次数
reserve/confirm/release 幂等 + 并发不为负；非 sandbox 模式 mock 端点 404；支付宝/微信适配器
假 client 验签与金额换算；mock 全链路不打开 socket。

## 上生产前必须完成（当前未实现）

1. **真实商户接入**：申请商户号与证书，把 `ALIPAY_*` / `WECHAT_*` 填进密钥管理服务
   （不要放 `.env` 文件）；为适配器补真实的证书轮换、网关超时/重试与签名算法测试。
2. **公网回调**：暴露 TLS 回调地址（`/v1/payments/callbacks/*`），配置网关白名单与限流；
   支付宝要求返回字面量 `success`，微信要求 `200 + {"code":"SUCCESS"}`（已实现）。
3. **数据库**：SQLite 适合单机沙箱；多实例生产需迁移 PostgreSQL（当前 SQL 与事务语义已按
   行级锁思路编写，迁移时把 `BEGIN IMMEDIATE` 换成 `SELECT ... FOR UPDATE`）。
4. **对账与退款**：实现定时 `query_order` 对账任务、退款 API（`refund` 已具备适配器接口，
   但未暴露 HTTP 路由、未写退款流水、未处理部分退款/退次数）。
5. **订阅生效**：套餐里的 `plan` / `plan_days` 目前只做订单快照，未写订阅表、未计算到期时间。
6. **告警**：`payment_events.outcome in (amount_mismatch, merchant_mismatch, unknown_order)`
   必须接入告警（钱到了但没入账）。目前只落库。
7. **安全加固**：`X-Mock-User` 是沙箱便利身份（可伪造），生产必须 `AUTH_MODE=jwt` + JWKS；
   仍需补充：接口级限流、审计日志脱敏、CSRF 双提交之外的 SameSite=None 场景、CSP 等。
8. **可观测性**：结构化日志、指标（下单/入账/失败率）、分布式追踪。
9. **幂等边界**：回调与 reserve 已幂等；退款、套餐变更尚无幂等键设计。
10. **CI**：本目录尚未接入仓库 CI（按任务范围未改动 `.github/`），需增加 `pytest` 任务。