<script setup lang="ts">
import { computed, ref } from "vue";
import { api } from "../api/tauri";
import type {
  CreatorLedgerEntry,
  CreatorWithAccounts,
  RuntimeInfo,
} from "../types";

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

// 博主「已下载记录表（已下载记录.csv）」弹窗状态
const syncingAllLedgers = ref(false);
const ledgerCreator = ref<CreatorWithAccounts | null>(null);
const ledgerFileName = ref("已下载记录.csv");
const ledgerEntries = ref<CreatorLedgerEntry[]>([]);
const ledgerLoading = ref(false);
const ledgerKeyword = ref("");
const ledgerPage = ref(1);
const LEDGER_PAGE_SIZE = 80;

const filteredLedgerEntries = computed(() => {
  const q = ledgerKeyword.value.trim().toLowerCase();
  if (!q) return ledgerEntries.value;
  return ledgerEntries.value.filter(
    (e) =>
      e.title.toLowerCase().includes(q) ||
      e.publishDate.toLowerCase().includes(q) ||
      e.awemeId.toLowerCase().includes(q) ||
      e.files.some((f) => f.toLowerCase().includes(q))
  );
});

const ledgerTotalPages = computed(() =>
  Math.max(1, Math.ceil(filteredLedgerEntries.value.length / LEDGER_PAGE_SIZE))
);

const pagedLedgerEntries = computed(() => {
  const start = (ledgerPage.value - 1) * LEDGER_PAGE_SIZE;
  return filteredLedgerEntries.value.slice(start, start + LEDGER_PAGE_SIZE);
});

async function handleSyncAllLedgers() {
  if (syncingAllLedgers.value) return;
  syncingAllLedgers.value = true;
  try {
    const res = await api.syncAllCreatorLedgers();
    emit(
      "toast",
      `已同步 ${res.syncedFolders} 个博主目录的已下载记录表，共 ${res.totalEntries} 条（新增补录 ${res.addedEntries} 条）`
    );
    emit("refresh");
  } catch (e) {
    emit("toast", `同步记录表失败：${String(e)}`);
  } finally {
    syncingAllLedgers.value = false;
  }
}

async function openCreatorLedger(item: CreatorWithAccounts, syncFromDisk = false) {
  ledgerCreator.value = item;
  ledgerLoading.value = true;
  if (!syncFromDisk) {
    ledgerKeyword.value = "";
    ledgerPage.value = 1;
  }
  try {
    const resp = await api.getCreatorLedger(item.creator.id, syncFromDisk);
    ledgerFileName.value = resp.ledgerFileName || "已下载记录.csv";
    ledgerEntries.value = resp.entries;
    if (syncFromDisk) {
      emit("toast", `已从磁盘补录更新「${item.creator.displayName}」的记录表（共 ${resp.entries.length} 条）`);
    }
  } catch (e) {
    emit("toast", `读取已下载记录表失败：${String(e)}`);
  } finally {
    ledgerLoading.value = false;
  }
}

