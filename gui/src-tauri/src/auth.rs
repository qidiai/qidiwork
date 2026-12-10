//! 账号登录入口(方案 P1-3):读 `auth.json` 判断登录态,经 `GET /v1/user`
//! 拉取套餐/今日用量/配额;登录走内核 `login --device-auth` 子进程,把设备码
//! 与验证 URL 经 `auth-event` 事件推给前端;退出走内核 `logout` 子进程。
//!
//! 纪律:
//! - access token 只在 Rust 侧持有(读 auth.json、发 /v1/user),绝不下发前端;
//! - 前端只见脱敏后的 AuthStatus(email/plan/usage/quota);
//! - 网络失败不影响本地登录态判定(token 有效但 /v1/user 挂了 → 仍 logged_in,
//!   usage/quota 留空并在 detail 里说明)。

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const DEFAULT_ISSUER: &str = "https://api.qidiai.ltd";
const DEFAULT_CLIENT_ID: &str = "qidi-code";

// ----------------------------------------------------------- 路径与 scope --

/// env 值 → 生效 issuer:空白(含纯空白)回退默认 HTTPS issuer,再去尾斜杠。
/// 抽成纯函数便于单测(lib 测试禁 unsafe,无法安全改写 env)。
fn resolve_issuer(raw: Option<String>) -> String {
    raw.filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ISSUER.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn issuer() -> String {
    resolve_issuer(std::env::var("QIDI_OAUTH2_ISSUER").ok())
}

fn client_id() -> String {
    std::env::var("QIDI_OAUTH2_CLIENT_ID")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string())
}

/// 校验最终 issuer:scheme 必须为 https 且 host 存在(用 reqwest::Url::parse
/// 解析,避免手写字符串判断漏掉 userinfo/端口等边角)。空白 env 已回退默认
/// HTTPS issuer,故默认值天然通过。错误文案同时点名环境变量与 https://,
/// 便于用户定位配置问题。
fn validate_issuer(raw: &str) -> Result<String, String> {
    let parsed = reqwest::Url::parse(raw).map_err(|e| {
        format!(
            "QIDI_OAUTH2_ISSUER 无效({e}):必须是 https:// 开头的完整 URL,如 https://api.qidiai.ltd"
        )
    })?;
    if parsed.scheme() != "https" {
        return Err(format!(
            "QIDI_OAUTH2_ISSUER 必须使用 https://(当前为 {raw}),拒绝降级到明文 issuer"
        ));
    }
    if parsed.host_str().is_none_or(|h| h.is_empty()) {
        return Err(format!(
            "QIDI_OAUTH2_ISSUER 缺少 host:无法解析出 https:// 的主机名({raw})"
        ));
    }
    Ok(raw.to_string())
}

/// 读取并校验当前生效的 issuer(env 空白回退默认 HTTPS issuer)。
fn validated_issuer() -> Result<String, String> {
    validate_issuer(&issuer())
}

/// 内核默认 issuer 是 auth.x.ai,与 GUI 的 api.qidiai.ltd scope 不一致;
/// spawn 内核前注入 GUI 解析好的 OAuth 配置,保证登录/退出/续期同一 scope。
/// 校验通过才注入;无效 issuer(如 http:// 或空 host)拒绝注入任何 OAuth env。
pub fn inject_oauth_env(cmd: &mut tokio::process::Command) -> Result<(), String> {
    let issuer = validated_issuer()?;
    cmd.env("QIDI_OAUTH2_ISSUER", issuer);
    cmd.env("QIDI_OAUTH2_CLIENT_ID", client_id());
    Ok(())
}

/// grok_home:与内核一致,`$QIDI_HOME` 优先,否则 `~/.qidi`。
fn grok_home(home: &Path) -> PathBuf {
    std::env::var_os("QIDI_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".qidi"))
}

fn auth_json_path(home: &Path) -> PathBuf {
    grok_home(home).join("auth.json")
}

/// auth.json 顶层 scope key = `{issuer}::{client_id}`(与 cf-shell config.rs 一致)。
fn scope_key() -> String {
    format!("{}::{}", issuer(), client_id())
}

/// 内核可执行文件解析(与 SpawnConfig::default_agent 同一优先级)。
fn resolve_program(app: &AppHandle) -> String {
    if let Ok(p) = std::env::var("QIDIWORK_AGENT_PATH") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    let name = format!("qidiwork{}", std::env::consts::EXE_SUFFIX);
    app.path()
        .resource_dir()
        .ok()
        .map(|d| d.join(&name))
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "qidiwork".to_string())
}

