use crate::cdp_bridge::CdpBridge;
use anyhow::Result;
use chrono::{DateTime, Local};
use douyin_core::api_script::has_login_cookie;
use douyin_core::config_sync;
use douyin_core::creator_ledger::CreatorLedger;
use douyin_core::db::Database;
use douyin_core::downloader::MediaDownloader;
use douyin_core::models::{
    Account, BridgeFollowingItem, BridgePostItem, Creator, DedupScanReport, LoginProfile,
    SyncSnapshot, WorkStatus,
};
use douyin_core::schedule_calc::compute_next_scheduled_time;
use futures_util::future::join_all;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Notify};

/// RAII 任务锁守卫：无论同步/检测任务正常完成、提前报错还是 panic，都 100% 释放 `is_running` 防止永久卡死
struct RunningGuard(Arc<AtomicBool>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// SSE 推送给 WebUI 的事件信封
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", content = "payload", rename_all = "kebab-case")]
pub enum ServerEvent {
    SyncStatus(SyncSnapshot),
    LoginUpdated(LoginProfile),
    CreatorsUpdated,
    DedupFinished(DedupScanReport),
}

#[derive(Clone, Debug)]
pub struct ActivePostScan {
    pub req_id: u64,
    pub sec_uid: String,
    pub fallback_creator_id: i64,
    pub can_early_stop: bool,
    pub had_error: bool,
    pub pages_fetched: usize,
}

#[derive(Default)]
pub struct BridgeSession {
    pub collecting_followings: bool,
    pub followings_buffer: Vec<BridgeFollowingItem>,
    pub followings_done: bool,
    pub followings_exhausted: bool,

    pub next_req_id: u64,
    pub active_post_account: Option<ActivePostScan>,
    pub posts_done: bool,
}

pub struct ServerState {
    pub db: Arc<Database>,
    pub config_file_path: PathBuf,
    pub download_dir: PathBuf,
    pub cdp: Arc<CdpBridge>,
    pub snapshot: Arc<Mutex<SyncSnapshot>>,
    pub bridge_session: Arc<Mutex<BridgeSession>>,
    pub bridge_notify: Arc<Notify>,
    pub bridge_ready: Arc<AtomicBool>,
    pub is_running: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    pub next_run_time: Arc<Mutex<Option<DateTime<Local>>>>,
    pub last_dedup_report: Arc<Mutex<Option<DedupScanReport>>>,
    pub events_tx: broadcast::Sender<ServerEvent>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgeEnvelope {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(default)]
    level: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    uid: String,
    #[serde(default)]
    sec_uid: String,
    #[serde(default)]
    nickname: String,
    #[serde(default)]
    avatar_url: String,
    #[serde(default)]
    req_id: Option<u64>,
    #[serde(default)]
    pages_fetched: Option<usize>,
    #[serde(default)]
    api_ok: Option<bool>,
    #[serde(default)]
    items: Vec<BridgeFollowingItem>,
    #[serde(default)]
    posts: Vec<BridgePostItem>,
    #[serde(default)]
    has_more: bool,
}

impl ServerState {
    pub fn create(
        db: Arc<Database>,
        config_dir: PathBuf,
        download_dir: PathBuf,
    ) -> Arc<Self> {
        let config_file_path = config_dir.join("config.json");
        let (events_tx, _) = broadcast::channel(128);

        // 使用单消费者 FIFO 通道严格保序处理桥接消息，彻底杜绝末页 `posts_page` 与 `posts_done` 并发抢跑丢页
        let (bridge_tx, mut bridge_rx) = mpsc::unbounded_channel::<String>();
        let state_slot: Arc<Mutex<Option<std::sync::Weak<ServerState>>>> =
            Arc::new(Mutex::new(None));
        let slot_for_consumer = state_slot.clone();

        tokio::spawn(async move {
            while let Some(raw_json) = bridge_rx.recv().await {
                let maybe_state = slot_for_consumer
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .and_then(|w| w.upgrade());
                if let Some(state) = maybe_state {
                    state.handle_bridge_message(raw_json).await;
                }
            }
        });

        let cdp = Arc::new(CdpBridge::new(
            &config_dir,
            Arc::new(move |raw_json: String| {
                let _ = bridge_tx.send(raw_json);
            }),
        ));

        let state = Arc::new(Self {
            db,
            config_file_path,
            download_dir,
            cdp,
            snapshot: Arc::new(Mutex::new(SyncSnapshot::default())),
            bridge_session: Arc::new(Mutex::new(BridgeSession::default())),
            bridge_notify: Arc::new(Notify::new()),
            bridge_ready: Arc::new(AtomicBool::new(false)),
            is_running: Arc::new(AtomicBool::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            next_run_time: Arc::new(Mutex::new(None)),
            last_dedup_report: Arc::new(Mutex::new(None)),
            events_tx,
        });

        *state_slot.lock().unwrap() = Some(Arc::downgrade(&state));
        state
    }

    pub fn emit_event(&self, ev: ServerEvent) {
        let _ = self.events_tx.send(ev);
    }

    pub fn update_snapshot<F>(&self, updater: F)
    where
        F: FnOnce(&mut SyncSnapshot),
    {
        if let Ok(mut guard) = self.snapshot.lock() {
            updater(&mut guard);
            let cloned = guard.clone();
            drop(guard);
            self.emit_event(ServerEvent::SyncStatus(cloned));
        }
    }

    pub fn get_snapshot(&self) -> SyncSnapshot {
        self.snapshot.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// 自动将当前配置、登录态与大小号映射持久化到 `/config/config.json`
    pub fn persist_config_backup(&self) {
        config_sync::auto_save_config(&self.db, &self.config_file_path);
    }

    /// 根据最新设置重新计算下次定时巡检时间并广播给 WebUI
    pub fn refresh_next_schedule(&self) {
        if let Ok(settings) = self.db.get_settings() {
            let next = compute_next_scheduled_time(Local::now(), &settings);
            if let Ok(mut guard) = self.next_run_time.lock() {
                *guard = next;
            }
            self.update_snapshot(|s| {
                s.next_scheduled_at = next.map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string());
            });
        }
    }

    /// 将当前数据库中的 Cookie 注入到容器内 Headless Chromium
    pub async fn sync_cookie_to_browser(&self) {
        if let Ok(cookie) = self.db.get_cookie() {
            if has_login_cookie(&cookie) {
                let _ = self.cdp.inject_cookie_string(&cookie).await;
            }
        }
    }

    async fn handle_bridge_message(self: Arc<Self>, raw_json: String) {
        let env = match serde_json::from_str::<BridgeEnvelope>(&raw_json) {
            Ok(v) => v,
            Err(e) => {
                self.db.add_log("error", &format!("解析桥接消息失败: {}", e));
                return;
            }
        };

        match env.msg_type.as_str() {
            "ready" => {
                self.bridge_ready.store(true, Ordering::SeqCst);
                self.bridge_notify.notify_waiters();
            }
            "log" => {
                self.db.add_log(&env.level, &env.message);
                self.emit_event(ServerEvent::CreatorsUpdated);
            }
            "self_profile" | "self" => {
                if let Ok(cookie) = self.cdp.extract_cookie().await {
                    if !cookie.is_empty() {
                        let _ = self.db.save_cookie(&cookie);
                    }
                }
                let profile = LoginProfile {
                    logged_in: true,
                    uid: env.uid,
                    sec_uid: env.sec_uid,
                    nickname: env.nickname,
                    avatar_url: env.avatar_url,
                    cookie_updated_at: Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string()),
                };
                let _ = self.db.save_login_profile(&profile);
                self.persist_config_backup();
                self.emit_event(ServerEvent::LoginUpdated(profile));
            }
            "followings_page" => {
                let total_so_far = if let Ok(mut sess) = self.bridge_session.lock() {
                    if sess.collecting_followings {
                        for item in env.items {
                            if !item.sec_uid.is_empty()
                                && !sess
                                    .followings_buffer
                                    .iter()
                                    .any(|existing| existing.sec_uid == item.sec_uid)
                            {
                                sess.followings_buffer.push(item);
                            }
                        }
                        if !env.has_more {
                            sess.followings_exhausted = true;
                            sess.followings_done = true;
                        }
                    }
                    sess.followings_buffer.len()
                } else {
                    0
                };
                self.update_snapshot(|s| {
                    s.message = format!("正在后台同步关注列表，已获取 {} 位关注者...", total_so_far);
                });
                if !env.has_more {
                    self.bridge_notify.notify_waiters();
                }
            }
            "followings_done" => {
                if let Ok(mut sess) = self.bridge_session.lock() {
                    sess.followings_done = true;
                }
                self.bridge_notify.notify_waiters();
            }
            "posts_page" => {
                let should_stop = self.handle_posts_page(env.req_id, &env.posts, env.has_more);
                if should_stop {
                    if let Some(rid) = env.req_id {
                        let _ = self
                            .cdp
                            .eval(&format!("window.__DY_ABORT_REQ_ID__ = {};", rid))
                            .await;
                    }
                }
            }
            "posts_done" => {
                let mut matched = false;
                if let Ok(mut sess) = self.bridge_session.lock() {
                    let expected_rid = sess.active_post_account.as_ref().map(|a| a.req_id);
                    if env.req_id.is_none() || env.req_id == expected_rid {
                        if let Some(ref mut active) = sess.active_post_account {
                            if let Some(pf) = env.pages_fetched {
                                active.pages_fetched = active.pages_fetched.max(pf);
                            }
                            if env.api_ok == Some(false) {
                                active.had_error = true;
                            }
                        }
                        sess.posts_done = true;
                        matched = true;
                    }
                }
                if matched {
                    self.bridge_notify.notify_waiters();
                }
            }
            _ => {}
        }
    }

    fn handle_posts_page(
        &self,
        req_id: Option<u64>,
        posts: &[BridgePostItem],
        has_more: bool,
    ) -> bool {
        let active = {
            let mut guard = match self.bridge_session.lock() {
                Ok(g) => g,
                Err(_) => return false,
            };
            let Some(ref mut cur) = guard.active_post_account else {
                return false;
            };
            if let Some(rid) = req_id {
                if rid != cur.req_id {
                    return false;
                }
            }
            cur.pages_fetched += 1;
            cur.clone()
        };

        match self
            .db
            .upsert_discovered_posts(&active.sec_uid, active.fallback_creator_id, posts)
        {
            Ok((_added, hit_completed_non_top, live_creator_id)) => {
                if let Ok((c_done, _, c_total)) = self.db.get_creator_work_counts(live_creator_id) {
                    self.update_snapshot(|s| {
                        s.current_creator_completed_works = c_done;
                        s.current_creator_total_works = c_total;
                    });
                }
                if (active.can_early_stop && hit_completed_non_top) || !has_more {
                    return true;
                }
            }
            Err(e) => {
                self.db
                    .add_log("error", &format!("保存扫描到的作品入库失败: {}", e));
                if let Ok(mut sess) = self.bridge_session.lock() {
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
}

/// 启动后台定时巡检调度器（支持每天定时 HH:MM 以及从 HH:MM 起每 1/2/3/4/6/12/24 小时，并自动回收空闲 Chromium 降耗）
pub fn start_background_scheduler(state: Arc<ServerState>) {
    state.refresh_next_schedule();

    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;

            // 空闲超过 2 分钟且无实时扫码/验证连接时，优雅关闭 Headless Chromium 释放 CPU 与 600MB+ 内存
            if !state.is_running.load(Ordering::SeqCst) {
                let _ = state.cdp.shutdown_if_idle(120).await;
            }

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
                    state.update_snapshot(|s| {
                        s.next_scheduled_at = None;
                    });
                }
                continue;
            }

            let next_opt = state.next_run_time.lock().ok().and_then(|g| *g);
            if next_opt.is_none() {
                state.refresh_next_schedule();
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
                        .add_log("info", "到达定时巡检时间，自动开始后台同步关注与作品");
                    spawn_full_sync(state.clone());
                } else {
                    state
                        .db
                        .add_log("warn", "到达定时巡检时间，但尚未登录抖音账号，已跳过本次巡检");
                    state.refresh_next_schedule();
                }
            }
        }
    });
}

