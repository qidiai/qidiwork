//! GUI 充值入口:双额度读取 + 一次性票据打开充值网页。
//!
//! 与 `services/payment-sandbox` 的真实契约对齐:
//! - `GET /v1/wallet` → `{user_id, usage_credits, project_credits, version, updated_at}`;
//! - `POST /v1/auth/ticket` → `{ticket, expires_at, expires_in}`;
//! - 充值网页用 ticket 换 HttpOnly 会话,支付完成后经
//!   `qidiwork://recharge/return?order_id=...` 回跳桌面端。
//!
//! 纪律:
//! - access token / sandbox token 只在 Rust 侧读取和使用,绝不下发前端、不进日志;
//! - 前端只拿到额度快照、`{opened, expires_at}` 与 `sandbox` 标记;
//! - 所有服务地址都经 `url::Url` 真解析校验:非 loopback 强制 HTTPS,拒绝
//!   内嵌凭据/查询串/锚点等会把票据带到别处的形状;
//! - 401/403 统一提示重新登录,不把服务端原始报文直接抛给用户。

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Manager};
use tauri_plugin_opener::OpenerExt as _;
use url::Url;

use crate::auth::{StoredCredentials, read_credentials};

/// 充值服务 API 基址默认值(本地 payment-sandbox)。
const DEFAULT_PAYMENT_API_URL: &str = "http://127.0.0.1:8088";
/// 充值网页基址默认值(本地静态站点 `website/qidi-pay`)。
const DEFAULT_PAYMENT_WEB_URL: &str = "http://127.0.0.1:8787";

/// 单次请求整体超时:充值服务在本地/内网,15s 足够且不会挂死 IPC。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

// --------------------------------------------------------------- 服务地址 --

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointKind {
    Api,
    Web,
}

impl EndpointKind {
    fn env_name(self) -> &'static str {
        match self {
            Self::Api => "QIDI_PAYMENT_API_URL",
            Self::Web => "QIDI_PAYMENT_WEB_URL",
        }
    }

    fn default_url(self) -> &'static str {
        match self {
            Self::Api => DEFAULT_PAYMENT_API_URL,
            Self::Web => DEFAULT_PAYMENT_WEB_URL,
        }
    }
}

