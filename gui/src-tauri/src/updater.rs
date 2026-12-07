//! GUI 新版本提示(R1 的 GUI 侧)+ 安装包下载与完整性校验(U 片)。
//!
//! 两部分:
//!
//! 1. **版本检查**:拉取自托管版本清单
//!    `https://qidiwork.qidiai.ltd/releases/latest.json`,与自身
//!    `CARGO_PKG_VERSION` 比较;仅当远端 gui 版本**严格大于**自身时返回版本与
//!    下载地址,否则返回 None。
//!
//! 2. **下载 + 校验**(施工规格 2026-11-17 §U):流式下载安装包到
//!    `%TEMP%\qidiwork-update\`,边写边算 sha256,并与清单里的 `sig`
//!    (Ed25519,签名对象 = sha256 的 32 字节**原始摘要**)核对。
//!
//! 纪律:更新提示是尽力而为的锦上添花,**任何**网络/解析/比较失败都静默返回
//! None,绝不打扰用户、绝不阻塞启动。下载失败则**删除临时文件**并 Err——
//! 宁可让用户重来,也不留半截安装包。
//!
//! 降级语义(§U.2):编译期 `QIDIWORK_UPDATER_PUBKEY` 为空 → 跳过验签,
//! `verified=false`(当前发布链尚未配密钥,属过渡态);非空 → 签名缺失或不匹配
//! 即**硬失败**,不留文件。

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// 自托管版本清单(nginx 已配 no-cache + CORS *)。
const LATEST_JSON_URL: &str = "https://qidiwork.qidiai.ltd/releases/latest.json";

/// 下载落地目录(位于系统临时目录下,与 `%TEMP%` 一致)。
const UPDATE_DIR_NAME: &str = "qidiwork-update";

/// 安装包大小上限:512 MiB。超限即中止并删除,防磁盘打满。
const MAX_UPDATE_BYTES: u64 = 512 * 1024 * 1024;

/// 连接超时 / 整体超时(整包 600 s,慢网也不至于挂死 IPC)。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(600);

/// 编译期公钥(base64 的 32 字节 Ed25519 公钥)。未配置 → None。
const UPDATER_PUBKEY: Option<&str> = option_env!("QIDIWORK_UPDATER_PUBKEY");

/// 下载成功的安装包描述(前端据此显示"已验证/未验证")。
#[derive(Debug, Clone, Serialize)]
pub struct DownloadedUpdate {
    /// 落地绝对路径(`%TEMP%\qidiwork-update\<文件名>`)。
    pub path: String,
    /// 实际字节数。
    pub bytes: u64,
    /// 实际落盘内容的 sha256(小写十六进制)。
    pub sha256: String,
    /// 是否通过 Ed25519 验签(无公钥或无清单 sha256 时为 false)。
    pub verified: bool,
}

/// 运行安装包所需的可信记录(fail-closed 链)。
///
/// 下载成功后由 [`UpdateRegistry`] 保存;`run_downloaded_update` 启动安装程序
/// 前必须命中本记录,且 `verified=true`、重哈希与记录一致,否则一律拒绝。
#[derive(Debug, Clone)]
pub struct VerifiedUpdate {
    /// 规范化后的落地路径字符串(`dunce::canonicalize` 后 `to_string_lossy`)。
    pub path: String,
    /// 落盘内容的 sha256(小写十六进制)。
    pub sha256: String,
    /// 实际字节数。
    pub bytes: u64,
    /// 是否通过 Ed25519 验签。
    pub verified: bool,
    /// 清单版本号。
    pub version: String,
}

/// 下载成功记录表(Tauri 管理,`Mutex<HashMap<String, VerifiedUpdate>>`)。
///
/// 键与值内路径都用 `dunce::canonicalize(path).to_string_lossy().into_owned()`。
/// 同一路径重复下载覆盖旧记录。
#[derive(Default)]
pub struct UpdateRegistry {
    inner: std::sync::Mutex<HashMap<String, VerifiedUpdate>>,
}

impl UpdateRegistry {
    /// 规范化路径(供键读写两侧使用)。
    pub fn canonical_key(path: &str) -> Result<String, String> {
        dunce::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| format!("路径规范化失败 {path}: {e}"))
    }

    /// 下载成功后写入(覆盖旧记录)。
    pub fn record(&self, path: &str, update: VerifiedUpdate) -> Result<(), String> {
        let key = Self::canonical_key(path)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "更新记录锁中毒".to_string())?;
        guard.insert(key, update);
        Ok(())
    }

    /// 取指定路径的记录副本(锁内只 clone,不跨锁持有)。
    pub fn get(&self, path: &str) -> Result<Option<VerifiedUpdate>, String> {
        let key = Self::canonical_key(path)?;
        let guard = self
            .inner
            .lock()
            .map_err(|_| "更新记录锁中毒".to_string())?;
        Ok(guard.get(&key).cloned())
    }
}

// ---------------------------------------------------------------- 版本比较

/// 把 `major.minor.patch` 解析为三元组。
///
/// 段数不足三段、任一段非纯数字(如 `0.1.2-beta`)、或段数多于三段
/// (如 `0.1.2.3`)一律视为解析失败 → None(宁可不提示,不误提示)。
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim();
    let mut it = s.split('.');
    let major = it.next()?.parse::<u64>().ok()?;
    let minor = it.next()?.parse::<u64>().ok()?;
    let patch = it.next()?.parse::<u64>().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// 检查 GUI 是否有新版本。
