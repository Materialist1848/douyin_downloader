use serde::{Deserialize, Serialize};

/// 创作者（归档主体，1 对 N 映射多个抖音账号，对应磁盘上的单个文件夹）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Creator {
    pub id: i64,
    /// 显示主名称
    pub display_name: String,
    /// 磁盘文件夹名称（位于下载根目录下，默认不分子文件夹）
    pub folder_name: String,
    /// 是否启用自动同步
    pub enabled: bool,
    /// 备注
    pub note: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 绑定在创作者下的抖音具体账号（大号 / 小号）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub sec_uid: String,
    pub uid: String,
    pub creator_id: i64,
    pub nickname: String,
    pub unique_id: String,
    pub avatar_url: String,
    /// 账号标签，例如 "主号" / "小号"
    pub label: String,
    /// 来源：following（关注列表同步）或 manual（手动绑定小号）
    pub source: String,
    /// 当前是否仍在活跃清单中（取关后设为 false，移出清单但保留历史文件与记录）
    pub is_following: bool,
    /// 是否已完成过首次全量抓取
    pub initial_sync_done: bool,
    /// 最近一次同步时间
    pub last_synced_at: Option<String>,
    pub downloaded_count: i64,
}

/// 前端展示用的创作者聚合视图（含名下所有活跃账号与统计）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatorWithAccounts {
    pub creator: Creator,
    pub accounts: Vec<Account>,
    pub total_downloaded: i64,
    pub pending_count: i64,
    pub failed_count: i64,
}

/// 作品媒体类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaType {
    /// 普通视频
    Video,
    /// 图集 / 实况动态图（均只保存静态图片，不下载音频或实况视频）
    ImageSet,
}

impl MediaType {
    pub fn as_str(&self) -> &'static str {
        match self {
            MediaType::Video => "video",
            MediaType::ImageSet => "image_set",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "image_set" => MediaType::ImageSet,
            _ => MediaType::Video,
        }
    }
}

/// 作品下载状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkStatus {
    Pending,
    Downloading,
    Completed,
    Failed,
}

impl WorkStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkStatus::Pending => "pending",
            WorkStatus::Downloading => "downloading",
            WorkStatus::Completed => "completed",
            WorkStatus::Failed => "failed",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "downloading" => WorkStatus::Downloading,
            "completed" => WorkStatus::Completed,
            "failed" => WorkStatus::Failed,
            _ => WorkStatus::Pending,
        }
    }
}

/// 数据库中的作品记录
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkRecord {
    pub aweme_id: String,
    pub account_sec_uid: String,
    pub creator_id: i64,
    pub title: String,
    /// Unix 时间戳（秒）
    pub create_time: i64,
    pub media_type: MediaType,
    pub is_top: bool,
    /// 媒体直链列表（视频 1 条；图集为多张静态图直链）
    pub media_urls: Vec<String>,
    /// 已保存的相对路径列表（相对于下载根目录）
    pub saved_files: Vec<String>,
    pub status: WorkStatus,
    pub error_message: Option<String>,
    pub updated_at: String,
}

/// 当前登录的抖音主账号信息
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginProfile {
    pub logged_in: bool,
    pub uid: String,
    pub sec_uid: String,
    pub nickname: String,
    pub avatar_url: String,
    pub cookie_updated_at: Option<String>,
}

fn default_one_usize() -> usize {
    1
}

fn default_schedule_mode() -> String {
    "interval".to_string()
}

fn default_schedule_hour() -> u32 {
    3
}

fn default_schedule_minute() -> u32 {
    0
}

fn default_sync_interval_hours() -> u32 {
    24
}