/// 本机回环判定:`localhost` 或任意回环 IP(含 `::1`)。
fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// 真解析并校验服务基址。
///
/// 规则:
/// - 必须是 `http` / `https` 绝对 URL,host 非空;
/// - 非 loopback 主机必须 HTTPS(票据不能走明文);
/// - 拒绝内嵌凭据、查询串与锚点(基址只用于拼 `/v1/...` 与 `/login`);
/// - 返回去掉尾部 `/` 的规范基址。
fn validate_endpoint(raw: &str, kind: EndpointKind) -> Result<String, String> {
    let name = kind.env_name();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{name} 为空:请填写完整 URL 或删除该变量使用默认值"));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|e| format!("{name} 无效({e}):必须是完整 URL,如 {}", kind.default_url()))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "{name} 只支持 http/https(当前为 {other}),拒绝未知协议"
            ));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{name} 不得包含内嵌凭据"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!("{name} 只能是服务基址,不得带查询串或锚点"));
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("{name} 缺少主机名: {trimmed}"))?;
    if parsed.scheme() == "http" && !is_loopback_host(host) {
        return Err(format!(
            "{name} 在非本机地址必须使用 https://(当前为 {trimmed}),拒绝明文传输登录票据"
        ));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

/// env 值 → 生效基址:空白(含纯空白)回退默认值,否则真解析校验。
fn resolve_endpoint(raw: Option<String>, kind: EndpointKind) -> Result<String, String> {
    let value = raw
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| kind.default_url().to_string());
    validate_endpoint(&value, kind)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaymentEndpoints {
    api_base: String,
    web_base: String,
}

fn resolve_endpoints(
    api_raw: Option<String>,
    web_raw: Option<String>,
) -> Result<PaymentEndpoints, String> {
    Ok(PaymentEndpoints {
        api_base: resolve_endpoint(api_raw, EndpointKind::Api)?,
        web_base: resolve_endpoint(web_raw, EndpointKind::Web)?,
    })
}

fn endpoints_from_env() -> Result<PaymentEndpoints, String> {
    resolve_endpoints(
        std::env::var("QIDI_PAYMENT_API_URL").ok(),
        std::env::var("QIDI_PAYMENT_WEB_URL").ok(),
    )
}

// ------------------------------------------------------------- 身份选择 --

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityMode {
    /// 本地沙箱:loopback 服务 + `QIDI_PAYMENT_SANDBOX_TOKEN`,身份由
    /// `X-Mock-User` 指定。
    Sandbox,
    /// 生产/无沙箱 token:使用 auth.json 里的 QIDI JWT。
    Production,
}

fn endpoint_is_loopback(base: &str) -> bool {
    Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .is_some_and(|h| is_loopback_host(&h))
}

/// 身份选择规则:只有「API 基址是本机回环」且「sandbox token 非空」才走沙箱;
/// 其余(含非 loopback 仍设置 token 的情况)一律用 QIDI JWT,避免把沙箱 token
/// 发到远端服务。
fn identity_mode(api_base: &str, sandbox_token: Option<&str>) -> IdentityMode {
    let has_token = sandbox_token.is_some_and(|t| !t.trim().is_empty());
    if endpoint_is_loopback(api_base) && has_token {
        IdentityMode::Sandbox
    } else {
        IdentityMode::Production
    }
}

/// 实际发请求的身份。刻意不派生 `Debug`:bearer token 不能进日志。
struct ResolvedAuth {
    bearer: String,
    /// 仅沙箱模式传给 `X-Mock-User`;生产为 None。
    mock_user: Option<String>,
    sandbox: bool,
}

fn resolve_auth(
    mode: IdentityMode,
    credentials: Option<StoredCredentials>,
    sandbox_token: Option<String>,
) -> Result<ResolvedAuth, String> {
    match mode {
        IdentityMode::Sandbox => {
            let token = sandbox_token
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .ok_or_else(|| "沙箱身份缺少 QIDI_PAYMENT_SANDBOX_TOKEN".to_string())?;
            let mock_user = credentials.map(|c| c.user_id).filter(|u| !u.is_empty());
            Ok(ResolvedAuth {
                bearer: token,
                mock_user,
                sandbox: true,
            })
        }
        IdentityMode::Production => {
            let creds = credentials
                .ok_or_else(|| "未登录:请先在设置中登录 QIDI 账号,再查看额度或充值".to_string())?;
            Ok(ResolvedAuth {
                bearer: creds.access_token,
                mock_user: None,
                sandbox: false,
            })
        }
    }
}

/// sandbox token 只从 Rust 进程环境读取;不落盘、不返回、不记录。
fn sandbox_token_from_env() -> Option<String> {
    std::env::var("QIDI_PAYMENT_SANDBOX_TOKEN").ok()
}

fn home_dir(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path().home_dir().ok()
}

// ----------------------------------------------------------------- 响应 --

/// 返回给前端的钱包快照(不含任何凭据)。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WalletInfo {
    pub user_id: String,
    pub usage_credits: i64,
    pub project_credits: i64,
    pub version: i64,
    pub updated_at: String,
    /// 当前是否使用本地沙箱身份(前端据此显示「模拟支付」提示)。
    pub sandbox: bool,
}

/// 严格解析 `/v1/wallet`:两类额度必须存在且为非负整数。
fn parse_wallet(body: &Value) -> Result<WalletInfo, String> {
    let usage = body
        .get("usage_credits")
        .and_then(Value::as_i64)
        .ok_or_else(|| "充值服务钱包响应缺少 usage_credits(整数)".to_string())?;
    let project = body
        .get("project_credits")
        .and_then(Value::as_i64)
        .ok_or_else(|| "充值服务钱包响应缺少 project_credits(整数)".to_string())?;
    if usage < 0 || project < 0 {
        return Err("充值服务钱包响应包含负数额度,已拒绝展示".to_string());
    }
    Ok(WalletInfo {
        user_id: body
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        usage_credits: usage,
        project_credits: project,
        version: body
            .get("version")
            .and_then(Value::as_i64)
            .unwrap_or_default(),
        updated_at: body
            .get("updated_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        sandbox: false,
    })
}

/// 一次性票据的解析结果。刻意不派生 `Debug`/`Serialize`:ticket 只允许流向
/// 系统浏览器的跳转 URL,不能进入日志或 IPC 响应。
struct TicketGrant {
    ticket: String,
    expires_at: String,
    expires_in: i64,
}

fn parse_ticket(body: &Value) -> Result<TicketGrant, String> {
    let ticket = body
        .get("ticket")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "充值服务未返回有效票据".to_string())?;
    Ok(TicketGrant {
        ticket: ticket.to_string(),
        expires_at: body
            .get("expires_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        expires_in: body
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or_default(),
    })
}

/// 去充值的返回体:只有「是否已打开浏览器」与票据到期时间,绝不含 ticket。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CheckoutInfo {
    pub opened: bool,
    pub expires_at: String,
}

