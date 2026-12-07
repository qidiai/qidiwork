//! 项目次数计费（payment-sandbox `/v1/project-credits/reserve|confirm|release`）。
//!
//! 计费模型与 `services/payment-sandbox` 对齐：一次「新建项目 / 完整重写」
//! 先 `reserve` 原子占用 1 次项目额度，成功 `confirm`（额度真正消耗），失败
//! `release`（退回额度）。普通修改 / 导出 / 体检**不扣次**。
//!
//! 纪律：
//! - access token / sandbox token 只在 Rust 侧使用，绝不打印、绝不下发前端；
//! - 模式由 `QIDI_PAYMENT_PROJECT_CREDITS_MODE` 控制：
//!   `off`（关闭）/ `record`（默认，只记录不阻断）/ `enforce`（硬门禁）；
//! - 身份选择复用 [`crate::auth::read_credentials`]：API 基址是本机回环且
//!   `QIDI_PAYMENT_SANDBOX_TOKEN` 非空 → 沙箱身份（Bearer sandbox token +
//!   `X-Mock-User`），否则使用 auth.json 里的 QIDI JWT；
//! - 编排逻辑 [`run_new_flow`] 通过 [`CreditTransport`] 注入，便于纯函数测试，
//!   不接真实网络。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use url::Url;

use crate::auth::{StoredCredentials, read_credentials};

/// 计费模式环境变量。
pub const MODE_ENV: &str = "QIDI_PAYMENT_PROJECT_CREDITS_MODE";
/// 支付服务基址环境变量（与 [`crate::recharge`] 一致）。
pub const API_URL_ENV: &str = "QIDI_PAYMENT_API_URL";
/// 本地沙箱 token 环境变量（与 [`crate::recharge`] 一致）。
pub const SANDBOX_TOKEN_ENV: &str = "QIDI_PAYMENT_SANDBOX_TOKEN";

const DEFAULT_PAYMENT_API_URL: &str = "http://127.0.0.1:8088";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// payment-sandbox `ReserveRequest.request_key` 的长度约束。
const REQUEST_KEY_MIN: usize = 8;
const REQUEST_KEY_MAX: usize = 128;

// ------------------------------------------------------------- 计费模式 --

/// 项目次数计费模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreditMode {
    /// 完全关闭：不 reserve / confirm / release。
    Off,
    /// 只记录：计数失败只 WARN，不阻断用户操作（默认）。
    Record,
    /// 硬门禁：reserve / confirm 失败即阻断。
    Enforce,
}

impl CreditMode {
    /// 解析 env 值（大小写/空白不敏感）。未知值回退 `record`，保证默认安全。
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("off") | Some("false") | Some("0") | Some("disable") | Some("disabled") => {
                Self::Off
            }
            Some("enforce") | Some("strict") | Some("required") => Self::Enforce,
            _ => Self::Record,
        }
    }

    /// 读取当前进程配置。
    pub fn from_env() -> Self {
        Self::parse(std::env::var(MODE_ENV).ok().as_deref())
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Record => "record",
            Self::Enforce => "enforce",
        }
    }
}

// ------------------------------------------------------- 请求键规范化 --

/// 规范化「新建项目」的幂等键：`<规范化项目路径>:new`。
///
/// - 优先 `dunce::canonicalize`（目标已存在时消除符号链接/大小写差异），
///   否则用 `std::path::absolute` 的绝对路径；
/// - Windows 下整体转小写（路径大小写不敏感），避免同一目录两种写法重复扣次；
/// - 结果必须落在 payment-sandbox `request_key` 的 8..=128 字节内，超长时
///   退化为 `new:<sha256 前 60 位>`（仍保持确定性）。
pub fn normalize_request_key(dir: &Path) -> String {
    let abs = dunce::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .unwrap_or_else(|_| dir.to_path_buf());
    let mut text = abs.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        text = text.to_ascii_lowercase();
    }
    let raw = format!("{text}:new");
    let chars = raw.chars().count();
    if (REQUEST_KEY_MIN..=REQUEST_KEY_MAX).contains(&chars) {
        return raw;
    }
    format!("new:{}", short_hash(&raw))
}

