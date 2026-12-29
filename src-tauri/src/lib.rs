mod commands;
mod douyin_bridge;
mod scheduler;

use crate::scheduler::{start_background_scheduler, AppState};
use douyin_core::config_sync;
use douyin_core::db::Database;
use douyin_core::media_time;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, WindowEvent,
};
use tauri_plugin_autostart::MacosLauncher;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .setup(|app| {
            let app_data_dir: PathBuf = app
                .path()
                .app_local_data_dir()
                .unwrap_or_else(|_| PathBuf::from("."));
            let db_path = app_data_dir.join("douyin_downloader.db");
            let default_config_path = app_data_dir.join("config.json");

            let db = Database::open(&db_path).expect("初始化 SQLite 数据库失败");

            // 若本地尚未登录但存在 config.json，自动恢复配置与登录态
            let _ = config_sync::bootstrap_from_config_if_needed(&db, &default_config_path, None);

            db.add_log("info", "抖音关注自动下载器已启动");
            let state = Arc::new(AppState::new(db, default_config_path));
            // 启动时自动确保最新 config.json 存在
            state.persist_config_backup();
            app.manage(state.clone());

            setup_tray(app.handle())?;
            start_background_scheduler(app.handle().clone(), state.clone());

            // 仅在首次升级时后台补刷此前旧版已下载文件的元数据与系统时间，完成后写入 kv_store 标记避免每次冷启动全盘扫描
            let state_for_fix = state.clone();
            std::thread::spawn(move || {
                let already_done = state_for_fix
                    .db
                    .get_kv("publish_time_backfill_done_v1")
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some("1");
                if already_done {
                    return;
                }
                if let (Ok(settings), Ok(items)) = (
                    state_for_fix.db.get_settings(),
                    state_for_fix.db.list_completed_files_with_time(),
                ) {
                    let root = PathBuf::from(settings.download_dir);
                    for (create_time, rel_files) in items {
                        let expected = std::time::UNIX_EPOCH
                            + std::time::Duration::from_secs(create_time as u64);
                        for rel in rel_files {
                            let full = root.join(rel);
                            if let Ok(meta) = std::fs::metadata(&full) {
                                let need_fix = match meta.modified() {
                                    Ok(m) => {
                                        let diff = m
                                            .duration_since(expected)
                                            .or_else(|_| expected.duration_since(m))
                                            .unwrap_or_default();
                                        diff.as_secs() > 5
                                    }
                                    Err(_) => true,
                                };
                                if need_fix {
                                    let _ = media_time::apply_publish_time(&full, create_time);
                                }
                            }
                        }
                    }
                    let _ = state_for_fix.db.set_kv("publish_time_backfill_done_v1", "1");
                }
            });

            if let Some(main_win) = app.get_webview_window("main") {
                let win_clone = main_win.clone();
                let state_clone = state.clone();
                main_win.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        let minimize = state_clone
                            .db
                            .get_settings()
                            .map(|s| s.minimize_to_tray)
                            .unwrap_or(true);
                        if minimize {
                            api.prevent_close();
                            let _ = win_clone.hide();
                        } else {
                            // 未勾选最小化到托盘时，显式彻底退出进程，避免隐藏窗口/托盘残留成打不开的幽灵进程
                            state_clone
                                .cancel_flag
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            win_clone.app_handle().exit(0);
                        }
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_runtime_info,
            commands::open_douyin_login_window,
            commands::check_login_status,
            commands::import_cookie_direct,
            commands::hide_douyin_window,
            commands::get_login_profile,
            commands::clear_login_profile,
            commands::get_settings,
            commands::save_settings,
            commands::export_config_json,
            commands::save_config_to_file,
            commands::import_config_json,
            commands::open_download_folder,
            commands::list_creators,
            commands::merge_creators,
            commands::split_account,
            commands::update_creator,
            commands::add_manual_account,
            commands::sync_creator_now,
            commands::deactivate_account,
            commands::get_creator_ledger,
            commands::sync_all_creator_ledgers,
            commands::remove_creator_ledger_entry,
            commands::start_sync_now,
            commands::stop_sync,
            commands::resume_after_captcha,
            commands::retry_failed_works,
            commands::scan_duplicates,
            commands::get_dedup_report,
            commands::clean_duplicates,
            commands::get_sync_status,
            commands::get_logs,
        ])
        .run(tauri::generate_context!())
        .expect("启动抖音关注自动下载器失败");
}

fn setup_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "show", "打开主界面", true, None::<&str>)?;
    let sync_item = MenuItem::with_id(app, "sync", "立即同步", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "完全退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &sync_item, &quit_item])?;

    let mut tray_builder = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("抖音关注自动下载器（后台运行中）")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.unminimize();
                    let _ = win.set_focus();
                }
            }
            "sync" => {
                let state = app.state::<Arc<AppState>>();
                scheduler::spawn_full_sync(app.clone(), state.inner().clone());
            }
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.unminimize();
                    let _ = win.set_focus();
                }
            }
        });

    if let Some(icon) = app.default_window_icon() {
        tray_builder = tray_builder.icon(icon.clone());
    }

    tray_builder.build(app)?;
    Ok(())
}
