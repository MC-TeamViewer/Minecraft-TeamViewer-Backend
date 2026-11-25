use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::Context;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{QueryBuilder, Row, Sqlite, SqlitePool};
use tokio::sync::{Mutex, MutexGuard};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::proto::teamviewer::v1::{
    FormattedText, FormattedTextSpan, TabHistoryEntry, TabHistoryHead, TabHistoryLookupResult,
    TabHistoryLookupSelector, TabHistoryResetReason, TabHistorySyncMode, TabPlayerEntry,
    tab_history_lookup_selector,
};

pub const DEFAULT_CHUNK_ENTRIES: usize = 256;
pub const MAX_CHUNK_ENTRIES: usize = 512;
pub const MAX_CHUNK_BYTES: usize = 256 * 1024;
pub const MAX_LOOKUP_SELECTORS: usize = 128;
/// 标签未变时刷新 `last_observed_at` 的最小间隔;默认 300 秒。
pub const DEFAULT_OBSERVATION_INTERVAL_MS: i64 = 300_000;
/// 过期清理单批删除行数,避免长事务撑大 WAL。
const PRUNE_BATCH_ROWS: usize = 50_000;

pub struct SyncResult {
    pub mode: i32,
    pub head: TabHistoryHead,
    pub upsert: Vec<TabHistoryEntry>,
    pub delete_uuids: Vec<String>,
    pub reset_reason: Option<i32>,
}

/// 一次过期清理的结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneReport {
    pub deltas: u64,
    pub revisions: u64,
    pub entries: u64,
}

impl PruneReport {
    pub fn total(&self) -> u64 {
        self.deltas + self.revisions + self.entries
    }
}

pub struct TabHistoryStore {
    db: SqlitePool,
    writes: Mutex<()>,
    observation_interval_ms: AtomicI64,
}

impl TabHistoryStore {
    pub fn new(db: SqlitePool) -> Self {
        Self {
            db,
            writes: Mutex::new(()),
            observation_interval_ms: AtomicI64::new(DEFAULT_OBSERVATION_INTERVAL_MS),
        }
    }

    /// 设置「标签未变时刷新 lastObserved 的最小间隔」;用于把配置接到写入路径。
    pub fn set_observation_interval_sec(&self, seconds: u64) {
        let millis = (seconds.max(1) as i64).saturating_mul(1_000);
        self.observation_interval_ms
            .store(millis, Ordering::Relaxed);
    }

    fn observation_interval_ms(&self) -> i64 {
        self.observation_interval_ms.load(Ordering::Relaxed)
    }

