use crate::douyin_bridge::{ensure_bridge_window, extract_bridge_cookie, has_login_cookie};
use crate::models::{
    Account, AppSettings, BridgeFollowingItem, BridgePostItem, CreatorWithAccounts, LogEntry,
    LoginProfile, MergeResult, SyncSnapshot,
};
use crate::scheduler::{handle_bridge_posts_page, spawn_creator_sync, spawn_full_sync, AppState};
use chrono::{Duration as ChronoDuration, Local};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_opener::OpenerExt;

/// 检测内置 WebView2 中的抖音 Cookie，若已登录则立即更新并通知前端
pub fn sync_login_state_from_cookies(app: &AppHandle, state: &Arc<AppState>) -> Result<LoginProfile, String> {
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
    let _ = app.emit("login-updated", profile.clone());
    Ok(profile)
}

/// 打开内置抖音 WebView2 扫码登录/查看窗口
/// 注意：Windows 下创建 WebView2 窗口必须在非主线程（async command）中调用，避免主线程消息循环死锁
#[tauri::command]
pub async fn open_douyin_login_window(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    ensure_bridge_window(&app, true).map_err(|e| e.to_string())?;

    // 后台轮询检测扫码登录 Cookie（每 2 秒一次，最多 5 分钟），扫完码主界面自动响应并自动收起扫码窗口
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

/// 隐藏内置抖音窗口（保持后台登录态）
#[tauri::command]
pub async fn hide_douyin_window(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window(crate::douyin_bridge::BRIDGE_WINDOW_LABEL) {
        let _ = win.hide();
    }
    Ok(())
}

/// 获取当前登录信息
#[tauri::command]
pub fn get_login_profile(state: State<'_, Arc<AppState>>) -> Result<LoginProfile, String> {
    state.db.get_login_profile().map_err(|e| e.to_string())
}

/// 退出登录状态记录（不删除本地已下载视频）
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
    let _ = app.emit("login-updated", empty);
    Ok(())
}

/// 获取软件设置
#[tauri::command]
pub fn get_settings(state: State<'_, Arc<AppState>>) -> Result<AppSettings, String> {
    state.db.get_settings().map_err(|e| e.to_string())
}

/// 保存软件设置（含下载目录、24小时周期、开机自启）
#[tauri::command]
pub fn save_settings(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    settings: AppSettings,
) -> Result<(), String> {
    // 应用开机自启开关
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

    // 更新下次定时巡检时间
    if settings.auto_sync_enabled {
        let next = Local::now() + ChronoDuration::hours(settings.sync_interval_hours as i64);
        if let Ok(mut guard) = state.next_run_time.lock() {
            *guard = Some(next);
        }
        state.update_snapshot(&app, |s| {
            s.next_scheduled_at = Some(next.format("%Y-%m-%d %H:%M:%S").to_string());
        });
    } else {
        if let Ok(mut guard) = state.next_run_time.lock() {
            *guard = None;
        }
        state.update_snapshot(&app, |s| {
            s.next_scheduled_at = None;
        });
    }

    state.db.add_log("info", "软件设置已保存");
    Ok(())
}

/// 在资源管理器中打开下载根目录或指定博主文件夹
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

/// 获取活跃创作者列表（含名下绑定的大小号）
#[tauri::command]
pub fn list_creators(state: State<'_, Arc<AppState>>) -> Result<Vec<CreatorWithAccounts>, String> {
    state.db.list_active_creators().map_err(|e| e.to_string())
}

/// 合并多个创作者（大小号绑定到同一个文件夹，自动迁移历史文件；若后台空闲则立即同步该博主名下未下载的小号）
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
    let _ = app.emit("creators-updated", ());

    // 若已登录且当前空闲，自动开始扫描并下载合并进来的小号作品
    if !state.is_running.load(Ordering::SeqCst)
        && state.db.get_login_profile().map(|p| p.logged_in).unwrap_or(false)
    {
        spawn_creator_sync(app, state.inner().clone(), res.target_creator_id);
    }

    Ok(res)
}

/// 将小号从当前博主解绑拆分为独立博主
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
    let _ = app.emit("creators-updated", ());
    Ok(new_id)
}

/// 修改博主名称/文件夹名/是否启用同步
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
    let _ = app.emit("creators-updated", ());
    Ok(())
}

/// 手动添加未关注的小号并绑定到指定博主（支持直接粘贴抖音主页链接或 sec_uid；若后台空闲则立即自动下载）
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
    let _ = app.emit("creators-updated", ());

    if !state.is_running.load(Ordering::SeqCst)
        && state.db.get_login_profile().map(|p| p.logged_in).unwrap_or(false)
    {
        spawn_creator_sync(app, state.inner().clone(), acc.creator_id);
    }

    Ok(acc)
}

