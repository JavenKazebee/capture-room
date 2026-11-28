//! Schedules and the runs they've made.

use anyhow::Result;
use sqlx::{types::Json, AssertSqlSafe, SqlitePool};

use super::delete_one;
use crate::api::types::{ScheduleDto, ScheduleRunDto, ScheduleRunStatus};

const SCHEDULE_SELECT: &str = "SELECT id, name, enabled, kind, date, weekdays, month_day, \
     month_week, start_time, duration_s, actions, created_at, updated_at FROM schedules";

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
    use crate::db::init;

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
}
