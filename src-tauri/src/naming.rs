use chrono::{Local, TimeZone};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static RESERVED_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn reserved_set() -> &'static Mutex<HashSet<PathBuf>> {
    RESERVED_PATHS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Windows 文件名非法字符与保留名清洗
pub fn sanitize_windows_name(raw: &str, max_chars: usize, fallback: &str) -> String {
    // 1. 替换换行、制表符为空格，过滤非法字符和控制字符
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            cleaned.push(' ');
            continue;
        }
        match ch {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => cleaned.push('_'),
            _ => cleaned.push(ch),
        }
    }

    // 2. 合并连续空格并去掉首尾空格与句点（Windows 不允许文件名以空格或点结尾）
    let collapsed: String = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = collapsed.trim_matches(|c: char| c == ' ' || c == '.');

    // 3. 按字符数截断（避免切断 UTF-8 多字节字符）
    let mut truncated: String = trimmed.chars().take(max_chars).collect();
    truncated = truncated
        .trim_matches(|c: char| c == ' ' || c == '.')
        .to_string();

    if truncated.is_empty() {
        return fallback.to_string();
    }

    // 4. 避免 Windows 保留设备名（CON, PRN, AUX, NUL, COM1-9, LPT1-9）
    let upper = truncated.to_uppercase();
    let reserved = matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        format!("{}_", truncated)
    } else {
        truncated
    }
}

/// 将 Unix 时间戳（秒）格式化为本地日期 YYYY-MM-DD
pub fn format_publish_date(create_time: i64) -> String {
    if create_time <= 0 {
        return Local::now().format("%Y-%m-%d").to_string();
    }
    match Local.timestamp_opt(create_time, 0).single() {
        Some(dt) => dt.format("%Y-%m-%d").to_string(),
        None => Local::now().format("%Y-%m-%d").to_string(),
    }
}

/// 构建作品基础文件名（不含扩展名与多图编号）
/// 规则：发布日期（年月日）+ 视频标题，例如 `2026-12-15_今天去吃火锅`
pub fn build_work_stem(create_time: i64, title: &str) -> String {
    let date = format_publish_date(create_time);
    let clean_title = sanitize_windows_name(title, 60, "无标题");
    format!("{}_{}", date, clean_title)
}

/// 为单个视频或图集中的某张图片生成无冲突的最终保存路径
/// - `image_index`: None 表示单视频或单图（不编号）；Some((idx, total)) 且 total > 1 时按 `_01`, `_02` 编号
/// - 若目标路径已存在（例如同日两条同标题作品），自动追加 `(2)`, `(3)` 防止覆盖
pub fn resolve_unique_file_path(
    folder: &Path,
    stem: &str,
    image_index: Option<(usize, usize)>,
    ext: &str,
) -> PathBuf {
    let clean_ext = ext.trim_start_matches('.');
    let numbered_stem = match image_index {
        Some((idx, total)) if total > 1 => {
            let width = if total >= 100 { 3 } else { 2 };
            format!("{}_{:0width$}", stem, idx + 1, width = width)
        }
        _ => stem.to_string(),
    };

    let candidate = folder.join(format!("{}.{}", numbered_stem, clean_ext));
    if !candidate.exists() {
        return candidate;
    }

    for dup in 2..=9999 {
        let alt = folder.join(format!("{}({}).{}", numbered_stem, dup, clean_ext));
        if !alt.exists() {
            return alt;
        }
    }

    folder.join(format!(
        "{}_{}.{}",
        numbered_stem,
        Local::now().timestamp_millis(),
        clean_ext
    ))
}

