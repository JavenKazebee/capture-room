//! Encoder benchmark runs, each stored whole as JSON.

use anyhow::Result;
use sqlx::{types::Json, SqlitePool};

use super::delete_one;
use crate::api::types::{BenchmarkRunDto, BenchmarkStatus};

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
