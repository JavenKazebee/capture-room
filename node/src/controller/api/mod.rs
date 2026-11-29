//! Controller-facing routes, mounted on every instance — on a plain node
//! `/nodes` simply lists itself, so the UI works the same either way. This
//! module has the promotion toggle, the controller's clock and the merged
//! event stream; [`nodes`] the node list and request forwarding, [`presets`]
//! presets and the Record layout (source order and tags), [`schedules`]
//! schedules.

mod nodes;
mod presets;
mod schedules;

use std::sync::Arc;

use axum::{
    extract::{ws::WebSocketUpgrade, State},
    response::Response,
    routing::{get, put},
    Json, Router,
};

use crate::api::error::{ApiError, ApiResult};
use crate::api::types::{ClockMode, ControllerClockDto, ControllerToggleRequest, WsEvent};
use crate::controller::{clock_mode, Controller, CLOCK_MODE_KEY, CONFIG_KEY};
use crate::db;
use crate::state::AppState;
use crate::ws;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/controller", put(put_controller))
        .route(
            "/api/v1/controller/clock",
            get(get_controller_clock).put(put_controller_clock),
        )
        .route("/ws", get(ws_handler))
        .route("/ws/thumbnails", get(thumbnails_ws_handler))
        .route("/ws/logs", get(crate::logs::relay_ws))
        .merge(nodes::router())
        .merge(presets::router())
        .merge(schedules::router())
}

pub(super) const NOT_CONTROLLER: ApiError =
    ApiError::Conflict("this node is not acting as a controller");

/// `f` of this node's controller, or a conflict if it isn't acting as one.
pub(super) async fn with_controller<T>(
    state: &AppState,
    f: impl FnOnce(&Controller) -> T,
) -> ApiResult<T> {
    state
        .controller
        .read()
        .await
        .as_ref()
        .map(f)
        .ok_or(NOT_CONTROLLER)
}

async fn put_controller(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ControllerToggleRequest>,
) -> ApiResult<Json<ControllerToggleRequest>> {
    db::config_set(&state.db, CONFIG_KEY, &req.enabled.to_string()).await?;
    if req.enabled {
        Controller::enable(&state).await?;
    } else {
        Controller::disable(&state).await;
    }
    Ok(Json(req))
}

async fn controller_clock(state: &AppState) -> ApiResult<ControllerClockDto> {
    let serving = with_controller(state, Controller::serves_clock).await?;
    Ok(ControllerClockDto {
        mode: clock_mode(state).await?,
        port: state.clock_port,
        serving,
    })
}

async fn get_controller_clock(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ControllerClockDto>> {
    Ok(Json(controller_clock(&state).await?))
}

/// Change how this controller's nodes keep time. Nodes get the new mode with
/// their next health check.
async fn put_controller_clock(
    State(state): State<Arc<AppState>>,
    Json(mode): Json<ClockMode>,
) -> ApiResult<Json<ControllerClockDto>> {
    if !state.is_controller().await {
        return Err(NOT_CONTROLLER);
    }
    let json = serde_json::to_string(&mode).map_err(anyhow::Error::from)?;
    db::config_set(&state.db, CLOCK_MODE_KEY, &json).await?;
    state.clock.set_own_mode(Some(mode));
    state.emit(&WsEvent::NodeUpdated);
    Ok(Json(controller_clock(&state).await?))
}

async fn ws_handler(State(state): State<Arc<AppState>>, upgrade: WebSocketUpgrade) -> Response {
    let rx = state.subscribe(true);
    let token_changed = state.access_token.subscribe();
    upgrade.on_upgrade(move |socket| ws::handle(socket, rx, token_changed))
}

/// This node's thumbnails and, while a controller, its peers'.
async fn thumbnails_ws_handler(
    State(state): State<Arc<AppState>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade.on_upgrade(move |socket| crate::thumbnails::serve(socket, state, true))
}
