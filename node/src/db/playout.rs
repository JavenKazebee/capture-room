//! The media library and each playout channel's playlist.

use anyhow::Result;
use sqlx::{types::Json, AssertSqlSafe, FromRow, SqlitePool};

use super::delete_one;
use crate::api::types::{ClipEnd, MediaItemDto, SlateLength};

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
