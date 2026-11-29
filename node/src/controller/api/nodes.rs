//! The node list: adding, pairing, approving and removing nodes, and
//! forwarding requests to them.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{any, delete, get, post},
    Json, Router,
};

use crate::api::error::{ApiError, ApiResult};
use crate::api::types::{
    AddNodeRequest, CheckDto, FoundNodeDto, NodeChecksDto, NodeDto, PairingCodeRequest, WsEvent,
};
use crate::controller::{discovery, forward};
use crate::db;
use crate::state::AppState;

use super::with_controller;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/nodes", get(get_nodes).post(post_node))
        .route("/api/v1/nodes/{id}", delete(delete_node))
        .route("/api/v1/nodes/{id}/{*path}", any(forward::forward))
        .route("/api/v1/found-nodes", get(get_found_nodes))
        .route("/api/v1/found-nodes/{id}", delete(delete_found_node))
        .route("/api/v1/found-nodes/{id}/approve", post(post_approve_found))
        .route("/api/v1/pairings/{id}", post(post_pairing))
        .route("/api/v1/reachability/{id}", get(get_reachability))
}

async fn get_nodes(State(state): State<Arc<AppState>>) -> Json<Vec<NodeDto>> {
    let mut dtos = vec![NodeDto {
        url: String::new(),
        healthy: true,
        is_self: true,
        fingerprint: Some(state.fingerprint.clone()),
        unreachable: None,
        status: crate::api::node::local_status(&state).await,
    }];

    if let Some(c) = state.controller.read().await.as_ref() {
        let reg = c.registry.read().await;
        let mut peers: Vec<NodeDto> = reg.all().into_iter().map(NodeDto::from).collect();
        peers.sort_by(|a, b| a.status.name.cmp(&b.status.name));
        dtos.extend(peers);
    }

    Json(dtos)
}

/// Probe a node's ports from this controller: a node can't see its own
/// firewall.
async fn get_reachability(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<CheckDto>>> {
    if id == state.node_id {
        return Ok(Json(vec![crate::checks::own_firewall()]));
    }
    let registry = with_controller(&state, |c| Arc::clone(&c.registry)).await?;
    let url = registry
        .read()
        .await
        .url_of(&id)
        .ok_or(ApiError::NotFound("unknown node"))?;
    let checks: NodeChecksDto = async {
        state
            .peer(reqwest::Method::GET, &format!("{url}/api/v1/node/checks"))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
    .await
    .map_err(|e| ApiError::BadGateway(e.to_string()))?;
    let host = reqwest::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .ok_or(ApiError::BadGateway(format!("no host in {url}")))?;
    Ok(Json(
        crate::checks::probe_ports(&host, &checks.os, &checks.ports).await,
    ))
}

async fn post_node(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AddNodeRequest>,
) -> ApiResult<StatusCode> {
    let ctx = with_controller(&state, |c| c.ctx(&state)).await?;
    discovery::add_by_url(
        &ctx,
        &discovery::https_url(&req.url),
        req.pairing_code.as_deref(),
    )
    .await
    .map_err(adding_error)?
    .ok_or_else(|| ApiError::bad("that address is this node"))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Why adding, approving or pairing a node failed. A 409 asks the UI for
/// the node's pairing code; a 502 is the node not answering.
fn adding_error(e: anyhow::Error) -> ApiError {
    if e.is::<discovery::NeedsPairingCode>() {
        ApiError::Conflict("enter the pairing code from the node's menu bar")
    } else if e.is::<discovery::WrongPairingCode>() || e.is::<discovery::KeyMismatch>() {
        ApiError::bad(e)
    } else {
        ApiError::BadGateway(format!("{e:#}"))
    }
}

/// Nodes that announced themselves and wait to be approved.
async fn get_found_nodes(State(state): State<Arc<AppState>>) -> Json<Vec<FoundNodeDto>> {
    let mut found: Vec<FoundNodeDto> = match state.controller.read().await.as_ref() {
        Some(c) => c
            .registry
            .read()
            .await
            .found
            .values()
            .map(|f| f.dto.clone())
            .collect(),
        None => Vec::new(),
    };
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Json(found)
}

async fn post_approve_found(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<PairingCodeRequest>,
) -> ApiResult<StatusCode> {
    let ctx = with_controller(&state, |c| c.ctx(&state)).await?;
    if !discovery::approve_found(&ctx, &id, req.pairing_code.as_deref())
        .await
        .map_err(adding_error)?
    {
        return Err(ApiError::NotFound("that node isn't waiting to be approved"));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Pair an approved node that refuses this controller's token.
async fn post_pairing(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<PairingCodeRequest>,
) -> ApiResult<StatusCode> {
    let ctx = with_controller(&state, |c| c.ctx(&state)).await?;
    let code = req.pairing_code.unwrap_or_default();
    if !discovery::pair_approved(&ctx, &id, &code)
        .await
        .map_err(adding_error)?
    {
        return Err(ApiError::NotFound("no such node"));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Dismiss a found node until this controller restarts.
async fn delete_found_node(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let registry = with_controller(&state, |c| Arc::clone(&c.registry)).await?;
    if registry.write().await.ignore(&id) {
        state.emit_controller(&WsEvent::NodeUpdated);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_node(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let registry = with_controller(&state, |c| Arc::clone(&c.registry)).await?;
    // Removing the entry also stops its WS relay.
    let removed = registry.write().await.remove(&id).is_some();
    db::node_delete(&state.db, &id).await?;
    if removed {
        state.emit_controller(&WsEvent::NodeRemoved { peer_id: id });
    }
    Ok(StatusCode::NO_CONTENT)
}