///
/// 有 → `Some({"version","url","sha256","sig"})`;无/失败 → None。
/// `sha256`/`sig` 缺失时为 null(清单可只给 url,此时下载后 `verified=false`)。
#[tauri::command]
pub async fn check_gui_update() -> Option<Value> {
    let client = no_redirect_client(Duration::from_secs(10)).ok()?;

    let resp = client.get(LATEST_JSON_URL).send().await.ok()?;
    // 禁用重定向后仍校验最终 URL:清单地址本身也可能被改写/解析出非白名单 host。
    if validate_update_url(resp.url().as_str()).is_err() {
        tracing::warn!(url = %resp.url(), "版本清单最终地址未通过发布面校验");
        return None;
    }
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;

    // 清单结构:{"gui":{"version":"0.1.1","url":"…","sha256":"…","sig":"…"},"kernel":{…}}
    let gui = body.get("gui")?;
    let latest_raw = gui.get("version")?.as_str()?;
    let raw_url = gui.get("url")?.as_str()?;
    // 清单可控 → 先做发布面校验,不合法就当"没有更新"(不把恶意 URL 交给前端)。
    let url = match validate_update_url(raw_url) {
        Ok(url) => url.to_string(),
        Err(e) => {
            tracing::warn!(error = %e, "更新清单 URL 未通过发布面校验,忽略本次更新");
            return None;
        }
    };

    let latest = parse_version(latest_raw)?;
    let current = parse_version(env!("CARGO_PKG_VERSION"))?;

    if latest > current {
        Some(json!({
            "version": latest_raw,
            "url": url,
            "sha256": gui.get("sha256").and_then(Value::as_str),
            "sig": gui.get("sig").and_then(Value::as_str),
        }))
    } else {
        None
    }
}

// ---------------------------------------------------------------- 校验原语

/// 小写十六进制编码。
fn hex_of(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// 解析 64 位十六进制 sha256(容忍大小写与首尾空白)。
fn parse_sha256_hex(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = s.as_bytes();
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)?;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Some(out)
}

/// 常量时间字节比较(不因首个不同字节的位置而提前返回)。
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 期望 sha256 是否等于实际 sha256(常量时间;任一非 64 位十六进制 → false)。
pub(crate) fn sha256_matches(expected_hex: &str, actual_hex: &str) -> bool {
    match (parse_sha256_hex(expected_hex), parse_sha256_hex(actual_hex)) {
        (Some(e), Some(a)) => ct_eq(&e, &a),
        _ => false,
    }
}

/// 编译期公钥(空白视为未配置)。
fn configured_pubkey() -> Option<&'static str> {
    UPDATER_PUBKEY.map(str::trim).filter(|s| !s.is_empty())
}

/// 用给定公钥验证 `digest`(32 字节 sha256 原始摘要)的 Ed25519 签名。
fn verify_ed25519(pubkey_b64: &str, digest: &[u8; 32], sig_b64: &str) -> Result<(), String> {
    let pk_raw = B64
        .decode(pubkey_b64.trim().as_bytes())
        .map_err(|e| format!("公钥 base64 解码失败: {e}"))?;
    let pk_arr: [u8; 32] = pk_raw
        .try_into()
        .map_err(|_| "公钥长度不是 32 字节".to_string())?;
    let vk = VerifyingKey::from_bytes(&pk_arr).map_err(|e| format!("公钥无效: {e}"))?;

    let sig_raw = B64
        .decode(sig_b64.trim().as_bytes())
        .map_err(|e| format!("签名 base64 解码失败: {e}"))?;
    let sig_arr: [u8; 64] = sig_raw
        .try_into()
        .map_err(|_| "签名长度不是 64 字节".to_string())?;
    let sig = Signature::from_bytes(&sig_arr);

    vk.verify_strict(digest, &sig)
        .map_err(|e| format!("Ed25519 验签不通过: {e}"))
}

/// 验签总闸:公钥为空 → Ok(false)(未验证,不报错);公钥非空但签名缺失/不匹配 → Err。
fn check_signature(
    pubkey_b64: Option<&str>,
    digest: &[u8; 32],
    sig_b64: Option<&str>,
) -> Result<bool, String> {
    let Some(pk) = pubkey_b64.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(false); // 过渡态:链上还没配公钥
    };
    let Some(sig) = sig_b64.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("清单缺少 sig,而本版本已配置更新公钥".to_string());
    };
    verify_ed25519(pk, digest, sig)?;
    Ok(true)
}

// ---------------------------------------------------------------- 文件名收敛

/// 从 URL / 原始文件名收敛出**安全**的落地名。
///
/// 规则(§U.3):取最后一个路径段,只保留 `[A-Za-z0-9._-]`,其余 ASCII 字符
/// 替换为 `_`、非 ASCII 一律丢弃;去掉前导 `.`(杜绝 `.`/`..`);无内容则退化为
/// `update-<version>.exe`;最终强制 `.exe` 后缀。
pub(crate) fn safe_filename(raw_or_url: &str, version: &str) -> String {
    // 先砍 query / fragment,再取最后一段(同时兼容 Windows 反斜杠)
    let no_query = raw_or_url.split(['?', '#']).next().unwrap_or(raw_or_url);
    let last = no_query.rsplit(['/', '\\']).next().unwrap_or(no_query);

    let mut kept = String::with_capacity(last.len());
    for c in last.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            kept.push(c);
        } else if c.is_ascii() {
            kept.push('_');
        }
    }
    let kept = kept.trim_start_matches('.');

    let base = if kept.is_empty() {
        fallback_name(version)
    } else {
        kept.to_string()
    };
    if base.to_ascii_lowercase().ends_with(".exe") {
        base
    } else {
        format!("{base}.exe")
    }
}