/// 稳定短哈希（sha256 十六进制前 60 位）。
fn short_hash(raw: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(raw.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex.truncate(60);
    hex
}

/// 为既有 `request_key` 派生一次新的 attempt key：`<base>:a<attempt>`。
///
/// payment-sandbox 对同一 `request_key` 的 reservation 是**终态幂等**：
/// 一旦 `release`，再次 `reserve` 只会返回同一条 `released` 记录，不会重新
/// 扣次。因此重试必须换一个新的 `request_key`；这里保留可读的原始 key 前缀，
/// 超长时退化为 `new:<sha256>`，始终落在 8..=128 字符内。
pub fn attempt_request_key(base: &str, attempt: u64) -> String {
    let candidate = format!("{base}:a{attempt}");
    if candidate.chars().count() <= REQUEST_KEY_MAX {
        candidate
    } else {
        format!("new:{}", short_hash(&candidate))
    }
}

/// 自动生成一次 attempt key（纳秒时间戳 + 进程号，避免并发重试碰撞）。
pub fn next_attempt_key(base: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    let nonce = nanos ^ (u64::from(std::process::id()) << 32);
    attempt_request_key(base, nonce)
}

/// 先按原 key `reserve`；若服务端返回既有的 **released** 终态（不会扣次），
/// 自动派生一次 attempt key 重新 `reserve`，确保「失败 → release → 修复后
/// 重试」能重新扣次并完成 confirm。
///
/// 返回 `(reservation, 实际使用的 request_key)`；`reserved` / `confirmed`
/// 等既有记录按幂等语义原样返回，不重复扣次。
pub fn reserve_recoverable(
    transport: &dyn CreditTransport,
    base_key: &str,
) -> Result<(Reservation, String), String> {
    let first = transport.reserve(base_key)?;
    if first.status != "released" {
        return Ok((first, base_key.to_string()));
    }
    let attempt = next_attempt_key(base_key);
    let second = transport.reserve(&attempt)?;
    Ok((second, attempt))
}

// ----------------------------------------------------------- 传输抽象 --

/// 一次 reservation 的最小投影（不包含任何凭据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub id: String,
    pub status: String,
}

/// 项目次数服务的最小传输接口；生产实现是 [`HttpCreditClient`]，
/// 测试注入内存 mock。
pub trait CreditTransport {
    fn reserve(&self, request_key: &str) -> Result<Reservation, String>;
    fn confirm(&self, reservation_id: &str) -> Result<(), String>;
    fn release(&self, reservation_id: &str) -> Result<(), String>;
}

// ------------------------------------------------------- 新建项目编排 --

/// [`run_new_flow`] 的输入。
pub struct NewCreditGate<'a> {
    pub mode: CreditMode,
    /// `None` 表示传输层不可用（未登录 / 地址非法 / 服务未配置）。
    pub transport: Option<&'a dyn CreditTransport>,
    /// 传输层不可用的原因（`record` 时作为 WARN，`enforce` 时作为阻断原因）。
    pub unavailable_reason: Option<String>,
    /// [`normalize_request_key`] 产出的幂等键。
    pub request_key: String,
}

/// 编排失败类别（调用方据此决定退出码/文案）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewFlowError {
    /// 项目骨架创建失败（reservation 已尽力 release）。
    Create(String),
    /// `enforce` 模式下 reserve 失败，未创建项目。
    ReserveBlocked(String),
    /// 项目已创建但 `enforce` 模式下 confirm 失败（额度仍处于 reserved）。
    ConfirmBlocked(String),
}

impl std::fmt::Display for NewFlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Create(e) => write!(f, "{e}"),
            Self::ReserveBlocked(e) => {
                write!(f, "项目次数门禁阻止创建（enforce）：{e}")
            }
            Self::ConfirmBlocked(e) => write!(
                f,
                "项目已创建，但确认扣次失败（enforce）：{e}；该次额度仍处于 reserved，请人工核对"
            ),
        }
    }
}

impl std::error::Error for NewFlowError {}

/// `run_new_flow` 的成功结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewFlowOutcome {
    /// 成功建立的 reservation（`off` / reserve 失败时为 `None`）。
    pub reservation_id: Option<String>,
    /// 实际完成 reserve 的 request key（自动 attempt 时与传入 base 不同）。
    pub request_key: Option<String>,
    /// `record` 模式下不阻断的告警（CLI 逐条打印 `WARN ...`）。
    pub warnings: Vec<String>,
}