/// 并发安全地分配并预留唯一目标文件路径（防止多任务同时下载同日同标题作品时撞名）
pub fn reserve_unique_file_path(
    folder: &Path,
    stem: &str,
    image_index: Option<(usize, usize)>,
    ext: &str,
) -> PathBuf {
    let mut guard = reserved_set().lock().unwrap_or_else(|e| e.into_inner());
    let clean_ext = ext.trim_start_matches('.');
    let numbered_stem = match image_index {
        Some((idx, total)) if total > 1 => {
            let width = if total >= 100 { 3 } else { 2 };
            format!("{}_{:0width$}", stem, idx + 1, width = width)
        }
        _ => stem.to_string(),
    };

    let is_taken = |p: &Path, set: &HashSet<PathBuf>| -> bool {
        if p.exists() || set.contains(p) {
            return true;
        }
        let tmp1 = p.with_extension(format!("{}.tmp", clean_ext));
        let tmp2 = p.with_extension(format!("{}.mt.tmp", clean_ext));
        tmp1.exists() || tmp2.exists()
    };

    let candidate = folder.join(format!("{}.{}", numbered_stem, clean_ext));
    if !is_taken(&candidate, &guard) {
        guard.insert(candidate.clone());
        return candidate;
    }

    for dup in 2..=9999 {
        let alt = folder.join(format!("{}({}).{}", numbered_stem, dup, clean_ext));
        if !is_taken(&alt, &guard) {
            guard.insert(alt.clone());
            return alt;
        }
    }

    let fallback = folder.join(format!(
        "{}_{}.{}",
        numbered_stem,
        Local::now().timestamp_millis(),
        clean_ext
    ));
    guard.insert(fallback.clone());
    fallback
}

/// 下载结束或释放时取消路径预留
pub fn release_reserved_path(path: &Path) {
    if let Ok(mut guard) = reserved_set().lock() {
        guard.remove(path);
    }
}

/// 从图片 URL 推断合理扩展名（默认 jpg）
pub fn infer_image_ext(url: &str, content_type: Option<&str>) -> &'static str {
    if let Some(ct) = content_type {
        let lower = ct.to_lowercase();
        if lower.contains("png") {
            return "png";
        }
        if lower.contains("webp") {
            return "webp";
        }
        if lower.contains("jpeg") || lower.contains("jpg") {
            return "jpg";
        }
    }
    let path_part = url.split('?').next().unwrap_or(url).to_lowercase();
    if path_part.ends_with(".png") {
        "png"
    } else if path_part.ends_with(".webp") {
        "webp"
    } else {
        "jpg"
    }
}

/// 获取默认下载目录：系统“下载”文件夹下的 `抖音下载` 子目录
pub fn default_download_dir() -> PathBuf {
    if let Some(dl) = dirs::download_dir() {
        return dl.join("抖音下载");
    }
    if let Some(home) = dirs::home_dir() {
        return home.join("Downloads").join("抖音下载");
    }
    PathBuf::from("抖音下载")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_sanitize_windows_name() {
        assert_eq!(
            sanitize_windows_name("测试:视频/标题*?<>|\"\n换行", 60, "无标题"),
            "测试_视频_标题______ 换行"
        );
        assert_eq!(sanitize_windows_name("   ...  ", 60, "无标题"), "无标题");
        assert_eq!(sanitize_windows_name("CON", 60, "无标题"), "CON_");
    }

    #[test]
    fn test_resolve_unique_file_path_numbering_and_conflict() {
        let temp = std::env::temp_dir().join(format!(
            "dy_naming_test_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&temp).unwrap();

        // 单个视频不编号
        let p1 = resolve_unique_file_path(&temp, "2026-12-15_测试标题", None, "mp4");
        assert_eq!(p1.file_name().unwrap(), "2026-12-15_测试标题.mp4");

        // 创建冲突文件后自动追加 (2)
        fs::write(&p1, b"dummy").unwrap();
        let p2 = resolve_unique_file_path(&temp, "2026-12-15_测试标题", None, "mp4");
        assert_eq!(p2.file_name().unwrap(), "2026-12-15_测试标题(2).mp4");

        // 多张图片按 _01, _02 编号
        let img1 = resolve_unique_file_path(&temp, "2026-12-15_图集", Some((0, 3)), "jpg");
        let img2 = resolve_unique_file_path(&temp, "2026-12-15_图集", Some((1, 3)), "jpg");
        assert_eq!(img1.file_name().unwrap(), "2026-12-15_图集_01.jpg");
        assert_eq!(img2.file_name().unwrap(), "2026-12-15_图集_02.jpg");

        // 单张图片不编号
        let single_img = resolve_unique_file_path(&temp, "2026-12-15_单图", Some((0, 1)), "jpg");
        assert_eq!(single_img.file_name().unwrap(), "2026-12-15_单图.jpg");

        let _ = fs::remove_dir_all(&temp);
    }
}
