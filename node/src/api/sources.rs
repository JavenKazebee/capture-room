//! Sources at `/api/v1/node`: what the node captures, the sources configured
//! on it, and the devices, cards and screens to configure them from.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path as AxumPath, State},
    http::{header, StatusCode},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use tracing::{error, warn};

use crate::api::error::{ApiError, ApiResult};
use crate::api::types::{
    ConfiguredSourceDto, ConfiguredSourceRequest, DecklinkProfileRequest, DecklinkStatusDto,
    DeviceDto, DisplayDto, NdiSubscriptionsDto, NdiSubscriptionsInput, OutputConfig,
    SourceCapabilitiesDto, SourceConfig, SourceDto, ThumbnailVisibilityRequest, WsEvent,
};
use crate::db;
use crate::session;
use crate::sources::manager::SourceManager;
use crate::sources::portal;
use crate::sources::InputSource;
use crate::state::AppState;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/devices", get(get_devices))
        .route("/displays", get(get_displays))
        .route("/decklink", get(get_decklink))
        .route(
            "/decklink/{card}/profile",
            axum::routing::put(put_decklink_profile),
        )
        // Static paths before dynamic {id}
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
        .route("/thumbnails/{source_id}", get(get_thumbnail))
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