// --------------------------------------------------------------- 数据结构 --

/// auth.json 里 GrokAuth 的脱敏投影(只取展示所需字段;绝不 clone key 到响应)。
#[derive(Debug, Clone, Deserialize)]
struct StoredAuth {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    email: Option<String>,
    /// access token(仅 Rust 侧用于发 /v1/user,绝不出 Rust)。
    #[serde(default)]
    key: String,
}

#[derive(Debug, Serialize)]
pub struct UsageToday {
    requests: i64,
    tokens: i64,
}

#[derive(Debug, Serialize)]
pub struct Quota {
    requests_limit: i64,
    tokens_limit: i64,
    requests_left: i64,
    tokens_left: i64,
}

/// 返回给前端的账号状态(不含任何 token)。
#[derive(Debug, Serialize)]
pub struct AuthStatus {
    pub logged_in: bool,
    pub email: Option<String>,
    pub user_id: Option<String>,
    pub plan: Option<String>,
    pub usage_today: Option<UsageToday>,
    pub quota: Option<Quota>,
    /// 补充说明(网络错误等),脱敏后给用户看。
    pub detail: Option<String>,
}

/// 从 auth.json 读出当前 scope 的登录记录。文件缺失/无该 scope → None。
/// 只接受精确 `{issuer}::{client_id}` 命中,不做单条记录兜底——兜底会在
/// env 覆盖 issuer/client_id 与登录时不一致时误选他人登录态。
fn read_stored(home: &Path) -> Option<StoredAuth> {
    let raw = std::fs::read_to_string(auth_json_path(home)).ok()?;
    let map: std::collections::BTreeMap<String, StoredAuth> = serde_json::from_str(&raw).ok()?;
    map.get(&scope_key()).cloned()
}

/// 充值模块(Rust 侧)需要的凭据投影:精确 scope 的 user_id + access token。
///
/// 刻意**不实现** `Debug` / `Serialize` / `Clone`:token 只允许参与 Rust 侧
/// HTTP 请求,任何日志或 IPC 序列化都不应能拿到它。
pub(crate) struct StoredCredentials {
    /// 当前 scope 的 user_id(auth.json 缺失时为空串)。
    pub(crate) user_id: String,
    /// 当前 scope 的 access token(已是 trim 后的非空值)。
    pub(crate) access_token: String,
}

/// 读取当前 scope 的 access token 与 user_id(未登录/空 token → None)。
///
/// 复用 [`read_stored`] 的精确 scope 命中规则,不做跨 scope 兜底;token 只在
/// 返回值里交给 Rust 调用方,绝不进入前端响应。
pub(crate) fn read_credentials(home: &Path) -> Option<StoredCredentials> {
    let stored = read_stored(home)?;
    let access_token = stored.key.trim().to_string();
    if access_token.is_empty() {
        return None;
    }
    Some(StoredCredentials {
        user_id: stored.user_id.trim().to_string(),
        access_token,
    })
}

// ------------------------------------------------------------- 状态查询 --

