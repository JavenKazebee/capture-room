//! The node's SQLite database. Every instance has the same schema
//! (`node/migrations/`), controller or not. Recording sessions copy in the
//! names and formats they used, so history survives renames and deletes.

use anyhow::{Context, Result};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
    types::Json,
    AssertSqlSafe, FromRow, Sqlite, SqlitePool, Transaction,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use tracing::info;

use crate::sources::portal::Choice;

use crate::api::types::{
    BenchmarkRunDto, BenchmarkStatus, ClipEnd, ConfiguredSourceDto, DecklinkProfile, MarkerDto,
    MediaItemDto, MonitorSettingsDto, NdiConnect, NdiSubscriptionsInput, PresetDto,
    PresetOutputInput, RecordLayoutDto, RecordingSessionDto, ReplayCodec, ReplayConfigInput,
    ScheduleDto, ScheduleRunDto, ScheduleRunStatus, SlateLength, SlateSettings, SourceRef,
    SourceTagsDto, UpdateChannel,
};

fn connect_options(db_path: &Path) -> SqliteConnectOptions {
    // By filename: `from_str` would parse the path as a URL, percent-decoding
    // it and cutting it at `?`.
    SqliteConnectOptions::new()
        .filename(db_path)
        // Preset outputs cascade-delete with their preset.
        .foreign_keys(true)
        // The service, the CLI and the app opened from the desktop all open
        // this file: readers don't block the writer, and a busy one waits.
        .journal_mode(SqliteJournalMode::Wal)
        // Under WAL this still never corrupts the file; a power cut can only
        // lose the last commits, and saves an fsync per commit.
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
}

/// Open this node's database, creating and migrating it as needed.
pub async fn init(db_path: &Path) -> Result<SqlitePool> {
    let pool = SqlitePool::connect_with(connect_options(db_path).create_if_missing(true))
        .await
        .context("open sqlite")?;

    let migrator = sqlx::migrate!("./migrations");
    refuse_changed_migrations(&pool, &migrator, db_path).await?;
    migrator.run(&pool).await.context("run migrations")?;

    info!(path = %db_path.display(), "database ready");
    Ok(pool)
}

/// Open another process's database (the installed service's, from the CLI or
/// the app opened from the desktop) as it is: its node migrates it, maybe
/// right now, and another build's migrations would leave it one that node
/// can't open.
pub async fn open_existing(db_path: &Path) -> Result<SqlitePool> {
    SqlitePool::connect_with(connect_options(db_path))
        .await
        .with_context(|| format!("open {}", db_path.display()))
}

/// sqlx refuses a database with an applied migration that has since changed
/// or gone, with "previously applied but has been modified" (or "is
/// missing"); say what it is and what to do instead. `0001_schema.sql` was
/// rewritten for 0.2, so 0.1 databases have another migration 1. The next
/// release's migration is edited until it ships, so a development build's
/// database can have another (or older, since folded) one.
async fn refuse_changed_migrations(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
    db_path: &Path,
) -> Result<()> {
    let applied: Vec<(i64, Vec<u8>)> =
        match sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            // A new database: no migrations table yet.
            Err(_) => return Ok(()),
        };
    for (version, checksum) in applied {
        let same = migrator
            .iter()
            .any(|m| m.version == version && *m.checksum == checksum);
        if same {
            continue;
        }
        let from = if version == 1 {
            "Capture Room 0.1 or a development build before 0.2"
        } else {
            "a development build"
        };
        anyhow::bail!(
            "{} is from {from}, which this version can't upgrade: move it aside or \
             delete it, and the node starts with a new database",
            db_path.display()
        );
    }
    Ok(())
}

/// Run a `DELETE ... WHERE <key> = ?` for `id`: whether it removed a row.
async fn delete_one(pool: &SqlitePool, sql: &'static str, id: &str) -> Result<bool> {
    let res = sqlx::query(sql).bind(id).execute(pool).await?;
    Ok(res.rows_affected() > 0)
}