/// reserve 失败时的统一处理：record 降级为告警并继续创建，enforce 阻断。
fn on_reserve_error<F>(
    mode: CreditMode,
    err: String,
    mut outcome: NewFlowOutcome,
    create: F,
) -> Result<NewFlowOutcome, NewFlowError>
where
    F: FnOnce() -> Result<(), String>,
{
    if mode == CreditMode::Record {
        outcome
            .warnings
            .push(format!("项目次数预留失败（record 模式继续）：{err}"));
        return create().map(|()| outcome).map_err(NewFlowError::Create);
    }
    Err(NewFlowError::ReserveBlocked(err))
}

/// 执行「reserve → 创建骨架 → confirm / release」的完整编排。
///
/// - `off`：只创建，不碰计费服务；
/// - `record`：任何计费失败都进 `warnings`，创建照常进行；
/// - `enforce`：reserve 失败阻止创建；创建成功但 confirm 失败向外报错。
///
/// reserve 遇到既有的 `released` 终态时自动换 attempt key 重新 reserve
/// （见 [`reserve_recoverable`]），保证失败修复后重试会重新扣次。
///
/// `create` 由调用方注入真实骨架创建（CLI 里是 `project::create_skeleton`），
/// 测试里注入内存闭包以断言调用顺序。
pub fn run_new_flow<F>(gate: NewCreditGate<'_>, create: F) -> Result<NewFlowOutcome, NewFlowError>
where
    F: FnOnce() -> Result<(), String>,
{
    let mut outcome = NewFlowOutcome::default();

    if gate.mode == CreditMode::Off {
        return create().map(|()| outcome).map_err(NewFlowError::Create);
    }

    let Some(transport) = gate.transport else {
        let reason = gate
            .unavailable_reason
            .unwrap_or_else(|| "项目次数服务不可用".to_string());
        match gate.mode {
            CreditMode::Record => {
                outcome
                    .warnings
                    .push(format!("项目次数未记录（record 模式继续）：{reason}"));
                return create().map(|()| outcome).map_err(NewFlowError::Create);
            }
            CreditMode::Enforce => return Err(NewFlowError::ReserveBlocked(reason)),
            CreditMode::Off => unreachable!("off 已在上方返回"),
        }
    };

    let (reservation, effective_key) = match reserve_recoverable(transport, &gate.request_key) {
        Ok(value) => value,
        Err(e) => return on_reserve_error(gate.mode, e, outcome, create),
    };
    outcome.request_key = Some(effective_key);

    match create() {
        Ok(()) => {
            outcome.reservation_id = Some(reservation.id.clone());
            if let Err(e) = transport.confirm(&reservation.id) {
                if gate.mode == CreditMode::Enforce {
                    return Err(NewFlowError::ConfirmBlocked(e));
                }
                outcome
                    .warnings
                    .push(format!("项目次数确认失败（record 模式继续）：{e}"));
            }
            Ok(outcome)
        }
        Err(e) => {
            if let Err(release_err) = transport.release(&reservation.id) {
                if gate.mode == CreditMode::Enforce {
                    return Err(NewFlowError::Create(format!(
                        "{e}；且退回项目次数失败：{release_err}"
                    )));
                }
                outcome.warnings.push(format!(
                    "项目次数退回失败（record 模式继续）：{release_err}"
                ));
            }
            Err(NewFlowError::Create(e))
        }
    }
}

// ------------------------------------------------------- HTTP 实现 --

/// 实际发请求的身份。刻意不派生 `Debug`：bearer token 不能进日志。
struct ResolvedIdentity {
    bearer: String,
    /// 仅沙箱模式传给 `X-Mock-User`；生产为 None。
    mock_user: Option<String>,
}

/// payment-sandbox 项目次数客户端（同步门面，内部持有单线程 tokio runtime）。
///
/// 注意：本类型用 `Runtime::block_on` 发请求，**不得在已有 async 运行时线程
/// 内直接调用**（会 panic）；GUI 侧若复用请放进 `spawn_blocking`，CLI 主线程
/// 直接使用即可。
pub struct HttpCreditClient {
    api_base: String,
    bearer: String,
    mock_user: Option<String>,
    http: reqwest::Client,
    runtime: tokio::runtime::Runtime,
}

impl HttpCreditClient {
    /// 从进程环境 + `auth.json` 构造客户端。
    pub fn from_env() -> Result<Self, String> {
        let api_base = resolve_api_base(std::env::var(API_URL_ENV).ok().as_deref())?;
        let sandbox_token = std::env::var(SANDBOX_TOKEN_ENV).ok();
        let credentials = home_dir_from_env().and_then(|home| read_credentials(&home));
        let identity = resolve_identity(&api_base, sandbox_token, credentials)?;
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("无法初始化网络客户端：{e}"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("无法初始化异步运行时：{e}"))?;
        Ok(Self {
            api_base,
            bearer: identity.bearer,
            mock_user: identity.mock_user,
            http,
            runtime,
        })
    }

    /// 当前生效的服务基址（不含任何凭据），供调用方做本地缓存命名。
    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    fn post(&self, path: &str, body: Option<Value>, action: &str) -> Result<Value, String> {
        let url = format!("{}{}", self.api_base, path);
        self.runtime.block_on(async {
            let mut request = self.http.post(&url).bearer_auth(&self.bearer);
            if let Some(user) = &self.mock_user {
                request = request.header("X-Mock-User", user);
            }
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = request
                .send()
                .await
                .map_err(|e| map_request_error(&e, action))?;
            if !response.status().is_success() {
                return Err(map_status(response.status().as_u16()));
            }
            response
                .json::<Value>()
                .await
                .map_err(|e| format!("解析{action}响应失败：{e}"))
        })
    }
}

impl CreditTransport for HttpCreditClient {
    fn reserve(&self, request_key: &str) -> Result<Reservation, String> {
        let body = serde_json::json!({ "request_key": request_key });
        let value = self.post("/v1/project-credits/reserve", Some(body), "项目次数预留")?;
        parse_reservation(&value, true)
    }

    fn confirm(&self, reservation_id: &str) -> Result<(), String> {
        let id = validate_reservation_id(reservation_id)?;
        let value = self.post(
            &format!("/v1/project-credits/{id}/confirm"),
            None,
            "项目次数确认",
        )?;
        parse_reservation(&value, false).map(|_| ())
    }

    fn release(&self, reservation_id: &str) -> Result<(), String> {
        let id = validate_reservation_id(reservation_id)?;
        let value = self.post(
            &format!("/v1/project-credits/{id}/release"),
            None,
            "项目次数退回",
        )?;
        parse_reservation(&value, false).map(|_| ())
    }
}

// ------------------------------------------------------- 服务地址/身份 --

/// 本机回环判定：`localhost` 或任意回环 IP（含 `::1`）。
fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// 真解析并校验支付服务基址（规则与 [`crate::recharge`] 一致）。
fn resolve_api_base(raw: Option<&str>) -> Result<String, String> {
    let value = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_PAYMENT_API_URL);
    let parsed = Url::parse(value).map_err(|e| {
        format!("{API_URL_ENV} 无效（{e}）：必须是完整 URL，如 {DEFAULT_PAYMENT_API_URL}")
    })?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "{API_URL_ENV} 只支持 http/https（当前为 {other}），拒绝未知协议"
            ));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{API_URL_ENV} 不得包含内嵌凭据"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!("{API_URL_ENV} 只能是服务基址，不得带查询串或锚点"));
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("{API_URL_ENV} 缺少主机名：{value}"))?;
    if parsed.scheme() == "http" && !is_loopback_host(host) {
        return Err(format!(
            "{API_URL_ENV} 在非本机地址必须使用 https://（当前为 {value}）"
        ));
    }
    Ok(value.trim_end_matches('/').to_string())
}