/// 软件全局设置（桌面端与 Docker 通用，向后兼容旧版 JSON）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    /// 下载根目录（Windows 桌面默认：系统下载\抖音下载；Docker 默认：/download）
    pub download_dir: String,
    /// 自动巡检间隔（小时，interval 模式下可选 1 / 2 / 3 / 4 / 6 / 12 / 24，默认 24）
    #[serde(default = "default_sync_interval_hours")]
    pub sync_interval_hours: u32,
    /// 定时模式："daily"（每天定时 HH:MM）或 "interval"（从每天 HH:MM 起每隔 X 小时）
    #[serde(default = "default_schedule_mode")]
    pub schedule_mode: String,
    /// 定时触发/起始小时（0~23）
    #[serde(default = "default_schedule_hour")]
    pub schedule_hour: u32,
    /// 定时触发/起始分钟（0~59）
    #[serde(default = "default_schedule_minute")]
    pub schedule_minute: u32,
    /// 是否开启自动巡检
    pub auto_sync_enabled: bool,
    /// 同一博主内同时并行下载的视频/作品数量（默认 1，慢速防风控）
    #[serde(default = "default_one_usize")]
    pub concurrent_downloads: usize,
    /// 单个视频分块并发下载的线程数（默认 1，慢速防风控）
    #[serde(default = "default_one_usize")]
    pub download_threads: usize,
    /// 扫描博主之间的最小随机间隔（秒）
    pub account_delay_min_sec: u64,
    /// 扫描博主之间的最大随机间隔（秒）
    pub account_delay_max_sec: u64,
    /// 单个作品下载完成后冷却间隔（秒）
    pub download_delay_sec: u64,
    /// 关闭窗口时最小化到系统托盘（仅桌面端生效）
    #[serde(default)]
    pub minimize_to_tray: bool,
    /// 开机自启动（仅桌面端生效）
    #[serde(default)]
    pub auto_start: bool,
    /// 配置自动备份/同步文件路径（桌面端可选自定义路径；Docker 固定为 /config/config.json）
    #[serde(default)]
    pub config_sync_path: String,
}

/// 同步任务整体状态快照（推送给前端实时展示）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSnapshot {
    /// 状态：idle / syncing_followings / scanning_posts / downloading / waiting_captcha / paused / error
    pub phase: String,
    pub message: String,
    pub current_creator_name: Option<String>,
    pub current_creator_completed_works: usize,
    pub current_creator_total_works: usize,
    pub current_work_title: Option<String>,
    pub current_file_progress: f64,
    pub current_speed_bps: u64,
    pub scanned_accounts: usize,
    pub total_accounts: usize,
    pub session_downloaded: usize,
    pub session_failed: usize,
    pub next_scheduled_at: Option<String>,
    pub last_finished_at: Option<String>,
    pub captcha_required: bool,
}

impl Default for SyncSnapshot {
    fn default() -> Self {
        Self {
            phase: "idle".to_string(),
            message: "就绪，等待同步或定时巡检".to_string(),
            current_creator_name: None,
            current_creator_completed_works: 0,
            current_creator_total_works: 0,
            current_work_title: None,
            current_file_progress: 0.0,
            current_speed_bps: 0,
            scanned_accounts: 0,
            total_accounts: 0,
            session_downloaded: 0,
            session_failed: 0,
            next_scheduled_at: None,
            last_finished_at: None,
            captcha_required: false,
        }
    }
}

/// 运行日志条目
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub id: i64,
    pub level: String,
    pub message: String,
    pub created_at: String,
}

/// WebView / CDP 桥接上报的关注用户条目
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeFollowingItem {
    pub sec_uid: String,
    pub uid: String,
    pub nickname: String,
    pub unique_id: String,
    pub avatar_url: String,
}

/// WebView / CDP 桥接上报的作品条目
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgePostItem {
    pub aweme_id: String,
    pub title: String,
    pub create_time: i64,
    pub media_type: MediaType,
    pub is_top: bool,
    pub media_urls: Vec<String>,
}

/// 合并创作者的返回结果（含文件迁移统计）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeResult {
    pub target_creator_id: i64,
    pub moved_files: usize,
    pub merged_accounts: usize,
}

