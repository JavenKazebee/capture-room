//! Recording history: one row per session, with its markers.

use anyhow::Result;
use sqlx::{types::Json, AssertSqlSafe, SqlitePool};

use crate::api::types::{MarkerDto, RecordingSessionDto};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::fresh;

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
