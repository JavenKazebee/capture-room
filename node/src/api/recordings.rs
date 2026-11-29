//! Recordings at `/api/v1/node/recordings`: starting and stopping them, their
//! markers, and finished sessions' files.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use axum::{
    extract::{Path as AxumPath, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use tower::ServiceExt;
use tower_http::services::ServeFile;
use tracing::{error, info};

use crate::api::error::{ApiError, ApiResult};
use crate::api::types::{
    MarkRequest, MarkerUpdate, PresetOutputInput, RecordingSessionDto, RecordingStatus,
    RecordingsQuery, SlateSettings, StartRecordingRequest, WsEvent,
};
use crate::benchmark;
use crate::db;
use crate::pipeline::paths::{plan_legs, PathVars};
use crate::pipeline::profile::{available_encoders, missing_encoder, RecordingProfile};
use crate::pipeline::slate::{self, LegSlate};
use crate::session;
use crate::sources::recording_sessions::{apply_marker_update, MarkError, StopOutcome, StopResult};
use crate::state::AppState;
use crate::storage;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/recordings", get(get_recordings).post(post_recording))
        .route(
            "/recordings/{id}",
            get(get_recording).delete(delete_recording),
        )
        .route(
            "/recordings/{id}/outputs/{output}/files/{file}",
            get(get_recording_file).delete(delete_recording_file),
        )
        .route("/recordings/{id}/stop", post(post_stop_recording))
        .route("/recordings/{id}/markers", post(post_marker))
        .route(
            "/recordings/{id}/markers/{marker_id}",
            axum::routing::patch(patch_marker).delete(delete_marker),
        )
}

const SESSION_NOT_FOUND: ApiError = ApiError::NotFound("session not found");

/// Sessions newest first, a page at a time. The first page (no `before`)
/// also carries every active session, with its live counts.
async fn get_recordings(
    State(state): State<Arc<AppState>>,
    Query(q): Query<RecordingsQuery>,
) -> ApiResult<Json<Vec<RecordingSessionDto>>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let active: Vec<RecordingSessionDto> = match q.before {
        None => state.source_manager.read().await.active_sessions(),
        Some(_) => Vec::new(),
    };
    let historical = db::sessions_list(&state.db, q.before.as_deref(), limit)
        .await?
        .into_iter()
        .filter(|r| !active.iter().any(|a| a.id == r.id));
    Ok(Json(active.iter().cloned().chain(historical).collect()))
}