    pub async fn initialize(&self) -> anyhow::Result<()> {
        for statement in [
            r#"CREATE TABLE IF NOT EXISTS tab_history_heads (
                room_code TEXT PRIMARY KEY,
                revision INTEGER NOT NULL,
                digest_sha256 BLOB NOT NULL,
                record_count INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            )"#,
            r#"CREATE TABLE IF NOT EXISTS tab_history_entries (
                room_code TEXT NOT NULL,
                player_uuid TEXT NOT NULL,
                normalized_name TEXT,
                player_json TEXT NOT NULL,
                label_signature TEXT NOT NULL,
                label_first_observed_at INTEGER NOT NULL,
                last_observed_at INTEGER NOT NULL,
                revision INTEGER NOT NULL,
                etag_sha256 BLOB NOT NULL,
                source_priority INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (room_code, player_uuid)
            )"#,
            r#"CREATE TABLE IF NOT EXISTS tab_history_deltas (
                room_code TEXT NOT NULL,
                revision INTEGER NOT NULL,
                player_uuid TEXT NOT NULL,
                operation TEXT NOT NULL,
                entry_json TEXT,
                occurred_at INTEGER NOT NULL,
                PRIMARY KEY (room_code, revision, player_uuid)
            )"#,
            r#"CREATE TABLE IF NOT EXISTS tab_history_revisions (
                room_code TEXT NOT NULL,
                revision INTEGER NOT NULL,
                digest_sha256 BLOB NOT NULL,
                record_count INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (room_code, revision)
            )"#,
            "CREATE INDEX IF NOT EXISTS idx_tab_history_entries_name ON tab_history_entries (room_code, normalized_name)",
            "CREATE INDEX IF NOT EXISTS idx_tab_history_entries_last_observed ON tab_history_entries (last_observed_at)",
            "CREATE INDEX IF NOT EXISTS idx_tab_history_deltas_time ON tab_history_deltas (occurred_at)",
        ] {
            sqlx::query(statement).execute(&self.db).await?;
        }
        let _ = sqlx::query(
            "ALTER TABLE tab_history_entries ADD COLUMN source_priority INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&self.db)
        .await;
        Ok(())
    }

    pub(crate) async fn lock_writes(&self) -> MutexGuard<'_, ()> {
        self.writes.lock().await
    }

    pub async fn upsert_players(
        &self,
        room: &str,
        players: &[TabPlayerEntry],
        observed_at_ms: i64,
    ) -> anyhow::Result<bool> {
        self.upsert_players_with_priority(room, players, observed_at_ms, 0)
            .await
    }

    pub async fn upsert_authoritative_players(
        &self,
        room: &str,
        players: &[TabPlayerEntry],
        observed_at_ms: i64,
    ) -> anyhow::Result<bool> {
        self.upsert_players_with_priority(room, players, observed_at_ms, 100)
            .await
    }

    async fn upsert_players_with_priority(
        &self,
        room: &str,
        players: &[TabPlayerEntry],
        observed_at_ms: i64,
        source_priority: i64,
    ) -> anyhow::Result<bool> {
        let mut normalized = BTreeMap::new();
        for player in players {
            if let Some(player) = sanitize_player(player)
                && let Some(uuid) = player.uuid.clone()
            {
                normalized.insert(uuid, player);
            }
        }
        if normalized.is_empty() {
            return Ok(false);
        }

        let _guard = self.writes.lock().await;
        let mut transaction = self.db.begin().await?;
        let revision = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM tab_history_heads WHERE room_code = ?",
        )
        .bind(room)
        .fetch_optional(&mut *transaction)
        .await?
        .unwrap_or(0)
            + 1;
        let mut changed = false;

        for (player_uuid, player) in normalized {
            let row = sqlx::query(
                "SELECT player_json, label_signature, label_first_observed_at, last_observed_at, source_priority FROM tab_history_entries WHERE room_code = ? AND player_uuid = ?",
            )
            .bind(room)
            .bind(&player_uuid)
            .fetch_optional(&mut *transaction)
            .await?;
            if let Some(row) = &row {
                if row.get::<i64, _>("source_priority") > source_priority {
                    continue;
                }
                let persisted = player_from_json(&row.get::<String, _>("player_json"))?;
                if display_label_quality(&player) < display_label_quality(&persisted) {
                    continue;
                }
            }
            let player_value = player_to_value(&player);
            let player_json = canonical_json(&player_value)?;
            let signature = sha256_hex(player_json.as_bytes());
            let label_changed = row
                .as_ref()
                .is_none_or(|row| row.get::<String, _>("label_signature") != signature);
            let first_at = if label_changed {
                observed_at_ms
            } else {
                row.as_ref()
                    .map_or(observed_at_ms, |row| row.get("label_first_observed_at"))
            };
            if !label_changed {
                // 标签内容未变:只按间隔刷新 last_observed_at。
                // 不重算 etag、不写 delta、不推进 revision —— 否则每次心跳都会
                // 制造一条完整快照增量,空闲服务器也会无限膨胀。
                let Some(row) = row.as_ref() else { continue };
                let last_seen: i64 = row.get("last_observed_at");
                if observed_at_ms - last_seen < self.observation_interval_ms() {
                    continue;
                }
                sqlx::query(
                    "UPDATE tab_history_entries SET last_observed_at = ? \
                     WHERE room_code = ? AND player_uuid = ?",
                )
                .bind(observed_at_ms)
                .bind(room)
                .bind(&player_uuid)
                .execute(&mut *transaction)
                .await?;
                continue;
            }
            let etag = entry_etag(&player_value, first_at, observed_at_ms)?;
            let entry = TabHistoryEntry {
                player: Some(player.clone()),
                label_first_observed_at_utc_ms: first_at,
                last_observed_at_utc_ms: observed_at_ms,
                revision: revision as u64,
                etag_sha256: etag.clone(),
            };
            sqlx::query(
                r#"INSERT INTO tab_history_entries (
                    room_code, player_uuid, normalized_name, player_json, label_signature,
                    label_first_observed_at, last_observed_at, revision, etag_sha256
                    , source_priority
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(room_code, player_uuid) DO UPDATE SET
                    normalized_name = excluded.normalized_name,
                    player_json = excluded.player_json,
                    label_signature = excluded.label_signature,
                    label_first_observed_at = excluded.label_first_observed_at,
                    last_observed_at = excluded.last_observed_at,
                    revision = excluded.revision,
                    etag_sha256 = excluded.etag_sha256,
                    source_priority = excluded.source_priority"#,
            )
            .bind(room)
            .bind(&player_uuid)
            .bind(player.name.as_deref().map(normalize_name))
            .bind(player_json)
            .bind(signature)
            .bind(first_at)
            .bind(observed_at_ms)
            .bind(revision)
            .bind(etag)
            .bind(source_priority)
            .execute(&mut *transaction)
            .await?;
            sqlx::query(
                "INSERT OR REPLACE INTO tab_history_deltas VALUES (?, ?, ?, 'upsert', ?, ?)",
            )
            .bind(room)
            .bind(revision)
            .bind(&player_uuid)
            .bind(entry_to_json(&entry)?)
            .bind(observed_at_ms)
            .execute(&mut *transaction)
            .await?;
            changed = true;
        }

        if changed {
            write_head(&mut transaction, room, revision, observed_at_ms).await?;
        }
        transaction.commit().await?;
        Ok(changed)
    }

    pub async fn head(&self, room: &str) -> anyhow::Result<TabHistoryHead> {
        read_head(&self.db, room).await
    }

    pub async fn sync(
        &self,
        room: &str,
        preferred_mode: i32,
        base_revision: Option<u64>,
        base_digest: Option<&[u8]>,
        allow_full_fallback: bool,
    ) -> anyhow::Result<SyncResult> {
        let head = self.head(room).await?;
        let mut mode = if preferred_mode == TabHistorySyncMode::Delta as i32 {
            TabHistorySyncMode::Delta
        } else {
            TabHistorySyncMode::Full
        };
        let mut reset_reason = None;
        if mode == TabHistorySyncMode::Delta {
            let known_digest = if base_revision == Some(0) {
                Some(Sha256::digest([]).to_vec())
            } else if let Some(revision) = base_revision {
                sqlx::query_scalar::<_, Vec<u8>>(
                    "SELECT digest_sha256 FROM tab_history_revisions WHERE room_code = ? AND revision = ?",
                )
                .bind(room)
                .bind(revision as i64)
                .fetch_optional(&self.db)
                .await?
            } else {
                None
            };
            reset_reason = if base_revision.is_none() || known_digest.is_none() {
                Some(TabHistoryResetReason::BaseUnknown)
            } else if base_digest.is_some_and(|digest| Some(digest) != known_digest.as_deref()) {
                Some(TabHistoryResetReason::DigestMismatch)
            } else if base_revision
                .is_some_and(|revision| revision < head.oldest_available_delta_revision)
            {
                Some(TabHistoryResetReason::DeltaExpired)
            } else {
                None
            };
            if reset_reason.is_some() && allow_full_fallback {
                mode = TabHistorySyncMode::Full;
                reset_reason = None;
            }
        }

        let (upsert, delete_uuids) = if mode == TabHistorySyncMode::Full {
            let rows = sqlx::query(
                "SELECT * FROM tab_history_entries WHERE room_code = ? ORDER BY player_uuid",
            )
            .bind(room)
            .fetch_all(&self.db)
            .await?;
            let entries = rows
                .iter()
                .map(entry_from_row)
                .collect::<anyhow::Result<_>>()?;
            (entries, Vec::new())
        } else if reset_reason.is_none() {
            let rows = sqlx::query(
                "SELECT player_uuid, operation, entry_json FROM tab_history_deltas WHERE room_code = ? AND revision > ? ORDER BY revision, player_uuid",
            )
            .bind(room)
            .bind(base_revision.unwrap_or(0) as i64)
            .fetch_all(&self.db)
            .await?;
            let mut latest = BTreeMap::new();
            for row in rows {
                latest.insert(
                    row.get::<String, _>("player_uuid"),
                    (
                        row.get::<String, _>("operation"),
                        row.try_get::<String, _>("entry_json").ok(),
                    ),
                );
            }
            let mut upsert = Vec::new();
            let mut deletes = Vec::new();
            for (uuid, (operation, entry_json)) in latest {
                if operation == "upsert" {
                    if let Some(entry_json) = entry_json {
                        upsert.push(entry_from_json(&entry_json)?);
                    }
                } else {
                    deletes.push(uuid);
                }
            }
            (upsert, deletes)
        } else {
            (Vec::new(), Vec::new())
        };
        Ok(SyncResult {
            mode: mode as i32,
            head,
            upsert,
            delete_uuids,
            reset_reason: reset_reason.map(|reason| reason as i32),
        })
    }

    pub async fn lookup(
        &self,
        room: &str,
        selectors: &[TabHistoryLookupSelector],
    ) -> anyhow::Result<(TabHistoryHead, Vec<TabHistoryLookupResult>)> {
        let head = self.head(room).await?;
        let mut results = Vec::with_capacity(selectors.len());
        for (index, selector) in selectors.iter().enumerate() {
            let rows = match selector.selector.as_ref() {
                Some(tab_history_lookup_selector::Selector::Uuid(value)) => {
                    if let Some(value) = normalize_uuid(value) {
                        sqlx::query("SELECT * FROM tab_history_entries WHERE room_code = ? AND player_uuid = ?")
                            .bind(room).bind(value).fetch_all(&self.db).await?
                    } else {
                        Vec::new()
                    }
                }
                Some(tab_history_lookup_selector::Selector::Name(value)) => {
                    let value = normalize_name(value);
                    if value.is_empty() {
                        Vec::new()
                    } else {
                        sqlx::query("SELECT * FROM tab_history_entries WHERE room_code = ? AND normalized_name = ? ORDER BY player_uuid")
                            .bind(room).bind(value).fetch_all(&self.db).await?
                    }
                }
                None => Vec::new(),
            };
            results.push(TabHistoryLookupResult {
                selector_index: index as u32,
                entries: rows
                    .iter()
                    .map(entry_from_row)
                    .collect::<anyhow::Result<_>>()?,
            });
        }
        Ok((head, results))
    }

    pub async fn admin_list(
        &self,
        room: Option<&str>,
        search: Option<&str>,
        page: u32,
        page_size: u32,
    ) -> anyhow::Result<Value> {
        let room = room.map(str::trim).filter(|value| !value.is_empty());
        let search = search.map(str::trim).filter(|value| !value.is_empty());
        let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM tab_history_entries");
        append_admin_filters(&mut count, room, search);
        let total = count
            .build_query_scalar::<i64>()
            .fetch_one(&self.db)
            .await?;

        let mut query = QueryBuilder::<Sqlite>::new("SELECT * FROM tab_history_entries");
        append_admin_filters(&mut query, room, search);
        query.push(" ORDER BY last_observed_at DESC, room_code ASC, player_uuid ASC LIMIT ");
        query.push_bind(i64::from(page_size));
        query.push(" OFFSET ");
        query.push_bind(i64::from((page - 1) * page_size));
        let rows = query.build().fetch_all(&self.db).await?;
        let items = rows
            .iter()
            .map(|row| {
                let player =
                    player_to_value(&player_from_json(&row.get::<String, _>("player_json"))?);
                Ok(json!({
                    "roomCode": row.get::<String, _>("room_code"),
                    "playerUuid": row.get::<String, _>("player_uuid"),
                    "player": player,
                    "labelFirstObservedAtUtcMs": row.get::<i64, _>("label_first_observed_at"),
                    "lastObservedAtUtcMs": row.get::<i64, _>("last_observed_at"),
                    "revision": row.get::<i64, _>("revision"),
                }))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let available_rooms = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT room_code FROM tab_history_entries ORDER BY room_code",
        )
        .fetch_all(&self.db)
        .await?;
        Ok(json!({
            "items": items,
            "total": total,
            "page": page,
            "pageSize": page_size,
            "availableRooms": available_rooms,
        }))
    }

    pub async fn admin_delete(
        &self,
        room: &str,
        player_uuids: &[String],
    ) -> anyhow::Result<Vec<String>> {
        let room = room.trim();
        if room.is_empty() {
            return Ok(Vec::new());
        }
        let mut normalized = player_uuids
            .iter()
            .filter_map(|value| normalize_uuid(value))
            .collect::<Vec<_>>();
        normalized.sort();
        normalized.dedup();
        if normalized.is_empty() {
            return Ok(Vec::new());
        }

        let _guard = self.writes.lock().await;
        let mut transaction = self.db.begin().await?;
        let revision = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM tab_history_heads WHERE room_code = ?",
        )
        .bind(room)
        .fetch_optional(&mut *transaction)
        .await?
        .unwrap_or(0)
            + 1;
        let stamp = unix_millis();
        let mut deleted = Vec::new();
        for player_uuid in normalized {
            let result = sqlx::query(
                "DELETE FROM tab_history_entries WHERE room_code = ? AND player_uuid = ?",
            )
            .bind(room)
            .bind(&player_uuid)
            .execute(&mut *transaction)
            .await?;
            if result.rows_affected() == 0 {
                continue;
            }
            sqlx::query(
                "INSERT OR REPLACE INTO tab_history_deltas VALUES (?, ?, ?, 'delete', NULL, ?)",
            )
            .bind(room)
            .bind(revision)
            .bind(&player_uuid)
            .bind(stamp)
            .execute(&mut *transaction)
            .await?;
            deleted.push(player_uuid);
        }
        if !deleted.is_empty() {
            write_head(&mut transaction, room, revision, stamp).await?;
        }
        transaction.commit().await?;
        Ok(deleted)
    }

    /// 按保留策略清理过期数据。
    ///
    /// - `retention_days`:玩家标签(entries)保留天数,`0` 表示永久保留。
    /// - `delta_retention_days`:增量日志(deltas/revisions)保留天数,`0` 表示永久保留。
    ///
    /// 每个房间的 head revision 行恒被保留,保证 `sync()` 的 base 校验可用。
    pub async fn prune(
        &self,
        retention_days: u32,
        delta_retention_days: u32,
    ) -> anyhow::Result<PruneReport> {
        let mut report = PruneReport::default();
        if retention_days == 0 && delta_retention_days == 0 {
            return Ok(report);
        }
        let now_ms = unix_millis();
        // 与写入路径互斥,避免清理过程中插进新行。
        let _guard = self.writes.lock().await;

        if delta_retention_days > 0 {
            let cutoff = now_ms - i64::from(delta_retention_days) * 86_400_000;
            loop {
                let deleted = sqlx::query(
                    "DELETE FROM tab_history_deltas WHERE rowid IN (\
                     SELECT rowid FROM tab_history_deltas WHERE occurred_at < ? LIMIT ?)",
                )
                .bind(cutoff)
                .bind(PRUNE_BATCH_ROWS as i64)
                .execute(&self.db)
                .await?
                .rows_affected();
                report.deltas += deleted;
                if deleted < PRUNE_BATCH_ROWS as u64 {
                    break;
                }
            }
            // 只清早于 cutoff 的 revision 行,并保留每个房间的 head。
            // 用 NOT EXISTS 而非 `revision < (SELECT ...)`:房间被整体删除后
            // heads 里没有对应行,标量子查询会返回 NULL 使条件恒假,
            // 导致孤儿 revision 永久残留。
            report.revisions = sqlx::query(
                "DELETE FROM tab_history_revisions WHERE created_at < ? AND NOT EXISTS (\
                 SELECT 1 FROM tab_history_heads h \
                 WHERE h.room_code = tab_history_revisions.room_code \
                 AND h.revision >= tab_history_revisions.revision)",
            )
            .bind(cutoff)
            .execute(&self.db)
            .await?
            .rows_affected();
        }

        if retention_days > 0 {
            let cutoff = now_ms - i64::from(retention_days) * 86_400_000;
            loop {
                let deleted = sqlx::query(
                    "DELETE FROM tab_history_entries WHERE rowid IN (\
                     SELECT rowid FROM tab_history_entries WHERE last_observed_at < ? LIMIT ?)",
                )
                .bind(cutoff)
                .bind(PRUNE_BATCH_ROWS as i64)
                .execute(&self.db)
                .await?
                .rows_affected();
                report.entries += deleted;
                if deleted < PRUNE_BATCH_ROWS as u64 {
                    break;
                }
            }
        }

        Ok(report)
    }
}