/// 拼充值网页登录地址:`{web_base}/login#ticket=<一次性票据>`。
///
/// 票据放在 fragment 而不是 query:浏览器不会把 fragment 发送给服务器,
/// 因此不会出现在 nginx access log、Referer 或任何服务端中间件里;
/// 充值网页登录页从 `location.hash` 读取票据,交换成功后立即清掉 fragment。
fn build_login_url(web_base: &str, ticket: &str) -> Result<String, String> {
    let base = validate_endpoint(web_base, EndpointKind::Web)?;
    let trimmed = ticket.trim();
    if trimmed.is_empty() {
        return Err("充值服务返回空票据,已中止跳转".to_string());
    }
    let mut url = Url::parse(&base).map_err(|e| format!("QIDI_PAYMENT_WEB_URL 无效({e})"))?;
    let base_path = url.path().trim_end_matches('/').to_string();
    url.set_path(&format!("{base_path}/login"));
    url.set_query(None);
    // 与网页端 `URLSearchParams(location.hash.slice(1))` 对称:按
    // application/x-www-form-urlencoded 编码(空格→`+`,`+`/`/`/`=` 转义),
    // 避免票据里的符号被 fragment 原样带过去后解析失真。
    let encoded: String = url::form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
    url.set_fragment(Some(&format!("ticket={encoded}")));
    Ok(url.to_string())
}

/// 深链回跳携带的订单号白名单(与充值网页的深链校验一致)。
fn validate_order_id(raw: &str) -> Result<(), String> {
    let id = raw.trim();
    let valid = (1..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if valid {
        Ok(())
    } else {
        Err("充值订单号格式无效".to_string())
    }
}

// --------------------------------------------------------------- 网络层 --

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| format!("无法初始化网络客户端: {e}"))
}

/// HTTP 状态 → 用户可行动的中文文案(统一映射,401/403 引导重新登录)。
fn map_status(status: u16) -> String {
    match status {
        401 | 403 => "登录状态已失效或充值服务拒绝身份:请在设置中重新登录 QIDI 账号".to_string(),
        404 => {
            "充值服务未提供该接口:请检查 QIDI_PAYMENT_API_URL 是否指向 payment-sandbox".to_string()
        }
        409 => "充值服务状态冲突:请刷新后重试".to_string(),
        429 => "充值服务请求过于频繁:请稍后重试".to_string(),
        500..=599 => "充值服务暂时不可用:请稍后重试".to_string(),
        other => format!("充值服务返回 {other}"),
    }
}

/// 传输层错误 → 中文文案;区分超时/连接失败,便于用户检查本地服务。
fn map_request_error(err: &reqwest::Error, action: &str) -> String {
    if err.is_timeout() {
        format!("{action}超时:请确认充值服务已启动并监听正确地址")
    } else if err.is_connect() {
        format!("无法连接{action}:请确认充值服务地址与端口")
    } else {
        format!("{action}失败: {err}")
    }
}

/// 统一发请求:注入 bearer / X-Mock-User,成功解析 JSON,失败映射为中文。
async fn send_json(
    request: reqwest::RequestBuilder,
    auth: &ResolvedAuth,
    action: &str,
) -> Result<Value, String> {
    let mut request = request.bearer_auth(&auth.bearer);
    if let Some(user) = &auth.mock_user {
        request = request.header("X-Mock-User", user);
    }
    let resp = request
        .send()
        .await
        .map_err(|e| map_request_error(&e, action))?;
    if !resp.status().is_success() {
        return Err(map_status(resp.status().as_u16()));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| format!("解析{action}响应失败: {e}"))
}