pub async fn config_get(pool: &SqlitePool, key: &str) -> Result<Option<String>> {
    let row = sqlx::query_scalar::<_, String>("SELECT value FROM node_config WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn config_set(pool: &SqlitePool, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO node_config (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

/// Replace `key`'s value with what `update` makes of it, returning the rest
/// of `update`'s result. Other processes write `node_config` too: `BEGIN
/// IMMEDIATE` takes the write lock before the read, so none writes in between.
pub async fn config_update<T>(
    pool: &SqlitePool,
    key: &str,
    update: impl FnOnce(Option<String>) -> Result<(String, T)>,
) -> Result<T> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let old = sqlx::query_scalar::<_, String>("SELECT value FROM node_config WHERE key = ?")
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
    let (value, out) = update(old)?;
    sqlx::query(
        "INSERT INTO node_config (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(out)
}

/// Stored settings, with defaults for anything missing or unparsable.
pub async fn monitor_settings_get(pool: &SqlitePool) -> Result<MonitorSettingsDto> {
    async fn get<T: FromStr>(pool: &SqlitePool, key: &str) -> Result<Option<T>> {
        Ok(config_get(pool, key).await?.and_then(|v| v.parse().ok()))
    }
    let def = MonitorSettingsDto::default();
    // Clamped so values stored under older, looser limits are brought in range.
    Ok(MonitorSettingsDto {
        thumb_fps: get(pool, "monitor_thumb_fps")
            .await?
            .unwrap_or(def.thumb_fps),
        thumb_width: get(pool, "monitor_thumb_width")
            .await?
            .unwrap_or(def.thumb_width),
        thumb_height: get(pool, "monitor_thumb_height")
            .await?
            .unwrap_or(def.thumb_height),
        level_interval_ms: get(pool, "monitor_level_ms")
            .await?
            .unwrap_or(def.level_interval_ms),
    }
    .clamped())
}

pub async fn monitor_settings_set(pool: &SqlitePool, m: &MonitorSettingsDto) -> Result<()> {
    config_set(pool, "monitor_thumb_fps", &m.thumb_fps.to_string()).await?;
    config_set(pool, "monitor_thumb_width", &m.thumb_width.to_string()).await?;
    config_set(pool, "monitor_thumb_height", &m.thumb_height.to_string()).await?;
    config_set(pool, "monitor_level_ms", &m.level_interval_ms.to_string()).await?;
    Ok(())
}

// The `*_SELECT` column lists are spliced into queries with `format!`, which sqlx
// only accepts wrapped in `AssertSqlSafe`. That holds because they are constants:
// every value from outside still goes through `.bind()`.
const SESSION_SELECT: &str ="SELECT id, source_id, preset_id, source_name, preset_name, started_at, stopped_at,
                                     outputs, output_paths, dropped_frames, files, status, error_message,
                                     clock
                              FROM recording_sessions";

pub async fn sessions_mark_crashed(pool: &SqlitePool) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE recording_sessions
         SET status = 'error', stopped_at = ?, error_message = 'node restarted'
         WHERE status = 'active'",
    )
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn session_insert(pool: &SqlitePool, s: &RecordingSessionDto) -> Result<()> {
    sqlx::query(
        "INSERT INTO recording_sessions
         (id, source_id, preset_id, source_name, preset_name, started_at, stopped_at, outputs,
          output_paths, dropped_frames, files, status, error_message, clock)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&s.id)
    .bind(&s.source_id)
    .bind(&s.preset_id)
    .bind(&s.source_name)
    .bind(&s.preset_name)
    .bind(&s.started_at)
    .bind(&s.stopped_at)
    .bind(Json(&s.outputs))
    .bind(Json(&s.output_paths))
    .bind(Json(&s.dropped_frames))
    .bind(Json(&s.files))
    .bind(s.status)
    .bind(&s.error_message)
    .bind(s.clock.as_ref().map(Json))
    .execute(pool)
    .await?;
    Ok(())
}

/// Save how a session finished: stop time, status, error, dropped frames,
/// files and clock.
pub async fn session_update_stop(pool: &SqlitePool, s: &RecordingSessionDto) -> Result<()> {
    sqlx::query(
        "UPDATE recording_sessions
         SET stopped_at = ?, status = ?, error_message = ?, dropped_frames = ?, files = ?,
             clock = COALESCE(?, clock)
         WHERE id = ?",
    )
    .bind(&s.stopped_at)
    .bind(s.status)
    .bind(&s.error_message)
    .bind(Json(&s.dropped_frames))
    .bind(Json(&s.files))
    .bind(s.clock.as_ref().map(Json))
    .bind(&s.id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn session_update_files(
    pool: &SqlitePool,
    id: &str,
    files: &[Vec<String>],
) -> Result<()> {
    sqlx::query("UPDATE recording_sessions SET files = ? WHERE id = ?")
        .bind(Json(files))
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Sessions newest first, `limit` at a time: those that started before
/// `before` (RFC 3339, compared as text like every stored `started_at`), or
/// the newest without it.
pub async fn sessions_list(
    pool: &SqlitePool,
    before: Option<&str>,
    limit: u32,
) -> Result<Vec<RecordingSessionDto>> {
    let rows = sqlx::query_as::<_, RecordingSessionDto>(AssertSqlSafe(format!(
        "{SESSION_SELECT} WHERE (?1 IS NULL OR started_at < ?1) ORDER BY started_at DESC LIMIT ?2"
    )))
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    with_markers(pool, rows).await
}

/// Fill each session's `markers`, with one query for all of them.
async fn with_markers(
    pool: &SqlitePool,
    mut sessions: Vec<RecordingSessionDto>,
) -> Result<Vec<RecordingSessionDto>> {
    if sessions.is_empty() {
        return Ok(sessions);
    }
    let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    let rows = sqlx::query_as::<_, (String, Json<MarkerDto>)>(
        "SELECT session_id, json_object(
                    'id', id, 'press_id', press_id, 'at_us', at_us, 'timecode', timecode,
                    'fps', fps, 'note', note, 'color', color, 'created_at', created_at)
         FROM recording_markers
         WHERE session_id IN (SELECT value FROM json_each(?))
         ORDER BY at_us, created_at",
    )
    .bind(Json(&ids))
    .fetch_all(pool)
    .await?;
    for (session_id, Json(marker)) in rows {
        if let Some(s) = sessions.iter_mut().find(|s| s.id == session_id) {
            s.markers.push(marker);
        }
    }
    Ok(sessions)
}

pub async fn marker_insert(pool: &SqlitePool, session_id: &str, m: &MarkerDto) -> Result<()> {
    sqlx::query(
        "INSERT INTO recording_markers
         (id, session_id, press_id, at_us, timecode, fps, note, color, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&m.id)
    .bind(session_id)
    .bind(&m.press_id)
    .bind(m.at_us)
    .bind(&m.timecode)
    .bind(&m.fps)
    .bind(&m.note)
    .bind(m.color)
    .bind(&m.created_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Save a marker's note and colour. Whether it was there.
pub async fn marker_update(pool: &SqlitePool, session_id: &str, m: &MarkerDto) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE recording_markers SET note = ?, color = ? WHERE id = ? AND session_id = ?",
    )
    .bind(&m.note)
    .bind(m.color)
    .bind(&m.id)
    .bind(session_id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn marker_delete(pool: &SqlitePool, session_id: &str, id: &str) -> Result<bool> {
    let res = sqlx::query("DELETE FROM recording_markers WHERE id = ? AND session_id = ?")
        .bind(id)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Remove a session from history. Its files are left alone; the API deletes
/// them first when asked to.
pub async fn session_delete(pool: &SqlitePool, id: &str) -> Result<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM recording_markers WHERE session_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let res = sqlx::query("DELETE FROM recording_sessions WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(res.rows_affected() > 0)
}

pub async fn session_get(pool: &SqlitePool, id: &str) -> Result<Option<RecordingSessionDto>> {
    let row = sqlx::query_as::<_, RecordingSessionDto>(AssertSqlSafe(format!(
        "{SESSION_SELECT} WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    Ok(with_markers(pool, vec![row]).await?.pop())
}

/// The `node_config` key holding the default preset's id.
const DEFAULT_PRESET_KEY: &str = "default_preset_id";

/// `is_default` for a `presets` row, in a select or `RETURNING`.
const IS_DEFAULT: &str = "coalesce(id = (SELECT value FROM node_config \
     WHERE key = 'default_preset_id'), 0) AS is_default";

/// Every preset by name. A database whose default is missing (written by
/// hand) gets its first preset as the default rather than none.
pub async fn presets_list(pool: &SqlitePool) -> Result<Vec<PresetDto>> {
    let mut presets = sqlx::query_as::<_, PresetDto>(AssertSqlSafe(format!(
        "SELECT id, name, created_at, updated_at, slate, {IS_DEFAULT} FROM presets ORDER BY name"
    )))
    .fetch_all(pool)
    .await?;
    if !presets.iter().any(|p| p.is_default) {
        if let Some(first) = presets.first_mut() {
            first.is_default = true;
        }
    }
    /// A row of `preset_outputs`; its id and order stay in the database.
    #[derive(FromRow)]
    struct Row {
        preset_id: String,
        #[sqlx(flatten)]
        output: PresetOutputInput,
    }
    let outputs = sqlx::query_as::<_, Row>(
        "SELECT preset_id, name, codec, container, resolution, framerate,
                bitrate_kbps, chroma, path_template, preview, advanced
         FROM preset_outputs ORDER BY preset_id, sort_order",
    )
    .fetch_all(pool)
    .await?;
    for row in outputs {
        if let Some(p) = presets.iter_mut().find(|p| p.id == row.preset_id) {
            p.outputs.push(row.output);
        }
    }
    Ok(presets)
}

pub async fn preset_insert(pool: &SqlitePool, p: &PresetDto) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO presets (id, name, created_at, updated_at, slate)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&p.id)
    .bind(&p.name)
    .bind(&p.created_at)
    .bind(&p.updated_at)
    .bind(p.slate.as_ref().map(sqlx::types::Json))
    .execute(&mut *tx)
    .await?;
    preset_outputs_replace(&mut tx, &p.id, &p.outputs).await?;
    tx.commit().await?;
    Ok(())
}

/// Rename a preset and replace its output legs and slate atomically.
/// Returns the updated preset, or `None` if it doesn't exist.
pub async fn preset_update(
    pool: &SqlitePool,
    id: &str,
    name: &str,
    updated_at: &str,
    outputs: Vec<PresetOutputInput>,
    slate: Option<&SlateSettings>,
) -> Result<Option<PresetDto>> {
    let mut tx = pool.begin().await?;
    let preset = sqlx::query_as::<_, PresetDto>(AssertSqlSafe(format!(
        "UPDATE presets SET name = ?, updated_at = ?, slate = ? WHERE id = ?
         RETURNING id, name, created_at, updated_at, slate, {IS_DEFAULT}"
    )))
    .bind(name)
    .bind(updated_at)
    .bind(slate.map(sqlx::types::Json))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(mut preset) = preset else {
        return Ok(None);
    };
    preset_outputs_replace(&mut tx, id, &outputs).await?;
    tx.commit().await?;
    preset.outputs = outputs;
    Ok(Some(preset))
}

/// Whether `e` is a write refused by a unique index: for presets, a name
/// another one has.
pub fn is_unique_violation(e: &anyhow::Error) -> bool {
    e.downcast_ref::<sqlx::Error>()
        .and_then(|e| e.as_database_error())
        .is_some_and(|e| e.is_unique_violation())
}

#[derive(Debug, PartialEq, Eq)]
pub enum PresetDelete {
    Deleted,
    NotFound,
    /// The only preset left: something must always be the default.
    Last,
}

/// Delete a preset; its outputs go with it (`ON DELETE CASCADE`). Deleting
/// the default makes the first remaining preset by name the default.
pub async fn preset_delete(pool: &SqlitePool, id: &str) -> Result<PresetDelete> {
    // IMMEDIATE: two deletes at once mustn't each see the other's preset left.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM presets")
        .fetch_one(&mut *tx)
        .await?;
    let exists: bool = sqlx::query_scalar("SELECT count(*) > 0 FROM presets WHERE id = ?")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Ok(PresetDelete::NotFound);
    }
    if count <= 1 {
        return Ok(PresetDelete::Last);
    }
    sqlx::query("DELETE FROM presets WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE node_config
         SET value = (SELECT id FROM presets ORDER BY name LIMIT 1)
         WHERE key = ? AND value = ?",
    )
    .bind(DEFAULT_PRESET_KEY)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(PresetDelete::Deleted)
}

/// Make `id` the default preset; false if there's no such preset.
pub async fn preset_set_default(pool: &SqlitePool, id: &str) -> Result<bool> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let exists: bool = sqlx::query_scalar("SELECT count(*) > 0 FROM presets WHERE id = ?")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if exists {
        sqlx::query(
            "INSERT INTO node_config (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(DEFAULT_PRESET_KEY)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(exists)
}

async fn preset_outputs_replace(
    tx: &mut Transaction<'_, Sqlite>,
    preset_id: &str,
    outputs: &[PresetOutputInput],
) -> Result<()> {
    sqlx::query("DELETE FROM preset_outputs WHERE preset_id = ?")
        .bind(preset_id)
        .execute(&mut **tx)
        .await?;
    for (o, sort_order) in outputs.iter().zip(0u32..) {
        sqlx::query(
            "INSERT INTO preset_outputs
             (id, preset_id, name, codec, container, resolution, framerate,
              bitrate_kbps, chroma, path_template, preview, advanced, sort_order)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(preset_id)
        .bind(&o.name)
        .bind(o.codec)
        .bind(o.container)
        .bind(&o.resolution)
        .bind(&o.framerate)
        .bind(o.bitrate_kbps)
        .bind(o.chroma)
        .bind(&o.path_template)
        .bind(o.preview)
        .bind(Json(&o.advanced))
        .bind(sort_order)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[derive(Debug, Clone, FromRow)]
pub struct NodeRow {
    pub id: String,
    pub name: String,
    pub url: String,
    pub fingerprint: Option<String>,
    pub added_at: String,
}

pub async fn nodes_list(pool: &SqlitePool) -> Result<Vec<NodeRow>> {
    let rows =
        sqlx::query_as::<_, NodeRow>("SELECT id, name, url, fingerprint, added_at FROM nodes")
            .fetch_all(pool)
            .await?;
    Ok(rows)
}

pub async fn node_upsert(pool: &SqlitePool, row: &NodeRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO nodes (id, name, url, fingerprint, added_at) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
             name = excluded.name, url = excluded.url, fingerprint = excluded.fingerprint",
    )
    .bind(&row.id)
    .bind(&row.name)
    .bind(&row.url)
    .bind(&row.fingerprint)
    .bind(&row.added_at)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn node_delete(pool: &SqlitePool, id: &str) -> Result<()> {
    delete_one(pool, "DELETE FROM nodes WHERE id = ?", id).await?;
    Ok(())
}

const CONFIGURED_SOURCE_SELECT: &str =
    "SELECT id, name, config, created_at FROM configured_sources";

pub async fn configured_sources_list(pool: &SqlitePool) -> Result<Vec<ConfiguredSourceDto>> {
    let rows = sqlx::query_as::<_, ConfiguredSourceDto>(AssertSqlSafe(format!(
        "{CONFIGURED_SOURCE_SELECT} ORDER BY created_at"
    )))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn configured_source_get(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<ConfiguredSourceDto>> {
    let row = sqlx::query_as::<_, ConfiguredSourceDto>(AssertSqlSafe(format!(
        "{CONFIGURED_SOURCE_SELECT} WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn configured_source_insert(pool: &SqlitePool, row: &ConfiguredSourceDto) -> Result<()> {
    sqlx::query(
        "INSERT INTO configured_sources (id, name, config, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&row.id)
    .bind(&row.name)
    .bind(Json(&row.config))
    .bind(&row.created_at)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn configured_source_update(
    pool: &SqlitePool,
    row: &ConfiguredSourceDto,
) -> Result<bool> {
    let res = sqlx::query("UPDATE configured_sources SET name = ?, config = ? WHERE id = ?")
        .bind(&row.name)
        .bind(Json(&row.config))
        .bind(&row.id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Delete a source with its playlist and replay buffer, atomically: false
/// (and nothing deleted) if there's no such source.
pub async fn configured_source_delete(pool: &SqlitePool, id: &str) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let res = sqlx::query("DELETE FROM configured_sources WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }
    for sql in [
        "DELETE FROM playlist_items WHERE channel_id = ?",
        "DELETE FROM playlists WHERE channel_id = ?",
        "DELETE FROM replay_buffers WHERE source_id = ?",
    ] {
        sqlx::query(sql).bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(true)
}

const MEDIA_SELECT: &str = "SELECT id, path, name, info, origin, session_id, added_at FROM media";

pub async fn media_list(pool: &SqlitePool) -> Result<Vec<MediaItemDto>> {
    let rows =
        sqlx::query_as::<_, MediaItemDto>(AssertSqlSafe(format!("{MEDIA_SELECT} ORDER BY name")))
            .fetch_all(pool)
            .await?;
    Ok(rows)
}

pub async fn media_get(pool: &SqlitePool, id: &str) -> Result<Option<MediaItemDto>> {
    Ok(
        sqlx::query_as::<_, MediaItemDto>(AssertSqlSafe(format!("{MEDIA_SELECT} WHERE id = ?")))
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Add `item`; false if its path is already in the library.
pub async fn media_insert(pool: &SqlitePool, item: &MediaItemDto) -> Result<bool> {
    let res = sqlx::query(
        "INSERT INTO media (id, path, name, info, origin, session_id, added_at)
         VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT(path) DO NOTHING",
    )
    .bind(&item.id)
    .bind(&item.path)
    .bind(&item.name)
    .bind(Json(&item.info))
    .bind(item.origin)
    .bind(&item.session_id)
    .bind(&item.added_at)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn media_delete(pool: &SqlitePool, id: &str) -> Result<bool> {
    delete_one(pool, "DELETE FROM media WHERE id = ?", id).await
}

const NDI_CONNECT: &str = "ndi_connect";

pub async fn ndi_subscriptions_get(pool: &SqlitePool) -> Result<NdiSubscriptionsInput> {
    let connect = match config_get(pool, NDI_CONNECT).await?.as_deref() {
        Some("chosen") => NdiConnect::Chosen,
        _ => NdiConnect::All,
    };
    let chosen =
        sqlx::query_scalar::<_, String>("SELECT ndi_name FROM ndi_subscriptions ORDER BY ndi_name")
            .fetch_all(pool)
            .await?;
    Ok(NdiSubscriptionsInput { connect, chosen })
}

pub async fn ndi_subscriptions_set(pool: &SqlitePool, subs: &NdiSubscriptionsInput) -> Result<()> {
    let connect = match subs.connect {
        NdiConnect::All => "all",
        NdiConnect::Chosen => "chosen",
    };
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO node_config (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(NDI_CONNECT)
    .bind(connect)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM ndi_subscriptions")
        .execute(&mut *tx)
        .await?;
    for name in &subs.chosen {
        sqlx::query("INSERT OR IGNORE INTO ndi_subscriptions (ndi_name) VALUES (?)")
            .bind(name)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

const DECKLINK_PROFILES: &str = "decklink_profiles";
const UPDATE_CHANNEL: &str = "update_channel";
const SCREENCASTS: &str = "screencasts";
const HIDDEN_THUMBNAILS: &str = "hidden_thumbnails";

/// Each Decklink card's profile, by card key (cards left at the default
/// aren't stored).
pub async fn decklink_profiles_get(pool: &SqlitePool) -> Result<HashMap<String, DecklinkProfile>> {
    Ok(config_get(pool, DECKLINK_PROFILES)
        .await?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

pub async fn decklink_profiles_set(
    pool: &SqlitePool,
    profiles: &HashMap<String, DecklinkProfile>,
) -> Result<()> {
    config_set(pool, DECKLINK_PROFILES, &serde_json::to_string(profiles)?).await
}

/// The screen chosen for each portal screen source, by source id.
pub async fn screencasts_get(pool: &SqlitePool) -> Result<HashMap<String, Choice>> {
    Ok(config_get(pool, SCREENCASTS)
        .await?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

pub async fn screencasts_set(pool: &SqlitePool, choices: &HashMap<String, Choice>) -> Result<()> {
    config_set(pool, SCREENCASTS, &serde_json::to_string(choices)?).await
}

/// Sources whose thumbnails are hidden, by id.
pub async fn hidden_thumbnails_get(pool: &SqlitePool) -> Result<HashSet<String>> {
    Ok(config_get(pool, HIDDEN_THUMBNAILS)
        .await?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

pub async fn hidden_thumbnails_set(pool: &SqlitePool, ids: &HashSet<String>) -> Result<()> {
    config_set(pool, HIDDEN_THUMBNAILS, &serde_json::to_string(ids)?).await
}

pub async fn update_channel_get(pool: &SqlitePool) -> Result<UpdateChannel> {
    Ok(config_get(pool, UPDATE_CHANNEL)
        .await?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

pub async fn update_channel_set(pool: &SqlitePool, channel: UpdateChannel) -> Result<()> {
    config_set(pool, UPDATE_CHANNEL, &serde_json::to_string(&channel)?).await
}

/// Each source with a replay buffer, and its config.
pub async fn replay_buffers_list(pool: &SqlitePool) -> Result<Vec<(String, ReplayConfigInput)>> {
    let rows = sqlx::query_as::<_, (String, ReplayCodec, i64)>(
        "SELECT source_id, codec, minutes FROM replay_buffers",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, codec, minutes)| {
            let minutes = minutes.clamp(1, u32::MAX as i64) as u32;
            (id, ReplayConfigInput { codec, minutes })
        })
        .collect())
}

pub async fn replay_buffer_set(
    pool: &SqlitePool,
    source_id: &str,
    config: &ReplayConfigInput,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO replay_buffers (source_id, codec, minutes) VALUES (?, ?, ?)
         ON CONFLICT(source_id) DO UPDATE SET codec = excluded.codec, minutes = excluded.minutes",
    )
    .bind(source_id)
    .bind(config.codec)
    .bind(config.minutes as i64)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn replay_buffer_delete(pool: &SqlitePool, source_id: &str) -> Result<bool> {
    delete_one(
        pool,
        "DELETE FROM replay_buffers WHERE source_id = ?",
        source_id,
    )
    .await
}

/// A saved replay clip as stored. Positions (µs) count from its first
/// file's start, which was at `base_us` on the node clock.
#[derive(Debug, Clone, FromRow)]
pub struct ReplayClipRow {
    pub id: String,
    pub source_id: String,
    pub source_name: String,
    pub name: String,
    pub codec: ReplayCodec,
    pub files: Json<Vec<String>>,
    pub base_us: i64,
    pub from_us: i64,
    pub to_us: i64,
    pub utc_offset_us: Option<i64>,
    pub bytes: i64,
    pub created_at: String,
    /// The group it was saved in, with the other angles' clips.
    pub group_id: Option<String>,
    /// Read only: the group's name.
    pub group_name: Option<String>,
}

const REPLAY_CLIP_SELECT: &str = "SELECT c.id, c.source_id, c.source_name, c.name, c.codec,
    c.files, c.base_us, c.from_us, c.to_us, c.utc_offset_us, c.bytes, c.created_at,
    c.group_id, g.name AS group_name
    FROM replay_clips c LEFT JOIN replay_clip_groups g ON g.id = c.group_id";

/// Newest first; a group's clips in the order they were saved.
pub async fn replay_clips_list(pool: &SqlitePool) -> Result<Vec<ReplayClipRow>> {
    Ok(sqlx::query_as::<_, ReplayClipRow>(AssertSqlSafe(format!(
        "{REPLAY_CLIP_SELECT} ORDER BY COALESCE(g.created_at, c.created_at) DESC, c.rowid"
    )))
    .fetch_all(pool)
    .await?)
}

pub async fn replay_clip_get(pool: &SqlitePool, id: &str) -> Result<Option<ReplayClipRow>> {
    Ok(sqlx::query_as::<_, ReplayClipRow>(AssertSqlSafe(format!(
        "{REPLAY_CLIP_SELECT} WHERE c.id = ?"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// A group's clips, in the order they were saved.
pub async fn replay_clip_group_clips(
    pool: &SqlitePool,
    group_id: &str,
) -> Result<Vec<ReplayClipRow>> {
    Ok(sqlx::query_as::<_, ReplayClipRow>(AssertSqlSafe(format!(
        "{REPLAY_CLIP_SELECT} WHERE c.group_id = ? ORDER BY c.rowid"
    )))
    .bind(group_id)
    .fetch_all(pool)
    .await?)
}

pub async fn replay_clip_insert(pool: &SqlitePool, clip: &ReplayClipRow) -> Result<()> {
    insert_clip(pool, clip).await
}

/// A group and its clips, all or none.
pub async fn replay_clip_group_insert(
    pool: &SqlitePool,
    id: &str,
    name: &str,
    created_at: &str,
    clips: &[ReplayClipRow],
) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO replay_clip_groups (id, name, created_at) VALUES (?, ?, ?)")
        .bind(id)
        .bind(name)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
    for clip in clips {
        insert_clip(&mut *tx, clip).await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn replay_clip_group_rename(pool: &SqlitePool, id: &str, name: &str) -> Result<bool> {
    let res = sqlx::query("UPDATE replay_clip_groups SET name = ? WHERE id = ?")
        .bind(name)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Delete a group and its clips' rows; their files are the caller's.
pub async fn replay_clip_group_delete(pool: &SqlitePool, id: &str) -> Result<bool> {
    delete_one(pool, "DELETE FROM replay_clip_groups WHERE id = ?", id).await
}

async fn insert_clip<'e>(
    db: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    clip: &ReplayClipRow,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO replay_clips (id, source_id, source_name, name, codec, files, base_us,
         from_us, to_us, utc_offset_us, bytes, created_at, group_id)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&clip.id)
    .bind(&clip.source_id)
    .bind(&clip.source_name)
    .bind(&clip.name)
    .bind(clip.codec)
    .bind(&clip.files)
    .bind(clip.base_us)
    .bind(clip.from_us)
    .bind(clip.to_us)
    .bind(clip.utc_offset_us)
    .bind(clip.bytes)
    .bind(&clip.created_at)
    .bind(&clip.group_id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn replay_clip_rename(pool: &SqlitePool, id: &str, name: &str) -> Result<bool> {
    let res = sqlx::query("UPDATE replay_clips SET name = ? WHERE id = ?")
        .bind(name)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Delete a clip, and its group if it was the group's last.
pub async fn replay_clip_delete(pool: &SqlitePool, id: &str) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let group: Option<Option<String>> =
        sqlx::query_scalar("DELETE FROM replay_clips WHERE id = ? RETURNING group_id")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(group) = group else {
        return Ok(false);
    };
    if let Some(group) = group {
        sqlx::query(
            "DELETE FROM replay_clip_groups WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM replay_clips WHERE group_id = ?1)",
        )
        .bind(group)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// A playlist item with its media entry.
#[derive(Debug, Clone, FromRow)]
pub struct PlaylistRow {
    pub id: String,
    pub media_id: String,
    pub in_ms: i64,
    pub out_ms: Option<i64>,
    pub end_action: ClipEnd,
    pub name: String,
    pub path: String,
    pub slate: Option<SlateLength>,
    /// For its slate: the recording it's from, or when it was added.
    pub source_name: Option<String>,
    pub started_at: String,
}

/// A channel's items in order, and whether the playlist loops.
pub async fn playlist_get(pool: &SqlitePool, channel_id: &str) -> Result<(Vec<PlaylistRow>, bool)> {
    let rows = sqlx::query_as::<_, PlaylistRow>(
        "SELECT i.id, i.media_id, i.in_ms, i.out_ms, i.end_action, m.name, m.path, i.slate,
                s.source_name, coalesce(s.started_at, m.added_at) AS started_at
         FROM playlist_items i JOIN media m ON m.id = i.media_id
         LEFT JOIN recording_sessions s ON s.id = m.session_id
         WHERE i.channel_id = ? ORDER BY i.position",
    )
    .bind(channel_id)
    .fetch_all(pool)
    .await?;
    let looped =
        sqlx::query_scalar::<_, bool>("SELECT loop_playlist FROM playlists WHERE channel_id = ?")
            .bind(channel_id)
            .fetch_optional(pool)
            .await?
            .unwrap_or(false);
    Ok((rows, looped))
}

/// A playlist item to store, in [`playlist_set`].
pub struct PlaylistItemRow {
    pub id: String,
    pub media_id: String,
    pub in_ms: u64,
    pub out_ms: Option<u64>,
    pub end: ClipEnd,
    pub slate: Option<SlateLength>,
}

/// Replace a channel's playlist.
pub async fn playlist_set(
    pool: &SqlitePool,
    channel_id: &str,
    items: &[PlaylistItemRow],
    loop_playlist: bool,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM playlist_items WHERE channel_id = ?")
        .bind(channel_id)
        .execute(&mut *tx)
        .await?;
    for (position, item) in items.iter().enumerate() {
        sqlx::query(
            "INSERT INTO playlist_items
             (id, channel_id, position, media_id, in_ms, out_ms, end_action, slate)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&item.id)
        .bind(channel_id)
        .bind(position as i64)
        .bind(&item.media_id)
        .bind(item.in_ms as i64)
        .bind(item.out_ms.map(|v| v as i64))
        .bind(item.end)
        .bind(item.slate)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO playlists (channel_id, loop_playlist) VALUES (?, ?)
         ON CONFLICT(channel_id) DO UPDATE SET loop_playlist = excluded.loop_playlist",
    )
    .bind(channel_id)
    .bind(loop_playlist)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Channels whose playlists use `media_id`.
pub async fn playlists_using(pool: &SqlitePool, media_id: &str) -> Result<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT channel_id FROM playlist_items WHERE media_id = ?",
    )
    .bind(media_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn benchmark_save(pool: &SqlitePool, run: &BenchmarkRunDto) -> Result<()> {
    sqlx::query(
        "INSERT INTO benchmark_results (id, started_at, status, run) VALUES (?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET status = excluded.status, run = excluded.run",
    )
    .bind(&run.id)
    .bind(&run.started_at)
    .bind(run.status)
    .bind(Json(run))
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn benchmarks_list(pool: &SqlitePool) -> Result<Vec<BenchmarkRunDto>> {
    let rows = sqlx::query_scalar::<_, Json<BenchmarkRunDto>>(
        "SELECT run FROM benchmark_results ORDER BY started_at DESC LIMIT 200",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

pub async fn benchmark_get(pool: &SqlitePool, id: &str) -> Result<Option<BenchmarkRunDto>> {
    let row = sqlx::query_scalar::<_, Json<BenchmarkRunDto>>(
        "SELECT run FROM benchmark_results WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| r.0))
}

pub async fn benchmark_delete(pool: &SqlitePool, id: &str) -> Result<bool> {
    delete_one(pool, "DELETE FROM benchmark_results WHERE id = ?", id).await
}

/// Runs still marked running: on startup, ones a crash or restart cut short.
pub async fn benchmarks_running(pool: &SqlitePool) -> Result<Vec<BenchmarkRunDto>> {
    let rows = sqlx::query_scalar::<_, Json<BenchmarkRunDto>>(
        "SELECT run FROM benchmark_results WHERE status = ?",
    )
    .bind(BenchmarkStatus::Running)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

const SCHEDULE_SELECT: &str = "SELECT id, name, enabled, kind, date, weekdays, month_day, \
     month_week, start_time, duration_s, actions, created_at, updated_at FROM schedules";

pub async fn record_layout(pool: &SqlitePool) -> Result<RecordLayoutDto> {
    let order = sqlx::query_as::<_, SourceRef>(
        "SELECT node_id, source_id FROM source_order ORDER BY position",
    )
    .fetch_all(pool)
    .await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT node_id, source_id, tag FROM source_tags ORDER BY node_id, source_id, tag",
    )
    .fetch_all(pool)
    .await?;
    let mut tags: Vec<SourceTagsDto> = Vec::new();
    for (node_id, source_id, tag) in rows {
        match tags.last_mut() {
            Some(t) if t.node_id == node_id && t.source_id == source_id => t.tags.push(tag),
            _ => tags.push(SourceTagsDto {
                node_id,
                source_id,
                tags: vec![tag],
            }),
        }
    }
    Ok(RecordLayoutDto { order, tags })
}

/// Replace the whole order. A source listed twice keeps its first place.
pub async fn record_order_set(pool: &SqlitePool, order: &[SourceRef]) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM source_order")
        .execute(&mut *tx)
        .await?;
    for (position, s) in order.iter().enumerate() {
        sqlx::query(
            "INSERT OR IGNORE INTO source_order (node_id, source_id, position) VALUES (?, ?, ?)",
        )
        .bind(&s.node_id)
        .bind(&s.source_id)
        .bind(position as i64)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Add then remove tags on each of `sources`. Tags compare ignoring case, and
/// an added tag takes the spelling of one already in use.
pub async fn source_tags_change(
    pool: &SqlitePool,
    sources: &[SourceRef],
    add: &[String],
    remove: &[String],
) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for tag in add {
        let spelled: Option<String> =
            sqlx::query_scalar("SELECT tag FROM source_tags WHERE tag = ? LIMIT 1")
                .bind(tag)
                .fetch_optional(&mut *tx)
                .await?;
        let tag = spelled.as_deref().unwrap_or(tag);
        for s in sources {
            sqlx::query(
                "INSERT OR IGNORE INTO source_tags (node_id, source_id, tag) VALUES (?, ?, ?)",
            )
            .bind(&s.node_id)
            .bind(&s.source_id)
            .bind(tag)
            .execute(&mut *tx)
            .await?;
        }
    }
    for tag in remove {
        for s in sources {
            sqlx::query("DELETE FROM source_tags WHERE node_id = ? AND source_id = ? AND tag = ?")
                .bind(&s.node_id)
                .bind(&s.source_id)
                .bind(tag)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn schedules_list(pool: &SqlitePool) -> Result<Vec<ScheduleDto>> {
    Ok(
        sqlx::query_as::<_, ScheduleDto>(AssertSqlSafe(format!("{SCHEDULE_SELECT} ORDER BY name")))
            .fetch_all(pool)
            .await?,
    )
}

pub async fn schedule_get(pool: &SqlitePool, id: &str) -> Result<Option<ScheduleDto>> {
    Ok(
        sqlx::query_as::<_, ScheduleDto>(AssertSqlSafe(format!("{SCHEDULE_SELECT} WHERE id = ?")))
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Insert or replace a schedule (its runs stay).
pub async fn schedule_save(pool: &SqlitePool, s: &ScheduleDto) -> Result<()> {
    sqlx::query(
        "INSERT INTO schedules (id, name, enabled, kind, date, weekdays, month_day, month_week,
                                start_time, duration_s, actions, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO UPDATE SET
             name = excluded.name, enabled = excluded.enabled, kind = excluded.kind,
             date = excluded.date, weekdays = excluded.weekdays,
             month_day = excluded.month_day, month_week = excluded.month_week,
             start_time = excluded.start_time, duration_s = excluded.duration_s,
             actions = excluded.actions, updated_at = excluded.updated_at",
    )
    .bind(&s.id)
    .bind(&s.name)
    .bind(s.enabled)
    .bind(s.kind)
    .bind(&s.date)
    .bind(s.weekdays)
    .bind(s.month_day)
    .bind(s.month_week)
    .bind(&s.start_time)
    .bind(s.duration_s)
    .bind(Json(&s.actions))
    .bind(&s.created_at)
    .bind(&s.updated_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Delete a schedule; its runs go with it (`ON DELETE CASCADE`).
pub async fn schedule_delete(pool: &SqlitePool, id: &str) -> Result<bool> {
    delete_one(pool, "DELETE FROM schedules WHERE id = ?", id).await
}

const RUN_SELECT: &str = "SELECT id, schedule_id, planned_start, planned_end, started_at, \
     stopped_at, status, targets FROM schedule_runs";

/// Runs kept per schedule. The scheduler only ever looks up a schedule's
/// latest occurrence, so dropping older rows can't let one run twice.
pub const SCHEDULE_RUNS_KEPT: u32 = 200;

/// Record a run that came due, dropping the schedule's runs beyond the newest
/// [`SCHEDULE_RUNS_KEPT`] (never a running one). `false` if that occurrence
/// already has one.
pub async fn schedule_run_insert(pool: &SqlitePool, r: &ScheduleRunDto) -> Result<bool> {
    let res = sqlx::query(
        "INSERT OR IGNORE INTO schedule_runs (id, schedule_id, planned_start, planned_end,
                                              started_at, stopped_at, status, targets)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&r.id)
    .bind(&r.schedule_id)
    .bind(&r.planned_start)
    .bind(&r.planned_end)
    .bind(&r.started_at)
    .bind(&r.stopped_at)
    .bind(r.status)
    .bind(Json(&r.targets))
    .execute(pool)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query(
        "DELETE FROM schedule_runs WHERE schedule_id = ?1 AND status != ?2 AND id NOT IN
           (SELECT id FROM schedule_runs WHERE schedule_id = ?1
            ORDER BY planned_start DESC LIMIT ?3)",
    )
    .bind(&r.schedule_id)
    .bind(ScheduleRunStatus::Running)
    .bind(SCHEDULE_RUNS_KEPT)
    .execute(pool)
    .await?;
    Ok(true)
}

pub async fn schedule_run_update(pool: &SqlitePool, r: &ScheduleRunDto) -> Result<()> {
    sqlx::query(
        "UPDATE schedule_runs SET started_at = ?, stopped_at = ?, status = ?, targets = ?
         WHERE id = ?",
    )
    .bind(&r.started_at)
    .bind(&r.stopped_at)
    .bind(r.status)
    .bind(Json(&r.targets))
    .bind(&r.id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether an occurrence already came due.
pub async fn schedule_run_exists(
    pool: &SqlitePool,
    schedule_id: &str,
    planned_start: &str,
) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM schedule_runs WHERE schedule_id = ? AND planned_start = ?",
    )
    .bind(schedule_id)
    .bind(planned_start)
    .fetch_one(pool)
    .await?
        > 0)
}

pub async fn schedule_runs_running(pool: &SqlitePool) -> Result<Vec<ScheduleRunDto>> {
    Ok(
        sqlx::query_as::<_, ScheduleRunDto>(AssertSqlSafe(format!(
            "{RUN_SELECT} WHERE status = ?"
        )))
        .bind(ScheduleRunStatus::Running)
        .fetch_all(pool)
        .await?,
    )
}

/// A schedule's runs, newest first.
pub async fn schedule_runs(
    pool: &SqlitePool,
    schedule_id: &str,
    limit: u32,
) -> Result<Vec<ScheduleRunDto>> {
    Ok(sqlx::query_as::<_, ScheduleRunDto>(AssertSqlSafe(format!(
        "{RUN_SELECT} WHERE schedule_id = ? ORDER BY planned_start DESC LIMIT ?"
    )))
    .bind(schedule_id)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{AudioTestSignal, SourceConfig, VideoTestPattern};

    async fn count(pool: &SqlitePool, table: &str, column: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE {column} = 'c'"
        )))
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn refuses_a_database_from_before_the_baseline() {
        let path = std::env::temp_dir().join(format!("capture-room-old-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = init(&path).await.unwrap();
        pool.close().await;
        // Opening it again is fine.
        let pool = init(&path).await.unwrap();

        // 0.1's 0001_schema.sql had another checksum.
        sqlx::query("UPDATE _sqlx_migrations SET checksum = x'00' WHERE version = 1")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let err = init(&path).await.unwrap_err().to_string();
        assert!(err.contains("Capture Room 0.1"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    /// The next release's migration is edited until it ships, and older ones
    /// were folded into it: a development build's database has a migration
    /// this build doesn't.
    #[tokio::test]
    async fn refuses_a_development_database() {
        let path = std::env::temp_dir().join(format!("capture-room-dev-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = init(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (99, 'folded', TRUE, x'00', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        let err = init(&path).await.unwrap_err().to_string();
        assert!(err.contains("a development build"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn open_existing_neither_creates_nor_migrates() {
        let path =
            std::env::temp_dir().join(format!("capture-room-other-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(open_existing(&path).await.is_err());
        assert!(!path.exists());

        let pool = init(&path).await.unwrap();
        // As if it were from a build with none of this one's migrations.
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let pool = open_existing(&path).await.unwrap();
        let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(applied, 0);
        pool.close().await;
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn config_updates_from_two_pools_all_land() {
        let path =
            std::env::temp_dir().join(format!("capture-room-update-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let a = init(&path).await.unwrap();
        let b = open_existing(&path).await.unwrap();
        let add = |pool: SqlitePool| async move {
            config_update(&pool, "n", |v| {
                let n: u32 = v.and_then(|v| v.parse().ok()).unwrap_or(0);
                Ok(((n + 1).to_string(), ()))
            })
            .await
            .unwrap()
        };
        let adds = (0..20).map(|i| add(if i % 2 == 0 { a.clone() } else { b.clone() }));
        futures_util::future::join_all(adds).await;
        assert_eq!(config_get(&a, "n").await.unwrap().as_deref(), Some("20"));
        a.close().await;
        b.close().await;
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn opens_the_path_as_given_in_wal_mode() {
        let dir = std::env::temp_dir().join(format!("capture-room-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A URL parser would decode `%41` and cut at `#` or `?`; Windows
        // forbids `?` in file names.
        let name = if cfg!(windows) {
            "a%41b#c.db"
        } else {
            "a%41b#c?mode=ro.db"
        };
        let pool = init(&dir.join(name)).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        pool.close().await;
        // SQLite removes `-wal` and `-shm` only if the last connection to
        // close sees no other open, and the pool closes its connections
        // concurrently.
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|f| !f.ends_with("-wal") && !f.ends_with("-shm"))
            .collect();
        assert_eq!(files, [name]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_new_database_starts_with_one_test_source() {
        let path =
            std::env::temp_dir().join(format!("capture-room-fresh-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = init(&path).await.unwrap();
        let sources = configured_sources_list(&pool).await.unwrap();
        assert_eq!(sources.len(), 1);
        let s = &sources[0];
        assert_eq!((s.id.as_str(), s.name.as_str()), ("test-1", "Test Source"));
        let SourceConfig::Test(t) = &s.config else {
            panic!("not a test source: {:?}", s.config);
        };
        assert_eq!(
            (t.pattern, t.width, t.height, t.fps_num, t.fps_den, t.channels),
            (VideoTestPattern::Smpte, 1920, 1080, 30, 1, 2)
        );
        assert_eq!(t.audio_signal, AudioTestSignal::PinkNoise);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn source_delete_takes_its_playlist_and_buffer() {
        let path = std::env::temp_dir().join(format!("capture-room-db-{}.db", std::process::id()));
        let pool = init(&path).await.unwrap();
        for sql in [
            "INSERT INTO configured_sources (id, name, config, created_at) VALUES ('c', 'c', '{}', '')",
            "INSERT INTO playlists (channel_id, loop_playlist) VALUES ('c', 0)",
            "INSERT INTO replay_buffers (source_id, codec, minutes) VALUES ('c', 'mjpeg', 5)",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        assert!(configured_source_delete(&pool, "c").await.unwrap());
        assert!(!configured_source_delete(&pool, "c").await.unwrap());
        for (table, column) in [
            ("configured_sources", "id"),
            ("playlists", "channel_id"),
            ("replay_buffers", "source_id"),
        ] {
            assert_eq!(count(&pool, table, column).await, 0, "{table} left behind");
        }
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn preset_outputs_keep_their_order() {
        let path =
            std::env::temp_dir().join(format!("capture-room-presets-{}.db", std::process::id()));
        let pool = init(&path).await.unwrap();
        let leg = |name: &str| -> PresetOutputInput {
            serde_json::from_value(serde_json::json!({
                "name": name, "codec": "h264", "container": "mov", "resolution": null,
                "framerate": null, "bitrate_kbps": null, "chroma": "420",
                "path_template": "~/x.{ext}",
            }))
            .unwrap()
        };
        let names = |p: &PresetDto| p.outputs.iter().map(|o| o.name.clone()).collect::<Vec<_>>();
        let preset = PresetDto {
            id: "p".into(),
            name: "P".into(),
            outputs: vec![leg("b"), leg("a")],
            created_at: String::new(),
            updated_at: String::new(),
            is_default: false,
            slate: Some(SlateSettings {
                length: SlateLength::Seconds5,
                title: "{source_name} take {take}".into(),
                background: "#000000".into(),
                text: "#ffcc00".into(),
            }),
        };
        let get = |list: Vec<PresetDto>| list.into_iter().find(|p| p.id == "p").unwrap();
        preset_insert(&pool, &preset).await.unwrap();
        let stored = get(presets_list(&pool).await.unwrap());
        assert_eq!(names(&stored), ["b", "a"]);
        assert_eq!(stored.slate, preset.slate);
        let updated = preset_update(
            &pool,
            "p",
            "P",
            "",
            vec![leg("c"), leg("b"), leg("a")],
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(names(&updated), ["c", "b", "a"]);
        assert_eq!(updated.slate, None);
        let stored = get(presets_list(&pool).await.unwrap());
        assert_eq!(names(&stored), ["c", "b", "a"]);
        assert_eq!(stored.slate, None);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    fn preset(id: &str, name: &str) -> PresetDto {
        PresetDto {
            id: id.into(),
            name: name.into(),
            outputs: vec![],
            created_at: String::new(),
            updated_at: String::new(),
            is_default: false,
            slate: None,
        }
    }

    async fn fresh(name: &str) -> (SqlitePool, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("capture-room-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (init(&path).await.unwrap(), path)
    }

    fn default_of(list: &[PresetDto]) -> Vec<&str> {
        list.iter()
            .filter(|p| p.is_default)
            .map(|p| p.id.as_str())
            .collect()
    }

    #[tokio::test]
    async fn a_new_database_has_the_default_preset() {
        let (pool, path) = fresh("seed").await;
        let list = presets_list(&pool).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "H.264");
        assert_eq!(default_of(&list), ["default"]);
        assert_eq!(
            list[0].outputs[0].path_template,
            "~/capture-room/{date}/{source_name}_{datetime}.{ext}"
        );
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn preset_names_are_unique_ignoring_case() {
        let (pool, path) = fresh("unique").await;
        preset_insert(&pool, &preset("a", "Cam")).await.unwrap();
        let err = preset_insert(&pool, &preset("b", "cAM")).await.unwrap_err();
        assert!(is_unique_violation(&err), "{err:#}");
        let err = preset_update(&pool, "default", "CAM", "", vec![], None)
            .await
            .unwrap_err();
        assert!(is_unique_violation(&err), "{err:#}");
        // Its own name, in another case, is fine.
        preset_update(&pool, "a", "CAM", "", vec![], None)
            .await
            .unwrap();
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn the_last_preset_cant_be_deleted() {
        let (pool, path) = fresh("last").await;
        assert_eq!(
            preset_delete(&pool, "nope").await.unwrap(),
            PresetDelete::NotFound
        );
        assert_eq!(
            preset_delete(&pool, "default").await.unwrap(),
            PresetDelete::Last
        );
        preset_insert(&pool, &preset("a", "A")).await.unwrap();
        assert_eq!(
            preset_delete(&pool, "default").await.unwrap(),
            PresetDelete::Deleted
        );
        assert_eq!(preset_delete(&pool, "a").await.unwrap(), PresetDelete::Last);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn deleting_the_default_moves_it_to_the_first_by_name() {
        let (pool, path) = fresh("default").await;
        preset_insert(&pool, &preset("z", "Zed")).await.unwrap();
        preset_insert(&pool, &preset("b", "Bee")).await.unwrap();
        assert!(preset_set_default(&pool, "z").await.unwrap());
        assert!(!preset_set_default(&pool, "nope").await.unwrap());
        assert_eq!(default_of(&presets_list(&pool).await.unwrap()), ["z"]);
        // Deleting another leaves the default alone.
        preset_delete(&pool, "default").await.unwrap();
        assert_eq!(default_of(&presets_list(&pool).await.unwrap()), ["z"]);
        preset_delete(&pool, "z").await.unwrap();
        assert_eq!(default_of(&presets_list(&pool).await.unwrap()), ["b"]);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn migrating_renames_duplicate_preset_names() {
        let path =
            std::env::temp_dir().join(format!("capture-room-dupes-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // A 0.2 database, where names could repeat.
        let pool = SqlitePool::connect_with(connect_options(&path).create_if_missing(true))
            .await
            .unwrap();
        let mut old = sqlx::migrate!("./migrations");
        old.migrations = old.iter().filter(|m| m.version <= 1).cloned().collect();
        old.run(&pool).await.unwrap();
        for (id, name, at) in [
            ("a", "Cam", "2026-01-01"),
            ("b", "cam", "2026-01-02"),
            ("c", "CAM", "2026-01-03"),
            ("d", "cam (2)", "2026-01-04"),
            ("e", "h.264", "2026-01-05"),
        ] {
            sqlx::query(
                "INSERT INTO presets (id, name, created_at, updated_at) VALUES (?, ?, ?, ?)",
            )
            .bind(id)
            .bind(name)
            .bind(at)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;

        let pool = init(&path).await.unwrap();
        let mut names: Vec<_> = presets_list(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.id, p.name))
            .collect();
        names.sort();
        let want = [
            ("a", "Cam"),
            ("b", "cam (b)"),
            ("c", "CAM (3)"),
            ("d", "cam (2)"),
            ("default", "H.264 (2)"),
            ("e", "h.264"),
        ];
        assert_eq!(names, want.map(|(a, b)| (a.to_string(), b.to_string())));
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn ndi_subscriptions_round_trip() {
        let path = std::env::temp_dir().join(format!("capture-room-ndi-{}.db", std::process::id()));
        let pool = init(&path).await.unwrap();
        assert_eq!(
            ndi_subscriptions_get(&pool).await.unwrap(),
            NdiSubscriptionsInput::default()
        );
        let subs = |connect, chosen: &[&str]| NdiSubscriptionsInput {
            connect,
            chosen: chosen.iter().map(|n| n.to_string()).collect(),
        };
        for set in [
            subs(NdiConnect::Chosen, &["A (1)", "B (2)"]),
            subs(NdiConnect::All, &["B (2)"]),
        ] {
            ndi_subscriptions_set(&pool, &set).await.unwrap();
            assert_eq!(ndi_subscriptions_get(&pool).await.unwrap(), set);
        }
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn clip_groups_list_together_and_go_with_their_last_clip() {
        let path =
            std::env::temp_dir().join(format!("capture-room-clips-{}.db", std::process::id()));
        let pool = init(&path).await.unwrap();
        let clip = |id: &str, group: Option<&str>, created_at: &str| ReplayClipRow {
            id: id.into(),
            source_id: id.into(),
            source_name: id.into(),
            name: id.into(),
            codec: ReplayCodec::Mjpeg,
            files: Json(vec![]),
            base_us: 0,
            from_us: 0,
            to_us: 1,
            utc_offset_us: None,
            bytes: 0,
            created_at: created_at.into(),
            group_id: group.map(Into::into),
            group_name: None,
        };
        replay_clip_insert(&pool, &clip("old", None, "1"))
            .await
            .unwrap();
        let group = [clip("b", Some("g"), "2"), clip("a", Some("g"), "2")];
        replay_clip_group_insert(&pool, "g", "Goal", "2", &group)
            .await
            .unwrap();
        replay_clip_insert(&pool, &clip("new", None, "3"))
            .await
            .unwrap();

        let list = replay_clips_list(&pool).await.unwrap();
        let ids: Vec<_> = list.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            ["new", "b", "a", "old"],
            "newest first, a group in save order"
        );
        assert_eq!(list[1].group_name.as_deref(), Some("Goal"));

        assert!(replay_clip_group_rename(&pool, "g", "Save").await.unwrap());
        let a = replay_clip_get(&pool, "a").await.unwrap().unwrap();
        assert_eq!(a.group_name.as_deref(), Some("Save"));

        assert!(replay_clip_delete(&pool, "b").await.unwrap());
        assert_eq!(replay_clip_group_clips(&pool, "g").await.unwrap().len(), 1);
        assert!(replay_clip_delete(&pool, "a").await.unwrap());
        assert!(
            !replay_clip_group_rename(&pool, "g", "x").await.unwrap(),
            "group left behind"
        );

        replay_clip_group_insert(&pool, "h", "Miss", "4", &[clip("c", Some("h"), "4")])
            .await
            .unwrap();
        assert!(replay_clip_group_delete(&pool, "h").await.unwrap());
        assert!(
            replay_clip_get(&pool, "c").await.unwrap().is_none(),
            "clip left behind"
        );

        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn keeps_only_a_schedules_newest_runs() {
        let path =
            std::env::temp_dir().join(format!("capture-room-runs-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = init(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO schedules (id, name, kind, start_time, actions, created_at, updated_at)
             VALUES ('s', 's', 'daily', '09:00', '[]', '', '')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let run = |n: u32, status| ScheduleRunDto {
            id: format!("r{n}"),
            schedule_id: "s".into(),
            planned_start: format!("2026-01-01T00:00:{n:04}Z"),
            planned_end: None,
            started_at: None,
            stopped_at: None,
            status,
            targets: vec![],
        };
        // The oldest is still running, so it stays.
        assert!(
            schedule_run_insert(&pool, &run(0, ScheduleRunStatus::Running))
                .await
                .unwrap()
        );
        for n in 1..=SCHEDULE_RUNS_KEPT + 5 {
            assert!(schedule_run_insert(&pool, &run(n, ScheduleRunStatus::Done))
                .await
                .unwrap());
        }
        let runs = schedule_runs(&pool, "s", 1000).await.unwrap();
        assert_eq!(runs.len() as u32, SCHEDULE_RUNS_KEPT + 1);
        assert_eq!(runs[0].id, format!("r{}", SCHEDULE_RUNS_KEPT + 5));
        assert_eq!(runs.last().unwrap().id, "r0");
        assert!(
            !schedule_run_exists(&pool, "s", &run(5, ScheduleRunStatus::Done).planned_start)
                .await
                .unwrap()
        );
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    fn src(node: &str, id: &str) -> SourceRef {
        SourceRef {
            node_id: node.into(),
            source_id: id.into(),
        }
    }

    #[tokio::test]
    async fn record_order_replaces_and_keeps_first_place() {
        let (pool, path) = fresh("order").await;
        record_order_set(&pool, &[src("n", "a"), src("n", "b")])
            .await
            .unwrap();
        record_order_set(&pool, &[src("m", "c"), src("n", "a"), src("m", "c")])
            .await
            .unwrap();
        let layout = record_layout(&pool).await.unwrap();
        assert_eq!(layout.order, [src("m", "c"), src("n", "a")]);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn source_tags_ignore_case_and_keep_the_first_spelling() {
        let (pool, path) = fresh("tags").await;
        let (a, b) = (src("n", "a"), src("m", "a"));
        source_tags_change(
            &pool,
            std::slice::from_ref(&a),
            &["Cameras".into(), "Wide".into()],
            &[],
        )
        .await
        .unwrap();
        source_tags_change(&pool, &[a.clone(), b.clone()], &["cameras".into()], &[])
            .await
            .unwrap();
        let tags = record_layout(&pool).await.unwrap().tags;
        let of = |s: &SourceRef| {
            tags.iter()
                .find(|t| t.node_id == s.node_id && t.source_id == s.source_id)
                .map(|t| t.tags.clone())
                .unwrap_or_default()
        };
        assert_eq!(of(&a), ["Cameras", "Wide"]);
        assert_eq!(of(&b), ["Cameras"]);

        source_tags_change(&pool, &[a.clone(), b.clone()], &[], &["CAMERAS".into()])
            .await
            .unwrap();
        let tags = record_layout(&pool).await.unwrap().tags;
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].tags, ["Wide"]);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn markers_come_with_their_session_and_go_with_it() {
        use crate::api::types::{MarkerColor, RecordingStatus};
        let (pool, path) = fresh("markers").await;
        let session = |id: &str, started: &str| RecordingSessionDto {
            id: id.into(),
            source_id: "src".into(),
            preset_id: String::new(),
            source_name: None,
            preset_name: None,
            started_at: started.into(),
            stopped_at: None,
            outputs: Vec::new(),
            output_paths: Vec::new(),
            dropped_frames: Vec::new(),
            files: Vec::new(),
            status: RecordingStatus::Stopped,
            error_message: None,
            clock: None,
            markers: Vec::new(),
        };
        let marker = |id: &str, at_us| MarkerDto {
            id: id.into(),
            press_id: format!("press-{id}"),
            at_us,
            timecode: Some("10:00:00;02".into()),
            fps: Some("30000/1001".into()),
            note: String::new(),
            color: MarkerColor::Blue,
            created_at: "2026-11-06T10:00:00Z".into(),
        };
        session_insert(&pool, &session("a", "2026-11-06T10:00:00Z"))
            .await
            .unwrap();
        session_insert(&pool, &session("b", "2026-11-06T11:00:00Z"))
            .await
            .unwrap();
        marker_insert(&pool, "a", &marker("late", 2_000))
            .await
            .unwrap();
        marker_insert(&pool, "a", &marker("early", 1_000))
            .await
            .unwrap();
        marker_insert(&pool, "b", &marker("other", 5))
            .await
            .unwrap();

        let a = session_get(&pool, "a").await.unwrap().unwrap();
        let ids: Vec<_> = a.markers.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["early", "late"], "in time order");
        assert_eq!(a.markers[0], marker("early", 1_000));
        let listed = sessions_list(&pool, None, 10).await.unwrap();
        assert_eq!(
            listed.iter().map(|s| s.markers.len()).collect::<Vec<_>>(),
            [1, 2]
        );

        let mut edited = marker("early", 1_000);
        edited.note = "Cut to wide".into();
        edited.color = MarkerColor::Red;
        assert!(marker_update(&pool, "a", &edited).await.unwrap());
        assert!(
            !marker_update(&pool, "b", &edited).await.unwrap(),
            "another session's"
        );
        let a = session_get(&pool, "a").await.unwrap().unwrap();
        assert_eq!(a.markers[0], edited);

        assert!(marker_delete(&pool, "a", "late").await.unwrap());
        assert!(!marker_delete(&pool, "a", "late").await.unwrap());
        assert!(session_delete(&pool, "a").await.unwrap());
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recording_markers")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 1, "only the other session's marker is left");
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }
}
