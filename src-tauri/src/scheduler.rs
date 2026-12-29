use crate::douyin_bridge::{ensure_bridge_window, eval_bridge, extract_bridge_cookie};
use anyhow::Result;
use chrono::Local;
use douyin_core::config_sync;
use douyin_core::creator_ledger::CreatorLedger;
use douyin_core::db::Database;
use douyin_core::downloader::MediaDownloader;
use douyin_core::models::{
    Account, BridgeFollowingItem, BridgePostItem, Creator, DedupScanReport, SyncSnapshot,
    WorkStatus,
};
use douyin_core::schedule_calc::compute_next_scheduled_time;
use futures_util::future::join_all;
use rand::Rng;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::Notify;

/// RAII 任务锁守卫：无论任务正常返回、出错或 panic，都保证释放 `is_running` 防止永久锁死
struct RunningGuard(Arc<AtomicBool>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 单账号作品扫描会话上下文（通过唯一 req_id 隔离不同账号的异步分页消息，防止大小号连续扫描串台）
#[derive(Clone, Debug)]
pub struct ActivePostScan {
    pub req_id: u64,
    pub sec_uid: String,
    pub fallback_creator_id: i64,
    pub can_early_stop: bool,
    pub had_error: bool,
    pub pages_fetched: usize,
}

/// WebView 采集与后端同步引擎之间的状态协调器
#[derive(Default)]
pub struct BridgeSession {
    /// 正在采集关注列表
    pub collecting_followings: bool,
    pub followings_buffer: Vec<BridgeFollowingItem>,
    pub followings_done: bool,
    pub followings_exhausted: bool,

    /// 递增请求序号与当前正在采集的账号上下文
    pub next_req_id: u64,
    pub active_post_account: Option<ActivePostScan>,
    pub posts_done: bool,
}

/// 全局应用共享状态
pub struct AppState {
    pub db: Arc<Database>,
    pub default_config_path: PathBuf,
    pub snapshot: Arc<Mutex<SyncSnapshot>>,
    pub bridge_session: Arc<Mutex<BridgeSession>>,
    pub bridge_notify: Arc<Notify>,
    pub captcha_notify: Arc<Notify>,
    pub bridge_ready: Arc<AtomicBool>,
    pub is_running: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    pub waiting_captcha: Arc<AtomicBool>,
    pub next_run_time: Arc<Mutex<Option<chrono::DateTime<Local>>>>,
    pub last_dedup_report: Arc<Mutex<Option<DedupScanReport>>>,
}

impl AppState {
    pub fn new(db: Database, default_config_path: PathBuf) -> Self {
        Self {
            db: Arc::new(db),
            default_config_path,
            snapshot: Arc::new(Mutex::new(SyncSnapshot::default())),
            bridge_session: Arc::new(Mutex::new(BridgeSession::default())),
            bridge_notify: Arc::new(Notify::new()),
            captcha_notify: Arc::new(Notify::new()),
            bridge_ready: Arc::new(AtomicBool::new(false)),
            is_running: Arc::new(AtomicBool::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            waiting_captcha: Arc::new(AtomicBool::new(false)),
            next_run_time: Arc::new(Mutex::new(None)),
            last_dedup_report: Arc::new(Mutex::new(None)),
        }
    }

    /// 自动将当前配置、登录态与大小号分组写入本地 `config.json`（及可选同步路径）
    pub fn persist_config_backup(&self) {
        config_sync::auto_save_config(&self.db, &self.default_config_path);
    }

    /// 按当前定时规则重算下一次触发时间并通知前端
    pub fn refresh_next_schedule(&self, app: &AppHandle) -> Option<String> {
        let next = self
            .db
            .get_settings()
            .ok()
            .and_then(|s| compute_next_scheduled_time(Local::now(), &s));
        if let Ok(mut guard) = self.next_run_time.lock() {
            *guard = next;
        }
        let next_str = next.map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string());
        self.update_snapshot(app, |s| {
            s.next_scheduled_at = next_str.clone();
        });
        next_str
    }

    pub fn update_snapshot<F>(&self, app: &AppHandle, updater: F)
    where
        F: FnOnce(&mut SyncSnapshot),
    {
        if let Ok(mut guard) = self.snapshot.lock() {
            updater(&mut guard);
            let cloned = guard.clone();
            drop(guard);
            let _ = app.emit("sync-status", cloned);
        }
    }

    pub fn get_snapshot(&self) -> SyncSnapshot {
        self.snapshot
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// 触发验证码暂停：前置抖音窗口 + 发 Windows 系统通知
    pub fn trigger_captcha_pause(&self, app: &AppHandle, reason: &str) {
        self.waiting_captcha.store(true, Ordering::SeqCst);
        self.db.add_log("warn", reason);
        let _ = ensure_bridge_window(app, true);
        self.update_snapshot(app, |s| {
            s.phase = "waiting_captcha".to_string();
            s.message = reason.to_string();
            s.captcha_required = true;
        });
        let _ = app
            .notification()
            .builder()
            .title("抖音下载器需要验证")
            .body(reason)
            .show();
    }

    /// 用户完成人工验证后恢复同步
    pub fn resume_from_captcha(&self, app: &AppHandle) {
        self.waiting_captcha.store(false, Ordering::SeqCst);
        let _ = eval_bridge(app, "window.__DY_PAUSED_BY_CAPTCHA__ = false;");
        self.update_snapshot(app, |s| {
            s.captcha_required = false;
            if s.phase == "waiting_captcha" {
                s.phase = "scanning_posts".to_string();
                s.message = "验证已完成，正在恢复同步...".to_string();
            }
        });
        self.captcha_notify.notify_waiters();
    }
}

/// 启动后台定时巡检循环（支持每天定时 HH:MM 以及从 HH:MM 起每隔 1/2/3/4/6/12/24 小时）
pub fn start_background_scheduler(app: AppHandle, state: Arc<AppState>) {
    tauri::async_runtime::spawn(async move {
        let _ = state.refresh_next_schedule(&app);

        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;

            let settings = match state.db.get_settings() {
                Ok(s) => s,
                Err(_) => continue,
            };
            if !settings.auto_sync_enabled {
                let had_next = state.get_snapshot().next_scheduled_at.is_some();
                if had_next {
                    if let Ok(mut g) = state.next_run_time.lock() {
                        *g = None;
                    }
                    state.update_snapshot(&app, |s| {
                        s.next_scheduled_at = None;
                    });
                }
                continue;
            }

            let next_opt = state.next_run_time.lock().ok().and_then(|g| *g);
            if next_opt.is_none() {
                let _ = state.refresh_next_schedule(&app);
            }

            let due = state
                .next_run_time
                .lock()
                .ok()
                .and_then(|g| *g)
                .map(|t| Local::now() >= t)
                .unwrap_or(false);

            if due && !state.is_running.load(Ordering::SeqCst) {
                let profile = state.db.get_login_profile().unwrap_or_default();
                if profile.logged_in {
                    state
                        .db
                        .add_log("info", "到达定时巡检时间，自动开始同步关注与作品");
                    spawn_full_sync(app.clone(), state.clone());
                } else {
                    state
                        .db
                        .add_log("warn", "到达定时巡检时间，但尚未登录抖音账号，已跳过本次巡检");
                    let _ = state.refresh_next_schedule(&app);
                }
            }
        }
    });
}

/// 异步触发【单个指定博主（含其名下绑定的全部大小号）】的立即扫描与下载
pub fn spawn_creator_sync(app: AppHandle, state: Arc<AppState>, creator_id: i64) {
    if state
        .is_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    state.cancel_flag.store(false, Ordering::SeqCst);
    state.waiting_captcha.store(false, Ordering::SeqCst);

    tauri::async_runtime::spawn(async move {
        let _guard = RunningGuard(state.is_running.clone());
        let res = run_single_creator_pipeline(&app, &state, creator_id).await;
        match res {
            Ok(()) => {
                let msg = if state.cancel_flag.load(Ordering::SeqCst) {
                    "单博主同步已手动停止".to_string()
                } else {
                    "该博主（含绑定的大小号）同步与下载已完成".to_string()
                };
                state.db.add_log("info", &msg);
                state.update_snapshot(&app, |s| {
                    s.phase = "idle".to_string();
                    s.message = msg;
                    s.current_creator_name = None;
                    s.current_creator_completed_works = 0;
                    s.current_creator_total_works = 0;
                    s.current_work_title = None;
                    s.current_file_progress = 0.0;
                    s.current_speed_bps = 0;
                });
            }
            Err(e) => {
                let err_msg = format!("单博主同步中断: {}", e);
                state.db.add_log("error", &err_msg);
                state.update_snapshot(&app, |s| {
                    s.phase = "error".to_string();
                    s.message = err_msg;
                    s.current_speed_bps = 0;
                });
            }
        }
        state.is_running.store(false, Ordering::SeqCst);
        state.persist_config_backup();
        let _ = app.emit("creators-updated", ());
    });
}

async fn ensure_silent_bridge_ready(app: &AppHandle, state: &Arc<AppState>) -> Result<()> {
    ensure_bridge_window(app, false)?;
    let _ = tokio::time::timeout(Duration::from_secs(20), async {
        while !state.bridge_ready.load(Ordering::SeqCst)
            && !state.cancel_flag.load(Ordering::SeqCst)
        {
            tokio::select! {
                _ = state.bridge_notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_millis(500)) => {},
            }
        }
    })
    .await;
    if let Ok(cookie) = extract_bridge_cookie(app) {
        if !cookie.is_empty() {
            let _ = state.db.save_cookie(&cookie);
        }
    }
    Ok(())
}