/// 组装配号状态:本地读 token → 在线拉 /v1/user。
async fn build_status(home: &Path) -> AuthStatus {
    let stored = match read_stored(home) {
        Some(s) if !s.key.trim().is_empty() => s,
        _ => {
            return AuthStatus {
                logged_in: false,
                email: None,
                user_id: None,
                plan: None,
                usage_today: None,
                quota: None,
                detail: None,
            };
        }
    };
    let url = format!("{}/v1/user", issuer());
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return AuthStatus {
                logged_in: true,
                email: stored.email,
                user_id: Some(stored.user_id),
                plan: None,
                usage_today: None,
                quota: None,
                detail: Some(format!("无法初始化网络客户端: {e}")),
            };
        }
    };
    match client
        .get(&url)
        .bearer_auth(stored.key.trim())
        .send()
        .await
    {
        Err(e) => AuthStatus {
            logged_in: true,
            email: stored.email,
            user_id: Some(stored.user_id),
            plan: None,
            usage_today: None,
            quota: None,
            detail: Some(format!("服务器连接失败:{e}")),
        },
        Ok(resp) if !resp.status().is_success() => {
            let code = resp.status();
            // access token 短 TTL(15 分钟),GUI 绝不自行刷新(刷新轮换 +
            // 重用族吊销会踢掉内核)。GUI 只读取;配额待内核下次启动
            // 续期 auth.json 后再点「刷新」。email/user_id 本地已可用。
            let detail = if code.as_u16() == 401 || code.as_u16() == 403 {
                "登录凭证待自动续期,发送任务后此处配额将可用".to_string()
            } else {
                format!("服务器返回 {code}")
            };
            AuthStatus {
                logged_in: true,
                email: stored.email,
                user_id: Some(stored.user_id),
                plan: None,
                usage_today: None,
                quota: None,
                detail: Some(detail),
            }
        }
        Ok(resp) => {
            let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
            let usage_today = body.get("usage_today").and_then(|u| {
                Some(UsageToday {
                    requests: u.get("requests")?.as_i64()?,
                    tokens: u.get("tokens")?.as_i64()?,
                })
            });
            let quota = body.get("quota").and_then(|q| {
                Some(Quota {
                    requests_limit: q.get("requests_limit")?.as_i64()?,
                    tokens_limit: q.get("tokens_limit")?.as_i64()?,
                    requests_left: q.get("requests_left")?.as_i64()?,
                    tokens_left: q.get("tokens_left")?.as_i64()?,
                })
            });
            AuthStatus {
                logged_in: true,
                email: stored.email,
                user_id: Some(
                    body.get("userId")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(stored.user_id),
                ),
                plan: body
                    .get("plan")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                usage_today,
                quota,
                detail: None,
            }
        }
    }
}

#[tauri::command]
pub async fn auth_status(app: AppHandle) -> Result<AuthStatus, String> {
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    // 发请求前拒绝非 HTTPS issuer,避免拿明文地址去拉 /v1/user。
    validated_issuer()?;
    Ok(build_status(&home).await)
}

// ---------------------------------------------------------------- 登录 --

#[derive(Clone, Serialize)]
struct AuthEvent {
    phase: &'static str, // starting | pending | success | error
    #[serde(skip_serializing_if = "Option::is_none")]
    verification_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

/// 从验证 URL 的 `user_code=` 查询参数取设备码(服务端下发 complete URL 时)。
fn code_from_uri(uri: &str) -> Option<String> {
    let rest = uri.split_once("user_code=").map(|x| x.1)?;
    let cand = rest.split(['&', '#']).next().unwrap_or("").trim().to_string();
    looks_like_user_code(&cand).then_some(cand)
}

/// 判断一行是否是设备码(分组大写基数字母,含连字符,如 `HYMS-CKKD`)。
/// 至少两组以剔除 `ERROR`/`INFO` 之类的孤立大写词。
fn looks_like_user_code(s: &str) -> bool {
    let t = s.trim();
    let groups: Vec<&str> = t.split('-').collect();
    groups.len() >= 2
        && groups.iter().all(|g| {
            (3..=6).contains(&g.len()) && g.chars().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        })
}

/// 触发设备码登录:后台 spawn 内核 `login --device-auth`,解析 stderr 推事件,
/// 子进程退出后重读 auth.json 推 success/error。命令本身立即返回。
#[tauri::command]
pub async fn auth_login(app: AppHandle) -> Result<(), String> {
    let program = resolve_program(&app);
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    // spawn 前拒绝无效 issuer:无效配置不启动登录子进程。
    validated_issuer()?;
    let app2 = app.clone();
    tokio::spawn(async move {
        run_device_login(app2, program, home).await;
    });
    Ok(())
}

async fn run_device_login(app: AppHandle, program: String, home: PathBuf) {
    let _ = app.emit(
        "auth-event",
        AuthEvent {
            phase: "starting",
            verification_uri: None,
            user_code: None,
            message: None,
        },
    );

    let mut command = Command::new(&program);
    command
        .args(["login", "--device-auth"])
        .current_dir(&home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // 与主会话一致：隐藏 console 子进程的窗口。否则登录期间会弹出
        // 一个黑窗口，用户关掉它时内核收到 CTRL_CLOSE_EVENT，以
        // 0xC000013A(STATUS_CONTROL_C_EXIT) 退出，前端显示“登录未完成”。
        command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    }
    if inject_oauth_env(&mut command).is_err() {
        let _ = app.emit(
            "auth-event",
            AuthEvent {
                phase: "error",
                verification_uri: None,
                user_code: None,
                message: Some("OAuth issuer 配置无效,登录已中止".to_string()),
            },
        );
        return;
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = app.emit(
                "auth-event",
                AuthEvent {
                    phase: "error",
                    verification_uri: None,
                    user_code: None,
                    message: Some(format!("无法启动内核: {e}")),
                },
            );
            return;
        }
    };

