use crate::db::Database;
use crate::models::{CreatorLedgerEntry, CreatorLedgerSyncResult, WorkRecord};
use crate::naming::{format_publish_date, sanitize_windows_name};
use anyhow::{Context, Result};
use chrono::Local;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// 每个博主文件夹内独立维护的已下载作品记录表（UTF-8 with BOM，Excel / WPS / 文本编辑器均可直接打开）
pub const LEDGER_FILE_NAME: &str = "已下载记录.csv";
const CSV_HEADER: &str = "作品ID,发布日期,类型,标题,保存文件名,记录时间";

/// 磁盘上已存在的媒体文件名索引项（用于识别用户后续剪辑、转码、改后缀但保留了原标题的视频/图集）
#[derive(Debug, Clone)]
struct DiskMediaEntry {
    media_type: String,
    publish_date: String,
    file_name: String,
    /// 去掉扩展名、日期前缀、`(2)` 与 `_01` 后的规范化标题（小写）
    normalized_stem: String,
}

/// 单个博主文件夹的已下载记录表与磁盘标题防重器
#[derive(Debug)]
pub struct CreatorLedger {
    creator_dir: PathBuf,
    entries: Vec<CreatorLedgerEntry>,
    disk_files: Vec<DiskMediaEntry>,
    /// 并发下载占位集合：防止多 Worker 同时领到同博主大小号发的同标题视频时发生 TOCTOU 重复下载
    in_flight_keys: HashSet<(String, String)>,
}

fn is_video_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" | "flv" | "ts")
}

fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "png" | "webp" | "gif" | "heic" | "bmp")
}

fn is_ignored_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name == LEDGER_FILE_NAME
        || lower.ends_with(".tmp")
        || lower.ends_with(".part")
        || lower.ends_with(".csv")
        || lower == ".ds_store"
        || lower == "thumbs.db"
        || lower == "desktop.ini"
}

fn strip_dup_suffix(stem: &str) -> &str {
    if let Some(without_close) = stem.strip_suffix(')') {
        if let Some(open_idx) = without_close.rfind('(') {
            let num_str = &without_close[open_idx + 1..];
            if !num_str.is_empty() && num_str.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(n) = num_str.parse::<u32>() {
                    if n >= 2 {
                        return &stem[..open_idx];
                    }
                }
            }
        }
    }
    stem
}

fn strip_image_index_suffix(stem: &str) -> &str {
    let core = strip_dup_suffix(stem);
    if let Some((base, idx_str)) = core.rsplit_once('_') {
        if !base.is_empty()
            && (2..=3).contains(&idx_str.len())
            && idx_str.chars().all(|c| c.is_ascii_digit())
            && idx_str.parse::<u32>().unwrap_or(0) > 0
        {
            return base;
        }
    }
    core
}