async fn run_single_creator_pipeline(
    app: &AppHandle,
    state: &Arc<AppState>,
    creator_id: i64,
) -> Result<()> {
    let settings = state.db.get_settings()?;
    let download_root = PathBuf::from(&settings.download_dir);
    tokio::fs::create_dir_all(&download_root).await?;
    let _ = state.db.reset_interrupted_downloads();

    let group = state.db.list_syncable_accounts_for_creator(creator_id)?;
    if group.is_empty() {
        return Ok(());
    }

    state.update_snapshot(app, |s| {
        s.phase = "scanning_posts".to_string();
        s.session_downloaded = 0;
        s.session_failed = 0;
        s.scanned_accounts = 0;
        s.total_accounts = group.len();
        s.captcha_required = false;
        s.message = format!("正在准备同步博主「{}」及其绑定账号...", group[0].1.display_name);
    });

    ensure_silent_bridge_ready(app, state).await?;
    let downloader = MediaDownloader::new()?;

    let mut idx = 0usize;
    for (account, creator) in &group {
        if state.cancel_flag.load(Ordering::SeqCst) {
            break;
        }
        idx += 1;
        scan_single_account(app, state, account, creator, idx, group.len()).await;
    }

    if !state.cancel_flag.load(Ordering::SeqCst) {
        let cur_settings = state.db.get_settings().unwrap_or(settings);
        let creator_name = &group[0].1.display_name;
        let (done_cnt, pending_cnt, total_cnt) = state
            .db
            .get_creator_work_counts(creator_id)
            .unwrap_or((0, 0, 0));
        state.update_snapshot(app, |s| {
            s.current_creator_completed_works = done_cnt;
            s.current_creator_total_works = total_cnt;
        });
        if pending_cnt > 0 {
            state.db.add_log(
                "info",
                &format!(
                    "发现博主「{}」，有待下载视频 {} 条已加入队列",
                    creator_name, pending_cnt
                ),
            );
            let _ = app.emit("creators-updated", ());
            let cookie = state.db.get_cookie().unwrap_or_default();
            download_creator_works(
                app,
                state,
                &downloader,
                creator_id,
                &download_root,
                &cookie,
                cur_settings.concurrent_downloads.clamp(1, 16),
                cur_settings.download_threads.clamp(1, 32),
                cur_settings.download_delay_sec,
            )
            .await;
        }
    }

    Ok(())
}

