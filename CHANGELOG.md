# Changelog

All notable changes to QIDI Code will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.18] - 2026-12-16

### Security
- `open_bid_report` TOCTOU 收紧（0.1.17 审计 N-1/R-3）：先 `canonicalize(project_dir)`，`expected` 改为 `canonical_dir.join("标书体检报告.md")` 且**不再 canonicalize expected**；对 expected/report_path 做 `symlink_metadata` 常规文件+非链接检查后再 `canonicalize(report_path)`，要求父目录为 `canonical_dir`、文件名为固定报告名（Windows 下大小写不敏感，兼容磁盘上的 `.MD` 变体）。预检后把报告换成指向项目外 `.cmd` 的链接会因 `actual` 解析到外部、父目录/文件名不匹配被拒，残余窗口收窄到 `canonicalize`→`open_path` 之间；补 parent/file_name/等价词法路径断言（symlink/junction 用例沿用 0.1.17）与 `.MD` 兼容用例。
- `bid_health_report` / `bid_health_authorize` / `bid_health_revoke_authorization` 对 `project_dir` 统一做本地绝对路径 + 非链接/重解析点校验（R-2）：相对路径/UNC/设备路径/链接目录明确拒绝（GUI 目录选择器返回的绝对路径不受影响）。
- `write_json_atomic`（`bid_health_authorize`/`revoke` 写 `bid.authorizations.json`）补父目录/目标文件非符号链接、非重解析点检查，与 `write_report_atomic_to` 写侧口径一致（0.1.18 审计 R-14）；`docs/ops/bid-export-ui.md` 与体检弹窗提示补充“项目目录必须本地绝对路径、不能是链接/UNC”（R-13）。
- 更新公钥预检边界对齐（0.1.17 审计 N-3/R-5）：Python 校验器只裁剪 Rust `str::trim()` 的 Unicode White_Space 25 码位，**不含 U+001C–U+001F**；用这四个分隔符首尾包裹 Emmi2 时 Python 与 `build.rs` 均拒绝；`test_validate_update_key.py` 16 → 18 例。

### Added
- `gui/tests/check-opener-contract.mjs`：静态防回退契约——`package.json`/lock/`gui/src` 不得再引入 `@tauri-apps/plugin-opener`/`plugin:opener`/`openUrl`/`openPath`，`capabilities/*.json` 均不得授予 `opener:*`，并断言 `open_external_url`/`open_login_uri`/`open_bid_report` 定义与注册。

### Changed
- CI 门禁补齐（0.1.17 审计 R-4/R-6）：GitHub Actions `python-sandbox` job 运行 `tools/release/test_validate_update_key.py`；`GUI Rust tests` 设置 `QIDIWORK_STRICT_SYMLINK_TESTS=1`（无符号链接权限时不再静默 SKIP）；CNB 两处 `python:3.12` stage 新增 `release-key-validator`。

### Known Issues
- 0.1.18 已于 2026-12-16 发布（安装包 SHA-256 `20f9180db266646ac3117354bd310e38a95a56d153c40b72e490f72637f93cca`，40,092,781 字节）；0.1.15 起自动更新使用 `Emmi2`，0.1.13 / 0.1.14-test 仍需手动安装 0.1.15 或更新版本。
- 祖先目录是 junction 时不在 `open_bid_report` 检查范围（只拒绝项目目录自身是链接；解析后仍落在项目目录内，需具备祖先目录写权限）；`canonicalize`→`open_path` 之间仍有极窄 TOCTOU（本地文件系统视为可信，未做句柄化打开）；`ensure_dir_not_link`→`canonicalize(project_dir)` 间项目目录被本地竞态替换为 junction 时，可打开解析后项目目录内的普通 `.md`（不能是 `.cmd`；0.1.18 审计 N-2）。
- 充值入口保持隐藏；`pay.qidiai.ltd` 未部署、真实支付前端与商户凭据未就绪，恢复入口前需完成 `docs/ops/recharge-sandbox.md` §8 与 `qidiwork-docs/交接/2026-12-15-充值生产化评估.md`。
- 残余 P2：Job Object 在 spawn 后绑定；更新器重哈希/启动 TOCTOU 与清单签名不绑定 version/url；资料自身 `有效期` 未建模（待产品裁决）。

## [0.1.17] - 2026-12-15

