use anyhow::{anyhow, Context, Result};
use douyin_core::api_script::API_WORKER_SCRIPT;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;

const CDP_PORT: u16 = 9222;
const BRIDGE_MSG_PREFIX: &str = "__DY_BRIDGE__:";

/// 页面基本状态（用于判断是否落入抖音「验证码中间页」）
#[derive(Debug, Clone, Default)]
pub struct PageStateInfo {
    pub url: String,
    pub title: String,
    pub is_captcha: bool,
}

/// 轻量隐藏自动化特征，避免 Headless 环境下 `navigator.webdriver === true` 误触发验证中间页
const STEALTH_INIT_SCRIPT: &str = r#"
(function () {
  try {
    Object.defineProperty(navigator, 'webdriver', { get: () => undefined });
  } catch (_) {}
  try {
    Object.defineProperty(navigator, 'languages', { get: () => ['zh-CN', 'zh', 'en'] });
  } catch (_) {}
})();
"#;

/// 供上层回调的桥接消息处理器
pub type BridgeMessageCallback = Arc<dyn Fn(String) + Send + Sync>;

struct ActiveCdpSession {
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    next_id: AtomicU64,
}

/// 纯 Rust Chrome DevTools Protocol (CDP) 控制器，驱动 Docker 容器内的 Headless Chromium
pub struct CdpBridge {
    profile_dir: PathBuf,
    on_bridge_msg: BridgeMessageCallback,
    child: Mutex<Option<Child>>,
    session: Mutex<Option<Arc<ActiveCdpSession>>>,
    frame_tx: broadcast::Sender<String>,
    screencast_clients: AtomicUsize,
    last_activity: std::sync::Mutex<Instant>,
    http: reqwest::Client,
}