/// 触发后台重复检测任务（桌面端复用统一进度条、当前目录进度与停止控制）
pub fn spawn_dedup_scan(app: AppHandle, state: Arc<AppState>) -> bool {
    if state
        .is_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    state.cancel_flag.store(false, Ordering::SeqCst);
    if let Ok(mut guard) = state.last_dedup_report.lock() {
        *guard = None;
    }

    state.update_snapshot(&app, |s| {
        s.phase = "dedup_scanning".to_string();
        s.message = "正在准备检测下载目录中的重复视频与图集...".to_string();
        s.current_creator_name = None;
        s.current_creator_completed_works = 0;
        s.current_creator_total_works = 0;
        s.current_work_title = None;
        s.current_file_progress = 0.0;
        s.current_speed_bps = 0;
        s.scanned_accounts = 0;
        s.total_accounts = 0;
        s.captcha_required = false;
    });

    tauri::async_runtime::spawn(async move {
        let _guard = RunningGuard(state.is_running.clone());
        let dl_dir = state
            .db
            .get_settings()
            .map(|s| PathBuf::from(s.download_dir))
            .unwrap_or_else(|_| douyin_core::naming::default_download_dir());
        let db = state.db.clone();
        let cancel_flag = state.cancel_flag.clone();
        let app_for_cb = app.clone();
        let state_for_cb = state.clone();

        let join_res = tokio::task::spawn_blocking(move || {
            douyin_core::dedup::scan_duplicates_with_progress(&dl_dir, &db, &cancel_flag, |p| {
                state_for_cb.update_snapshot(&app_for_cb, |s| {
                    s.phase = "dedup_scanning".to_string();
                    s.current_creator_name = Some(p.folder_name.clone());
                    s.scanned_accounts = p.folder_index;
                    s.total_accounts = p.total_folders;
                    s.current_creator_total_works = p.folder_units;
                    s.current_creator_completed_works = p.found_groups_so_far;
                    s.current_work_title = Some(format!(
                        "累计已检测 {} 份作品 · 发现 {} 组重复",
                        p.scanned_units_total, p.found_groups_so_far
                    ));
                    s.current_file_progress = p.percent;
                    s.message = format!(
                        "[{}/{}] 正在检测「{}」中的重复视频与图集...",
                        p.folder_index, p.total_folders, p.folder_name
                    );
                });
            })
        })
        .await;

        match join_res {
            Ok(Ok(report)) => {
                if state.cancel_flag.load(Ordering::SeqCst) {
                    let msg = "重复检测已手动停止".to_string();
                    state.db.add_log("info", &msg);
                    state.update_snapshot(&app, |s| {
                        s.phase = "idle".to_string();
                        s.message = msg;
                        s.current_creator_name = None;
                        s.current_work_title = None;
                        s.current_file_progress = 0.0;
                    });
                } else {
                    if let Ok(mut guard) = state.last_dedup_report.lock() {
                        *guard = Some(report.clone());
                    }
                    let summary = format!(
                        "重复检测完成：已扫 {} 个目录 / {} 份作品，发现 {} 组重复（{} 个重复文件，可释放 {:.2} MB）",
                        report.scanned_folders,
                        report.scanned_units,
                        report.duplicate_groups.len(),
                        report.total_duplicate_files,
                        report.total_reclaimable_bytes as f64 / (1024.0 * 1024.0)
                    );
                    state.db.add_log("info", &summary);
                    state.update_snapshot(&app, |s| {
                        s.phase = "idle".to_string();
                        s.message = summary;
                        s.current_creator_name = None;
                        s.current_creator_completed_works = 0;
                        s.current_creator_total_works = 0;
                        s.current_work_title = None;
                        s.current_file_progress = 100.0;
                        s.current_speed_bps = 0;
                    });
                    let _ = app.emit("dedup-finished", report);
                }
            }
            Ok(Err(e)) => {
                let err_msg = format!("重复检测失败: {}", e);
                state.db.add_log("error", &err_msg);
                state.update_snapshot(&app, |s| {
                    s.phase = "error".to_string();
                    s.message = err_msg;
                    s.current_file_progress = 0.0;
                });
            }
            Err(e) => {
                let err_msg = format!("重复检测线程异常: {}", e);
                state.db.add_log("error", &err_msg);
                state.update_snapshot(&app, |s| {
                    s.phase = "error".to_string();
                    s.message = err_msg;
                    s.current_file_progress = 0.0;
                });
            }
        }

        state.is_running.store(false, Ordering::SeqCst);
        let _ = app.emit("creators-updated", ());
    });

    true
}