/// 无可用文件名时的退化名:`update-<version>.exe`(version 也做白名单过滤)。
fn fallback_name(version: &str) -> String {
    let v: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    let v = v.trim_matches('.');
    if v.is_empty() {
        "update.exe".to_string()
    } else {
        format!("update-{v}.exe")
    }
}

/// 下载落地目录:`%TEMP%\qidiwork-update`(与 `run_downloaded_update` 同一白名单)。
pub fn update_dir() -> PathBuf {
    std::env::temp_dir().join(UPDATE_DIR_NAME)
}

// ---------------------------------------------------------------- 校验收尾

/// 更新链唯一允许的发布主机(HTTPS)。清单里的 URL 只能指向这里;
/// 其余 host 一律拒绝,防止被篡改的清单把用户引到任意站点(体检 P0-5)。
const UPDATE_HOST_ALLOWLIST: [&str; 1] = ["qidiwork.qidiai.ltd"];

/// 固定的官方发布页(不接受前端传入的 URL)。
pub const RELEASE_PAGE_URL: &str = "https://qidiwork.qidiai.ltd/releases/latest";

/// 下载地址只允许 `https://`。
///
/// 明文的 `http://` 可被中间人整包替换(再配上清单被改的风险),安装包一律走 TLS;
/// 其它 scheme(`file:` / `ftp:`…)同样拒绝。大小写不敏感、容忍首尾空白。
fn require_https(url: &str) -> Result<(), String> {
    if url.trim().to_ascii_lowercase().starts_with("https://") {
        Ok(())
    } else {
        Err("更新地址必须是 https".to_string())
    }
}

/// 真解析更新清单里的下载地址并做发布面校验(体检 P0-5)。
///
/// `check_gui_update` 与 `download_update_versioned` 都调用它:清单被篡改时
/// 既不会把恶意 URL 送到前端,也不会真的去下载。规则:
/// - 必须是合法绝对 URL,且 scheme 恰为 `https`(不接受 `file:`/自定义协议/
///   大小写绕过/带 `@` 的伪主机);
/// - host 必须命中 [`UPDATE_HOST_ALLOWLIST`](精确匹配,忽略大小写);
/// - 不接受内嵌凭据,端口只能是默认 443。
pub fn validate_update_url(raw: &str) -> Result<url::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("更新地址为空".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("更新地址不是合法 URL: {e}"))?;
    if parsed.scheme() != "https" {
        return Err(format!("更新地址必须是 https: {trimmed}"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("更新地址不得包含内嵌凭据".to_string());
    }
    if parsed.port().is_some() && parsed.port() != Some(443) {
        return Err(format!("更新地址端口非法: {trimmed}"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("更新地址缺少主机名: {trimmed}"))?;
    if !UPDATE_HOST_ALLOWLIST
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return Err(format!("更新地址主机不在白名单内: {host}"));
    }
    Ok(parsed)
}

/// 是否可标记为「已验证」(纯函数,便于覆盖各失败分支)。
///
/// 清单未给 sha256(空串)→ 一律 false(**不报错**,过渡态);sha 不匹配 → false;
/// 摘要对得上时以验签结果为准。
fn resolve_verified(expected_sha: &str, actual_sha: &str, sig_ok: bool) -> bool {
    let expected = expected_sha.trim();
    if expected.is_empty() || !sha256_matches(expected, actual_sha) {
        return false;
    }
    sig_ok
}

/// 校验结果的收尾闸:Ok 原样返回;Err → **先删除已落盘的安装包**再上抛。
///
/// 校验失败的文件不可信(被篡改/半截),留在更新目录里会被用户手动双击运行
/// (§U 纪律:宁可让用户重来)。抽成函数以便测试真实删盘行为。
async fn settle_verification(
    target: &std::path::Path,
    verdict: Result<bool, String>,
) -> Result<bool, String> {
    match verdict {
        Ok(verified) => Ok(verified),
        Err(e) => {
            let _ = tokio::fs::remove_file(target).await;
            Err(e)
        }
    }
}

// ---------------------------------------------------------------- 下载

/// 禁重定向的 HTTP 客户端:初始 URL 通过 host allowlist 后,reqwest 默认跟随
/// 302 会绕过白名单(Location 可指向任意主机)。统一用 Policy::none,并在
/// 每次响应后校验最终 URL(体检 P1-5)。
fn no_redirect_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))
}

/// 下载专用客户端(连接超时 + 整体超时 + 禁重定向)。
fn download_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))
}

static PART_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 唯一 `.part` 路径:目标同目录、pid + 序号 + 纳秒时间戳。
/// 用 `create_new` 打开,旧崩溃残留的 part 不会被复用。
fn part_path(target: &std::path::Path) -> PathBuf {
    let seq = PART_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "update.exe".to_string());
    target.with_file_name(format!(".{name}.part.{}.{seq}.{nanos}", std::process::id()))
}

/// 下载安装包到 `%TEMP%\qidiwork-update\<文件名>`。
///
/// - 流式写盘(`Response::chunk()` 循环),不整包进内存;边写边算 sha256。
/// - 上限 512 MiB;超限 / sha256 不符 / 验签失败 → 删除临时文件并 Err。
/// - `sha256` 为空串:跳过摘要比对,但结果**必定** `verified=false`。
/// - 文件名取 URL 末段(白名单过滤);取不到时退化为 `update-<version>.exe`。
///   本包装器不带版本号,故退化名为 `update.exe`;命令层用
///   [`download_update_versioned`] 传入清单版本,退化名带版本号。
pub async fn download_update(
    url: &str,
    sha256: &str,
    sig: Option<&str>,
) -> Result<DownloadedUpdate, String> {
    download_update_versioned(url, sha256, sig, "").await
}

