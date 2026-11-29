//! The node API at `/api/v1/node`: this machine's status, clock, settings,
//! storage and update, with the routes of [`super::sources`],
//! [`super::recordings`], [`super::capacity`] and the other node modules
//! merged in. Local only; controllers reach a peer's copy through
//! `/api/v1/nodes/{id}/…`.

use std::sync::Arc;

use axum::{
    extract::{ws::WebSocketUpgrade, ConnectInfo, Query, State},
    http::StatusCode,
    response::Response,
    routing::{get, post},
    Json, Router,
};

use crate::api::error::{ApiError, ApiResult};
use crate::api::types::{
    CheckRequest, ClockClaim, ClockStatusDto, ClockTimeDto, CreateFolderRequest, DirListingDto,
    FolderDto, FolderListingDto, NodeChecksDto, NodeSettingsDto, NodeStatus, StorageVolumeDto,
    UpdateNodeSettingsRequest, UpdateRequest, UpdateStatusDto, WsEvent,
};
use crate::db;
use crate::state::AppState;
use crate::storage;
use crate::ws;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/status", get(get_status))
        .route("/clock", get(get_clock))
        .route("/clock/now", get(get_clock_now))
        .route("/clock/claim", post(post_clock_claim))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/storage", get(get_storage))
        .route("/files", get(get_files))
        .route("/fs/dirs", get(get_dirs).post(post_dir))
        .route("/checks", get(get_checks))
        .route("/checks/request", post(post_check_request))
        .route("/ws", get(ws_handler))
        .route("/ws/thumbnails", get(thumbnails_ws_handler))
        .route("/logs", get(crate::logs::get_logs))
        .route("/ws/logs", get(crate::logs::local_ws))
        .route("/update", get(get_update).post(post_update))
        .route("/update/check", post(post_update_check))
        .merge(super::sources::router())
        .merge(super::recordings::router())
        .merge(super::capacity::router())
        .merge(super::media::router())
        .merge(super::playout::router())
        .merge(super::replay::router())
        .merge(crate::auth::node_router())
        // `/whep` again, behind the token: the UI reaches it through the
        // controller, so an HTTPS page never has to reach a node itself.
        .merge(super::whep::router())
}

async fn get_status(State(state): State<Arc<AppState>>) -> Json<NodeStatus> {
    Json(local_status(&state).await)
}

/// This node's status, as its controller polls it and its own UI lists it.
pub async fn local_status(state: &AppState) -> NodeStatus {
    NodeStatus {
        id: state.node_id.clone(),
        name: state.node_name(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        is_controller: state.is_controller().await,
        encoders: crate::pipeline::profile::available_encoders(),
        source_types: crate::plugins::source_types(
            state.source_manager.read().await.displays().available(),
        ),
        clock: Some(state.clock_status().await),
        replay_codecs: crate::api::types::ReplayCodec::usable(),
        busy: crate::update::own_work(state).await,
    }
}

async fn get_update(State(state): State<Arc<AppState>>) -> Json<UpdateStatusDto> {
    Json(crate::update::status(&state).await)
}

async fn post_update_check(State(state): State<Arc<AppState>>) -> Json<UpdateStatusDto> {
    crate::update::check(&state).await;
    Json(crate::update::status(&state).await)
}

/// Update to the newest release, or the one asked for (a controller brings a
/// node to its own version): answers once it has started; the node restarts
/// into the new version when it's installed.
async fn post_update(
    State(state): State<Arc<AppState>>,
    body: Option<Json<UpdateRequest>>,
) -> ApiResult<Json<UpdateStatusDto>> {
    let version = body.and_then(|Json(b)| b.version);
    crate::update::start(&state, version)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(crate::update::status(&state).await))
}

async fn get_clock(State(state): State<Arc<AppState>>) -> Json<ClockStatusDto> {
    Json(state.clock_status().await)
}

/// The time now on this node's clock, for picking a synchronized start.
async fn get_clock_now(State(state): State<Arc<AppState>>) -> Json<ClockTimeDto> {
    Json(state.clock.now())
}

/// A controller claims this node's clock (see [`crate::clock`]). Its clock
/// is served from the address the claim came from.
async fn post_clock_claim(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<crate::tls::Conn>,
    Json(claim): Json<ClockClaim>,
) -> Json<ClockStatusDto> {
    state.clock.claim(&claim, peer.addr.ip());
    Json(state.clock_status().await)
}

async fn settings_dto(state: &AppState) -> NodeSettingsDto {
    NodeSettingsDto {
        node_id: state.node_id.clone(),
        node_name: state.node_name(),
        is_controller: state.is_controller().await,
        monitor: *state.source_manager.read().await.monitor_config(),
        update_channel: state.updater.channel(),
    }
}