fn endpoint_is_loopback(base: &str) -> bool {
    Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .is_some_and(|h| is_loopback_host(&h))
}

/// 身份选择：只有「回环基址 + 非空 sandbox token」才走沙箱。
fn resolve_identity(
    api_base: &str,
    sandbox_token: Option<String>,
    credentials: Option<StoredCredentials>,
) -> Result<ResolvedIdentity, String> {
    let token = sandbox_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if endpoint_is_loopback(api_base) {
        if let Some(token) = token {
            return Ok(ResolvedIdentity {
                bearer: token,
                mock_user: credentials.map(|c| c.user_id).filter(|u| !u.is_empty()),
            });
        }
    }
    // 生产（或回环但未配 sandbox token）：必须登录 QIDI 账号。
    let creds = credentials
        .ok_or_else(|| "未登录：请先在设置中登录 QIDI 账号，再使用项目次数计费".to_string())?;
    Ok(ResolvedIdentity {
        bearer: creds.access_token,
        mock_user: None,
    })
}

fn home_dir_from_env() -> Option<PathBuf> {
    for key in ["USERPROFILE", "HOME"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(PathBuf::from(value));
            }
        }
    }
    match (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        (Ok(drive), Ok(path)) if !drive.trim().is_empty() && !path.trim().is_empty() => {
            Some(PathBuf::from(format!("{}{}", drive.trim(), path.trim())))
        }
        _ => None,
    }
}