/// 拆分 `YYYY-MM-DD_` 发布日期前缀，返回 `(Some("YYYY-MM-DD") | None, 剩余标题)`
fn split_date_prefix(raw: &str) -> (Option<String>, &str) {
    let bytes = raw.as_bytes();
    if bytes.len() > 11
        && bytes[0..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(|b| b.is_ascii_digit())
        && bytes[10] == b'_'
    {
        return (Some(raw[..10].to_string()), &raw[11..]);
    }
    (None, raw)
}

/// 将抖音原始作品标题或文件名主体统一清洗并规范化（确保抖音标题与落盘/剪辑文件名使用同一套比对基准）
pub fn normalize_title_for_match(raw: &str) -> String {
    let sanitized = sanitize_windows_name(raw, 60, "无标题");
    let no_idx = strip_image_index_suffix(&sanitized);
    let (_, without_date) = split_date_prefix(no_idx);
    without_date
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_lowercase()
}

/// 判断是否为泛化/空标题（如 `无标题`）：泛化标题不做模糊包含匹配，防止误判不同无标题作品
fn is_generic_title(norm_title: &str) -> bool {
    norm_title.is_empty() || norm_title == "无标题" || norm_title == "untitled"
}

/// 针对本地剪辑改名文件的标题保留判定（仅用于无 aweme_id 的磁盘文件或本地补录记录）：
/// - 若两标题完全相同（且非「无标题」），视为同一视频
/// - 若作品原标题有效字符数 >= 6（防止短标题/通用话题如 `#日常Vlog` 误杀新视频），
///   且本地剪辑后的文件名完整包含该原标题（如 `[收藏]周末去西湖散步拍大片_剪辑版.mov`），视为同一视频
fn disk_title_matches_edited(work_norm: &str, disk_norm: &str) -> bool {
    if is_generic_title(work_norm) || is_generic_title(disk_norm) {
        return false;
    }
    if work_norm == disk_norm {
        return true;
    }
    work_norm.chars().count() >= 6 && disk_norm.contains(work_norm)
}

/// 扫描单个博主文件夹内现有媒体文件，构建文件名索引与待补录清单
fn scan_disk_media_in_dir(creator_dir: &Path) -> (Vec<DiskMediaEntry>, Vec<CreatorLedgerEntry>) {
    let Ok(entries) = fs::read_dir(creator_dir) else {
        return (Vec::new(), Vec::new());
    };

    let mut disk_entries = Vec::new();
    let mut file_names_grouped: BTreeMap<(String, String, String), Vec<String>> = BTreeMap::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_string();
        if is_ignored_file(&file_name) {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let media_type = if is_video_ext(&ext) {
            "video"
        } else if is_image_ext(&ext) {
            "image_set"
        } else {
            continue;
        };

        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&file_name);
        let no_idx = strip_image_index_suffix(stem);
        let (date_opt, title_part) = split_date_prefix(no_idx);
        let publish_date = date_opt.unwrap_or_default();
        let clean_title = title_part.trim().to_string();
        let norm_stem = clean_title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();

        disk_entries.push(DiskMediaEntry {
            media_type: media_type.to_string(),
            publish_date: publish_date.clone(),
            file_name: file_name.clone(),
            normalized_stem: norm_stem.clone(),
        });

        // 按 `(media_type, publish_date, clean_title)` 将多图归为一行记录
        file_names_grouped
            .entry((media_type.to_string(), publish_date, clean_title))
            .or_default()
            .push(file_name);
    }

    let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut ledger_items = Vec::new();
    for ((media_type, publish_date, title), mut files) in file_names_grouped {
        files.sort();
        let display_title = if title.is_empty() {
            "无标题".to_string()
        } else {
            title
        };
        let norm = normalize_title_for_match(&display_title);
        ledger_items.push(CreatorLedgerEntry {
            aweme_id: String::new(),
            publish_date,
            media_type,
            title: display_title,
            normalized_title: norm,
            files,
            recorded_at: now.clone(),
        });
    }

    (disk_entries, ledger_items)
}

fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') || field.contains('\r') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// 标准 RFC4180 CSV 全文状态机解析（完整支持双引号内包含逗号、转义双引号与跨行 `\r\n`）
fn parse_csv_records(content: &str) -> Vec<Vec<String>> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = content.chars().peekable();
    let mut in_quotes = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else {
            match ch {
                '"' if field.is_empty() => in_quotes = true,
                ',' => row.push(std::mem::take(&mut field)),
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    if row.iter().any(|c| !c.trim().is_empty()) {
                        records.push(std::mem::take(&mut row));
                    } else {
                        row.clear();
                    }
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    if row.iter().any(|c| !c.trim().is_empty()) {
                        records.push(std::mem::take(&mut row));
                    } else {
                        row.clear();
                    }
                }
                _ => field.push(ch),
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        if row.iter().any(|c| !c.trim().is_empty()) {
            records.push(row);
        }
    }
    records
}

