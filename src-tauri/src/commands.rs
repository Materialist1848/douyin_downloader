use crate::douyin_bridge::{
    ensure_bridge_window, extract_bridge_cookie, has_login_cookie, inject_cookie_to_webview,
};
use crate::scheduler::{
    handle_bridge_posts_page, spawn_creator_sync, spawn_dedup_scan, spawn_full_sync, AppState,
};
use chrono::Local;
use douyin_core::api_script::resolve_sec_uid_from_input;
use douyin_core::config_sync;
use douyin_core::models::{
    Account, AppSettings, BridgeFollowingItem, BridgePostItem, CreatorLedgerEntry,
    CreatorLedgerSyncResult, CreatorWithAccounts, DedupCleanResult, DedupScanReport,
    ImportBackupResult, LogEntry, LoginProfile, MergeResult, RuntimeInfo, SyncSnapshot,
};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_opener::OpenerExt;

/// 返回当前运行模式与默认配置备份路径
#[tauri::command]
pub fn get_runtime_info(state: State<'_, Arc<AppState>>) -> RuntimeInfo {
    RuntimeInfo {
        mode: "desktop".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        default_config_path: state.default_config_path.to_string_lossy().to_string(),
        download_dir_locked: false,
    }
}

/// 检测内置 WebView2 中的抖音 Cookie，若已登录则立即更新并通知前端
pub fn sync_login_state_from_cookies(
    app: &AppHandle,
    state: &Arc<AppState>,
) -> Result<LoginProfile, String> {
    let cookie = extract_bridge_cookie(app).map_err(|e| e.to_string())?;
    if !has_login_cookie(&cookie) {
        return state.db.get_login_profile().map_err(|e| e.to_string());
    }

    let _ = state.db.save_cookie(&cookie);
    let mut profile = state.db.get_login_profile().unwrap_or_default();
    let was_logged_in = profile.logged_in;
    profile.logged_in = true;
    if profile.nickname.trim().is_empty() {
        profile.nickname = "已登录抖音账号".to_string();
    }
    profile.cookie_updated_at = Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
    state
        .db
        .save_login_profile(&profile)
        .map_err(|e| e.to_string())?;

    if !was_logged_in {
        state
            .db
            .add_log("info", "已通过内置窗口 Cookie 检测到抖音扫码登录成功");
    }
    state.persist_config_backup();
    let _ = app.emit("login-updated", profile.clone());
    Ok(profile)
}

/// 打开内置抖音 WebView2 扫码登录/查看窗口
#[tauri::command]
pub async fn open_douyin_login_window(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    ensure_bridge_window(&app, true).map_err(|e| e.to_string())?;

    let app_clone = app.clone();
    let state_clone = state.inner().clone();
    tauri::async_runtime::spawn(async move {
        for _ in 0..150 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            if let Ok(cookie) = extract_bridge_cookie(&app_clone) {
                if has_login_cookie(&cookie) {
                    let _ = sync_login_state_from_cookies(&app_clone, &state_clone);
                    if let Some(win) =
                        app_clone.get_webview_window(crate::douyin_bridge::BRIDGE_WINDOW_LABEL)
                    {
                        let _ = win.hide();
                    }
                    break;
                }
            }
        }
    });

    Ok(())
}