// ------------------------------------------------------------- 响应解析 --

fn validate_reservation_id(raw: &str) -> Result<&str, String> {
    let id = raw.trim();
    let valid = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if valid {
        Ok(id)
    } else {
        Err("reservation id 格式无效".to_string())
    }
}

/// `wrapped`：reserve 返回 `{reservation:{...}, created, wallet}`；
/// confirm/release 直接返回 `{id, user_id, request_key, status, ...}`。
fn parse_reservation(body: &Value, wrapped: bool) -> Result<Reservation, String> {
    let node = if wrapped {
        body.get("reservation")
            .ok_or_else(|| "项目次数响应缺少 reservation".to_string())?
    } else {
        body
    };
    let id = node
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "项目次数响应缺少 reservation id".to_string())?;
    let status = node
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(Reservation {
        id: id.to_string(),
        status: status.to_string(),
    })
}

/// HTTP 状态 → 可行动中文文案。
fn map_status(status: u16) -> String {
    match status {
        401 | 403 => "登录状态失效或计费服务拒绝身份：请重新登录 QIDI 账号".to_string(),
        404 => format!("计费服务未提供该接口：请检查 {API_URL_ENV} 是否指向 payment-sandbox"),
        409 => "项目次数不足或状态冲突：请充值后重试".to_string(),
        429 => "计费服务请求过于频繁：请稍后重试".to_string(),
        500..=599 => "计费服务暂时不可用：请稍后重试".to_string(),
        other => format!("计费服务返回 {other}"),
    }
}

fn map_request_error(err: &reqwest::Error, action: &str) -> String {
    if err.is_timeout() {
        format!("{action}超时：请确认计费服务已启动并监听正确地址")
    } else if err.is_connect() {
        format!("无法连接{action}：请确认计费服务地址与端口")
    } else {
        format!("{action}失败：{err}")
    }
}

// ------------------------------------------------------- reservation 缓存 --

/// reserve 成功后把 `request_key → reservation id` 写进本机临时目录，
/// 便于分多次调用的 `confirm` / `release` 复用同一 reservation。
/// 只缓存 id，不含任何凭据。失败不阻断主流程。
pub fn remember_reservation(
    api_base: &str,
    request_key: &str,
    reservation_id: &str,
) -> Result<(), String> {
    let path = reservation_cache_path(api_base, request_key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建项目次数缓存目录失败：{e}"))?;
    }
    std::fs::write(&path, reservation_id.as_bytes())
        .map_err(|e| format!("写入项目次数缓存失败：{e}"))
}

/// 读取 reserve 缓存的 reservation id（不存在 → `None`）。
pub fn recall_reservation(api_base: &str, request_key: &str) -> Option<String> {
    let raw = std::fs::read_to_string(reservation_cache_path(api_base, request_key)).ok()?;
    let id = raw.trim().to_string();
    if id.is_empty() { None } else { Some(id) }
}

fn reservation_cache_path(api_base: &str, request_key: &str) -> PathBuf {
    let name = short_hash(&format!("{api_base}|{request_key}"));
    std::env::temp_dir()
        .join("qidiwork-project-credits")
        .join(format!("{name}.id"))
}

