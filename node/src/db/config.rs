//! `node_config`: one text value per key. Plain strings through
//! [`config_get`]/[`config_set`]; structured settings as JSON under a
//! [`ConfigKey`] that names the type stored there.

use anyhow::Result;
use serde::{de::DeserializeOwned, Serialize};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::str::FromStr;

use crate::api::types::{DecklinkProfile, MonitorSettingsDto, UpdateChannel};
use crate::sources::portal::Choice;

/// Set one key, binding the key then the value.
pub(super) const CONFIG_UPSERT: &str = "INSERT INTO node_config (key, value) VALUES (?, ?)
     ON CONFLICT(key) DO UPDATE SET value = excluded.value";

pub async fn config_get(pool: &SqlitePool, key: &str) -> Result<Option<String>> {
    let row = sqlx::query_scalar::<_, String>("SELECT value FROM node_config WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn config_set(pool: &SqlitePool, key: &str, value: &str) -> Result<()> {
    sqlx::query(CONFIG_UPSERT)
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
    sqlx::query(CONFIG_UPSERT)
        .bind(key)
        .bind(value)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(out)
}

/// A `node_config` key whose value is a `T` stored as JSON.
pub struct ConfigKey<T> {
    key: &'static str,
    // `fn() -> T`: a key holds no `T`, so it's `Send`/`Sync` whatever `T` is.
    stored: PhantomData<fn() -> T>,
}

// By hand: derived impls would require `T: Copy`.
impl<T> Clone for ConfigKey<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for ConfigKey<T> {}

impl<T> ConfigKey<T> {
    const fn new(key: &'static str) -> Self {
        Self {
            key,
            stored: PhantomData,
        }
    }
}

/// Each Decklink card's profile, by card key (cards left at the default
/// aren't stored).
pub const DECKLINK_PROFILES: ConfigKey<HashMap<String, DecklinkProfile>> =
    ConfigKey::new("decklink_profiles");

/// The screen chosen for each portal screen source, by source id.
pub const SCREENCASTS: ConfigKey<HashMap<String, Choice>> = ConfigKey::new("screencasts");

/// Sources whose thumbnails are hidden, by id.
pub const HIDDEN_THUMBNAILS: ConfigKey<HashSet<String>> = ConfigKey::new("hidden_thumbnails");

pub const UPDATE_CHANNEL: ConfigKey<UpdateChannel> = ConfigKey::new("update_channel");

/// `key`'s value, or the default if it's missing or doesn't parse.
pub async fn config_json_get<T: DeserializeOwned + Default>(
    pool: &SqlitePool,
    key: ConfigKey<T>,
) -> Result<T> {
    Ok(config_get(pool, key.key)
        .await?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

pub async fn config_json_set<T: Serialize>(
    pool: &SqlitePool,
    key: ConfigKey<T>,
    value: &T,
) -> Result<()> {
    config_set(pool, key.key, &serde_json::to_string(value)?).await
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{init, open_existing};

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
    async fn json_values_round_trip_and_default_when_missing_or_bad() {
        let (pool, path) = crate::db::fresh("json").await;
        assert_eq!(
            config_json_get(&pool, HIDDEN_THUMBNAILS).await.unwrap(),
            HashSet::new()
        );
        let ids = HashSet::from(["a".to_string(), "b".to_string()]);
        config_json_set(&pool, HIDDEN_THUMBNAILS, &ids)
            .await
            .unwrap();
        assert_eq!(
            config_json_get(&pool, HIDDEN_THUMBNAILS).await.unwrap(),
            ids
        );
        config_set(&pool, "hidden_thumbnails", "not json")
            .await
            .unwrap();
        assert!(config_json_get(&pool, HIDDEN_THUMBNAILS)
            .await
            .unwrap()
            .is_empty());
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }
}