/// 从指定 CSV 文件读取全部已下载记录条目
pub fn read_ledger_file(csv_path: &Path) -> Result<Vec<CreatorLedgerEntry>> {
    if !csv_path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(csv_path)
        .with_context(|| format!("读取博主已下载表失败: {}", csv_path.display()))?;
    let content = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let mut out = Vec::new();

    for (idx, cols) in parse_csv_records(content).into_iter().enumerate() {
        // 跳过表头行
        if idx == 0
            && (cols.first().map(|s| s.trim()) == Some("作品ID")
                || cols.first().map(|s| s.trim()) == Some("aweme_id"))
        {
            continue;
        }
        if cols.len() < 4 {
            continue;
        }
        let aweme_id = cols[0].trim().to_string();
        let publish_date = cols[1].trim().to_string();
        let media_type = {
            let t = cols[2].trim();
            if t == "图集" || t == "image_set" {
                "image_set".to_string()
            } else {
                "video".to_string()
            }
        };
        let title = cols[3].trim().to_string();
        let files: Vec<String> = cols
            .get(4)
            .map(|s| {
                s.split(';')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let recorded_at = cols.get(5).map(|s| s.trim().to_string()).unwrap_or_default();
        let normalized_title = normalize_title_for_match(&title);

        out.push(CreatorLedgerEntry {
            aweme_id,
            publish_date,
            media_type,
            title,
            normalized_title,
            files,
            recorded_at,
        });
    }

    Ok(out)
}

/// 将条目列表以 UTF-8 BOM 格式原子写回 `已下载记录.csv`
pub fn write_ledger_file(csv_path: &Path, entries: &[CreatorLedgerEntry]) -> Result<()> {
    if let Some(parent) = csv_path.parent() {
        fs::create_dir_all(parent).context("创建博主文件夹失败")?;
    }
    let mut buf = String::with_capacity(entries.len() * 120 + 128);
    // 写入 UTF-8 BOM，确保 Windows Excel 直接双击打开中文不乱码
    buf.push('\u{feff}');
    buf.push_str(CSV_HEADER);
    buf.push_str("\r\n");

    for e in entries {
        let type_cn = if e.media_type == "image_set" {
            "图集"
        } else {
            "视频"
        };
        let files_joined = e.files.join("; ");
        buf.push_str(&csv_escape(&e.aweme_id));
        buf.push(',');
        buf.push_str(&csv_escape(&e.publish_date));
        buf.push(',');
        buf.push_str(&csv_escape(type_cn));
        buf.push(',');
        buf.push_str(&csv_escape(&e.title));
        buf.push(',');
        buf.push_str(&csv_escape(&files_joined));
        buf.push(',');
        buf.push_str(&csv_escape(&e.recorded_at));
        buf.push_str("\r\n");
    }

    let tmp_path = csv_path.with_extension("csv.tmp");
    fs::write(&tmp_path, buf.as_bytes()).context("写入临时已下载记录表失败")?;
    if fs::rename(&tmp_path, csv_path).is_err() {
        fs::write(csv_path, buf.as_bytes()).context("写入已下载记录表失败")?;
        let _ = fs::remove_file(&tmp_path);
    }
    Ok(())
}

/// 将一条记录合并进现有列表（按 aweme_id 或 (类型, 非泛化标题) / (类型, 发布日期, 文件) 去重并补全字段）
fn upsert_ledger_entry(entries: &mut Vec<CreatorLedgerEntry>, incoming: CreatorLedgerEntry) -> bool {
    let incoming_generic = is_generic_title(&incoming.normalized_title);

    for existing in entries.iter_mut() {
        let same_aweme =
            !incoming.aweme_id.is_empty() && existing.aweme_id == incoming.aweme_id;
        let same_title = !incoming_generic
            && existing.media_type == incoming.media_type
            && existing.normalized_title == incoming.normalized_title;
        let same_generic_file = incoming_generic
            && existing.media_type == incoming.media_type
            && existing.publish_date == incoming.publish_date
            && !incoming.files.is_empty()
            && existing.files.iter().any(|f| incoming.files.contains(f));

        if same_aweme || same_title || same_generic_file {
            if existing.aweme_id.is_empty() && !incoming.aweme_id.is_empty() {
                existing.aweme_id = incoming.aweme_id;
            }
            if existing.publish_date.is_empty() && !incoming.publish_date.is_empty() {
                existing.publish_date = incoming.publish_date;
            }
            if existing.title.is_empty() && !incoming.title.is_empty() {
                existing.title = incoming.title;
            }
            for f in incoming.files {
                if !f.is_empty() && !existing.files.contains(&f) {
                    existing.files.push(f);
                }
            }
            return false;
        }
    }

    entries.push(incoming);
    true
}

fn sort_ledger_entries(entries: &mut [CreatorLedgerEntry]) {
    entries.sort_by(|a, b| {
        b.publish_date
            .cmp(&a.publish_date)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.aweme_id.cmp(&b.aweme_id))
    });
}

fn work_to_ledger_entry(work: &WorkRecord, saved_files: &[String]) -> CreatorLedgerEntry {
    let clean_title = sanitize_windows_name(&work.title, 60, "无标题");
    let norm = normalize_title_for_match(&clean_title);
    let file_names: Vec<String> = saved_files
        .iter()
        .map(|p| {
            Path::new(p)
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| p.clone())
        })
        .collect();
    CreatorLedgerEntry {
        aweme_id: work.aweme_id.clone(),
        publish_date: format_publish_date(work.create_time),
        media_type: work.media_type.as_str().to_string(),
        title: clean_title,
        normalized_title: norm,
        files: file_names,
        recorded_at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
    }
}