async fn fetch_wallet(app: &AppHandle) -> Result<WalletInfo, String> {
    let endpoints = endpoints_from_env()?;
    let sandbox_token = sandbox_token_from_env();
    let mode = identity_mode(&endpoints.api_base, sandbox_token.as_deref());
    let credentials = home_dir(app).and_then(|home| read_credentials(&home));
    let auth = resolve_auth(mode, credentials, sandbox_token)?;

    let url = format!("{}/v1/wallet", endpoints.api_base);
    let body = send_json(http_client()?.get(&url), &auth, "读取额度").await?;
    let mut wallet = parse_wallet(&body)?;
    wallet.sandbox = auth.sandbox;
    Ok(wallet)
}

// --------------------------------------------------------------- 命令 --

/// 读取当前登录用户的充值/用量额度。
#[tauri::command]
pub async fn recharge_wallet(app: AppHandle) -> Result<WalletInfo, String> {
    fetch_wallet(&app).await
}

/// 深链回跳/手动刷新额度。`order_id` 只做格式复核(防前端把畸形参数透传),
/// 不参与请求:额度以服务端 `/v1/wallet` 为唯一事实来源。
#[tauri::command]
pub async fn recharge_refresh(
    app: AppHandle,
    order_id: Option<String>,
) -> Result<WalletInfo, String> {
    if let Some(id) = order_id.as_deref() {
        validate_order_id(id)?;
    }
    fetch_wallet(&app).await
}