/// 手动触发检测当前内置窗口的登录 Cookie 状态
#[tauri::command]
pub async fn check_login_status(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<LoginProfile, String> {
    ensure_bridge_window(&app, false).map_err(|e| e.to_string())?;
    sync_login_state_from_cookies(&app, state.inner())
}

/// 直接粘贴 Cookie 字符串导入登录（并自动注入内置 WebView2 与写入 config.json）
#[tauri::command]
pub async fn import_cookie_direct(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    cookie: String,
) -> Result<LoginProfile, String> {
    let trimmed = cookie.trim();
    if !has_login_cookie(trimmed) {
        return Err("提供的 Cookie 中未包含有效登录凭证（需包含 sessionid / sid_tt / uid_tt 等）".to_string());
    }
    let _ = inject_cookie_to_webview(&app, trimmed);
    let _ = state.db.save_cookie(trimmed);
    let mut profile = state.db.get_login_profile().unwrap_or_default();
    profile.logged_in = true;
    if profile.nickname.trim().is_empty() {
        profile.nickname = "已导入登录账号".to_string();
    }
    profile.cookie_updated_at = Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
    state
        .db
        .save_login_profile(&profile)
        .map_err(|e| e.to_string())?;
    state.persist_config_backup();
    state
        .db
        .add_log("info", "已通过 Cookie 直接导入登录状态并自动保存 config.json");
    let _ = app.emit("login-updated", profile.clone());
    Ok(profile)
}

/// 隐藏内置抖音窗口（保持后台登录态）
#[tauri::command]
pub async fn hide_douyin_window(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window(crate::douyin_bridge::BRIDGE_WINDOW_LABEL) {
        let _ = win.hide();
    }
    Ok(())
}

#[tauri::command]
pub fn get_login_profile(state: State<'_, Arc<AppState>>) -> Result<LoginProfile, String> {
    state.db.get_login_profile().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn clear_login_profile(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let empty = LoginProfile::default();
    state
        .db
        .save_login_profile(&empty)
        .map_err(|e| e.to_string())?;
    let _ = state.db.save_cookie("");
    state.persist_config_backup();
    let _ = app.emit("login-updated", empty);
    Ok(())
}

#[tauri::command]
pub fn get_settings(state: State<'_, Arc<AppState>>) -> Result<AppSettings, String> {
    state.db.get_settings().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_settings(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    settings: AppSettings,
) -> Result<(), String> {
    let autostart = app.autolaunch();
    if settings.auto_start {
        let _ = autostart.enable();
    } else {
        let _ = autostart.disable();
    }

    state
        .db
        .save_settings(&settings)
        .map_err(|e| e.to_string())?;

    let _ = state.refresh_next_schedule(&app);
    state.persist_config_backup();
    state.db.add_log("info", "软件设置已保存并自动备份至 config.json");
    Ok(())
}

/// 导出完整 config.json 字符串（含设置、登录信息与 Cookie、博主大小号映射）
#[tauri::command]
pub fn export_config_json(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    state.persist_config_backup();
    config_sync::export_backup_json(&state.db).map_err(|e| e.to_string())
}

/// 将 config.json 保存到指定路径（供桌面端另存为文件）
#[tauri::command]
pub fn save_config_to_file(
    state: State<'_, Arc<AppState>>,
    file_path: String,
) -> Result<(), String> {
    config_sync::save_backup_to_path(&state.db, &PathBuf::from(file_path))
        .map_err(|e| e.to_string())
}

/// 导入 config.json 备份（桌面端与 Docker 互通；若来源为 Linux `/download` 则自动保留当前 Windows 下载目录）
#[tauri::command]
pub async fn import_config_json(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    json_content: String,
) -> Result<ImportBackupResult, String> {
    let current_dl = state
        .db
        .get_settings()
        .map(|s| s.download_dir)
        .unwrap_or_default();
    let preserve = if json_content.contains("\"/download\"") && !current_dl.is_empty() {
        Some(current_dl.as_str())
    } else {
        None
    };

    let res = config_sync::import_backup_json(&state.db, &json_content, preserve)
        .map_err(|e| e.to_string())?;

    if res.auth_restored {
        if let Ok(cookie) = state.db.get_cookie() {
            let _ = inject_cookie_to_webview(&app, &cookie);
        }
        if let Ok(profile) = state.db.get_login_profile() {
            let _ = app.emit("login-updated", profile);
        }
    }

    let _ = state.refresh_next_schedule(&app);
    state.persist_config_backup();
    state.db.add_log(
        "info",
        &format!(
            "已导入 config.json 配置备份（恢复登录态: {}，导入 {} 个博主 / {} 个账号）",
            if res.auth_restored { "是" } else { "否" },
            res.creators_imported,
            res.accounts_imported
        ),
    );
    let _ = app.emit("creators-updated", ());
    Ok(res)
}

#[tauri::command]
pub fn open_download_folder(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    subfolder: Option<String>,
) -> Result<(), String> {
    let settings = state.db.get_settings().map_err(|e| e.to_string())?;
    let mut path = PathBuf::from(settings.download_dir);
    if let Some(sub) = subfolder {
        if !sub.trim().is_empty() {
            path = path.join(sub);
        }
    }
    std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
    app.opener()
        .open_path(path.to_string_lossy().to_string(), None::<&str>)
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn list_creators(state: State<'_, Arc<AppState>>) -> Result<Vec<CreatorWithAccounts>, String> {
    state.db.list_active_creators().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn merge_creators(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    target_creator_id: i64,
    source_creator_ids: Vec<i64>,
    new_display_name: Option<String>,
) -> Result<MergeResult, String> {
    let settings = state.db.get_settings().map_err(|e| e.to_string())?;
    let res = state
        .db
        .merge_creators(
            target_creator_id,
            &source_creator_ids,
            new_display_name.as_deref(),
            &PathBuf::from(settings.download_dir),
        )
        .map_err(|e| e.to_string())?;
    state.db.add_log(
        "info",
        &format!(
            "已合并 {} 个大小号到同一博主，自动迁移 {} 个历史文件",
            res.merged_accounts, res.moved_files
        ),
    );
    state.persist_config_backup();
    let _ = app.emit("creators-updated", ());

    if !state.is_running.load(Ordering::SeqCst)
        && state
            .db
            .get_login_profile()
            .map(|p| p.logged_in)
            .unwrap_or(false)
    {
        spawn_creator_sync(app, state.inner().clone(), res.target_creator_id);
    }

    Ok(res)
}

#[tauri::command]
pub fn split_account(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    sec_uid: String,
) -> Result<i64, String> {
    let new_id = state
        .db
        .split_account(&sec_uid)
        .map_err(|e| e.to_string())?;
    state.db.add_log("info", "已将指定账号解绑为独立博主");
    state.persist_config_backup();
    let _ = app.emit("creators-updated", ());
    Ok(new_id)
}

#[tauri::command]
pub fn update_creator(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    creator_id: i64,
    display_name: String,
    enabled: bool,
) -> Result<(), String> {
    let settings = state.db.get_settings().map_err(|e| e.to_string())?;
    state
        .db
        .update_creator(
            creator_id,
            &display_name,
            enabled,
            &PathBuf::from(settings.download_dir),
        )
        .map_err(|e| e.to_string())?;
    state.persist_config_backup();
    let _ = app.emit("creators-updated", ());
    Ok(())
}

#[tauri::command]
pub async fn add_manual_account(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    creator_id: Option<i64>,
    input: String,
    nickname: String,
    label: String,
) -> Result<Account, String> {
    let sec_uid = resolve_sec_uid_from_input(&input).await?;
    let acc = state
        .db
        .add_manual_account(creator_id, &sec_uid, &nickname, &label)
        .map_err(|e| e.to_string())?;
    state.db.add_log(
        "info",
        &format!("已手动绑定账号 {} ({})", acc.nickname, acc.label),
    );
    state.persist_config_backup();
    let _ = app.emit("creators-updated", ());

    if !state.is_running.load(Ordering::SeqCst)
        && state
            .db
            .get_login_profile()
            .map(|p| p.logged_in)
            .unwrap_or(false)
    {
        spawn_creator_sync(app, state.inner().clone(), acc.creator_id);
    }

    Ok(acc)
}

#[tauri::command]
pub async fn sync_creator_now(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    creator_id: i64,
) -> Result<(), String> {
    if state.is_running.load(Ordering::SeqCst) {
        return Err("当前已有同步任务正在运行中".to_string());
    }
    if !state
        .db
        .get_login_profile()
        .map(|p| p.logged_in)
        .unwrap_or(false)
    {
        return Err("请先在账号登录页扫码登录抖音账号".to_string());
    }
    spawn_creator_sync(app, state.inner().clone(), creator_id);
    Ok(())
}

#[tauri::command]
pub fn deactivate_account(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    sec_uid: String,
) -> Result<(), String> {
    state
        .db
        .deactivate_account(&sec_uid)
        .map_err(|e| e.to_string())?;
    state
        .db
        .add_log("info", "已将该账号移出同步清单（本地文件已保留）");
    state.persist_config_backup();
    let _ = app.emit("creators-updated", ());
    Ok(())
}

#[tauri::command]
pub async fn start_sync_now(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    if state.is_running.load(Ordering::SeqCst) {
        return Err("同步任务已在运行中".to_string());
    }
    spawn_full_sync(app, state.inner().clone());
    Ok(())
}

#[tauri::command]
pub async fn stop_sync(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.cancel_flag.store(true, Ordering::SeqCst);
    state.waiting_captcha.store(false, Ordering::SeqCst);
    let _ = crate::douyin_bridge::eval_bridge(
        &app,
        "window.__DY_ABORT_ALL__ = true; window.__DY_ABORT_REQ_ID__ = window.__DY_ACTIVE_POST_REQ_ID__;",
    );
    state.captcha_notify.notify_waiters();
    state.bridge_notify.notify_waiters();
    state.update_snapshot(&app, |s| {
        s.message = "正在安全停止当前任务（已保留断点文件）...".to_string();
    });
    Ok(())
}

#[tauri::command]
pub fn resume_after_captcha(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.resume_from_captcha(&app);
    Ok(())
}

#[tauri::command]
pub fn retry_failed_works(state: State<'_, Arc<AppState>>) -> Result<usize, String> {
    let count = state.db.retry_failed_works().map_err(|e| e.to_string())?;
    state
        .db
        .add_log("info", &format!("已将 {} 条失败作品重新加入下载队列", count));
    Ok(count)
}

#[tauri::command]
pub fn get_sync_status(state: State<'_, Arc<AppState>>) -> SyncSnapshot {
    state.get_snapshot()
}

#[tauri::command]
pub fn get_logs(state: State<'_, Arc<AppState>>, limit: Option<i64>) -> Result<Vec<LogEntry>, String> {
    state
        .db
        .get_logs(limit.unwrap_or(100))
        .map_err(|e| e.to_string())
}

// ================= 备用桥接上报命令 =================

#[tauri::command]
pub fn bridge_log(
    state: State<'_, Arc<AppState>>,
    level: String,
    message: String,
) -> Result<(), String> {
    state.db.add_log(&level, &message);
    Ok(())
}

#[tauri::command]
pub fn bridge_report_self(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    uid: String,
    sec_uid: String,
    nickname: String,
    avatar_url: String,
) -> Result<(), String> {
    let cookie = extract_bridge_cookie(&app).unwrap_or_default();
    if !cookie.is_empty() {
        let _ = state.db.save_cookie(&cookie);
    }
    let profile = LoginProfile {
        logged_in: true,
        uid,
        sec_uid,
        nickname: nickname.clone(),
        avatar_url,
        cookie_updated_at: Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string()),
    };
    state
        .db
        .save_login_profile(&profile)
        .map_err(|e| e.to_string())?;
    state.persist_config_backup();
    state
        .db
        .add_log("info", &format!("已检测到抖音登录账号：{}", nickname));
    let _ = app.emit("login-updated", profile);
    Ok(())
}

#[tauri::command]
pub fn bridge_report_followings_page(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    items: Vec<BridgeFollowingItem>,
    has_more: bool,
) -> Result<(), String> {
    let total_so_far = if let Ok(mut sess) = state.bridge_session.lock() {
        if sess.collecting_followings {
            sess.followings_buffer.extend(items);
            if !has_more {
                sess.followings_done = true;
            }
        }
        sess.followings_buffer.len()
    } else {
        0
    };
    state.update_snapshot(&app, |s| {
        s.message = format!("正在同步关注列表，已捕获 {} 位关注者...", total_so_far);
    });
    if !has_more {
        state.bridge_notify.notify_waiters();
    }
    Ok(())
}

#[tauri::command]
pub fn bridge_report_followings_done(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    if let Ok(mut sess) = state.bridge_session.lock() {
        sess.followings_done = true;
    }
    state.bridge_notify.notify_waiters();
    Ok(())
}

#[tauri::command]
pub fn bridge_report_posts_page(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    posts: Vec<BridgePostItem>,
    has_more: bool,
) -> Result<bool, String> {
    let should_stop = handle_bridge_posts_page(&app, state.inner(), None, &posts, has_more);
    Ok(should_stop)
}

#[tauri::command]
pub fn bridge_report_posts_done(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    if let Ok(mut sess) = state.bridge_session.lock() {
        sess.posts_done = true;
    }
    state.bridge_notify.notify_waiters();
    Ok(())
}

#[tauri::command]
pub async fn bridge_report_captcha(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    reason: String,
) -> Result<(), String> {
    state.trigger_captcha_pause(&app, &reason);
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatorLedgerResp {
    pub folder_name: String,
    pub ledger_file_name: String,
    pub entries: Vec<CreatorLedgerEntry>,
}

/// 读取（或从磁盘补齐）单个博主文件夹下的 `已下载记录.csv`
#[tauri::command]
pub async fn get_creator_ledger(
    state: State<'_, Arc<AppState>>,
    creator_id: i64,
    sync: bool,
) -> Result<CreatorLedgerResp, String> {
    let settings = state.db.get_settings().map_err(|e| e.to_string())?;
    let dl_dir = PathBuf::from(settings.download_dir);
    let state_clone = state.inner().clone();
    let (folder_name, entries) = tokio::task::spawn_blocking(move || {
        douyin_core::creator_ledger::get_creator_ledger_entries(
            &dl_dir,
            &state_clone.db,
            creator_id,
            sync,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    Ok(CreatorLedgerResp {
        folder_name,
        ledger_file_name: douyin_core::creator_ledger::LEDGER_FILE_NAME.to_string(),
        entries,
    })
}

/// 一键同步/生成全部博主文件夹下的 `已下载记录.csv`
#[tauri::command]
pub async fn sync_all_creator_ledgers(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<CreatorLedgerSyncResult, String> {
    let settings = state.db.get_settings().map_err(|e| e.to_string())?;
    let dl_dir = PathBuf::from(settings.download_dir);
    let state_clone = state.inner().clone();
    let res = tokio::task::spawn_blocking(move || {
        douyin_core::creator_ledger::sync_all_creators_ledgers(&dl_dir, &state_clone.db)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    state.db.add_log(
        "info",
        &format!(
            "已同步全部博主已下载记录表：更新 {} 个目录，共记录 {} 条作品（新增补录 {} 条）",
            res.synced_folders, res.total_entries, res.added_entries
        ),
    );
    let _ = app.emit("creators-updated", ());
    Ok(res)
}

/// 从单个博主的 `已下载记录.csv` 移出一条记录
#[tauri::command]
pub async fn remove_creator_ledger_entry(
    state: State<'_, Arc<AppState>>,
    creator_id: i64,
    aweme_id: String,
    normalized_title: String,
) -> Result<usize, String> {
    let settings = state.db.get_settings().map_err(|e| e.to_string())?;
    let dl_dir = PathBuf::from(settings.download_dir);
    let state_clone = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        douyin_core::creator_ledger::remove_creator_ledger_entry(
            &dl_dir,
            &state_clone.db,
            creator_id,
            &aweme_id,
            &normalized_title,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// 手动启动后台重复检测任务（复用统一进度条与停止控制）
#[tauri::command]
pub async fn scan_duplicates(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    if !spawn_dedup_scan(app, state.inner().clone()) {
        return Err("当前已有同步或检测任务正在运行，请等待完成后再试".to_string());
    }
    Ok(())
}

/// 获取最近一次重复检测结果报告
#[tauri::command]
pub fn get_dedup_report(state: State<'_, Arc<AppState>>) -> Option<DedupScanReport> {
    state.last_dedup_report.lock().ok().and_then(|g| g.clone())
}

/// 确认执行重复文件清理（只保留每组一份/一套）
#[tauri::command]
pub async fn clean_duplicates(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    rel_paths: Vec<String>,
) -> Result<DedupCleanResult, String> {
    let settings = state.db.get_settings().map_err(|e| e.to_string())?;
    let dl_dir = PathBuf::from(settings.download_dir);
    let state_clone = state.inner().clone();
    let res = tokio::task::spawn_blocking(move || {
        douyin_core::dedup::execute_dedup_clean(&dl_dir, &state_clone.db, &rel_paths)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if let Ok(mut guard) = state.last_dedup_report.lock() {
        *guard = None;
    }
    state.db.add_log(
        "info",
        &format!(
            "去重清理完成：已删除 {} 个重复文件，释放 {:.2} MB 空间（保留每组唯一一份/一套）",
            res.deleted_files,
            res.reclaimed_bytes as f64 / (1024.0 * 1024.0)
        ),
    );
    let _ = app.emit("creators-updated", ());
    Ok(res)
}