/// 触发单博主同步（含其名下绑定的全部大小号）
pub fn spawn_creator_sync(state: Arc<ServerState>, creator_id: i64) {
    if state
        .is_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    state.cancel_flag.store(false, Ordering::SeqCst);

    tokio::spawn(async move {
        let _guard = RunningGuard(state.is_running.clone());
        let res = run_single_creator_pipeline(&state, creator_id).await;
        match res {
            Ok(()) => {
                let msg = if state.cancel_flag.load(Ordering::SeqCst) {
                    "单博主同步已手动停止".to_string()
                } else {
                    "该博主（含绑定的大小号）同步与下载已完成".to_string()
                };
                state.db.add_log("info", &msg);
                state.update_snapshot(|s| {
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
                state.update_snapshot(|s| {
                    s.phase = "error".to_string();
                    s.message = err_msg;
                    s.current_speed_bps = 0;
                });
            }
        }
        state.emit_event(ServerEvent::CreatorsUpdated);
    });
}

/// 触发全量/增量同步
pub fn spawn_full_sync(state: Arc<ServerState>) {
    if state
        .is_running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    state.cancel_flag.store(false, Ordering::SeqCst);

    tokio::spawn(async move {
        let _guard = RunningGuard(state.is_running.clone());
        let res = run_full_sync_pipeline(&state).await;
        let finished_str = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        state.refresh_next_schedule();

        match res {
            Ok(()) => {
                let msg = if state.cancel_flag.load(Ordering::SeqCst) {
                    "同步已手动停止".to_string()
                } else {
                    "本轮同步与下载已完成".to_string()
                };
                state.db.add_log("info", &msg);
                state.update_snapshot(|s| {
                    s.phase = "idle".to_string();
                    s.message = msg;
                    s.current_creator_name = None;
                    s.current_creator_completed_works = 0;
                    s.current_creator_total_works = 0;
                    s.current_work_title = None;
                    s.current_file_progress = 0.0;
                    s.current_speed_bps = 0;
                    s.last_finished_at = Some(finished_str);
                });
            }
            Err(e) => {
                let err_msg = format!("同步中断: {}", e);
                state.db.add_log("error", &err_msg);
                state.update_snapshot(|s| {
                    s.phase = "error".to_string();
                    s.message = err_msg;
                    s.current_speed_bps = 0;
                });
            }
        }

        state.persist_config_backup();
        state.emit_event(ServerEvent::CreatorsUpdated);
    });
}

/// 触发后台重复检测任务（复用统一进度条、当前目录进度与停止控制）
pub fn spawn_dedup_scan(state: Arc<ServerState>) -> bool {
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

    state.update_snapshot(|s| {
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

    tokio::spawn(async move {
        let _guard = RunningGuard(state.is_running.clone());
        let dl_dir = state.download_dir.clone();
        let db = state.db.clone();
        let cancel_flag = state.cancel_flag.clone();
        let state_for_cb = state.clone();

        let join_res = tokio::task::spawn_blocking(move || {
            douyin_core::dedup::scan_duplicates_with_progress(&dl_dir, &db, &cancel_flag, |p| {
                state_for_cb.update_snapshot(|s| {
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
                    state.update_snapshot(|s| {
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
                    state.update_snapshot(|s| {
                        s.phase = "idle".to_string();
                        s.message = summary;
                        s.current_creator_name = None;
                        s.current_creator_completed_works = 0;
                        s.current_creator_total_works = 0;
                        s.current_work_title = None;
                        s.current_file_progress = 100.0;
                        s.current_speed_bps = 0;
                    });
                    state.emit_event(ServerEvent::DedupFinished(report));
                }
            }
            Ok(Err(e)) => {
                let err_msg = format!("重复检测失败: {}", e);
                state.db.add_log("error", &err_msg);
                state.update_snapshot(|s| {
                    s.phase = "error".to_string();
                    s.message = err_msg;
                    s.current_file_progress = 0.0;
                });
            }
            Err(e) => {
                let err_msg = format!("重复检测线程异常: {}", e);
                state.db.add_log("error", &err_msg);
                state.update_snapshot(|s| {
                    s.phase = "error".to_string();
                    s.message = err_msg;
                    s.current_file_progress = 0.0;
                });
            }
        }

        state.is_running.store(false, Ordering::SeqCst);
        state.emit_event(ServerEvent::CreatorsUpdated);
    });

    true
}

async fn ensure_browser_ready_with_cookie(state: &Arc<ServerState>) -> Result<()> {
    state.cdp.connect_if_needed().await?;

    // 检查当前页面与浏览器 Cookie：若还在空白页或未注入登录 Cookie，则先注入再打开抖音，杜绝未登录裸连触发验证码中间页
    let page_state = state.cdp.inspect_page_state().await.unwrap_or_default();
    let browser_cookie = state.cdp.extract_cookie().await.unwrap_or_default();
    let on_douyin = page_state.url.starts_with("https://www.douyin.com");

    if !has_login_cookie(&browser_cookie) {
        let db_cookie = state.db.get_cookie().unwrap_or_default();
        if has_login_cookie(&db_cookie) {
            state.db.add_log("info", "正在将配置中的登录凭证注入容器内置浏览器...");
            state.cdp.inject_cookie_string(&db_cookie).await?;
        } else if !on_douyin {
            state.cdp.navigate("https://www.douyin.com/").await?;
        }
    } else {
        let _ = state.db.save_cookie(&browser_cookie);
        if !on_douyin {
            state.cdp.navigate("https://www.douyin.com/user/self").await?;
        }
    }

    // 检查是否被抖音拦截在「验证码中间页」
    let after_state = state.cdp.inspect_page_state().await.unwrap_or_default();
    if after_state.is_captcha {
        state.update_snapshot(|s| {
            s.captcha_required = true;
        });
        return Err(anyhow::anyhow!(
            "检测到抖音安全验证（{}），请前往「账号登录」页点击「打开内置浏览器画面」，手动拖动滑块完成验证后再点击「立即同步」",
            if after_state.title.is_empty() {
                "验证码中间页"
            } else {
                &after_state.title
            }
        ));
    }

    Ok(())
}

async fn run_single_creator_pipeline(state: &Arc<ServerState>, creator_id: i64) -> Result<()> {
    let settings = state.db.get_settings()?;
    let download_root = state.download_dir.clone();
    tokio::fs::create_dir_all(&download_root).await?;
    let _ = state.db.reset_interrupted_downloads();

    let group = state.db.list_syncable_accounts_for_creator(creator_id)?;
    if group.is_empty() {
        return Ok(());
    }

    state.update_snapshot(|s| {
        s.phase = "scanning_posts".to_string();
        s.session_downloaded = 0;
        s.session_failed = 0;
        s.scanned_accounts = 0;
        s.total_accounts = group.len();
        s.captcha_required = false;
        s.message = format!("正在准备同步博主「{}」及其绑定账号...", group[0].1.display_name);
    });

    ensure_browser_ready_with_cookie(state).await?;
    let downloader = MediaDownloader::new()?;

    for (idx, (account, creator)) in group.iter().enumerate() {
        if state.cancel_flag.load(Ordering::SeqCst) {
            break;
        }
        scan_single_account(state, account, creator, idx + 1, group.len()).await?;
    }

    if !state.cancel_flag.load(Ordering::SeqCst) {
        let cur_settings = state.db.get_settings().unwrap_or(settings);
        let creator_name = &group[0].1.display_name;
        let (done_cnt, pending_cnt, total_cnt) = state
            .db
            .get_creator_work_counts(creator_id)
            .unwrap_or((0, 0, 0));
        state.update_snapshot(|s| {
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
            state.emit_event(ServerEvent::CreatorsUpdated);
            let cookie = state.db.get_cookie().unwrap_or_default();
            download_creator_works(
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

async fn run_full_sync_pipeline(state: &Arc<ServerState>) -> Result<()> {
    let settings = state.db.get_settings()?;
    let download_root = state.download_dir.clone();
    tokio::fs::create_dir_all(&download_root).await?;
    let _ = state.db.reset_interrupted_downloads();

    state.update_snapshot(|s| {
        s.phase = "syncing_followings".to_string();
        s.message = "正在后台静默同步关注列表...".to_string();
        s.session_downloaded = 0;
        s.session_failed = 0;
        s.scanned_accounts = 0;
        s.total_accounts = 0;
        s.captcha_required = false;
    });

    ensure_browser_ready_with_cookie(state).await?;

    // 阶段 1：同步关注列表
    {
        let mut sess = state.bridge_session.lock().unwrap();
        sess.collecting_followings = true;
        sess.followings_buffer.clear();
        sess.followings_done = false;
        sess.followings_exhausted = false;
    }

    state
        .cdp
        .eval("window.__dyApiFetchFollowings && window.__dyApiFetchFollowings();")
        .await?;

    let wait_followings = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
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
        state.persist_config_backup();
        state.emit_event(ServerEvent::CreatorsUpdated);
    } else {
        state
            .db
            .add_log("warn", "未捕获到新的关注列表响应，将直接扫描当前清单中的博主");
    }

    if state.cancel_flag.load(Ordering::SeqCst) {
        return Ok(());
    }

    // 阶段 2：按博主顺序动态分组扫描并下载
    let downloader = MediaDownloader::new()?;
    let mut visited_sec_uids: HashSet<String> = HashSet::new();

    loop {
        if state.cancel_flag.load(Ordering::SeqCst) {
            break;
        }

        let live_accounts = state.db.list_syncable_accounts()?;
        let total_accounts = live_accounts.len();

        let Some((_, current_creator)) = live_accounts
            .iter()
            .find(|(a, _)| !visited_sec_uids.contains(&a.sec_uid))
            .cloned()
        else {
            break;
        };

        let creator_accounts: Vec<(Account, Creator)> = live_accounts
            .into_iter()
            .filter(|(a, c)| c.id == current_creator.id && !visited_sec_uids.contains(&a.sec_uid))
            .collect();

        for (acc, cr) in &creator_accounts {
            if state.cancel_flag.load(Ordering::SeqCst) {
                break;
            }
            visited_sec_uids.insert(acc.sec_uid.clone());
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
                state,
                acc,
                &effective_cr,
                visited_sec_uids.len(),
                total_accounts,
            )
            .await?;
        }

        if state.cancel_flag.load(Ordering::SeqCst) {
            break;
        }

        let final_creator_id = creator_accounts
            .first()
            .and_then(|(a, _)| state.db.get_account_by_sec_uid(&a.sec_uid).ok().flatten())
            .map(|a| a.creator_id)
            .unwrap_or(current_creator.id);

        let cur_settings = state.db.get_settings().unwrap_or_else(|_| settings.clone());
        let (done_cnt, pending_cnt, total_cnt) = state
            .db
            .get_creator_work_counts(final_creator_id)
            .unwrap_or((0, 0, 0));
        state.update_snapshot(|s| {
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
            state.emit_event(ServerEvent::CreatorsUpdated);

            if let Ok(cookie) = state.cdp.extract_cookie().await {
                if !cookie.is_empty() {
                    let _ = state.db.save_cookie(&cookie);
                }
            }
            let cookie = state.db.get_cookie().unwrap_or_default();

            download_creator_works(
                state,
                &downloader,
                final_creator_id,
                &download_root,
                &cookie,
                cur_settings.concurrent_downloads.clamp(1, 16),
                cur_settings.download_threads.clamp(1, 32),
                cur_settings.download_delay_sec,
            )
            .await;
        }

        state.emit_event(ServerEvent::CreatorsUpdated);

        if visited_sec_uids.len() < total_accounts && !state.cancel_flag.load(Ordering::SeqCst) {
            let delay_s = if pending_cnt == 0 {
                1
            } else {
                let min_s = cur_settings.account_delay_min_sec.max(1);
                let max_s = cur_settings.account_delay_max_sec.max(min_s);
                rand::thread_rng().gen_range(min_s..=max_s)
            };
            if delay_s > 1 {
                state.update_snapshot(|s| {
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

    if !state.cancel_flag.load(Ordering::SeqCst) {
        if let Ok(rem_ids) = state.db.list_creator_ids_with_pending_works() {
            let cookie = state.db.get_cookie().unwrap_or_default();
            let cur_settings = state.db.get_settings().unwrap_or(settings);
            for cid in rem_ids {
                if state.cancel_flag.load(Ordering::SeqCst) {
                    break;
                }
                download_creator_works(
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
                state.emit_event(ServerEvent::CreatorsUpdated);
            }
        }
    }

    Ok(())
}

async fn scan_single_account(
    state: &Arc<ServerState>,
    account: &Account,
    creator: &Creator,
    scanned_idx: usize,
    total_accounts: usize,
) -> Result<()> {
    if state.cancel_flag.load(Ordering::SeqCst) {
        return Ok(());
    }

    let (init_completed, _, init_total) = state
        .db
        .get_creator_work_counts(creator.id)
        .unwrap_or((0, 0, 0));
    let can_early_stop = state
        .db
        .can_account_incremental_stop(&account.sec_uid)
        .unwrap_or(false);

    state.update_snapshot(|s| {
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
    if let Err(e) = state.cdp.eval(&script).await {
        if let Ok(mut sess) = state.bridge_session.lock() {
            sess.active_post_account = None;
        }
        state
            .db
            .add_log("error", &format!("请求博主 {} 作品列表失败: {}", account.nickname, e));
        return Ok(());
    }

    let _ = tokio::time::timeout(Duration::from_secs(900), async {
        loop {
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
    } else if had_error && pages_fetched == 0 && !state.cancel_flag.load(Ordering::SeqCst) {
        // 若扫描出错且一页未拉到，立即检测是否触发抖音安全验证（验证码中间页），防止后续刷屏 403
        if let Ok(page_state) = state.cdp.inspect_page_state().await {
            if page_state.is_captcha {
                state.update_snapshot(|s| {
                    s.captcha_required = true;
                });
                return Err(anyhow::anyhow!(
                    "同步过程中触发抖音安全验证（{}），已暂停后续请求。请前往「账号登录」页打开内置浏览器画面手动拖动滑块验证后再继续同步",
                    if page_state.title.is_empty() {
                        "验证码中间页"
                    } else {
                        &page_state.title
                    }
                ));
            }
        }
    }
    Ok(())
}

async fn download_creator_works(
    state: &Arc<ServerState>,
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
    let worker_stats: Arc<Mutex<HashMap<usize, (String, f64, u64)>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut handles = Vec::with_capacity(worker_count);
    for worker_id in 0..worker_count {
        let state_clone = state.clone();
        let dl_clone = downloader.clone();
        let root_clone = download_root.clone();
        let cookie_owned = cookie.to_string();
        let stats_ref = worker_stats.clone();
        let ledger_ref = creator_ledger.clone();

        handles.push(tokio::spawn(async move {
            loop {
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

                // 下载前原子检查该博主记录表与本地剪辑文件（同时占位防止并发 Worker 重复下载同标题视频）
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
                        &format!("已按标题跳过重复下载 [{} / {}]: {}", creator.display_name, work.title.chars().take(28).collect::<String>(), reason),
                    );
                    let (c_done, _, c_total) = state_clone
                        .db
                        .get_creator_work_counts(creator.id)
                        .unwrap_or((0, 0, 0));
                    state_clone.update_snapshot(|s| {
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
                state_clone.update_snapshot(|s| {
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

                            state_prog.update_snapshot(|s| {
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
                        state_clone.update_snapshot(|s| {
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
                            state_clone.update_snapshot(|s| {
                                s.session_failed += 1;
                            });
                            state_clone.db.add_log(
                                "error",
                                &format!(
                                    "下载失败 [{} / {}]: {}",
                                    creator.display_name, display_title, err_str
                                ),
                            );
                            state_clone.emit_event(ServerEvent::CreatorsUpdated);
                        }
                    }
                }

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
    state.update_snapshot(|s| {
        s.current_speed_bps = 0;
        s.current_file_progress = 0.0;
    });
}
