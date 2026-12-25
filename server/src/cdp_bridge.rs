use anyhow::{anyhow, Context, Result};
use douyin_core::api_script::API_WORKER_SCRIPT;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;

const CDP_PORT: u16 = 9222;
const BRIDGE_MSG_PREFIX: &str = "__DY_BRIDGE__:";
const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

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
    http: reqwest::Client,
}

impl CdpBridge {
    pub fn new(config_dir: &Path, on_bridge_msg: BridgeMessageCallback) -> Self {
        let profile_dir = config_dir.join("browser_profile");
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            profile_dir,
            on_bridge_msg,
            child: Mutex::new(None),
            session: Mutex::new(None),
            http,
        }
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

    /// 公开方法：确保浏览器已启动并连上 CDP
    pub async fn connect_if_needed(&self, initial_url: &str) -> Result<()> {
        let _ = self.ensure_connected(initial_url).await?;
        Ok(())
    }

    /// 内部方法：确保 Headless Chromium 已运行且 CDP WebSocket 已连上并注入同源脚本
    async fn ensure_connected(&self, initial_url: &str) -> Result<Arc<ActiveCdpSession>> {
        {
            let guard = self.session.lock().await;
            if let Some(ref s) = *guard {
                if !s.tx.is_closed() {
                    return Ok(s.clone());
                }
            }
        }

        // 启动 Chromium（若尚未运行或已退出）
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
                        &format!("--user-agent={}", DEFAULT_UA),
                        initial_url,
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

        // 读协程：分发 CDP 命令响应与 Runtime.bindingCalled 桥接事件
        let pending_reader = pending.clone();
        let cb = self.on_bridge_msg.clone();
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

                if val.get("method").and_then(|v| v.as_str()) == Some("Runtime.bindingCalled") {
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
        self.send_cmd_on(
            &sess,
            "Runtime.addBinding",
            json!({ "name": "__dyCdpSend" }),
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
        let sess = self.ensure_connected(url).await?;
        self.send_cmd_on(&sess, "Page.navigate", json!({ "url": url }))
            .await?;
        tokio::time::sleep(Duration::from_millis(1800)).await;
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
        let sess = self.ensure_connected("https://www.douyin.com/discover").await?;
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

    /// 从 Chromium 读取当前抖音域的完整 Cookie 字符串
    pub async fn extract_cookie(&self) -> Result<String> {
        let sess = self.ensure_connected("https://www.douyin.com/discover").await?;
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

    /// 将从 `config.json` 或手动粘贴的 Cookie 字符串注入到容器内 Chromium（实现导入 config 免重新扫码登录！）
    pub async fn inject_cookie_string(&self, cookie_str: &str) -> Result<usize> {
        if cookie_str.trim().is_empty() {
            return Ok(0);
        }
        let sess = self.ensure_connected("https://www.douyin.com/discover").await?;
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
            let _ = self
                .send_cmd_on(
                    &sess,
                    "Network.setCookie",
                    json!({
                        "name": name,
                        "value": value,
                        "domain": ".douyin.com",
                        "path": "/",
                        "secure": true
                    }),
                )
                .await;
            count += 1;
        }
        // 刷新一次抖音轻量页使注入的 Cookie 与 bdms 签名上下文生效
        let _ = self.navigate("https://www.douyin.com/discover").await;
        Ok(count)
    }

    /// 截取当前浏览器画面（PNG base64），用于在 WebUI 中直接展示抖音登录二维码供手机扫码
    pub async fn capture_screenshot_base64(&self) -> Result<String> {
        let sess = self.ensure_connected("https://www.douyin.com/").await?;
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

    /// 在浏览器画面指定坐标模拟一次鼠标点击（便于用户在 WebUI 扫码界面中点开登录弹窗或切换验证码）
    pub async fn click_at(&self, x: f64, y: f64) -> Result<()> {
        let sess = self.ensure_connected("https://www.douyin.com/").await?;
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
}