    let stderr = child.stderr.take().expect("已声明 piped stderr");
    let mut lines = BufReader::new(stderr).lines();
    let mut uri: Option<String> = None;
    let mut code: Option<String> = None;
    let mut emitted_pending = false;

    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let t = line.trim();
                if uri.is_none() && (t.starts_with("http://") || t.starts_with("https://")) {
                    uri = Some(t.to_string());
                    // 完整验证 URL 常以 ?user_code=XXXX-YYYY 预填设备码,优先从中取。
                    if code.is_none() {
                        code = code_from_uri(t);
                    }
                } else if code.is_none() && looks_like_user_code(t) {
                    code = Some(t.to_string());
                }
                if !emitted_pending && uri.is_some() {
                    emitted_pending = true;
                    let _ = app.emit(
                        "auth-event",
                        AuthEvent {
                            phase: "pending",
                            verification_uri: uri.clone(),
                            user_code: code.clone(),
                            message: None,
                        },
                    );
                }
            }
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(error = %e, "读取 login stderr 失败");
                break;
            }
        }
    }

    let status = child.wait().await;
    match status {
        Ok(s) if s.success() => {
            // 补发一次带 code 的 pending(若 code 比 uri 晚到),再报成功。
            let _ = app.emit(
                "auth-event",
                AuthEvent {
                    phase: "success",
                    verification_uri: uri,
                    user_code: code,
                    message: None,
                },
            );
        }
        Ok(s) => {
            let _ = app.emit(
                "auth-event",
                AuthEvent {
                    phase: "error",
                    verification_uri: None,
                    user_code: None,
                    message: Some(format!("登录未完成(内核退出码 {:?})", s.code())),
                },
            );
        }
        Err(e) => {
            let _ = app.emit(
                "auth-event",
                AuthEvent {
                    phase: "error",
                    verification_uri: None,
                    user_code: None,
                    message: Some(format!("等待登录进程失败: {e}")),
                },
            );
        }
    }
}

// ---------------------------------------------------------------- 退出 --

