//! The other nodes a controller knows.

use anyhow::Result;
use sqlx::{FromRow, SqlitePool};

use super::delete_one;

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
