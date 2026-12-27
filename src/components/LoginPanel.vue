<script setup lang="ts">
import { onUnmounted, ref } from "vue";
import { api } from "../api/tauri";
import type { LoginProfile, RuntimeInfo } from "../types";

const props = defineProps<{
  runtime: RuntimeInfo;
  login: LoginProfile;
}>();

const emit = defineEmits<{
  (e: "toast", msg: string): void;
  (e: "refresh"): void;
}>();

// Docker WebUI 实时交互画面状态（WebSocket Screencast + 实时鼠标事件透传，支持直接按住拖动滑块）
const qrLoading = ref(false);
const qrImageSrc = ref("");
const qrCaptchaRequired = ref(false);
const qrPageTitle = ref("");
const liveConnected = ref(false);
const qrImgEl = ref<HTMLImageElement | null>(null);
let liveWs: WebSocket | null = null;
let isPointerDown = false;
let lastMoveSentAt = 0;

// 手动粘贴 Cookie 状态
const showCookieInput = ref(false);
const cookieText = ref("");
const cookieSubmitting = ref(false);

// 导入 config.json 免登录
const configFileInput = ref<HTMLInputElement | null>(null);

function closeLiveSocket() {
  isPointerDown = false;
  liveConnected.value = false;
  if (liveWs) {
    try {
      liveWs.close();
    } catch {
      // ignore
    }
    liveWs = null;
  }
}

onUnmounted(() => {
  closeLiveSocket();
});

async function openLogin() {
  if (props.runtime.mode === "desktop") {
    try {
      await api.openDouyinLoginWindow();
      emit("toast", "已打开内置抖音窗口，请在弹窗中完成扫码登录");
    } catch (e) {
      emit("toast", String(e));
    }
    return;
  }

  // Docker WebUI：建立 WebSocket 实时画面与鼠标交互通道
  closeLiveSocket();
  qrLoading.value = true;
  try {
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    const wsUrl = `${proto}//${window.location.host}/api/login/live`;
    const ws = new WebSocket(wsUrl);
    liveWs = ws;

    ws.onopen = () => {
      liveConnected.value = true;
      qrLoading.value = false;
    };

    ws.onmessage = (ev) => {
      try {
        const msg = JSON.parse(String(ev.data || "{}"));
        if (msg.type === "frame" && msg.data) {
          const mime = msg.mime || "image/jpeg";
          qrImageSrc.value = `data:${mime};base64,${msg.data}`;
          qrLoading.value = false;
        } else if (msg.type === "status") {
          const prevCaptcha = qrCaptchaRequired.value;
          qrCaptchaRequired.value = Boolean(msg.captchaRequired);
          qrPageTitle.value = msg.pageTitle || "";
          if (prevCaptcha && !msg.captchaRequired) {
            emit("toast", "安全验证已通过！现在可以回到概览页点击「立即全量/增量同步」");
            emit("refresh");
          } else if (!props.login.loggedIn && msg.loggedIn && !msg.captchaRequired) {
            emit("toast", "扫码登录成功！登录凭证已自动保存到 /config/config.json");
            emit("refresh");
          }
        }
      } catch {
        // 忽略单帧解析错误
      }
    };

    ws.onerror = () => {
      qrLoading.value = false;
      emit("toast", "实时画面连接异常，请点击「打开内置浏览器画面」重试");
    };

    ws.onclose = () => {
      if (liveWs === ws) {
        liveWs = null;
      }
      liveConnected.value = false;
      isPointerDown = false;
      qrLoading.value = false;
    };
  } catch (e) {
    qrLoading.value = false;
    emit("toast", `启动实时交互画面失败：${String(e)}`);
  }
}

async function reloadBrowserPage() {
  if (liveWs && liveWs.readyState === WebSocket.OPEN) {
    liveWs.send(JSON.stringify({ type: "reload" }));
    emit("toast", "正在重新加载抖音页面...");
    return;
  }
  await openLogin();
}

async function refreshQrOnce() {
  qrLoading.value = true;
  try {
    const snap = await api.getLoginScreenshot();
    qrImageSrc.value = `data:image/png;base64,${snap.imageBase64}`;
    qrCaptchaRequired.value = Boolean(snap.captchaRequired);
    qrPageTitle.value = snap.pageTitle || "";
    if (snap.loggedIn && !snap.captchaRequired) {
      emit("toast", "当前已登录且无安全验证拦截");
      emit("refresh");
    }
  } catch (e) {
    emit("toast", String(e));
  } finally {
    qrLoading.value = false;
  }
}

/** 按图片真实像素分辨率（naturalWidth × naturalHeight）精准换算为容器内浏览器的视口坐标，零偏移 */
function toCdpPoint(ev: PointerEvent): { x: number; y: number } | null {
  const img = qrImgEl.value;
  if (!img) return null;
  const rect = img.getBoundingClientRect();
  if (!rect.width || !rect.height) return null;
  const natW = img.naturalWidth || 1280;
  const natH = img.naturalHeight || 800;
  const px = Math.max(0, Math.min(rect.width, ev.clientX - rect.left));
  const py = Math.max(0, Math.min(rect.height, ev.clientY - rect.top));
  return {
    x: (px / rect.width) * natW,
    y: (py / rect.height) * natH,
  };
}