async fn get_recording(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<RecordingSessionDto>> {
    let active = state
        .source_manager
        .read()
        .await
        .active_sessions()
        .into_iter()
        .find(|s| s.id == id);
    let session = match active {
        Some(s) => Some(s),
        None => db::session_get(&state.db, &id).await?,
    };
    session.map(Json).ok_or(SESSION_NOT_FOUND)
}

/// Serializes edits to finished sessions' files, so two deletes can't both
/// read a file list and each write back a copy missing only their own file.
static FILE_EDITS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn is_active(state: &AppState, id: &str) -> bool {
    state
        .source_manager
        .read()
        .await
        .active_sessions()
        .iter()
        .any(|s| s.id == id)
}

#[derive(Deserialize)]
struct DeleteRecordingQuery {
    /// Present (any value) to delete the session's files from disk too.
    files: Option<String>,
}

/// Remove a finished session from history; with `?files`, delete its files
/// first. If any can't be deleted the session stays, listing those left.
async fn delete_recording(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DeleteRecordingQuery>,
) -> ApiResult<StatusCode> {
    if is_active(&state, &id).await {
        return Err(ApiError::Conflict("stop the recording before removing it"));
    }
    let _edit = FILE_EDITS.lock().await;
    if q.files.is_some() {
        let mut session = db::session_get(&state.db, &id)
            .await?
            .ok_or(SESSION_NOT_FOUND)?;
        let mut files = session_files(&session);
        let mut failed = Vec::new();
        for output in &mut files {
            let mut kept = Vec::new();
            for path in output.drain(..) {
                if let Err(e) = remove_recording_file(&path).await {
                    failed.push(format!("{path} ({e})"));
                    kept.push(path);
                }
            }
            *output = kept;
        }
        if !failed.is_empty() {
            db::session_update_files(&state.db, &id, &files).await?;
            session.files = files;
            state.emit(&WsEvent::RecordingUpdated {
                session: Box::new(session),
            });
            return Err(anyhow::anyhow!("could not delete {}", failed.join(", ")).into());
        }
        info!(session = %id, "deleted recording files");
    }
    if !db::session_delete(&state.db, &id).await? {
        return Err(SESSION_NOT_FOUND);
    }
    state.emit(&WsEvent::RecordingRemoved { session_id: id });
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct DeleteFileQuery {
    /// The file's path as the client saw it. Indexes shift as files are
    /// deleted, so a stale index is refused rather than deleting another file.
    path: String,
}

/// Delete one of a finished session's files from disk and from its list. The
/// session stays in history, even once it has no files left.
async fn delete_recording_file(
    State(state): State<Arc<AppState>>,
    AxumPath((id, output, file)): AxumPath<(String, usize, usize)>,
    Query(q): Query<DeleteFileQuery>,
) -> ApiResult<Json<RecordingSessionDto>> {
    if is_active(&state, &id).await {
        return Err(ApiError::Conflict(
            "stop the recording before deleting its files",
        ));
    }
    let _edit = FILE_EDITS.lock().await;
    let mut session = db::session_get(&state.db, &id)
        .await?
        .ok_or(SESSION_NOT_FOUND)?;
    let mut files = session_files(&session);
    let list = files
        .get_mut(output)
        .filter(|l| file < l.len())
        .ok_or(ApiError::NotFound("no such file in this session"))?;
    if list[file] != q.path {
        return Err(ApiError::Conflict(
            "this session's files changed: refresh and try again",
        ));
    }
    let path = list.remove(file);
    remove_recording_file(&path)
        .await
        .with_context(|| format!("delete {path}"))?;
    info!(session = %id, path = %path, "deleted recording file");
    db::session_update_files(&state.db, &id, &files).await?;
    session.files = files;
    state.emit(&WsEvent::RecordingUpdated {
        session: Box::new(session.clone()),
    });
    Ok(Json(session))
}

/// Delete one recorded file; one already gone counts as deleted.
async fn remove_recording_file(path: &str) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

#[derive(Deserialize)]
pub(super) struct FileQuery {
    /// Present (any value) to download rather than play.
    pub download: Option<String>,
}

/// One of a finished session's files by output and file index, with range
/// requests. Only files the session recorded can be read here.
async fn get_recording_file(
    State(state): State<Arc<AppState>>,
    AxumPath((id, output, file)): AxumPath<(String, usize, usize)>,
    Query(q): Query<FileQuery>,
    req: Request,
) -> ApiResult<Response> {
    if is_active(&state, &id).await {
        return Err(ApiError::Conflict(
            "still recording: files can be played once the recording stops",
        ));
    }
    let session = db::session_get(&state.db, &id)
        .await?
        .ok_or(SESSION_NOT_FOUND)?;
    let path = session_file(&session, output, file)
        .ok_or(ApiError::NotFound("no such file in this session"))?;
    if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
        return Err(ApiError::NotFound("file is no longer on disk"));
    }

    // A playable .mov is served as MP4 (the same ISO base media format):
    // Chrome and Firefox won't play `video/quicktime`.
    let playable = session.outputs.get(output).is_some_and(|o| o.playable);
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("mov") if playable => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        _ => "application/octet-stream",
    };
    serve_file(&path, mime.parse()?, q.download.is_some(), req).await
}

/// `path` as `mime`, with range requests; with `download`, as an attachment
/// under its own file name.
pub(super) async fn serve_file(
    path: &std::path::Path,
    mime: mime_guess::Mime,
    download: bool,
    req: Request,
) -> ApiResult<Response> {
    let mut resp = ServeFile::new_with_mime(path, &mime)
        .oneshot(req)
        .await?
        .into_response();
    if download {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Ok(v) = HeaderValue::from_str(&content_disposition(&name)) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
    }
    Ok(resp)
}

