use crate::scheduler::{
    spawn_creator_sync, spawn_dedup_scan, spawn_full_sync, ServerEvent, ServerState,
};
use axum::{
    extract::{
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Query, State,
    },
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    routing::{get, post},
    Json, Router,
};
use chrono::Local;
use douyin_core::api_script::{has_login_cookie, resolve_sec_uid_from_input};
use douyin_core::config_sync;
use douyin_core::models::{AppSettings, LoginProfile, RuntimeInfo};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};

type ApiResult<T> = Result<Json<T>, (StatusCode, String)>;

fn err_500<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn err_400<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, e.to_string())
}

pub fn build_router(state: Arc<ServerState>, static_dir: PathBuf) -> Router {
    let api = Router::new()
        .route("/runtime", get(get_runtime_info))
        .route("/events", get(sse_events))
        .route("/login/profile", get(get_login_profile))
        .route("/login/open", post(open_login_qr))
        .route("/login/reload", post(reload_login_page))
        .route("/login/live", get(login_live_ws))
        .route("/login/screenshot", get(get_login_screenshot))
        .route("/login/click", post(click_login_page))
        .route("/login/drag", post(drag_login_page))
        .route("/login/check", post(check_login_status))
        .route("/login/cookie", post(import_cookie_direct))
        .route("/login/clear", post(clear_login_profile))
        .route("/settings", get(get_settings).post(save_settings))
        .route("/config/export", get(export_config_json))
        .route("/config/import", post(import_config_json))
        .route("/creators", get(list_creators))
        .route("/creators/merge", post(merge_creators))
        .route("/creators/split", post(split_account))
        .route("/creators/update", post(update_creator))
        .route("/creators/manual", post(add_manual_account))
        .route("/creators/sync", post(sync_creator_now))
        .route("/creators/deactivate", post(deactivate_account))
        .route("/creators/ledger", get(get_creator_ledger_api))
        .route("/creators/ledger/sync", post(sync_all_creator_ledgers_api))
        .route("/creators/ledger/remove", post(remove_creator_ledger_entry_api))
        .route("/sync/status", get(get_sync_status))
        .route("/sync/start", post(start_sync_now))
        .route("/sync/stop", post(stop_sync))
        .route("/sync/retry-failed", post(retry_failed_works))
        .route("/dedup/scan", post(scan_duplicates_api))
        .route("/dedup/report", get(get_dedup_report_api))
        .route(
            "/dedup/clean",
            post(clean_duplicates_api).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/logs", get(get_logs))
        .with_state(state);

    let index_file = static_dir.join("index.html");
    let static_service = ServeDir::new(&static_dir).not_found_service(ServeFile::new(index_file));

    Router::new()
        .nest("/api", api)
        .fallback_service(static_service)
        .layer(CorsLayer::permissive())
}

async fn get_runtime_info(State(state): State<Arc<ServerState>>) -> Json<RuntimeInfo> {
    Json(RuntimeInfo {
        mode: "docker".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        default_config_path: state.config_file_path.to_string_lossy().to_string(),
        download_dir_locked: true,
    })
}

async fn sse_events(
    State(state): State<Arc<ServerState>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events_tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|res| match res {
        Ok(ev) => {
            let (ev_name, payload_json) = match &ev {
                ServerEvent::SyncStatus(s) => {
                    ("sync-status", serde_json::to_string(s).unwrap_or_default())
                }
                ServerEvent::LoginUpdated(p) => {
                    ("login-updated", serde_json::to_string(p).unwrap_or_default())
                }
                ServerEvent::CreatorsUpdated => ("creators-updated", "{}".to_string()),
                ServerEvent::DedupFinished(r) => (
                    "dedup-finished",
                    serde_json::to_string(r).unwrap_or_default(),
                ),
            };
            Some(Ok(Event::default().event(ev_name).data(payload_json)))
        }
        Err(_) => None,
    });

    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn get_login_profile(State(state): State<Arc<ServerState>>) -> ApiResult<LoginProfile> {
    state.db.get_login_profile().map(Json).map_err(err_500)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScreenshotResp {
    image_base64: String,
    logged_in: bool,
    captcha_required: bool,
    page_title: String,
    page_url: String,
}

async fn build_screenshot_resp(state: &Arc<ServerState>) -> ApiResult<ScreenshotResp> {
    let img = state
        .cdp
        .capture_screenshot_base64()
        .await
        .map_err(err_500)?;
    let page_state = state.cdp.inspect_page_state().await.unwrap_or_default();
    let cookie = state.cdp.extract_cookie().await.unwrap_or_default();
    let logged_in = has_login_cookie(&cookie);
    if logged_in {
        save_detected_login(state, &cookie).await;
    }
    if !page_state.is_captcha {
        state.update_snapshot(|s| {
            if s.captcha_required {
                s.captcha_required = false;
            }
        });
    }
    Ok(Json(ScreenshotResp {
        image_base64: img,
        logged_in,
        captcha_required: page_state.is_captcha,
        page_title: page_state.title,
        page_url: page_state.url,
    }))
}

async fn open_login_qr(State(state): State<Arc<ServerState>>) -> ApiResult<ScreenshotResp> {
    state.cdp.connect_if_needed().await.map_err(err_500)?;
    let cur = state.cdp.inspect_page_state().await.unwrap_or_default();
    // 如果当前正停留在验证码中间页，保留现场直接截图，避免刷新把验证码冲掉
    if !cur.is_captcha {
        let on_douyin = cur.url.starts_with("https://www.douyin.com");
        if !on_douyin {
            let db_cookie = state.db.get_cookie().unwrap_or_default();
            if has_login_cookie(&db_cookie) {
                let _ = state.cdp.inject_cookie_string(&db_cookie).await;
            } else {
                state
                    .cdp
                    .navigate("https://www.douyin.com/")
                    .await
                    .map_err(err_500)?;
            }
        }
    }
    build_screenshot_resp(&state).await
}

async fn reload_login_page(State(state): State<Arc<ServerState>>) -> ApiResult<ScreenshotResp> {
    state.cdp.connect_if_needed().await.map_err(err_500)?;
    let cookie = state.cdp.extract_cookie().await.unwrap_or_default();
    let db_cookie = state.db.get_cookie().unwrap_or_default();
    let target_url = if has_login_cookie(&cookie) || has_login_cookie(&db_cookie) {
        "https://www.douyin.com/user/self"
    } else {
        "https://www.douyin.com/"
    };
    state.cdp.navigate(target_url).await.map_err(err_500)?;
    build_screenshot_resp(&state).await
}

async fn get_login_screenshot(State(state): State<Arc<ServerState>>) -> ApiResult<ScreenshotResp> {
    build_screenshot_resp(&state).await
}

#[derive(Deserialize)]
struct ClickReq {
    x: f64,
    y: f64,
}

async fn click_login_page(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<ClickReq>,
) -> ApiResult<ScreenshotResp> {
    state.cdp.click_at(req.x, req.y).await.map_err(err_500)?;
    tokio::time::sleep(std::time::Duration::from_millis(900)).await;
    build_screenshot_resp(&state).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DragReq {
    start_x: f64,
    start_y: f64,
    end_x: f64,
    end_y: f64,
}

async fn drag_login_page(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<DragReq>,
) -> ApiResult<ScreenshotResp> {
    state
        .cdp
        .drag(req.start_x, req.start_y, req.end_x, req.end_y)
        .await
        .map_err(err_500)?;
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    build_screenshot_resp(&state).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveClientMsg {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    buttons: i32,
}

async fn login_live_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ServerState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_login_live_socket(socket, state))
}

async fn handle_login_live_socket(mut socket: WebSocket, state: Arc<ServerState>) {
    if state.cdp.connect_if_needed().await.is_err() {
        return;
    }

    // 若尚未打开抖音页，自动注入 Cookie 或打开主页（若已在验证码页则保留现场）
    let cur = state.cdp.inspect_page_state().await.unwrap_or_default();
    if !cur.is_captcha && !cur.url.starts_with("https://www.douyin.com") {
        let db_cookie = state.db.get_cookie().unwrap_or_default();
        if has_login_cookie(&db_cookie) {
            let _ = state.cdp.inject_cookie_string(&db_cookie).await;
        } else {
            let _ = state.cdp.navigate("https://www.douyin.com/").await;
        }
    }

    let mut frame_rx = state.cdp.subscribe_frames();
    let _ = state.cdp.start_screencast().await;

    // 立即发送首帧截图与当前状态，避免静止画面时白屏等待
    if let Ok(png) = state.cdp.capture_screenshot_base64().await {
        let init_frame = serde_json::json!({
            "type": "frame",
            "mime": "image/png",
            "data": png
        })
        .to_string();
        if socket.send(WsMessage::Text(init_frame.into())).await.is_err() {
            state.cdp.stop_screencast().await;
            return;
        }
    }
    send_live_status(&mut socket, &state).await;

    let mut status_ticker = tokio::time::interval(std::time::Duration::from_secs(2));
    status_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            frame_res = frame_rx.recv() => {
                match frame_res {
                    Ok(jpeg_b64) => {
                        let msg = serde_json::json!({
                            "type": "frame",
                            "mime": "image/jpeg",
                            "data": jpeg_b64
                        }).to_string();
                        if socket.send(WsMessage::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            ws_in = socket.recv() => {
                match ws_in {
                    Some(Ok(WsMessage::Text(text))) => {
                        if let Ok(cmd) = serde_json::from_str::<LiveClientMsg>(&text) {
                            match cmd.msg_type.as_str() {
                                "mousePressed" => {
                                    let _ = state.cdp.dispatch_mouse_event("mouseMoved", cmd.x, cmd.y, "none", 0, 0).await;
                                    let _ = state.cdp.dispatch_mouse_event("mousePressed", cmd.x, cmd.y, "left", 1, 1).await;
                                }
                                "mouseMoved" => {
                                    let btn = if cmd.buttons == 1 { "left" } else { "none" };
                                    let _ = state.cdp.dispatch_mouse_event("mouseMoved", cmd.x, cmd.y, btn, cmd.buttons, 0).await;
                                }
                                "mouseReleased" => {
                                    let _ = state.cdp.dispatch_mouse_event("mouseReleased", cmd.x, cmd.y, "left", 0, 1).await;
                                }
                                "reload" => {
                                    let cookie = state.cdp.extract_cookie().await.unwrap_or_default();
                                    let db_cookie = state.db.get_cookie().unwrap_or_default();
                                    let url = if has_login_cookie(&cookie) || has_login_cookie(&db_cookie) {
                                        "https://www.douyin.com/user/self"
                                    } else {
                                        "https://www.douyin.com/"
                                    };
                                    let _ = state.cdp.navigate(url).await;
                                    if let Ok(png) = state.cdp.capture_screenshot_base64().await {
                                        let msg = serde_json::json!({
                                            "type": "frame",
                                            "mime": "image/png",
                                            "data": png
                                        }).to_string();
                                        let _ = socket.send(WsMessage::Text(msg.into())).await;
                                    }
                                    send_live_status(&mut socket, &state).await;
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    _ => {}
                }
            }
            _ = status_ticker.tick() => {
                if !send_live_status(&mut socket, &state).await {
                    break;
                }
            }
        }
    }

    state.cdp.stop_screencast().await;
}

async fn send_live_status(socket: &mut WebSocket, state: &Arc<ServerState>) -> bool {
    let page_state = state.cdp.inspect_page_state().await.unwrap_or_default();
    let cookie = state.cdp.extract_cookie().await.unwrap_or_default();
    let logged_in = has_login_cookie(&cookie);
    if logged_in {
        save_detected_login(state, &cookie).await;
    }
    if !page_state.is_captcha {
        state.update_snapshot(|s| {
            if s.captcha_required {
                s.captcha_required = false;
            }
        });
    }
    let payload = serde_json::json!({
        "type": "status",
        "loggedIn": logged_in,
        "captchaRequired": page_state.is_captcha,
        "pageTitle": page_state.title,
        "pageUrl": page_state.url
    })
    .to_string();
    socket.send(WsMessage::Text(payload.into())).await.is_ok()
}

async fn save_detected_login(state: &Arc<ServerState>, cookie: &str) -> LoginProfile {
    let _ = state.db.save_cookie(cookie);
    let mut profile = state.db.get_login_profile().unwrap_or_default();
    let was_logged = profile.logged_in;
    profile.logged_in = true;
    if profile.nickname.trim().is_empty() {
        profile.nickname = "已登录抖音账号".to_string();
    }
    profile.cookie_updated_at = Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
    let _ = state.db.save_login_profile(&profile);
    if !was_logged {
        state
            .db
            .add_log("info", "已检测到抖音登录凭证，并自动保存到 /config/config.json");
    }
    state.persist_config_backup();
    state.emit_event(ServerEvent::LoginUpdated(profile.clone()));
    profile
}

async fn check_login_status(State(state): State<Arc<ServerState>>) -> ApiResult<LoginProfile> {
    let cookie = state.cdp.extract_cookie().await.unwrap_or_default();
    if has_login_cookie(&cookie) {
        let profile = save_detected_login(&state, &cookie).await;
        return Ok(Json(profile));
    }
    state.db.get_login_profile().map(Json).map_err(err_500)
}

#[derive(Deserialize)]
struct ImportCookieReq {
    cookie: String,
}

async fn import_cookie_direct(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<ImportCookieReq>,
) -> ApiResult<LoginProfile> {
    let trimmed = req.cookie.trim();
    if !has_login_cookie(trimmed) {
        return Err(err_400(
            "提供的 Cookie 中未包含有效登录字段（需包含 sessionid / sid_tt / uid_tt 等）",
        ));
    }
    state
        .cdp
        .inject_cookie_string(trimmed)
        .await
        .map_err(err_500)?;
    let profile = save_detected_login(&state, trimmed).await;
    Ok(Json(profile))
}

async fn clear_login_profile(State(state): State<Arc<ServerState>>) -> ApiResult<()> {
    let empty = LoginProfile::default();
    state.db.save_login_profile(&empty).map_err(err_500)?;
    let _ = state.db.save_cookie("");
    state.persist_config_backup();
    state.emit_event(ServerEvent::LoginUpdated(empty));
    Ok(Json(()))
}

async fn get_settings(State(state): State<Arc<ServerState>>) -> ApiResult<AppSettings> {
    let mut s = state.db.get_settings().map_err(err_500)?;
    s.download_dir = state.download_dir.to_string_lossy().to_string();
    s.config_sync_path = state.config_file_path.to_string_lossy().to_string();
    Ok(Json(s))
}

async fn save_settings(
    State(state): State<Arc<ServerState>>,
    Json(mut settings): Json<AppSettings>,
) -> ApiResult<()> {
    // Docker 环境下固定映射到 /download 与 /config/config.json
    settings.download_dir = state.download_dir.to_string_lossy().to_string();
    settings.config_sync_path = state.config_file_path.to_string_lossy().to_string();
    state.db.save_settings(&settings).map_err(err_500)?;
    state.refresh_next_schedule();
    state.persist_config_backup();
    state
        .db
        .add_log("info", "软件设置已保存并同步写入 /config/config.json");
    state.emit_event(ServerEvent::CreatorsUpdated);
    Ok(Json(()))
}

async fn export_config_json(State(state): State<Arc<ServerState>>) -> impl IntoResponse {
    match config_sync::export_backup_json(&state.db) {
        Ok(json) => (
            StatusCode::OK,
            [
                ("Content-Type", "application/json; charset=utf-8"),
                ("Content-Disposition", "attachment; filename=\"config.json\""),
            ],
            json,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportConfigReq {
    json_content: String,
}

async fn import_config_json(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<ImportConfigReq>,
) -> ApiResult<douyin_core::models::ImportBackupResult> {
    let dl_dir = state.download_dir.to_string_lossy().to_string();
    let res = config_sync::import_backup_json(&state.db, &req.json_content, Some(&dl_dir))
        .map_err(err_400)?;
    if res.auth_restored {
        state.sync_cookie_to_browser().await;
        if let Ok(profile) = state.db.get_login_profile() {
            state.emit_event(ServerEvent::LoginUpdated(profile));
        }
    }
    state.refresh_next_schedule();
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
    state.emit_event(ServerEvent::CreatorsUpdated);
    Ok(Json(res))
}

async fn list_creators(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<Vec<douyin_core::models::CreatorWithAccounts>> {
    state.db.list_active_creators().map(Json).map_err(err_500)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeReq {
    target_creator_id: i64,
    source_creator_ids: Vec<i64>,
    new_display_name: Option<String>,
}

async fn merge_creators(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<MergeReq>,
) -> ApiResult<douyin_core::models::MergeResult> {
    let res = state
        .db
        .merge_creators(
            req.target_creator_id,
            &req.source_creator_ids,
            req.new_display_name.as_deref(),
            &state.download_dir,
        )
        .map_err(err_400)?;
    state.db.add_log(
        "info",
        &format!(
            "已合并 {} 个大小号到同一博主，自动迁移 {} 个历史文件",
            res.merged_accounts, res.moved_files
        ),
    );
    state.persist_config_backup();
    state.emit_event(ServerEvent::CreatorsUpdated);

    if !state.is_running.load(Ordering::SeqCst)
        && state
            .db
            .get_login_profile()
            .map(|p| p.logged_in)
            .unwrap_or(false)
    {
        spawn_creator_sync(state.clone(), res.target_creator_id);
    }

    Ok(Json(res))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecUidReq {
    sec_uid: String,
}

async fn split_account(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<SecUidReq>,
) -> ApiResult<i64> {
    let new_id = state.db.split_account(&req.sec_uid).map_err(err_400)?;
    state.db.add_log("info", "已将指定账号解绑为独立博主");
    state.persist_config_backup();
    state.emit_event(ServerEvent::CreatorsUpdated);
    Ok(Json(new_id))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateCreatorReq {
    creator_id: i64,
    display_name: String,
    enabled: bool,
}

async fn update_creator(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<UpdateCreatorReq>,
) -> ApiResult<()> {
    state
        .db
        .update_creator(
            req.creator_id,
            &req.display_name,
            req.enabled,
            &state.download_dir,
        )
        .map_err(err_400)?;
    state.persist_config_backup();
    state.emit_event(ServerEvent::CreatorsUpdated);
    Ok(Json(()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddManualReq {
    creator_id: Option<i64>,
    input: String,
    nickname: String,
    label: String,
}

async fn add_manual_account(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<AddManualReq>,
) -> ApiResult<douyin_core::models::Account> {
    let sec_uid = resolve_sec_uid_from_input(&req.input)
        .await
        .map_err(err_400)?;
    let acc = state
        .db
        .add_manual_account(req.creator_id, &sec_uid, &req.nickname, &req.label)
        .map_err(err_400)?;
    state.db.add_log(
        "info",
        &format!("已手动绑定账号 {} ({})", acc.nickname, acc.label),
    );
    state.persist_config_backup();
    state.emit_event(ServerEvent::CreatorsUpdated);

    if !state.is_running.load(Ordering::SeqCst)
        && state
            .db
            .get_login_profile()
            .map(|p| p.logged_in)
            .unwrap_or(false)
    {
        spawn_creator_sync(state.clone(), acc.creator_id);
    }

    Ok(Json(acc))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncCreatorReq {
    creator_id: i64,
}

async fn sync_creator_now(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<SyncCreatorReq>,
) -> ApiResult<()> {
    if state.is_running.load(Ordering::SeqCst) {
        return Err(err_400("当前已有同步任务正在运行中"));
    }
    if !state
        .db
        .get_login_profile()
        .map(|p| p.logged_in)
        .unwrap_or(false)
    {
        return Err(err_400("请先扫码或导入 config.json 登录抖音账号"));
    }
    spawn_creator_sync(state, req.creator_id);
    Ok(Json(()))
}

async fn deactivate_account(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<SecUidReq>,
) -> ApiResult<()> {
    state.db.deactivate_account(&req.sec_uid).map_err(err_400)?;
    state
        .db
        .add_log("info", "已将该账号移出同步清单（本地文件已保留）");
    state.persist_config_backup();
    state.emit_event(ServerEvent::CreatorsUpdated);
    Ok(Json(()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatorLedgerQuery {
    creator_id: i64,
    #[serde(default)]
    sync: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreatorLedgerResp {
    folder_name: String,
    ledger_file_name: String,
    entries: Vec<douyin_core::models::CreatorLedgerEntry>,
}

async fn get_creator_ledger_api(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<CreatorLedgerQuery>,
) -> ApiResult<CreatorLedgerResp> {
    let dl_dir = state.download_dir.clone();
    let db = state.db.clone();
    let (folder_name, entries) = tokio::task::spawn_blocking(move || {
        douyin_core::creator_ledger::get_creator_ledger_entries(&dl_dir, &db, q.creator_id, q.sync)
    })
    .await
    .map_err(err_500)?
    .map_err(err_500)?;

    Ok(Json(CreatorLedgerResp {
        folder_name,
        ledger_file_name: douyin_core::creator_ledger::LEDGER_FILE_NAME.to_string(),
        entries,
    }))
}

async fn sync_all_creator_ledgers_api(
    State(state): State<Arc<ServerState>>,
) -> ApiResult<douyin_core::models::CreatorLedgerSyncResult> {
    let dl_dir = state.download_dir.clone();
    let db = state.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        douyin_core::creator_ledger::sync_all_creators_ledgers(&dl_dir, &db)
    })
    .await
    .map_err(err_500)?
    .map_err(err_500)?;
    state.db.add_log(
        "info",
        &format!(
            "已同步全部博主已下载记录表：更新 {} 个目录，共记录 {} 条作品（新增补录 {} 条）",
            res.synced_folders, res.total_entries, res.added_entries
        ),
    );
    state.emit_event(ServerEvent::CreatorsUpdated);
    Ok(Json(res))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoveLedgerEntryReq {
    creator_id: i64,
    #[serde(default)]
    aweme_id: String,
    #[serde(default)]
    normalized_title: String,
}

async fn remove_creator_ledger_entry_api(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<RemoveLedgerEntryReq>,
) -> ApiResult<usize> {
    let dl_dir = state.download_dir.clone();
    let db = state.db.clone();
    let removed = tokio::task::spawn_blocking(move || {
        douyin_core::creator_ledger::remove_creator_ledger_entry(
            &dl_dir,
            &db,
            req.creator_id,
            &req.aweme_id,
            &req.normalized_title,
        )
    })
    .await
    .map_err(err_500)?
    .map_err(err_500)?;
    Ok(Json(removed))
}

async fn get_sync_status(
    State(state): State<Arc<ServerState>>,
) -> Json<douyin_core::models::SyncSnapshot> {
    Json(state.get_snapshot())
}

async fn start_sync_now(State(state): State<Arc<ServerState>>) -> ApiResult<()> {
    if state.is_running.load(Ordering::SeqCst) {
        return Err(err_400("同步任务已在运行中"));
    }
    spawn_full_sync(state);
    Ok(Json(()))
}

async fn stop_sync(State(state): State<Arc<ServerState>>) -> ApiResult<()> {
    state.cancel_flag.store(true, Ordering::SeqCst);
    let _ = state
        .cdp
        .eval("window.__DY_ABORT_ALL__ = true; window.__DY_ABORT_REQ_ID__ = window.__DY_ACTIVE_POST_REQ_ID__;")
        .await;
    state.bridge_notify.notify_waiters();
    state.update_snapshot(|s| {
        s.message = "正在安全停止当前任务（已保留断点文件）...".to_string();
    });
    Ok(Json(()))
}

async fn retry_failed_works(State(state): State<Arc<ServerState>>) -> ApiResult<usize> {
    let count = state.db.retry_failed_works().map_err(err_500)?;
    state
        .db
        .add_log("info", &format!("已将 {} 条失败作品重新加入下载队列", count));
    state.emit_event(ServerEvent::CreatorsUpdated);
    Ok(Json(count))
}

async fn scan_duplicates_api(State(state): State<Arc<ServerState>>) -> ApiResult<()> {
    if !spawn_dedup_scan(state) {
        return Err(err_400("当前已有同步或检测任务正在运行，请等待完成后再试"));
    }
    Ok(Json(()))
}

async fn get_dedup_report_api(
    State(state): State<Arc<ServerState>>,
) -> Json<Option<douyin_core::models::DedupScanReport>> {
    let report = state.last_dedup_report.lock().ok().and_then(|g| g.clone());
    Json(report)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CleanDuplicatesReq {
    #[serde(default)]
    rel_paths: Vec<String>,
    #[serde(default)]
    clean_all: bool,
    #[serde(default)]
    excluded_group_ids: Vec<String>,
}

async fn clean_duplicates_api(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CleanDuplicatesReq>,
) -> ApiResult<douyin_core::models::DedupCleanResult> {
    let dl_dir = state.download_dir.clone();
    let db = state.db.clone();
    let paths: Vec<String> = if req.clean_all {
        let excluded: std::collections::HashSet<String> =
            req.excluded_group_ids.into_iter().collect();
        let report_opt = state.last_dedup_report.lock().ok().and_then(|g| g.clone());
        match report_opt {
            Some(rep) => rep
                .duplicate_groups
                .into_iter()
                .filter(|g| !excluded.contains(&g.group_id))
                .flat_map(|g| g.duplicates.into_iter())
                .flat_map(|d| d.rel_paths.into_iter())
                .collect(),
            None => Vec::new(),
        }
    } else {
        req.rel_paths
    };
    let res = tokio::task::spawn_blocking(move || {
        douyin_core::dedup::execute_dedup_clean(&dl_dir, &db, &paths)
    })
    .await
    .map_err(err_500)?
    .map_err(err_500)?;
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
    state.emit_event(ServerEvent::CreatorsUpdated);
    Ok(Json(res))
}

#[derive(Deserialize)]
struct LogsQuery {
    limit: Option<i64>,
}

async fn get_logs(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<LogsQuery>,
) -> ApiResult<Vec<douyin_core::models::LogEntry>> {
    state
        .db
        .get_logs(q.limit.unwrap_or(120))
        .map(Json)
        .map_err(err_500)
}
