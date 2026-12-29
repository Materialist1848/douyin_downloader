use crate::scheduler::{handle_bridge_posts_page, AppState};
use anyhow::{anyhow, Result};
use chrono::Local;
use douyin_core::api_script::API_WORKER_SCRIPT;
use douyin_core::models::{BridgeFollowingItem, BridgePostItem, LoginProfile};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

pub use douyin_core::api_script::has_login_cookie;

pub const BRIDGE_WINDOW_LABEL: &str = "douyin_bridge";
const BRIDGE_MSG_PREFIX: &str = "__DY_BRIDGE__:";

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
    #[serde(default)]
    reason: String,
}

/// 在 Tokio 异步任务中处理桥接消息（严禁在 WebView2 UI 主线程回调中直接同步调用窗口/Cookie API）
async fn dispatch_bridge_message_async(app: AppHandle, raw_json: String) {
    let env = match serde_json::from_str::<BridgeEnvelope>(&raw_json) {
        Ok(v) => v,
        Err(e) => {
            let state = app.state::<Arc<AppState>>();
            state
                .db
                .add_log("error", &format!("解析桥接消息失败: {}", e));
            return;
        }
    };
    let state = app.state::<Arc<AppState>>();

    match env.msg_type.as_str() {
        "ready" => {
            state.bridge_ready.store(true, Ordering::SeqCst);
            state.bridge_notify.notify_waiters();
        }
        "log" => {
            state.db.add_log(&env.level, &env.message);
        }
        "self_profile" | "self" => {
            if let Ok(cookie) = extract_bridge_cookie(&app) {
                if !cookie.is_empty() {
                    let _ = state.db.save_cookie(&cookie);
                }
            }
            let profile = LoginProfile {
                logged_in: true,
                uid: env.uid,
                sec_uid: env.sec_uid,
                nickname: env.nickname.clone(),
                avatar_url: env.avatar_url,
                cookie_updated_at: Some(Local::now().format("%Y-%m-%d %H:%M:%S").to_string()),
            };
            let _ = state.db.save_login_profile(&profile);
            state.persist_config_backup();
            let _ = app.emit("login-updated", profile);
        }
        "followings_page" => {
            let total_so_far = if let Ok(mut sess) = state.bridge_session.lock() {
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
            state.update_snapshot(&app, |s| {
                s.message = format!("正在后台同步关注列表，已获取 {} 位关注者...", total_so_far);
            });
            if !env.has_more {
                state.bridge_notify.notify_waiters();
            }
        }
        "followings_done" => {
            if let Ok(mut sess) = state.bridge_session.lock() {
                sess.followings_done = true;
            }
            state.bridge_notify.notify_waiters();
        }
        "posts_page" => {
            let should_stop = handle_bridge_posts_page(
                &app,
                state.inner(),
                env.req_id,
                &env.posts,
                env.has_more,
            );
            if should_stop {
                if let Some(rid) = env.req_id {
                    let _ = eval_bridge(&app, &format!("window.__DY_ABORT_REQ_ID__ = {};", rid));
                }
            }
        }
        "posts_done" => {
            let mut matched = false;
            if let Ok(mut sess) = state.bridge_session.lock() {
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
                state.bridge_notify.notify_waiters();
            }
        }
        "captcha" => {
            state.trigger_captcha_pause(&app, &env.reason);
        }
        _ => {}
    }
}

#[cfg(windows)]
fn attach_native_message_listener(app: &AppHandle, win: &WebviewWindow) {
    use tokio::sync::mpsc;
    use webview2_com::{take_pwstr, WebMessageReceivedEventHandler};
    use windows_core::PWSTR;

    // 单消费者 FIFO 队列严格保序消费桥接消息，彻底杜绝末页 `posts_page` 与 `posts_done` 并发抢跑丢页
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel::<String>();
    let app_consumer = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(json_part) = msg_rx.recv().await {
            dispatch_bridge_message_async(app_consumer.clone(), json_part).await;
        }
    });

    let _ = win.with_webview(move |platform_webview| unsafe {
        let controller = platform_webview.controller();
        if let Ok(core) = controller.CoreWebView2() {
            let handler = WebMessageReceivedEventHandler::create(Box::new(move |_webview, args| {
                if let Some(args) = args {
                    // 校验消息来源严格属于抖音官方域名，防第三方页面伪造
                    let mut source_ptr = PWSTR::null();
                    let source_ok = if args.Source(&mut source_ptr).is_ok() && !source_ptr.is_null() {
                        let src = take_pwstr(source_ptr);
                        src.starts_with("https://www.douyin.com/")
                            || src.starts_with("https://douyin.com/")
                            || src == "https://www.douyin.com"
                    } else {
                        false
                    };
                    if !source_ok {
                        return Ok(());
                    }

                    // 使用 take_pwstr 读取并自动 CoTaskMemFree 释放 COM 堆内存，彻底根治堆内存泄漏
                    let mut raw_ptr = PWSTR::null();
                    if args.TryGetWebMessageAsString(&mut raw_ptr).is_ok() && !raw_ptr.is_null() {
                        let text = take_pwstr(raw_ptr);
                        if let Some(json_part) = text.strip_prefix(BRIDGE_MSG_PREFIX) {
                            let _ = msg_tx.send(json_part.to_string());
                        }
                    }
                }
                Ok(())
            }));
            let mut token = 0i64;
            let _ = core.add_WebMessageReceived(&handler, &mut token);
        }
    });
}