### Security
- `open_bid_report` 路径校验加固（0.1.16 审计 F-1）：项目目录与报告路径先做纯路径预检（拒绝相对路径、`..`、UNC/`\\?\UNC`/设备命名空间、盘符相对路径），再拒绝符号链接/重解析点；`project_dir/标书体检报告.md` 与前端传入的报告路径都必须是常规文件且非链接/重解析点，canonical 后必须相等；补齐 symlink/junction/UNC 回归测试（opener 测试共 7 个：新增 5 + 既有 2）。TOCTOU 窗口仍存在（本地文件系统视为可信；未做句柄锁定），见 Known Issues。
- 更新公钥预检口径统一（0.1.16 审计 F-2）：`gui/src-tauri/build.rs` 与 `tools/release/validate-update-key.py` 均要求规范标准 base64（无内部空白/URL-safe/非规范填充）、解码后 32 字节、合法压缩点且 `y < 2^255-19`、拒绝全部小阶点（身份点与 order 2/4/8）；`test_validate_update_key.py` 扩到 16 例。运行时 `verify_strict` 仍会拒绝弱公钥。

### Fixed
- 充值入口隐藏期间（`RECHARGE_ENTRY_ENABLED = false`）不再绑定 `qidiwork://recharge/return` 深链监听，也不渲染 `RechargeModal`；外部回跳被静默忽略，不会调用 `recharge_refresh`（0.1.16 审计 F-4）。改回 `true` 时行为与旧版一致。
- 移除前端未使用的 `@tauri-apps/plugin-opener` JS 依赖（0.1.16 审计 F-3）；后端仍使用同名 Rust 插件执行窄命令。

### Known Issues
- 0.1.17 已于 2026-12-15 发布（安装包 SHA-256 `3b856e5167d371732fae964e957f96c76e997a6aeb6f2889e265598b6e8414b3`，40,109,498 字节）；0.1.15 起自动更新使用 `Emmi2`，0.1.13 / 0.1.14-test 仍需手动安装 0.1.15 或更新版本。
- 充值入口保持隐藏；`pay.qidiai.ltd` 未部署、真实支付前端与商户凭据未就绪，恢复入口前需完成 `docs/ops/recharge-sandbox.md` §8 与 `qidiwork-docs/交接/2026-12-15-充值生产化评估.md`。
- `open_bid_report` 校验到打开之间仍有极窄 TOCTOU；`open_external_url` 允许任意 http/https/mailto（产品选择）；`open_login_uri` 放行同可注册域 https。
- 残余 P2：Job Object 在 spawn 后绑定；更新器重哈希/启动 TOCTOU 与清单签名不绑定 version/url；资料自身 `有效期` 未建模（待产品裁决）。

## [0.1.16] - 2026-12-15

### Changed
- 设置页「充值 / 查看额度」入口默认隐藏（`gui/src/composables/useRecharge.ts` 的 `RECHARGE_ENTRY_ENABLED = false`）：`pay.qidiai.ltd` 生产支付站点/真实商户未上线，0.1.15 已装用户点击必然连本机沙箱失败；待真实支付与正式地址验收后再打开开关。充值弹窗、深链回跳与沙箱服务代码保留，不影响后续恢复入口。
- 前端打开外部链接、登录验证地址与体检报告不再直接调用 `@tauri-apps/plugin-opener`：新增后端窄命令 `open_external_url`（仅 http/https/mailto）、`open_login_uri`（同 issuer 同域 https 或回环 http，复用 P2-9 白名单）、`open_bid_report`（仅项目目录下的 `标书体检报告.md`），`capabilities/default.json` 移除 `opener:allow-open-url` / `opener:allow-open-path`（P0-5 收尾）。
- `gui/src-tauri/build.rs` 在任何构建中严格校验 `QIDIWORK_UPDATER_PUBKEY`（标准 base64、32 字节、合法 Ed25519 公钥，拒绝身份点），不再只判非空，防止绕过 `build_release.ps1` 直接 `npm run tauri build` 把坏公钥带进产物；`docs/ops/updater.md` 的清单 `url` 字段改为必须 `https://`（P1-4）。

### Fixed
- 2026-12-15 发布体检低风险 P2 收口：① `.github/workflows/ci.yml` 的 `gui` job 新增 `qidiwork-cli` 测试门禁（`cargo test --manifest-path gui/src-tauri/Cargo.toml -p qidiwork-cli --no-fail-fast -j 2`，`RUST_TEST_THREADS=2` 与 `CARGO_PROFILE_DEV_DEBUGINFO=0` 与 GUI Rust tests 对齐），根因是 GUI 全量测试不覆盖 `gui/src-tauri/cli` 子 crate，cli 回归此前无 CI 拦截；② 断连系统提示改为“当前任务已中断，排队未发送的消息已清空，输入框草稿仍保留”，与 `disconnected` 实际清空队列的行为一致，消除旧文案“未发送内容会保留”的误导；③ 设备码登录 `verification_uri` 收紧为仅接受 https 或回环 http（localhost/127.0.0.1/[::1]），且 host 必须与 `QIDI_OAUTH2_ISSUER` 同可注册域（`api.qidiai.ltd` 与 `accounts.qidiai.ltd` 同域；issuer 为 IP/localhost 时精确匹配），非法行记 warning 并忽略、不中断登录。验证：`cargo test --manifest-path gui/src-tauri/Cargo.toml auth --no-fail-fast -j 2`、`cargo test --manifest-path gui/src-tauri/Cargo.toml -p qidiwork-cli -j 2`、`cd gui && npm run build`、`node gui/tests/check-acp-lifecycle.mjs`。