fn append_admin_filters(
    query: &mut QueryBuilder<'_, Sqlite>,
    room: Option<&str>,
    search: Option<&str>,
) {
    if room.is_none() && search.is_none() {
        return;
    }
    query.push(" WHERE ");
    let mut separated = query.separated(" AND ");
    if let Some(room) = room {
        separated
            .push("room_code = ")
            .push_bind_unseparated(room.to_owned());
    }
    if let Some(search) = search {
        let wildcard = format!("%{}%", normalize_name(search));
        separated
            .push("(LOWER(player_uuid) LIKE ")
            .push_bind_unseparated(wildcard.clone())
            .push_unseparated(" OR normalized_name LIKE ")
            .push_bind_unseparated(wildcard.clone())
            .push_unseparated(" OR LOWER(player_json) LIKE ")
            .push_bind_unseparated(wildcard)
            .push_unseparated(")");
    }
}

async fn write_head(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    room: &str,
    revision: i64,
    stamp: i64,
) -> anyhow::Result<()> {
    let rows = sqlx::query(
        "SELECT player_uuid, etag_sha256 FROM tab_history_entries WHERE room_code = ? ORDER BY player_uuid",
    )
    .bind(room)
    .fetch_all(&mut **transaction)
    .await?;
    let mut digest = Sha256::new();
    for row in &rows {
        let player_uuid = Uuid::parse_str(&row.get::<String, _>("player_uuid"))?;
        digest.update(player_uuid.as_bytes());
        digest.update(row.get::<Vec<u8>, _>("etag_sha256"));
    }
    let digest = digest.finalize().to_vec();
    sqlx::query("INSERT OR REPLACE INTO tab_history_heads VALUES (?, ?, ?, ?, ?)")
        .bind(room)
        .bind(revision)
        .bind(&digest)
        .bind(rows.len() as i64)
        .bind(stamp)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("INSERT OR REPLACE INTO tab_history_revisions VALUES (?, ?, ?, ?, ?)")
        .bind(room)
        .bind(revision)
        .bind(digest)
        .bind(rows.len() as i64)
        .bind(stamp)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

async fn read_head(db: &SqlitePool, room: &str) -> anyhow::Result<TabHistoryHead> {
    let row = sqlx::query("SELECT * FROM tab_history_heads WHERE room_code = ?")
        .bind(room)
        .fetch_optional(db)
        .await?;
    let minimum = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MIN(revision) FROM tab_history_deltas WHERE room_code = ?",
    )
    .bind(room)
    .fetch_one(db)
    .await?
    .unwrap_or(0);
    Ok(if let Some(row) = row {
        let revision = row.get::<i64, _>("revision") as u64;
        TabHistoryHead {
            revision,
            digest_sha256: row.get("digest_sha256"),
            record_count: row.get::<i64, _>("record_count") as u32,
            generated_at_utc_ms: row.get("updated_at"),
            oldest_available_delta_revision: if minimum > 0 {
                (minimum - 1) as u64
            } else {
                revision
            },
        }
    } else {
        TabHistoryHead {
            revision: 0,
            digest_sha256: Sha256::digest([]).to_vec(),
            record_count: 0,
            generated_at_utc_ms: unix_millis(),
            oldest_available_delta_revision: 0,
        }
    })
}