function sendLiveMouse(type: string, x: number, y: number, buttons = 0) {
  if (liveWs && liveWs.readyState === WebSocket.OPEN) {
    liveWs.send(JSON.stringify({ type, x, y, buttons }));
  }
}

function handlePointerDown(ev: PointerEvent) {
  if (ev.button !== 0) return;
  ev.preventDefault();
  const pt = toCdpPoint(ev);
  if (!pt) return;
  isPointerDown = true;
  lastMoveSentAt = performance.now();
  (ev.currentTarget as HTMLElement)?.setPointerCapture?.(ev.pointerId);
  sendLiveMouse("mousePressed", pt.x, pt.y, 1);
}

function handlePointerMove(ev: PointerEvent) {
  if (!isPointerDown) return;
  ev.preventDefault();
  const now = performance.now();
  if (now - lastMoveSentAt < 22) return;
  lastMoveSentAt = now;
  const pt = toCdpPoint(ev);
  if (!pt) return;
  sendLiveMouse("mouseMoved", pt.x, pt.y, 1);
}

function handlePointerUp(ev: PointerEvent) {
  if (!isPointerDown) return;
  ev.preventDefault();
  isPointerDown = false;
  const pt = toCdpPoint(ev);
  if (pt) {
    sendLiveMouse("mouseMoved", pt.x, pt.y, 1);
    sendLiveMouse("mouseReleased", pt.x, pt.y, 0);
  }
}

async function hideLogin() {
  closeLiveSocket();
  qrImageSrc.value = "";
  await api.hideDouyinWindow();
}

async function checkLogin() {
  try {
    const profile = await api.checkLoginStatus();
    if (profile.loggedIn) {
      emit("toast", `检测到已登录：${profile.nickname}，会话已自动备份至 config.json`);
      emit("refresh");
    } else {
      emit("toast", "暂未检测到登录凭证，请完成扫码或导入 config.json / Cookie");
    }
  } catch (e) {
    emit("toast", String(e));
  }
}

async function submitCookie() {
  if (!cookieText.value.trim()) {
    emit("toast", "请先粘贴 Cookie 字符串");
    return;
  }
  cookieSubmitting.value = true;
  try {
    const profile = await api.importCookieDirect(cookieText.value.trim());
    cookieText.value = "";
    showCookieInput.value = false;
    emit("toast", `Cookie 导入成功（${profile.nickname}），已自动写入 config.json`);
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  } finally {
    cookieSubmitting.value = false;
  }
}

function triggerConfigImport() {
  configFileInput.value?.click();
}

async function handleConfigFileChange(ev: Event) {
  const input = ev.target as HTMLInputElement;
  const file = input.files?.[0];
  if (!file) return;
  try {
    const text = await file.text();
    const res = await api.importConfigJson(text);
    emit(
      "toast",
      `配置恢复成功！登录态: ${res.authRestored ? "已恢复" : "无"}，导入 ${res.creatorsImported} 位博主 / ${res.accountsImported} 个账号`
    );
    emit("refresh");
  } catch (e) {
    emit("toast", `导入 config.json 失败：${String(e)}`);
  } finally {
    input.value = "";
  }
}

async function clearLogin() {
  try {
    closeLiveSocket();
    qrImageSrc.value = "";
    await api.clearLoginProfile();
    emit("toast", "已清除登录状态记录");
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  }
}
</script>