### Known Issues
- 0.1.16 已于 2026-12-15 发布（安装包 SHA-256 `7ca6e369c7df77c2f81dad064ef134ceb9dae715b02a7fce501eb744e6081dd8`，40,103,487 字节）；0.1.15 起自动更新使用新钥 `Emmi2`，0.1.13 / 0.1.14-test 仍需手动安装 0.1.15 或更新版本。
- 充值入口在 0.1.16 隐藏；`pay.qidiai.ltd` 未部署、真实支付前端与商户凭据未就绪，恢复入口前需完成 `docs/ops/recharge-sandbox.md` §8 与 `qidiwork-docs/交接/2026-12-15-充值生产化评估.md`。
- 残余 P2：Job Object 在 spawn 后绑定；更新器重哈希/启动 TOCTOU 与清单签名不绑定 version/url；资料自身 `有效期` 未建模（待产品裁决）。
- 12-07 体检复审计已关单 P0-1/2/3/4/6/7、P1-1/2/3/5、P2-1/2/3/4/6/10/11/13；P0-5/P1-4 在本版收尾，P2-5/P2-9 已修；详见 `qidiwork-docs/审计评审/2026-12-15-12-07体检复审计.md`。

## [0.1.15] - 2026-12-15

### Changed
- System prompt identity changed from "Grok released by xAI" to "QIDI Code"
- TUI menu items and status bar localized to bilingual (Chinese + English)
- Provider switched to intern-s1 (InternLM/书生大模型) via OpenAI-compatible API
- ACP permission requests wait indefinitely for an explicit response; the session's prompt budget pauses while waiting (replaces the 120s timeout-to-reject that forced users to stay at the computer)
- GUI close button minimizes to tray instead of exiting; in-flight agent tasks keep running (tray menu: show window / quit)
- Release chain can optionally sign the installer via SignPath (tooling complete, 7/7 self-tests; SignPath Foundation application was rejected on visibility grounds 2026-11-22, route pending — see docs/ops/code-signing.md); download center and README now state the honest "signing in progress" status
- Release version unified at `0.1.15` across `gui/src-tauri/Cargo.toml`, `gui/src-tauri/cli/Cargo.toml`, `gui/package.json`, `gui/package-lock.json` and `gui/src-tauri/Cargo.lock`; `version_sync` guards the five-way match and normalizes Windows CRLF checkouts
- Update-signing key rotated to the new `Emmi2…` key: 0.1.15 embeds it and its manifest is signed with it. Existing 0.1.13 / 0.1.14-test clients embed the previous `bU8q…` key and will reject auto-update verification; they must install 0.1.15 manually. 0.1.15+ clients auto-update with the new key (see `docs/ops/updater.md` §11)

### Security
- Four rounds of security audit completed (62 findings total: 15 Critical, 15 High, 30 Medium, 5 Low)
- 44 findings fixed across security dimensions including:
  - Ed25519 signing fail-closed
  - Credential Debug redact + zeroize
  - Path boundary checks (LocalFs)
  - Session files 0o600/0o700 permissions
  - Plugin git clone https-only + --no-hooks
  - Bash deny-list (sudo/dd/mkfs/curl|sh)
  - Subagent max_concurrent=10 enforcement
  - MCP bridge input_schema validation
  - Circuit breaker registry key length limits
  - Crash file O_NOFOLLOW + 0o600
  - Clone URL validation (bypass fix)
  - Subagent concurrent limit wired into handle_subagent_request
  - Plan mode tool namespace prefix fix

