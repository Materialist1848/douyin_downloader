use crate::models::{BridgeFollowingItem, BridgePostItem, LoginProfile};
use crate::scheduler::{handle_bridge_posts_page, AppState};
use anyhow::{anyhow, Result};
use chrono::Local;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

pub const BRIDGE_WINDOW_LABEL: &str = "douyin_bridge";
const BRIDGE_MSG_PREFIX: &str = "__DY_BRIDGE__:";

/// 注入到后台静默同源 WebView2 环境中的纯 API 工作脚本：
/// - 不弹窗、不跳转网页、不模拟点击或滚动 DOM
/// - 直接复用抖音同源上下文的 XMLHttpRequest（自动附带官方 bdms 签名与 Cookie）分页拉取 JSON
pub const BRIDGE_INIT_SCRIPT: &str = r##"
(function () {
  if (window.__DY_BRIDGE_INSTALLED__) return;
  window.__DY_BRIDGE_INSTALLED__ = true;

  function postToRust(type, payload) {
    try {
      if (window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === "function") {
        window.chrome.webview.postMessage(
          "__DY_BRIDGE__:" + JSON.stringify(Object.assign({ type: type }, payload || {}))
        );
      }
    } catch (e) {
      console.warn("[dy-bridge] postMessage error:", type, e);
    }
  }

  function bridgeLog(level, message) {
    postToRust("log", { level: level, message: message });
  }

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  // 后台静默时自动静音并暂停页面自身可能播放的任何音视频，节省 CPU 与带宽
  setInterval(() => {
    if (document.hidden || window.__DY_SILENT_MODE__) {
      const medias = document.querySelectorAll("video, audio");
      for (const m of medias) {
        try {
          m.muted = true;
          if (!m.paused) m.pause();
        } catch (_) {}
      }
    }
  }, 1500);

  // 使用页面原生 XMLHttpRequest 发起同源 GET 请求（由抖音同源环境自动附带合法签名与 Cookie）
  function dyGetJson(pathWithQuery) {
    return new Promise((resolve, reject) => {
      try {
        const xhr = new XMLHttpRequest();
        xhr.open("GET", pathWithQuery, true);
        xhr.withCredentials = true;
        xhr.setRequestHeader("Accept", "application/json, text/plain, */*");
        xhr.timeout = 25000;
        xhr.onload = function () {
          if (xhr.status >= 200 && xhr.status < 300) {
            try {
              const text = xhr.responseText || "";
              if (!text.trim()) {
                reject(new Error("接口返回空响应 (可能触发风控或未登录)"));
                return;
              }
              resolve(JSON.parse(text));
            } catch (err) {
              reject(new Error("解析接口 JSON 失败: " + String(err)));
            }
          } else {
            reject(new Error("HTTP 状态码异常: " + xhr.status));
          }
        };
        xhr.onerror = function () {
          reject(new Error("网络请求失败"));
        };
        xhr.ontimeout = function () {
          reject(new Error("接口请求超时"));
        };
        xhr.send();
      } catch (e) {
        reject(e);
      }
    });
  }

  // 解析单个作品（视频下无水印 MP4；图集与实况动态图严格只取静态图片，忽略图集背景音乐）
  function parseAwemeItem(item) {
    if (!item || !item.aweme_id) return null;
    const awemeId = String(item.aweme_id);
    const title = String(item.desc || "").trim();
    const createTime = Number(item.create_time || 0);
    const isTop = Boolean(item.is_top === 1 || item.is_top === true);

    const images = Array.isArray(item.images) ? item.images : [];
    const isImageSet = images.length > 0 || item.aweme_type === 68 || item.aweme_type === 150;

    if (isImageSet) {
      const staticUrls = [];
      for (const img of images) {
        if (!img) continue;
        const candidates = []
          .concat(Array.isArray(img.url_list) ? img.url_list : [])
          .concat(Array.isArray(img.download_url_list) ? img.download_url_list : []);
        const picked = candidates.find(
          (u) => typeof u === "string" && u.startsWith("http") && !u.toLowerCase().includes(".mp4")
        );
        if (picked) {
          staticUrls.push(picked);
        }
      }
      if (staticUrls.length === 0) return null;
      return {
        awemeId: awemeId,
        title: title,
        createTime: createTime,
        mediaType: "image_set",
        isTop: isTop,
        mediaUrls: staticUrls
      };
    }

    const video = item.video || {};
    const urlCandidates = []
      .concat(video.play_addr && Array.isArray(video.play_addr.url_list) ? video.play_addr.url_list : [])
      .concat(video.download_addr && Array.isArray(video.download_addr.url_list) ? video.download_addr.url_list : []);

    let videoUrl = urlCandidates.find((u) => typeof u === "string" && u.startsWith("http"));
    if (!videoUrl) return null;
    videoUrl = videoUrl.replace("/playwm/", "/play/");

    return {
      awemeId: awemeId,
      title: title,
      createTime: createTime,
      mediaType: "video",
      isTop: isTop,
      mediaUrls: [videoUrl]
    };
  }

  // 获取当前登录账号的 uid 与 sec_uid
  async function fetchSelfProfile() {
    const common =
      "device_platform=webapp&aid=6383&channel=channel_pc_web&publish_video_strategy_type=2&update_version_code=170400&pc_client_type=1&version_code=290100&version_name=29.1.0&cookie_enabled=true&platform=PC&downlink=10";
    const data = await dyGetJson("/aweme/v1/web/user/profile/self/?" + common);
    const user = data && (data.user || data.user_info);
    if (!user || (!user.sec_uid && !user.uid)) {
      throw new Error("未能获取到当前登录账号信息，请确认登录态未过期");
    }
    const avatar =
      (user.avatar_thumb && Array.isArray(user.avatar_thumb.url_list) && user.avatar_thumb.url_list[0]) || "";
    const profile = {
      uid: String(user.uid || ""),
      secUid: String(user.sec_uid || ""),
      nickname: String(user.nickname || "抖音用户"),
      avatarUrl: String(avatar),
      followingCount: Number(user.following_count || 0)
    };
    postToRust("self_profile", profile);
    return profile;
  }

  // 纯后台 API 分页拉取完整关注列表（无需打开任何弹窗或滚动页面）
  window.__dyApiFetchFollowings = async function () {
    if (window.__DY_FOLLOWINGS_RUNNING__) return;
    window.__DY_FOLLOWINGS_RUNNING__ = true;
    window.__DY_SILENT_MODE__ = true;
    window.__DY_ABORT_ALL__ = false;

    try {
      const me = await fetchSelfProfile();
      bridgeLog(
        "info",
        "已识别账号「" + me.nickname + "」（主页显示关注数: " + me.followingCount + "），开始后台拉取关注列表..."
      );

      const seen = new Set();
      let offset = 0;
      let maxTime = 0;
      let minTime = 0;
      let sourceType = 4; // 4: 综合排序（offset 递增）；若出现游标停滞可切换 1（按时间 max_time 递减）
      let hasMore = true;
      let pageGuard = 0;

      while (hasMore && !window.__DY_ABORT_ALL__ && pageGuard < 200) {
        pageGuard++;
        const qs =
          "device_platform=webapp&aid=6383&channel=channel_pc_web" +
          "&user_id=" + encodeURIComponent(me.uid) +
          "&sec_user_id=" + encodeURIComponent(me.secUid) +
          "&offset=" + offset +
          "&min_time=" + minTime +
          "&max_time=" + maxTime +
          "&count=20" +
          "&source_type=" + sourceType +
          "&gps_access=0&address_book_access=0&is_top=1" +
          "&update_version_code=170400&pc_client_type=1&version_code=290100&version_name=29.1.0&cookie_enabled=true&platform=PC&downlink=10";

        const data = await dyGetJson("/aweme/v1/web/user/following/list/?" + qs);
        if (data && data.status_code && data.status_code !== 0) {
          throw new Error("关注列表接口返回错误码: " + data.status_code + " " + (data.status_msg || ""));
        }

        const rawList = (data && Array.isArray(data.followings)) ? data.followings : [];
        const newItems = [];
        for (const u of rawList) {
          if (!u || !u.sec_uid) continue;
          const secUid = String(u.sec_uid);
          if (!seen.has(secUid)) {
            seen.add(secUid);
            newItems.push({
              secUid: secUid,
              uid: String(u.uid || ""),
              nickname: String(u.nickname || ""),
              uniqueId: String(u.unique_id || u.short_id || ""),
              avatarUrl: String(
                (u.avatar_thumb && Array.isArray(u.avatar_thumb.url_list) && u.avatar_thumb.url_list[0]) || ""
              )
            });
          }
        }

        hasMore = Boolean(data && data.has_more) && rawList.length > 0;
        postToRust("followings_page", { items: newItems, hasMore: hasMore });

        if (!hasMore) {
          break;
        }

        // 更新下一页分页游标
        if (sourceType === 4) {
          const nextOffset =
            typeof data.offset === "number" && data.offset > offset
              ? data.offset
              : offset + rawList.length;
          if (newItems.length === 0 && sourceType === 4) {
            // 若综合排序游标停滞，自动切换到按关注时间排序继续拉取
            sourceType = 1;
            offset = 0;
            maxTime = Number(data.min_time || Math.floor(Date.now() / 1000));
            minTime = 0;
          } else {
            offset = nextOffset;
          }
        } else {
          if (data.min_time && Number(data.min_time) !== maxTime) {
            maxTime = Number(data.min_time);
          } else {
            break;
          }
        }

        await sleep(400 + Math.floor(Math.random() * 350));
      }
    } catch (err) {
      bridgeLog("error", "后台拉取关注列表异常: " + String(err));
    } finally {
      window.__DY_FOLLOWINGS_RUNNING__ = false;
      postToRust("followings_done", {});
    }
  };

  // 纯后台 API 分页拉取指定博主的作品列表（每次调用绑定独立 reqId，彻底杜绝主号与小号连续扫描时的重入丢弃与完成信号串台）
  window.__dyApiFetchUserPosts = async function (targetSecUid, reqId) {
    const myReqId = Number(reqId || Date.now());
    window.__DY_ACTIVE_POST_REQ_ID__ = myReqId;
    window.__DY_SILENT_MODE__ = true;

    let pagesFetched = 0;
    let apiOk = true;

    try {
      let maxCursor = "0";
      let hasMore = true;
      let pageGuard = 0;

      while (
        hasMore &&
        window.__DY_ACTIVE_POST_REQ_ID__ === myReqId &&
        window.__DY_ABORT_REQ_ID__ !== myReqId &&
        !window.__DY_ABORT_ALL__ &&
        pageGuard < 500
      ) {
        pageGuard++;
        const qs =
          "device_platform=webapp&aid=6383&channel=channel_pc_web" +
          "&sec_user_id=" + encodeURIComponent(targetSecUid) +
          "&max_cursor=" + encodeURIComponent(String(maxCursor)) +
          "&locate_query=false&show_live_replay_strategy=1&need_time_list=1&time_list_query=0" +
          "&whale_cut_token=&cut_version=1&count=18&publish_video_strategy_type=2" +
          "&update_version_code=170400&pc_client_type=1&version_code=290100&version_name=29.1.0&cookie_enabled=true&platform=PC&downlink=10";

        const data = await dyGetJson("/aweme/v1/web/aweme/post/?" + qs);
        if (window.__DY_ACTIVE_POST_REQ_ID__ !== myReqId) {
          return;
        }
        if (data && data.status_code && data.status_code !== 0) {
          apiOk = false;
          bridgeLog("warn", "获取作品接口返回状态码: " + data.status_code);
          break;
        }

        pagesFetched++;
        const rawPosts = (data && Array.isArray(data.aweme_list)) ? data.aweme_list : [];
        const posts = [];
        for (const item of rawPosts) {
          const parsed = parseAwemeItem(item);
          if (parsed) posts.push(parsed);
        }

        hasMore = Boolean(data && data.has_more) && rawPosts.length > 0;
        postToRust("posts_page", {
          reqId: myReqId,
          secUid: targetSecUid,
          posts: posts,
          hasMore: hasMore
        });

        if (!hasMore || window.__DY_ABORT_REQ_ID__ === myReqId || window.__DY_ACTIVE_POST_REQ_ID__ !== myReqId) {
          break;
        }

        const nextCursor = data && data.max_cursor !== undefined ? String(data.max_cursor) : "";
        if (!nextCursor || nextCursor === "0" || nextCursor === String(maxCursor)) {
          break;
        }
        maxCursor = nextCursor;

        // 页间快速防抖停顿
        await sleep(350 + Math.floor(Math.random() * 350));
      }
    } catch (err) {
      apiOk = false;
      bridgeLog("error", "后台拉取博主作品异常: " + String(err));
    } finally {
      postToRust("posts_done", {
        reqId: myReqId,
        secUid: targetSecUid,
        pagesFetched: pagesFetched,
        apiOk: apiOk
      });
    }
  };

  // 页面加载完成后上报 ready 状态给 Rust
  function notifyReady() {
    window.__DY_API_READY__ = true;
    postToRust("ready", {});
  }

  if (document.readyState === "complete" || document.readyState === "interactive") {
    setTimeout(notifyReady, 1200);
  } else {
    window.addEventListener("DOMContentLoaded", () => setTimeout(notifyReady, 1200));
  }
})();
"##;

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

