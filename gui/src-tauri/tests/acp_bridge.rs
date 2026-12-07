#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! ACP 桥集成测试:真实应用二进制的 `--mock-agent` 迷你 ACP 服务器。
//!
//! 覆盖:initialize / session/new / 流式 prompt 回合 / 权限审批回路
//! (allow 与 deny)/ 断连事件 / reconnect + session/load 恢复语义。

use std::path::PathBuf;
use std::time::Duration;

use qidiwork_gui::acp::{AcpBridge, BridgeEvent, reconnect};
use qidiwork_gui::process::{AgentProcess, SpawnConfig};
use qidiwork_gui::transport::AgentTransport as _;

fn mock_cfg() -> SpawnConfig {
    SpawnConfig {
        program: env!("CARGO_BIN_EXE_qidiwork-gui").to_string(),
        args: vec!["--mock-agent".into()],
        cwd: None,
    }
}

async fn next_event(rx: &mut tokio::sync::broadcast::Receiver<BridgeEvent>) -> BridgeEvent {
    tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("等待桥事件超时")
        .unwrap()
}

/// 收集事件直到目标回合结束,返回期间的所有事件。
async fn collect_until_turn_completed(
    rx: &mut tokio::sync::broadcast::Receiver<BridgeEvent>,
    session_id: &str,
) -> Vec<BridgeEvent> {
    let mut events = Vec::new();
    loop {
        let ev = next_event(rx).await;
        let done = matches!(
            &ev,
            BridgeEvent::TurnCompleted { session_id: s, .. } if s == session_id
        );
        events.push(ev);
        if done {
            return events;
        }
    }
}

fn update_texts(events: &[BridgeEvent], session_id: &str) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            BridgeEvent::SessionUpdate {
                session_id: s,
                update,
            } if s == session_id => update
                .pointer("/content/text")
                .and_then(|t| t.as_str())
                .map(String::from),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn initialize_new_session_and_prompt_roundtrip() {
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();
    let session = bridge
        .new_session(PathBuf::from("."), None)
        .await
        .expect("session/new 失败");
    assert_eq!(session, "sess-1");

    let mut rx = bridge.subscribe();
    bridge.prompt(&session, "你好", &[]).unwrap();
    let events = collect_until_turn_completed(&mut rx, &session).await;

    let texts = update_texts(&events, &session);
    assert!(
        texts.iter().any(|t| t.contains("done: 你好")),
        "texts={texts:?}"
    );
    let Some(BridgeEvent::TurnCompleted { stop_reason, .. }) = events
        .iter()
        .rfind(|e| matches!(e, BridgeEvent::TurnCompleted { .. }))
    else {
        panic!("应有 TurnCompleted");
    };
    assert_eq!(stop_reason, "end_turn");

    transport.shutdown().await;
}

/// 绑定会话(session/new 传 office_task)的 prompt 应前置产物登记硬指令;
/// 未绑定会话保持原文(与旧版逐字一致)。同一 office_task 值由 session/new
/// 透传后被桥留档,prompt 时取用——覆盖 T-D 的绑定→注入全链路。
#[tokio::test]
async fn prompt_injects_office_task_directive_only_when_bound() {
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();

    // 绑定会话:注入硬指令(含绑定的 task 名)
    let bound = bridge
        .new_session(PathBuf::from("."), Some("写标书".into()))
        .await
        .unwrap();
    let mut rx = bridge.subscribe();
    bridge.prompt(&bound, "登记这次产物", &[]).unwrap();
    let events = collect_until_turn_completed(&mut rx, &bound).await;
    let texts = update_texts(&events, &bound);
    assert!(
        texts.iter().any(|t| t.contains("[系统指令]")
            && t.contains("card.py")
            && t.contains("--task \"写标书\"")),
        "绑定会话应前置产物登记硬指令,texts={texts:?}"
    );

    // 未绑定会话:不注入,原文下发
    let unbound = bridge.new_session(PathBuf::from("."), None).await.unwrap();
    let mut rx2 = bridge.subscribe();
    bridge.prompt(&unbound, "登记这次产物", &[]).unwrap();
    let events2 = collect_until_turn_completed(&mut rx2, &unbound).await;
    let texts2 = update_texts(&events2, &unbound);
    assert!(
        !texts2.iter().any(|t| t.contains("[系统指令]")),
        "未绑定会话不应注入,texts={texts2:?}"
    );
    assert!(
        texts2.iter().any(|t| t.contains("done: 登记这次产物")),
        "未绑定会话原文下发,texts={texts2:?}"
    );

    transport.shutdown().await;
}