async function handleRemoveLedgerEntry(entry: CreatorLedgerEntry) {
  if (!ledgerCreator.value) return;
  try {
    await api.removeCreatorLedgerEntry(
      ledgerCreator.value.creator.id,
      entry.awemeId,
      entry.normalizedTitle
    );
    ledgerEntries.value = ledgerEntries.value.filter(
      (e) =>
        !(
          (entry.awemeId && e.awemeId === entry.awemeId) ||
          (!entry.awemeId && e.normalizedTitle === entry.normalizedTitle)
        )
    );
    emit("toast", `已将「${entry.title}」移出该博主已下载记录表`);
  } catch (e) {
    emit("toast", `移出记录失败：${String(e)}`);
  }
}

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
      <div class="btn-group creators-toolbar">
        <input
          v-model="keyword"
          class="input search-input"
          placeholder="搜索博主名 / 文件夹 / sec_uid..."
        />
        <button class="btn" :disabled="syncingAllLedgers" @click="handleSyncAllLedgers">
          {{ syncingAllLedgers ? "正在同步记录表..." : "同步全部博主记录表" }}
        </button>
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
      <div class="creator-card-layout">
        <div class="creator-card-main">
          <input
            type="checkbox"
            :checked="selectedIds.includes(item.creator.id)"
            style="margin-top: 4px; width: 16px; height: 16px; cursor: pointer; flex-shrink: 0;"
            @change="toggleSelect(item.creator.id)"
          />
          <div style="min-width: 0; flex: 1;">
            <div style="display: flex; align-items: center; gap: 8px; flex-wrap: wrap;">
              <strong style="font-size: 16px; word-break: break-word;">{{ item.creator.displayName }}</strong>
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
                class="account-item-row"
              >
                <span class="badge" :class="acc.label === '主号' ? 'badge-blue' : ''">
                  {{ acc.label }}
                </span>
                <strong style="word-break: break-word;">{{ acc.nickname }}</strong>
                <span style="color: var(--text-muted); font-size: 12px;">
                  ({{ acc.source === 'manual' ? '手动绑定' : '关注同步' }} · 已下 {{ acc.downloadedCount }})
                </span>
                <span
                  v-if="acc.lastSyncedAt"
                  style="color: var(--text-muted); font-size: 12px;"
                >
                  · 上次扫描 {{ acc.lastSyncedAt }}
                </span>
                <div class="account-item-actions">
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

        <div class="btn-group creator-card-actions">
          <button class="btn btn-sm btn-primary" @click="handleSyncCreator(item)">
            同步此博主
          </button>
          <button class="btn btn-sm" @click="openCreatorLedger(item, false)">
            已下载表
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

    <!-- 博主已下载记录表（已下载记录.csv）查看与管理弹窗 -->
    <div
      v-if="ledgerCreator"
      class="modal-mask"
      @click.self="ledgerCreator = null"
    >
      <div class="modal-box dedup-modal">
        <div style="display: flex; justify-content: space-between; align-items: center; gap: 8px; flex-wrap: wrap;">
          <h3 class="card-title" style="margin: 0;">
            {{ ledgerCreator.creator.displayName }} · {{ ledgerFileName }}（共 {{ ledgerEntries.length }} 条）
          </h3>
          <button
            class="btn btn-sm"
            :disabled="ledgerLoading"
            @click="openCreatorLedger(ledgerCreator, true)"
          >
            {{ ledgerLoading ? "刷新中..." : "从磁盘刷新补录" }}
          </button>
        </div>

        <p style="font-size: 12px; color: var(--text-muted); margin: 8px 0 10px;">
          此表保存在该博主文件夹下的 <code>{{ ledgerFileName }}</code>（可直接用 Excel 打开）。
          只要表中存在该标题，或文件夹内保留了原标题（即使你后续剪辑、转码、改名加后缀），下次同步都会视为同一视频并跳过下载。
        </p>

        <input
          v-model="ledgerKeyword"
          class="input"
          style="width: 100%; margin-bottom: 10px;"
          placeholder="搜索标题 / 发布日期 / 文件名..."
          @input="ledgerPage = 1"
        />

        <div class="dedup-list">
          <div v-if="ledgerLoading" style="text-align: center; padding: 24px; color: var(--text-muted);">
            正在读取记录表...
          </div>
          <div
            v-else-if="pagedLedgerEntries.length === 0"
            style="text-align: center; padding: 24px; color: var(--text-muted);"
          >
            暂无记录
          </div>
          <div
            v-for="(entry, idx) in pagedLedgerEntries"
            :key="`${entry.awemeId}-${entry.normalizedTitle}-${idx}`"
            class="dedup-group-card"
            style="padding: 8px 10px;"
          >
            <div style="display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap;">
              <div style="display: flex; align-items: center; gap: 6px; min-width: 0; flex: 1;">
                <span class="badge badge-blue">{{ entry.mediaType === "image_set" ? "图集" : "视频" }}</span>
                <span v-if="entry.publishDate" class="badge">{{ entry.publishDate }}</span>
                <strong style="font-size: 13px; word-break: break-word;">{{ entry.title }}</strong>
              </div>
              <button class="btn btn-sm btn-danger" @click="handleRemoveLedgerEntry(entry)">
                移出表
              </button>
            </div>
            <div
              v-if="entry.files.length > 0"
              style="font-size: 11px; color: var(--text-muted); margin-top: 4px; word-break: break-all;"
            >
              文件：{{ entry.files.join(" ; ") }}
            </div>
          </div>
        </div>

        <div
          v-if="ledgerTotalPages > 1"
          style="display: flex; justify-content: space-between; align-items: center; margin-top: 10px; font-size: 12px; color: var(--text-muted);"
        >
          <span>第 {{ ledgerPage }} / {{ ledgerTotalPages }} 页（筛选后共 {{ filteredLedgerEntries.length }} 条）</span>
          <div class="btn-group">
            <button class="btn btn-sm" :disabled="ledgerPage <= 1" @click="ledgerPage -= 1">上一页</button>
            <button class="btn btn-sm" :disabled="ledgerPage >= ledgerTotalPages" @click="ledgerPage += 1">下一页</button>
          </div>
        </div>

        <div class="btn-group" style="justify-content: flex-end; margin-top: 12px;">
          <button class="btn btn-primary" @click="ledgerCreator = null">关闭</button>
        </div>
      </div>
    </div>
  </div>
</template>