/// 登出:spawn 内核 `logout` 删除本地 token,成功后返回脱敏的未登录状态。
#[tauri::command]
pub async fn auth_logout(app: AppHandle) -> Result<AuthStatus, String> {
    let program = resolve_program(&app);
    let home = app.path().home_dir().ok().ok_or("无法解析主目录")?;
    // 启动子进程前拒绝无效 issuer,避免把明文 issuer 传给内核 logout。
    validated_issuer()?;
    let mut command = Command::new(&program);
    command
        .arg("logout")
        .current_dir(&home)
        .stdin(std::process::Stdio::null());
    inject_oauth_env(&mut command)?;
    let out = command
        .output()
        .await
        .map_err(|e| format!("无法启动内核: {e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        tracing::warn!(code = ?out.status.code(), stderr = %msg, "logout 非零退出");
    }
    Ok(build_status(&home).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 真机 `qidiwork login --device-auth` 抓到的 stderr 逐行(设备码可能纯字母)。
    #[test]
    fn code_shape_accepts_letters_only_and_rejects_noise() {
        assert!(looks_like_user_code("HYMS-CKKD"));
        assert!(looks_like_user_code("  AB23-4CD5  "));
        assert!(!looks_like_user_code("ERROR")); // 孤立大写词无连字符
        assert!(!looks_like_user_code("Confirm this code in your browser:"));
        assert!(!looks_like_user_code("Waiting for authorization..."));
        assert!(!looks_like_user_code(""));
    }

    #[test]
    fn code_prefers_url_param() {
        assert_eq!(
            code_from_uri("https://api.qidiai.ltd/activate?user_code=HYMS-CKKD").as_deref(),
            Some("HYMS-CKKD")
        );
        // 参数后有 & 续接也能截断
        assert_eq!(
            code_from_uri("https://x/activate?foo=1&user_code=AB23-4CD5&bar=2").as_deref(),
            Some("AB23-4CD5")
        );
        assert_eq!(code_from_uri("https://api.qidiai.ltd/activate"), None);
    }

    #[test]
    fn read_stored_requires_exact_scope_key() {
        let dir = std::env::temp_dir().join(format!(
            "qidiwork-auth-read-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // read_stored 走 grok_home(home)/auth.json,与 auth_json_path 同源。
        let path = auth_json_path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let key = scope_key();

        // 精确 scope 命中。
        std::fs::write(
            &path,
            format!(r#"{{"{key}":{{"key":"tok","user_id":"u1"}}}}"#),
        )
        .unwrap();
        let stored = read_stored(&dir).expect("精确 scope 应命中");
        assert_eq!(stored.key, "tok");

        // 单条记录但 scope 不匹配 → None(不再兜底)。
        std::fs::write(&path, r#"{"https://other.example::cli":{"key":"tok2"}}"#).unwrap();
        assert!(read_stored(&dir).is_none(), "scope 不匹配不得兜底");

        // 多条记录且当前 scope 命中 → 取当前 scope。
        std::fs::write(
            &path,
            format!(
                r#"{{"https://other.example::cli":{{"key":"tok2"}},"{key}":{{"key":"tok3"}}}}"#
            ),
        )
        .unwrap();
        let stored = read_stored(&dir).expect("多记录也应命中当前 scope");
        assert_eq!(stored.key, "tok3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_credentials_requires_exact_scope_and_non_blank_token() {
        let dir = std::env::temp_dir().join(format!(
            "qidiwork-auth-creds-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = auth_json_path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let key = scope_key();

        std::fs::write(
            &path,
            format!(r#"{{"{key}":{{"key":" tok ","user_id":" u_1 "}}}}"#),
        )
        .unwrap();
        let creds = read_credentials(&dir).expect("精确 scope 应返回凭据");
        assert_eq!(creds.access_token, "tok");
        assert_eq!(creds.user_id, "u_1");

        // 空 token 视为未登录,不得把空串当成可用凭据。
        std::fs::write(
            &path,
            format!(r#"{{"{key}":{{"key":"   ","user_id":"u_1"}}}}"#),
        )
        .unwrap();
        assert!(read_credentials(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_issuer_rejects_non_https_and_bad_host() {
        assert!(validate_issuer("https://api.qidiai.ltd").is_ok());
        assert!(validate_issuer("https://sso.example.test/").is_ok());
        // http:// 明文必须拒绝,且文案点名 QIDI_OAUTH2_ISSUER 与 https://。
        let err = validate_issuer("http://api.qidiai.ltd").unwrap_err();
        assert!(err.contains("QIDI_OAUTH2_ISSUER"), "{err}");
        assert!(err.contains("https://"), "{err}");
        // ftp 等其他 scheme 同样拒绝。
        assert!(validate_issuer("ftp://api.qidiai.ltd").is_err());
        // 无法解析的裸串。
        assert!(validate_issuer("api.qidiai.ltd").is_err());
        // https 但缺 host。
        assert!(validate_issuer("https://").is_err());
    }

    /// 空白 env(含纯空白/空串/未设置)回退默认 HTTPS issuer,并去尾斜杠。
    #[test]
    fn resolve_issuer_falls_back_to_default_when_blank() {
        assert_eq!(resolve_issuer(None), DEFAULT_ISSUER);
        assert_eq!(resolve_issuer(Some("   ".to_string())), DEFAULT_ISSUER);
        assert_eq!(resolve_issuer(Some("".to_string())), DEFAULT_ISSUER);
        assert_eq!(
            resolve_issuer(Some("https://sso.example.test/".to_string())),
            "https://sso.example.test"
        );
    }

    #[test]
    fn stored_auth_parses_real_file_shape() {
        // 与真实 auth.json 顶层结构一致:scope key → {user_id,email,key,...}
        let json = r#"{"https://api.qidiai.ltd::qidi-code":{"key":"tok","auth_mode":"oidc","user_id":"u_c28c715233aa35f6","email":"test@qidiai.ltd","expires_at":"2026-09-19T21:14:00.701751700Z"}}"#;
        let map: std::collections::BTreeMap<String, StoredAuth> =
            serde_json::from_str(json).expect("应能解析");
        let got = map.get("https://api.qidiai.ltd::qidi-code").expect("scope 命中");
        assert_eq!(got.user_id, "u_c28c715233aa35f6");
        assert_eq!(got.email.as_deref(), Some("test@qidiai.ltd"));
        assert_eq!(got.key, "tok");
    }
}