// --------------------------------------------------------------- 测试 --

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct MockTransport {
        calls: RefCell<Vec<String>>,
        reserve: Result<Reservation, String>,
        confirm: Result<(), String>,
        release: Result<(), String>,
    }

    impl MockTransport {
        fn ok() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                reserve: Ok(Reservation {
                    id: "rsv_1".to_string(),
                    status: "reserved".to_string(),
                }),
                confirm: Ok(()),
                release: Ok(()),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl CreditTransport for MockTransport {
        fn reserve(&self, request_key: &str) -> Result<Reservation, String> {
            self.calls
                .borrow_mut()
                .push(format!("reserve:{request_key}"));
            self.reserve.clone()
        }
        fn confirm(&self, reservation_id: &str) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push(format!("confirm:{reservation_id}"));
            self.confirm.clone()
        }
        fn release(&self, reservation_id: &str) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push(format!("release:{reservation_id}"));
            self.release.clone()
        }
    }

    fn gate<'a>(mode: CreditMode, transport: Option<&'a MockTransport>) -> NewCreditGate<'a> {
        NewCreditGate {
            mode,
            transport: transport.map(|t| t as &dyn CreditTransport),
            unavailable_reason: None,
            request_key: "key-0001".to_string(),
        }
    }

    /// 按脚本逐次返回 reserve 结果，用于模拟 released → attempt 重试。
    struct ScriptedTransport {
        calls: RefCell<Vec<String>>,
        reserve_script: RefCell<VecDeque<Result<Reservation, String>>>,
        confirm: Result<(), String>,
        release: Result<(), String>,
    }

    impl ScriptedTransport {
        fn new(reserve_script: Vec<Result<Reservation, String>>) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                reserve_script: RefCell::new(reserve_script.into()),
                confirm: Ok(()),
                release: Ok(()),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl CreditTransport for ScriptedTransport {
        fn reserve(&self, request_key: &str) -> Result<Reservation, String> {
            self.calls
                .borrow_mut()
                .push(format!("reserve:{request_key}"));
            self.reserve_script
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err("reserve script exhausted".to_string()))
        }
        fn confirm(&self, reservation_id: &str) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push(format!("confirm:{reservation_id}"));
            self.confirm.clone()
        }
        fn release(&self, reservation_id: &str) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push(format!("release:{reservation_id}"));
            self.release.clone()
        }
    }

    fn reserved(id: &str) -> Reservation {
        Reservation {
            id: id.to_string(),
            status: "reserved".to_string(),
        }
    }

    fn released(id: &str) -> Reservation {
        Reservation {
            id: id.to_string(),
            status: "released".to_string(),
        }
    }

    /// released 终态会挡住同一 request_key 的再次扣次；新 attempt 必须重新
    /// reserve → confirm，且只 confirm 新 reservation（只扣一次）。
    #[test]
    fn released_reservation_retries_with_attempt_key_and_charges_once() {
        let transport =
            ScriptedTransport::new(vec![Ok(released("rsv_old")), Ok(reserved("rsv_new"))]);
        let result = run_new_flow(
            NewCreditGate {
                mode: CreditMode::Enforce,
                transport: Some(&transport),
                unavailable_reason: None,
                request_key: "proj-key".to_string(),
            },
            || Ok(()),
        )
        .unwrap();
        let calls = transport.calls();
        assert_eq!(calls.len(), 3, "reserve(base) → reserve(attempt) → confirm");
        assert_eq!(calls[0], "reserve:proj-key");
        assert!(
            calls[1].starts_with("reserve:proj-key:a"),
            "第二次 reserve 必须使用 attempt key: {}",
            calls[1]
        );
        assert_eq!(calls[2], "confirm:rsv_new", "只确认新 reservation");
        assert_eq!(result.reservation_id.as_deref(), Some("rsv_new"));
        assert!(
            result
                .request_key
                .as_deref()
                .is_some_and(|k| k.starts_with("proj-key:a")),
            "结果应回报实际使用的 attempt key: {:?}",
            result.request_key
        );
    }

    /// attempt key 也必须满足 payment-sandbox 的长度上限。
    #[test]
    fn attempt_request_key_is_bounded() {
        let long = "x".repeat(126);
        let key = attempt_request_key(&long, 42);
        assert!((REQUEST_KEY_MIN..=REQUEST_KEY_MAX).contains(&key.chars().count()));
        assert!(key.starts_with("new:"), "{key}");
    }

    #[test]
    fn mode_parse_defaults_to_record() {
        assert_eq!(CreditMode::parse(None), CreditMode::Record);
        assert_eq!(CreditMode::parse(Some("")), CreditMode::Record);
        assert_eq!(CreditMode::parse(Some("RECORD")), CreditMode::Record);
        assert_eq!(CreditMode::parse(Some("enforce")), CreditMode::Enforce);
        assert_eq!(CreditMode::parse(Some(" off ")), CreditMode::Off);
        assert_eq!(CreditMode::parse(Some("0")), CreditMode::Off);
        assert_eq!(CreditMode::parse(Some("unknown")), CreditMode::Record);
    }

    #[test]
    fn normalize_request_key_is_deterministic_and_bounded() {
        let dir = Path::new("relative/project");
        let a = normalize_request_key(dir);
        let b = normalize_request_key(dir);
        assert_eq!(a, b, "同一路径必须产生同一幂等键");
        assert!(a.ends_with(":new"), "{a}");
        assert!(
            (REQUEST_KEY_MIN..=REQUEST_KEY_MAX).contains(&a.chars().count()),
            "{a}"
        );
    }

    #[test]
    fn normalize_request_key_hashes_overlong_paths() {
        let long = "a".repeat(200);
        let key = normalize_request_key(Path::new(&long));
        assert!(key.starts_with("new:"), "{key}");
        assert!((REQUEST_KEY_MIN..=REQUEST_KEY_MAX).contains(&key.chars().count()));
    }

    #[test]
    fn enforce_orders_reserve_then_confirm() {
        let mock = MockTransport::ok();
        let outcome = run_new_flow(gate(CreditMode::Enforce, Some(&mock)), || Ok(())).unwrap();
        assert_eq!(
            mock.calls(),
            vec!["reserve:key-0001", "confirm:rsv_1"],
            "enforce 必须先 reserve 再 confirm"
        );
        assert_eq!(outcome.reservation_id.as_deref(), Some("rsv_1"));
        assert!(outcome.warnings.is_empty());
    }

    #[test]
    fn enforce_reserve_failure_blocks_creation() {
        let mock = MockTransport {
            reserve: Err("no credits".to_string()),
            ..MockTransport::ok()
        };
        let created = RefCell::new(false);
        let err = run_new_flow(gate(CreditMode::Enforce, Some(&mock)), || {
            *created.borrow_mut() = true;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, NewFlowError::ReserveBlocked(_)));
        assert!(!*created.borrow(), "enforce reserve 失败不得创建项目");
        assert_eq!(mock.calls(), vec!["reserve:key-0001"]);
    }

    #[test]
    fn record_reserve_failure_warns_and_creates() {
        let mock = MockTransport {
            reserve: Err("no credits".to_string()),
            ..MockTransport::ok()
        };
        let outcome = run_new_flow(gate(CreditMode::Record, Some(&mock)), || Ok(())).unwrap();
        assert_eq!(mock.calls(), vec!["reserve:key-0001"]);
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].contains("no credits"));
        assert!(outcome.reservation_id.is_none());
    }

    #[test]
    fn record_create_failure_releases_reservation() {
        let mock = MockTransport::ok();
        let err = run_new_flow(gate(CreditMode::Record, Some(&mock)), || {
            Err("disk full".to_string())
        })
        .unwrap_err();
        assert_eq!(err, NewFlowError::Create("disk full".to_string()));
        assert_eq!(
            mock.calls(),
            vec!["reserve:key-0001", "release:rsv_1"],
            "创建失败必须退回次数"
        );
    }

    #[test]
    fn record_confirm_failure_only_warns() {
        let mock = MockTransport {
            confirm: Err("timeout".to_string()),
            ..MockTransport::ok()
        };
        let outcome = run_new_flow(gate(CreditMode::Record, Some(&mock)), || Ok(())).unwrap();
        assert_eq!(mock.calls(), vec!["reserve:key-0001", "confirm:rsv_1"]);
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].contains("timeout"));
    }

    #[test]
    fn enforce_confirm_failure_surfaces_error() {
        let mock = MockTransport {
            confirm: Err("timeout".to_string()),
            ..MockTransport::ok()
        };
        let err = run_new_flow(gate(CreditMode::Enforce, Some(&mock)), || Ok(())).unwrap_err();
        assert!(matches!(err, NewFlowError::ConfirmBlocked(_)));
    }

    #[test]
    fn off_mode_never_touches_transport() {
        let mock = MockTransport::ok();
        let outcome = run_new_flow(gate(CreditMode::Off, Some(&mock)), || Ok(())).unwrap();
        assert!(mock.calls().is_empty(), "off 模式不得发起任何计费请求");
        assert!(outcome.reservation_id.is_none());
    }

    #[test]
    fn record_without_transport_warns_and_creates() {
        let mut g = gate(CreditMode::Record, None);
        g.unavailable_reason = Some("服务未启动".to_string());
        let outcome = run_new_flow(g, || Ok(())).unwrap();
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].contains("服务未启动"));
    }

    #[test]
    fn enforce_without_transport_blocks() {
        let mut g = gate(CreditMode::Enforce, None);
        g.unavailable_reason = Some("服务未启动".to_string());
        let err = run_new_flow(g, || Ok(())).unwrap_err();
        assert!(matches!(err, NewFlowError::ReserveBlocked(_)));
    }

    // -------------------------------------------------- 地址/身份/响应

    #[test]
    fn api_base_requires_loopback_or_https() {
        assert_eq!(resolve_api_base(None).unwrap(), DEFAULT_PAYMENT_API_URL);
        assert_eq!(
            resolve_api_base(Some(" http://127.0.0.1:9000/ ")).unwrap(),
            "http://127.0.0.1:9000"
        );
        assert!(resolve_api_base(Some("https://pay.qidiai.ltd")).is_ok());
        assert!(resolve_api_base(Some("http://pay.qidiai.ltd")).is_err());
        assert!(resolve_api_base(Some("http://user:pass@127.0.0.1")).is_err());
        assert!(resolve_api_base(Some("http://127.0.0.1:8088/?a=1")).is_err());
        assert!(resolve_api_base(Some("ftp://127.0.0.1")).is_err());
    }

    #[test]
    fn identity_prefers_sandbox_only_on_loopback() {
        let creds = || StoredCredentials {
            user_id: "u_1".to_string(),
            access_token: "jwt".to_string(),
        };
        let sandbox = resolve_identity(
            "http://127.0.0.1:8088",
            Some("sandbox-tok".to_string()),
            Some(creds()),
        )
        .unwrap();
        assert_eq!(sandbox.bearer, "sandbox-tok");
        assert_eq!(sandbox.mock_user.as_deref(), Some("u_1"));

        // 远端地址即使误配 sandbox token 也必须用 JWT。
        let prod = resolve_identity(
            "https://pay.qidiai.ltd",
            Some("sandbox-tok".to_string()),
            Some(creds()),
        )
        .unwrap();
        assert_eq!(prod.bearer, "jwt");
        assert!(prod.mock_user.is_none());
    }

    #[test]
    fn reservation_parsing_handles_both_shapes() {
        let wrapped = serde_json::json!({
            "reservation": {"id": "rsv_9", "status": "reserved"},
            "created": true
        });
        assert_eq!(
            parse_reservation(&wrapped, true).unwrap(),
            Reservation {
                id: "rsv_9".to_string(),
                status: "reserved".to_string()
            }
        );
        let direct = serde_json::json!({"id": "rsv_9", "status": "confirmed"});
        assert_eq!(
            parse_reservation(&direct, false).unwrap().status,
            "confirmed"
        );
        assert!(parse_reservation(&serde_json::json!({}), true).is_err());
    }

    #[test]
    fn reservation_id_validation_rejects_path_injection() {
        assert!(validate_reservation_id("rsv_1").is_ok());
        assert!(validate_reservation_id("").is_err());
        assert!(validate_reservation_id("rsv/../x").is_err());
        assert!(validate_reservation_id("rsv 1").is_err());
    }

    #[test]
    fn status_mapping_mentions_login_and_credits() {
        assert!(map_status(401).contains("重新登录"));
        assert!(map_status(409).contains("次数不足"));
        assert!(map_status(503).contains("暂时不可用"));
    }
}