/// 备份文件中的单个账号映射条目
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupAccountEntry {
    pub sec_uid: String,
    #[serde(default)]
    pub uid: String,
    pub nickname: String,
    #[serde(default)]
    pub unique_id: String,
    #[serde(default)]
    pub avatar_url: String,
    #[serde(default = "default_main_label")]
    pub label: String,
    #[serde(default = "default_following_source")]
    pub source: String,
    #[serde(default = "default_true")]
    pub is_following: bool,
}

fn default_main_label() -> String {
    "主号".to_string()
}

fn default_following_source() -> String {
    "following".to_string()
}

fn default_true() -> bool {
    true
}

/// 备份文件中的单个创作者分组（含其名下大小号）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupCreatorEntry {
    pub display_name: String,
    pub folder_name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub accounts: Vec<BackupAccountEntry>,
}

/// 备份文件中的登录认证信息
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupAuthSection {
    #[serde(default)]
    pub login_profile: LoginProfile,
    #[serde(default)]
    pub cookie: String,
}

/// 桌面端与 Docker 互通的全量配置备份文件格式（`config.json`）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigBackup {
    #[serde(default = "default_backup_version")]
    pub version: u32,
    #[serde(default)]
    pub exported_at: String,
    pub settings: AppSettings,
    #[serde(default)]
    pub auth: BackupAuthSection,
    #[serde(default)]
    pub creators: Vec<BackupCreatorEntry>,
}

fn default_backup_version() -> u32 {
    1
}

/// 导入配置备份的结果摘要
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportBackupResult {
    pub settings_updated: bool,
    pub auth_restored: bool,
    pub creators_imported: usize,
    pub accounts_imported: usize,
}

/// 告知前端当前运行环境信息（桌面端 vs Docker WebUI）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    /// "desktop" 或 "docker"
    pub mode: String,
    pub version: String,
    pub default_config_path: String,
    pub download_dir_locked: bool,
}

/// 单个待去重的作品单元（1 个视频文件，或 1 套图集的全部图片文件）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupItem {
    /// 展示名称（例如 `2026-01-01_标题.mp4` 或 `2026-01-01_标题（共 4 张）`）
    pub label: String,
    /// 相对于下载根目录的文件路径列表（统一使用 `/` 分隔）
    pub rel_paths: Vec<String>,
    pub file_count: usize,
    pub total_bytes: u64,
    pub has_dup_suffix: bool,
}

/// 一组内容完全相同的重复作品（保留 1 份/套，其余待清理）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupGroup {
    pub group_id: String,
    pub folder_name: String,
    /// `"video"` 或 `"image_set"`
    pub media_type: String,
    pub keep: DedupItem,
    pub duplicates: Vec<DedupItem>,
    pub reclaimable_bytes: u64,
}

/// 手动重复检测报告
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupScanReport {
    pub scanned_folders: usize,
    pub scanned_units: usize,
    pub duplicate_groups: Vec<DedupGroup>,
    pub total_duplicate_units: usize,
    pub total_duplicate_files: usize,
    pub total_reclaimable_bytes: u64,
}

/// 执行去重清理的结果摘要
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupCleanResult {
    pub deleted_files: usize,
    pub reclaimed_bytes: u64,
    pub updated_db_works: usize,
    pub errors: Vec<String>,
}

/// 单个博主文件夹下 `已下载记录.csv` 中的一条已下载作品记录
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatorLedgerEntry {
    pub aweme_id: String,
    pub publish_date: String,
    /// `"video"` 或 `"image_set"`
    pub media_type: String,
    pub title: String,
    pub normalized_title: String,
    pub files: Vec<String>,
    pub recorded_at: String,
}

/// 批量同步/重建全部博主文件夹 `已下载记录.csv` 的结果摘要
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatorLedgerSyncResult {
    pub synced_folders: usize,
    pub total_entries: usize,
    pub added_entries: usize,
}