fn entry_from_row(row: &sqlx::sqlite::SqliteRow) -> anyhow::Result<TabHistoryEntry> {
    Ok(TabHistoryEntry {
        player: Some(player_from_json(&row.get::<String, _>("player_json"))?),
        label_first_observed_at_utc_ms: row.get("label_first_observed_at"),
        last_observed_at_utc_ms: row.get("last_observed_at"),
        revision: row.get::<i64, _>("revision") as u64,
        etag_sha256: row.get("etag_sha256"),
    })
}

fn entry_to_json(entry: &TabHistoryEntry) -> anyhow::Result<String> {
    canonical_json(&json!({
        "player": entry.player.as_ref().map(player_to_value),
        "labelFirstObservedAtUtcMs": entry.label_first_observed_at_utc_ms,
        "lastObservedAtUtcMs": entry.last_observed_at_utc_ms,
        "revision": entry.revision,
        "etagSha256": hex(&entry.etag_sha256),
    }))
}

fn entry_from_json(raw: &str) -> anyhow::Result<TabHistoryEntry> {
    let value: Value = serde_json::from_str(raw)?;
    Ok(TabHistoryEntry {
        player: value.get("player").map(player_from_value).transpose()?,
        label_first_observed_at_utc_ms: value["labelFirstObservedAtUtcMs"].as_i64().unwrap_or(0),
        last_observed_at_utc_ms: value["lastObservedAtUtcMs"].as_i64().unwrap_or(0),
        revision: value["revision"].as_u64().unwrap_or(0),
        etag_sha256: unhex(value["etagSha256"].as_str().unwrap_or(""))?,
    })
}