/// [`download_update`] 的带版本号版本(命令层传入清单 `version`,用于退化文件名)。
pub async fn download_update_versioned(
    url: &str,
    sha256: &str,
    sig: Option<&str>,
    version: &str,
) -> Result<DownloadedUpdate, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("下载地址为空".to_string());
    }
    // 双重校验:即使调用方(前端)拿到的是被篡改的清单值,这里也再解析一次
    // scheme/host(体检 P0-5)。下载器只接受白名单发布主机。
    require_https(url)?;
    let validated = validate_update_url(url)?;
    let url = validated.as_str();
    let expected = sha256.trim();
    if !expected.is_empty() && parse_sha256_hex(expected).is_none() {
        return Err("清单里的 sha256 不是 64 位十六进制".to_string());
    }

    let dir = update_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建更新目录失败 {}: {e}", dir.display()))?;
    let target = dir.join(safe_filename(url, version));
    // 下载前删除同名旧文件,避免把上次的半截包当成新包
    let _ = std::fs::remove_file(&target);

    let client = download_http_client()?;

    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("下载请求失败: {e}"))?;
    // 客户端禁重定向;这里仍校验最终 URL(防御代理/库行为变化)。
    validate_update_url(resp.url().as_str())
        .map_err(|e| format!("下载最终地址未通过发布面校验: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("下载失败:HTTP {}", resp.status()));
    }
    // 不用 let-chain:本项目 MSRV 1.85(Cargo.toml rust-version),链式 if 需 1.88+
    if let Some(len) = resp.content_length() {
        if len > MAX_UPDATE_BYTES {
            return Err(format!(
                "安装包 {len} 字节超过 {} MiB 上限",
                MAX_UPDATE_BYTES / (1024 * 1024)
            ));
        }
    }

    let mut hasher = Sha256::new();
    let mut total: u64 = 0;

    // 唯一 .part + create_new:并发/崩溃都不会复用旧半截包;校验通过后
    // 才原子 rename 成最终 .exe(体检 P1-6)。
    let part = part_path(&target);
    let written: Result<(), String> = async {
        let std_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
            .map_err(|e| format!("创建临时文件失败 {}: {e}", part.display()))?;
        let mut file = tokio::fs::File::from_std(std_file);
        loop {
            let chunk = resp.chunk().await.map_err(|e| format!("下载中断: {e}"))?;
            let Some(chunk) = chunk else { break };
            total += chunk.len() as u64;
            if total > MAX_UPDATE_BYTES {
                return Err(format!(
                    "安装包超过 {} MiB 上限,已中止",
                    MAX_UPDATE_BYTES / (1024 * 1024)
                ));
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("写盘失败: {e}"))?;
        }
        // sync_all 而非 flush:元数据与数据都落盘后 rename 才有意义。
        file.sync_all()
            .await
            .map_err(|e| format!("刷盘失败: {e}"))?;
        Ok(())
    }
    .await;

    if let Err(e) = written {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(e);
    }

    let finalized = hasher.finalize();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&finalized);
    let actual_hex = hex_of(&digest);

    if !expected.is_empty() && !sha256_matches(expected, &actual_hex) {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(format!("sha256 校验失败:期望 {expected},实际 {actual_hex}"));
    }

    let verified = settle_verification(
        &part,
        check_signature(configured_pubkey(), &digest, sig)
            .map(|sig_ok| resolve_verified(expected, &actual_hex, sig_ok)),
    )
    .await
    .map_err(|e| format!("签名校验失败:{e}"))?;

    // 哈希与验签都通过后才发布为最终文件名;rename 失败清理 part。
    if let Err(e) = tokio::fs::rename(&part, &target).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(format!("安装包落盘失败: {e}"));
    }

    Ok(DownloadedUpdate {
        path: target.to_string_lossy().into_owned(),
        bytes: total,
        sha256: actual_hex,
        verified,
    })
}

// ---------------------------------------------------------------- 运行安装包

/// 规范化后的更新目录(`dunce::canonicalize`),用于校验安装包直落其下。
fn canonical_update_dir() -> Result<PathBuf, String> {
    dunce::canonicalize(update_dir()).map_err(|e| format!("更新目录不可用: {e}"))
}

