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

// Docker WebUI 实时浏览器画面状态（支持扫码登录与手动滑块过验证）
const qrLoading = ref(false);
const qrImageBase64 = ref("");
const qrCaptchaRequired = ref(false);
const qrPageTitle = ref("");
const qrImgEl = ref<HTMLImageElement | null>(null);
const dragState = ref<{
  active: boolean;
  startX: number;
  startY: number;
  curX: number;
  curY: number;
} | null>(null);
let pollTimer: number | null = null;

// 手动粘贴 Cookie 状态
const showCookieInput = ref(false);
const cookieText = ref("");
const cookieSubmitting = ref(false);

// 导入 config.json 免登录
const configFileInput = ref<HTMLInputElement | null>(null);

function stopQrPolling() {
  if (pollTimer) {
    window.clearInterval(pollTimer);
    pollTimer = null;
  }
}

onUnmounted(() => {
  stopQrPolling();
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

  // Docker WebUI：打开内置 Headless Chromium 并拉取实时画面（支持扫码或手动拖动滑块过验证）
  qrLoading.value = true;
  try {
    const res = await api.openLoginQr();
    qrImageBase64.value = res.imageBase64;
    qrCaptchaRequired.value = Boolean(res.captchaRequired);
    qrPageTitle.value = res.pageTitle || "";
    if (res.captchaRequired) {
      emit("toast", "检测到抖音安全验证（验证码中间页），请在下方画面直接按住滑块拖动完成验证");
    } else if (res.loggedIn) {
      emit("toast", "容器浏览器已登录且页面正常（如需检查或处理验证可直接在画面操作）");
      emit("refresh");
    } else {
      emit("toast", "已加载抖音页面，请用手机抖音扫码或点击右上角登录（画面每 3 秒自动刷新）");
    }
    stopQrPolling();
    pollTimer = window.setInterval(async () => {
      if (dragState.value?.active) return;
      try {
        const snap = await api.getLoginScreenshot();
        const prevCaptcha = qrCaptchaRequired.value;
        qrImageBase64.value = snap.imageBase64;
        qrCaptchaRequired.value = Boolean(snap.captchaRequired);
        qrPageTitle.value = snap.pageTitle || "";
        if (prevCaptcha && !snap.captchaRequired) {
          emit("toast", "安全验证已通过！现在可以回到概览页点击「立即全量/增量同步」");
          emit("refresh");
        } else if (!props.login.loggedIn && snap.loggedIn && !snap.captchaRequired) {
          stopQrPolling();
          qrImageBase64.value = "";
          emit("toast", "扫码登录成功！登录凭证已自动保存到 /config/config.json");
          emit("refresh");
        }
      } catch {
        // 忽略单次轮询超时
      }
    }, 3000);
  } catch (e) {
    emit("toast", `启动容器浏览器失败：${String(e)}`);
  } finally {
    qrLoading.value = false;
  }
}

async function reloadBrowserPage() {
  qrLoading.value = true;
  try {
    const snap = await api.reloadLoginPage();
    qrImageBase64.value = snap.imageBase64;
    qrCaptchaRequired.value = Boolean(snap.captchaRequired);
    qrPageTitle.value = snap.pageTitle || "";
    emit(
      "toast",
      snap.captchaRequired
        ? "已重载页面（仍需完成安全验证，请拖动下方滑块）"
        : "已重新加载抖音页面"
    );
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  } finally {
    qrLoading.value = false;
  }
}

async function refreshQrOnce() {
  qrLoading.value = true;
  try {
    const snap = await api.getLoginScreenshot();
    qrImageBase64.value = snap.imageBase64;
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

function getRelativePoint(ev: PointerEvent): { px: number; py: number; cdpX: number; cdpY: number } | null {
  const img = qrImgEl.value;
  if (!img) return null;
  const rect = img.getBoundingClientRect();
  if (!rect.width || !rect.height) return null;
  const px = Math.max(0, Math.min(rect.width, ev.clientX - rect.left));
  const py = Math.max(0, Math.min(rect.height, ev.clientY - rect.top));
  return {
    px,
    py,
    cdpX: (px / rect.width) * 1280,
    cdpY: (py / rect.height) * 820,
  };
}

function handlePointerDown(ev: PointerEvent) {
  if (ev.button !== 0 || qrLoading.value) return;
  const pt = getRelativePoint(ev);
  if (!pt) return;
  (ev.currentTarget as HTMLElement)?.setPointerCapture?.(ev.pointerId);
  dragState.value = {
    active: true,
    startX: pt.px,
    startY: pt.py,
    curX: pt.px,
    curY: pt.py,
  };
}

function handlePointerMove(ev: PointerEvent) {
  if (!dragState.value?.active) return;
  const pt = getRelativePoint(ev);
  if (!pt) return;
  dragState.value.curX = pt.px;
  dragState.value.curY = pt.py;
}

async function handlePointerUp(ev: PointerEvent) {
  const ds = dragState.value;
  if (!ds?.active) return;
  dragState.value = null;
  const img = qrImgEl.value;
  if (!img) return;
  const rect = img.getBoundingClientRect();
  if (!rect.width || !rect.height) return;

  const pt = getRelativePoint(ev);
  const endPx = pt ? pt.px : ds.curX;
  const endPy = pt ? pt.py : ds.curY;
  const dist = Math.hypot(endPx - ds.startX, endPy - ds.startY);

  const sx = (ds.startX / rect.width) * 1280;
  const sy = (ds.startY / rect.height) * 820;
  const ex = (endPx / rect.width) * 1280;
  const ey = (endPy / rect.height) * 820;

  qrLoading.value = true;
  try {
    const prevCaptcha = qrCaptchaRequired.value;
    const snap =
      dist >= 6
        ? await api.dragLoginPage(sx, sy, ex, ey)
        : await api.clickLoginPage(ex, ey);
    qrImageBase64.value = snap.imageBase64;
    qrCaptchaRequired.value = Boolean(snap.captchaRequired);
    qrPageTitle.value = snap.pageTitle || "";
    if (prevCaptcha && !snap.captchaRequired) {
      emit("toast", "安全验证已通过！现在可以回到概览页点击「立即全量/增量同步」");
      emit("refresh");
    } else if (!props.login.loggedIn && snap.loggedIn && !snap.captchaRequired) {
      stopQrPolling();
      qrImageBase64.value = "";
      emit("toast", "登录成功！");
      emit("refresh");
    }
  } catch (e) {
    emit("toast", String(e));
  } finally {
    qrLoading.value = false;
  }
}

async function hideLogin() {
  stopQrPolling();
  qrImageBase64.value = "";
  await api.hideDouyinWindow();
}

async function checkLogin() {
  try {
    const profile = await api.checkLoginStatus();
    if (profile.loggedIn) {
      stopQrPolling();
      qrImageBase64.value = "";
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
    stopQrPolling();
    qrImageBase64.value = "";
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

      <!-- Docker WebUI 内嵌扫码/过验证实时画面（支持点击与按住拖动滑块） -->
      <div v-if="runtime.mode === 'docker' && qrImageBase64" style="margin-top: 16px;">
        <div
          v-if="qrCaptchaRequired"
          style="margin-bottom: 10px; padding: 10px 12px; border-radius: 8px; background: #fff7ed; border: 1px solid #fdba74; color: #9a3412; font-size: 13px;"
        >
          <strong>检测到抖音安全验证（{{ qrPageTitle || "验证码中间页" }}）：</strong>
          请直接在下方画面上<strong>按住滑块按钮向右拖动到缺口位置松手</strong>，通过后会自动恢复正常。
        </div>
        <div
          style="display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px; gap: 8px; flex-wrap: wrap;"
        >
          <span style="font-size: 13px; color: var(--text-muted);">
            容器内抖音实时画面（支持<strong>点击</strong>与<strong>鼠标按住拖动滑块</strong>）：
          </span>
          <div class="btn-group">
            <button class="btn btn-sm" :disabled="qrLoading" @click="reloadBrowserPage">
              重新加载抖音
            </button>
            <button class="btn btn-sm" :disabled="qrLoading" @click="refreshQrOnce">
              刷新画面
            </button>
            <button class="btn btn-sm" @click="hideLogin">关闭画面</button>
          </div>
        </div>
        <div
          style="position: relative; display: inline-block; width: 100%; max-width: 860px; user-select: none; touch-action: none;"
          @pointerdown="handlePointerDown"
          @pointermove="handlePointerMove"
          @pointerup="handlePointerUp"
        >
          <img
            ref="qrImgEl"
            :src="`data:image/png;base64,${qrImageBase64}`"
            alt="容器内抖音实时画面"
            draggable="false"
            style="display: block; width: 100%; border-radius: 8px; border: 1px solid var(--border); cursor: crosshair; user-select: none; -webkit-user-drag: none;"
          />
          <svg
            v-if="dragState?.active"
            style="position: absolute; inset: 0; width: 100%; height: 100%; pointer-events: none;"
          >
            <line
              :x1="dragState.startX"
              :y1="dragState.startY"
              :x2="dragState.curX"
              :y2="dragState.curY"
              stroke="#2563eb"
              stroke-width="3"
              stroke-dasharray="6 4"
            />
            <circle :cx="dragState.startX" :cy="dragState.startY" r="6" fill="#2563eb" />
            <circle :cx="dragState.curX" :cy="dragState.curY" r="6" fill="#16a34a" />
          </svg>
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