/// 单独立即同步指定博主（包含其名下绑定的全部大小号）
#[tauri::command]
pub async fn sync_creator_now(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    creator_id: i64,
) -> Result<(), String> {
    if state.is_running.load(Ordering::SeqCst) {
        return Err("当前已有同步任务正在运行中".to_string());
    }
    if !state.db.get_login_profile().map(|p| p.logged_in).unwrap_or(false) {
        return Err("请先在账号登录页扫码登录抖音账号".to_string());
    }
    spawn_creator_sync(app, state.inner().clone(), creator_id);
    Ok(())
}

/// 移除某个账号出同步清单（保留本地已下载文件）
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
    let _ = app.emit("creators-updated", ());
    Ok(())
}

/// 立即开始一轮同步（async command，避免在 UI 主线程同步触发窗口操作）
#[tauri::command]
pub async fn start_sync_now(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    if state.is_running.load(Ordering::SeqCst) {
        return Err("同步任务已在运行中".to_string());
    }
    spawn_full_sync(app, state.inner().clone());
    Ok(())
}

/// 停止当前同步任务
#[tauri::command]
pub async fn stop_sync(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.cancel_flag.store(true, Ordering::SeqCst);
    state.waiting_captcha.store(false, Ordering::SeqCst);
    let _ = crate::douyin_bridge::eval_bridge(
        &app,
        "window.__DY_ABORT_ALL__ = true; window.__DY_ABORT_POSTS__ = true;",
    );
    state.captcha_notify.notify_waiters();
    state.bridge_notify.notify_waiters();
    state.update_snapshot(&app, |s| {
        s.message = "正在安全停止当前任务（已保留断点文件）...".to_string();
    });
    Ok(())
}

/// 验证码处理完毕后继续任务
#[tauri::command]
pub fn resume_after_captcha(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.resume_from_captcha(&app);
    Ok(())
}

/// 将失败作品重置为待下载
#[tauri::command]
pub fn retry_failed_works(state: State<'_, Arc<AppState>>) -> Result<usize, String> {
    let count = state.db.retry_failed_works().map_err(|e| e.to_string())?;
    state
        .db
        .add_log("info", &format!("已将 {} 条失败作品重新加入下载队列", count));
    Ok(count)
}

/// 获取当前同步状态快照
#[tauri::command]
pub fn get_sync_status(state: State<'_, Arc<AppState>>) -> SyncSnapshot {
    state.get_snapshot()
}

/// 获取运行日志
#[tauri::command]
pub fn get_logs(state: State<'_, Arc<AppState>>, limit: Option<i64>) -> Result<Vec<LogEntry>, String> {
    state
        .db
        .get_logs(limit.unwrap_or(100))
        .map_err(|e| e.to_string())
}

// ================= 以下为内置 WebView 桥接专用上报命令 =================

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
    state
        .db
        .add_log("info", &format!("已检测到抖音登录账号：{}", nickname));
    let _ = app.emit("login-updated", profile);
    Ok(())
}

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

/// 从用户输入的抖音主页 URL、手机分享短链文案（如 `v.douyin.com/...`）或纯 `sec_uid` 中解析出真实 `sec_uid`
async fn resolve_sec_uid_from_input(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(id) = try_extract_user_path_sec_uid(trimmed) {
        return Ok(id);
    }

    // 检查是否包含 http(s):// 短链（例如手机端复制的分享口令包含 https://v.douyin.com/xxx/）
    if let Some(http_pos) = trimmed.find("http://").or_else(|| trimmed.find("https://")) {
        let url_candidate: String = trimmed[http_pos..]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '”' && *c != '"' && *c != '】')
            .collect();
        if let Ok(client) = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(5))
            .timeout(std::time::Duration::from_secs(10))
            .build()
        {
            if let Ok(resp) = client.get(&url_candidate).send().await {
                let final_url = resp.url().as_str();
                if let Some(id) = try_extract_user_path_sec_uid(final_url) {
                    return Ok(id);
                }
            }
        }
    }

    if trimmed.starts_with("MS4wLjAB") && !trimmed.contains('/') && !trimmed.contains(' ') {
        return Ok(trimmed.to_string());
    }

    Err("无法从输入内容中识别抖音用户主页链接或 sec_uid，请粘贴博主主页 URL（如 https://www.douyin.com/user/MS4wLjAB... 或手机主页分享链接）".to_string())
}

fn try_extract_user_path_sec_uid(text: &str) -> Option<String> {
    let pos = text.find("/user/")?;
    let rest = &text[pos + 6..];
    let clean = rest
        .split(['?', '#', '/', ' ', '"', '\''])
        .next()
        .unwrap_or(rest)
        .trim();
    if !clean.is_empty() && clean != "self" {
        Some(clean.to_string())
    } else {
        None
    }
}
