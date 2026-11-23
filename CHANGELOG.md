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

### Added
- GitHub Actions CI/CD workflow (ci.yml)
- This CHANGELOG.md
- Bid export now measures real page/word counts via local WPS COM after export, with an optional page-count red line (`max_pages`): the export dialog gained a red-line input, and results show measured pages/words plus an over-limit warning; measurement degrades gracefully (no blocking) when WPS is absent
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

## [0.1.220-alpha.4] - 2026-07-22

### Initial Fork
- Forked from grok-build as QIDI Code
- Renamed workspace crates from `xai-grok-*` to `cf-*`
- Native Windows support (no WSL required)
- 72 crates, ~2,140 source files
- Supports OpenAI/Anthropic/xAI providers via chat completions API
- ratatui-based TUI with 32MB stack thread for Windows debug builds
- Config directory: `~/.qidi/`
