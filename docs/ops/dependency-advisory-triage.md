# 依赖 advisory 处置记录（dependency advisory triage）

- 建立日期：2026-12-07
- 适用锁文件：根 workspace `Cargo.lock`、GUI 独立 workspace `gui/src-tauri/Cargo.lock`、`gui/package-lock.json`
- 检查命令：`cargo deny check advisories`（根目录与 `gui/src-tauri` 各跑一次）、`npm audit --omit=dev`
- 数据源：RustSec advisory-db（`deny.toml` → `[advisories] db-urls`）、npm 官方 registry
- 门禁位置：GitHub Actions `check`（根 workspace，`cargo deny check`）与 `gui`（GUI lockfile，`cargo deny check advisories`）；CNB `licenses-advisories` 与 GitHub 对齐

## 处置原则

1. **能升就升**：先跑 `cargo update`（semver 兼容）清掉所有可修项；本文件只记录 **cargo update 之后仍然存在** 的条目。
2. **不静默 ignore**：`deny.toml` 的 `[advisories] ignore` 每一条都带注释并指向本文件对应行；新增条目必须先在本文件写清可达性与理由。
3. **不静默改 `deny.toml`**：任何放宽（ignore、改 `yanked`、换 db）都在本文件留痕。
4. 每条都标注 **生产/开发可达性**、**处置（upgrade / accept / defer）**、**复审日期**。

## 本次已通过升级消除（2026-12-07）

### Rust（根 workspace，`cargo update`）

| advisory | crate | 旧版本 → 新版本 |
| --- | --- | --- |
| RUSTSEC-2026-0257 | webbrowser | 1.2.1 → 1.2.8 |
| RUSTSEC-2026-0258 | h2 | 0.4.15 → 0.4.21 |
| RUSTSEC-2026-0274 | rtrb | 0.3.4 → 0.3.6 |
| RUSTSEC-2026-0285 / 0346 / 0348 / 0349 | rustls | 0.23.42 → 0.23.48 |
| RUSTSEC-2026-0381 | webpki-roots | 1.0.9 → 1.0.12 |
| RUSTSEC-2026-0382 | rustls-webpki | 0.103.13 → 0.103.17 |
| RUSTSEC-2026-0383 | webpki-root-certs | 1.0.9 → 1.0.12 |
| RUSTSEC-2026-0385 | ctutils | 0.4.2 → 0.4.9 |
| RUSTSEC-2026-0386 | tokio | 1.53.0 → 1.54.1 |
| RUSTSEC-2026-0391 / 0398 / 0403 / 0410 | zstd / zstd-safe / zstd-sys | 0.13.3 → 0.13.6+ / 7.4.2+ / 2.2.0 |
| RUSTSEC-2026-0414 / 0433 | pulldown-cmark | 0.13.4 → 0.13.6 |
| RUSTSEC-2026-0418 / 0544 | libz-sys | 1.1.29 → 1.1.33 |
| RUSTSEC-2026-0592 | url | 2.5.8 → 2.5.9 |
| RUSTSEC-2026-0367…0548 | zip（`office_oxide` 依赖链） | 8.6.0 → 9.9.0 |
| yanked：async-executor / chacha20 / clipboard-win / pin-project-lite | — | 1.14.1 / 0.10.2 / 5.5.0 / 0.2.19 |

### Rust（GUI workspace）

| advisory | crate | 处置 |
| --- | --- | --- |
| RUSTSEC-2026-0009 | time | `plist` 1.8.0 → 1.10.5，time 0.3.45 → 0.3.55 |
| RUSTSEC-2026-0194 / 0195 | quick-xml 0.38.4 | 随 `plist` 1.10.5 移除（改用 quick-xml 0.42） |

### npm（`gui`）

| 包 | 旧版本 → 新版本 | 说明 |
| --- | --- | --- |
| dompurify | 3.4.15 → 3.5.1 | 修 7 条 DOM XSS / SAFE_FOR_TEMPLATES 绕过（GHSA-p98j-92pf-mc4p 等） |
| source-map-js | 1.2.1 → 1.3.0 | 修 GHSA-68fv-2mgg-jv7q（事件循环 DoS）；由 `package.json` `overrides` 固定，传递依赖（postcss / @vue/compiler-sfc）同步生效 |

验证：`npm audit --omit=dev` → `found 0 vulnerabilities`。

## 仍存在、已评估的 advisory

> 复审日期统一为 **2027-03-31**（下一个依赖升级窗口），到期前若上游发布兼容修复应立即升级并从 `deny.toml` 移除 ignore。