### Fixed
- Compilation warnings: unreachable pattern, hidden lifetime, unused import, dead code
- Ensure plan mode tools uses correct namespace prefix
- TOML model ID with dots parsed as nested table (config.toml)
- deploy.sh: MSYS/Git Bash path resolution (`pwd -W`) so npm finds package.json on Windows; `privacy/` added to the staging whitelist so new pages actually reach the server
- `skills_package` regression test now derives the expected skill-directory count from the official package's central directory instead of hardcoding 30, so adding a skill no longer breaks the release gate
- Release audit P0/P1 fixes: artifacts are addressed by `task + path + registered_at` (same-name preview/delete no longer ambiguous); bid authorizations fail closed and are append-only; update URLs require HTTPS + official host allowlist with a fixed release-page fallback; permission send failures stay retryable with paused budget; bid-health control comments are stripped from delivered DOCX; missing-image warnings are surfaced; scoring matches only section headings in the same chapter; office task directories reject symlinks/junctions; GUI test targets and the CI GUI job are restored
- GUI: device-auth kernel runs without a console window; settings modal scrolls on small windows; `session/new` falls back to the cached token after a login race; RPC error details are surfaced and large attachments warn
- Release dependency gates: DOMPurify 3.5.1 and source-map-js 1.3.0; root/GUI `cargo deny` advisories triaged and documented; Linux CI fixtures and sandbox test expectations aligned

### Added
- GitHub Actions CI/CD workflow (ci.yml)
- This CHANGELOG.md
- Bid export now measures real page/word counts via local WPS COM after export, with an optional page-count red line (`max_pages`): the export dialog gained a red-line input, and results show measured pages/words plus an over-limit warning; measurement degrades gracefully (no blocking) when WPS is absent
- `bid-review` person/certificate detail audit (`bid-review` Step 4.7 + `detail_audit.py`): ID checksum, certificate-number look-alike characters (`0/D/O`, `1/I/l`), title name omissions/insertions, education and social-insurance date conflicts, and cross-person date copy detection; findings are reported in a separate "细节错漏清单" section with page/table/cell, original text, suggested fix, and evidence
- Critical verification subagents (`assertion-checker`, `material-auditor`) opt in to 429 failover: after rate-limit retries are exhausted, the sampler switches through the model's `fallback_models` chain (parent model as last resort); the chain is preserved across per-turn config reconstruction for the same model (merged from `feat/t5b-429-failover`)
- GUI bid-health report and authorization flow (`bid_health_report` / `bid_health_authorize`, `BidHealthModal`): scoring-response matrix, rejected-bid items, material authorization and structure issues
- GUI recharge and project-credit flow plus sandbox services: `services/payment-sandbox`, `website/qidi-pay`, `qidiwork://recharge/return` deep link, usage/project-credit wallet
- `version_sync` release-version consistency test; `tools/release/validate-update-key.py` and build-release preflight validation (base64 / 32-byte Ed25519 key) with `RUSTC_WRAPPER` cleared
- tools/release/signpath-sign.py: SignPath Authenticode code signing (submit → poll approval → download signed artifact), stdlib-only HTTP
- tools/release/test_signpath_sign.py: local mock self-test for the signing tool (7 cases)
- docs/ops/code-signing.md: signing runbook (application, configuration, ordering rule, troubleshooting)
- Privacy policy page on the portal (https://www.qidiai.ltd/privacy/)

### Known Issues
- 18 remaining Medium/Low security findings (rate limiting, static encryption, HMAC, MCP tool override, hooks trust model, LLM truncation)
- Fork residue: ~269 files still contain `grok_build`/`GrokBuild` references
- ~29K unwrap/expect calls (majority in test code)
- 178 files contain unsafe code (mostly FFI and platform-specific)
- 217 TODO/FIXME markers
- No real test coverage measurement (tarpaulin/llvm-cov not yet run)
- 0.1.15 was published on 2026-12-15 (installer SHA-256 `a4f022c5c2cb4d2c5017bd180270e9a86cfc10ccbb1548982ef331cb3842fbb6`); the previous `bU8q` private key was overwritten on 2026-12-10 and not recovered, so 0.1.13 / 0.1.14-test installations cannot auto-update and must install 0.1.15 manually; 0.1.15+ auto-update uses the new key
- Recharge entry is exposed in 0.1.15, but the `pay.qidiai.ltd` production site/payment provider is not live yet; without `QIDI_PAYMENT_API_URL` / `QIDI_PAYMENT_WEB_URL` the GUI defaults to the local sandbox (see `docs/ops/recharge-sandbox.md` §8)
- Residual P2 items: Job Object is assigned after spawn; updater re-hash/launch TOCTOU and manifest signature does not bind version/URL; material's own `有效期` is not modeled

## [0.1.220-alpha.4] - 2026-07-22

### Initial Fork
- Forked from grok-build as QIDI Code
- Renamed workspace crates from `xai-grok-*` to `cf-*`
- Native Windows support (no WSL required)
- 72 crates, ~2,140 source files
- Supports OpenAI/Anthropic/xAI providers via chat completions API
- ratatui-based TUI with 32MB stack thread for Windows debug builds
- Config directory: `~/.qidi/`
