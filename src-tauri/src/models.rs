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

/// 软件全局设置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    /// 下载根目录（默认：系统下载目录\抖音下载）
    pub download_dir: String,
    /// 自动巡检间隔（小时，默认 24）
    pub sync_interval_hours: u32,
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
    /// 关闭窗口时最小化到系统托盘
    pub minimize_to_tray: bool,
    /// 开机自启动
    pub auto_start: bool,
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

/// WebView 桥接上报的关注用户条目
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeFollowingItem {
    pub sec_uid: String,
    pub uid: String,
    pub nickname: String,
    pub unique_id: String,
    pub avatar_url: String,
}

/// WebView 桥接上报的作品条目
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
