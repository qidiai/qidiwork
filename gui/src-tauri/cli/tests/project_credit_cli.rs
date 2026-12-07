//! CLI `bid_project new` 的项目次数计费集成测试（mock HTTP，不接真实网络）。
//!
//! 用本机 `127.0.0.1:0` 上的最小 HTTP 服务器替代 payment-sandbox，
//! 断言 reserve/confirm/release 的调用顺序与 record/enforce/off 行为，
//! 并验证 `check`（普通操作）不会发起任何计费请求。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

const RESERVE_OK: &str = r#"{"reservation":{"id":"rsv_1","user_id":"sandbox-user","request_key":"k","status":"reserved","created_at":"2026-12-07T00:00:00Z","updated_at":"2026-12-07T00:00:00Z"},"created":true,"wallet":{"user_id":"sandbox-user","usage_credits":0,"project_credits":9,"version":1,"updated_at":"2026-12-07T00:00:00Z"}}"#;
const CONFIRM_OK: &str = r#"{"id":"rsv_1","user_id":"sandbox-user","request_key":"k","status":"confirmed","created_at":"2026-12-07T00:00:00Z","updated_at":"2026-12-07T00:00:00Z"}"#;
const RESERVE_RELEASED: &str = r#"{"reservation":{"id":"rsv_old","user_id":"sandbox-user","request_key":"k","status":"released","created_at":"2026-12-07T00:00:00Z","updated_at":"2026-12-07T00:00:00Z"},"created":false,"wallet":{"user_id":"sandbox-user","usage_credits":0,"project_credits":9,"version":1,"updated_at":"2026-12-07T00:00:00Z"}}"#;
const RESERVE_ATTEMPT: &str = r#"{"reservation":{"id":"rsv_new","user_id":"sandbox-user","request_key":"k","status":"reserved","created_at":"2026-12-07T00:00:00Z","updated_at":"2026-12-07T00:00:00Z"},"created":true,"wallet":{"user_id":"sandbox-user","usage_credits":0,"project_credits":8,"version":2,"updated_at":"2026-12-07T00:00:00Z"}}"#;
const CONFIRM_NEW: &str = r#"{"id":"rsv_new","user_id":"sandbox-user","request_key":"k","status":"confirmed","created_at":"2026-12-07T00:00:00Z","updated_at":"2026-12-07T00:00:00Z"}"#;
const RELEASE_OK: &str = r#"{"id":"rsv_1","user_id":"sandbox-user","request_key":"k","status":"released","created_at":"2026-12-07T00:00:00Z","updated_at":"2026-12-07T00:00:00Z"}"#;
const INSUFFICIENT: &str =
    r#"{"error":{"code":"insufficient_project_credits","message":"No project credits available"}}"#;

/// 一条 mock 响应。
struct Reply {
    status: u16,
    body: &'static str,
}