fn sanitize_player(raw: &TabPlayerEntry) -> Option<TabPlayerEntry> {
    let uuid = normalize_uuid(raw.uuid.as_deref()?)?;
    let mut player = raw.clone();
    player.uuid = Some(uuid);
    player.name = truncate(player.name.as_deref(), 256);
    player.display_name = truncate(player.display_name.as_deref(), 4096);
    player.prefixed_name = truncate(player.prefixed_name.as_deref(), 4096);
    player.scoreboard_team_id = truncate(player.scoreboard_team_id.as_deref(), 256);
    player.scoreboard_prefix = truncate(player.scoreboard_prefix.as_deref(), 4096);
    player.scoreboard_suffix = truncate(player.scoreboard_suffix.as_deref(), 4096);
    if player.scoreboard_prefix.is_none() {
        player.scoreboard_prefix.clone_from(&player.prefixed_name);
    }
    if player.prefixed_name.is_none() {
        player.prefixed_name.clone_from(&player.scoreboard_prefix);
    }
    player.formatted_display_name = sanitize_formatted(
        player.formatted_display_name.as_ref(),
        player.display_name.as_deref(),
    );
    player.formatted_scoreboard_prefix = sanitize_formatted(
        player.formatted_scoreboard_prefix.as_ref(),
        player.scoreboard_prefix.as_deref(),
    );
    player.formatted_scoreboard_suffix = sanitize_formatted(
        player.formatted_scoreboard_suffix.as_ref(),
        player.scoreboard_suffix.as_deref(),
    );
    Some(player)
}

fn sanitize_formatted(
    value: Option<&FormattedText>,
    fallback: Option<&str>,
) -> Option<FormattedText> {
    let value = value?;
    let mut spans: Vec<FormattedTextSpan> = Vec::new();
    let mut bytes = 0;
    for span in &value.spans {
        if span.text.is_empty() {
            continue;
        }
        bytes += span.text.len();
        if bytes > 4096 {
            return fallback.map(plain_formatted);
        }
        if spans.len() >= 64 {
            return fallback.map(plain_formatted);
        }
        let mut style = span.clone();
        style.text.clear();
        if let Some(previous) = spans.last_mut() {
            let mut previous_style = previous.clone();
            previous_style.text.clear();
            if previous_style == style {
                previous.text.push_str(&span.text);
                continue;
            }
        }
        spans.push(span.clone());
    }
    let plain_text: String = spans.iter().map(|span| span.text.as_str()).collect();
    let expected = if value.plain_text.is_empty() {
        fallback.unwrap_or_default()
    } else {
        &value.plain_text
    };
    if plain_text != expected {
        return fallback.or(Some(expected)).map(plain_formatted);
    }
    Some(FormattedText { plain_text, spans })
}

fn plain_formatted(value: &str) -> FormattedText {
    FormattedText {
        plain_text: value.to_owned(),
        spans: if value.is_empty() {
            Vec::new()
        } else {
            vec![FormattedTextSpan {
                text: value.to_owned(),
                ..Default::default()
            }]
        },
    }
}

fn display_label_quality(player: &TabPlayerEntry) -> u8 {
    let display = player.display_name.as_deref().unwrap_or_default().trim();
    if display.is_empty() {
        return 0;
    }
    let prefix = player
        .scoreboard_prefix
        .as_deref()
        .or(player.prefixed_name.as_deref())
        .unwrap_or_default()
        .trim();
    if !prefix.is_empty() && display == prefix {
        1
    } else {
        2
    }
}

fn player_to_value(player: &TabPlayerEntry) -> Value {
    let mut map = Map::new();
    macro_rules! text {
        ($field:ident, $name:literal) => {
            if let Some(value) = &player.$field {
                map.insert($name.to_owned(), Value::String(value.clone()));
            }
        };
    }
    text!(uuid, "uuid");
    text!(name, "name");
    text!(display_name, "displayName");
    text!(prefixed_name, "prefixedName");
    text!(scoreboard_team_id, "scoreboardTeamId");
    text!(scoreboard_prefix, "scoreboardPrefix");
    text!(scoreboard_suffix, "scoreboardSuffix");
    if let Some(value) = player.scoreboard_color_rgb {
        map.insert("scoreboardColorRgb".to_owned(), json!(value & 0x00ff_ffff));
    }
    for (name, value) in [
        ("formattedDisplayName", &player.formatted_display_name),
        (
            "formattedScoreboardPrefix",
            &player.formatted_scoreboard_prefix,
        ),
        (
            "formattedScoreboardSuffix",
            &player.formatted_scoreboard_suffix,
        ),
    ] {
        if let Some(value) = value {
            map.insert(name.to_owned(), formatted_to_value(value));
        }
    }
    Value::Object(map)
}