/// 扫描单个抖音号的作品分页并入库
async fn scan_single_account(
    app: &AppHandle,
    state: &Arc<AppState>,
    account: &Account,
    creator: &Creator,
    scanned_idx: usize,
    total_accounts: usize,
) {
    wait_if_captcha(state).await;
    if state.cancel_flag.load(Ordering::SeqCst) {
        return;
    }

    let (init_completed, _, init_total) = state
        .db
        .get_creator_work_counts(creator.id)
        .unwrap_or((0, 0, 0));

    let can_early_stop = state
        .db
        .can_account_incremental_stop(&account.sec_uid)
        .unwrap_or(false);

    state.update_snapshot(app, |s| {
        s.phase = "scanning_posts".to_string();
        s.scanned_accounts = scanned_idx;
        s.total_accounts = total_accounts;
        s.current_creator_name = Some(if creator.display_name == account.nickname {
            creator.display_name.clone()
        } else {
            format!("{} ({})", creator.display_name, account.nickname)
        });
        s.current_creator_completed_works = init_completed;
        s.current_creator_total_works = init_total;
        s.current_work_title = None;
        s.current_file_progress = 0.0;
        s.current_speed_bps = 0;
        s.message = format!(
            "[{}/{}] 正在快速扫描博主「{}」({}) 的作品列表...",
            scanned_idx, total_accounts, creator.display_name, account.nickname
        );
    });

    let req_id = {
        let mut sess = state.bridge_session.lock().unwrap();
        sess.next_req_id = sess.next_req_id.wrapping_add(1).max(1);
        let rid = sess.next_req_id;
        sess.active_post_account = Some(ActivePostScan {
            req_id: rid,
            sec_uid: account.sec_uid.clone(),
            fallback_creator_id: creator.id,
            can_early_stop,
            had_error: false,
            pages_fetched: 0,
        });
        sess.posts_done = false;
        rid
    };

    let escaped_sec_uid = serde_json::to_string(&account.sec_uid).unwrap_or_default();
    let script = format!(
        "window.__dyApiFetchUserPosts && window.__dyApiFetchUserPosts({}, {});",
        escaped_sec_uid, req_id
    );
    if let Err(e) = eval_bridge(app, &script) {
        if let Ok(mut sess) = state.bridge_session.lock() {
            sess.active_post_account = None;
        }
        state
            .db
            .add_log("error", &format!("请求博主 {} 作品列表失败: {}", account.nickname, e));
        return;
    }

    let _ = tokio::time::timeout(Duration::from_secs(900), async {
        loop {
            wait_if_captcha(state).await;
            if state.cancel_flag.load(Ordering::SeqCst) {
                break;
            }
            let done = state
                .bridge_session
                .lock()
                .map(|s| s.posts_done)
                .unwrap_or(true);
            if done {
                break;
            }
            tokio::select! {
                _ = state.bridge_notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }
    })
    .await;

    let (had_error, pages_fetched) = {
        let mut sess = state.bridge_session.lock().unwrap();
        let res = sess
            .active_post_account
            .as_ref()
            .map(|a| (a.had_error, a.pages_fetched))
            .unwrap_or((true, 0));
        sess.active_post_account = None;
        res
    };

    if !state.cancel_flag.load(Ordering::SeqCst) && !had_error && pages_fetched > 0 {
        let _ = state.db.mark_account_synced(&account.sec_uid, true);
    }
}

/// 异步触发一次完整的“关注同步 -> 按博主动态分组扫描全部大小号 -> 按博主顺序下载”流程
pub fn spawn_full_sync(app: AppHandle, state: Arc<AppState>) {
    if state
        .is_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    state.cancel_flag.store(false, Ordering::SeqCst);
    state.waiting_captcha.store(false, Ordering::SeqCst);

    tauri::async_runtime::spawn(async move {
        let _guard = RunningGuard(state.is_running.clone());
        let res = run_full_sync_pipeline(&app, &state).await;

        let finished_str = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let next_str = state.refresh_next_schedule(&app);

        match res {
            Ok(()) => {
                let msg = if state.cancel_flag.load(Ordering::SeqCst) {
                    "同步已手动停止".to_string()
                } else {
                    "本轮同步与下载已完成".to_string()
                };
                state.db.add_log("info", &msg);
                state.update_snapshot(&app, |s| {
                    s.phase = "idle".to_string();
                    s.message = msg.clone();
                    s.current_creator_name = None;
                    s.current_creator_completed_works = 0;
                    s.current_creator_total_works = 0;
                    s.current_work_title = None;
                    s.current_file_progress = 0.0;
                    s.current_speed_bps = 0;
                    s.last_finished_at = Some(finished_str);
                    s.next_scheduled_at = next_str;
                });
                let _ = app
                    .notification()
                    .builder()
                    .title("抖音关注自动下载器")
                    .body(msg)
                    .show();
            }
            Err(e) => {
                let err_msg = format!("同步中断: {}", e);
                state.db.add_log("error", &err_msg);
                state.update_snapshot(&app, |s| {
                    s.phase = "error".to_string();
                    s.message = err_msg;
                    s.current_speed_bps = 0;
                    s.next_scheduled_at = next_str;
                });
            }
        }

        state.is_running.store(false, Ordering::SeqCst);
        state.persist_config_backup();
        let _ = app.emit("creators-updated", ());
    });
}

async fn wait_if_captcha(state: &AppState) {
    while state.waiting_captcha.load(Ordering::SeqCst) && !state.cancel_flag.load(Ordering::SeqCst) {
        state.captcha_notify.notified().await;
    }
}

async fn run_full_sync_pipeline(app: &AppHandle, state: &Arc<AppState>) -> Result<()> {
    let settings = state.db.get_settings()?;
    let download_root = PathBuf::from(&settings.download_dir);
    tokio::fs::create_dir_all(&download_root).await?;

    // 将上一轮中断遗留的 downloading 状态恢复为 pending
    let _ = state.db.reset_interrupted_downloads();

    state.update_snapshot(app, |s| {
        s.phase = "syncing_followings".to_string();
        s.message = "正在后台静默同步关注列表...".to_string();
        s.session_downloaded = 0;
        s.session_failed = 0;
        s.scanned_accounts = 0;
        s.total_accounts = 0;
        s.captcha_required = false;
    });

    // 全程后台静默运行（show = false），绝不弹出个人主页窗口！
    ensure_bridge_window(app, false)?;

    // 等待后台同源环境加载完成（通常 1~3 秒，最长等待 20 秒）
    let _ = tokio::time::timeout(Duration::from_secs(20), async {
        while !state.bridge_ready.load(Ordering::SeqCst)
            && !state.cancel_flag.load(Ordering::SeqCst)
        {
            tokio::select! {
                _ = state.bridge_notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_millis(500)) => {},
            }
        }
    })
    .await;

    if let Ok(cookie) = extract_bridge_cookie(app) {
        if !cookie.is_empty() {
            let _ = state.db.save_cookie(&cookie);
        }
    }

    // ========= 阶段 1：纯后台 API 分页拉取全部关注列表 =========
    {
        let mut sess = state.bridge_session.lock().unwrap();
        sess.collecting_followings = true;
        sess.followings_buffer.clear();
        sess.followings_done = false;
        sess.followings_exhausted = false;
    }

    eval_bridge(
        app,
        "window.__dyApiFetchFollowings && window.__dyApiFetchFollowings();",
    )?;

    let wait_followings = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            wait_if_captcha(state).await;
            if state.cancel_flag.load(Ordering::SeqCst) {
                break;
            }
            let done = state
                .bridge_session
                .lock()
                .map(|s| s.followings_done)
                .unwrap_or(true);
            if done {
                break;
            }
            tokio::select! {
                _ = state.bridge_notify.notified() => {},
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }
    })
    .await;

    let (collected_followings, is_complete) = {
        let mut sess = state.bridge_session.lock().unwrap();
        sess.collecting_followings = false;
        (
            std::mem::take(&mut sess.followings_buffer),
            sess.followings_exhausted && !state.cancel_flag.load(Ordering::SeqCst),
        )
    };

    if wait_followings.is_err() {
        state
            .db
            .add_log("warn", "关注列表采集超时，将基于已获取的数据继续");
    }

    if !collected_followings.is_empty() {
        let (added, removed) = state
            .db
            .reconcile_followings(&collected_followings, is_complete)?;
        state.db.add_log(
            "info",
            &format!(
                "关注列表同步完成：共 {} 位关注者（新增/恢复 {} 位，取关移出 {} 位，本地文件已保留）",
                collected_followings.len(),
                added,
                removed
            ),
        );
        let _ = app.emit("creators-updated", ());
    } else {
        state
            .db
            .add_log("warn", "未捕获到新的关注列表响应，将直接扫描当前清单中的博主");
    }

    if state.cancel_flag.load(Ordering::SeqCst) {
        return Ok(());
    }

    // ========= 阶段 2：动态实时按博主顺序扫描（支持运行中途随时合并/新增小号） =========
    let downloader = MediaDownloader::new()?;
    let mut visited_sec_uids: HashSet<String> = HashSet::new();

    loop {
        wait_if_captcha(state).await;
        if state.cancel_flag.load(Ordering::SeqCst) {
            break;
        }

        // 每一轮都实时从数据库读取最新的账号与博主归属关系（运行中途合并或绑定小号立即生效！）
        let live_accounts = state.db.list_syncable_accounts()?;
        let total_accounts = live_accounts.len();

        let Some((first_acc, current_creator)) = live_accounts
            .iter()
            .find(|(a, _)| !visited_sec_uids.contains(&a.sec_uid))
            .cloned()
        else {
            break;
        };

        // 收集当前这同一个博主名下所有尚未扫描的大小号，一次性全部扫完后再一起下载
        let creator_accounts: Vec<(Account, Creator)> = live_accounts
            .into_iter()
            .filter(|(a, c)| c.id == current_creator.id && !visited_sec_uids.contains(&a.sec_uid))
            .collect();

        let _ = first_acc;
        for (acc, cr) in &creator_accounts {
            if state.cancel_flag.load(Ordering::SeqCst) {
                break;
            }
            visited_sec_uids.insert(acc.sec_uid.clone());
            // 扫描前再次确认该账号最新所属的 creator（防扫描前一秒刚被合并）
            let latest_creator_id = state
                .db
                .get_account_by_sec_uid(&acc.sec_uid)
                .ok()
                .flatten()
                .map(|a| a.creator_id)
                .unwrap_or(cr.id);
            let mut effective_cr = cr.clone();
            effective_cr.id = latest_creator_id;

            scan_single_account(
                app,
                state,
                acc,
                &effective_cr,
                visited_sec_uids.len(),
                total_accounts,
            )
            .await;
        }

        if state.cancel_flag.load(Ordering::SeqCst) {
            break;
        }

        // 重新获取该账号最终所属的 creator_id（兼容扫描期间发生的合并）
        let final_creator_id = creator_accounts
            .first()
            .and_then(|(a, _)| state.db.get_account_by_sec_uid(&a.sec_uid).ok().flatten())
            .map(|a| a.creator_id)
            .unwrap_or(current_creator.id);

        let cur_settings = state.db.get_settings().unwrap_or_else(|_| settings.clone());
        let concurrent_downloads = cur_settings.concurrent_downloads.clamp(1, 16);
        let download_threads = cur_settings.download_threads.clamp(1, 32);

        let (done_cnt, pending_cnt, total_cnt) = state
            .db
            .get_creator_work_counts(final_creator_id)
            .unwrap_or((0, 0, 0));
        state.update_snapshot(app, |s| {
            s.current_creator_completed_works = done_cnt;
            s.current_creator_total_works = total_cnt;
        });

        if pending_cnt > 0 {
            state.db.add_log(
                "info",
                &format!(
                    "发现博主「{}」，有待下载视频 {} 条已加入队列",
                    current_creator.display_name, pending_cnt
                ),
            );
            let _ = app.emit("creators-updated", ());

            if let Ok(cookie) = extract_bridge_cookie(app) {
                if !cookie.is_empty() {
                    let _ = state.db.save_cookie(&cookie);
                }
            }
            let cookie = state.db.get_cookie().unwrap_or_default();

            download_creator_works(
                app,
                state,
                &downloader,
                final_creator_id,
                &download_root,
                &cookie,
                concurrent_downloads,
                download_threads,
                cur_settings.download_delay_sec,
            )
            .await;
        }

        let _ = app.emit("creators-updated", ());

        // 博主之间的防风控冷却
        if visited_sec_uids.len() < total_accounts && !state.cancel_flag.load(Ordering::SeqCst) {
            let delay_s = if pending_cnt == 0 {
                1
            } else {
                let min_s = cur_settings.account_delay_min_sec.max(1);
                let max_s = cur_settings.account_delay_max_sec.max(min_s);
                rand::thread_rng().gen_range(min_s..=max_s)
            };
            if delay_s > 1 {
                state.update_snapshot(app, |s| {
                    s.message = format!("当前博主已下完，冷却 {} 秒后处理下一个博主...", delay_s);
                });
            }
            for _ in 0..delay_s {
                if state.cancel_flag.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }

    // 兜底检查是否还有其他历史遗留待下载的博主，同样严格按博主顺序逐个清空
    if !state.cancel_flag.load(Ordering::SeqCst) {
        if let Ok(rem_creator_ids) = state.db.list_creator_ids_with_pending_works() {
            let cookie = state.db.get_cookie().unwrap_or_default();
            let cur_settings = state.db.get_settings().unwrap_or(settings);
            for cid in rem_creator_ids {
                if state.cancel_flag.load(Ordering::SeqCst) {
                    break;
                }
                download_creator_works(
                    app,
                    state,
                    &downloader,
                    cid,
                    &download_root,
                    &cookie,
                    cur_settings.concurrent_downloads.clamp(1, 16),
                    cur_settings.download_threads.clamp(1, 32),
                    cur_settings.download_delay_sec,
                )
                .await;
                let _ = app.emit("creators-updated", ());
            }
        }
    }

    Ok(())
}

/// 严格下载【单个指定博主】名下的全部待下载作品（支持配置同时下载视频数与单视频分块线程数）
async fn download_creator_works(
    app: &AppHandle,
    state: &Arc<AppState>,
    downloader: &MediaDownloader,
    creator_id: i64,
    download_root: &PathBuf,
    cookie: &str,
    concurrent_downloads: usize,
    download_threads: usize,
    download_delay_sec: u64,
) {
    // 进入该博主下载前，加载并同步其文件夹下的 `已下载记录.csv` 与本地既有/剪辑文件名索引
    let creator_ledger: Arc<Mutex<Option<CreatorLedger>>> = {
        let loaded = state
            .db
            .get_creator_by_id(creator_id)
            .ok()
            .flatten()
            .and_then(|cr| {
                let works = state
                    .db
                    .list_completed_works_for_creator(creator_id)
                    .unwrap_or_default();
                let dir = download_root.join(&cr.folder_name);
                CreatorLedger::load_and_sync(&dir, &works).ok()
            });
        Arc::new(Mutex::new(loaded))
    };

    let worker_count = concurrent_downloads.clamp(1, 16);
    // 用于汇总当前博主多个并发下载协程的实时网速与进度：(worker_id -> (title, percent, speed_bps))
    let worker_stats: Arc<Mutex<HashMap<usize, (String, f64, u64)>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut handles = Vec::with_capacity(worker_count);
    for worker_id in 0..worker_count {
        let app_clone = app.clone();
        let state_clone = state.clone();
        let dl_clone = downloader.clone();
        let root_clone = download_root.clone();
        let cookie_owned = cookie.to_string();
        let stats_ref = worker_stats.clone();
        let ledger_ref = creator_ledger.clone();

        handles.push(tauri::async_runtime::spawn(async move {
            loop {
                wait_if_captcha(&state_clone).await;
                if state_clone.cancel_flag.load(Ordering::SeqCst) {
                    break;
                }

                let claimed = match state_clone
                    .db
                    .claim_next_pending_work_for_creator(creator_id)
                {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let Some((work, creator)) = claimed else {
                    break;
                };

                // 下载前原子检查该博主记录表与本地剪辑文件（同时占位防止多 Worker 并发下载同标题作品）
                let existing_hit = ledger_ref
                    .lock()
                    .ok()
                    .and_then(|mut g| g.as_mut().and_then(|l| l.try_claim_or_match(&work)));
                if let Some(reason) = existing_hit {
                    let _ = state_clone.db.update_work_status(
                        &work.aweme_id,
                        WorkStatus::Completed,
                        None,
                        None,
                    );
                    if let Ok(mut g) = ledger_ref.lock() {
                        if let Some(ref mut l) = *g {
                            let _ = l.record_work(&work, &[]);
                        }
                    }
                    state_clone.db.add_log(
                        "info",
                        &format!(
                            "已按标题跳过重复下载 [{} / {}]: {}",
                            creator.display_name,
                            work.title.chars().take(28).collect::<String>(),
                            reason
                        ),
                    );
                    let (c_done, _, c_total) = state_clone
                        .db
                        .get_creator_work_counts(creator.id)
                        .unwrap_or((0, 0, 0));
                    state_clone.update_snapshot(&app_clone, |s| {
                        s.current_creator_completed_works = c_done;
                        s.current_creator_total_works = c_total;
                    });
                    continue;
                }

                let display_title = if work.title.trim().is_empty() {
                    "无标题".to_string()
                } else {
                    work.title.chars().take(36).collect::<String>()
                };

                if let Ok(mut map) = stats_ref.lock() {
                    map.insert(worker_id, (display_title.clone(), 0.0, 0));
                }

                let (c_done, _, c_total) = state_clone
                    .db
                    .get_creator_work_counts(creator.id)
                    .unwrap_or((0, 0, 0));

                state_clone.update_snapshot(&app_clone, |s| {
                    s.phase = "downloading".to_string();
                    s.current_creator_name = Some(creator.display_name.clone());
                    s.current_creator_completed_works = c_done;
                    s.current_creator_total_works = c_total;
                    s.current_work_title = Some(if worker_count > 1 {
                        format!("[并发{}] {}", worker_count, display_title)
                    } else {
                        display_title.clone()
                    });
                    s.message = format!(
                        "正在下载博主「{}」（{} 个视频并行 × {} 线程）",
                        creator.display_name, worker_count, download_threads
                    );
                });

                let app_prog = app_clone.clone();
                let state_prog = state_clone.clone();
                let stats_prog = stats_ref.clone();
                let title_for_prog = display_title.clone();

                let dl_res = dl_clone
                    .download_work(
                        &work,
                        &root_clone,
                        &creator.folder_name,
                        &cookie_owned,
                        download_threads,
                        state_clone.cancel_flag.clone(),
                        move |prog| {
                            let (avg_pct, sum_speed, active_titles) =
                                if let Ok(mut map) = stats_prog.lock() {
                                    map.insert(
                                        worker_id,
                                        (title_for_prog.clone(), prog.percent, prog.speed_bps),
                                    );
                                    let count = map.len().max(1) as f64;
                                    let pct: f64 =
                                        map.values().map(|v| v.1).sum::<f64>() / count;
                                    let spd: u64 = map.values().map(|v| v.2).sum();
                                    let titles = if map.len() <= 1 {
                                        title_for_prog.clone()
                                    } else {
                                        format!("{} 等 {} 个作品并行下载中", title_for_prog, map.len())
                                    };
                                    (pct, spd, titles)
                                } else {
                                    (prog.percent, prog.speed_bps, title_for_prog.clone())
                                };

                            state_prog.update_snapshot(&app_prog, |s| {
                                s.current_file_progress = avg_pct;
                                s.current_speed_bps = sum_speed;
                                s.current_work_title = Some(active_titles);
                            });
                        },
                    )
                    .await;

                if let Ok(mut map) = stats_ref.lock() {
                    map.remove(&worker_id);
                }

                match dl_res {
                    Ok(saved_files) => {
                        let _ = state_clone.db.update_work_status(
                            &work.aweme_id,
                            WorkStatus::Completed,
                            Some(&saved_files),
                            None,
                        );
                        if let Ok(mut g) = ledger_ref.lock() {
                            if let Some(ref mut l) = *g {
                                let _ = l.record_work(&work, &saved_files);
                            }
                        }
                        let (c_done, _, c_total) = state_clone
                            .db
                            .get_creator_work_counts(creator.id)
                            .unwrap_or((0, 0, 0));
                        state_clone.update_snapshot(&app_clone, |s| {
                            s.session_downloaded += 1;
                            s.current_creator_completed_works = c_done;
                            s.current_creator_total_works = c_total;
                            if worker_count == 1 {
                                s.current_file_progress = 100.0;
                                s.current_speed_bps = 0;
                            }
                        });
                    }
                    Err(e) => {
                        if let Ok(mut g) = ledger_ref.lock() {
                            if let Some(ref mut l) = *g {
                                l.release_in_flight(&work);
                            }
                        }
                        let err_str = e.to_string();
                        let new_status = if state_clone.cancel_flag.load(Ordering::SeqCst) {
                            WorkStatus::Pending
                        } else {
                            WorkStatus::Failed
                        };
                        let _ = state_clone.db.update_work_status(
                            &work.aweme_id,
                            new_status,
                            None,
                            Some(&err_str),
                        );
                        if !state_clone.cancel_flag.load(Ordering::SeqCst) {
                            state_clone.update_snapshot(&app_clone, |s| {
                                s.session_failed += 1;
                            });
                            state_clone.db.add_log(
                                "error",
                                &format!(
                                    "下载失败 [{} / {}]: {}",
                                    creator.display_name, display_title, err_str
                                ),
                            );
                            let _ = app_clone.emit("creators-updated", ());
                        }
                    }
                }

                // 作品完成后的防风控冷却停顿
                if download_delay_sec > 0 && !state_clone.cancel_flag.load(Ordering::SeqCst) {
                    for _ in 0..download_delay_sec {
                        if state_clone.cancel_flag.load(Ordering::SeqCst) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }));
    }

    let _ = join_all(handles).await;
    state.update_snapshot(app, |s| {
        s.current_speed_bps = 0;
        s.current_file_progress = 0.0;
    });
}

/// 处理 WebView 上报的单页作品列表：校验 req_id 匹配后入库、实时更新作品总数，并返回是否应通知 JS 提前终止翻页
pub fn handle_bridge_posts_page(
    app: &AppHandle,
    state: &Arc<AppState>,
    req_id: Option<u64>,
    posts: &[BridgePostItem],
    has_more: bool,
) -> bool {
    let active = {
        let mut guard = match state.bridge_session.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(ref mut cur) = guard.active_post_account else {
            return false;
        };
        if let Some(rid) = req_id {
            if rid != cur.req_id {
                // 丢弃上一个账号残留消息，彻底杜绝串台
                return false;
            }
        }
        cur.pages_fetched += 1;
        cur.clone()
    };

    match state
        .db
        .upsert_discovered_posts(&active.sec_uid, active.fallback_creator_id, posts)
    {
        Ok((_added, hit_completed_non_top, live_creator_id)) => {
            if let Ok((c_done, _, c_total)) = state.db.get_creator_work_counts(live_creator_id) {
                state.update_snapshot(app, |s| {
                    s.current_creator_completed_works = c_done;
                    s.current_creator_total_works = c_total;
                });
            }
            // 注意：这里只返回 true 通知该 req_id 的 JS 循环立刻 break 并走 finally 发送 posts_done(req_id)，
            // 不在这里抢跑把 posts_done 设为 true，从而确保前一个账号 JS 协程 100% 退出后再启动小号协程！
            if (active.can_early_stop && hit_completed_non_top) || !has_more {
                return true;
            }
        }
        Err(e) => {
            state
                .db
                .add_log("error", &format!("保存扫描到的作品入库失败: {}", e));
            if let Ok(mut sess) = state.bridge_session.lock() {
                if let Some(ref mut cur) = sess.active_post_account {
                    if req_id.is_none() || req_id == Some(cur.req_id) {
                        cur.had_error = true;
                    }
                }
            }
        }
    }

    !has_more
}
