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

// --------------------------------------------- 设备码验证 URL 白名单 --

/// 规范化主机名:小写、去尾点(URL 解析保留尾点,不能让它绕过同域比较)。
fn normalize_host(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// 校验时使用的主机键:IP 字面量与域名分开,避免 `127.0.0.1` 与同名域名混淆。
#[derive(Debug, Clone, PartialEq, Eq)]
enum HostKey {
    Ip(String),
    Domain(String),
}

fn host_key(url: &url::Url) -> Option<HostKey> {
    match url.host()? {
        url::Host::Domain(d) => {
            let d = normalize_host(d);
            (!d.is_empty()).then_some(HostKey::Domain(d))
        }
        url::Host::Ipv4(ip) => Some(HostKey::Ip(ip.to_string())),
        url::Host::Ipv6(ip) => Some(HostKey::Ip(ip.to_string())),
    }
}

fn describe_host(host: &HostKey) -> String {
    match host {
        HostKey::Ip(ip) | HostKey::Domain(ip) => ip.clone(),
    }
}

/// 回环主机:localhost / 127.0.0.0/8 / ::1。仅这些主机允许明文 http。
fn is_loopback_host(host: &HostKey) -> bool {
    match host {
        HostKey::Ip(ip) => ip
            .parse::<std::net::IpAddr>()
            .is_ok_and(|addr| addr.is_loopback()),
        HostKey::Domain(d) => d == "localhost",
    }
}

/// 常见两段式公共后缀:这些后缀下取最后三段作为可注册域(如 qidiai.com.cn)。
/// 只用于收紧同域判断;未列入的后缀按最后两段处理,不会放宽到跨可注册域。
const TWO_PART_PUBLIC_SUFFIXES: &[&str] = &[
    "ac.cn", "com.cn", "edu.cn", "gov.cn", "net.cn", "org.cn", "ac.jp", "co.jp", "ne.jp",
    "or.jp", "ac.uk", "co.uk", "gov.uk", "org.uk", "com.au", "net.au", "org.au", "com.br",
    "com.hk", "com.mo", "com.my", "com.sg", "com.tw", "co.in", "co.kr", "or.kr", "co.nz",
    "co.za",
];

/// 取可注册域:最后两段;已知两段式公共后缀取最后三段。单标签/空主机返回 None。
fn registrable_domain(domain: &str) -> Option<String> {
    let labels: Vec<&str> = domain.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() < 2 {
        return None;
    }
    let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    let take = if labels.len() >= 3 && TWO_PART_PUBLIC_SUFFIXES.contains(&last_two.as_str()) {
        3
    } else {
        2
    };
    Some(labels[labels.len() - take..].join("."))
}

/// 验证 URL 主机是否落在 issuer 的信任域内:
/// - issuer 为 IP/localhost:要求精确 host 相同(本地/内网调试);
/// - issuer 为域名:要求同一可注册域(api.qidiai.ltd 与 accounts.qidiai.ltd 同域);
/// - 单标签/非法主机不放宽,只允许精确匹配。
fn hosts_share_scope(uri_host: &HostKey, issuer_host: &HostKey) -> bool {
    if matches!(issuer_host, HostKey::Ip(_)) || is_loopback_host(issuer_host) {
        return uri_host == issuer_host;
    }
    match (uri_host, issuer_host) {
        (HostKey::Domain(uri), HostKey::Domain(issuer)) => {
            if uri == issuer {
                return true;
            }
            match (registrable_domain(uri), registrable_domain(issuer)) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            }
        }
        _ => false,
    }
}

/// 设备码验证 URL 不合规的具体原因(用于 warning 日志与单测)。
#[derive(Debug, Clone, PartialEq, Eq)]
enum VerificationUriError {
    /// 无法解析;只记录长度,避免把可能含 user_code 的原始行写进日志。
    Unparseable(usize),
    InvalidIssuer,
    InsecureScheme(String),
    NonLoopbackHttp(String),
    HostMismatch {
        host: String,
        issuer_host: String,
    },
}

impl std::fmt::Display for VerificationUriError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unparseable(len) => write!(f, "无法解析验证 URL(长度 {len})"),
            Self::InvalidIssuer => write!(f, "已配置的 OAuth issuer 无法解析或不是 https"),
            Self::InsecureScheme(scheme) => {
                write!(f, "不支持的 scheme {scheme:?}(只接受 https 或回环 http)")
            }
            Self::NonLoopbackHttp(host) => write!(f, "非回环主机 {host} 不允许明文 http"),
            Self::HostMismatch { host, issuer_host } => {
                write!(f, "主机 {host} 与已配置 issuer 主机 {issuer_host} 不同域")
            }
        }
    }
}