fn formatted_to_value(value: &FormattedText) -> Value {
    json!({
        "plainText": value.plain_text,
        "spans": value.spans.iter().map(span_to_value).collect::<Vec<_>>(),
    })
}

fn span_to_value(span: &FormattedTextSpan) -> Value {
    let mut map = Map::new();
    map.insert("text".to_owned(), Value::String(span.text.clone()));
    macro_rules! optional {
        ($field:ident, $name:literal) => {
            if let Some(value) = &span.$field {
                map.insert($name.to_owned(), json!(value));
            }
        };
    }
    optional!(color_argb, "colorArgb");
    optional!(shadow_color_argb, "shadowColorArgb");
    optional!(bold, "bold");
    optional!(italic, "italic");
    optional!(underlined, "underlined");
    optional!(strikethrough, "strikethrough");
    optional!(obfuscated, "obfuscated");
    optional!(font_id, "fontId");
    Value::Object(map)
}

fn player_from_json(raw: &str) -> anyhow::Result<TabPlayerEntry> {
    player_from_value(&serde_json::from_str(raw)?)
}

fn player_from_value(value: &Value) -> anyhow::Result<TabPlayerEntry> {
    let formatted = |name: &str| value.get(name).map(formatted_from_value).transpose();
    Ok(TabPlayerEntry {
        uuid: string(value, "uuid"),
        name: string(value, "name"),
        display_name: string(value, "displayName"),
        prefixed_name: string(value, "prefixedName"),
        scoreboard_team_id: string(value, "scoreboardTeamId"),
        scoreboard_prefix: string(value, "scoreboardPrefix"),
        scoreboard_suffix: string(value, "scoreboardSuffix"),
        scoreboard_color_rgb: value["scoreboardColorRgb"]
            .as_u64()
            .map(|value| value as u32),
        formatted_display_name: formatted("formattedDisplayName")?,
        formatted_scoreboard_prefix: formatted("formattedScoreboardPrefix")?,
        formatted_scoreboard_suffix: formatted("formattedScoreboardSuffix")?,
    })
}

fn formatted_from_value(value: &Value) -> anyhow::Result<FormattedText> {
    let spans = value["spans"]
        .as_array()
        .into_iter()
        .flatten()
        .map(span_from_value)
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(FormattedText {
        plain_text: value["plainText"].as_str().unwrap_or_default().to_owned(),
        spans,
    })
}

fn span_from_value(value: &Value) -> anyhow::Result<FormattedTextSpan> {
    Ok(FormattedTextSpan {
        text: value["text"].as_str().unwrap_or_default().to_owned(),
        color_argb: value["colorArgb"].as_u64().map(|value| value as u32),
        shadow_color_argb: value["shadowColorArgb"].as_u64().map(|value| value as u32),
        bold: value["bold"].as_bool(),
        italic: value["italic"].as_bool(),
        underlined: value["underlined"].as_bool(),
        strikethrough: value["strikethrough"].as_bool(),
        obfuscated: value["obfuscated"].as_bool(),
        font_id: string(value, "fontId"),
    })
}

fn normalize_uuid(value: &str) -> Option<String> {
    Uuid::parse_str(value.trim())
        .ok()
        .map(|uuid| uuid.hyphenated().to_string())
}

fn normalize_name(value: &str) -> String {
    value.trim().nfkc().flat_map(char::to_lowercase).collect()
}

fn truncate(value: Option<&str>, max_bytes: usize) -> Option<String> {
    let value = value?;
    if value.len() <= max_bytes {
        return Some(value.to_owned());
    }
    let mut boundary = max_bytes;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    Some(value[..boundary].to_owned())
}

fn entry_etag(player: &Value, first_at: i64, last_at: i64) -> anyhow::Result<Vec<u8>> {
    let value = json!({
        "player": player,
        "labelFirstObservedAtUtcMs": first_at,
        "lastObservedAtUtcMs": last_at,
    });
    Ok(Sha256::digest(canonical_json(&value)?.as_bytes()).to_vec())
}

fn canonical_json(value: &Value) -> anyhow::Result<String> {
    serde_json::to_string(value).context("serialize canonical tab history JSON")
}

fn sha256_hex(value: &[u8]) -> String {
    hex(&Sha256::digest(value))
}

fn hex(value: &[u8]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(value: &str) -> anyhow::Result<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        anyhow::bail!("invalid hex length");
    }
    (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16).map_err(Into::into))
        .collect()
}

fn string(value: &Value, name: &str) -> Option<String> {
    value.get(name)?.as_str().map(ToOwned::to_owned)
}