/// 启动最小 HTTP 服务器，按 `replies` 顺序逐条响应，返回请求路径列表。
/// `expected == 0` 时只监听一小段时间，用于断言「没有请求」。
fn serve(
    replies: Vec<Reply>,
    expected: usize,
) -> (SocketAddr, thread::JoinHandle<Vec<(String, String)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let handle = thread::spawn(move || {
        let window = if expected == 0 {
            Duration::from_millis(900)
        } else {
            Duration::from_secs(6)
        };
        let deadline = Instant::now() + window;
        let mut requests = Vec::new();
        while Instant::now() < deadline && requests.len() < replies.len() {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .expect("read timeout");
                    let (path, body) = read_request(&mut stream);
                    requests.push((path, body));
                    let reply = &replies[requests.len() - 1];
                    let reason = match reply.status {
                        200 => "OK",
                        201 => "Created",
                        409 => "Conflict",
                        500 => "Internal Server Error",
                        _ => "OK",
                    };
                    let response = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.status,
                        reason,
                        reply.body.len(),
                        reply.body
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        }
        // expected == 0 时多等一会儿，确保没有迟到请求。
        if expected == 0 {
            let grace = Instant::now() + Duration::from_millis(100);
            while Instant::now() < grace {
                if let Ok((_stream, _)) = listener.accept() {
                    requests.push(("<unexpected>".to_string(), String::new()));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        requests
    });
    (addr, handle)
}

fn request_paths(requests: &[(String, String)]) -> Vec<String> {
    requests.iter().map(|(path, _)| path.clone()).collect()
}

fn request_bodies(requests: &[(String, String)]) -> Vec<String> {
    requests.iter().map(|(_, body)| body.clone()).collect()
}

fn read_request(stream: &mut TcpStream) -> (String, String) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut body_start = 0usize;
    let mut content_len = 0usize;
    loop {
        let n = stream.read(&mut chunk).expect("read request");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            content_len = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            body_start = pos + 4;
            while buf.len() < body_start + content_len {
                let n = stream.read(&mut chunk).expect("read body");
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("<no-path>")
        .to_string();
    let end = (body_start + content_len).min(buf.len());
    let body = if body_start <= end {
        String::from_utf8_lossy(&buf[body_start..end]).to_string()
    } else {
        String::new()
    };
    (path, body)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn unique_temp(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("qidiwork-cli-credit-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp");
    dir
}

/// 运行 CLI，显式注入计费环境变量（不改全局 env，避免测试互踩）。
fn run_cli(args: &[&str], api_url: &str, mode: &str, home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bid_project"))
        .args(args)
        .env("QIDI_PAYMENT_API_URL", api_url)
        .env("QIDI_PAYMENT_PROJECT_CREDITS_MODE", mode)
        .env("QIDI_PAYMENT_SANDBOX_TOKEN", "test-sandbox-token")
        .env("QIDI_HOME", home)
        .output()
        .expect("run bid_project")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn enforce_new_reserves_then_confirms() {
    let base = unique_temp("enforce-ok");
    let project = base.join("proj");
    let (addr, server) = serve(
        vec![
            Reply {
                status: 201,
                body: RESERVE_OK,
            },
            Reply {
                status: 200,
                body: CONFIRM_OK,
            },
        ],
        2,
    );
    let output = run_cli(
        &["new", project.to_str().unwrap(), "--title", "测试标书"],
        &format!("http://{addr}"),
        "enforce",
        &base,
    );
    let requests = server.join().unwrap();
    let paths = request_paths(&requests);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("NEW OK"), "{}", stdout(&output));
    assert_eq!(
        paths,
        vec![
            "/v1/project-credits/reserve",
            "/v1/project-credits/rsv_1/confirm"
        ],
        "enforce 模式必须先 reserve 后 confirm"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn released_reservation_retries_with_new_attempt_key() {
    let base = unique_temp("released-retry");
    let project = base.join("proj");
    let (addr, server) = serve(
        vec![
            Reply {
                status: 200,
                body: RESERVE_RELEASED,
            },
            Reply {
                status: 201,
                body: RESERVE_ATTEMPT,
            },
            Reply {
                status: 200,
                body: CONFIRM_NEW,
            },
        ],
        3,
    );
    let output = run_cli(
        &["new", project.to_str().unwrap(), "--title", "测试标书"],
        &format!("http://{addr}"),
        "enforce",
        &base,
    );
    let requests = server.join().unwrap();
    let paths = request_paths(&requests);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("NEW OK"));
    assert_eq!(
        paths,
        vec![
            "/v1/project-credits/reserve",
            "/v1/project-credits/reserve",
            "/v1/project-credits/rsv_new/confirm"
        ],
        "released 后必须换 attempt key 重新 reserve 再 confirm"
    );
    let bodies = request_bodies(&requests);
    assert!(
        bodies[0].contains(":new"),
        "首次 reserve 使用 base key: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains(":a") && bodies[1] != bodies[0],
        "第二次 reserve 必须使用新的 attempt key: {}",
        bodies[1]
    );
    assert!(
        stdout(&output).contains(":a"),
        "摘要应回报实际 attempt key: {}",
        stdout(&output)
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn project_credit_attempt_flag_appends_suffix() {
    let base = unique_temp("attempt-flag");
    let (addr, server) = serve(
        vec![
            Reply {
                status: 201,
                body: RESERVE_OK,
            },
            Reply {
                status: 200,
                body: CONFIRM_OK,
            },
        ],
        2,
    );
    let api = format!("http://{addr}");
    let reserve = run_cli(
        &[
            "project-credit",
            "reserve",
            "--request-key",
            "full-rewrite-0003",
            "--attempt",
            "7",
        ],
        &api,
        "enforce",
        &base,
    );
    assert!(reserve.status.success(), "{}", stderr(&reserve));
    let confirm = run_cli(
        &[
            "project-credit",
            "confirm",
            "--request-key",
            "full-rewrite-0003",
            "--attempt",
            "7",
            "--reservation-id",
            "rsv_1",
        ],
        &api,
        "enforce",
        &base,
    );
    assert!(confirm.status.success(), "{}", stderr(&confirm));
    let requests = server.join().unwrap();
    let bodies = request_bodies(&requests);
    assert!(
        bodies[0].contains("full-rewrite-0003:a7"),
        "--attempt 必须拼到 request_key: {}",
        bodies[0]
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn enforce_reserve_failure_blocks_creation() {
    let base = unique_temp("enforce-block");
    let project = base.join("proj");
    let (addr, server) = serve(
        vec![Reply {
            status: 409,
            body: INSUFFICIENT,
        }],
        1,
    );
    let output = run_cli(
        &["new", project.to_str().unwrap(), "--title", "测试标书"],
        &format!("http://{addr}"),
        "enforce",
        &base,
    );
    let requests = server.join().unwrap();
    let paths = request_paths(&requests);
    assert!(!output.status.success(), "enforce 模式必须阻断");
    assert!(stderr(&output).contains("ERROR"), "{}", stderr(&output));
    assert_eq!(paths, vec!["/v1/project-credits/reserve"]);
    assert!(
        !project.join("bid.project.json").exists(),
        "reserve 失败不得创建项目清单"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn record_reserve_failure_warns_but_creates() {
    let base = unique_temp("record-warn");
    let project = base.join("proj");
    let (addr, server) = serve(
        vec![Reply {
            status: 409,
            body: INSUFFICIENT,
        }],
        1,
    );
    let output = run_cli(
        &["new", project.to_str().unwrap(), "--title", "测试标书"],
        &format!("http://{addr}"),
        "record",
        &base,
    );
    let requests = server.join().unwrap();
    let paths = request_paths(&requests);
    assert!(
        output.status.success(),
        "record 模式不得阻断: {}",
        stderr(&output)
    );
    assert!(stdout(&output).contains("NEW OK"));
    assert!(stderr(&output).contains("WARN"), "{}", stderr(&output));
    assert_eq!(paths, vec!["/v1/project-credits/reserve"]);
    assert!(project.join("bid.project.json").exists(), "项目仍应创建");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn off_mode_never_contacts_credit_service() {
    let base = unique_temp("off");
    let project = base.join("proj");
    let (addr, server) = serve(Vec::new(), 0);
    let output = run_cli(
        &["new", project.to_str().unwrap(), "--title", "测试标书"],
        &format!("http://{addr}"),
        "off",
        &base,
    );
    let requests = server.join().unwrap();
    let paths = request_paths(&requests);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("NEW OK"));
    assert!(paths.is_empty(), "off 模式不得发起计费请求: {paths:?}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn check_is_not_charged() {
    let base = unique_temp("check");
    let project = base.join("proj");
    // 先在 off 模式下建好项目（不触碰计费服务）。
    let created = run_cli(
        &["new", project.to_str().unwrap(), "--title", "测试标书"],
        "http://127.0.0.1:1",
        "off",
        &base,
    );
    assert!(created.status.success(), "{}", stderr(&created));

    // 再以 enforce 模式跑 check：即便门禁开启，普通体检也不得扣次。
    let (addr, server) = serve(Vec::new(), 0);
    let output = run_cli(
        &["check", project.to_str().unwrap()],
        &format!("http://{addr}"),
        "enforce",
        &base,
    );
    let requests = server.join().unwrap();
    let paths = request_paths(&requests);
    assert!(paths.is_empty(), "check 不得发起计费请求: {paths:?}");
    let text = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        text.contains("PROJECT OK") || text.contains("PROJECT FAIL"),
        "check 应正常执行: {text}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn project_credit_requires_key_and_known_action() {
    let base = unique_temp("parse");
    let output = run_cli(
        &["project-credit", "reserve", "--request-key", "short"],
        "http://127.0.0.1:1",
        "enforce",
        &base,
    );
    assert!(!output.status.success());
    assert!(stderr(&output).contains("8..=128"), "{}", stderr(&output));

    let output = run_cli(
        &["project-credit", "bogus", "--request-key", "12345678"],
        "http://127.0.0.1:1",
        "enforce",
        &base,
    );
    assert!(!output.status.success());
    assert!(stderr(&output).contains("未知动作"), "{}", stderr(&output));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn project_credit_reserve_confirm_via_cli() {
    let base = unique_temp("manual-credit");
    let (addr, server) = serve(
        vec![
            Reply {
                status: 201,
                body: RESERVE_OK,
            },
            Reply {
                status: 200,
                body: CONFIRM_OK,
            },
            Reply {
                status: 200,
                body: RELEASE_OK,
            },
        ],
        3,
    );
    let api = format!("http://{addr}");
    let reserve = run_cli(
        &[
            "project-credit",
            "reserve",
            "--request-key",
            "full-rewrite-0001",
            "--reason",
            "full-rewrite",
        ],
        &api,
        "enforce",
        &base,
    );
    assert!(reserve.status.success(), "{}", stderr(&reserve));
    assert!(stdout(&reserve).contains("CREDIT OK"));
    assert!(stdout(&reserve).contains("\"reservation_id\":\"rsv_1\""));

    let confirm = run_cli(
        &[
            "project-credit",
            "confirm",
            "--request-key",
            "full-rewrite-0001",
            "--reason",
            "full-rewrite",
        ],
        &api,
        "enforce",
        &base,
    );
    assert!(
        confirm.status.success(),
        "confirm 应复用 reserve 缓存的 reservation id: {}",
        stderr(&confirm)
    );

    let release = run_cli(
        &[
            "project-credit",
            "release",
            "--request-key",
            "full-rewrite-0002",
            "--reservation-id",
            "rsv_1",
        ],
        &api,
        "enforce",
        &base,
    );
    assert!(release.status.success(), "{}", stderr(&release));

    let requests = server.join().unwrap();
    let paths = request_paths(&requests);
    assert_eq!(
        paths,
        vec![
            "/v1/project-credits/reserve",
            "/v1/project-credits/rsv_1/confirm",
            "/v1/project-credits/rsv_1/release"
        ]
    );
    let _ = std::fs::remove_dir_all(&base);
}