/// 申请一次性票据并打开充值网页。
///
/// 票据只存在于本函数内部与本机浏览器跳转 URL 中;返回体只有
/// `{opened, expires_at}`,不含票据。
#[tauri::command]
pub async fn recharge_checkout(app: AppHandle) -> Result<CheckoutInfo, String> {
    let endpoints = endpoints_from_env()?;
    let sandbox_token = sandbox_token_from_env();
    let mode = identity_mode(&endpoints.api_base, sandbox_token.as_deref());
    let credentials = home_dir(&app).and_then(|home| read_credentials(&home));
    let auth = resolve_auth(mode, credentials, sandbox_token)?;

    let ticket_url = format!("{}/v1/auth/ticket", endpoints.api_base);
    let body = send_json(http_client()?.post(&ticket_url), &auth, "申请充值票据").await?;
    let grant = parse_ticket(&body)?;
    let login_url = build_login_url(&endpoints.web_base, &grant.ticket)?;

    app.opener()
        .open_url(login_url, None::<&str>)
        .map_err(|_| "无法打开系统浏览器:请检查默认浏览器设置".to_string())?;

    // 只记录到期时间与沙箱标记;ticket 与跳转 URL 一律不进日志。
    tracing::info!(
        expires_in = grant.expires_in,
        sandbox = auth.sandbox,
        "已签发充值票据并打开充值网页"
    );
    Ok(CheckoutInfo {
        opened: true,
        expires_at: grant.expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ------------------------------------------------------ 地址校验

    #[test]
    fn endpoint_defaults_cover_blank_and_trim_slash() {
        assert_eq!(
            resolve_endpoint(None, EndpointKind::Api).unwrap(),
            DEFAULT_PAYMENT_API_URL
        );
        assert_eq!(
            resolve_endpoint(Some("   ".to_string()), EndpointKind::Web).unwrap(),
            DEFAULT_PAYMENT_WEB_URL
        );
        assert_eq!(
            resolve_endpoint(
                Some(" http://127.0.0.1:9000/ ".to_string()),
                EndpointKind::Api
            )
            .unwrap(),
            "http://127.0.0.1:9000"
        );
    }

    #[test]
    fn endpoint_requires_https_off_loopback() {
        assert!(validate_endpoint("https://pay.qidiai.ltd", EndpointKind::Web).is_ok());
        assert!(validate_endpoint("http://localhost:8787", EndpointKind::Web).is_ok());
        assert!(validate_endpoint("http://127.0.0.1:8787", EndpointKind::Web).is_ok());
        assert!(validate_endpoint("http://[::1]:8787", EndpointKind::Web).is_ok());

        // 非 loopback 的明文地址必须拒绝,且文案点名环境变量与 https://。
        let err = validate_endpoint("http://pay.qidiai.ltd", EndpointKind::Web).unwrap_err();
        assert!(err.contains("QIDI_PAYMENT_WEB_URL"), "{err}");
        assert!(err.contains("https://"), "{err}");
        // 伪 loopback 域名不算本机。
        assert!(validate_endpoint("http://localhost.evil.example", EndpointKind::Api).is_err());
        // 未知协议 / 内嵌凭据 / 查询串 / 锚点 / 裸串。
        assert!(validate_endpoint("ftp://127.0.0.1", EndpointKind::Api).is_err());
        assert!(validate_endpoint("http://user:pass@127.0.0.1", EndpointKind::Api).is_err());
        assert!(validate_endpoint("http://127.0.0.1:8088/?a=1", EndpointKind::Api).is_err());
        assert!(validate_endpoint("http://127.0.0.1:8088/#x", EndpointKind::Api).is_err());
        assert!(validate_endpoint("not a url", EndpointKind::Api).is_err());
        assert!(validate_endpoint("   ", EndpointKind::Api).is_err());
    }

    #[test]
    fn resolve_endpoints_validates_both_bases() {
        let ok = resolve_endpoints(
            Some("http://127.0.0.1:8088".to_string()),
            Some("https://pay.qidiai.ltd/".to_string()),
        )
        .expect("合法基址应通过");
        assert_eq!(ok.api_base, "http://127.0.0.1:8088");
        assert_eq!(ok.web_base, "https://pay.qidiai.ltd");

        let err = resolve_endpoints(
            Some("http://127.0.0.1:8088".to_string()),
            Some("http://pay.qidiai.ltd".to_string()),
        )
        .expect_err("明文公网网页地址必须拒绝");
        assert!(err.contains("QIDI_PAYMENT_WEB_URL"), "{err}");
    }

    // ------------------------------------------------------ 身份选择

    #[test]
    fn sandbox_identity_requires_loopback_and_token() {
        assert_eq!(
            identity_mode("http://127.0.0.1:8088", Some(" sandbox-token ")),
            IdentityMode::Sandbox
        );
        assert_eq!(
            identity_mode("http://localhost:8088", Some("t")),
            IdentityMode::Sandbox
        );
        // 没有 token → 生产身份(用 JWT)。
        assert_eq!(
            identity_mode("http://127.0.0.1:8088", None),
            IdentityMode::Production
        );
        // 空白 token 不算配置。
        assert_eq!(
            identity_mode("http://127.0.0.1:8088", Some("   ")),
            IdentityMode::Production
        );
        // 远端服务即使配了 sandbox token 也绝不能发出去。
        assert_eq!(
            identity_mode("https://pay.qidiai.ltd", Some("t")),
            IdentityMode::Production
        );
    }

    #[test]
    fn resolve_auth_switches_bearer_and_mock_user() {
        let creds = || StoredCredentials {
            user_id: "u_1".to_string(),
            access_token: "jwt-token".to_string(),
        };

        let sandbox = resolve_auth(
            IdentityMode::Sandbox,
            Some(creds()),
            Some("sandbox-tok".to_string()),
        )
        .expect("沙箱身份应成功");
        assert_eq!(sandbox.bearer, "sandbox-tok");
        assert_eq!(sandbox.mock_user.as_deref(), Some("u_1"));
        assert!(sandbox.sandbox);

        // 沙箱下即使误配 JWT 也不使用它。
        let prod = resolve_auth(
            IdentityMode::Production,
            Some(creds()),
            Some("sandbox-tok".to_string()),
        )
        .expect("生产身份应成功");
        assert_eq!(prod.bearer, "jwt-token");
        assert!(prod.mock_user.is_none());
        assert!(!prod.sandbox);

        // 生产身份没有登录凭据 → 明确提示登录。
        // (`ResolvedAuth` 刻意不实现 Debug,故用 `err()` 取值而非 `unwrap_err`。)
        let err = resolve_auth(IdentityMode::Production, None, None)
            .err()
            .unwrap_or_default();
        assert!(err.contains("未登录"), "{err}");
    }

    // ------------------------------------------------------ 响应解析

    #[test]
    fn wallet_parses_real_contract() {
        let body = json!({
            "user_id": "u_1001",
            "usage_credits": 1000,
            "project_credits": 2,
            "version": 3,
            "updated_at": "2026-12-07T10:00:05+08:00"
        });
        let wallet = parse_wallet(&body).expect("真实钱包响应应解析");
        assert_eq!(wallet.user_id, "u_1001");
        assert_eq!(wallet.usage_credits, 1000);
        assert_eq!(wallet.project_credits, 2);
        assert_eq!(wallet.version, 3);
        assert_eq!(wallet.updated_at, "2026-12-07T10:00:05+08:00");
        assert!(!wallet.sandbox, "解析层不臆造沙箱标记");
    }

    #[test]
    fn wallet_rejects_missing_or_negative_credits() {
        assert!(parse_wallet(&json!({"usage_credits": 1})).is_err());
        assert!(parse_wallet(&json!({"project_credits": 1})).is_err());
        assert!(parse_wallet(&json!({"usage_credits": -1, "project_credits": 0})).is_err());
        assert!(parse_wallet(&json!({"usage_credits": 0, "project_credits": -1})).is_err());
        assert!(parse_wallet(&json!({"usage_credits": "1", "project_credits": 0})).is_err());
    }

    #[test]
    fn checkout_response_never_contains_ticket() {
        let body = json!({
            "ticket": "secret-ticket-value",
            "expires_at": "2026-12-07T10:05:00+08:00",
            "expires_in": 300
        });
        let grant = parse_ticket(&body).expect("票据响应应解析");
        assert_eq!(grant.ticket, "secret-ticket-value");
        assert_eq!(grant.expires_in, 300);

        let info = CheckoutInfo {
            opened: true,
            expires_at: grant.expires_at.clone(),
        };
        let serialized = serde_json::to_string(&info).expect("CheckoutInfo 应可序列化");
        assert!(!serialized.contains("secret-ticket-value"));
        assert!(!serialized.contains("ticket"));
        assert!(serialized.contains("\"opened\":true"));
        assert!(serialized.contains("2026-12-07T10:05:00+08:00"));
    }

    #[test]
    fn ticket_parser_rejects_empty_ticket() {
        assert!(parse_ticket(&json!({"ticket": "   "})).is_err());
        assert!(parse_ticket(&json!({"expires_at": "x"})).is_err());
    }

    // ------------------------------------------------------ 登录 URL / 订单号

    #[test]
    fn login_url_puts_ticket_in_fragment_and_keeps_base_path() {
        // 票据只走 fragment,不进入 query(服务器与 access log 看不到)。
        assert_eq!(
            build_login_url("http://127.0.0.1:8787", "abc+/=").unwrap(),
            "http://127.0.0.1:8787/login#ticket=abc%2B%2F%3D"
        );
        assert_eq!(
            build_login_url("https://pay.qidiai.ltd/portal/", "t").unwrap(),
            "https://pay.qidiai.ltd/portal/login#ticket=t"
        );
        // 空票据与非 HTTPS 公网地址都不得生成跳转 URL。
        assert!(build_login_url("http://127.0.0.1:8787", "   ").is_err());
        assert!(build_login_url("http://pay.qidiai.ltd", "t").is_err());
    }

    #[test]
    fn order_id_validation_matches_web_contract() {
        assert!(validate_order_id("ord_9001").is_ok());
        assert!(validate_order_id("QW-2026_12").is_ok());
        assert!(validate_order_id("").is_err());
        assert!(validate_order_id("ord 9001").is_err());
        assert!(validate_order_id("ord/9001").is_err());
        assert!(validate_order_id(&"a".repeat(65)).is_err());
    }

    #[test]
    fn status_mapping_points_401_to_login() {
        assert!(map_status(401).contains("重新登录"));
        assert!(map_status(403).contains("重新登录"));
        assert!(map_status(404).contains("QIDI_PAYMENT_API_URL"));
        assert!(map_status(503).contains("暂时不可用"));
    }
}