/// 安装包运行前校验(fail-closed),可单测。
///
/// 逐项校验(任一不满足返回明确错误,**不启动安装程序**):
///
/// 1. canonicalize 后必须**直接位于** `%TEMP%\qidiwork-update\` 下
///    (防符号链接/`..` 逃逸);
/// 2. 必须是 `.exe`;
/// 3. `record` 必须存在(未下载/未登记路径一律拒绝);
/// 4. `record.verified` 必须为 true;
/// 5. 运行前重新计算文件 sha256,与 `record.sha256` 常量时间比较。
///
/// 全部通过 → 返回规范化后的 `PathBuf`(调用方再交给 opener)。
pub fn prepare_update_run(path: &str, record: Option<VerifiedUpdate>) -> Result<PathBuf, String> {
    let dir = canonical_update_dir()?;
    let canon =
        dunce::canonicalize(path).map_err(|e| format!("安装包不存在或不可访问 {path}: {e}"))?;
    if canon.parent() != Some(dir.as_path()) {
        return Err(format!("只允许运行更新目录下的安装包: {}", canon.display()));
    }
    let is_exe = canon
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("exe"))
        .unwrap_or(false);
    if !is_exe {
        return Err("只允许运行 .exe 安装程序".to_string());
    }
    let record =
        record.ok_or_else(|| "未找到该安装包的下载记录,拒绝运行(须先经更新链下载)".to_string())?;
    if !record.verified {
        return Err("安装包未通过签名校验(verified=false),拒绝运行".to_string());
    }
    // 重哈希:运行前重新计算文件 sha256,与记录比对(下载后、启动前的文件替换由此暴露)。
    // 分块流式读取(默认 64 KiB),避免 512 MiB 级安装包整包进内存造成峰值。
    let mut file = std::fs::File::open(&canon)
        .map_err(|e| format!("读取安装包失败 {}: {e}", canon.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取安装包失败 {}: {e}", canon.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual_hex = hex_of(&hasher.finalize());
    if !sha256_matches(&record.sha256, &actual_hex) {
        return Err(format!(
            "安装包重哈希不一致:记录 {} vs 实际 {},拒绝运行",
            record.sha256, actual_hex
        ));
    }
    Ok(canon)
}

/// 运行已下载的安装程序(fail-closed 链)。
///
/// 只允许 `%TEMP%\qidiwork-update\` **直接位于**其下、扩展名 `.exe` 的真实文件,
/// 且必须命中 [`UpdateRegistry`] 中 `verified=true`、重哈希一致的可信记录;
/// 任一不满足返回明确错误,**不启动安装程序**。校验与启动在
/// `spawn_blocking` 中执行(避免阻塞 IPC 线程),锁外不持有 registry 锁。
///
/// 用 `dunce::canonicalize` 而非 `Path::canonicalize`(工程约定:避免 Windows
/// `\\?\` 前缀在系统外壳/日志里显示成怪路径)。
pub async fn run_downloaded_update(path: &str, registry: &UpdateRegistry) -> Result<(), String> {
    // 锁内只取 record 副本;校验、重哈希与 opener 都在 spawn_blocking 内执行。
    let record = registry.get(path)?;
    let owned_path = path.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        let canon = prepare_update_run(&owned_path, record)?;
        let s = canon
            .to_str()
            .ok_or_else(|| "安装包路径非 UTF-8".to_string())?;
        tauri_plugin_opener::open_path(s, None::<&str>)
            .map_err(|e| format!("启动安装程序失败: {e}"))
    })
    .await
    .map_err(|e| format!("运行安装包任务失败: {e}"))?
}