/// 校验内核输出的设备码验证 URL:
/// 1. scheme 只接受 https,或回环主机(localhost/127.0.0.1/[::1])上的 http;
/// 2. 主机必须与已配置 issuer 同可注册域(issuer 为 IP/localhost 时精确匹配)。
fn validate_verification_uri(uri: &str, issuer: &str) -> Result<(), VerificationUriError> {
    let parsed = url::Url::parse(uri).map_err(|_| VerificationUriError::Unparseable(uri.len()))?;
    let issuer_url = url::Url::parse(issuer).map_err(|_| VerificationUriError::InvalidIssuer)?;
    if issuer_url.scheme() != "https" {
        return Err(VerificationUriError::InvalidIssuer);
    }
    let issuer_host = host_key(&issuer_url).ok_or(VerificationUriError::InvalidIssuer)?;
    let uri_host = host_key(&parsed).ok_or_else(|| VerificationUriError::HostMismatch {
        host: "<missing>".to_string(),
        issuer_host: describe_host(&issuer_host),
    })?;
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback_host(&uri_host) => {}
        "http" => {
            return Err(VerificationUriError::NonLoopbackHttp(describe_host(
                &uri_host,
            )));
        }
        other => return Err(VerificationUriError::InsecureScheme(other.to_string())),
    }
    if !hosts_share_scope(&uri_host, &issuer_host) {
        return Err(VerificationUriError::HostMismatch {
            host: describe_host(&uri_host),
            issuer_host: describe_host(&issuer_host),
        });
    }
    Ok(())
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

