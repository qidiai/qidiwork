//! QidiWork GUI 库主体(Tauri 官方 lib+bin 布局:逻辑在 lib,main 是壳)。
//!
//! 拆 lib 的决定性原因:单元测试二进制的 `current_exe` 是测试 harness,
//! `--mock-agent` 分支不可达;拆分后集成测试经 `CARGO_BIN_EXE_qidiwork-gui`
//! 拿到真实应用二进制,传输层测试spawn 真实 exe 的 mock 分支。

pub mod acp;
pub mod auth;
pub mod commands;
pub mod diag;
pub mod logging;
#[cfg(any(test, debug_assertions))]
pub mod mock_agent; // 生产 release 不暴露 --mock-agent 分支(缩小暴露面)
pub mod office;
pub mod onboarding;
pub mod persist;
pub mod process;
pub mod project_credit;
pub mod recharge;
pub mod settings;
pub mod skills;
pub mod skills_package;
#[cfg(test)]
pub(crate) mod test_support;
pub mod transcript;
pub mod transport;
pub mod updater;

use tauri::{Manager, RunEvent, menu::{MenuBuilder, MenuItem}, tray::{MouseButton, MouseButtonState, TrayIconBuilder}};

/// Tauri 应用装配与主循环,返回进程退出码。
pub fn run() -> i32 {
    let builder = tauri::Builder::default()
        // single-instance 必须第一个注册(审计决策:办公场景禁止多开,
        // 多开 = 多 agent 进程 + office-workspaces 重复 fsnotify)。
        .plugin(tauri_plugin_opener::init())
        // 系统通知(P2):任务完成/需审批时窗口失焦则提醒
        .plugin(tauri_plugin_notification::init())
        // 目录选择对话框(前端 plugin-dialog 的 open 命令)
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // 第二实例携带 qidiwork:// 深链启动时,single-instance 的 deep-link
            // feature 已把 URL 转发给本实例的 deep-link 插件并发出
            // `deep-link://new-url`;这里只负责把窗口拉回前台。
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        // 充值回跳深链(qidiwork://recharge/return?order_id=...):协议由安装包
        // 注册,开发态在 setup 里 register_all 兜底。
        .plugin(tauri_plugin_deep_link::init())
        .invoke_handler(tauri::generate_handler![
            app_version,
            commands::agent_start,
            commands::agent_stop,
            commands::agent_status,
            commands::session_start,
            commands::session_import_document,
            commands::session_documents,
            commands::session_prompt,
            commands::session_cancel,
            commands::session_models,
            commands::session_set_model,
            commands::permission_respond,
            commands::permission_cancel,
            commands::agent_recover,
            commands::office_scan,
            commands::office_artifacts,
            commands::office_open,
            commands::office_remove_artifact,
            commands::office_delete_artifact,
            commands::office_reveal_artifact,
            commands::office_read_file,
            commands::office_watch_start,
            commands::skills_list,
            commands::install_skills_package,
            commands::settings_read,
            commands::settings_save,
            commands::settings_set_default_model,
            commands::settings_create_model,
            commands::settings_set_permission_level,
            commands::settings_set_prompt_timeout,
            commands::sessions_history,
            commands::session_set_title,
            commands::session_resume,
            commands::sessions_count,
            commands::sessions_clear,
            commands::session_delete,
            commands::office_delete_workspace,
            commands::bid_export_docx,
            commands::bid_check_docx,
            commands::bid_export_md,
            commands::bid_health_report,
            commands::bid_health_authorize,
            commands::bid_health_revoke_authorization,
            transcript::session_transcript_tail,
            transcript::session_transcript_earlier,
            transcript::session_summary,
            auth::auth_status,
            auth::auth_login,
            auth::open_login_uri,
            auth::auth_logout,
            recharge::recharge_wallet,
            recharge::recharge_refresh,
            recharge::recharge_checkout,
            onboarding::server_models,
            onboarding::check_onboarding_auth,
            onboarding::onboarding_marker_read,
            onboarding::onboarding_marker_write,
            updater::check_gui_update,
            commands::download_gui_update,
            commands::run_downloaded_update,
            commands::open_release_page,
            commands::open_external_url,
            commands::open_bid_report,
            diag::export_diag
        ])
        .setup(|app| {
            logging::init(app.path().app_log_dir().ok());
            tracing::info!(version = env!("CARGO_PKG_VERSION"), "QidiWork GUI 启动");
            // 深链协议:安装包会写注册表;开发态(cargo run)未经过安装器,
            // 这里再注册一次,保证本地 E2E 能直接回跳。失败仅告警。
            #[cfg(desktop)]
            {
                use tauri_plugin_deep_link::DeepLinkExt as _;
                match app.deep_link().register_all() {
                    Ok(()) => tracing::info!("深链协议 qidiwork:// 已注册"),
                    Err(e) => tracing::warn!(error = %e, "深链协议注册失败(开发态可忽略)"),
                }
            }
            // 首启自动释放内置技能到 ~/.qidi/skills/(幂等:已有技能整组跳过;
            // 失败仅告警,不阻断启动)
            if let Some(home) = app.path().home_dir().ok() {
                let root = skills::skills_root(&home);
                match skills_package::extract_bundled_skills(&root) {
                    Ok(added) => tracing::info!(count = added.len(), "内置技能释放"),
                    Err(e) => tracing::warn!(error = %e, "内置技能释放失败"),
                }
            }
            // 托盘化(客户反馈"关窗口=丢在途任务"):X 键最小化到托盘而非退出,
            // 内核子进程由 Job Object 托管继续跑;托盘右键「退出 QidiWork」才是真退出。
            if let Some(window) = app.get_webview_window("main") {
                let w = window.clone();
                window.on_window_event(move |e| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = e {
                        api.prevent_close();
                        let _ = w.hide();
                    }
                });
            }
            let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 QidiWork", true, None::<&str>)?;
            let menu = MenuBuilder::new(app).items(&[&show_item, &quit_item]).build()?;
            if let Some(icon) = app.default_window_icon().cloned() {
                let _tray = TrayIconBuilder::with_id("main")
                    .tooltip("QidiWork 办公台")
                    .icon(icon)
                    .menu(&menu)
                    .show_menu_on_left_click(false)
                    .on_menu_event(|app, e| match e.id.as_ref() {
                        "quit" => {
                            commands::terminate_current(&app.state::<commands::AgentState>());
                            app.exit(0);
                        }
                        "show" => {
                            if let Some(w) = app.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, e| {
                        if let tauri::tray::TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = e
                        {
                            if let Some(w) = tray.app_handle().get_webview_window("main") {
                                if w.is_visible().unwrap_or(false) {
                                    let _ = w.hide();
                                } else {
                                    let _ = w.show();
                                    let _ = w.set_focus();
                                }
                            }
                        }
                    })
                    .build(app)?;
                tracing::info!("托盘模式启用:X 键最小化到托盘");
            } else {
                tracing::warn!("缺默认窗口图标,托盘未启用");
            }
            Ok(())
        })
        .manage(commands::AgentState::default())
        .manage(commands::BridgeState::default())
        .manage(commands::OfficeState::default())
        // 更新链下载登记(fail-closed:运行安装包前据此核验 verified + 重哈希)
        .manage(updater::UpdateRegistry::default());

    let app = match builder.build(tauri::generate_context!()) {
        Ok(app) => app,
        Err(e) => {
            // 显式决策:启动失败无可恢复路径,只能退出(官方模板语义)。
            eprintln!("Tauri 应用构建失败: {e}");
            return 1;
        }
    };

    app.run(|app_handle, event| {
        if let RunEvent::ExitRequested { .. } = event {
            // 退出时主动终止 agent 子进程树(方案 v2 §D4);
            // Job Object KILL_ON_JOB_CLOSE 是崩溃场景的兜底。
            commands::terminate_current(&app_handle.state::<commands::AgentState>());
        }
    });
    0
}

/// IPC 冒烟命令:前端取回 GUI 版本号(M1)。
#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}
