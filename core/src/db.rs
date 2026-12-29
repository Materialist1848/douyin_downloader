use crate::models::{
    Account, AppSettings, BackupAccountEntry, BackupAuthSection, BackupCreatorEntry,
    BridgeFollowingItem, BridgePostItem, ConfigBackup, Creator, CreatorWithAccounts,
    ImportBackupResult, LogEntry, LoginProfile, MediaType, MergeResult, WorkRecord, WorkStatus,
};
use crate::naming::{default_download_dir, sanitize_windows_name};
use anyhow::{anyhow, Context, Result};
use chrono::Local;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// SQLite 持久化管理器
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    /// 打开并初始化数据库表结构
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent).context("创建数据库目录失败")?;
        }
        let conn = Connection::open(db_path).context("打开 SQLite 数据库失败")?;
        conn.execute_batch(
            "
            PRAGMA busy_timeout = 5000;
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS creators (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                display_name TEXT NOT NULL,
                folder_name TEXT NOT NULL UNIQUE,
                enabled INTEGER NOT NULL DEFAULT 1,
                note TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS accounts (
                sec_uid TEXT PRIMARY KEY,
                uid TEXT NOT NULL DEFAULT '',
                creator_id INTEGER NOT NULL,
                nickname TEXT NOT NULL,
                unique_id TEXT NOT NULL DEFAULT '',
                avatar_url TEXT NOT NULL DEFAULT '',
                label TEXT NOT NULL DEFAULT '主号',
                source TEXT NOT NULL DEFAULT 'following',
                is_following INTEGER NOT NULL DEFAULT 1,
                initial_sync_done INTEGER NOT NULL DEFAULT 0,
                last_synced_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                FOREIGN KEY (creator_id) REFERENCES creators(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS works (
                aweme_id TEXT PRIMARY KEY,
                account_sec_uid TEXT NOT NULL,
                creator_id INTEGER NOT NULL,
                title TEXT NOT NULL DEFAULT '',
                create_time INTEGER NOT NULL DEFAULT 0,
                media_type TEXT NOT NULL DEFAULT 'video',
                is_top INTEGER NOT NULL DEFAULT 0,
                media_urls_json TEXT NOT NULL DEFAULT '[]',
                saved_files_json TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT 'pending',
                error_message TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                FOREIGN KEY (creator_id) REFERENCES creators(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_accounts_creator ON accounts(creator_id);
            CREATE INDEX IF NOT EXISTS idx_works_creator_status ON works(creator_id, status);
            CREATE INDEX IF NOT EXISTS idx_works_account ON works(account_sec_uid);

            CREATE TABLE IF NOT EXISTS kv_store (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                level TEXT NOT NULL,
                message TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            -- 自愈修复：若此前因同步中途合并竞态导致账号被标为已同步但实际 0 作品，自动重置为待全量抓取
            UPDATE accounts
            SET initial_sync_done = 0
            WHERE initial_sync_done = 1
              AND NOT EXISTS (SELECT 1 FROM works w WHERE w.account_sec_uid = accounts.sec_uid);
            ",
        )
        .context("初始化数据库表结构失败")?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn now_str() -> String {
        Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
    }

    /// 读取 kv_store 中的简单状态标记
    pub fn get_kv(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let val = conn
            .query_row(
                "SELECT value FROM kv_store WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(val)
    }

    /// 写入 kv_store 简单状态标记
    pub fn set_kv(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        conn.execute(
            "INSERT INTO kv_store (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// 写入运行日志（保留最近 500 条）
    pub fn add_log(&self, level: &str, message: &str) {
        if let Ok(conn) = self.conn.lock() {
            let now = Self::now_str();
            let _ = conn.execute(
                "INSERT INTO logs (level, message, created_at) VALUES (?1, ?2, ?3)",
                params![level, message, now],
            );
            let _ = conn.execute(
                "DELETE FROM logs WHERE id NOT IN (SELECT id FROM logs ORDER BY id DESC LIMIT 500)",
                [],
            );
        }
    }

    /// 读取最近日志
    pub fn get_logs(&self, limit: i64) -> Result<Vec<LogEntry>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT id, level, message, created_at FROM logs ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(LogEntry {
                id: row.get(0)?,
                level: row.get(1)?,
                message: row.get(2)?,
                created_at: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    /// 获取或生成默认设置
    pub fn get_settings(&self) -> Result<AppSettings> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_store WHERE key = 'app_settings'",
                [],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(json) = raw {
            if let Ok(settings) = serde_json::from_str::<AppSettings>(&json) {
                return Ok(settings);
            }
        }

        let default = AppSettings {
            download_dir: default_download_dir().to_string_lossy().to_string(),
            sync_interval_hours: 24,
            schedule_mode: "interval".to_string(),
            schedule_hour: 3,
            schedule_minute: 0,
            auto_sync_enabled: true,
            concurrent_downloads: 1,
            download_threads: 1,
            account_delay_min_sec: 2,
            account_delay_max_sec: 5,
            download_delay_sec: 2,
            minimize_to_tray: true,
            auto_start: false,
            config_sync_path: String::new(),
        };
        Ok(default)
    }

    /// 保存设置
    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let json = serde_json::to_string(settings)?;
        conn.execute(
            "INSERT INTO kv_store (key, value) VALUES ('app_settings', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![json],
        )?;
        Ok(())
    }

    /// 读取登录信息
    pub fn get_login_profile(&self) -> Result<LoginProfile> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_store WHERE key = 'login_profile'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(json) = raw {
            if let Ok(profile) = serde_json::from_str::<LoginProfile>(&json) {
                return Ok(profile);
            }
        }
        Ok(LoginProfile::default())
    }

    /// 保存登录信息
    pub fn save_login_profile(&self, profile: &LoginProfile) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let json = serde_json::to_string(profile)?;
        conn.execute(
            "INSERT INTO kv_store (key, value) VALUES ('login_profile', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![json],
        )?;
        Ok(())
    }

    /// 保存最新抖音 Cookie（用于 Rust 端下载媒体直链）
    pub fn save_cookie(&self, cookie: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        conn.execute(
            "INSERT INTO kv_store (key, value) VALUES ('douyin_cookie', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![cookie],
        )?;
        Ok(())
    }

    /// 读取已保存的抖音 Cookie
    pub fn get_cookie(&self) -> Result<String> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_store WHERE key = 'douyin_cookie'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.unwrap_or_default())
    }

    /// 生成不重复的文件夹名
    fn allocate_unique_folder_name(conn: &Connection, base_name: &str, exclude_id: Option<i64>) -> Result<String> {
        let clean = sanitize_windows_name(base_name, 50, "未命名博主");
        let exists = |name: &str| -> Result<bool> {
            let count: i64 = match exclude_id {
                Some(eid) => conn.query_row(
                    "SELECT COUNT(1) FROM creators WHERE folder_name = ?1 AND id != ?2",
                    params![name, eid],
                    |r| r.get(0),
                )?,
                None => conn.query_row(
                    "SELECT COUNT(1) FROM creators WHERE folder_name = ?1",
                    params![name],
                    |r| r.get(0),
                )?,
            };
            Ok(count > 0)
        };

        if !exists(&clean)? {
            return Ok(clean);
        }
        for i in 2..=9999 {
            let candidate = format!("{}_{}", clean, i);
            if !exists(&candidate)? {
                return Ok(candidate);
            }
        }
        Ok(format!("{}_{}", clean, Local::now().timestamp()))
    }

    /// 同步完整关注列表：
    /// - 新关注者：自动创建默认创作者并入队
    /// - 已存在账号：更新昵称/头像，并恢复 is_following = 1（若曾取关后重新关注，无缝续接）
    /// - 已取关账号（source='following' 且不在最新列表中）：标记 is_following = 0（移出清单但保留本地文件与历史记录）
    pub fn reconcile_followings(
        &self,
        followings: &[BridgeFollowingItem],
        is_complete: bool,
    ) -> Result<(usize, usize)> {
        let mut conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let tx = conn.transaction()?;
        let now = Self::now_str();

        let mut added = 0usize;
        let active_set: HashSet<&str> = followings.iter().map(|f| f.sec_uid.as_str()).collect();

        for item in followings {
            if item.sec_uid.trim().is_empty() {
                continue;
            }
            let existing: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT creator_id, is_following FROM accounts WHERE sec_uid = ?1",
                    params![item.sec_uid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;

            if let Some((_creator_id, was_following)) = existing {
                tx.execute(
                    "UPDATE accounts
                     SET uid = CASE WHEN ?2 != '' THEN ?2 ELSE uid END,
                         nickname = CASE WHEN ?3 != '' THEN ?3 ELSE nickname END,
                         unique_id = CASE WHEN ?4 != '' THEN ?4 ELSE unique_id END,
                         avatar_url = CASE WHEN ?5 != '' THEN ?5 ELSE avatar_url END,
                         is_following = 1,
                         updated_at = ?6
                     WHERE sec_uid = ?1",
                    params![
                        item.sec_uid,
                        item.uid,
                        item.nickname,
                        item.unique_id,
                        item.avatar_url,
                        now
                    ],
                )?;
                if was_following == 0 {
                    added += 1;
                }
            } else {
                let display = if item.nickname.trim().is_empty() {
                    item.sec_uid.chars().take(12).collect::<String>()
                } else {
                    item.nickname.trim().to_string()
                };
                let folder_name = Self::allocate_unique_folder_name(&tx, &display, None)?;
                tx.execute(
                    "INSERT INTO creators (display_name, folder_name, enabled, note, created_at, updated_at)
                     VALUES (?1, ?2, 1, '', ?3, ?3)",
                    params![display, folder_name, now],
                )?;
                let creator_id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO accounts
                     (sec_uid, uid, creator_id, nickname, unique_id, avatar_url, label, source, is_following, initial_sync_done, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, '主号', 'following', 1, 0, ?7, ?7)",
                    params![
                        item.sec_uid,
                        item.uid,
                        creator_id,
                        display,
                        item.unique_id,
                        item.avatar_url,
                        now
                    ],
                )?;
                added += 1;
            }
        }

        // 仅当关注列表完整拉取到底（has_more == false）时，才将未出现的账号标记为已取关
        let mut removed = 0usize;
        if is_complete {
            let current_following_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT sec_uid FROM accounts WHERE source = 'following' AND is_following = 1",
                )?;
                let mapped = stmt.query_map([], |r| r.get::<_, String>(0))?;
                let mut list = Vec::new();
                for s in mapped {
                    list.push(s?);
                }
                list
            };

            for sec_uid in current_following_ids {
                if !active_set.contains(sec_uid.as_str()) {
                    tx.execute(
                        "UPDATE accounts SET is_following = 0, updated_at = ?2 WHERE sec_uid = ?1",
                        params![sec_uid, now],
                    )?;
                    removed += 1;
                }
            }
        }

        tx.commit()?;
        Ok((added, removed))
    }

    /// 手动添加并绑定一个小号到指定创作者（或者创建新创作者）
    pub fn add_manual_account(
        &self,
        creator_id: Option<i64>,
        sec_uid: &str,
        nickname: &str,
        label: &str,
    ) -> Result<Account> {
        let clean_sec_uid = sec_uid.trim();
        if clean_sec_uid.is_empty() {
            return Err(anyhow!("账号 sec_uid 不能为空"));
        }

        let mut conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let tx = conn.transaction()?;
        let now = Self::now_str();

        let target_creator_id = match creator_id {
            Some(cid) => cid,
            None => {
                let display = if nickname.trim().is_empty() {
                    clean_sec_uid.chars().take(12).collect::<String>()
                } else {
                    nickname.trim().to_string()
                };
                let folder_name = Self::allocate_unique_folder_name(&tx, &display, None)?;
                tx.execute(
                    "INSERT INTO creators (display_name, folder_name, enabled, note, created_at, updated_at)
                     VALUES (?1, ?2, 1, '', ?3, ?3)",
                    params![display, folder_name, now],
                )?;
                tx.last_insert_rowid()
            }
        };

        let final_label = if label.trim().is_empty() {
            "小号"
        } else {
            label.trim()
        };
        let final_nick = if nickname.trim().is_empty() {
            clean_sec_uid.chars().take(12).collect::<String>()
        } else {
            nickname.trim().to_string()
        };

        tx.execute(
            "INSERT INTO accounts
             (sec_uid, uid, creator_id, nickname, unique_id, avatar_url, label, source, is_following, initial_sync_done, created_at, updated_at)
             VALUES (?1, '', ?2, ?3, '', '', ?4, 'manual', 1, 0, ?5, ?5)
             ON CONFLICT(sec_uid) DO UPDATE SET
               creator_id = excluded.creator_id,
               nickname = CASE WHEN excluded.nickname != '' THEN excluded.nickname ELSE accounts.nickname END,
               label = excluded.label,
               is_following = 1,
               updated_at = excluded.updated_at",
            params![clean_sec_uid, target_creator_id, final_nick, final_label, now],
        )?;

        tx.execute(
            "UPDATE works SET creator_id = ?1, updated_at = ?2 WHERE account_sec_uid = ?3",
            params![target_creator_id, now, clean_sec_uid],
        )?;

        tx.commit()?;

        let account = self.get_account_by_sec_uid(clean_sec_uid)?
            .ok_or_else(|| anyhow!("读取新绑定账号失败"))?;
        Ok(account)
    }

    /// 按 sec_uid 获取单个账号
    pub fn get_account_by_sec_uid(&self, sec_uid: &str) -> Result<Option<Account>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let row = conn
            .query_row(
                "SELECT a.sec_uid, a.uid, a.creator_id, a.nickname, a.unique_id, a.avatar_url,
                        a.label, a.source, a.is_following, a.initial_sync_done, a.last_synced_at,
                        (SELECT COUNT(1) FROM works w WHERE w.account_sec_uid = a.sec_uid AND w.status = 'completed')
                 FROM accounts a WHERE a.sec_uid = ?1",
                params![sec_uid],
                |r| {
                    Ok(Account {
                        sec_uid: r.get(0)?,
                        uid: r.get(1)?,
                        creator_id: r.get(2)?,
                        nickname: r.get(3)?,
                        unique_id: r.get(4)?,
                        avatar_url: r.get(5)?,
                        label: r.get(6)?,
                        source: r.get(7)?,
                        is_following: r.get::<_, i64>(8)? != 0,
                        initial_sync_done: r.get::<_, i64>(9)? != 0,
                        last_synced_at: r.get(10)?,
                        downloaded_count: r.get(11)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// 列出所有活跃创作者（至少包含 1 个仍在活跃清单中的账号；采用 3 条聚合 SQL 消除 N+1 查询瓶颈）
    pub fn list_active_creators(&self) -> Result<Vec<CreatorWithAccounts>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;

        // 1. 一次查出全部活跃博主
        let mut stmt = conn.prepare(
            "SELECT c.id, c.display_name, c.folder_name, c.enabled, c.note, c.created_at, c.updated_at
             FROM creators c
             WHERE EXISTS (SELECT 1 FROM accounts a WHERE a.creator_id = c.id AND a.is_following = 1)
             ORDER BY c.display_name COLLATE NOCASE ASC",
        )?;
        let creators: Vec<Creator> = stmt
            .query_map([], |r| {
                Ok(Creator {
                    id: r.get(0)?,
                    display_name: r.get(1)?,
                    folder_name: r.get(2)?,
                    enabled: r.get::<_, i64>(3)? != 0,
                    note: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        // 2. 一次查出全部活跃账号及其已完成作品数，按 creator_id 归组
        let mut acc_stmt = conn.prepare(
            "SELECT a.sec_uid, a.uid, a.creator_id, a.nickname, a.unique_id, a.avatar_url,
                    a.label, a.source, a.is_following, a.initial_sync_done, a.last_synced_at,
                    COALESCE(wc.cnt, 0)
             FROM accounts a
             LEFT JOIN (
                 SELECT account_sec_uid, COUNT(1) AS cnt
                 FROM works
                 WHERE status = 'completed'
                 GROUP BY account_sec_uid
             ) wc ON wc.account_sec_uid = a.sec_uid
             WHERE a.is_following = 1
             ORDER BY CASE WHEN a.label = '主号' THEN 0 ELSE 1 END, a.nickname ASC",
        )?;
        let mut accounts_by_creator: std::collections::HashMap<i64, Vec<Account>> =
            std::collections::HashMap::new();
        let acc_rows = acc_stmt.query_map([], |r| {
            Ok(Account {
                sec_uid: r.get(0)?,
                uid: r.get(1)?,
                creator_id: r.get(2)?,
                nickname: r.get(3)?,
                unique_id: r.get(4)?,
                avatar_url: r.get(5)?,
                label: r.get(6)?,
                source: r.get(7)?,
                is_following: r.get::<_, i64>(8)? != 0,
                initial_sync_done: r.get::<_, i64>(9)? != 0,
                last_synced_at: r.get(10)?,
                downloaded_count: r.get(11)?,
            })
        })?;
        for row in acc_rows {
            let acc = row?;
            accounts_by_creator
                .entry(acc.creator_id)
                .or_default()
                .push(acc);
        }

        // 3. 一次聚合查出所有博主的作品状态统计
        let mut stat_stmt = conn.prepare(
            "SELECT creator_id,
                    SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status IN ('pending', 'downloading') THEN 1 ELSE 0 END),
                    SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END)
             FROM works
             GROUP BY creator_id",
        )?;
        let mut stats_by_creator: std::collections::HashMap<i64, (i64, i64, i64)> =
            std::collections::HashMap::new();
        let stat_rows = stat_stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
            ))
        })?;
        for row in stat_rows {
            let (cid, done, pend, fail) = row?;
            stats_by_creator.insert(cid, (done, pend, fail));
        }

        let mut results = Vec::with_capacity(creators.len());
        for creator in creators {
            let accounts = accounts_by_creator.remove(&creator.id).unwrap_or_default();
            let (total_downloaded, pending_count, failed_count) = stats_by_creator
                .get(&creator.id)
                .copied()
                .unwrap_or((0, 0, 0));
            results.push(CreatorWithAccounts {
                creator,
                accounts,
                total_downloaded,
                pending_count,
                failed_count,
            });
        }

        Ok(results)
    }

    /// 获取所有待扫描的活跃账号（所属创作者启用 & 账号仍在活跃清单）
    pub fn list_syncable_accounts(&self) -> Result<Vec<(Account, Creator)>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT a.sec_uid, a.uid, a.creator_id, a.nickname, a.unique_id, a.avatar_url,
                    a.label, a.source, a.is_following, a.initial_sync_done, a.last_synced_at,
                    c.id, c.display_name, c.folder_name, c.enabled, c.note, c.created_at, c.updated_at
             FROM accounts a
             INNER JOIN creators c ON c.id = a.creator_id
             WHERE a.is_following = 1 AND c.enabled = 1
             ORDER BY c.display_name COLLATE NOCASE ASC, c.id ASC, CASE WHEN a.label = '主号' THEN 0 ELSE 1 END, a.nickname ASC",
        )?;

        let rows = stmt.query_map([], |r| {
            let account = Account {
                sec_uid: r.get(0)?,
                uid: r.get(1)?,
                creator_id: r.get(2)?,
                nickname: r.get(3)?,
                unique_id: r.get(4)?,
                avatar_url: r.get(5)?,
                label: r.get(6)?,
                source: r.get(7)?,
                is_following: r.get::<_, i64>(8)? != 0,
                initial_sync_done: r.get::<_, i64>(9)? != 0,
                last_synced_at: r.get(10)?,
                downloaded_count: 0,
            };
            let creator = Creator {
                id: r.get(11)?,
                display_name: r.get(12)?,
                folder_name: r.get(13)?,
                enabled: r.get::<_, i64>(14)? != 0,
                note: r.get(15)?,
                created_at: r.get(16)?,
                updated_at: r.get(17)?,
            };
            Ok((account, creator))
        })?;

        let mut list = Vec::new();
        for item in rows {
            list.push(item?);
        }
        Ok(list)
    }

    /// 获取指定创作者名下所有待扫描的活跃账号（主号 + 全部绑定的小号）
    pub fn list_syncable_accounts_for_creator(
        &self,
        creator_id: i64,
    ) -> Result<Vec<(Account, Creator)>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT a.sec_uid, a.uid, a.creator_id, a.nickname, a.unique_id, a.avatar_url,
                    a.label, a.source, a.is_following, a.initial_sync_done, a.last_synced_at,
                    c.id, c.display_name, c.folder_name, c.enabled, c.note, c.created_at, c.updated_at
             FROM accounts a
             INNER JOIN creators c ON c.id = a.creator_id
             WHERE c.id = ?1 AND a.is_following = 1
             ORDER BY CASE WHEN a.label = '主号' THEN 0 ELSE 1 END, a.nickname ASC",
        )?;

        let rows = stmt.query_map(params![creator_id], |r| {
            let account = Account {
                sec_uid: r.get(0)?,
                uid: r.get(1)?,
                creator_id: r.get(2)?,
                nickname: r.get(3)?,
                unique_id: r.get(4)?,
                avatar_url: r.get(5)?,
                label: r.get(6)?,
                source: r.get(7)?,
                is_following: r.get::<_, i64>(8)? != 0,
                initial_sync_done: r.get::<_, i64>(9)? != 0,
                last_synced_at: r.get(10)?,
                downloaded_count: 0,
            };
            let creator = Creator {
                id: r.get(11)?,
                display_name: r.get(12)?,
                folder_name: r.get(13)?,
                enabled: r.get::<_, i64>(14)? != 0,
                note: r.get(15)?,
                created_at: r.get(16)?,
                updated_at: r.get(17)?,
            };
            Ok((account, creator))
        })?;

        let mut list = Vec::new();
        for item in rows {
            list.push(item?);
        }
        Ok(list)
    }

    /// 合并多个创作者（大小号绑定为同一创作者，自动迁移已下载文件到目标文件夹）
    pub fn merge_creators(
        &self,
        target_creator_id: i64,
        source_creator_ids: &[i64],
        new_display_name: Option<&str>,
        download_root: &Path,
    ) -> Result<MergeResult> {
        let sources: Vec<i64> = source_creator_ids
            .iter()
            .copied()
            .filter(|&id| id != target_creator_id)
            .collect();
        if sources.is_empty() {
            return Err(anyhow!("请至少选择两个不同的博主进行合并"));
        }

        let mut conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let tx = conn.transaction()?;
        let now = Self::now_str();

        // 读取目标创作者信息
        let (old_target_display, mut target_folder): (String, String) = tx.query_row(
            "SELECT display_name, folder_name FROM creators WHERE id = ?1",
            params![target_creator_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        // 如果指定了新的主名称，同步更新显示名与文件夹名
        if let Some(name) = new_display_name {
            let trimmed = name.trim();
            if !trimmed.is_empty() && trimmed != old_target_display {
                let new_folder =
                    Self::allocate_unique_folder_name(&tx, trimmed, Some(target_creator_id))?;
                let old_dir = download_root.join(&target_folder);
                let new_dir = download_root.join(&new_folder);
                if old_dir.exists() && old_dir != new_dir {
                    fs::rename(&old_dir, &new_dir)
                        .with_context(|| format!("重命名博主文件夹失败（请先关闭占用该目录的程序）: {}", target_folder))?;
                    Self::rewrite_works_folder_prefix(&tx, target_creator_id, &target_folder, &new_folder, &now)?;
                }
                target_folder = new_folder;
                tx.execute(
                    "UPDATE creators SET display_name = ?1, folder_name = ?2, updated_at = ?3 WHERE id = ?4",
                    params![trimmed, target_folder, now, target_creator_id],
                )?;
            }
        }

        let target_dir = download_root.join(&target_folder);
        fs::create_dir_all(&target_dir).context("创建目标创作者文件夹失败")?;

        let mut moved_files = 0usize;
        let mut merged_accounts = 0usize;

        for src_id in sources {
            let src_folder: Option<String> = tx
                .query_row(
                    "SELECT folder_name FROM creators WHERE id = ?1",
                    params![src_id],
                    |r| r.get(0),
                )
                .optional()?;

            let Some(src_folder) = src_folder else {
                continue;
            };

            // 1. 迁移源创作者目录下已下载的文件到目标创作者目录
            let src_dir = download_root.join(&src_folder);
            if src_dir.exists() && src_dir != target_dir {
                if let Ok(entries) = fs::read_dir(&src_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if !path.is_file() {
                            continue;
                        }
                        if let Some(fname) = path.file_name() {
                            let fname_str = fname.to_string_lossy();
                            if fname_str == crate::creator_ledger::LEDGER_FILE_NAME {
                                let _ = crate::creator_ledger::merge_ledger_into_dir(
                                    &path,
                                    &target_dir,
                                );
                                let _ = fs::remove_file(&path);
                                continue;
                            }
                            let dest = resolve_move_conflict(&target_dir, &fname_str);
                            if move_file_safely(&path, &dest).is_ok() {
                                moved_files += 1;
                            }
                        }
                    }
                }
                // 若源目录已空则清理掉空目录
                let _ = fs::remove_dir(&src_dir);
            }

            // 2. 更新账号归属（标为小号；若该小号尚无已入库作品，确保 initial_sync_done 重置为 0 以便全量拉取）
            let changed = tx.execute(
                "UPDATE accounts
                 SET creator_id = ?1,
                     label = CASE WHEN label = '主号' THEN '小号' ELSE label END,
                     initial_sync_done = CASE
                         WHEN EXISTS (SELECT 1 FROM works w WHERE w.account_sec_uid = accounts.sec_uid)
                         THEN initial_sync_done
                         ELSE 0
                     END,
                     updated_at = ?2
                 WHERE creator_id = ?3",
                params![target_creator_id, now, src_id],
            )?;
            merged_accounts += changed;

            // 3. 更新作品归属并同步修正 saved_files_json 目录前缀
            Self::rewrite_works_folder_prefix(&tx, src_id, &src_folder, &target_folder, &now)?;
            tx.execute(
                "UPDATE works SET creator_id = ?1, updated_at = ?2 WHERE creator_id = ?3",
                params![target_creator_id, now, src_id],
            )?;

            // 4. 删除空壳源创作者
            tx.execute("DELETE FROM creators WHERE id = ?1", params![src_id])?;
        }

        tx.commit()?;
        Ok(MergeResult {
            target_creator_id,
            moved_files,
            merged_accounts,
        })
    }

    /// 将某个小号从当前创作者中解绑拆分为独立创作者
    pub fn split_account(&self, sec_uid: &str) -> Result<i64> {
        let mut conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let tx = conn.transaction()?;
        let now = Self::now_str();

        let (creator_id, nickname): (i64, String) = tx.query_row(
            "SELECT creator_id, nickname FROM accounts WHERE sec_uid = ?1",
            params![sec_uid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        let sibling_count: i64 = tx.query_row(
            "SELECT COUNT(1) FROM accounts WHERE creator_id = ?1 AND is_following = 1",
            params![creator_id],
            |r| r.get(0),
        )?;
        if sibling_count <= 1 {
            return Err(anyhow!("该博主目前仅绑定了这一个账号，无需拆分"));
        }

        let folder_name = Self::allocate_unique_folder_name(&tx, &nickname, None)?;
        tx.execute(
            "INSERT INTO creators (display_name, folder_name, enabled, note, created_at, updated_at)
             VALUES (?1, ?2, 1, '', ?3, ?3)",
            params![nickname, folder_name, now],
        )?;
        let new_creator_id = tx.last_insert_rowid();

        tx.execute(
            "UPDATE accounts SET creator_id = ?1, label = '主号', updated_at = ?2 WHERE sec_uid = ?3",
            params![new_creator_id, now, sec_uid],
        )?;
        tx.execute(
            "UPDATE works SET creator_id = ?1, updated_at = ?2 WHERE account_sec_uid = ?3",
            params![new_creator_id, now, sec_uid],
        )?;

        tx.commit()?;
        Ok(new_creator_id)
    }

    /// 修改创作者显示名/文件夹名/启用状态
    pub fn update_creator(
        &self,
        creator_id: i64,
        display_name: &str,
        enabled: bool,
        download_root: &Path,
    ) -> Result<()> {
        let mut conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let tx = conn.transaction()?;
        let now = Self::now_str();

        let old_folder: String = tx.query_row(
            "SELECT folder_name FROM creators WHERE id = ?1",
            params![creator_id],
            |r| r.get(0),
        )?;

        let trimmed = display_name.trim();
        let new_folder = if trimmed.is_empty() {
            old_folder.clone()
        } else {
            Self::allocate_unique_folder_name(&tx, trimmed, Some(creator_id))?
        };

        if old_folder != new_folder {
            let old_dir = download_root.join(&old_folder);
            let new_dir = download_root.join(&new_folder);
            if old_dir.exists() && !new_dir.exists() {
                fs::rename(&old_dir, &new_dir)
                    .with_context(|| format!("重命名博主文件夹失败（请先关闭占用该目录的程序）: {}", old_folder))?;
                Self::rewrite_works_folder_prefix(&tx, creator_id, &old_folder, &new_folder, &now)?;
            }
        }

        tx.execute(
            "UPDATE creators SET display_name = ?1, folder_name = ?2, enabled = ?3, updated_at = ?4 WHERE id = ?5",
            params![
                if trimmed.is_empty() { &old_folder } else { trimmed },
                new_folder,
                if enabled { 1 } else { 0 },
                now,
                creator_id
            ],
        )?;

        tx.commit()?;
        Ok(())
    }

    /// 文件夹改名或合并迁移后，同步修正该博主所有作品 `saved_files_json` 的目录前缀
    fn rewrite_works_folder_prefix(
        tx: &rusqlite::Transaction<'_>,
        creator_id: i64,
        old_folder: &str,
        new_folder: &str,
        now: &str,
    ) -> Result<()> {
        if old_folder == new_folder {
            return Ok(());
        }
        let mut stmt = tx.prepare(
            "SELECT aweme_id, saved_files_json FROM works WHERE creator_id = ?1 AND saved_files_json != '[]'",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map(params![creator_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .filter_map(|r| r.ok())
            .collect();
        drop(stmt);

        let old_prefix = format!("{}/", old_folder);
        for (aweme_id, json_str) in rows {
            let files: Vec<String> = serde_json::from_str(&json_str).unwrap_or_default();
            let mut changed = false;
            let updated: Vec<String> = files
                .into_iter()
                .map(|p| {
                    let norm = p.replace('\\', "/");
                    if let Some(rest) = norm.strip_prefix(&old_prefix) {
                        changed = true;
                        format!("{}/{}", new_folder, rest)
                    } else {
                        p
                    }
                })
                .collect();
            if changed {
                if let Ok(new_json) = serde_json::to_string(&updated) {
                    tx.execute(
                        "UPDATE works SET saved_files_json = ?1, updated_at = ?2 WHERE aweme_id = ?3",
                        params![new_json, now, aweme_id],
                    )?;
                }
            }
        }
        Ok(())
    }

    /// 移除手动绑定的账号（保留本地已下载文件）
    pub fn deactivate_account(&self, sec_uid: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let now = Self::now_str();
        conn.execute(
            "UPDATE accounts SET is_following = 0, updated_at = ?2 WHERE sec_uid = ?1",
            params![sec_uid, now],
        )?;
        Ok(())
    }

    /// 判断某账号本次扫描是否允许在遇到已完成作品时提前增量截断：
    /// 必须同时满足：已完成过首次同步 + 至少有 1 条已完成作品 + 不存在失败或待刷新直链的未完成作品
    pub fn can_account_incremental_stop(&self, sec_uid: &str) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let initial_done: i64 = conn
            .query_row(
                "SELECT initial_sync_done FROM accounts WHERE sec_uid = ?1",
                params![sec_uid],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if initial_done == 0 {
            return Ok(false);
        }

        let (completed_cnt, unfinished_cnt): (i64, i64) = conn.query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status != 'completed' THEN 1 ELSE 0 END), 0)
             FROM works WHERE account_sec_uid = ?1",
            params![sec_uid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        Ok(completed_cnt > 0 && unfinished_cnt == 0)
    }

    /// 批量入库扫描到的作品（事务内实时读取账号当前最新的 creator_id，彻底避免同步期间合并大小号导致的外键失败）
    /// 返回：(新入库数量, 是否碰到已下载的非置顶作品, 最新 creator_id)
    pub fn upsert_discovered_posts(
        &self,
        account_sec_uid: &str,
        fallback_creator_id: i64,
        posts: &[BridgePostItem],
    ) -> Result<(usize, bool, i64)> {
        let mut conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let tx = conn.transaction()?;
        let now = Self::now_str();

        // 实时查询该账号在数据库中最新归属的 creator_id
        let live_creator_id: i64 = tx
            .query_row(
                "SELECT creator_id FROM accounts WHERE sec_uid = ?1",
                params![account_sec_uid],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(fallback_creator_id);

        let mut newly_added = 0usize;
        let mut hit_completed_non_top = false;

        for post in posts {
            if post.aweme_id.trim().is_empty() || post.media_urls.is_empty() {
                continue;
            }
            let existing_status: Option<String> = tx
                .query_row(
                    "SELECT status FROM works WHERE aweme_id = ?1",
                    params![post.aweme_id],
                    |r| r.get(0),
                )
                .optional()?;

            let urls_json = serde_json::to_string(&post.media_urls)?;

            match existing_status.as_deref() {
                Some("completed") => {
                    if !post.is_top {
                        hit_completed_non_top = true;
                    }
                }
                Some(_) => {
                    // 刷新最新有效直链并更新最新 creator_id，重新置为 pending
                    tx.execute(
                        "UPDATE works
                         SET creator_id = ?1,
                             media_urls_json = ?2,
                             title = ?3,
                             status = 'pending',
                             error_message = NULL,
                             updated_at = ?4
                         WHERE aweme_id = ?5",
                        params![live_creator_id, urls_json, post.title, now, post.aweme_id],
                    )?;
                }
                None => {
                    tx.execute(
                        "INSERT INTO works
                         (aweme_id, account_sec_uid, creator_id, title, create_time, media_type, is_top, media_urls_json, saved_files_json, status, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '[]', 'pending', ?9, ?9)",
                        params![
                            post.aweme_id,
                            account_sec_uid,
                            live_creator_id,
                            post.title,
                            post.create_time,
                            post.media_type.as_str(),
                            if post.is_top { 1 } else { 0 },
                            urls_json,
                            now
                        ],
                    )?;
                    newly_added += 1;
                }
            }
        }

        tx.commit()?;
        Ok((newly_added, hit_completed_non_top, live_creator_id))
    }

    /// 查询指定归档博主的作品统计：(已下载数, 待下载数, 总作品数)，多图图集在 works 表中按 1 条计
    pub fn get_creator_work_counts(&self, creator_id: i64) -> Result<(usize, usize, usize)> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let (completed, pending, total): (i64, i64, i64) = conn.query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status IN ('pending', 'downloading') THEN 1 ELSE 0 END), 0),
                COUNT(1)
             FROM works WHERE creator_id = ?1",
            params![creator_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok((
            completed.max(0) as usize,
            pending.max(0) as usize,
            total.max(0) as usize,
        ))
    }

    /// 标记某个账号完成一次同步
    pub fn mark_account_synced(&self, sec_uid: &str, initial_done: bool) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let now = Self::now_str();
        conn.execute(
            "UPDATE accounts
             SET initial_sync_done = CASE WHEN ?2 = 1 THEN 1 ELSE initial_sync_done END,
                 last_synced_at = ?3,
                 updated_at = ?3
             WHERE sec_uid = ?1",
            params![sec_uid, if initial_done { 1 } else { 0 }, now],
        )?;
        Ok(())
    }

    /// 将上一轮异常中断遗留的 downloading 状态恢复为 pending，避免卡在下载中
    pub fn reset_interrupted_downloads(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let now = Self::now_str();
        conn.execute(
            "UPDATE works SET status = 'pending', updated_at = ?1 WHERE status = 'downloading'",
            params![now],
        )?;
        Ok(())
    }

    /// 原子领取【指定博主】的下一条待下载作品并将其状态置为 downloading
    /// （严格锁定 creator_id，确保下完当前博主的全部视频后才会进入下一个博主，且多并发 Worker 不重复领取）
    pub fn claim_next_pending_work_for_creator(
        &self,
        creator_id: i64,
    ) -> Result<Option<(WorkRecord, Creator)>> {
        let mut conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let tx = conn.transaction()?;

        let picked: Option<(WorkRecord, Creator)> = tx
            .query_row(
                "SELECT w.aweme_id, w.account_sec_uid, w.creator_id, w.title, w.create_time,
                        w.media_type, w.is_top, w.media_urls_json, w.saved_files_json, w.status,
                        w.error_message, w.updated_at,
                        c.id, c.display_name, c.folder_name, c.enabled, c.note, c.created_at, c.updated_at
                 FROM works w
                 INNER JOIN creators c ON c.id = w.creator_id
                 WHERE w.creator_id = ?1 AND w.status = 'pending' AND c.enabled = 1
                 ORDER BY w.create_time DESC, w.aweme_id DESC
                 LIMIT 1",
                params![creator_id],
                |r| {
                    let urls_json: String = r.get(7)?;
                    let files_json: String = r.get(8)?;
                    let work = WorkRecord {
                        aweme_id: r.get(0)?,
                        account_sec_uid: r.get(1)?,
                        creator_id: r.get(2)?,
                        title: r.get(3)?,
                        create_time: r.get(4)?,
                        media_type: MediaType::from_str(&r.get::<_, String>(5)?),
                        is_top: r.get::<_, i64>(6)? != 0,
                        media_urls: serde_json::from_str(&urls_json).unwrap_or_default(),
                        saved_files: serde_json::from_str(&files_json).unwrap_or_default(),
                        status: WorkStatus::Downloading,
                        error_message: r.get(10)?,
                        updated_at: r.get(11)?,
                    };
                    let creator = Creator {
                        id: r.get(12)?,
                        display_name: r.get(13)?,
                        folder_name: r.get(14)?,
                        enabled: r.get::<_, i64>(15)? != 0,
                        note: r.get(16)?,
                        created_at: r.get(17)?,
                        updated_at: r.get(18)?,
                    };
                    Ok((work, creator))
                },
            )
            .optional()?;

        if let Some((ref work, _)) = picked {
            let now = Self::now_str();
            tx.execute(
                "UPDATE works SET status = 'downloading', updated_at = ?1 WHERE aweme_id = ?2",
                params![now, work.aweme_id],
            )?;
        }

        tx.commit()?;
        Ok(picked)
    }

    /// 按博主顺序返回所有仍存在待下载作品的 creator_id 列表（用于收尾阶段按博主逐个清空）
    pub fn list_creator_ids_with_pending_works(&self) -> Result<Vec<i64>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT c.id
             FROM creators c
             INNER JOIN works w ON w.creator_id = c.id
             WHERE w.status = 'pending' AND c.enabled = 1
             ORDER BY c.id ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut ids = Vec::new();
        for id in rows {
            ids.push(id?);
        }
        Ok(ids)
    }

    /// 导出完整配置备份（软件设置 + 登录信息与 Cookie + 博主及大小号分组关系）
    pub fn export_config_backup(&self) -> Result<ConfigBackup> {
        let settings = self.get_settings()?;
        let login_profile = self.get_login_profile()?;
        let cookie = self.get_cookie()?;
        let active_creators = self.list_active_creators()?;

        let creators = active_creators
            .into_iter()
            .map(|c| BackupCreatorEntry {
                display_name: c.creator.display_name,
                folder_name: c.creator.folder_name,
                enabled: c.creator.enabled,
                note: c.creator.note,
                accounts: c
                    .accounts
                    .into_iter()
                    .map(|a| BackupAccountEntry {
                        sec_uid: a.sec_uid,
                        uid: a.uid,
                        nickname: a.nickname,
                        unique_id: a.unique_id,
                        avatar_url: a.avatar_url,
                        label: a.label,
                        source: a.source,
                        is_following: a.is_following,
                    })
                    .collect(),
            })
            .collect();

        Ok(ConfigBackup {
            version: 1,
            exported_at: Self::now_str(),
            settings,
            auth: BackupAuthSection {
                login_profile,
                cookie,
            },
            creators,
        })
    }

    /// 导入配置备份（安全合并，不删除已有已下载作品记录，自动恢复登录态与大小号分组）
    /// - `preserve_download_dir`: 若传入 Some(dir)，则强制保留本机下载目录（例如 Docker 固定 `/download` 或跨系统导入）
    pub fn import_config_backup(
        &self,
        backup: &ConfigBackup,
        preserve_download_dir: Option<&str>,
    ) -> Result<ImportBackupResult> {
        let current_sync_path = self
            .get_settings()
            .map(|s| s.config_sync_path)
            .unwrap_or_default();
        let mut settings = backup.settings.clone();
        // 安全防护：忽略导入包中自带的外部 config_sync_path，始终保留本机原有同步路径，防止导入恶意配置向任意路径写文件
        settings.config_sync_path = current_sync_path;
        if let Some(dir) = preserve_download_dir {
            if !dir.trim().is_empty() {
                settings.download_dir = dir.to_string();
            }
        }
        self.save_settings(&settings)?;

        let mut auth_restored = false;
        if !backup.auth.cookie.trim().is_empty() {
            self.save_cookie(&backup.auth.cookie)?;
            let mut profile = backup.auth.login_profile.clone();
            profile.logged_in = true;
            if profile.nickname.trim().is_empty() {
                profile.nickname = "已同步抖音账号".to_string();
            }
            if profile.cookie_updated_at.is_none() {
                profile.cookie_updated_at = Some(Self::now_str());
            }
            self.save_login_profile(&profile)?;
            auth_restored = true;
        } else if backup.auth.login_profile.logged_in {
            self.save_login_profile(&backup.auth.login_profile)?;
        }

        let mut conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let tx = conn.transaction()?;
        let now = Self::now_str();

        let mut creators_imported = 0usize;
        let mut accounts_imported = 0usize;

        for cr in &backup.creators {
            if cr.accounts.is_empty() {
                continue;
            }
            // 若该组文件夹名或其中任一账号的归属已存在，则复用对应创作者；否则新建创作者
            let existing_creator_id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM creators WHERE folder_name = ?1",
                    params![cr.folder_name],
                    |r| r.get(0),
                )
                .optional()?;

            let creator_id = if let Some(cid) = existing_creator_id {
                tx.execute(
                    "UPDATE creators SET display_name = ?1, enabled = ?2, note = ?3, updated_at = ?4 WHERE id = ?5",
                    params![
                        cr.display_name,
                        if cr.enabled { 1 } else { 0 },
                        cr.note,
                        now,
                        cid
                    ],
                )?;
                cid
            } else {
                let folder_name = Self::allocate_unique_folder_name(&tx, &cr.folder_name, None)?;
                tx.execute(
                    "INSERT INTO creators (display_name, folder_name, enabled, note, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![
                        cr.display_name,
                        folder_name,
                        if cr.enabled { 1 } else { 0 },
                        cr.note,
                        now
                    ],
                )?;
                tx.last_insert_rowid()
            };
            creators_imported += 1;

            for acc in &cr.accounts {
                if acc.sec_uid.trim().is_empty() {
                    continue;
                }
                tx.execute(
                    "INSERT INTO accounts
                     (sec_uid, uid, creator_id, nickname, unique_id, avatar_url, label, source, is_following, initial_sync_done, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?10)
                     ON CONFLICT(sec_uid) DO UPDATE SET
                       uid = CASE WHEN excluded.uid != '' THEN excluded.uid ELSE accounts.uid END,
                       creator_id = excluded.creator_id,
                       nickname = CASE WHEN excluded.nickname != '' THEN excluded.nickname ELSE accounts.nickname END,
                       unique_id = CASE WHEN excluded.unique_id != '' THEN excluded.unique_id ELSE accounts.unique_id END,
                       avatar_url = CASE WHEN excluded.avatar_url != '' THEN excluded.avatar_url ELSE accounts.avatar_url END,
                       label = excluded.label,
                       source = excluded.source,
                       is_following = excluded.is_following,
                       updated_at = excluded.updated_at",
                    params![
                        acc.sec_uid,
                        acc.uid,
                        creator_id,
                        acc.nickname,
                        acc.unique_id,
                        acc.avatar_url,
                        acc.label,
                        acc.source,
                        if acc.is_following { 1 } else { 0 },
                        now
                    ],
                )?;
                // 同步作品归属到合并后的最新 creator_id
                tx.execute(
                    "UPDATE works SET creator_id = ?1, updated_at = ?2 WHERE account_sec_uid = ?3",
                    params![creator_id, now, acc.sec_uid],
                )?;
                accounts_imported += 1;
            }
        }

        // 清理导入后不再挂接任何账号的空壳创作者
        tx.execute(
            "DELETE FROM creators WHERE NOT EXISTS (SELECT 1 FROM accounts a WHERE a.creator_id = creators.id)",
            [],
        )?;

        tx.commit()?;
        Ok(ImportBackupResult {
            settings_updated: true,
            auth_restored,
            creators_imported,
            accounts_imported,
        })
    }

    /// 更新作品状态
    pub fn update_work_status(
        &self,
        aweme_id: &str,
        status: WorkStatus,
        saved_files: Option<&[String]>,
        error_message: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let now = Self::now_str();
        if let Some(files) = saved_files {
            let files_json = serde_json::to_string(files)?;
            conn.execute(
                "UPDATE works SET status = ?1, saved_files_json = ?2, error_message = ?3, updated_at = ?4 WHERE aweme_id = ?5",
                params![status.as_str(), files_json, error_message, now, aweme_id],
            )?;
        } else {
            conn.execute(
                "UPDATE works SET status = ?1, error_message = ?2, updated_at = ?3 WHERE aweme_id = ?4",
                params![status.as_str(), error_message, now, aweme_id],
            )?;
        }
        Ok(())
    }

    /// 读取已完成作品的发布时间与保存相对路径列表（用于启动时校验/补刷早期已下载文件的元数据时间）
    pub fn list_completed_files_with_time(&self) -> Result<Vec<(i64, Vec<String>)>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT create_time, saved_files_json FROM works WHERE status = 'completed' AND create_time > 0",
        )?;
        let rows = stmt.query_map([], |r| {
            let ct: i64 = r.get(0)?;
            let raw: String = r.get(1)?;
            let files: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
            Ok((ct, files))
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    /// 将失败的作品重置为待下载（便于重试）
    pub fn retry_failed_works(&self) -> Result<usize> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let now = Self::now_str();
        let count = conn.execute(
            "UPDATE works SET status = 'pending', error_message = NULL, updated_at = ?1 WHERE status = 'failed'",
            params![now],
        )?;
        Ok(count)
    }

    /// 获取全部已完成作品的保存文件分组（用于去重扫描时精准识别多图图集归属）
    pub fn list_completed_work_file_groups(&self) -> Result<Vec<(String, String, Vec<String>)>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT aweme_id, media_type, saved_files_json
             FROM works
             WHERE status = 'completed' AND saved_files_json != '[]'",
        )?;
        let rows = stmt.query_map([], |row| {
            let aweme_id: String = row.get(0)?;
            let media_type: String = row.get(1)?;
            let files_json: String = row.get(2)?;
            let files: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();
            Ok((aweme_id, media_type, files))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 清理已被去重删除的文件路径记录（保持 `status = 'completed'` 不变，防止下次同步将重复作品重新下载回来）
    pub fn prune_deleted_saved_files(&self, deleted_rel_paths: &HashSet<String>) -> Result<usize> {
        if deleted_rel_paths.is_empty() {
            return Ok(0);
        }
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT aweme_id, saved_files_json
             FROM works
             WHERE status = 'completed' AND saved_files_json != '[]'",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .filter_map(|r| r.ok())
            .collect();
        drop(stmt);

        let now = Self::now_str();
        let mut updated = 0usize;
        for (aweme_id, files_json) in rows {
            let files: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();
            let remaining: Vec<String> = files
                .iter()
                .filter(|f| {
                    let norm = f.replace('\\', "/");
                    !deleted_rel_paths.contains(&norm)
                })
                .cloned()
                .collect();
            if remaining.len() != files.len() {
                let new_json = serde_json::to_string(&remaining).unwrap_or_else(|_| "[]".into());
                conn.execute(
                    "UPDATE works SET saved_files_json = ?1, updated_at = ?2 WHERE aweme_id = ?3",
                    params![new_json, now, aweme_id],
                )?;
                updated += 1;
            }
        }
        Ok(updated)
    }

    /// 按 ID 查询单个博主信息
    pub fn get_creator_by_id(&self, creator_id: i64) -> Result<Option<Creator>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let row = conn
            .query_row(
                "SELECT id, display_name, folder_name, enabled, note, created_at, updated_at
                 FROM creators WHERE id = ?1",
                params![creator_id],
                |r| {
                    Ok(Creator {
                        id: r.get(0)?,
                        display_name: r.get(1)?,
                        folder_name: r.get(2)?,
                        enabled: r.get::<_, i64>(3)? != 0,
                        note: r.get(4)?,
                        created_at: r.get(5)?,
                        updated_at: r.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// 列出数据库中全部博主记录（用于批量刷新每博主文件夹的已下载表）
    pub fn list_all_creators(&self) -> Result<Vec<Creator>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT id, display_name, folder_name, enabled, note, created_at, updated_at
             FROM creators ORDER BY display_name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Creator {
                id: r.get(0)?,
                display_name: r.get(1)?,
                folder_name: r.get(2)?,
                enabled: r.get::<_, i64>(3)? != 0,
                note: r.get(4)?,
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    /// 获取指定博主名下全部已完成下载的作品记录
    pub fn list_completed_works_for_creator(&self, creator_id: i64) -> Result<Vec<WorkRecord>> {
        let conn = self.conn.lock().map_err(|_| anyhow!("数据库锁异常"))?;
        let mut stmt = conn.prepare(
            "SELECT aweme_id, account_sec_uid, creator_id, title, create_time, media_type, is_top,
                    media_urls_json, saved_files_json, status, error_message, updated_at
             FROM works
             WHERE creator_id = ?1 AND status = 'completed'
             ORDER BY create_time DESC, aweme_id DESC",
        )?;
        let rows = stmt.query_map(params![creator_id], |row| {
            let media_type_str: String = row.get(5)?;
            let media_urls_json: String = row.get(7)?;
            let saved_files_json: String = row.get(8)?;
            let status_str: String = row.get(9)?;
            Ok(WorkRecord {
                aweme_id: row.get(0)?,
                account_sec_uid: row.get(1)?,
                creator_id: row.get(2)?,
                title: row.get(3)?,
                create_time: row.get(4)?,
                media_type: MediaType::from_str(&media_type_str),
                is_top: row.get::<_, i64>(6)? != 0,
                media_urls: serde_json::from_str(&media_urls_json).unwrap_or_default(),
                saved_files: serde_json::from_str(&saved_files_json).unwrap_or_default(),
                status: WorkStatus::from_str(&status_str),
                error_message: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

/// 移动文件时的重名冲突处理
fn resolve_move_conflict(target_dir: &Path, filename: &str) -> PathBuf {
    let dest = target_dir.join(filename);
    if !dest.exists() {
        return dest;
    }
    let path = Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(filename);
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    for i in 2..=9999 {
        let candidate = if ext.is_empty() {
            target_dir.join(format!("{}({})", stem, i))
        } else {
            target_dir.join(format!("{}({}).{}", stem, i, ext))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    target_dir.join(format!("{}_{}", Local::now().timestamp_millis(), filename))
}

/// 跨盘符安全移动文件（先 rename，失败时 copy + remove）
fn move_file_safely(src: &Path, dest: &Path) -> Result<()> {
    if fs::rename(src, dest).is_ok() {
        return Ok(());
    }
    fs::copy(src, dest)?;
    fs::remove_file(src)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reconcile_and_merge_creators() {
        let temp = std::env::temp_dir().join(format!("dy_db_test_{}", uuid::Uuid::new_v4()));
        let db = Database::open(&temp.join("data.db")).unwrap();
        let dl_root = temp.join("downloads");
        fs::create_dir_all(&dl_root).unwrap();

        // 1. 首次同步 2 个关注者（大号 + 小号）
        let (added, removed) = db
            .reconcile_followings(&[
                BridgeFollowingItem {
                    sec_uid: "sec_main".into(),
                    uid: "1001".into(),
                    nickname: "博主大号".into(),
                    unique_id: "main01".into(),
                    avatar_url: "".into(),
                },
                BridgeFollowingItem {
                    sec_uid: "sec_alt".into(),
                    uid: "1002".into(),
                    nickname: "博主小号".into(),
                    unique_id: "alt01".into(),
                    avatar_url: "".into(),
                },
            ], true)
            .unwrap();
        assert_eq!((added, removed), (2, 0));

        let creators = db.list_active_creators().unwrap();
        assert_eq!(creators.len(), 2);

        // 模拟小号文件夹已有下载视频
        let alt_creator = creators.iter().find(|c| c.creator.display_name == "博主小号").unwrap();
        let main_creator = creators.iter().find(|c| c.creator.display_name == "博主大号").unwrap();
        let alt_dir = dl_root.join(&alt_creator.creator.folder_name);
        fs::create_dir_all(&alt_dir).unwrap();
        fs::write(alt_dir.join("2026-12-01_小号视频.mp4"), b"video").unwrap();

        // 2. 合并大小号为一个博主
        let merge_res = db
            .merge_creators(
                main_creator.creator.id,
                &[alt_creator.creator.id],
                Some("合并后的博主"),
                &dl_root,
            )
            .unwrap();
        assert_eq!(merge_res.moved_files, 1);
        assert_eq!(merge_res.merged_accounts, 1);
        assert!(dl_root.join("合并后的博主").join("2026-12-01_小号视频.mp4").exists());

        let creators_after = db.list_active_creators().unwrap();
        assert_eq!(creators_after.len(), 1);
        assert_eq!(creators_after[0].accounts.len(), 2);

        // 3. 模拟取关小号：保留本地文件，移出小号但大号仍在清单
        let (added2, removed2) = db
            .reconcile_followings(&[BridgeFollowingItem {
                sec_uid: "sec_main".into(),
                uid: "1001".into(),
                nickname: "博主大号".into(),
                unique_id: "main01".into(),
                avatar_url: "".into(),
            }], true)
            .unwrap();
        assert_eq!((added2, removed2), (0, 1));
        let creators_after_unfollow = db.list_active_creators().unwrap();
        assert_eq!(creators_after_unfollow.len(), 1);
        assert_eq!(creators_after_unfollow[0].accounts.len(), 1);
        assert!(dl_root.join("合并后的博主").join("2026-12-01_小号视频.mp4").exists());

        let _ = fs::remove_dir_all(&temp);
    }
}
