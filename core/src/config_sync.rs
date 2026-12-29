use crate::db::Database;
use crate::models::{ConfigBackup, ImportBackupResult};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// 将数据库中的全部配置、登录信息（含 Cookie）与大小号绑定关系导出为可读 JSON 文本
pub fn export_backup_json(db: &Database) -> Result<String> {
    let backup = db.export_config_backup()?;
    let json = serde_json::to_string_pretty(&backup).context("序列化 config.json 失败")?;
    Ok(json)
}

/// 将完整配置备份自动写入磁盘 `config.json`（先写临时文件再原子替换，避免中断写坏）
pub fn save_backup_to_path(db: &Database, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).context("创建配置目录失败")?;
        }
    }
    let json = export_backup_json(db)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes()).context("写入临时配置文件失败")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    if fs::rename(&tmp, path).is_err() {
        fs::write(path, json.as_bytes()).context("写入 config.json 失败")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

/// 同时保存到默认路径与用户可选指定的同步路径（如桌面端同步到 NAS/网盘目录中的 config.json）
pub fn auto_save_config(db: &Database, default_config_path: &Path) {
    let _ = save_backup_to_path(db, default_config_path);
    if let Ok(settings) = db.get_settings() {
        let custom = settings.config_sync_path.trim();
        if !custom.is_empty() {
            let custom_path = PathBuf::from(custom);
            if custom_path != default_config_path {
                let _ = save_backup_to_path(db, &custom_path);
            }
        }
    }
}

/// 从 JSON 字符串解析并导入配置备份（桌面端与 Docker 互通；可指定强制保留当前端的下载目录）
pub fn import_backup_json(
    db: &Database,
    json_str: &str,
    preserve_download_dir: Option<&str>,
) -> Result<ImportBackupResult> {
    let backup: ConfigBackup =
        serde_json::from_str(json_str).context("解析 config.json 失败，请检查文件格式")?;
    db.import_config_backup(&backup, preserve_download_dir)
}

/// 从磁盘文件加载并导入配置备份
pub fn import_backup_from_path(
    db: &Database,
    path: &Path,
    preserve_download_dir: Option<&str>,
) -> Result<ImportBackupResult> {
    let content = fs::read_to_string(path).context("读取 config.json 文件失败")?;
    import_backup_json(db, &content, preserve_download_dir)
}

/// 启动时自动引导：如果数据库还没有登录态但存在外部放入的 `config.json`（例如桌面端拷到 Docker `/config/config.json`），自动加载导入！
pub fn bootstrap_from_config_if_needed(
    db: &Database,
    config_path: &Path,
    preserve_download_dir: Option<&str>,
) -> Result<Option<ImportBackupResult>> {
    if !config_path.exists() {
        return Ok(None);
    }
    let current_profile = db.get_login_profile().unwrap_or_default();
    let current_cookie = db.get_cookie().unwrap_or_default();
    let has_creators = db
        .list_active_creators()
        .map(|v| !v.is_empty())
        .unwrap_or(false);

    // 若本地尚未登录，或本地完全为空，但磁盘上的 config.json 里已有有效配置/登录态，则自动导入
    if !current_profile.logged_in || current_cookie.trim().is_empty() || !has_creators {
        let content = fs::read_to_string(config_path)?;
        if let Ok(backup) = serde_json::from_str::<ConfigBackup>(&content) {
            let backup_has_auth =
                backup.auth.login_profile.logged_in && !backup.auth.cookie.trim().is_empty();
            if backup_has_auth || !backup.creators.is_empty() {
                let res = db.import_config_backup(&backup, preserve_download_dir)?;
                return Ok(Some(res));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{BridgeFollowingItem, LoginProfile};

    #[test]
    fn test_config_backup_roundtrip_between_desktop_and_docker() {
        let temp = std::env::temp_dir().join(format!("dy_cfg_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();

        // 模拟桌面端写入设置、登录 Cookie 与合并后的大小号
        let desktop_db = Database::open(&temp.join("desktop.db")).unwrap();
        let mut settings = desktop_db.get_settings().unwrap();
        settings.schedule_mode = "daily".into();
        settings.schedule_hour = 4;
        settings.schedule_minute = 30;
        settings.concurrent_downloads = 3;
        settings.download_threads = 4;
        desktop_db.save_settings(&settings).unwrap();
        desktop_db.save_cookie("sessionid=abc123; sid_tt=xyz789").unwrap();
        desktop_db
            .save_login_profile(&LoginProfile {
                logged_in: true,
                uid: "10086".into(),
                sec_uid: "MS4wLjAB_me".into(),
                nickname: "测试主账号".into(),
                avatar_url: "".into(),
                cookie_updated_at: Some("2026-12-25 21:00:00".into()),
            })
            .unwrap();
        desktop_db
            .reconcile_followings(
                &[
                    BridgeFollowingItem {
                        sec_uid: "sec_1".into(),
                        uid: "1".into(),
                        nickname: "博主大号".into(),
                        unique_id: "".into(),
                        avatar_url: "".into(),
                    },
                    BridgeFollowingItem {
                        sec_uid: "sec_2".into(),
                        uid: "2".into(),
                        nickname: "博主小号".into(),
                        unique_id: "".into(),
                        avatar_url: "".into(),
                    },
                ],
                true,
            )
            .unwrap();
        let creators = desktop_db.list_active_creators().unwrap();
        let c1 = creators.iter().find(|c| c.creator.display_name == "博主大号").unwrap().creator.id;
        let c2 = creators.iter().find(|c| c.creator.display_name == "博主小号").unwrap().creator.id;
        desktop_db
            .merge_creators(c1, &[c2], Some("合并博主"), &temp.join("dl"))
            .unwrap();

        let cfg_file = temp.join("config.json");
        save_backup_to_path(&desktop_db, &cfg_file).unwrap();

        // 模拟全新 Docker 实例启动并自动从 /config/config.json 恢复，且强制保持下载目录为 /download
        let docker_db = Database::open(&temp.join("docker.db")).unwrap();
        let imported = bootstrap_from_config_if_needed(&docker_db, &cfg_file, Some("/download"))
            .unwrap()
            .expect("应自动触发配置恢复");
        assert!(imported.auth_restored);
        assert_eq!(imported.creators_imported, 1);
        assert_eq!(imported.accounts_imported, 2);

        let d_settings = docker_db.get_settings().unwrap();
        assert_eq!(d_settings.download_dir, "/download");
        assert_eq!(d_settings.schedule_mode, "daily");
        assert_eq!(d_settings.schedule_hour, 4);
        assert_eq!(d_settings.schedule_minute, 30);
        assert_eq!(d_settings.concurrent_downloads, 3);
        assert_eq!(docker_db.get_cookie().unwrap(), "sessionid=abc123; sid_tt=xyz789");
        assert!(docker_db.get_login_profile().unwrap().logged_in);

        let d_creators = docker_db.list_active_creators().unwrap();
        assert_eq!(d_creators.len(), 1);
        assert_eq!(d_creators[0].creator.display_name, "合并博主");
        assert_eq!(d_creators[0].accounts.len(), 2);

        let _ = fs::remove_dir_all(&temp);
    }
}