#[tokio::test]
async fn permission_roundtrip_allow_and_deny() {
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();
    let session = bridge.new_session(PathBuf::from("."), None).await.unwrap();
    let mut rx = bridge.subscribe();

    // allow 路径（选项 id 必须与内核/ mock agent 逐字一致：allow-once）
    bridge.prompt(&session, "需要权限:写文件", &[]).unwrap();
    let ev = next_event(&mut rx).await;
    let BridgeEvent::PermissionRequest { request_id, .. } = ev else {
        panic!("应先收到权限请求,实际 {ev:?}");
    };
    bridge.resolve_permission(request_id, "allow-once").unwrap();
    let events = collect_until_turn_completed(&mut rx, &session).await;
    let texts = update_texts(&events, &session);
    assert!(
        texts.iter().any(|t| t.contains("已授权:allow-once")),
        "texts={texts:?}"
    );
    // 重复响应应报错(幂等保护)
    assert!(bridge.resolve_permission(request_id, "allow-once").is_err());

    // deny 路径
    bridge.prompt(&session, "需要权限:删文件", &[]).unwrap();
    let ev = next_event(&mut rx).await;
    let BridgeEvent::PermissionRequest { request_id, .. } = ev else {
        panic!("第二次权限请求缺失");
    };
    bridge.resolve_permission(request_id, "reject-once").unwrap();
    let events = collect_until_turn_completed(&mut rx, &session).await;
    let Some(BridgeEvent::TurnCompleted { stop_reason, .. }) = events
        .iter()
        .rfind(|e| matches!(e, BridgeEvent::TurnCompleted { .. }))
    else {
        panic!("deny 路径应有 TurnCompleted");
    };
    assert_eq!(stop_reason, "rejected");

    transport.shutdown().await;
}

#[tokio::test]
async fn disconnect_emits_and_breaks_pending() {
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();
    let mut rx = bridge.subscribe();

    transport.shutdown().await;
    let ev = next_event(&mut rx).await;
    assert!(
        matches!(ev, BridgeEvent::Disconnected { .. }),
        "断开应广播 Disconnected,实际 {ev:?}"
    );
}

#[tokio::test]
async fn reconnect_restores_sessions_and_reports_lost() {
    // 第一段:建会话后强杀
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();
    let mut rx = bridge.subscribe();
    let session = bridge.new_session(PathBuf::from("."), None).await.unwrap();
    // session/new 现在会广播一条 ModelState(应答 models),先消费掉再断连
    let setup = next_event(&mut rx).await;
    assert!(
        matches!(setup, BridgeEvent::ModelState { .. }),
        "new_session 应发 ModelState,实际 {setup:?}"
    );
    transport.shutdown().await;
    let ev = next_event(&mut rx).await;
    assert!(matches!(ev, BridgeEvent::Disconnected { .. }));

    // 第二段:reconnect 恢复 sess-1;"lost" 会话应报恢复失败但不拖垮整体
    let transport2 = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let (bridge2, restored, failed) = reconnect(
        transport2,
        vec![
            (session.clone(), PathBuf::from("."), None),
            ("lost".to_string(), PathBuf::from("."), None),
        ],
        // 与生产一致:重连沿用调用方给定的预算
        std::time::Duration::from_secs(600),
    )
    .await
    .expect("reconnect 失败");
    assert_eq!(restored, vec![session.clone()], "lost 不应入恢复清单");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0, "lost");
    assert_eq!(bridge2.sessions().len(), 1, "桥内登记同样只含成功会话");
    assert_eq!(
        bridge2.model_state(&session).unwrap()["currentModelId"],
        "mock-model-b",
        "load_session 应答的 models 应入缓存(恢复后 session_models 查询走它)"
    );
}

#[tokio::test]
async fn model_state_flows_and_hot_switch() {
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();
    let mut rx = bridge.subscribe();
    let session = bridge.new_session(PathBuf::from("."), None).await.unwrap();

    // session/new 应答的 models → 缓存并广播(subscribe 先于 new_session)
    let ev = next_event(&mut rx).await;
    let BridgeEvent::ModelState { session_id, state } = ev else {
        panic!("new_session 后应收到 ModelState,实际 {ev:?}");
    };
    assert_eq!(session_id, session);
    assert_eq!(state["currentModelId"], "mock-model-a");
    assert_eq!(state["availableModels"].as_array().unwrap().len(), 2);

    // 热切换:set_model 返回新状态快照,缓存同步更新
    let after = bridge.set_model(&session, "mock-model-b", None).await.unwrap();
    assert_eq!(after["currentModelId"], "mock-model-b");
    assert_eq!(
        bridge.model_state(&session).unwrap()["currentModelId"],
        "mock-model-b"
    );
    // mock 随后推送 model_changed 回显通知:桥解析为幂等的 ModelState
    let ev = next_event(&mut rx).await;
    assert!(
        matches!(&ev, BridgeEvent::ModelState { state, .. }
                  if state["currentModelId"] == "mock-model-b"),
        "model_changed 回显应广播 ModelState,实际 {ev:?}"
    );

    transport.shutdown().await;
}

