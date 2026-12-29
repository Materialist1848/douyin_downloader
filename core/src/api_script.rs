/// 共享的抖音同源 API 工作脚本（Windows 桌面 WebView2 与 Docker Headless Chromium 100% 共用）
///
/// 通信发送自动适配：
/// - Docker Headless Chromium（CDP `Runtime.addBinding`）：`window.__dyCdpSend(msg)`
/// - Windows Tauri WebView2：`window.chrome.webview.postMessage(msg)`
pub const API_WORKER_SCRIPT: &str = r##"
(function () {
  if (window.__DY_BRIDGE_INSTALLED__) return;
  window.__DY_BRIDGE_INSTALLED__ = true;

  function postToRust(type, payload) {
    try {
      const msg = "__DY_BRIDGE__:" + JSON.stringify(Object.assign({ type: type }, payload || {}));
      if (typeof window.__dyCdpSend === "function") {
        window.__dyCdpSend(msg);
        return;
      }
      if (window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === "function") {
        window.chrome.webview.postMessage(msg);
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

  // 纯后台 API 分页拉取完整关注列表（采用递增 reqId 取代死布尔锁，避免旧 XHR 挂起卡死新一轮同步）
  window.__dyApiFetchFollowings = async function () {
    const myFollowReqId = (window.__DY_FOLLOW_REQ_SEQ__ || 0) + 1;
    window.__DY_FOLLOW_REQ_SEQ__ = myFollowReqId;
    window.__DY_SILENT_MODE__ = true;
    window.__DY_ABORT_ALL__ = false;

    try {
      const me = await fetchSelfProfile();
      if (window.__DY_FOLLOW_REQ_SEQ__ !== myFollowReqId) return;
      bridgeLog(
        "info",
        "已识别账号「" + me.nickname + "」（主页显示关注数: " + me.followingCount + "），开始后台拉取关注列表..."
      );

      const seen = new Set();
      let offset = 0;
      let maxTime = 0;
      let minTime = 0;
      let sourceType = 4;
      let hasMore = true;
      let pageGuard = 0;

      while (
        hasMore &&
        !window.__DY_ABORT_ALL__ &&
        window.__DY_FOLLOW_REQ_SEQ__ === myFollowReqId &&
        pageGuard < 200
      ) {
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
        if (window.__DY_FOLLOW_REQ_SEQ__ !== myFollowReqId) return;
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

        if (sourceType === 4) {
          const nextOffset =
            typeof data.offset === "number" && data.offset > offset
              ? data.offset
              : offset + rawList.length;
          if (newItems.length === 0) {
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
      if (window.__DY_FOLLOW_REQ_SEQ__ === myFollowReqId) {
        bridgeLog("error", "后台拉取关注列表异常: " + String(err));
      }
    } finally {
      if (window.__DY_FOLLOW_REQ_SEQ__ === myFollowReqId) {
        postToRust("followings_done", {});
      }
    }
  };

  // 纯后台 API 分页拉取指定博主的作品列表（每次调用绑定独立 reqId 并重置中断标志，防止点停止后单博主同步永久跳过）
  window.__dyApiFetchUserPosts = async function (targetSecUid, reqId) {
    const myReqId = Number(reqId || Date.now());
    window.__DY_ACTIVE_POST_REQ_ID__ = myReqId;
    window.__DY_ABORT_ALL__ = false;
    window.__DY_ABORT_REQ_ID__ = null;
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

/// 判断 Cookie 字符串中是否包含抖音已登录的关键凭证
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

/// 校验短链/重定向目标是否属于抖音官方域名白名单（防止任意 URL SSRF）
fn is_allowed_douyin_url(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "https" | "http") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    h == "douyin.com"
        || h.ends_with(".douyin.com")
        || h == "iesdouyin.com"
        || h.ends_with(".iesdouyin.com")
}

fn shared_resolve_client() -> Option<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let policy = reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.stop()
                } else if !is_allowed_douyin_url(attempt.url()) {
                    attempt.error("已拦截非抖音域名重定向")
                } else {
                    attempt.follow()
                }
            });
            reqwest::Client::builder()
                .redirect(policy)
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .ok()
        })
        .as_ref()
}

/// 解析输入的主页链接、手机分享短链文案或纯 sec_uid
pub async fn resolve_sec_uid_from_input(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(id) = try_extract_user_path_sec_uid(trimmed) {
        return Ok(id);
    }

    if let Some(http_pos) = trimmed.find("http://").or_else(|| trimmed.find("https://")) {
        let url_candidate: String = trimmed[http_pos..]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '”' && *c != '"' && *c != '】')
            .collect();
        if let Ok(parsed) = reqwest::Url::parse(&url_candidate) {
            if !is_allowed_douyin_url(&parsed) {
                return Err("仅支持解析抖音官方域名（douyin.com / iesdouyin.com）链接".to_string());
            }
            if let Some(client) = shared_resolve_client() {
                if let Ok(resp) = client.get(parsed).send().await {
                    let final_url = resp.url().as_str();
                    if let Some(id) = try_extract_user_path_sec_uid(final_url) {
                        return Ok(id);
                    }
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