/// 为 Windows WebView2 挂载原生 WebMessageReceived 监听器
/// 注意：回调发生在 UI 主线程，收到字符串后立即 spawn 到 Tokio 异步运行时，绝不阻塞 UI 主线程！
#[cfg(windows)]
fn attach_native_message_listener(app: &AppHandle, win: &WebviewWindow) {
    use webview2_com::WebMessageReceivedEventHandler;
    use windows_core::PWSTR;

    let app_handle = app.clone();
    let _ = win.with_webview(move |platform_webview| unsafe {
        let controller = platform_webview.controller();
        if let Ok(core) = controller.CoreWebView2() {
            let handler = WebMessageReceivedEventHandler::create(Box::new(move |_webview, args| {
                if let Some(args) = args {
                    let mut raw_ptr = PWSTR::null();
                    if args.TryGetWebMessageAsString(&mut raw_ptr).is_ok() && !raw_ptr.is_null() {
                        if let Ok(text) = raw_ptr.to_string() {
                            if let Some(json_part) = text.strip_prefix(BRIDGE_MSG_PREFIX) {
                                let owned = json_part.to_string();
                                let app_clone = app_handle.clone();
                                tauri::async_runtime::spawn(async move {
                                    dispatch_bridge_message_async(app_clone, owned).await;
                                });
                            }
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

/// 确保抖音同源上下文已创建：
/// - `show = true`: 仅在用户主动点击“扫码登录”或需要手动过验证码时显示窗口
/// - `show = false`: 平时同步与 24h 巡检完全隐藏在后台静默运行，零弹窗打扰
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

    // 使用静态的搜索空白页或 404/discover 等不自动播放首页视频流的同源页面作为后台 API 宿主；
    // 若用户点击扫码登录（show=true）则打开抖音首页方便直接扫码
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
        .initialization_script(BRIDGE_INIT_SCRIPT);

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

/// 在后台同源上下文执行脚本
pub fn eval_bridge(app: &AppHandle, script: &str) -> Result<()> {
    let win = app
        .get_webview_window(BRIDGE_WINDOW_LABEL)
        .ok_or_else(|| anyhow!("后台抖音同源环境尚未初始化"))?;
    win.eval(script)
        .map_err(|e| anyhow!("执行同源 API 脚本失败: {}", e))?;
    Ok(())
}

/// 从 WebView2 提取当前抖音 Cookie 字符串（用于 Rust 端单线程下载媒体直链）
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

/// 判断 Cookie 中是否包含抖音已登录的关键凭证
pub fn has_login_cookie(cookie: &str) -> bool {
    cookie.split(';').any(|pair| {
        let mut parts = pair.trim().splitn(2, '=');
        let key = parts.next().unwrap_or("").trim();
        let val = parts.next().unwrap_or("").trim();
        !val.is_empty()
            && matches!(
                key,
                "sessionid" | "sessionid_ss" | "sid_tt" | "uid_tt" | "sid_guard"
            )
    })
}