/// Each output's files, or its one planned path for sessions from before files
/// were kept. Can be empty: a leg that never opened a file, or all deleted.
pub(super) fn session_files(session: &RecordingSessionDto) -> Vec<Vec<String>> {
    if session.files.is_empty() {
        session
            .output_paths
            .iter()
            .map(|p| vec![p.clone()])
            .collect()
    } else {
        session.files.clone()
    }
}

/// The path of a session's `file`th file from output `output` (see [`session_files`]).
fn session_file(session: &RecordingSessionDto, output: usize, file: usize) -> Option<PathBuf> {
    session_files(session)
        .get(output)?
        .get(file)
        .map(PathBuf::from)
}

/// `attachment` with the file's name, percent-encoded (RFC 6266/5987) so any
/// name survives, plus a plain ASCII fallback.
fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c == ' ' || (c.is_ascii_graphic() && c != '"' && c != '\\') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

async fn post_recording(
    State(state): State<Arc<AppState>>,
    Json(req): Json<StartRecordingRequest>,
) -> ApiResult<(StatusCode, Json<RecordingSessionDto>)> {
    if req.outputs.is_empty() {
        return Err(ApiError::bad("at least one output is required"));
    }
    let legs = build_legs(&state, &req).await?;
    if let Some(reason) = missing_encoder(
        &req.outputs,
        &legs,
        &available_encoders(),
        &state.node_name(),
    ) {
        return Err(ApiError::BadRequest(reason));
    }
    check_free_space(&legs).await?;
    for (path, _) in &legs {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("create {}", parent.display()))?;
        }
    }
    // Real recordings win: a benchmark would compete with this one (and its
    // result would be skewed by it).
    if benchmark::cancel(&state, None, "Cancelled: a recording started on this node.").await {
        info!("benchmark cancelled for a recording");
    }

    let start = state.source_manager.write().await.begin_start_recording(
        &req,
        &legs,
        state.clock.utc_offset_us(),
    )?;
    // The legs start off the lock. Spawned so a dropped request can't leave
    // them running but not added, or the reservation held.
    let task_state = Arc::clone(&state);
    let session = tokio::spawn(async move {
        let started = tokio::task::spawn_blocking(move || start.run()).await?;
        let finished = task_state
            .source_manager
            .write()
            .await
            .finish_start_recording(started);
        match finished {
            Ok(session) => Ok(session),
            Err((e, legs)) => {
                tokio::task::spawn_blocking(move || legs.into_iter().for_each(|l| l.discard()))
                    .await?;
                Err(e)
            }
        }
    })
    .await??;

    if let Err(e) = db::session_insert(&state.db, &session).await {
        error!(error = %e, "persist session start");
    }
    state.emit(&WsEvent::RecordingStarted {
        session_id: session.id.clone(),
        source_id: session.source_id.clone(),
    });
    Ok((StatusCode::CREATED, Json(session)))
}

/// Refuse to record onto a volume that's all but full: the leg would fail
/// within moments anyway.
async fn check_free_space(legs: &[(PathBuf, RecordingProfile)]) -> ApiResult<()> {
    let paths: Vec<PathBuf> = legs.iter().map(|(p, _)| p.clone()).collect();
    let full = tokio::task::spawn_blocking(move || {
        storage::short_volume(&paths, storage::MIN_FREE_TO_RECORD)
    })
    .await?;
    match full {
        Some(v) => Err(ApiError::bad(format!(
            "{} is nearly full ({} free); free up space or record somewhere else",
            v.mount_point,
            storage::format_bytes(v.available_bytes)
        ))),
        None => Ok(()),
    }
}

/// Wait for a stop's final DTO on `rx`, whether this request started the
/// stop or is joining one already in flight.
async fn await_stop_result(mut rx: StopResult) -> Option<RecordingSessionDto> {
    loop {
        if let Some(dto) = rx.borrow_and_update().clone() {
            return Some(dto);
        }
        if rx.changed().await.is_err() {
            return None;
        }
    }
}

