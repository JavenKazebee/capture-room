//! The node API at `/api/v1/node`: this machine's sources, storage,
//! recordings and settings. Local only; controllers reach a peer's copy
//! through `/api/v1/nodes/{id}/…`.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use axum::{
    body::Body,
    extract::{ws::WebSocketUpgrade, ConnectInfo, Path as AxumPath, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use tower::ServiceExt;
use tower_http::services::ServeFile;
use tracing::{error, info, warn};

use crate::api::error::{ApiError, ApiResult};
use crate::api::types::{
    BenchmarkRequest, BenchmarkRunDto, CapacityCheckDto, CapacityCheckRequest, ChannelConfig,
    CheckRequest, ClockClaim, ClockStatusDto, ClockTimeDto, ConfiguredSourceDto,
    ConfiguredSourceRequest, CreateFolderRequest, DecklinkProfileRequest, DecklinkStatusDto,
    DeviceDto, DirListingDto, DisplayDto, FolderDto, FolderListingDto, MarkRequest, MarkerUpdate,
    NdiSubscriptionsDto, NdiSubscriptionsInput, NodeCapacityDto, NodeChecksDto, NodeSettingsDto,
    NodeStatus, OutputConfig, PresetEstimateDto, PresetEstimateRequest, PresetOutputInput,
    RecordingSessionDto, RecordingStatus, RecordingsQuery, SlateSettings, SourceCapabilitiesDto,
    SourceConfig, SourceDto, StartRecordingRequest, StorageVolumeDto, ThumbnailVisibilityRequest,
    UpdateNodeSettingsRequest, UpdateRequest, UpdateStatusDto, VolumeCheckDto, WsEvent,
};
use crate::benchmark;
use crate::capacity::{Capacity, Load, Setup};
use crate::db;
use crate::pipeline::monitor::SourceFormat;
use crate::pipeline::profile::{
    available_encoders, missing_encoder, plan_legs, PathVars, RecordingProfile,
};
use crate::pipeline::slate::{self, LegSlate};
use crate::session;
use crate::sources::manager::{
    apply_marker_update, MarkError, SourceManager, StopOutcome, StopResult,
};
use crate::sources::portal;
use crate::sources::InputSource;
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
        .route("/devices", get(get_devices))
        .route("/displays", get(get_displays))
        .route("/decklink", get(get_decklink))
        .route(
            "/decklink/{card}/profile",
            axum::routing::put(put_decklink_profile),
        )
        .route("/checks", get(get_checks))
        .route("/checks/request", post(post_check_request))
        // Sources — static paths before dynamic {id}
        .route("/sources", get(get_sources))
        .route("/sources/scan", post(post_scan))
        .route("/ndi", get(get_ndi).put(put_ndi))
        .route("/sources/{id}", get(get_source))
        .route(
            "/sources/{id}/thumbnail",
            axum::routing::put(put_source_thumbnail),
        )
        .route(
            "/configured-sources",
            get(get_configured_sources).post(post_configured_source),
        )
        .route(
            "/configured-sources/{id}",
            axum::routing::put(put_configured_source).delete(delete_configured_source),
        )
        .route(
            "/configured-sources/{id}/screen",
            post(post_configured_source_screen),
        )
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
        .route("/benchmarks", get(get_benchmarks).post(post_benchmark))
        .route(
            "/benchmarks/{id}",
            get(get_benchmark).delete(delete_benchmark),
        )
        .route("/benchmarks/{id}/cancel", post(post_cancel_benchmark))
        .route("/capacity", get(get_capacity))
        .route("/capacity/check", post(post_capacity_check))
        .route("/capacity/estimate", post(post_capacity_estimate))
        .route("/thumbnails/{source_id}", get(get_thumbnail))
        .route("/ws", get(ws_handler))
        .route("/ws/thumbnails", get(thumbnails_ws_handler))
        .route("/logs", get(crate::logs::get_logs))
        .route("/ws/logs", get(crate::logs::local_ws))
        .route("/update", get(get_update).post(post_update))
        .route("/update/check", post(post_update_check))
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

fn sources_list(mgr: &SourceManager) -> Vec<SourceDto> {
    mgr.sources()
        .iter()
        .map(|s| source_to_dto(mgr, s.as_ref()))
        .collect()
}

async fn get_sources(State(state): State<Arc<AppState>>) -> Json<Vec<SourceDto>> {
    Json(sources_list(&*state.source_manager.read().await))
}

async fn get_source(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<SourceDto>> {
    let mgr = state.source_manager.read().await;
    let source = mgr
        .get_source(&id)
        .ok_or(ApiError::NotFound("source not found"))?;
    Ok(Json(source_to_dto(&mgr, source)))
}

/// Hide or show a source's thumbnail. The source needn't be there now: an
/// NDI sender that's off stays hidden when it's back.
async fn put_source_thumbnail(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ThumbnailVisibilityRequest>,
) -> ApiResult<Json<()>> {
    let hidden = {
        let mut mgr = state.source_manager.write().await;
        mgr.set_thumbnail_hidden(&id, req.hidden);
        mgr.hidden_thumbnails().clone()
    };
    db::config_json_set(&state.db, db::HIDDEN_THUMBNAILS, &hidden).await?;
    state.emit(&WsEvent::SourcesChanged);
    Ok(Json(()))
}

async fn post_scan(State(state): State<Arc<AppState>>) -> ApiResult<Json<Vec<SourceDto>>> {
    session::rebuild_sources(&state).await?;
    Ok(Json(sources_list(&*state.source_manager.read().await)))
}

async fn get_ndi(State(state): State<Arc<AppState>>) -> Json<NdiSubscriptionsDto> {
    Json(state.source_manager.read().await.ndi_subscriptions())
}

async fn put_ndi(
    State(state): State<Arc<AppState>>,
    Json(mut req): Json<NdiSubscriptionsInput>,
) -> ApiResult<Json<NdiSubscriptionsDto>> {
    let chosen: std::collections::BTreeSet<String> = req
        .chosen
        .iter()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect();
    req.chosen = chosen.into_iter().collect();
    db::ndi_subscriptions_set(&state.db, &req).await?;
    state
        .source_manager
        .write()
        .await
        .set_ndi_subscriptions(req);
    rescan_after(&state, "NDI subscriptions change").await;
    Ok(Json(state.source_manager.read().await.ndi_subscriptions()))
}

async fn get_configured_sources(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<Vec<ConfiguredSourceDto>>> {
    Ok(Json(db::configured_sources_list(&state.db).await?))
}

/// Check a request, and probe a media file so the source knows its format.
/// `id` is the source being replaced, if any.
async fn validated(
    state: &AppState,
    id: Option<&str>,
    mut req: ConfiguredSourceRequest,
) -> ApiResult<ConfiguredSourceRequest> {
    req.name = req.name.trim().to_string();
    // A channel's name goes into its checks below, so it can't be filled in after.
    if req.name.is_empty() && matches!(req.config, SourceConfig::Channel(_)) {
        return Err(ApiError::bad("name is required"));
    }
    let devices = state.source_manager.read().await.devices().clone();
    let configs = db::configured_sources_list(&state.db).await?;
    let others: Vec<_> = configs
        .iter()
        .filter(|o| Some(o.id.as_str()) != id)
        .collect();
    match &mut req.config {
        SourceConfig::Stream(cfg) => {
            crate::sources::stream::validate(cfg, &devices, crate::plugins::has)
                .map_err(ApiError::bad)?;
        }
        SourceConfig::Device(cfg) => {
            crate::sources::device::validate(cfg, &devices).map_err(ApiError::bad)?;
        }
        SourceConfig::Decklink(cfg) => {
            crate::sources::decklink::validate(cfg, &devices, id, &configs)
                .map_err(ApiError::bad)?;
        }
        SourceConfig::Whip(cfg) => {
            crate::sources::whip::validate(cfg, &devices).map_err(ApiError::bad)?;
        }
        SourceConfig::Channel(cfg) => {
            let channels: Vec<_> = others
                .iter()
                .filter_map(|o| match &o.config {
                    SourceConfig::Channel(c) => Some((o.name.as_str(), c)),
                    _ => None,
                })
                .collect();
            crate::sources::channel::validate(cfg, &req.name, &channels, crate::plugins::has)
                .map_err(ApiError::bad)?;
            crate::sources::channel::validate_devices(cfg, &req.name, id, &devices, &configs)
                .map_err(ApiError::bad)?;
        }
        _ => {}
    }
    // The RTSP server's port, while any channel serves RTSP.
    const RTSP: u16 = crate::pipeline::rtsp::RTSP_PORT;
    let ports = listen_ports(&req.config);
    if ports.contains(&RTSP) && others.iter().any(|o| serves_rtsp(&o.config)) {
        return Err(ApiError::bad(format!(
            "port {RTSP} is the node's RTSP server, used by RTSP outputs"
        )));
    }
    if serves_rtsp(&req.config) {
        if let Some(other) = others
            .iter()
            .find(|o| listen_ports(&o.config).contains(&RTSP))
        {
            return Err(ApiError::bad(format!(
                "RTSP outputs are served on port {RTSP}, which {} listens on",
                other.name
            )));
        }
    }
    for port in ports {
        if let Some(other) = others
            .iter()
            .find(|o| listen_ports(&o.config).contains(&port))
        {
            return Err(ApiError::bad(format!(
                "port {port} is already used by {}",
                other.name
            )));
        }
    }
    if let SourceConfig::File(cfg) = &mut req.config {
        cfg.path = cfg.path.trim().to_string();
        cfg.media = Some(super::probe(cfg.path.clone()).await?);
    }
    if req.name.is_empty() {
        req.name = default_name(&req.config);
    }
    Ok(req)
}

/// A name for a source saved without one: what it captures, as the
/// validation above filled it in.
fn default_name(config: &SourceConfig) -> String {
    let name = match config {
        SourceConfig::Device(c) if c.video_device == portal::KEY => "Screen".into(),
        SourceConfig::Device(c) => c.video_device_name.clone(),
        SourceConfig::Decklink(c) => c.device_name.clone(),
        SourceConfig::File(c) => std::path::Path::new(&c.path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        SourceConfig::Stream(c) => reqwest::Url::parse(&c.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| c.url.clone()),
        SourceConfig::Test(_) => "Test pattern".into(),
        SourceConfig::Whip(c) => format!("WHIP :{}", c.port),
        SourceConfig::Channel(_) => String::new(),
    };
    if name.is_empty() {
        "Source".into()
    } else {
        name
    }
}

async fn post_configured_source(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ConfiguredSourceRequest>,
) -> ApiResult<(StatusCode, Json<ConfiguredSourceDto>)> {
    let req = validated(&state, None, req).await?;
    let source = ConfiguredSourceDto {
        id: uuid::Uuid::new_v4().to_string(),
        name: req.name,
        config: req.config,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    db::configured_source_insert(&state.db, &source).await?;
    rescan_after(&state, "create").await;
    Ok((StatusCode::CREATED, Json(source)))
}

async fn put_configured_source(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ConfiguredSourceRequest>,
) -> ApiResult<Json<ConfiguredSourceDto>> {
    const NOT_FOUND: ApiError = ApiError::NotFound("source not found");
    let existing = db::configured_source_get(&state.db, &id)
        .await?
        .ok_or(NOT_FOUND)?;
    let req = validated(&state, Some(&id), req).await?;
    let source = ConfiguredSourceDto {
        name: req.name,
        config: req.config,
        ..existing
    };
    if !db::configured_source_update(&state.db, &source).await? {
        return Err(NOT_FOUND);
    }
    rescan_after(&state, "update").await;
    Ok(Json(source))
}

async fn delete_configured_source(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<StatusCode> {
    if !db::configured_source_delete(&state.db, &id).await? {
        return Err(ApiError::NotFound("source not found"));
    }
    let configs = db::configured_sources_list(&state.db).await?;
    let ids: Vec<&str> = configs.iter().map(|c| c.id.as_str()).collect();
    let devices = state.source_manager.read().await.devices().clone();
    devices.screencasts.retain(&ids);
    let work = state.source_manager.write().await.set_replay(&id, None);
    if let Err(e) = session::run_work(&state, work).await {
        error!(error = %e, "remove a deleted source's replay buffer");
    }
    rescan_after(&state, "delete").await;
    Ok(StatusCode::NO_CONTENT)
}

/// Open the desktop's dialog to pick the screen a portal screen source
/// shows. It opens on the node's own display and may wait minutes for an
/// answer, so this answers at once; the source restarts on the screen picked,
/// or its state says why not.
async fn post_configured_source_screen(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<StatusCode> {
    let source = db::configured_source_get(&state.db, &id)
        .await?
        .ok_or(ApiError::NotFound("source not found"))?;
    if !matches!(&source.config, SourceConfig::Device(cfg) if cfg.video_device == portal::KEY) {
        return Err(ApiError::bad(
            "this source doesn't capture a screen through the portal",
        ));
    }
    let devices = state.source_manager.read().await.devices().clone();
    devices
        .screencasts
        .begin_choice(&id)
        .map_err(ApiError::Conflict)?;
    // A failed source shows that it's waiting for the dialog.
    rescan_after(&state, "screen choice").await;
    tokio::spawn(async move {
        if let Err(e) = portal::choose(&devices.screencasts, &id).await {
            warn!(source = %id, error = %e, "pick a screen");
        }
        rescan_after(&state, "screen choice").await;
    });
    Ok(StatusCode::ACCEPTED)
}

/// The local ports a configured source listens on: a listening stream,
/// WHIP, or a channel's SRT listener outputs.
fn listen_ports(config: &SourceConfig) -> Vec<u16> {
    match config {
        SourceConfig::Stream(cfg) => crate::sources::stream::listen_port(cfg)
            .into_iter()
            .collect(),
        SourceConfig::Whip(cfg) => vec![cfg.port],
        SourceConfig::Channel(cfg) => crate::sources::channel::listen_ports(cfg),
        _ => Vec::new(),
    }
}

/// Whether a configured source is a channel with RTSP outputs.
fn serves_rtsp(config: &SourceConfig) -> bool {
    matches!(config, SourceConfig::Channel(cfg)
        if cfg.outputs.iter().any(|o| matches!(o, OutputConfig::Rtsp { .. })))
}

/// Capture devices on the node, for picking one in a device source.
async fn get_devices(State(state): State<Arc<AppState>>) -> Json<Vec<DeviceDto>> {
    let devices = state.source_manager.read().await.devices().clone();
    Json(devices.list())
}

/// The node's Decklink cards, their sub-devices and what uses them.
async fn get_decklink(State(state): State<Arc<AppState>>) -> ApiResult<Json<DecklinkStatusDto>> {
    let devices = state.source_manager.read().await.devices().clone();
    let configs = db::configured_sources_list(&state.db).await?;
    Ok(Json(crate::sources::decklink::status(&devices, &configs)))
}

/// Set how a card splits its connectors. Everything on the card is rebuilt
/// with it: sources (their fingerprint has the profile) and channels'
/// Decklink outputs, recordings of them included.
async fn put_decklink_profile(
    State(state): State<Arc<AppState>>,
    AxumPath(card): AxumPath<String>,
    Json(req): Json<DecklinkProfileRequest>,
) -> ApiResult<Json<DecklinkStatusDto>> {
    let devices = state.source_manager.read().await.devices().clone();
    let configs = db::configured_sources_list(&state.db).await?;
    if !crate::sources::decklink::status(&devices, &configs)
        .cards
        .iter()
        .any(|c| c.key == card)
    {
        return Err(ApiError::NotFound("no such Decklink card"));
    }
    devices.decklink_profiles.set(&card, req.profile);
    db::config_json_set(
        &state.db,
        db::DECKLINK_PROFILES,
        &devices.decklink_profiles.all(),
    )
    .await?;
    let work = state.source_manager.write().await.reset_decklink_outputs();
    session::run_work(&state, work).await?;
    rescan_after(&state, "Decklink profile change").await;
    Ok(Json(crate::sources::decklink::status(&devices, &configs)))
}

/// The node's screens, for display outputs.
async fn get_displays(State(state): State<Arc<AppState>>) -> ApiResult<Json<Vec<DisplayDto>>> {
    let displays = state.source_manager.read().await.displays().clone();
    // Waits on the window loop.
    Ok(Json(
        tokio::task::spawn_blocking(move || displays.list()).await?,
    ))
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

async fn get_benchmarks(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<Vec<BenchmarkRunDto>>> {
    Ok(Json(db::benchmarks_list(&state.db).await?))
}

async fn get_benchmark(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<BenchmarkRunDto>> {
    db::benchmark_get(&state.db, &id)
        .await?
        .map(Json)
        .ok_or(ApiError::NotFound("benchmark not found"))
}

async fn post_benchmark(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BenchmarkRequest>,
) -> ApiResult<(StatusCode, Json<BenchmarkRunDto>)> {
    Ok((
        StatusCode::CREATED,
        Json(benchmark::start(&state, req).await?),
    ))
}

/// Cancel a running benchmark; answers once it has torn down.
async fn post_cancel_benchmark(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<BenchmarkRunDto>> {
    if !benchmark::cancel(&state, Some(&id), "Cancelled.").await {
        return Err(ApiError::Conflict("that benchmark isn't running"));
    }
    get_benchmark(State(state), AxumPath(id)).await
}

async fn delete_benchmark(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<StatusCode> {
    if benchmark::running_id(&state).as_deref() == Some(id.as_str()) {
        return Err(ApiError::Conflict(
            "cancel the benchmark before deleting it",
        ));
    }
    if !db::benchmark_delete(&state.db, &id).await? {
        return Err(ApiError::NotFound("benchmark not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn get_capacity(State(state): State<Arc<AppState>>) -> ApiResult<Json<NodeCapacityDto>> {
    let runs = db::benchmarks_list(&state.db).await?;
    let capacity = Capacity::from_runs(&runs);
    let running = state.source_manager.read().await.running_load(&[], &[]);
    let load = capacity.load(running.iter());
    let benchmark =
        benchmark::running_id(&state).and_then(|id| runs.into_iter().find(|r| r.id == id));
    Ok(Json(NodeCapacityDto {
        profiles: capacity.profiles(),
        active_feeds: running.feeds.len() as u32,
        active_buffers: running.buffers.len() as u32,
        active_channels: running.channels.len() as u32,
        load: load.load,
        unknown_feeds: load.unknown,
        running: benchmark,
    }))
}

/// Would recording these sources with these outputs (or giving them replay
/// buffers) fit in benchmarked capacity on top of what runs, and in the free
/// space of the volumes they'd write to?
async fn post_capacity_check(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CapacityCheckRequest>,
) -> ApiResult<Json<CapacityCheckDto>> {
    let capacity = Capacity::from_runs(&db::benchmarks_list(&state.db).await?);
    let channel_outputs = req.channel.as_ref().map(|c| &c.outputs[..]);
    let key = Setup::new(&req.outputs, req.replay, channel_outputs).key();
    if let Some(channel) = &req.channel {
        return Ok(Json(
            check_channel(&state, &capacity, channel, &key, &req.source_ids).await,
        ));
    }
    let (active, formats, active_legs) = {
        let mgr = state.source_manager.read().await;
        // A source whose buffer is being changed stops counting as it was.
        let active = mgr.running_load(req.replay.map_or(&[][..], |_| &req.source_ids[..]), &[]);
        let formats: Vec<_> = req
            .source_ids
            .iter()
            .map(|id| mgr.source_format(id))
            .collect();
        (active, formats, mgr.active_leg_files())
    };
    let before = capacity.load(active.iter());
    let after = capacity.load(
        active
            .iter()
            .chain(formats.iter().map(|f| (key.as_str(), *f))),
    );
    if req.replay.is_some() {
        // A buffer keeps a fixed length, so it doesn't fill a volume.
        return Ok(Json(capacity_check(before, after, Vec::new())));
    }

    // What the new legs would write, and where: measured by a benchmark of
    // these outputs where there is one, else estimated from their settings.
    let mut new_writes = Vec::new();
    for (source_id, format) in req.source_ids.iter().zip(&formats) {
        let start = StartRecordingRequest {
            source_id: source_id.clone(),
            preset_id: None,
            preset_name: None,
            outputs: req.outputs.clone(),
            start_at: None,
            slate: None,
        };
        let legs = build_legs(&state, &start).await?;
        let measured = capacity
            .lookup(&key, *format)
            .map(|m| m.output_bytes_per_sec)
            .filter(|rates| rates.len() == legs.len());
        for (i, (path, profile)) in legs.into_iter().enumerate() {
            let rate = measured
                .as_ref()
                .map_or_else(|| profile.estimated_bytes_per_sec(), |rates| rates[i]);
            new_writes.push((path, rate));
        }
    }
    let volumes = tokio::task::spawn_blocking(move || {
        let mut volumes = storage::list_volumes();
        let mut writes = storage::leg_write_rates(&active_legs);
        writes.extend(new_writes.iter().cloned());
        storage::apply_write_rates(&mut volumes, &writes);
        let mut touched: Vec<usize> = new_writes
            .iter()
            .filter_map(|(p, _)| storage::volume_of(p, &volumes))
            .collect();
        touched.sort_unstable();
        touched.dedup();
        touched
            .into_iter()
            .map(|i| {
                let v = &volumes[i];
                VolumeCheckDto {
                    mount_point: v.mount_point.clone(),
                    available_bytes: v.available_bytes,
                    write_bytes_per_sec: v.write_bytes_per_sec,
                    seconds_left: v.seconds_left,
                }
            })
            .collect()
    })
    .await?;

    Ok(Json(capacity_check(before, after, volumes)))
}

/// What one source recorded with these outputs would cost, for each format
/// the node's sources produce. Playout channels aren't recorded, so they
/// don't count as sources.
async fn post_capacity_estimate(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PresetEstimateRequest>,
) -> ApiResult<Json<PresetEstimateDto>> {
    let capacity = Capacity::from_runs(&db::benchmarks_list(&state.db).await?);
    let key = Setup::Record(&req.outputs).key();
    let (formats, running) = {
        let mgr = state.source_manager.read().await;
        let formats: Vec<SourceFormat> = mgr
            .sources()
            .iter()
            .filter(|s| s.playout().is_none())
            .map(|s| mgr.source_format(s.id()))
            .collect();
        (formats, mgr.running_load(&[], &[]))
    };
    Ok(Json(PresetEstimateDto {
        benchmarked: !capacity.is_empty(),
        load: capacity.load(running.iter()).load,
        formats: capacity.per_format(&key, formats),
    }))
}

/// Would running the playout `channel` (its setup's `key`) fit, on top of
/// what runs already but the channels `editing`? Channels write nothing, so
/// no volumes.
async fn check_channel(
    state: &AppState,
    capacity: &Capacity,
    channel: &ChannelConfig,
    key: &str,
    editing: &[String],
) -> CapacityCheckDto {
    let active = state.source_manager.read().await.running_load(&[], editing);
    let f = &channel.format;
    let format = SourceFormat {
        size: Some((f.width, f.height)),
        rate: Some((f.fps_num, f.fps_den)),
        audio: Some((channel.audio_channels, false)),
    };
    let before = capacity.load(active.iter());
    let after = capacity.load(active.iter().chain([(key, format)]));
    capacity_check(before, after, Vec::new())
}

/// The answer to a capacity check: the load `before` and `after` starting,
/// and the `volumes` it would write to.
fn capacity_check(before: Load, after: Load, volumes: Vec<VolumeCheckDto>) -> CapacityCheckDto {
    CapacityCheckDto {
        verdict: after.verdict(),
        load_before: before.load,
        load_after: after.load,
        unknown_feeds: after.unknown,
        estimated: after.estimated,
        volumes,
    }
}

async fn get_thumbnail(
    State(state): State<Arc<AppState>>,
    AxumPath(source_id): AxumPath<String>,
) -> Response {
    let thumbnail = state.source_manager.read().await.thumbnail(&source_id);
    match thumbnail {
        Some(t) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .body(Body::from(t.jpeg))
            .unwrap(),
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from("no thumbnail yet"))
            .unwrap(),
    }
}

async fn ws_handler(State(state): State<Arc<AppState>>, upgrade: WebSocketUpgrade) -> Response {
    let rx = state.node_tx.subscribe();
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

fn source_to_dto(mgr: &SourceManager, s: &dyn InputSource) -> SourceDto {
    SourceDto {
        id: s.id().to_string(),
        display_name: s.display_name().to_string(),
        source_type: s.source_type(),
        connected: mgr.is_monitored(s.id()),
        error: mgr.monitor_error(s.id()),
        timecode: s.timecode(),
        capabilities: capabilities(mgr, s),
        link: mgr.link(s),
        ltc: s.ltc(),
        thumbnail_hidden: mgr.thumbnail_hidden(s.id()),
    }
}

/// What the source says it produces, or else what its monitor negotiated:
/// devices, streams and cards only know their format once connected.
pub(crate) fn capabilities(
    mgr: &SourceManager,
    s: &dyn InputSource,
) -> Option<SourceCapabilitiesDto> {
    s.capabilities().or_else(|| {
        let format = mgr.source_format(s.id());
        let ((max_width, max_height), (fps_num, fps_den)) = (format.size?, format.rate?);
        Some(SourceCapabilitiesDto {
            max_width,
            max_height,
            fps_num,
            fps_den,
            audio_channels: format.audio.map_or(0, |(channels, _)| channels),
        })
    })
}

/// After a configured-source change: the change itself is saved, so a
/// failed rescan is logged rather than failing the request. Open UIs hear
/// about it either way.
async fn rescan_after(state: &Arc<AppState>, change: &str) {
    if let Err(e) = session::rebuild_sources(state).await {
        error!(error = %e, "rebuild sources after {change}");
    }
    state.emit(&WsEvent::SourcesChanged);
}

/// Build `(resolved_path, RecordingProfile)` for every requested leg. Never
/// picks an existing file: `{take}` templates get the first free take number,
/// others the first free `_2`, `_3`, … suffix.
async fn build_legs(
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

    #[test]
    fn a_blank_name_defaults_to_what_is_captured() {
        let file = SourceConfig::File(crate::api::types::FileSourceConfig {
            path: "/media/Camera 1.mov".into(),
            media: None,
        });
        assert_eq!(default_name(&file), "Camera 1");
        let stream = SourceConfig::Stream(
            serde_json::from_value(
                serde_json::json!({ "url": "rtsp://user:pw@10.0.0.5:554/live" }),
            )
            .unwrap(),
        );
        assert_eq!(default_name(&stream), "10.0.0.5");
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