fn unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_player_json_matches_api_shape() {
        let player = sanitize_player(&TabPlayerEntry {
            uuid: Some("00000000000000000000000000000001".to_owned()),
            name: Some("Alice".to_owned()),
            scoreboard_prefix: Some("[A]".to_owned()),
            ..Default::default()
        })
        .expect("player");
        assert_eq!(
            canonical_json(&player_to_value(&player)).expect("json"),
            r#"{"name":"Alice","prefixedName":"[A]","scoreboardPrefix":"[A]","uuid":"00000000-0000-0000-0000-000000000001"}"#
        );
    }

    #[tokio::test]
    async fn authoritative_directory_label_cannot_be_overwritten_by_normal_tab() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let store = TabHistoryStore::new(db);
        store.initialize().await.unwrap();
        let uuid = "00000000-0000-0000-0000-000000000001";
        let ordinary = TabPlayerEntry {
            uuid: Some(uuid.to_owned()),
            name: Some("Alice".to_owned()),
            display_name: Some("[Wrong] Alice".to_owned()),
            ..Default::default()
        };
        let official = TabPlayerEntry {
            uuid: Some(uuid.to_owned()),
            name: Some("Alice".to_owned()),
            display_name: Some("[Official] Alice".to_owned()),
            scoreboard_prefix: Some("[Official]".to_owned()),
            ..Default::default()
        };
        store
            .upsert_players("room", std::slice::from_ref(&ordinary), 1_000)
            .await
            .unwrap();
        store
            .upsert_authoritative_players("room", &[official], 2_000)
            .await
            .unwrap();
        store
            .upsert_players("room", &[ordinary], 3_000)
            .await
            .unwrap();
        let (_, results) = store
            .lookup(
                "room",
                &[TabHistoryLookupSelector {
                    selector: Some(tab_history_lookup_selector::Selector::Uuid(uuid.to_owned())),
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            results[0].entries[0]
                .player
                .as_ref()
                .unwrap()
                .display_name
                .as_deref(),
            Some("[Official] Alice")
        );
    }

    async fn store() -> TabHistoryStore {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let store = TabHistoryStore::new(db);
        store.initialize().await.unwrap();
        store
    }

    fn player(uuid: &str, name: &str) -> TabPlayerEntry {
        TabPlayerEntry {
            uuid: Some(uuid.to_owned()),
            name: Some(name.to_owned()),
            ..Default::default()
        }
    }

    async fn count(store: &TabHistoryStore, table: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&store.db)
            .await
            .unwrap()
    }

    async fn head_revision(store: &TabHistoryStore, room: &str) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT revision FROM tab_history_heads WHERE room_code = ?")
            .bind(room)
            .fetch_optional(&store.db)
            .await
            .unwrap()
            .unwrap_or(0)
    }

    async fn last_observed(store: &TabHistoryStore, room: &str, uuid: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT last_observed_at FROM tab_history_entries WHERE room_code = ? AND player_uuid = ?",
        )
        .bind(room)
        .bind(uuid)
        .fetch_one(&store.db)
        .await
        .unwrap()
    }

    async fn etag(store: &TabHistoryStore, room: &str, uuid: &str) -> Vec<u8> {
        sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT etag_sha256 FROM tab_history_entries WHERE room_code = ? AND player_uuid = ?",
        )
        .bind(room)
        .bind(uuid)
        .fetch_one(&store.db)
        .await
        .unwrap()
    }

    const UUID_A: &str = "00000000-0000-0000-0000-0000000000a1";

    /// 标签未变时,超过观测间隔的重复上报只刷新 last_observed_at,
    /// 不得产生 delta、不得推进 revision。
    #[tokio::test]
    async fn observation_refresh_does_not_write_delta_or_bump_revision() {
        let store = store().await;
        store.set_observation_interval_sec(300);
        let tab = vec![player(UUID_A, "Alice")];

        store.upsert_players("room", &tab, 1_000_000).await.unwrap();
        let revision_after_first = head_revision(&store, "room").await;
        let deltas_after_first = count(&store, "tab_history_deltas").await;
        assert_eq!(deltas_after_first, 1, "首次上报应写一条 delta");

        // 间隔内重复上报:完全跳过
        store.upsert_players("room", &tab, 1_100_000).await.unwrap();
        assert_eq!(
            count(&store, "tab_history_deltas").await,
            deltas_after_first,
            "间隔内的重复上报不应写 delta"
        );
        assert_eq!(last_observed(&store, "room", UUID_A).await, 1_000_000);

        // 超过 300 秒的重复上报:只刷新时间,不写 delta、不动 revision
        let observed = 1_000_000 + 400_000;
        store.upsert_players("room", &tab, observed).await.unwrap();
        assert_eq!(
            count(&store, "tab_history_deltas").await,
            deltas_after_first,
            "标签未变时不得新增 delta"
        );
        assert_eq!(
            head_revision(&store, "room").await,
            revision_after_first,
            "标签未变时不得推进 revision"
        );
        assert_eq!(
            last_observed(&store, "room", UUID_A).await,
            observed,
            "last_observed_at 应被刷新"
        );
    }

    /// 观测刷新不得改写 etag —— 否则 head digest 会与客户端缓存的 etag 集合脱节。
    #[tokio::test]
    async fn observation_refresh_preserves_etag_and_head_digest() {
        let store = store().await;
        store.set_observation_interval_sec(300);
        let tab = vec![player(UUID_A, "Alice")];
        store.upsert_players("room", &tab, 1_000_000).await.unwrap();
        let etag_before = etag(&store, "room", UUID_A).await;
        let digest_before = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT digest_sha256 FROM tab_history_heads WHERE room_code = ?",
        )
        .bind("room")
        .fetch_one(&store.db)
        .await
        .unwrap();

        store
            .upsert_players("room", &tab, 1_000_000 + 400_000)
            .await
            .unwrap();

        assert_eq!(
            etag(&store, "room", UUID_A).await,
            etag_before,
            "etag 不应因观测刷新而改变"
        );
        let digest_after = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT digest_sha256 FROM tab_history_heads WHERE room_code = ?",
        )
        .bind("room")
        .fetch_one(&store.db)
        .await
        .unwrap();
        assert_eq!(digest_after, digest_before, "head digest 不应变化");
    }

    /// 标签真变化时,仍必须写 delta 并推进 revision。
    #[tokio::test]
    async fn label_change_still_writes_delta_and_bumps_revision() {
        let store = store().await;
        store.set_observation_interval_sec(300);
        store
            .upsert_players("room", &[player(UUID_A, "Alice")], 1_000_000)
            .await
            .unwrap();
        let revision_before = head_revision(&store, "room").await;
        let deltas_before = count(&store, "tab_history_deltas").await;

        // 改名 = 标签变化,即便在观测间隔内也必须落盘
        store
            .upsert_players("room", &[player(UUID_A, "Bob")], 1_000_100)
            .await
            .unwrap();

        assert_eq!(
            count(&store, "tab_history_deltas").await,
            deltas_before + 1,
            "标签变化应写 delta"
        );
        assert!(
            head_revision(&store, "room").await > revision_before,
            "标签变化应推进 revision"
        );

        // 客户端可拿到这条变更
        let (_, results) = store
            .lookup(
                "room",
                &[TabHistoryLookupSelector {
                    selector: Some(tab_history_lookup_selector::Selector::Uuid(
                        UUID_A.to_owned(),
                    )),
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            results[0].entries[0]
                .player
                .as_ref()
                .unwrap()
                .name
                .as_deref(),
            Some("Bob")
        );
    }

    /// prune 按 delta_retention_days 删除过期增量,并保留每个 room 的 head revision。
    #[tokio::test]
    async fn prune_deletes_expired_deltas_and_keeps_head_revision() {
        let store = store().await;
        let now = unix_millis();
        let old = now - 40 * 86_400_000; // 40 天前

        store
            .upsert_players("room", &[player(UUID_A, "Alice")], old)
            .await
            .unwrap();
        store
            .upsert_players("room", &[player(UUID_A, "Bob")], now)
            .await
            .unwrap();
        assert_eq!(count(&store, "tab_history_deltas").await, 2);

        let report = store.prune(400, 30).await.unwrap();
        assert_eq!(report.deltas, 1, "应删除 40 天前的那条 delta");
        assert_eq!(count(&store, "tab_history_deltas").await, 1);

        // head revision 行必须保留,否则 sync 的 base 校验会失效
        let head = head_revision(&store, "room").await;
        let kept: i64 = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM tab_history_revisions WHERE room_code = ? AND revision = ?",
        )
        .bind("room")
        .bind(head)
        .fetch_one(&store.db)
        .await
        .unwrap();
        assert_eq!(kept, 1, "head revision 应被保留");

        // 玩家标签不被误删(保留 400 天)
        assert_eq!(count(&store, "tab_history_entries").await, 1);
    }

    /// 保留天数为 0 表示永久保留,prune 不得删除任何数据。
    #[tokio::test]
    async fn prune_honours_zero_as_forever() {
        let store = store().await;
        let old = unix_millis() - 400 * 86_400_000;
        store
            .upsert_players("room", &[player(UUID_A, "Alice")], old)
            .await
            .unwrap();
        store
            .upsert_players("room", &[player(UUID_A, "Bob")], old + 1)
            .await
            .unwrap();

        let report = store.prune(0, 0).await.unwrap();
        assert_eq!(report, PruneReport::default(), "0 表示永久保留");
        assert_eq!(count(&store, "tab_history_deltas").await, 2);
        assert_eq!(count(&store, "tab_history_entries").await, 1);
    }

    /// 房间被整体删除后,其 revisions 成了没有 heads 对应的孤儿,
    /// 也必须能被 prune 清掉(标量子查询返回 NULL 会漏删)。
    #[tokio::test]
    async fn prune_removes_orphan_revisions_without_head() {
        let store = store().await;
        let old = unix_millis() - 40 * 86_400_000;
        store
            .upsert_players("ghost", &[player(UUID_A, "Alice")], old)
            .await
            .unwrap();
        let revision = head_revision(&store, "ghost").await;
        assert!(revision > 0);

        // 模拟房间清理:只删 heads,revisions 变成孤儿
        sqlx::query("DELETE FROM tab_history_heads WHERE room_code = ?")
            .bind("ghost")
            .execute(&store.db)
            .await
            .unwrap();

        let report = store.prune(400, 30).await.unwrap();
        assert!(
            report.revisions >= 1,
            "孤儿 revision 应被清理,实际删除 {} 行",
            report.revisions
        );
        let left: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tab_history_revisions WHERE room_code = ?")
                .bind("ghost")
                .fetch_one(&store.db)
                .await
                .unwrap();
        assert_eq!(left, 0, "孤儿 revision 不得残留");
    }

    /// 清理掉客户端所需的全部 delta 后,老 revision 的基线应被判定为失效,
    /// 并能在允许回退时自动转全量。
    #[tokio::test]
    async fn sync_after_prune_returns_delta_expired_then_full() {
        let store = store().await;
        let now = unix_millis();
        // 两次写入都落在 delta 保留窗口之外,保证 prune 后增量区完全为空。
        store
            .upsert_players("room", &[player(UUID_A, "Alice")], now - 40 * 86_400_000)
            .await
            .unwrap();
        let stale_revision = head_revision(&store, "room").await;
        store
            .upsert_players("room", &[player(UUID_A, "Bob")], now - 35 * 86_400_000)
            .await
            .unwrap();

        let report = store.prune(400, 30).await.unwrap();
        assert_eq!(
            count(&store, "tab_history_deltas").await,
            0,
            "保留窗口外的 delta 应被清空"
        );
        assert!(report.deltas >= 1);

        // 不允许 full 回退时,应明确告知增量基线已失效。
        // 清理会同时删掉旧 revision 行,因此实际命中 BaseUnknown 或 DeltaExpired
        // 都属预期——两者对客户端等价:自动改走全量。
        let result = store
            .sync(
                "room",
                TabHistorySyncMode::Delta as i32,
                Some(stale_revision as u64),
                None,
                false,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                result.reset_reason,
                Some(reason)
                    if reason == TabHistoryResetReason::DeltaExpired as i32
                        || reason == TabHistoryResetReason::BaseUnknown as i32
            ),
            "清理后旧基线必须被判定为失效,实际 reset_reason={:?}",
            result.reset_reason
        );
        assert!(result.upsert.is_empty(), "增量不可用时不得返回任何 upsert");

        // 允许回退时,应转为全量并带出当前全部标签
        let fallback = store
            .sync(
                "room",
                TabHistorySyncMode::Delta as i32,
                Some(stale_revision as u64),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(fallback.mode, TabHistorySyncMode::Full as i32);
        assert_eq!(fallback.reset_reason, None);
        assert_eq!(fallback.upsert.len(), 1);
        assert_eq!(
            fallback.upsert[0].player.as_ref().unwrap().name.as_deref(),
            Some("Bob")
        );
    }
}
