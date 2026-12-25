<script setup lang="ts">
import { computed, ref } from "vue";
import { api } from "../api/tauri";
import type { CreatorWithAccounts, RuntimeInfo } from "../types";

const props = defineProps<{
  runtime: RuntimeInfo;
  creators: CreatorWithAccounts[];
}>();

const emit = defineEmits<{
  (e: "toast", msg: string): void;
  (e: "refresh"): void;
}>();

const keyword = ref("");
const selectedIds = ref<number[]>([]);

// 合并弹窗状态
const showMergeModal = ref(false);
const mergeTargetId = ref<number | null>(null);
const mergeNewName = ref("");

// 手动添加小号弹窗状态
const showAddModal = ref(false);
const addTargetCreatorId = ref<number | null>(null);
const addInput = ref("");
const addNickname = ref("");
const addLabel = ref("小号");

// 重命名弹窗状态
const editingCreator = ref<CreatorWithAccounts | null>(null);
const editDisplayName = ref("");

const filteredCreators = computed(() => {
  const q = keyword.value.trim().toLowerCase();
  if (!q) return props.creators;
  return props.creators.filter(
    (c) =>
      c.creator.displayName.toLowerCase().includes(q) ||
      c.creator.folderName.toLowerCase().includes(q) ||
      c.accounts.some(
        (a) =>
          a.nickname.toLowerCase().includes(q) ||
          a.secUid.toLowerCase().includes(q)
      )
  );
});

const selectedCreators = computed(() =>
  props.creators.filter((c) => selectedIds.value.includes(c.creator.id))
);

function toggleSelect(id: number) {
  if (selectedIds.value.includes(id)) {
    selectedIds.value = selectedIds.value.filter((x) => x !== id);
  } else {
    selectedIds.value = [...selectedIds.value, id];
  }
}

function openMergeModal() {
  if (selectedCreators.value.length < 2) {
    emit("toast", "请先勾选至少 2 个博主（大号和小号）再合并");
    return;
  }
  mergeTargetId.value = selectedCreators.value[0].creator.id;
  mergeNewName.value = selectedCreators.value[0].creator.displayName;
  showMergeModal.value = true;
}

async function confirmMerge() {
  if (!mergeTargetId.value) return;
  const sources = selectedIds.value.filter((id) => id !== mergeTargetId.value);
  try {
    const res = await api.mergeCreators(
      mergeTargetId.value,
      sources,
      mergeNewName.value.trim() || undefined
    );
    showMergeModal.value = false;
    selectedIds.value = [];
    emit(
      "toast",
      `合并成功！已绑定 ${res.mergedAccounts} 个账号并自动迁移 ${res.movedFiles} 个历史文件`
    );
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  }
}

function openAddModal(creatorId: number | null) {
  addTargetCreatorId.value = creatorId;
  addInput.value = "";
  addNickname.value = "";
  addLabel.value = creatorId ? "小号" : "主号";
  showAddModal.value = true;
}

async function confirmAddManual() {
  if (!addInput.value.trim()) {
    emit("toast", "请输入抖音主页链接或 sec_uid");
    return;
  }
  try {
    await api.addManualAccount(
      addTargetCreatorId.value,
      addInput.value.trim(),
      addNickname.value.trim(),
      addLabel.value.trim() || "小号"
    );
    showAddModal.value = false;
    emit("toast", "已成功绑定账号到清单");
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  }
}

async function handleSplit(secUid: string) {
  try {
    await api.splitAccount(secUid);
    emit("toast", "已将该账号拆分为独立博主");
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  }
}

async function handleDeactivate(secUid: string, nickname: string) {
  try {
    await api.deactivateAccount(secUid);
    emit("toast", `已将「${nickname}」移出同步清单（本地文件已保留）`);
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  }
}

async function handleToggleEnabled(item: CreatorWithAccounts) {
  try {
    await api.updateCreator(
      item.creator.id,
      item.creator.displayName,
      !item.creator.enabled
    );
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  }
}

function openRename(item: CreatorWithAccounts) {
  editingCreator.value = item;
  editDisplayName.value = item.creator.displayName;
}

async function confirmRename() {
  if (!editingCreator.value) return;
  try {
    await api.updateCreator(
      editingCreator.value.creator.id,
      editDisplayName.value.trim(),
      editingCreator.value.creator.enabled
    );
    editingCreator.value = null;
    emit("toast", "已更新博主名称与对应文件夹");
    emit("refresh");
  } catch (e) {
    emit("toast", String(e));
  }
}