impl CreatorLedger {
    /// 打开并加载指定博主文件夹的 `已下载记录.csv`，同时合并数据库历史记录与文件夹内现有文件
    pub fn load_and_sync(creator_dir: &Path, db_completed_works: &[WorkRecord]) -> Result<Self> {
        fs::create_dir_all(creator_dir).context("创建博主文件夹失败")?;
        let csv_path = creator_dir.join(LEDGER_FILE_NAME);
        let mut entries = read_ledger_file(&csv_path).unwrap_or_default();
        let (disk_files, disk_entries) = scan_disk_media_in_dir(creator_dir);

        let mut changed = !csv_path.exists();
        for w in db_completed_works {
            let entry = work_to_ledger_entry(w, &w.saved_files);
            if upsert_ledger_entry(&mut entries, entry) {
                changed = true;
            }
        }
        for de in disk_entries {
            if upsert_ledger_entry(&mut entries, de) {
                changed = true;
            }
        }

        if changed && !entries.is_empty() {
            sort_ledger_entries(&mut entries);
            let _ = write_ledger_file(&csv_path, &entries);
        } else if !csv_path.exists() {
            let _ = write_ledger_file(&csv_path, &entries);
        }

        Ok(Self {
            creator_dir: creator_dir.to_path_buf(),
            entries,
            disk_files,
            in_flight_keys: HashSet::new(),
        })
    }

    /// 原子检查作品是否已存在或正在并发下载中；若未命中则立即占位防止多 Worker 重复下载同标题作品
    pub fn try_claim_or_match(&mut self, work: &WorkRecord) -> Option<String> {
        if let Some(hit) = self.find_existing_match(work) {
            return Some(hit);
        }
        let work_norm = normalize_title_for_match(&work.title);
        if !is_generic_title(&work_norm) {
            let key = (work.media_type.as_str().to_string(), work_norm);
            if !self.in_flight_keys.insert(key) {
                return Some("同标题作品正在并发下载中".to_string());
            }
        }
        None
    }

    /// 释放并发下载占位（下载完成或失败退出时调用）
    pub fn release_in_flight(&mut self, work: &WorkRecord) {
        let work_norm = normalize_title_for_match(&work.title);
        if !is_generic_title(&work_norm) {
            self.in_flight_keys
                .remove(&(work.media_type.as_str().to_string(), work_norm));
        }
    }

    /// 检查一个待下载作品是否已在记录表中或博主文件夹内存在（即使你修改剪辑了文件，只要保留了标题即视为同一视频）
    pub fn find_existing_match(&self, work: &WorkRecord) -> Option<String> {
        let mtype = work.media_type.as_str();
        let work_norm = normalize_title_for_match(&work.title);
        let pub_date = format_publish_date(work.create_time);

        // 1. 先查 `已下载记录.csv`：
        //    - 有明确 aweme_id 的条目仅按同 ID 或精确同标题匹配（防止同系列不同作品误跳过）
        //    - 无 aweme_id 的本地补录条目（如手动剪辑文件）额外支持保留标题匹配
        for e in &self.entries {
            if !work.aweme_id.is_empty() && e.aweme_id == work.aweme_id {
                return Some(format!("记录表已存在同作品ID ({})", e.title));
            }
            if e.media_type == mtype && !is_generic_title(&work_norm) {
                if e.normalized_title == work_norm {
                    return Some(format!("记录表已存在同标题作品「{}」", e.title));
                }
                if e.aweme_id.is_empty()
                    && disk_title_matches_edited(&work_norm, &e.normalized_title)
                {
                    return Some(format!("记录表已存在保留该标题的本地记录「{}」", e.title));
                }
            }
        }

        // 2. 再查博主文件夹磁盘上的现有文件（直接识别你后续剪辑/重编码/加后缀但保留原标题的视频）
        if !is_generic_title(&work_norm) {
            for df in &self.disk_files {
                if df.media_type == mtype
                    && disk_title_matches_edited(&work_norm, &df.normalized_stem)
                {
                    return Some(format!("本地已存在保留该标题的文件「{}」", df.file_name));
                }
            }
        } else {
            // 「无标题」作品仅在同发布日期 + 同类型已有磁盘无标题文件时才视为已存在，绝不误伤不同日期的新无标题视频
            for df in &self.disk_files {
                if df.media_type == mtype
                    && is_generic_title(&df.normalized_stem)
                    && !pub_date.is_empty()
                    && df.publish_date == pub_date
                {
                    return Some(format!("本地同日已存在无标题文件「{}」", df.file_name));
                }
            }
        }

        None
    }