#[cfg(test)]
mod tests {
    // 测试模块内允许 unwrap/expect/panic(非测试代码仍全禁)
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        hex_of(&h.finalize())
    }

    // ---------------------------------------------------------- 版本比较

    #[test]
    fn version_parses_three_numeric_parts() {
        assert_eq!(parse_version("0.1.1"), Some((0, 1, 1)));
        assert_eq!(parse_version(" 1.20.300 "), Some((1, 20, 300)));
    }

    #[test]
    fn version_rejects_non_three_part() {
        assert_eq!(parse_version("0.1"), None); // 段数不足
        assert_eq!(parse_version("0.1.2-beta"), None); // 带后缀
        assert_eq!(parse_version("0.1.2.3"), None); // 段数过多
        assert_eq!(parse_version("a.b.c"), None); // 非数字
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn version_strictly_greater() {
        assert!((1, 0, 0) > (0, 9, 9));
        assert!((0, 1, 2) > (0, 1, 1));
        assert!(!((0, 1, 1) > (0, 1, 1)));
    }

    // ---------------------------------------------------------- 地址协议

    #[test]
    fn http_url_rejected() {
        // 明文 http 一律拒绝(可被中间人整包替换)
        assert_eq!(
            require_https("http://qidiwork.qidiai.ltd/releases/a.exe"),
            Err("更新地址必须是 https".to_string())
        );
        // 大小写不敏感,但 scheme 本身必须是 https
        assert!(require_https("HTTP://x/a.exe").is_err());
        // 其它 scheme / 相对形态 / 空串
        assert!(require_https("file:///c:/evil.exe").is_err());
        assert!(require_https("ftp://x/a.exe").is_err());
        assert!(require_https("//x/a.exe").is_err());
        assert!(require_https("").is_err());
        // 混淆前缀(https 出现在非 scheme 位置)不算通过
        assert!(require_https("http://x/https://a.exe").is_err());
    }

    #[test]
    fn https_url_accepted() {
        assert!(require_https("https://qidiwork.qidiai.ltd/releases/a.exe").is_ok());
        // 首尾空白与大写 scheme 容忍
        assert!(require_https("  HTTPS://Example.ORG/a.exe  ").is_ok());
        // 带 query 也算合法地址(文件名收敛另有处理)
        assert!(require_https("https://x/a.exe?token=1").is_ok());
    }

    // ---------------------------------------------------------- 发布面校验(真解析)

    #[test]
    fn validate_update_url_accepts_official_https_release() {
        let url = validate_update_url(
            "https://qidiwork.qidiai.ltd/releases/QidiWork_0.1.14_x64-setup.exe",
        )
        .expect("官方发布地址应通过");
        assert_eq!(url.host_str(), Some("qidiwork.qidiai.ltd"));
        // host 大小写不敏感
        assert!(validate_update_url("https://QIDIWORK.QIDIAI.LTD/a.exe").is_ok());
    }

    #[test]
    fn validate_update_url_rejects_malicious_shapes() {
        // 非 https scheme
        assert!(validate_update_url("http://qidiwork.qidiai.ltd/a.exe").is_err());
        assert!(validate_update_url("file:///C:/evil.exe").is_err());
        assert!(validate_update_url("javascript:alert(1)").is_err());
        assert!(validate_update_url("ms-settings:windowsupdate").is_err());
        // 白名单外 host
        assert!(validate_update_url("https://evil.example/a.exe").is_err());
        // 伪主机:userinfo 伪装域名
        assert!(validate_update_url("https://qidiwork.qidiai.ltd@evil.example/a.exe").is_err());
        // 内嵌凭据
        assert!(validate_update_url("https://user:pass@qidiwork.qidiai.ltd/a.exe").is_err());
        // 非默认端口
        assert!(validate_update_url("https://qidiwork.qidiai.ltd:8443/a.exe").is_err());
        // 相对/空
        assert!(validate_update_url("//qidiwork.qidiai.ltd/a.exe").is_err());
        assert!(validate_update_url("   ").is_err());
    }

    // ---------------------------------------------------------- 失败路径(删文件)

    #[test]
    fn verified_requires_matching_sha_and_signature() {
        let hex = sha256_hex(b"payload");
        let other = sha256_hex(b"payload-tampered");

        // 摘要对 + 验签过 → true
        assert!(resolve_verified(&hex, &hex, true));
        // 摘要对但验签不过 → false
        assert!(!resolve_verified(&hex, &hex, false));
        // 摘要不匹配 → false(即便验签声称通过)
        assert!(!resolve_verified(&hex, &other, true));
        // 清单未给 sha256(空/空白)→ false 且不 panic、不报错
        assert!(!resolve_verified("", &hex, true));
        assert!(!resolve_verified("   ", &hex, true));
        // 畸形摘要 → false
        assert!(!resolve_verified("zz", &hex, true));
    }

    #[test]
    fn signature_failure_deletes_downloaded_file() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pubkey_b64 = B64.encode(sk.verifying_key().to_bytes());
        let digest = [3u8; 32];
        // 配了公钥但签名是伪造的(另一把密钥签)
        let forged = B64.encode(SigningKey::from_bytes(&[8u8; 32]).sign(&digest).to_bytes());
        let verdict = check_signature(Some(&pubkey_b64), &digest, Some(&forged))
            .map(|sig_ok| resolve_verified(&hex_of(&digest), &hex_of(&digest), sig_ok));
        assert!(verdict.is_err(), "公钥已配置 + 签名错误必须 Err");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let target = update_dir().join(format!("settle-test-{}.exe", std::process::id()));
        std::fs::create_dir_all(update_dir()).unwrap();
        std::fs::write(&target, b"untrusted-bytes").unwrap();
        assert!(target.exists());

        let err = rt
            .block_on(settle_verification(&target, verdict))
            .expect_err("校验失败必须上抛");
        assert!(err.contains("验签"), "错误信息应说明验签失败: {err}");
        assert!(!target.exists(), "校验失败必须删掉已落盘的安装包");
    }

    #[test]
    fn verification_ok_keeps_file() {
        let hex = sha256_hex(b"payload");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let target = update_dir().join(format!("settle-ok-{}.exe", std::process::id()));
        std::fs::create_dir_all(update_dir()).unwrap();
        std::fs::write(&target, b"trusted-bytes").unwrap();

        // 空 sha(清单未给)→ verified=false,但**不删文件、不报错**
        let verified = rt
            .block_on(settle_verification(
                &target,
                Ok(resolve_verified("", &hex, true)),
            ))
            .unwrap();
        assert!(!verified);
        assert!(target.exists(), "未验证 ≠ 失败,文件应保留");

        // 摘要不匹配判定为 false(真实下载路径会在此之前已删文件并返回 Err)
        assert!(!resolve_verified(&hex, &sha256_hex(b"other"), false));

        let _ = std::fs::remove_file(&target);
    }

    // ---------------------------------------------------------- sha256

    #[test]
    fn sha256_matches() {
        // 测试函数与工具函数同名,须用 `super::` 消歧
        let hex = sha256_hex(b"qidiwork-update-payload");
        assert!(super::sha256_matches(&hex, &hex));
        // 大小写与首尾空白容忍
        assert!(super::sha256_matches(
            &format!(" {} ", hex.to_ascii_uppercase()),
            &hex
        ));
        assert!(parse_sha256_hex(&hex).is_some());
    }

    #[test]
    fn sha256_mismatch_rejected() {
        let a = sha256_hex(b"payload-a");
        let b = sha256_hex(b"payload-b");
        assert!(!super::sha256_matches(&a, &b));
        // 只差 1 bit 也必须拒绝
        let mut bytes = parse_sha256_hex(&a).unwrap();
        bytes[31] ^= 0x01;
        assert!(!super::sha256_matches(&hex_of(&bytes), &a));
        // 非 64 位十六进制一律 false
        assert!(!super::sha256_matches("", &b));
        assert!(!super::sha256_matches("zz", &b));
        assert!(!super::sha256_matches(&a, ""));
    }

    // ---------------------------------------------------------- Ed25519

    #[test]
    fn ed25519_signature_roundtrip() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pubkey_b64 = B64.encode(sk.verifying_key().to_bytes());
        let digest = [9u8; 32];
        let sig_b64 = B64.encode(sk.sign(&digest).to_bytes());

        assert!(verify_ed25519(&pubkey_b64, &digest, &sig_b64).is_ok());
        assert_eq!(
            check_signature(Some(&pubkey_b64), &digest, Some(&sig_b64)),
            Ok(true)
        );
        // 空白包裹也应容忍
        assert!(
            verify_ed25519(&format!(" {pubkey_b64} "), &digest, &format!("{sig_b64}\n")).is_ok()
        );
    }

    #[test]
    fn bad_signature_rejected() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pubkey_b64 = B64.encode(sk.verifying_key().to_bytes());
        let digest = [9u8; 32];
        let mut sig_bytes = sk.sign(&digest).to_bytes();
        sig_bytes[0] ^= 0x01; // 改 1 字节
        let bad_sig_b64 = B64.encode(sig_bytes);
        assert!(check_signature(Some(&pubkey_b64), &digest, Some(&bad_sig_b64)).is_err());

        // 签名对但摘要被改 1 字节 → 也必须拒绝
        let good_sig_b64 = B64.encode(sk.sign(&digest).to_bytes());
        let mut other_digest = digest;
        other_digest[0] ^= 0xff;
        assert!(check_signature(Some(&pubkey_b64), &other_digest, Some(&good_sig_b64)).is_err());

        // 用另一把密钥签 → 拒绝
        let other = SigningKey::from_bytes(&[8u8; 32]);
        let other_sig = B64.encode(other.sign(&digest).to_bytes());
        assert!(check_signature(Some(&pubkey_b64), &digest, Some(&other_sig)).is_err());
    }

    #[test]
    fn unsigned_with_pubkey_rejected() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pubkey_b64 = B64.encode(sk.verifying_key().to_bytes());
        let digest = [1u8; 32];

        // 配了公钥但没有签名 / 空签名 → Err(硬失败)
        assert!(check_signature(Some(&pubkey_b64), &digest, None).is_err());
        assert!(check_signature(Some(&pubkey_b64), &digest, Some("   ")).is_err());
        // 公钥本身非法 → Err
        assert!(check_signature(Some("not-base64!!"), &digest, Some("x")).is_err());

        // 没配公钥 → 未验证但不报错(过渡态)
        assert_eq!(check_signature(None, &digest, None), Ok(false));
        assert_eq!(check_signature(Some("  "), &digest, None), Ok(false));
    }

    // ---------------------------------------------------------- 文件名

    #[test]
    fn filename_sanitized() {
        // 路径穿越:URL 末段与裸文件名两种形态都只能落一个纯文件名
        assert_eq!(
            safe_filename("https://x.example/../../evil.exe", ""),
            "evil.exe"
        );
        assert_eq!(safe_filename("../../evil.exe", ""), "evil.exe");
        assert_eq!(safe_filename("..\\..\\evil.exe", ""), "evil.exe");

        // 落地目标必须直接位于更新目录下
        let dir = update_dir();
        let target = dir.join(safe_filename(
            "https://x.example/..%2f..%2fevil.exe?x=1#y",
            "",
        ));
        assert_eq!(target.parent(), Some(dir.as_path()));
        assert_eq!(
            target
                .file_name()
                .and_then(|f| f.to_str())
                .map(|f| f.contains('/') || f.contains('\\')),
            Some(false)
        );

        // 正常发布名保留
        assert_eq!(
            safe_filename(
                "https://qidiwork.qidiai.ltd/releases/QidiWork_0.1.12_x64-setup.exe",
                "0.1.12"
            ),
            "QidiWork_0.1.12_x64-setup.exe"
        );
        // 非法字符替换、缺扩展名补 .exe、无末段/`..` 走退化名
        assert_eq!(
            safe_filename("https://x/setup tool.exe", ""),
            "setup_tool.exe"
        );
        assert_eq!(safe_filename("https://x/setup tool", ""), "setup_tool.exe");
        assert_eq!(safe_filename("https://x/", "0.1.12"), "update-0.1.12.exe");
        assert_eq!(safe_filename("https://x/..", "0.1.12"), "update-0.1.12.exe");
        assert_eq!(safe_filename("https://x/", ""), "update.exe");
    }

    // ---------------------------------------------------------- 参数校验

    #[test]
    fn download_rejects_bad_args_before_network() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 空地址 / 非 http(s) / 非法 sha256 都在发起网络请求前被拒
        assert!(rt.block_on(download_update("", "", None)).is_err());
        assert!(
            rt.block_on(download_update("file:///c:/evil.exe", "", None))
                .is_err()
        );
        assert!(
            rt.block_on(download_update("https://x/a.exe", "not-a-digest", None))
                .is_err()
        );
    }

    /// P1-5:下载客户端禁用重定向——302 必须原样返回,不得跟到 Location。
    #[test]
    fn download_client_does_not_follow_redirects() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf);
            socket
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/x.exe\r\nContent-Length: 0\r\n\r\n",
                )
                .unwrap();
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let resp = rt.block_on(async {
            let client = download_http_client().unwrap();
            client
                .get(format!("http://{addr}/a.exe"))
                .send()
                .await
                .unwrap()
        });
        assert_eq!(resp.status().as_u16(), 302, "302 必须原样返回,不得跟随");
        assert_eq!(
            resp.url().host_str(),
            Some("127.0.0.1"),
            "最终 URL 必须仍是初始地址"
        );
        // 逃逸目标不在 allowlist:即使后续误跟随也会被发布面校验拒绝。
        assert!(validate_update_url("https://evil.example/x.exe").is_err());
        server.join().unwrap();
    }

    /// P1-6:.part 路径唯一、与目标同目录,且带 .part 标记。
    #[test]
    fn part_paths_are_unique_and_sibling_of_target() {
        let target = update_dir().join("QidiWork_0.1.15_x64-setup.exe");
        let a = part_path(&target);
        let b = part_path(&target);
        assert_ne!(a, b, "每次下载必须用不同的 part 路径");
        assert_eq!(a.parent(), Some(update_dir().as_path()));
        assert!(a.file_name().unwrap().to_string_lossy().contains(".part."));
        assert_ne!(a, target);
    }

    // ---------------------------------------------------------- 运行前校验(fail-closed)

    /// 构造一条合法的已验证记录(与落盘内容一致)。
    fn verified_record(path: &str, bytes: &[u8], version: &str) -> VerifiedUpdate {
        VerifiedUpdate {
            path: path.to_string(),
            sha256: sha256_hex(bytes),
            bytes: bytes.len() as u64,
            verified: true,
            version: version.to_string(),
        }
    }

    /// 在更新目录下写一个临时 `.exe` 文件,返回其路径与内容。
    fn make_update_file(name: &str, bytes: &[u8]) -> PathBuf {
        std::fs::create_dir_all(update_dir()).unwrap();
        let target = update_dir().join(name);
        std::fs::write(&target, bytes).unwrap();
        target
    }

    #[test]
    fn run_update_rejects_outside_dir() {
        // 更新目录外 / 不存在的路径一律拒绝(未命中记录前先被路径校验拦下)
        assert!(prepare_update_run("C:\\Windows\\System32\\cmd.exe", None).is_err());
        let missing = update_dir().join("definitely-not-here.exe");
        assert!(prepare_update_run(&missing.to_string_lossy(), None).is_err());
    }

    #[test]
    fn prepare_update_run_rejects_missing_record() {
        // 文件在更新目录内且是 .exe,但没有下载记录 → 拒绝
        let target = make_update_file(
            &format!("no-record-{}.exe", std::process::id()),
            b"hello-update",
        );
        let err = prepare_update_run(&target.to_string_lossy(), None).expect_err("无记录必须拒绝");
        assert!(err.contains("下载记录"), "错误应指向缺记录: {err}");
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn prepare_update_run_rejects_unverified() {
        let target = make_update_file(
            &format!("unverified-{}.exe", std::process::id()),
            b"unverified-bytes",
        );
        let mut rec = verified_record(&target.to_string_lossy(), b"unverified-bytes", "0.1.13");
        rec.verified = false;
        let err = prepare_update_run(&target.to_string_lossy(), Some(rec))
            .expect_err("verified=false 必须拒绝");
        assert!(err.contains("verified"), "错误应说明未验证: {err}");
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn prepare_update_run_rejects_sha_mismatch() {
        let target = make_update_file(
            &format!("sha-mismatch-{}.exe", std::process::id()),
            b"content-here",
        );
        // 记录里放一个不同摘要
        let rec = verified_record(&target.to_string_lossy(), b"other-content", "0.1.13");
        let err = prepare_update_run(&target.to_string_lossy(), Some(rec))
            .expect_err("重哈希不一致必须拒绝");
        assert!(err.contains("重哈希"), "错误应说明摘要不符: {err}");
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn prepare_update_run_rejects_non_exe() {
        let target = make_update_file(
            &format!("not-exe-{}.txt", std::process::id()),
            b"not-an-exe",
        );
        let rec = verified_record(&target.to_string_lossy(), b"not-an-exe", "0.1.13");
        let err =
            prepare_update_run(&target.to_string_lossy(), Some(rec)).expect_err("非 .exe 必须拒绝");
        assert!(err.contains(".exe"), "错误应说明扩展名: {err}");
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn prepare_update_run_ok_for_verified_and_hash_match() {
        let bytes = b"trusted-installer-payload";
        let target = make_update_file(&format!("ok-run-{}.exe", std::process::id()), bytes);
        let rec = verified_record(&target.to_string_lossy(), bytes, "0.1.13");
        let canon =
            prepare_update_run(&target.to_string_lossy(), Some(rec)).expect("验证通过应 Ok");
        assert!(canon.extension().and_then(|e| e.to_str()).unwrap_or("") == "exe");
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn prepare_update_run_streams_multiple_chunks() {
        // > 128 KiB(跨越多个 64 KiB 流式块):分块读取必须得到与整包一致的摘要。
        let bytes: Vec<u8> = (0..(128 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
        let target = make_update_file(&format!("stream-run-{}.exe", std::process::id()), &bytes);
        let rec = verified_record(&target.to_string_lossy(), &bytes, "0.1.13");
        let canon =
            prepare_update_run(&target.to_string_lossy(), Some(rec)).expect("跨块流式验证应 Ok");
        assert!(canon.extension().and_then(|e| e.to_str()).unwrap_or("") == "exe");

        // 跨块内容被改 1 字节(在第二个块内)也必须拒绝
        let mut tampered = bytes.clone();
        let idx = 64 * 1024 + 5;
        tampered[idx] ^= 0x01;
        let rec2 = verified_record(&target.to_string_lossy(), &tampered, "0.1.13");
        let err = prepare_update_run(&target.to_string_lossy(), Some(rec2))
            .expect_err("跨块摘要不符必须拒绝");
        assert!(err.contains("重哈希"), "错误应说明摘要不符: {err}");
        let _ = std::fs::remove_file(&target);
    }
}