async function openCreatorFolder(folderName: string) {
  try {
    await api.openDownloadFolder(folderName);
  } catch (e) {
    emit("toast", String(e));
  }
}

async function handleSyncCreator(item: CreatorWithAccounts) {
  try {
    await api.syncCreatorNow(item.creator.id);
    emit("toast", `已开始后台同步「${item.creator.displayName}」（含全部大小号）`);
  } catch (e) {
    emit("toast", String(e));
  }
}
</script>

<template>
  <div>
    <div class="page-header">
      <h2 class="page-title">博主与大小号管理</h2>
      <div class="btn-group">
        <input
          v-model="keyword"
          class="input"
          placeholder="搜索博主名 / 文件夹 / sec_uid..."
          style="width: 240px;"
        />
        <button class="btn" @click="openAddModal(null)">+ 手动添加博主/小号</button>
        <button
          class="btn btn-primary"
          :disabled="selectedIds.length < 2"
          @click="openMergeModal"
        >
          合并选中为同一博主 ({{ selectedIds.length }})
        </button>
      </div>
    </div>

    <div class="card" style="padding: 12px 16px; background: #f8fafc;">
      <span style="font-size: 13px; color: var(--text-muted);">
        提示：勾选同一博主的大号与小号点击「合并选中为同一博主」，系统会自动把他们的视频统一归档到同一个文件夹，并迁移已有历史文件。取关的账号会在下次同步时自动移出本清单，但本地文件会完整保留。
      </span>
    </div>

    <div v-if="filteredCreators.length === 0" class="card" style="text-align: center; padding: 40px;">
      <p style="color: var(--text-muted); margin: 0 0 12px;">
        暂无博主记录。请先登录抖音账号并点击「立即同步」，或手动添加博主主页链接。
      </p>
    </div>

    <div v-for="item in filteredCreators" :key="item.creator.id" class="card">
      <div style="display: flex; justify-content: space-between; align-items: flex-start; gap: 12px;">
        <div style="display: flex; align-items: flex-start; gap: 10px;">
          <input
            type="checkbox"
            :checked="selectedIds.includes(item.creator.id)"
            style="margin-top: 4px; width: 16px; height: 16px; cursor: pointer;"
            @change="toggleSelect(item.creator.id)"
          />
          <div>
            <div style="display: flex; align-items: center; gap: 8px; flex-wrap: wrap;">
              <strong style="font-size: 16px;">{{ item.creator.displayName }}</strong>
              <span class="badge badge-blue">文件夹：{{ item.creator.folderName }}</span>
              <span class="badge badge-green">已下载 {{ item.totalDownloaded }}</span>
              <span v-if="item.pendingCount > 0" class="badge badge-amber">
                待下载 {{ item.pendingCount }}
              </span>
              <span v-if="item.failedCount > 0" class="badge badge-red">
                失败 {{ item.failedCount }}
              </span>
              <span v-if="!item.creator.enabled" class="badge">已暂停同步</span>
            </div>

            <div style="margin-top: 10px; display: flex; flex-direction: column; gap: 6px;">
              <div
                v-for="acc in item.accounts"
                :key="acc.secUid"
                style="display: flex; align-items: center; gap: 8px; font-size: 13px; background: var(--surface-alt); padding: 6px 10px; border-radius: 6px; border: 1px solid #eef2f7;"
              >
                <span class="badge" :class="acc.label === '主号' ? 'badge-blue' : ''">
                  {{ acc.label }}
                </span>
                <strong>{{ acc.nickname }}</strong>
                <span style="color: var(--text-muted); font-size: 12px;">
                  ({{ acc.source === 'manual' ? '手动绑定' : '关注同步' }} · 已下 {{ acc.downloadedCount }})
                </span>
                <span
                  v-if="acc.lastSyncedAt"
                  style="color: var(--text-muted); font-size: 12px;"
                >
                  · 上次扫描 {{ acc.lastSyncedAt }}
                </span>
                <div style="margin-left: auto; display: flex; gap: 6px;">
                  <button
                    v-if="item.accounts.length > 1"
                    class="btn btn-sm"
                    @click="handleSplit(acc.secUid)"
                  >
                    解绑拆分
                  </button>
                  <button
                    v-if="acc.source === 'manual'"
                    class="btn btn-sm btn-danger"
                    @click="handleDeactivate(acc.secUid, acc.nickname)"
                  >
                    移出清单
                  </button>
                </div>
              </div>
            </div>
          </div>
        </div>

        <div class="btn-group" style="flex-shrink: 0;">
          <button class="btn btn-sm btn-primary" @click="handleSyncCreator(item)">
            同步此博主
          </button>
          <button
            v-if="runtime.mode === 'desktop'"
            class="btn btn-sm"
            @click="openCreatorFolder(item.creator.folderName)"
          >
            打开文件夹
          </button>
          <button class="btn btn-sm" @click="openAddModal(item.creator.id)">
            + 绑定小号
          </button>
          <button class="btn btn-sm" @click="openRename(item)">改名</button>
          <button class="btn btn-sm" @click="handleToggleEnabled(item)">
            {{ item.creator.enabled ? "暂停" : "启用" }}
          </button>
        </div>
      </div>
    </div>

    <!-- 合并大小号弹窗 -->
    <div v-if="showMergeModal" class="modal-mask" @click.self="showMergeModal = false">
      <div class="modal-box">
        <h3 class="card-title">合并多个账号为同一博主</h3>
        <p style="font-size: 13px; color: var(--text-muted); margin-top: 0;">
          所有选中账号的视频与图片将统一保存到同一个文件夹，合并前已下载的历史文件会自动迁移过去。
        </p>

        <div style="margin-bottom: 12px;">
          <label style="display: block; font-size: 13px; margin-bottom: 6px;">选择保留的主博主实体：</label>
          <select v-model="mergeTargetId" class="select" style="width: 100%;">
            <option
              v-for="c in selectedCreators"
              :key="c.creator.id"
              :value="c.creator.id"
            >
              {{ c.creator.displayName }}（文件夹：{{ c.creator.folderName }}）
            </option>
          </select>
        </div>

        <div style="margin-bottom: 16px;">
          <label style="display: block; font-size: 13px; margin-bottom: 6px;">合并后的主名称 / 文件夹名：</label>
          <input v-model="mergeNewName" class="input" style="width: 100%;" placeholder="留空则沿用主博主原名" />
        </div>

        <div class="btn-group" style="justify-content: flex-end;">
          <button class="btn" @click="showMergeModal = false">取消</button>
          <button class="btn btn-primary" @click="confirmMerge">确认合并并迁移文件</button>
        </div>
      </div>
    </div>

    <!-- 手动绑定小号弹窗 -->
    <div v-if="showAddModal" class="modal-mask" @click.self="showAddModal = false">
      <div class="modal-box">
        <h3 class="card-title">
          {{ addTargetCreatorId ? "为该博主绑定未关注的小号" : "手动添加抖音博主" }}
        </h3>

        <div style="margin-bottom: 12px;">
          <label style="display: block; font-size: 13px; margin-bottom: 6px;">抖音主页链接或 sec_uid：</label>
          <input
            v-model="addInput"
            class="input"
            style="width: 100%;"
            placeholder="例如 https://www.douyin.com/user/MS4wLjABAAAA..."
          />
        </div>

        <div style="margin-bottom: 12px;">
          <label style="display: block; font-size: 13px; margin-bottom: 6px;">账号昵称（备注名）：</label>
          <input v-model="addNickname" class="input" style="width: 100%;" placeholder="例如：某某的小号" />
        </div>

        <div style="margin-bottom: 16px;">
          <label style="display: block; font-size: 13px; margin-bottom: 6px;">标签：</label>
          <input v-model="addLabel" class="input" style="width: 100%;" placeholder="主号 / 小号 / 备用号" />
        </div>

        <div class="btn-group" style="justify-content: flex-end;">
          <button class="btn" @click="showAddModal = false">取消</button>
          <button class="btn btn-primary" @click="confirmAddManual">确认添加</button>
        </div>
      </div>
    </div>

    <!-- 重命名弹窗 -->
    <div v-if="editingCreator" class="modal-mask" @click.self="editingCreator = null">
      <div class="modal-box">
        <h3 class="card-title">修改博主名称与文件夹</h3>
        <div style="margin-bottom: 16px;">
          <label style="display: block; font-size: 13px; margin-bottom: 6px;">新名称（会同步重命名对应本地文件夹）：</label>
          <input v-model="editDisplayName" class="input" style="width: 100%;" />
        </div>
        <div class="btn-group" style="justify-content: flex-end;">
          <button class="btn" @click="editingCreator = null">取消</button>
          <button class="btn btn-primary" @click="confirmRename">保存</button>
        </div>
      </div>
    </div>
  </div>
</template>