impl CdpBridge {
    pub fn new(config_dir: &Path, on_bridge_msg: BridgeMessageCallback) -> Self {
        let profile_dir = config_dir.join("browser_profile");
        let (frame_tx, _) = broadcast::channel(8);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            profile_dir,
            on_bridge_msg,
            child: Mutex::new(None),
            session: Mutex::new(None),
            frame_tx,
            screencast_clients: AtomicUsize::new(0),
            last_activity: std::sync::Mutex::new(Instant::now()),
            http,
        }
    }

    /// 刷新最近活动时刻，防止正在使用或同步期间被空闲回收
    fn touch_activity(&self) {
        if let Ok(mut guard) = self.last_activity.lock() {
            *guard = Instant::now();
        }
    }

    /// 订阅实时 Screencast 视频帧（JPEG base64）
    pub fn subscribe_frames(&self) -> broadcast::Receiver<String> {
        self.frame_tx.subscribe()
    }

    /// 空闲回收：当无实时画面连接且空闲超过阈值时，优雅退出 Headless Chromium 释放 50% CPU 与 600MB+ 内存
    /// （`/config/browser_profile` 持久化在磁盘上，登录态与已通过的验证状态不会丢失，下次同步自动按需重启）
    pub async fn shutdown_if_idle(&self, idle_threshold_secs: u64) -> bool {
        if self.screencast_clients.load(Ordering::SeqCst) > 0 {
            return false;
        }
        let idle_elapsed = self
            .last_activity
            .lock()
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        if idle_elapsed < idle_threshold_secs {
            return false;
        }

        let has_running_child = {
            let mut guard = self.child.lock().await;
            match guard.as_mut() {
                Some(ch) => ch.try_wait().ok().flatten().is_none(),
                None => false,
            }
        };
        if !has_running_child {
            return false;
        }

        // 先尝试通过 CDP Browser.close 通知 Chromium 正常落盘 profile 并退出
        let active_sess = self.session.lock().await.take();
        if let Some(sess) = active_sess {
            let _ = tokio::time::timeout(
                Duration::from_millis(1500),
                self.send_cmd_on(&sess, "Browser.close", json!({})),
            )
            .await;
        }

        let mut child_guard = self.child.lock().await;
        if let Some(mut ch) = child_guard.take() {
            let exited_gracefully = tokio::time::timeout(Duration::from_secs(3), ch.wait())
                .await
                .is_ok();
            if !exited_gracefully {
                let _ = ch.kill().await;
                let _ = ch.wait().await;
            }
            return true;
        }
        false
    }

    fn find_chromium_binary() -> Result<String> {
        if let Ok(custom) = std::env::var("CHROMIUM_BIN") {
            if !custom.trim().is_empty() && Path::new(&custom).exists() {
                return Ok(custom);
            }
        }
        let candidates = [
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
        ];
        for c in candidates {
            if Path::new(c).exists() {
                return Ok(c.to_string());
            }
        }
        Err(anyhow!(
            "未找到 Chromium 可执行文件，请在 Docker 镜像中安装 chromium 或设置 CHROMIUM_BIN"
        ))
    }

    /// 公开方法：确保浏览器已启动并连上 CDP（首次启动保持空白页，绝不在注入 Cookie 前裸连抖音）
    pub async fn connect_if_needed(&self) -> Result<()> {
        let _ = self.ensure_connected().await?;
        Ok(())
    }

    /// 内部方法：确保 Headless Chromium 已运行且 CDP WebSocket 已连上并注入同源脚本
    async fn ensure_connected(&self) -> Result<Arc<ActiveCdpSession>> {
        {
            let guard = self.session.lock().await;
            if let Some(ref s) = *guard {
                if !s.tx.is_closed() {
                    return Ok(s.clone());
                }
            }
        }

        // 启动 Chromium（若尚未运行或已退出）：统一先打开 about:blank，待注入 Cookie 后再访问抖音
        {
            let mut child_guard = self.child.lock().await;
            let need_spawn = match child_guard.as_mut() {
                Some(ch) => ch.try_wait().ok().flatten().is_some(),
                None => true,
            };
            if need_spawn {
                let bin = Self::find_chromium_binary()?;
                let _ = tokio::fs::create_dir_all(&self.profile_dir).await;
                // 清理异常退出可能遗留的 SingletonLock
                let _ = tokio::fs::remove_file(self.profile_dir.join("SingletonLock")).await;

                let child = Command::new(&bin)
                    .args([
                        "--headless=new",
                        "--no-sandbox",
                        "--disable-setuid-sandbox",
                        "--disable-dev-shm-usage",
                        "--disable-gpu",
                        "--disable-software-rasterizer",
                        "--disable-blink-features=AutomationControlled",
                        "--mute-audio",
                        "--lang=zh-CN",
                        "--window-size=1280,820",
                        &format!("--remote-debugging-port={}", CDP_PORT),
                        "--remote-debugging-address=127.0.0.1",
                        &format!("--user-data-dir={}", self.profile_dir.to_string_lossy()),
                        "about:blank",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .with_context(|| format!("启动 Headless Chromium ({}) 失败", bin))?;
                *child_guard = Some(child);
            }
        }

        // 等待 CDP HTTP 端点就绪并获取页面目标的 WebSocket 地址
        let ws_url = self.wait_for_page_ws_url().await?;
        let (ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .context("连接 Chromium CDP WebSocket 失败")?;

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let sess = Arc::new(ActiveCdpSession {
            tx,
            pending: pending.clone(),
            next_id: AtomicU64::new(1),
        });

        // 写协程
        tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                if ws_sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        });

        // 读协程：分发 CDP 命令响应、Runtime.bindingCalled 桥接事件以及 Page.screencastFrame 实时帧
        let pending_reader = pending.clone();
        let cb = self.on_bridge_msg.clone();
        let frame_tx = self.frame_tx.clone();
        let ack_sess = sess.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = ws_source.next().await {
                let Message::Text(txt) = msg else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    if let Some(waiter) = pending_reader.lock().await.remove(&id) {
                        if let Some(err) = val.get("error") {
                            let _ = waiter.send(Err(anyhow!("CDP 错误: {}", err)));
                        } else {
                            let _ = waiter.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                    continue;
                }

                let method = val.get("method").and_then(|v| v.as_str());
                if method == Some("Page.screencastFrame") {
                    if let Some(params) = val.get("params") {
                        if let Some(session_id) = params.get("sessionId").and_then(|v| v.as_i64()) {
                            let ack_id = ack_sess.next_id.fetch_add(1, Ordering::SeqCst);
                            let ack_msg = json!({
                                "id": ack_id,
                                "method": "Page.screencastFrameAck",
                                "params": { "sessionId": session_id }
                            })
                            .to_string();
                            let _ = ack_sess.tx.send(ack_msg);
                        }
                        if let Some(data) = params.get("data").and_then(|v| v.as_str()) {
                            let _ = frame_tx.send(data.to_string());
                        }
                    }
                    continue;
                }

                if method == Some("Runtime.bindingCalled") {
                    if let Some(params) = val.get("params") {
                        if params.get("name").and_then(|v| v.as_str()) == Some("__dyCdpSend") {
                            if let Some(payload) = params.get("payload").and_then(|v| v.as_str()) {
                                if let Some(json_part) = payload.strip_prefix(BRIDGE_MSG_PREFIX) {
                                    cb(json_part.to_string());
                                }
                            }
                        }
                    }
                }
            }
            // 连接断开后唤醒所有未完成的请求
            let mut map = pending_reader.lock().await;
            for (_, waiter) in map.drain() {
                let _ = waiter.send(Err(anyhow!("CDP 连接已断开")));
            }
        });

        // 初始化必要的 CDP 域与原生绑定
        self.send_cmd_on(&sess, "Runtime.enable", json!({})).await?;
        self.send_cmd_on(&sess, "Page.enable", json!({})).await?;
        self.send_cmd_on(&sess, "Network.enable", json!({})).await?;
        // 锁定精确内容视口尺寸为 1280x800 (DPR=1)，消除 --headless=new 浏览器顶栏导致的 Y 坐标偏移
        let _ = self
            .send_cmd_on(
                &sess,
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": 1280,
                    "height": 800,
                    "deviceScaleFactor": 1,
                    "mobile": false
                }),
            )
            .await;

        // 基于真实 Chromium 内核版本动态生成不含 Headless 标识的 UA，避免版本号与 Client Hints 冲突
        if let Ok(ver_info) = self.send_cmd_on(&sess, "Browser.getVersion", json!({})).await {
            if let Some(raw_ua) = ver_info.get("userAgent").and_then(|v| v.as_str()) {
                let clean_ua = raw_ua.replace("HeadlessChrome/", "Chrome/");
                let _ = self
                    .send_cmd_on(
                        &sess,
                        "Emulation.setUserAgentOverride",
                        json!({
                            "userAgent": clean_ua,
                            "acceptLanguage": "zh-CN,zh;q=0.9"
                        }),
                    )
                    .await;
            }
        }

        self.send_cmd_on(
            &sess,
            "Runtime.addBinding",
            json!({ "name": "__dyCdpSend" }),
        )
        .await?;
        self.send_cmd_on(
            &sess,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": STEALTH_INIT_SCRIPT }),
        )
        .await?;
        self.send_cmd_on(
            &sess,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": API_WORKER_SCRIPT }),
        )
        .await?;
        let _ = self
            .send_cmd_on(
                &sess,
                "Runtime.evaluate",
                json!({ "expression": API_WORKER_SCRIPT }),
            )
            .await;

        *self.session.lock().await = Some(sess.clone());
        Ok(sess)
    }

    async fn wait_for_page_ws_url(&self) -> Result<String> {
        let list_url = format!("http://127.0.0.1:{}/json/list", CDP_PORT);
        for _ in 0..40 {
            if let Ok(resp) = self.http.get(&list_url).send().await {
                if let Ok(targets) = resp.json::<Vec<Value>>().await {
                    if let Some(ws) = targets
                        .iter()
                        .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                        .and_then(|t| t.get("webSocketDebuggerUrl"))
                        .and_then(|v| v.as_str())
                    {
                        return Ok(ws.to_string());
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(anyhow!("等待 Chromium CDP 端口 9222 就绪超时"))
    }

    async fn send_cmd_on(
        &self,
        sess: &Arc<ActiveCdpSession>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        self.touch_activity();
        let id = sess.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        sess.pending.lock().await.insert(id, tx);

        let body = json!({
            "id": id,
            "method": method,
            "params": params
        })
        .to_string();

        sess.tx
            .send(body)
            .map_err(|_| anyhow!("发送 CDP 指令失败，连接已关闭"))?;

        tokio::time::timeout(Duration::from_secs(20), rx)
            .await
            .map_err(|_| anyhow!("CDP 指令 {} 响应超时", method))?
            .map_err(|_| anyhow!("CDP 指令 {} 等待通道已关闭", method))?
    }

    /// 导航页面到指定抖音地址并重新确保工作脚本存在
    pub async fn navigate(&self, url: &str) -> Result<()> {
        let sess = self.ensure_connected().await?;
        self.send_cmd_on(&sess, "Page.navigate", json!({ "url": url }))
            .await?;
        tokio::time::sleep(Duration::from_millis(2400)).await;
        let _ = self
            .send_cmd_on(
                &sess,
                "Runtime.evaluate",
                json!({ "expression": API_WORKER_SCRIPT }),
            )
            .await;
        Ok(())
    }

    /// 在当前抖音同源页面执行脚本
    pub async fn eval(&self, expression: &str) -> Result<()> {
        let sess = self.ensure_connected().await?;
        // 每次执行前确保工作脚本已挂载（防止页面刷新后丢失）
        let _ = self
            .send_cmd_on(
                &sess,
                "Runtime.evaluate",
                json!({ "expression": API_WORKER_SCRIPT }),
            )
            .await;
        self.send_cmd_on(
            &sess,
            "Runtime.evaluate",
            json!({ "expression": expression }),
        )
        .await?;
        Ok(())
    }

    /// 检查当前浏览器页面 URL、标题以及是否停留在抖音「验证码中间页」或弹出可见滑块验证
    pub async fn inspect_page_state(&self) -> Result<PageStateInfo> {
        let sess = self.ensure_connected().await?;
        let expr = r#"
        (function () {
          var title = String(document.title || '');
          var url = String(location.href || '');
          var isTitleCaptcha = title.indexOf('验证码') !== -1 || title.indexOf('安全验证') !== -1;

          function isVisibleEl(el) {
            if (!el) return false;
            var style = window.getComputedStyle(el);
            if (!style || style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {
              return false;
            }
            var rect = el.getBoundingClientRect();
            return rect.width >= 100 && rect.height >= 100;
          }

          var hasVisibleCaptcha = false;
          // 检查真实可见的验证码 iframe，严格排除抖音正常页面常驻的隐藏 rmc-nocaptcha iframe
          var iframes = document.querySelectorAll('iframe');
          for (var i = 0; i < iframes.length; i++) {
            var src = String(iframes[i].getAttribute('src') || '');
            if (src.indexOf('nocaptcha') !== -1) continue;
            if ((src.indexOf('/verifycenter/captcha') !== -1 || src.indexOf('verify.zijieapi.com') !== -1) && isVisibleEl(iframes[i])) {
              hasVisibleCaptcha = true;
              break;
            }
          }
          if (!hasVisibleCaptcha) {
            var boxes = document.querySelectorAll('#captcha_container, .captcha_verify_container, #secsdk-captcha-drag-wrapper');
            for (var j = 0; j < boxes.length; j++) {
              if (isVisibleEl(boxes[j])) {
                hasVisibleCaptcha = true;
                break;
              }
            }
          }

          var isCaptcha = isTitleCaptcha || hasVisibleCaptcha;
          return JSON.stringify({ url: url, title: title, isCaptcha: isCaptcha });
        })()
        "#;
        let res = self
            .send_cmd_on(
                &sess,
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
            )
            .await?;
        let raw = res
            .pointer("/result/value")
            .and_then(|v| v.as_str())
            .unwrap_or("{}");
        let parsed: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
        Ok(PageStateInfo {
            url: parsed
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            title: parsed
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            is_captcha: parsed
                .get("isCaptcha")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        })
    }

    /// 从 Chromium 读取当前抖音域的完整 Cookie 字符串
    pub async fn extract_cookie(&self) -> Result<String> {
        let sess = self.ensure_connected().await?;
        let res = self
            .send_cmd_on(
                &sess,
                "Network.getCookies",
                json!({ "urls": ["https://www.douyin.com", "https://douyin.com"] }),
            )
            .await?;
        let cookies = res
            .get("cookies")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let joined = cookies
            .iter()
            .filter_map(|c| {
                let name = c.get("name")?.as_str()?;
                let val = c.get("value")?.as_str()?;
                Some(format!("{}={}", name, val))
            })
            .collect::<Vec<_>>()
            .join("; ");
        Ok(joined)
    }

    /// 将从 `config.json` 或手动粘贴的 Cookie 字符串注入到容器内 Chromium（在空白页先注入再打开抖音，最大程度避免触发验证码中间页）
    pub async fn inject_cookie_string(&self, cookie_str: &str) -> Result<usize> {
        if cookie_str.trim().is_empty() {
            return Ok(0);
        }
        let sess = self.ensure_connected().await?;
        let mut count = 0usize;
        for pair in cookie_str.split(';') {
            let trimmed = pair.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.splitn(2, '=');
            let name = parts.next().unwrap_or("").trim();
            let value = parts.next().unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            let mut payload = json!({
                "name": name,
                "value": value,
                "url": "https://www.douyin.com/",
                "path": "/",
                "secure": true
            });
            // `__Host-` 前缀 Cookie 按规范不能设置 domain，其余挂到 `.douyin.com` 全子域共享
            if !name.starts_with("__Host-") {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("domain".to_string(), json!(".douyin.com"));
                }
            }
            let _ = self.send_cmd_on(&sess, "Network.setCookie", payload).await;
            count += 1;
        }
        // 注入完 Cookie 后导航至已登录个人页（比 /discover 精选页更少触发风控验证码）
        let _ = self.navigate("https://www.douyin.com/user/self").await;
        Ok(count)
    }

    /// 启动 CDP 实时 Screencast 推帧（带多端引用计数，多标签页同时查看互不误停）
    pub async fn start_screencast(&self) -> Result<()> {
        self.touch_activity();
        let prev = self.screencast_clients.fetch_add(1, Ordering::SeqCst);
        let sess = match self.ensure_connected().await {
            Ok(s) => s,
            Err(e) => {
                self.screencast_clients.fetch_sub(1, Ordering::SeqCst);
                return Err(e);
            }
        };
        if prev == 0 {
            let _ = self
                .send_cmd_on(
                    &sess,
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width": 1280,
                        "height": 800,
                        "deviceScaleFactor": 1,
                        "mobile": false
                    }),
                )
                .await;
            let _ = self.send_cmd_on(&sess, "Page.stopScreencast", json!({})).await;
            if let Err(e) = self
                .send_cmd_on(
                    &sess,
                    "Page.startScreencast",
                    json!({
                        "format": "jpeg",
                        "quality": 78,
                        "maxWidth": 1280,
                        "maxHeight": 800,
                        "everyNthFrame": 1
                    }),
                )
                .await
            {
                self.screencast_clients.fetch_sub(1, Ordering::SeqCst);
                return Err(e);
            }
        }
        Ok(())
    }

    /// 停止实时 Screencast 推帧（仅当最后一个客户端断开时真正停止推流）
    pub async fn stop_screencast(&self) {
        self.touch_activity();
        let mut prev = self.screencast_clients.load(Ordering::SeqCst);
        while prev > 0 {
            match self.screencast_clients.compare_exchange(
                prev,
                prev - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }
        if prev <= 1 {
            if let Some(sess) = self.session.lock().await.clone() {
                if !sess.tx.is_closed() {
                    let _ = self.send_cmd_on(&sess, "Page.stopScreencast", json!({})).await;
                }
            }
        }
    }

    /// 实时透传单次底层鼠标事件（mousePressed / mouseMoved / mouseReleased），实现真正跟手拖动
    pub async fn dispatch_mouse_event(
        &self,
        event_type: &str,
        x: f64,
        y: f64,
        button: &str,
        buttons: i32,
        click_count: i32,
    ) -> Result<()> {
        let sess = self.ensure_connected().await?;
        let mut params = json!({
            "type": event_type,
            "x": x,
            "y": y,
            "buttons": buttons,
        });
        if !button.is_empty() && button != "none" {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("button".to_string(), json!(button));
            }
        }
        if click_count > 0 {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("clickCount".to_string(), json!(click_count));
            }
        }
        self.send_cmd_on(&sess, "Input.dispatchMouseEvent", params)
            .await?;
        Ok(())
    }

    /// 截取当前浏览器画面（PNG base64），用于在 WebUI 中展示扫码或安全验证界面
    pub async fn capture_screenshot_base64(&self) -> Result<String> {
        let sess = self.ensure_connected().await?;
        let res = self
            .send_cmd_on(
                &sess,
                "Page.captureScreenshot",
                json!({ "format": "png", "fromSurface": true }),
            )
            .await?;
        let data = res
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("获取浏览器截图失败"))?;
        Ok(data.to_string())
    }

    /// 在浏览器画面指定坐标模拟一次鼠标点击
    pub async fn click_at(&self, x: f64, y: f64) -> Result<()> {
        let sess = self.ensure_connected().await?;
        let _ = self
            .send_cmd_on(
                &sess,
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": x, "y": y }),
            )
            .await;
        for ev_type in ["mousePressed", "mouseReleased"] {
            let _ = self
                .send_cmd_on(
                    &sess,
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": ev_type,
                        "x": x,
                        "y": y,
                        "button": "left",
                        "clickCount": 1
                    }),
                )
                .await;
        }
        Ok(())
    }

    /// 忠实执行用户在 WebUI 画面上的鼠标拖拽操作（便于用户手动完成滑块安全验证）
    pub async fn drag(&self, start_x: f64, start_y: f64, end_x: f64, end_y: f64) -> Result<()> {
        let sess = self.ensure_connected().await?;
        let _ = self
            .send_cmd_on(
                &sess,
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": start_x, "y": start_y }),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = self
            .send_cmd_on(
                &sess,
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": start_x,
                    "y": start_y,
                    "button": "left",
                    "buttons": 1,
                    "clickCount": 1
                }),
            )
            .await;

        let steps = 20usize;
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            // 平滑缓出插值，贴近真实手动拖拽移动
            let ease = 1.0 - (1.0 - t).powi(2);
            let cur_x = start_x + (end_x - start_x) * ease;
            let cur_y = start_y + (end_y - start_y) * t;
            let _ = self
                .send_cmd_on(
                    &sess,
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseMoved",
                        "x": cur_x,
                        "y": cur_y,
                        "button": "left",
                        "buttons": 1
                    }),
                )
                .await;
            tokio::time::sleep(Duration::from_millis(16)).await;
        }

        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = self
            .send_cmd_on(
                &sess,
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": end_x,
                    "y": end_y,
                    "button": "left",
                    "buttons": 0,
                    "clickCount": 1
                }),
            )
            .await;
        Ok(())
    }
}