async fn get_settings(State(state): State<Arc<AppState>>) -> Json<NodeSettingsDto> {
    Json(settings_dto(&state).await)
}

async fn put_settings(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateNodeSettingsRequest>,
) -> ApiResult<Json<NodeSettingsDto>> {
    if let Some(name) = req
        .name
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
    {
        db::config_set(&state.db, "name", &name).await?;
        state.source_manager.write().await.set_node_name(&name);
        *state.node_name.write().unwrap() = name;
    }
    if let Some(monitor) = req.monitor {
        let monitor = monitor.clamped();
        db::monitor_settings_set(&state.db, &monitor).await?;
        state
            .source_manager
            .write()
            .await
            .apply_monitor_config(monitor);
    }
    if let Some(channel) = req.update_channel {
        db::config_json_set(&state.db, db::UPDATE_CHANNEL, &channel).await?;
        state.updater.set_channel(channel);
        let state = Arc::clone(&state);
        tokio::spawn(async move { crate::update::check(&state).await });
    }
    state.emit(&WsEvent::NodeUpdated);
    Ok(Json(settings_dto(&state).await))
}

/// Volumes, with what this node's active recordings write to each and the
/// recording time that leaves.
async fn get_storage(State(state): State<Arc<AppState>>) -> ApiResult<Json<Vec<StorageVolumeDto>>> {
    let legs = state.source_manager.read().await.active_leg_files();
    let volumes = tokio::task::spawn_blocking(move || {
        let mut volumes = storage::list_volumes();
        storage::apply_write_rates(&mut volumes, &storage::leg_write_rates(&legs));
        volumes
    })
    .await?;
    Ok(Json(volumes))
}

/// What each feature needs from this machine, and whether it has it.
async fn get_checks(State(state): State<Arc<AppState>>) -> ApiResult<Json<NodeChecksDto>> {
    Ok(Json(crate::checks::run(&state).await?))
}

/// Ask the OS to show a permission prompt on this machine; answers once it
/// has been asked (the prompt may still be open).
async fn post_check_request(Json(req): Json<CheckRequest>) -> ApiResult<StatusCode> {
    let permission =
        crate::checks::permission_of(&req.id).ok_or_else(|| ApiError::bad("not a permission"))?;
    tokio::task::spawn_blocking(move || crate::sources::privacy::request(permission)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
struct FilesQuery {
    path: Option<String>,
}

/// A directory's folders and media files, for picking a file source.
async fn get_files(Query(q): Query<FilesQuery>) -> ApiResult<Json<DirListingDto>> {
    let listing = tokio::task::spawn_blocking(move || crate::storage::list_dir(q.path.as_deref()))
        .await?
        .map_err(ApiError::bad)?;
    Ok(Json(listing))
}

/// A 404 for a folder that isn't there, so the UI can tell it from one it
/// can't read.
fn folder_error(e: anyhow::Error) -> ApiError {
    match e.downcast_ref::<std::io::Error>() {
        Some(io) if io.kind() == std::io::ErrorKind::NotFound => {
            ApiError::NotFound("folder not found")
        }
        _ => ApiError::bad(e),
    }
}

/// A folder's subfolders, for picking where recordings go; with no `path`,
/// the places to start: home, the storage folder and the volumes.
async fn get_dirs(Query(q): Query<FilesQuery>) -> ApiResult<Json<FolderListingDto>> {
    let listing = tokio::task::spawn_blocking(move || match q.path.filter(|p| !p.is_empty()) {
        Some(path) => storage::list_folders(&path).map_err(folder_error),
        None => Ok(FolderListingDto {
            path: None,
            parent: None,
            folders: storage::folder_roots(),
        }),
    })
    .await??;
    Ok(Json(listing))
}

async fn post_dir(Json(req): Json<CreateFolderRequest>) -> ApiResult<Json<FolderDto>> {
    let folder =
        tokio::task::spawn_blocking(move || storage::create_folder(&req.parent, &req.name))
            .await?
            .map_err(folder_error)?;
    Ok(Json(folder))
}

async fn ws_handler(State(state): State<Arc<AppState>>, upgrade: WebSocketUpgrade) -> Response {
    let rx = state.subscribe(false);
    let token_changed = state.access_token.subscribe();
    upgrade.on_upgrade(move |socket| ws::handle(socket, rx, token_changed))
}

/// This node's thumbnails only (see [`crate::thumbnails`]).
async fn thumbnails_ws_handler(
    State(state): State<Arc<AppState>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade.on_upgrade(move |socket| crate::thumbnails::serve(socket, state, false))
}
