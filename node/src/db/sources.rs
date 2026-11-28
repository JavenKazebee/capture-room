//! Configured sources, NDI subscriptions, and the record page's source order
//! and tags.

use anyhow::Result;
use sqlx::{types::Json, AssertSqlSafe, SqlitePool};

use super::config::{config_get, CONFIG_UPSERT};
use crate::api::types::{
    ConfiguredSourceDto, NdiConnect, NdiSubscriptionsInput, RecordLayoutDto, SourceRef,
    SourceTagsDto,
};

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
    sqlx::query(CONFIG_UPSERT)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{AudioTestSignal, SourceConfig, VideoTestPattern};
    use crate::db::{fresh, init};

    async fn count(pool: &SqlitePool, table: &str, column: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE {column} = 'c'"
        )))
        .fetch_one(pool)
        .await
        .unwrap()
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
}