### 1. RUSTSEC-2023-0071 — `rsa` 0.9.10（Marvin Attack，timing side channel）

- 依赖链：`cf-shell`（dev-dependency `rsa = ^0.9`）+ `jsonwebtoken` 10.4.0（`rust_crypto` feature → `rsa ^0.9.6`）→ 根 workspace。
- 可达性：**开发/测试为主**。仓库内 `jsonwebtoken` 调用只出现在 `cf-shell` 的测试（HS256 对称签名），没有任何 RSA 私钥解密/签名的生产调用；Marvin Attack 需要攻击者能反复触发私钥 RSA 运算并测量时序。
- 处置：**defer**。修复需要 `rsa` 0.10 + `jsonwebtoken` 11/12 大版本迁移（`jsonwebtoken` 12 已进入依赖图，但 `cf-shell` 仍按 `10` 编译，迁移需改代码与 provider 初始化）。
- 理由：无可达的私钥运算路径；升级属独立议题，避免与本次发布链改动混在一起。
- 复审：2027-03-31。

### 2. RUSTSEC-2026-0183 / 0184 — `git2` 0.20.4（unsound：`Remote::list()` / `Blame::blame_buffer`）

- 依赖链：`cf-agent`、`cf-codebase-graph`、`cf-fsnotify`、`cf-memory`、`cf-pager`、`cf-plugin-marketplace`、`cf-shell`、`cf-telemetry`、`cf-workspace`（9 个 crate 均声明 `git2 = ^0.20`）。
- 可达性：**生产**（git 信息采集、插件市场克隆等），但两条 UB 路径在本仓库均未调用：
  - 全仓库无 `Remote::list()` 调用（`cf-memory` 只用 `find_remote("origin").url()`）；
  - 全仓库无 `Blame` / `blame_buffer` 调用（`git blame` 只作为权限规则字符串出现）。
- 处置：**defer（计划 upgrade 到 git2 0.21）**。上游在 0.21.0 修复；需要同步改 9 个清单的 `^0.20` → `^0.21` 并回归编译。
- 理由：当前不触达 unsound 路径，风险为"未来新增调用时踩坑"；单独 PR 做 0.21 迁移，便于 review 与回滚。
- 复审：2027-03-31。

### 3. RUSTSEC-2026-0367 / 0368 / 0369 / 0429 / 0545 / 0548 — `zip` 3.0.0

- 依赖链：
  - 根 workspace：`cf-tools`（PPTX 文本抽取，`zip = ^3`，`default-features = false, features = ["deflate-flate2"]`）；
  - GUI：`qidiwork-gui`（docx 读写，`zip = ^3`，features 仅 `deflate`）。
- 可达性：**生产**，但命中的 API 全部未使用：
  - 0367 / 0368 / 0369 / 0429 针对 `ZipArchive::extract()` / `ZipStreamReader::extract()`；两处代码只用 `by_name()` / `by_index()` 逐条读取，从不调用 `extract()`；
  - 0545 针对 WinZip AES 条目；两侧都关闭了 AES feature（只开 deflate），AES 解密代码不参与编译；
  - 0548 针对 `ZipStreamReader`（流式本地文件头）解析；未使用该类型。
- 处置：**accept（短期）/ defer（升级到 zip 9）**。GUI 侧试过 `zip = 9`：`ZipFile::name()` 变为 `Result<Cow<str>, ZipError>`，需要改 `docx.rs`；`cf-tools` 的 `file_names()` 同样需要迁移。因本次改动明确不触碰 GUI 业务逻辑，zip 9 迁移单列。
- 理由：受影响的提取/解密/流式 API 全未调用，攻击面为"解析不可信 zip 时的读取路径"，仅暴露 `by_name` 读取，属可接受残余风险。
- 复审：2027-03-31。

### 4. RUSTSEC-2026-0387 — `crypto-bigint` 0.5.5（constant-time 实现可变性）

- 依赖链：`elliptic-curve` 0.13.8 → `crypto-bigint ^0.5`（由 `ed25519-dalek` / `rsa` 等间接引入）。
- 可达性：**生产**（Ed25519 验签、JWT 相关曲线运算），但攻击面是"对秘密整数做耗时侧信道观测"；本仓库的 Ed25519 用途是**验签**（公钥、公开数据），不涉及长期私钥的常量时间运算。
- 处置：**defer**。修复需要 `crypto-bigint` 0.6 / `elliptic-curve` 0.14 生态迁移（`ed25519-dalek` 大版本）。
- 理由：无秘密标量运算的远程可观测路径；迁移成本高，单独推进。
- 复审：2027-03-31。