#[cfg(not(windows))]
fn attach_native_message_listener(_app: &AppHandle, _win: &WebviewWindow) {}

/// 将导入的 Cookie 字符串写入内置 WebView2（支持导入 config.json 后免重新扫码登录）
#[cfg(windows)]
pub fn inject_cookie_to_webview(app: &AppHandle, cookie_str: &str) -> Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
    use windows_core::{Interface, HSTRING};

    if cookie_str.trim().is_empty() {
        return Ok(());
    }
    let win = ensure_bridge_window(app, false)?;
    let pairs: Vec<(String, String)> = cookie_str
        .split(';')
        .filter_map(|p| {
            let mut parts = p.trim().splitn(2, '=');
            let k = parts.next()?.trim();
            let v = parts.next()?.trim();
            if k.is_empty() {
                None
            } else {
                Some((k.to_string(), v.to_string()))
            }
        })
        .collect();

    let _ = win.with_webview(move |platform_webview| unsafe {
        let controller = platform_webview.controller();
        if let Ok(core) = controller.CoreWebView2() {
            if let Ok(core2) = core.cast::<ICoreWebView2_2>() {
                if let Ok(mgr) = core2.CookieManager() {
                    let domain = HSTRING::from(".douyin.com");
                    let path = HSTRING::from("/");
                    for (name, val) in pairs {
                        let n = HSTRING::from(&name);
                        let v = HSTRING::from(&val);
                        if let Ok(cookie) = mgr.CreateCookie(&n, &v, &domain, &path) {
                            let _ = cookie.SetIsSecure(true);
                            let _ = mgr.AddOrUpdateCookie(&cookie);
                        }
                    }
                }
            }
        }
    });

    if let Ok(url) = Url::parse("https://www.douyin.com/discover") {
        let _ = win.navigate(url);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn inject_cookie_to_webview(_app: &AppHandle, _cookie_str: &str) -> Result<()> {
    Ok(())
}

pub fn ensure_bridge_window(app: &AppHandle, show: bool) -> Result<WebviewWindow> {
    if let Some(win) = app.get_webview_window(BRIDGE_WINDOW_LABEL) {
        if show {
            let _ = win.show();
            let _ = win.unminimize();
            let _ = win.set_focus();
        }
        return Ok(win);
    }

    let state = app.state::<Arc<AppState>>();
    state.bridge_ready.store(false, Ordering::SeqCst);

    let data_dir: PathBuf = app
        .path()
        .app_local_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("webview_profile");
    let _ = std::fs::create_dir_all(&data_dir);

    let target_url = if show {
        "https://www.douyin.com/"
    } else {
        "https://www.douyin.com/discover"
    };
    let url = Url::parse(target_url).map_err(|e| anyhow!("解析抖音 URL 失败: {}", e))?;

    let builder = WebviewWindowBuilder::new(app, BRIDGE_WINDOW_LABEL, WebviewUrl::External(url))
        .title("抖音扫码登录窗口（登录成功后将自动收起）")
        .inner_size(1080.0, 740.0)
        .center()
        .visible(show)
        .focused(show)
        .skip_taskbar(!show)
        .data_directory(data_dir)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .initialization_script(API_WORKER_SCRIPT);

    let win = builder
        .build()
        .map_err(|e| anyhow!("创建内置抖音上下文失败: {}", e))?;

    attach_native_message_listener(app, &win);

    let win_clone = win.clone();
    win.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = win_clone.hide();
        }
    });

    Ok(win)
}

pub fn eval_bridge(app: &AppHandle, script: &str) -> Result<()> {
    let win = app
        .get_webview_window(BRIDGE_WINDOW_LABEL)
        .ok_or_else(|| anyhow!("后台抖音同源环境尚未初始化"))?;
    win.eval(script)
        .map_err(|e| anyhow!("执行同源 API 脚本失败: {}", e))?;
    Ok(())
}

pub fn extract_bridge_cookie(app: &AppHandle) -> Result<String> {
    let win = app
        .get_webview_window(BRIDGE_WINDOW_LABEL)
        .ok_or_else(|| anyhow!("内置抖音环境尚未打开"))?;
    let url = Url::parse("https://www.douyin.com")?;
    let cookies = win
        .cookies_for_url(url)
        .map_err(|e| anyhow!("读取 WebView Cookie 失败: {}", e))?;
    let joined = cookies
        .into_iter()
        .map(|c| format!("{}={}", c.name(), c.value()))
        .collect::<Vec<_>>()
        .join("; ");
    Ok(joined)
}
