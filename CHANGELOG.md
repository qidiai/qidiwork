# Changelog

All notable changes to QIDI Code will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
- 2026-12-15 发布体检低风险 P2 收口：① `.github/workflows/ci.yml` 的 `gui` job 新增 `qidiwork-cli` 测试门禁（`cargo test --manifest-path gui/src-tauri/Cargo.toml -p qidiwork-cli --no-fail-fast -j 2`，`RUST_TEST_THREADS=2` 与 `CARGO_PROFILE_DEV_DEBUGINFO=0` 与 GUI Rust tests 对齐），根因是 GUI 全量测试不覆盖 `gui/src-tauri/cli` 子 crate，cli 回归此前无 CI 拦截；② 断连系统提示改为“当前任务已中断，排队未发送的消息已清空，输入框草稿仍保留”，与 `disconnected` 实际清空队列的行为一致，消除旧文案“未发送内容会保留”的误导；③ 设备码登录 `verification_uri` 收紧为仅接受 https 或回环 http（localhost/127.0.0.1/[::1]），且 host 必须与 `QIDI_OAUTH2_ISSUER` 同可注册域（`api.qidiai.ltd` 与 `accounts.qidiai.ltd` 同域；issuer 为 IP/localhost 时精确匹配），非法行记 warning 并忽略、不中断登录。验证：`cargo test --manifest-path gui/src-tauri/Cargo.toml auth --no-fail-fast -j 2`、`cargo test --manifest-path gui/src-tauri/Cargo.toml -p qidiwork-cli -j 2`、`cd gui && npm run build`、`node gui/tests/check-acp-lifecycle.mjs`。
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