<template>
  <div>
    <div class="page-header">
      <h2 class="page-title">抖音账号登录</h2>
    </div>

    <div class="card">
      <h3 class="card-title">当前会话状态</h3>
      <div v-if="login.loggedIn" style="margin-bottom: 16px;">
        <div style="display: flex; align-items: center; gap: 10px; margin-bottom: 8px;">
          <span class="badge badge-green">已登录</span>
          <strong style="font-size: 16px;">{{ login.nickname }}</strong>
        </div>
        <div style="font-size: 13px; color: var(--text-muted);">
          UID：{{ login.uid || "-" }} · Cookie 更新时间：{{ login.cookieUpdatedAt || "-" }}
        </div>
      </div>
      <div v-else style="margin-bottom: 16px;">
        <span class="badge badge-amber">尚未登录</span>
        <p style="font-size: 13px; color: var(--text-muted); margin-top: 8px;">
          <template v-if="runtime.mode === 'docker'">
            你可以点击下方「加载二维码扫码登录」直接在网页里扫码，也可以直接导入桌面端导出的
            <code>config.json</code> 一键恢复登录态与大小号配置，免反复扫码。
          </template>
          <template v-else>
            点击下方按钮会弹出内置抖音网页窗口扫码登录；登录成功后自动收起窗口并同步保存到
            <code>config.json</code>，支持导入 Docker / 另一台电脑免重复登录。
          </template>
        </p>
      </div>

      <div class="btn-group">
        <button class="btn btn-primary" :disabled="qrLoading" @click="openLogin">
          <template v-if="runtime.mode === 'docker'">
            {{ qrLoading ? "正在加载页面..." : "打开内置浏览器画面（扫码 / 过验证）" }}
          </template>
          <template v-else>
            {{ login.loggedIn ? "打开内置抖音窗口（查看/过验证）" : "打开抖音扫码登录窗口" }}
          </template>
        </button>
        <button class="btn" @click="checkLogin">我已扫码，立即检测登录</button>
        <button class="btn" @click="triggerConfigImport">导入 config.json 免扫码登录</button>
        <button class="btn" @click="showCookieInput = !showCookieInput">手动粘贴 Cookie</button>
        <button v-if="runtime.mode === 'desktop'" class="btn" @click="hideLogin">
          隐藏内置窗口
        </button>
        <button v-if="login.loggedIn" class="btn btn-danger" @click="clearLogin">
          清除登录状态
        </button>
      </div>

      <input
        ref="configFileInput"
        type="file"
        accept=".json,application/json"
        style="display: none;"
        @change="handleConfigFileChange"
      />

      <!-- Docker WebUI 实时互动浏览器画面（直接按住滑块实时拖动，无虚线） -->
      <div v-if="runtime.mode === 'docker' && qrImageSrc" style="margin-top: 16px;">
        <div
          v-if="qrCaptchaRequired"
          style="margin-bottom: 10px; padding: 10px 12px; border-radius: 8px; background: #fff7ed; border: 1px solid #fdba74; color: #9a3412; font-size: 13px;"
        >
          <strong>检测到抖音安全验证（{{ qrPageTitle || "验证码中间页" }}）：</strong>
          请直接在下方实时画面上<strong>按住滑块按钮向右拖动</strong>，拼图块会实时跟随你的鼠标移动，对齐缺口后松手即可。
        </div>
        <div
          style="display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px; gap: 8px; flex-wrap: wrap;"
        >
          <span style="font-size: 13px; color: var(--text-muted);">
            <span
              class="badge"
              :class="liveConnected ? 'badge-green' : 'badge-amber'"
              style="margin-right: 6px;"
            >
              {{ liveConnected ? "实时互动已连接" : "重连中" }}
            </span>
            直接像操作远程桌面一样点击或按住滑块拖动即可：
          </span>
          <div class="btn-group">
            <button class="btn btn-sm" :disabled="qrLoading" @click="reloadBrowserPage">
              重新加载抖音
            </button>
            <button class="btn btn-sm" :disabled="qrLoading" @click="refreshQrOnce">
              刷新一帧
            </button>
            <button class="btn btn-sm" @click="hideLogin">关闭画面</button>
          </div>
        </div>
        <div
          style="display: inline-block; width: 100%; max-width: 960px; user-select: none; touch-action: none;"
          @pointerdown="handlePointerDown"
          @pointermove="handlePointerMove"
          @pointerup="handlePointerUp"
          @pointercancel="handlePointerUp"
          @dragstart.prevent
        >
          <img
            ref="qrImgEl"
            :src="qrImageSrc"
            alt="容器内抖音实时画面"
            draggable="false"
            style="display: block; width: 100%; border-radius: 8px; border: 1px solid var(--border); cursor: pointer; user-select: none; -webkit-user-drag: none;"
          />
        </div>
      </div>

      <!-- 手动粘贴 Cookie 区域 -->
      <div v-if="showCookieInput" style="margin-top: 16px; padding-top: 14px; border-top: 1px solid var(--border);">
        <label style="display: block; font-size: 13px; font-weight: 600; margin-bottom: 6px;">
          粘贴浏览器抖音 Cookie（需包含 sessionid / sid_tt 等字段）：
        </label>
        <textarea
          v-model="cookieText"
          class="input"
          rows="3"
          style="width: 100%; font-family: Consolas, monospace; font-size: 12px;"
          placeholder="sessionid=...; sid_tt=...; uid_tt=..."
        />
        <div class="btn-group" style="margin-top: 8px;">
          <button class="btn btn-primary btn-sm" :disabled="cookieSubmitting" @click="submitCookie">
            {{ cookieSubmitting ? "导入中..." : "确认导入 Cookie" }}
          </button>
          <button class="btn btn-sm" @click="showCookieInput = false">取消</button>
        </div>
      </div>
    </div>

    <div class="card">
      <h3 class="card-title">免反复登录说明</h3>
      <ul style="margin: 0; padding-left: 20px; line-height: 1.8; color: var(--text-muted); font-size: 13px;">
        <li>登录成功后，系统会自动将登录态、Cookie、定时规则和大小号分组写入 <code>config.json</code>。</li>
        <li>在桌面端登录好后，可在「软件设置」导出 <code>config.json</code> 并直接放入 Docker 的 <code>/config/config.json</code>（或在 WebUI 一键导入），Docker 启动即自动登录，无需重复扫码。</li>
      </ul>
    </div>
  </div>
</template>
