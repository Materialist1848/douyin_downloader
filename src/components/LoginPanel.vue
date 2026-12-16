<script setup lang="ts">
import { api } from "../api/tauri";
import type { LoginProfile } from "../types";

defineProps<{
  login: LoginProfile;
}>();

const emit = defineEmits<{
  (e: "toast", msg: string): void;
  (e: "refresh"): void;
}>();

async function openLogin() {
  try {
    await api.openDouyinLoginWindow();
    emit("toast", "已打开内置抖音窗口，请在弹窗中完成扫码登录");
  } catch (e) {
    emit("toast", String(e));
  }
}

async function hideLogin() {
  await api.hideDouyinWindow();
}

async function checkLogin() {
  try {
    const profile = await api.checkLoginStatus();
    if (profile.loggedIn) {
      emit("toast", `检测到已登录：${profile.nickname}，会话已保存`);
      emit("refresh");
    } else {
      emit("toast", "暂未检测到登录凭证，请确认已在弹出窗口中完成扫码登录");
    }
  } catch (e) {
    emit("toast", String(e));
  }
}

async function clearLogin() {
  try {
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
          点击下方按钮会弹出内置 Edge WebView2 抖音网页窗口。请使用抖音 App 扫码登录；登录成功后系统会自动捕获账号信息与会话，无需手动复制 Cookie。
        </p>
      </div>

      <div class="btn-group">
        <button class="btn btn-primary" @click="openLogin">
          {{ login.loggedIn ? "打开内置抖音窗口（查看/过验证）" : "打开抖音扫码登录窗口" }}
        </button>
        <button class="btn" @click="checkLogin">我已扫码，立即检测登录</button>
        <button class="btn" @click="hideLogin">隐藏内置窗口到后台</button>
        <button v-if="login.loggedIn" class="btn btn-danger" @click="clearLogin">
          清除登录状态
        </button>
      </div>
    </div>

    <div class="card">
      <h3 class="card-title">使用说明</h3>
      <ul style="margin: 0; padding-left: 20px; line-height: 1.8; color: var(--text-muted); font-size: 13px;">
        <li>内置窗口使用独立持久化配置目录保存登录态，关闭软件重启后通常无需重复扫码。</li>
        <li>如果在后台 24 小时自动巡检中遇到抖音滑块验证码，软件会自动暂停并弹出此窗口，手动完成验证后点击“继续”即可。</li>
        <li>为了保护你的主号安全，本软件默认采用严格串行扫描 + 单线程下载（每次仅下 1 个视频）+ 随机冷却停顿。</li>
      </ul>
    </div>
  </div>
</template>