/// 打开设备码登录验证地址：与 stderr 解析同一套白名单（同域 https 或回环 http）。
///
/// 0.1.16 起前端不再有 opener 的 open-url 能力（P0-5 收窄），登录地址统一经本命令打开，
/// 后端二次校验，防止前端状态被篡改后打开任意地址。
#[tauri::command]
pub async fn open_login_uri(uri: String) -> Result<(), String> {
    let issuer = validated_issuer()?;
    validate_verification_uri(&uri, &issuer).map_err(|e| e.to_string())?;
    tauri_plugin_opener::open_url(uri, None::<&str>).map_err(|e| format!("打开登录地址失败: {e}"))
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
    // inject_oauth_env 已校验 issuer;这里取回同一值,作为验证 URL 的 host 白名单基准。
    let issuer = match validated_issuer() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "OAuth issuer 配置无效,登录已中止");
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
    };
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
                    match validate_verification_uri(t, &issuer) {
                        Ok(()) => {
                            uri = Some(t.to_string());
                            // 完整验证 URL 常以 ?user_code=XXXX-YYYY 预填设备码,优先从中取。
                            if code.is_none() {
                                code = code_from_uri(t);
                            }
                        }
                        Err(e) => {
                            // 非法行只忽略并告警,不中断登录:后续仍可能有合法 URL。
                            tracing::warn!(error = %e, "忽略不合规的设备码验证 URL");
                        }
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

    const TEST_ISSUER: &str = "https://api.qidiai.ltd";

    #[test]
    fn verification_uri_accepts_https_same_registrable_domain() {
        // 同 host、同可注册域的子域(api ↔ accounts)、可注册域本身都放行。
        for uri in [
            "https://api.qidiai.ltd/activate?user_code=HYMS-CKKD",
            "https://accounts.qidiai.ltd/activate?user_code=HYMS-CKKD",
            "https://qidiai.ltd/activate",
        ] {
            assert!(
                validate_verification_uri(uri, TEST_ISSUER).is_ok(),
                "应放行同域 https: {uri}"
            );
        }
    }

    #[test]
    fn verification_uri_rejects_http_non_loopback() {
        // 明文 http 仅在回环主机可用;公网同域主机一律拒绝。
        assert_eq!(
            validate_verification_uri("http://api.qidiai.ltd/activate", TEST_ISSUER),
            Err(VerificationUriError::NonLoopbackHttp(
                "api.qidiai.ltd".to_string()
            ))
        );
        assert!(matches!(
            validate_verification_uri("http://accounts.qidiai.ltd/activate", TEST_ISSUER),
            Err(VerificationUriError::NonLoopbackHttp(_))
        ));
        // 非 http(s) scheme 同样拒绝。
        assert!(matches!(
            validate_verification_uri("ftp://api.qidiai.ltd/activate", TEST_ISSUER),
            Err(VerificationUriError::InsecureScheme(_))
        ));
        // 完全无法解析的行。
        assert!(matches!(
            validate_verification_uri("https://", TEST_ISSUER),
            Err(VerificationUriError::Unparseable(_))
        ));
    }

    #[test]
    fn verification_uri_rejects_cross_domain_host() {
        // 跨域 host 与 userinfo 混淆一律拒绝。
        for uri in [
            "https://evil.example/activate",
            "https://api.qidiai.ltd@evil.example/activate",
            "https://accounts.qidiai.ltd.evil.example:8443/activate",
        ] {
            assert!(
                matches!(
                    validate_verification_uri(uri, TEST_ISSUER),
                    Err(VerificationUriError::HostMismatch { .. })
                ),
                "应拒绝跨域 host: {uri}"
            );
        }
    }

    #[test]
    fn verification_uri_rejects_lookalike_suffix_host() {
        // lookalike:把官方主机当前缀挂到攻击者域名下,不能靠字符串后缀命中。
        assert_eq!(
            validate_verification_uri(
                "https://api.qidiai.ltd.evil.com/activate?user_code=HYMS-CKKD",
                TEST_ISSUER
            ),
            Err(VerificationUriError::HostMismatch {
                host: "api.qidiai.ltd.evil.com".to_string(),
                issuer_host: "api.qidiai.ltd".to_string(),
            })
        );
        for uri in [
            "https://qidiai.ltd.evil.com/activate",
            // 前缀粘连(notqidiai.ltd)不得命中 qidiai.ltd。
            "https://notqidiai.ltd/activate",
            // 跨可注册域(evil-qidiai.ltd 与 qidiai.ltd 不同)。
            "https://evil-qidiai.ltd/activate",
        ] {
            assert!(
                matches!(
                    validate_verification_uri(uri, TEST_ISSUER),
                    Err(VerificationUriError::HostMismatch { .. })
                ),
                "应拒绝 lookalike host: {uri}"
            );
        }
    }

    #[test]
    fn verification_uri_allows_loopback_http_and_exact_local_host() {
        // issuer 为 localhost/IP 时精确匹配:回环 http 放行。
        for (issuer, uri) in [
            (
                "https://localhost:8443",
                "http://localhost:3000/activate?user_code=HYMS-CKKD",
            ),
            ("https://127.0.0.1:8443", "http://127.0.0.1:3000/activate"),
            ("https://[::1]:8443", "http://[::1]:3000/activate"),
        ] {
            assert!(
                validate_verification_uri(uri, issuer).is_ok(),
                "应放行回环 http: issuer={issuer} uri={uri}"
            );
        }
        // 回环 http 仍须精确命中 issuer host:localhost ↔ 127.0.0.1 不互认。
        assert!(matches!(
            validate_verification_uri("http://localhost:3000/activate", "https://127.0.0.1:8443"),
            Err(VerificationUriError::HostMismatch { .. })
        ));
        assert!(matches!(
            validate_verification_uri("http://127.0.0.1:3000/activate", "https://localhost:8443"),
            Err(VerificationUriError::HostMismatch { .. })
        ));
        // localhost.evil.com 不是回环主机,明文 http 必须拒绝。
        assert!(matches!(
            validate_verification_uri(
                "http://localhost.evil.com/activate",
                "https://localhost:8443"
            ),
            Err(VerificationUriError::NonLoopbackHttp(_))
        ));
        // 官方 issuer 下,http://localhost 与 api.qidiai.ltd 不同域,拒绝。
        assert!(matches!(
            validate_verification_uri("http://localhost:3000/activate", TEST_ISSUER),
            Err(VerificationUriError::HostMismatch { .. })
        ));
        // issuer 自身非 https 时一律拒绝(与 validate_issuer 的 fail-closed 一致)。
        assert_eq!(
            validate_verification_uri(
                "http://localhost:3000/activate",
                "http://localhost:8443"
            ),
            Err(VerificationUriError::InvalidIssuer)
        );
    }

    #[test]
    fn valid_verification_uri_still_yields_user_code() {
        let uri = "https://accounts.qidiai.ltd/activate?user_code=HYMS-CKKD";
        assert!(validate_verification_uri(uri, TEST_ISSUER).is_ok());
        // 合法 URL 仍按原逻辑从 user_code= 取码。
        assert_eq!(code_from_uri(uri).as_deref(), Some("HYMS-CKKD"));
        // 带 & 续接的合法 URL 同样能取码。
        let uri2 = "https://accounts.qidiai.ltd/activate?foo=1&user_code=AB23-4CD5&bar=2";
        assert!(validate_verification_uri(uri2, TEST_ISSUER).is_ok());
        assert_eq!(code_from_uri(uri2).as_deref(), Some("AB23-4CD5"));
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