### 5. RUSTSEC-2026-0457 / 0462 — `rmcp` 2.2.0（OAuth SSRF 过滤、Streamable HTTP 无界缓冲）

- 依赖链：`cf-mcp`（`rmcp = ^2.1`，生产）。
- 可达性：**生产**，但 0457 只影响 **OAuth 客户端发现流程**（本仓库只对用户配置的 MCP 服务器走该流程），0462 影响 **Streamable HTTP 客户端**读取响应体（需要恶意/被攻陷的 MCP 服务器）。
- 处置：**defer**。修复在 rmcp 3.7.0 / 3.9.0；2.x 无兼容修复，升级到 3.x 是 MCP SDK 大版本迁移（传输层 trait 签名变化，`cf-mcp` 需系统性改）。
- 理由：威胁模型要求用户主动连接恶意 MCP 服务器；迁移需独立 PR + 端到端回归。
- 复审：2027-03-31。

### 6. RUSTSEC-2026-0459 — `libsqlite3-sys` 0.35.0（C SQLite CVE-2026-119375）

- 依赖链：`rusqlite` 0.37（`bundled`）→ `cf-fast-worktree`、`cf-memory`、`cf-shell`、`cf-sqlite-journal`、`cf-workspace`（生产）。
- 可达性：**生产，但为本地文件攻击**：需要受害者打开"数据库 + 页大小不同的 `-wal` 旁文件"这一对构造文件，攻击者无法远程触发。
- 处置：**defer（计划 upgrade 到 rusqlite ≥ 0.40 / libsqlite3-sys ≥ 0.38.3）**。
- 理由：本地文件已是可信边界内输入；rusqlite 跨 3 个小版本升级涉及 5 个 crate + `sqlite-vec` 联动，单独验证更稳。
- 复审：2027-03-31。

### 7. RUSTSEC-2026-0543 — `chrono` 0.4.45（unmaintained）

- 依赖链：多方传递依赖（`cf-sandbox`、`aws-*`、`pdf_oxide` 等），非本仓库直接选型。
- 可达性：**生产**，但"unmaintained"不等于漏洞；当前无已知 CVE。
- 处置：**accept（短期）**。上游无安全升级路径；`chrono` → `jiff`/`time` 的迁移取决于依赖方。
- 理由：没有可利用漏洞，且替换需要整树时间库迁移；跟踪上游进展。
- 复审：2027-06-30。

### 8. RUSTSEC-2026-0620 — `curve25519-dalek` 4.1.3（AVX-512 后端标量乘法错误）

- 依赖链：`ed25519-dalek` 2.2.0（根 workspace：`cf-update` 等；GUI：更新包验签）。
- 可达性：**生产可达但不可触发**：advisory 明确只影响 **AVX-512 后端**；本仓库构建未启用该后端。
  - 证据：`cargo tree -e features -i curve25519-dalek` 只显示 `alloc`/`std` 特性（经 `ed25519-dalek` 默认特性），没有 `simd`/AVX-512 相关 feature，Windows MSVC 默认 target 也不开 `+avx512ifma`。
- 处置：**accept**。advisory 覆盖 1.1.0–5.0.0 全部版本，上游无"安全版本"可升。
- 理由：错误输出只在 AVX-512 专用后端出现；本仓库不使用该后端。若未来构建参数启用 AVX-512，必须重新评估。
- 复审：2027-03-31（或首次调整 target-feature 时立即复审）。

## 与 CI 门禁的对应关系

| 位置 | 命令 | 覆盖 |
| --- | --- | --- |
| `.github/workflows/ci.yml` → `check` | `cargo deny check` | 根 workspace licenses/advisories/bans/sources |
| `.github/workflows/ci.yml` → `gui` | `cargo deny check advisories`（cwd `gui/src-tauri`） | GUI 独立 lockfile |
| `.github/workflows/ci.yml` → `gui` | `npm audit --omit=dev` | 前端生产依赖 |
| `.cnb.yml` → `licenses-advisories` | `cargo deny check licenses advisories` | 与 GitHub 根 workspace 对齐 |

`deny.toml` 中的 `ignore` 列表只包含本文件第 1–8 节列出的 ID；任何新增条目都必须先更新本文件（ID / crate / 版本 / 可达性 / 处置 / 理由 / 复审日期）。