#[tokio::test]
async fn initialize_rejects_protocol_version_mismatch() {
    let cfg = SpawnConfig {
        program: env!("CARGO_BIN_EXE_qidiwork-gui").to_string(),
        args: vec![
            "--mock-agent".into(),
            "--protocol-version".into(),
            "2".into(),
        ],
        cwd: None,
    };
    let transport = AgentProcess::spawn(cfg).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    let err = bridge
        .ensure_initialized()
        .await
        .expect_err("版本不匹配必须失败");
    assert!(err.contains("协议版本不匹配"), "err={err}");
    // 不置位:重试仍会再次握手(而非假成功)
    assert!(bridge.ensure_initialized().await.is_err());
    transport.shutdown().await;
}

#[tokio::test]
async fn resolve_rejects_unknown_option_but_keeps_entry() {
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();
    let session = bridge.new_session(PathBuf::from("."), None).await.unwrap();
    let mut rx = bridge.subscribe();

    bridge.prompt(&session, "需要权限:写文件", &[]).unwrap();
    let ev = next_event(&mut rx).await;
    let BridgeEvent::PermissionRequest { request_id, .. } = ev else {
        panic!("应收到权限请求");
    };
    // 非法选项:拒绝且条目保留(可重试)
    assert!(bridge.resolve_permission(request_id, "bogus").is_err());
    // 合法选项随后成功（与内核/ mock agent 一致的 optionId）
    bridge.resolve_permission(request_id, "allow-once").unwrap();
    let events = collect_until_turn_completed(&mut rx, &session).await;
    let texts = update_texts(&events, &session);
    assert!(
        texts.iter().any(|t| t.contains("已授权:allow-once")),
        "texts={texts:?}"
    );
    transport.shutdown().await;
}

#[tokio::test]
async fn cancel_permission_completes_roundtrip_once() {
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();
    let session = bridge.new_session(PathBuf::from("."), None).await.unwrap();
    let mut rx = bridge.subscribe();

    bridge.prompt(&session, "需要权限:操作", &[]).unwrap();
    let ev = next_event(&mut rx).await;
    let BridgeEvent::PermissionRequest { request_id, .. } = ev else {
        panic!("应收到权限请求");
    };
    bridge.cancel_permission(request_id).unwrap();
    assert!(
        bridge.cancel_permission(request_id).is_err(),
        "取消必须幂等保护"
    );
    // mock 对 cancelled 走非 deny 分支:回合照常收尾
    let events = collect_until_turn_completed(&mut rx, &session).await;
    assert!(!events.is_empty());
    transport.shutdown().await;
}

#[tokio::test]
async fn notify_methods_emit_after_subscribe() {
    let transport = AgentProcess::spawn(mock_cfg()).await.unwrap();
    let bridge = AcpBridge::attach(transport.clone()).unwrap();
    bridge.ensure_initialized().await.unwrap();
    // 生产侧 known-session 守卫不放宽：只有已登记会话的通知会被广播，
    // 因此这里先建两个真实会话（早于 subscribe，其建会话事件不会进入本 rx）。
    let s1 = bridge.new_session(PathBuf::from("."), None).await.unwrap();
    let s2 = bridge.new_session(PathBuf::from("."), None).await.unwrap();
    let mut rx = bridge.subscribe();

    bridge.notify_session_restored(&s1);
    bridge.notify_session_restore_failed(&s2, "e");

    let first = next_event(&mut rx).await;
    assert!(
        matches!(&first, BridgeEvent::SessionRestored { session_id } if session_id == &s1),
        "first={first:?}"
    );
    let second = next_event(&mut rx).await;
    assert!(
        matches!(
            &second,
            BridgeEvent::SessionRestoreFailed { session_id, error }
                if session_id == &s2 && error == "e"
        ),
        "second={second:?}"
    );

    // 守卫仍在：未登记会话的恢复通知必须被抑制（不发事件）。
    bridge.notify_session_restored("ghost-session");
    bridge.notify_queue_lagged(1);
    let third = next_event(&mut rx).await;
    assert!(
        matches!(&third, BridgeEvent::QueueLagged { dropped: 1 }),
        "未登记会话不应广播 SessionRestored，third={third:?}"
    );

    transport.shutdown().await;
}