    /// 将新下载完成（或经标题匹配跳过）的作品记入该博主文件夹下的 `已下载记录.csv`
    pub fn record_work(&mut self, work: &WorkRecord, saved_files: &[String]) -> Result<()> {
        self.release_in_flight(work);
        let entry = work_to_ledger_entry(work, saved_files);
        let norm = entry.normalized_title.clone();
        let mtype = entry.media_type.clone();
        let pub_date = entry.publish_date.clone();
        for fname in &entry.files {
            self.disk_files.push(DiskMediaEntry {
                media_type: mtype.clone(),
                publish_date: pub_date.clone(),
                file_name: fname.clone(),
                normalized_stem: norm.clone(),
            });
        }
        upsert_ledger_entry(&mut self.entries, entry);
        sort_ledger_entries(&mut self.entries);
        let csv_path = self.creator_dir.join(LEDGER_FILE_NAME);
        write_ledger_file(&csv_path, &self.entries)
    }

    pub fn entries(&self) -> &[CreatorLedgerEntry] {
        &self.entries
    }
}

/// 合并大小号时，将源博主文件夹中的 `已下载记录.csv` 无损合并进目标博主文件夹的记录表
pub fn merge_ledger_into_dir(src_csv_path: &Path, target_dir: &Path) -> Result<()> {
    let src_entries = read_ledger_file(src_csv_path).unwrap_or_default();
    if src_entries.is_empty() {
        return Ok(());
    }
    let dst_csv = target_dir.join(LEDGER_FILE_NAME);
    let mut dst_entries = read_ledger_file(&dst_csv).unwrap_or_default();
    for item in src_entries {
        upsert_ledger_entry(&mut dst_entries, item);
    }
    sort_ledger_entries(&mut dst_entries);
    write_ledger_file(&dst_csv, &dst_entries)
}

/// 读取（并按需从磁盘与数据库补齐）单个博主的 `已下载记录.csv`
pub fn get_creator_ledger_entries(
    download_root: &Path,
    db: &Database,
    creator_id: i64,
    sync_from_disk: bool,
) -> Result<(String, Vec<CreatorLedgerEntry>)> {
    let creator = db
        .get_creator_by_id(creator_id)?
        .ok_or_else(|| anyhow::anyhow!("未找到指定的博主"))?;
    let creator_dir = download_root.join(&creator.folder_name);
    let csv_path = creator_dir.join(LEDGER_FILE_NAME);

    if sync_from_disk || !csv_path.exists() {
        let works = db.list_completed_works_for_creator(creator_id)?;
        let ledger = CreatorLedger::load_and_sync(&creator_dir, &works)?;
        return Ok((creator.folder_name, ledger.entries().to_vec()));
    }

    let entries = read_ledger_file(&csv_path)?;
    Ok((creator.folder_name, entries))
}

/// 从单个博主的 `已下载记录.csv` 删除指定记录（方便用户需要重新下载某条视频时移出记录表）
pub fn remove_creator_ledger_entry(
    download_root: &Path,
    db: &Database,
    creator_id: i64,
    aweme_id: &str,
    normalized_title: &str,
) -> Result<usize> {
    let creator = db
        .get_creator_by_id(creator_id)?
        .ok_or_else(|| anyhow::anyhow!("未找到指定的博主"))?;
    let csv_path = download_root.join(&creator.folder_name).join(LEDGER_FILE_NAME);
    if !csv_path.exists() {
        return Ok(0);
    }
    let mut entries = read_ledger_file(&csv_path)?;
    let before = entries.len();
    entries.retain(|e| {
        if !aweme_id.is_empty() && e.aweme_id == aweme_id {
            return false;
        }
        if aweme_id.is_empty()
            && !normalized_title.is_empty()
            && e.normalized_title == normalized_title
        {
            return false;
        }
        true
    });
    let removed = before.saturating_sub(entries.len());
    if removed > 0 {
        write_ledger_file(&csv_path, &entries)?;
    }
    Ok(removed)
}

