use crate::models::AppSettings;
use chrono::{DateTime, Duration, Local, NaiveTime, TimeZone};

/// 允许的间隔小时档位：1、2、3、4、6、12、24
pub const ALLOWED_INTERVAL_HOURS: [u32; 7] = [1, 2, 3, 4, 6, 12, 24];

/// 将用户输入的间隔小时规整到合法集合 {1, 2, 3, 4, 6, 12, 24}
pub fn normalize_interval_hours(hours: u32) -> u32 {
    if ALLOWED_INTERVAL_HOURS.contains(&hours) {
        return hours;
    }
    ALLOWED_INTERVAL_HOURS
        .iter()
        .copied()
        .min_by_key(|&v| v.abs_diff(hours))
        .unwrap_or(24)
}

/// 安全将本地 NaiveDateTime 转换为合法 DateTime<Local>（若恰逢夏令时春季空洞，自动顺延查找最近合法时刻）
fn resolve_local_datetime(naive: chrono::NaiveDateTime) -> Option<DateTime<Local>> {
    if let Some(dt) = Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&naive).latest())
    {
        return Some(dt);
    }
    for mins in [60i64, 120, 30, 90] {
        let shifted = naive + Duration::minutes(mins);
        if let Some(dt) = Local
            .from_local_datetime(&shifted)
            .earliest()
            .or_else(|| Local.from_local_datetime(&shifted).latest())
        {
            return Some(dt);
        }
    }
    None
}

/// 根据当前设置计算严格晚于 `now` 的下一次自动同步触发时刻：
/// - `schedule_mode == "daily"`：每天在 `schedule_hour:schedule_minute` 定时执行一次
/// - `schedule_mode == "interval"`：以每天 `schedule_hour:schedule_minute` 为起始锚点，每隔 `X` 小时执行一次（X ∈ {1,2,3,4,6,12,24}）
pub fn compute_next_scheduled_time(
    now: DateTime<Local>,
    settings: &AppSettings,
) -> Option<DateTime<Local>> {
    if !settings.auto_sync_enabled {
        return None;
    }

    let hour = settings.schedule_hour.min(23);
    let minute = settings.schedule_minute.min(59);
    let target_time = NaiveTime::from_hms_opt(hour, minute, 0)?;

    let today_date = now.date_naive();
    let today_naive = today_date.and_time(target_time);
    let today_anchor = resolve_local_datetime(today_naive)?;

    if settings.schedule_mode == "daily" {
        if today_anchor > now {
            return Some(today_anchor);
        }
        let tomorrow_naive = (today_date + Duration::days(1)).and_time(target_time);
        return resolve_local_datetime(tomorrow_naive);
    }

    // interval 模式：按固定步长（1,2,3,4,6,12,24 小时，均整除 24）以 today_anchor 为锚点向前后展开，取严格大于 now 的最近时刻
    let step_hours = normalize_interval_hours(settings.sync_interval_hours) as i64;
    let step = Duration::hours(step_hours);

    // 将游标回退到不晚于 now 的最近锚点之前（最多回退 24h）
    let mut candidate = today_anchor;
    while candidate > now {
        candidate -= step;
    }
    // 再向前推进直到严格晚于 now
    while candidate <= now {
        candidate += step;
    }

    Some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_settings(mode: &str, hour: u32, minute: u32, interval: u32) -> AppSettings {
        AppSettings {
            download_dir: "/download".into(),
            sync_interval_hours: interval,
            schedule_mode: mode.into(),
            schedule_hour: hour,
            schedule_minute: minute,
            auto_sync_enabled: true,
            concurrent_downloads: 1,
            download_threads: 1,
            account_delay_min_sec: 2,
            account_delay_max_sec: 5,
            download_delay_sec: 2,
            minimize_to_tray: true,
            auto_start: false,
            config_sync_path: String::new(),
        }
    }

    #[test]
    fn test_daily_schedule() {
        let now = Local.with_ymd_and_hms(2026, 12, 25, 10, 0, 0).unwrap();
        // 今天未到 -> 今天 14:30
        let s1 = make_settings("daily", 14, 30, 24);
        assert_eq!(
            compute_next_scheduled_time(now, &s1).unwrap(),
            Local.with_ymd_and_hms(2026, 12, 25, 14, 30, 0).unwrap()
        );
        // 今天已过 -> 明天 08:15
        let s2 = make_settings("daily", 8, 15, 24);
        assert_eq!(
            compute_next_scheduled_time(now, &s2).unwrap(),
            Local.with_ymd_and_hms(2026, 12, 26, 8, 15, 0).unwrap()
        );
    }

    #[test]
    fn test_interval_schedule_all_steps() {
        // 锚点 08:30，每 6 小时 -> 02:30, 08:30, 14:30, 20:30
        let s6 = make_settings("interval", 8, 30, 6);
        let t1 = Local.with_ymd_and_hms(2026, 12, 25, 7, 0, 0).unwrap();
        assert_eq!(
            compute_next_scheduled_time(t1, &s6).unwrap(),
            Local.with_ymd_and_hms(2026, 12, 25, 8, 30, 0).unwrap()
        );
        let t2 = Local.with_ymd_and_hms(2026, 12, 25, 8, 30, 0).unwrap();
        assert_eq!(
            compute_next_scheduled_time(t2, &s6).unwrap(),
            Local.with_ymd_and_hms(2026, 12, 25, 14, 30, 0).unwrap()
        );
        let t3 = Local.with_ymd_and_hms(2026, 12, 25, 21, 0, 0).unwrap();
        assert_eq!(
            compute_next_scheduled_time(t3, &s6).unwrap(),
            Local.with_ymd_and_hms(2026, 12, 26, 2, 30, 0).unwrap()
        );

        // 校验全部合法档位 1, 2, 3, 4, 6, 12, 24 都能算出严格晚于 now 且 <= 24h 的时刻
        for h in ALLOWED_INTERVAL_HOURS {
            let s = make_settings("interval", 9, 15, h);
            let next = compute_next_scheduled_time(t1, &s).unwrap();
            assert!(next > t1);
            assert!(next - t1 <= Duration::hours(h as i64));
        }
    }
}