async fn post_stop_recording(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<RecordingSessionDto>> {
    let outcome = state.source_manager.write().await.begin_stop_recording(&id);
    let session = match outcome {
        StopOutcome::Start(job) => {
            let rx = job.tx.subscribe();
            // Spawned so the stop completes even if this request's connection
            // drops while awaiting below.
            tokio::spawn(session::run_stop(Arc::clone(&state), *job, None));
            await_stop_result(rx).await
        }
        StopOutcome::Join(rx) => await_stop_result(rx).await,
        StopOutcome::NotFound => stop_orphaned(&state, &id).await?,
    };
    session
        .map(Json)
        .ok_or(ApiError::NotFound("session not found"))
}

const MARKER_NOT_FOUND: ApiError = ApiError::NotFound("marker not found");

/// Mark an active recording. A press marking several recordings sends one
/// of these to each, with the same `press_id` and `at`.
async fn post_marker(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<MarkRequest>,
) -> ApiResult<Json<RecordingSessionDto>> {
    let marked = state.source_manager.write().await.mark_session(&id, &req);
    let (session, marker) = marked.map_err(|e| match e {
        MarkError::NotActive => ApiError::Conflict("only a recording in progress can be marked"),
        MarkError::NotYet => ApiError::Conflict("the recording hasn't recorded a frame yet"),
        MarkError::OutOfRange => ApiError::BadRequest("that time is outside this recording".into()),
    })?;
    db::marker_insert(&state.db, &id, &marker).await?;
    state.emit(&WsEvent::RecordingUpdated {
        session: Box::new(session.clone()),
    });
    Ok(Json(session))
}

/// Change a marker's note or colour, while recording or after.
async fn patch_marker(
    State(state): State<Arc<AppState>>,
    AxumPath((id, marker_id)): AxumPath<(String, String)>,
    Json(update): Json<MarkerUpdate>,
) -> ApiResult<Json<RecordingSessionDto>> {
    let active = state
        .source_manager
        .write()
        .await
        .update_active_marker(&id, &marker_id, &update);
    let session = match active {
        Some((session, marker)) => {
            db::marker_update(&state.db, &id, &marker).await?;
            session
        }
        None => {
            let mut session = db::session_get(&state.db, &id)
                .await?
                .ok_or(SESSION_NOT_FOUND)?;
            let marker = session
                .markers
                .iter_mut()
                .find(|m| m.id == marker_id)
                .ok_or(MARKER_NOT_FOUND)?;
            apply_marker_update(marker, &update);
            if !db::marker_update(&state.db, &id, marker).await? {
                return Err(MARKER_NOT_FOUND);
            }
            session
        }
    };
    state.emit(&WsEvent::RecordingUpdated {
        session: Box::new(session.clone()),
    });
    Ok(Json(session))
}

async fn delete_marker(
    State(state): State<Arc<AppState>>,
    AxumPath((id, marker_id)): AxumPath<(String, String)>,
) -> ApiResult<Json<RecordingSessionDto>> {
    let active = state
        .source_manager
        .write()
        .await
        .delete_active_marker(&id, &marker_id);
    let deleted = db::marker_delete(&state.db, &id, &marker_id).await?;
    let session = match active {
        Some(session) => session,
        None if deleted => db::session_get(&state.db, &id)
            .await?
            .ok_or(SESSION_NOT_FOUND)?,
        None => return Err(MARKER_NOT_FOUND),
    };
    state.emit(&WsEvent::RecordingUpdated {
        session: Box::new(session.clone()),
    });
    Ok(Json(session))
}

/// A session with no in-memory record (e.g. left `active` by a crash): mark it
/// stopped, unless it already is, so a stray retry doesn't stomp `stopped_at`.
async fn stop_orphaned(state: &AppState, id: &str) -> anyhow::Result<Option<RecordingSessionDto>> {
    let Some(mut session) = db::session_get(&state.db, id).await? else {
        return Ok(None);
    };
    if session.status == RecordingStatus::Active {
        session.stopped_at = Some(chrono::Utc::now().to_rfc3339());
        session.status = RecordingStatus::Stopped;
        session.error_message = None;
        db::session_update_stop(&state.db, &session).await?;
    }
    Ok(Some(session))
}

/// Build `(resolved_path, RecordingProfile)` for every requested leg. Never
/// picks an existing file: `{take}` templates get the first free take number,
/// others the first free `_2`, `_3`, … suffix.
pub(super) async fn build_legs(
    state: &AppState,
    req: &StartRecordingRequest,
) -> ApiResult<Vec<(PathBuf, RecordingProfile)>> {
    let (source_name, format) = {
        let mgr = state.source_manager.read().await;
        let name = mgr
            .get_source(&req.source_id)
            .map(|s| s.display_name().to_string());
        (
            name.unwrap_or_else(|| req.source_id.clone()),
            mgr.source_format(&req.source_id),
        )
    };
    let mut vars = PathVars {
        source: req.source_id.clone(),
        source_name,
        node: state.node_name(),
        preset: req.preset_name.clone().unwrap_or_else(|| "default".into()),
        at: chrono::Local::now(),
        take: 1,
        suffix: 1,
        source_resolution: format.size,
        source_framerate: format.rate,
        source_audio: format.audio,
    };
    // Each step changes the path that exists (its take, or every file's
    // suffix), so this ends once it runs past the files on disk.
    if req.slate.is_some() && !slate::available() {
        return Err(ApiError::bad(
            "slates need GStreamer's pango plugin (textoverlay), which this node lacks",
        ));
    }
    loop {
        let mut legs = plan_legs(&req.outputs, Some(&vars)).map_err(ApiError::bad)?;
        let Some(i) = legs.iter().position(|(path, _)| path.exists()) else {
            if let Some(settings) = &req.slate {
                for ((path, profile), output) in legs.iter_mut().zip(&req.outputs) {
                    profile.slate = Some(leg_slate(settings, &vars, output, path, profile));
                }
            }
            return Ok(legs);
        };
        let counter = if req.outputs[i].path_template.contains("{take}") {
            &mut vars.take
        } else {
            &mut vars.suffix
        };
        *counter = counter
            .checked_add(1)
            .ok_or_else(|| ApiError::bad(format!("{} already exists", legs[i].0.display())))?;
    }
}

/// A leg's slate: its title from the template (or its file's name), then
/// its take (if its path counts them), when it started, and the source.
fn leg_slate(
    settings: &SlateSettings,
    vars: &PathVars,
    output: &PresetOutputInput,
    path: &std::path::Path,
    profile: &RecordingProfile,
) -> LegSlate {
    let title = if settings.title.is_empty() {
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        vars.slate_title(&settings.title, &output.name, profile)
    };
    let take = if output.path_template.contains("{take}") {
        format!("Take {:02}", vars.take)
    } else {
        String::new()
    };
    LegSlate {
        card: slate::Card {
            title,
            lines: vec![
                take,
                vars.at.format("%Y-%m-%d %H:%M:%S").to_string(),
                vars.source_name.clone(),
            ],
            background: slate::parse_colour(&settings.background).unwrap_or(0xff1a1a1a),
            text: slate::parse_colour(&settings.text).unwrap_or(0xffffffff),
        },
        length: settings.length,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leg_slate_titles_from_its_template_or_its_file() {
        use crate::api::types::{
            ChromaSubsampling, Container, OutputAdvanced, SlateLength, VideoCodec,
        };
        let output = PresetOutputInput {
            name: "Main".into(),
            codec: VideoCodec::H264,
            container: Container::Mov,
            resolution: None,
            framerate: None,
            bitrate_kbps: None,
            chroma: ChromaSubsampling::Yuv420,
            path_template: "~/r/{source_name}_{take}.{ext}".into(),
            preview: false,
            advanced: OutputAdvanced::default(),
        };
        let profile = RecordingProfile::from_output(&output).unwrap();
        let vars = PathVars {
            source: "s1".into(),
            source_name: "Cam/1".into(),
            node: "n".into(),
            preset: "ProRes".into(),
            at: chrono::Local::now(),
            take: 3,
            suffix: 1,
            source_resolution: None,
            source_framerate: None,
            source_audio: None,
        };
        let mut settings = SlateSettings {
            length: SlateLength::Seconds5,
            title: String::new(),
            background: "#000000".into(),
            text: "#ffcc00".into(),
        };
        let path = std::path::Path::new("/r/Cam-1_03.mov");
        let slate = leg_slate(&settings, &vars, &output, path, &profile);
        assert_eq!(slate.card.title, "Cam-1_03");
        assert_eq!(slate.card.lines[0], "Take 03");
        assert_eq!(slate.card.lines[2], "Cam/1");
        assert_eq!(slate.card.text, 0xffffcc00);

        settings.title = "{preset}: {source_name} ({output})".into();
        let slate = leg_slate(&settings, &vars, &output, path, &profile);
        assert_eq!(slate.card.title, "ProRes: Cam/1 (Main)");

        let output = PresetOutputInput {
            path_template: "~/r/{datetime}.{ext}".into(),
            ..output
        };
        let slate = leg_slate(&settings, &vars, &output, path, &profile);
        assert_eq!(slate.card.lines[0], "", "no take without {{take}}");
    }

    fn session(output_paths: &[&str], files: Vec<Vec<&str>>) -> RecordingSessionDto {
        RecordingSessionDto {
            id: "s".into(),
            source_id: "src".into(),
            preset_id: String::new(),
            source_name: None,
            preset_name: None,
            started_at: String::new(),
            stopped_at: None,
            outputs: Vec::new(),
            output_paths: output_paths.iter().map(|p| p.to_string()).collect(),
            dropped_frames: Vec::new(),
            files: files
                .into_iter()
                .map(|f| f.into_iter().map(String::from).collect())
                .collect(),
            status: RecordingStatus::Stopped,
            error_message: None,
            clock: None,
            markers: Vec::new(),
        }
    }

    #[test]
    fn session_file_reads_only_the_sessions_files() {
        let s = session(
            &["/a.mov", "/b_{segment}.mp4"],
            vec![vec!["/a.mov"], vec!["/b_001.mp4", "/b_002.mp4"]],
        );
        assert_eq!(session_file(&s, 0, 0), Some(PathBuf::from("/a.mov")));
        assert_eq!(session_file(&s, 1, 1), Some(PathBuf::from("/b_002.mp4")));
        assert_eq!(session_file(&s, 1, 2), None);
        assert_eq!(session_file(&s, 2, 0), None);
    }

    #[test]
    fn session_file_falls_back_to_the_planned_path() {
        let s = session(&["/a.mov"], Vec::new());
        assert_eq!(session_file(&s, 0, 0), Some(PathBuf::from("/a.mov")));
        assert_eq!(session_file(&s, 0, 1), None);
    }

    #[test]
    fn an_output_without_files_has_none() {
        // All of its files deleted: the planned path mustn't stand in for them.
        let s = session(&["/a.mov", "/b.mov"], vec![vec![], vec!["/b.mov"]]);
        assert_eq!(session_file(&s, 0, 0), None);
        assert_eq!(
            session_files(&s),
            vec![Vec::<String>::new(), vec!["/b.mov".to_string()]]
        );
        assert_eq!(session_file(&s, 1, 0), Some(PathBuf::from("/b.mov")));
    }

    #[test]
    fn content_disposition_encodes_any_name() {
        assert_eq!(
            content_disposition("cam 1.mov"),
            "attachment; filename=\"cam 1.mov\"; filename*=UTF-8''cam%201.mov"
        );
        assert_eq!(
            content_disposition("é\"x.mp4"),
            "attachment; filename=\"__x.mp4\"; filename*=UTF-8''%C3%A9%22x.mp4"
        );
    }
}