/// 一键为下载目录下全部博主文件夹生成/同步 `已下载记录.csv`（兼顾数据库博主与磁盘上已有历史文件夹）
pub fn sync_all_creators_ledgers(
    download_root: &Path,
    db: &Database,
) -> Result<CreatorLedgerSyncResult> {
    if !download_root.exists() {
        return Ok(CreatorLedgerSyncResult::default());
    }

    let creators = db.list_all_creators().unwrap_or_default();
    let mut folder_to_creator_id: HashMap<String, i64> = HashMap::new();
    for c in &creators {
        folder_to_creator_id.insert(c.folder_name.clone(), c.id);
    }

    let mut folder_names: HashSet<String> = folder_to_creator_id.keys().cloned().collect();
    if let Ok(read) = fs::read_dir(download_root) {
        for entry in read.flatten() {
            if entry.path().is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') {
                    folder_names.insert(name);
                }
            }
        }
    }

    let mut sorted_folders: Vec<String> = folder_names.into_iter().collect();
    sorted_folders.sort();

    let mut result = CreatorLedgerSyncResult::default();
    for folder in sorted_folders {
        let dir = download_root.join(&folder);
        if !dir.exists() {
            continue;
        }
        let csv_path = dir.join(LEDGER_FILE_NAME);
        let before_count = read_ledger_file(&csv_path).map(|v| v.len()).unwrap_or(0);
        let db_works = folder_to_creator_id
            .get(&folder)
            .and_then(|&cid| db.list_completed_works_for_creator(cid).ok())
            .unwrap_or_default();

        if let Ok(ledger) = CreatorLedger::load_and_sync(&dir, &db_works) {
            let after_count = ledger.entries().len();
            result.synced_folders += 1;
            result.total_entries += after_count;
            result.added_entries += after_count.saturating_sub(before_count);
        }
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{MediaType, WorkStatus};

    fn make_work(aweme_id: &str, title: &str, create_time: i64, media_type: MediaType) -> WorkRecord {
        WorkRecord {
            aweme_id: aweme_id.to_string(),
            account_sec_uid: "sec_1".to_string(),
            creator_id: 1,
            title: title.to_string(),
            create_time,
            media_type,
            is_top: false,
            media_urls: vec![],
            saved_files: vec![],
            status: WorkStatus::Pending,
            error_message: None,
            updated_at: String::new(),
        }
    }

    #[test]
    fn test_creator_ledger_recognizes_edited_video_keeping_title() {
        let temp = std::env::temp_dir().join(format!("dy_ledger_test_{}", uuid::Uuid::new_v4()));
        let creator_dir = temp.join("测试博主");
        fs::create_dir_all(&creator_dir).unwrap();

        // 1. 模拟用户后续剪辑转码并重命名了视频（改成了 .mov，加了前缀和 "_剪辑版" 后缀，但保留了原标题）
        fs::write(
            creator_dir.join("[收藏]2026-01-01_周末去西湖散步拍大片_剪辑版.mov"),
            b"edited_video_new_bytes",
        )
        .unwrap();
        // 2. 模拟一个同日无标题视频
        fs::write(creator_dir.join("2026-01-02_无标题.mp4"), b"untitled").unwrap();

        let mut ledger = CreatorLedger::load_and_sync(&creator_dir, &[]).unwrap();
        assert!(creator_dir.join(LEDGER_FILE_NAME).exists());

        // 原视频再次出现（哪怕换了新 aweme_id 或数据库重置），只要保留了标题，直接视为同一视频！
        let w_same = make_work(
            "new_aweme_999",
            "周末去西湖散步拍大片",
            1767225600,
            MediaType::Video,
        );
        assert!(ledger.find_existing_match(&w_same).is_some());

        // 全新不同标题的视频，绝不误跳过
        let w_new = make_work(
            "new_aweme_1000",
            "今天做一顿好吃的火锅",
            1767312000,
            MediaType::Video,
        );
        assert!(ledger.find_existing_match(&w_new).is_none());

        // 下载完成后记入表，重新从磁盘加载 CSV 后仍能 100% 识别（即使磁盘文件以后被用户剪完移走！）
        ledger
            .record_work(&w_new, &["测试博主/2026-01-02_今天做一顿好吃的火锅.mp4".into()])
            .unwrap();
        let reloaded = CreatorLedger::load_and_sync(&creator_dir, &[]).unwrap();
        let w_new_alt_id = make_work(
            "alt_account_aweme_2000",
            "今天做一顿好吃的火锅",
            1767398400,
            MediaType::Video,
        );
        assert!(reloaded.find_existing_match(&w_new_alt_id).is_some());

        // 不同日期的无标题新视频不会被误判跳过
        let w_untitled_other_day = make_work("u_new", "无标题", 1769990400, MediaType::Video);
        assert!(reloaded.find_existing_match(&w_untitled_other_day).is_none());

        let _ = fs::remove_dir_all(&temp);
    }
}
