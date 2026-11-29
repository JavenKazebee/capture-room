//! Presets and the Record layout (source order and tags). Presets live on
//! whichever instance the UI talks to. Nodes never store them: starting a
//! recording sends the preset's outputs inline.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post, put},
    Json, Router,
};

use crate::api::error::{ApiError, ApiResult};
use crate::api::types::{
    PresetCreateRequest, PresetDto, PresetOutputInput, RecordLayoutDto, RecordOrderRequest,
    ScheduleAction, SlateSettings, SourceTagsRequest, WsEvent,
};
use crate::db;
use crate::pipeline::profile::{plan_legs, unknown_token};
use crate::pipeline::{recording, slate};
use crate::state::AppState;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/presets", get(get_presets).post(post_preset))
        .route(
            "/api/v1/presets/{id}",
            put(put_preset).delete(delete_preset),
        )
        .route("/api/v1/presets/{id}/default", post(post_preset_default))
        .route("/api/v1/record-layout", get(get_record_layout))
        .route("/api/v1/record-layout/order", put(put_record_order))
        .route("/api/v1/record-layout/tags", post(post_source_tags))
}

const PRESET_NOT_FOUND: ApiError = ApiError::NotFound("preset not found");
const PRESET_NAME_TAKEN: ApiError =
    ApiError::Conflict("another preset already has that name (names ignore case)");

/// A preset's name, trimmed; the database keeps them unique ignoring case.
fn preset_name(name: &str) -> ApiResult<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ApiError::bad("name the preset"));
    }
    Ok(name.to_string())
}

fn name_taken(e: anyhow::Error) -> ApiError {
    if db::is_unique_violation(&e) {
        PRESET_NAME_TAKEN
    } else {
        e.into()
    }
}

async fn get_presets(State(state): State<Arc<AppState>>) -> ApiResult<Json<Vec<PresetDto>>> {
    Ok(Json(db::presets_list(&state.db).await?))
}

async fn post_preset(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PresetCreateRequest>,
) -> ApiResult<(StatusCode, Json<PresetDto>)> {
    let name = preset_name(&req.name)?;
    let outputs = validate_outputs(req.outputs)?;
    let slate = validate_slate(req.slate)?;
    let now = chrono::Utc::now().to_rfc3339();
    let id = uuid::Uuid::new_v4().to_string();
    let preset = PresetDto {
        outputs,
        id,
        name,
        created_at: now.clone(),
        updated_at: now,
        is_default: false,
        slate,
    };
    db::preset_insert(&state.db, &preset)
        .await
        .map_err(name_taken)?;
    Ok((StatusCode::CREATED, Json(preset)))
}

async fn put_preset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<PresetCreateRequest>,
) -> ApiResult<Json<PresetDto>> {
    let name = preset_name(&req.name)?;
    let outputs = validate_outputs(req.outputs)?;
    let slate = validate_slate(req.slate)?;
    let now = chrono::Utc::now().to_rfc3339();
    let preset = db::preset_update(&state.db, &id, &name, &now, outputs, slate.as_ref())
        .await
        .map_err(name_taken)?
        .ok_or(PRESET_NOT_FOUND)?;
    Ok(Json(preset))
}

async fn delete_preset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    // A schedule names its preset and would fail when it next runs, out of
    // sight: it has to be changed first.
    let schedules = db::schedules_list(&state.db).await?;
    if schedules.iter().any(|s| {
        s.actions
            .iter()
            .any(|a| matches!(a, ScheduleAction::Record { preset_id, .. } if *preset_id == id))
    }) {
        return Err(ApiError::Conflict(
            "a schedule records with this preset: pick another preset in it first",
        ));
    }
    match db::preset_delete(&state.db, &id).await? {
        db::PresetDelete::Deleted => Ok(StatusCode::NO_CONTENT),
        db::PresetDelete::NotFound => Err(PRESET_NOT_FOUND),
        db::PresetDelete::Last => Err(ApiError::Conflict(
            "the last preset can't be deleted: there must be one to record with",
        )),
    }
}

/// Make a preset the default. Answers with every preset, since two changed.
async fn post_preset_default(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<PresetDto>>> {
    if !db::preset_set_default(&state.db, &id).await? {
        return Err(PRESET_NOT_FOUND);
    }
    Ok(Json(db::presets_list(&state.db).await?))
}

async fn get_record_layout(State(state): State<Arc<AppState>>) -> ApiResult<Json<RecordLayoutDto>> {
    Ok(Json(db::record_layout(&state.db).await?))
}

async fn put_record_order(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RecordOrderRequest>,
) -> ApiResult<Json<RecordLayoutDto>> {
    db::record_order_set(&state.db, &req.order).await?;
    record_layout_changed(&state).await
}

async fn post_source_tags(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SourceTagsRequest>,
) -> ApiResult<Json<RecordLayoutDto>> {
    let add = tag_names(req.add)?;
    let remove = tag_names(req.remove)?;
    db::source_tags_change(&state.db, &req.sources, &add, &remove).await?;
    record_layout_changed(&state).await
}

/// Tell every client, so other operators' grids follow, and answer with the
/// new layout.
async fn record_layout_changed(state: &AppState) -> ApiResult<Json<RecordLayoutDto>> {
    state.emit_controller(&WsEvent::RecordLayoutUpdated);
    Ok(Json(db::record_layout(&state.db).await?))
}

const TAG_MAX_CHARS: usize = 40;

fn tag_names(tags: Vec<String>) -> ApiResult<Vec<String>> {
    tags.into_iter()
        .map(|t| {
            let t = t.trim();
            if t.is_empty() {
                Err(ApiError::bad("a tag needs a name"))
            } else if t.chars().count() > TAG_MAX_CHARS {
                Err(ApiError::bad(format!(
                    "a tag can be at most {TAG_MAX_CHARS} characters"
                )))
            } else {
                Ok(t.to_string())
            }
        })
        .collect()
}

/// Store blank resolution/framerate as `None` ("match the source") and reject
/// outputs a recording couldn't start with. Each leg's pipeline is built (not
/// started), which catches a codec its container can't carry.
fn validate_outputs(mut outputs: Vec<PresetOutputInput>) -> ApiResult<Vec<PresetOutputInput>> {
    fn blank_to_none(v: Option<String>) -> Option<String> {
        v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }
    for output in &mut outputs {
        output.resolution = blank_to_none(output.resolution.take());
        output.framerate = blank_to_none(output.framerate.take());
        if let Some(token) = unknown_token(&output.path_template) {
            return Err(ApiError::bad(format!(
                "{token} isn't a path template token"
            )));
        }
    }
    let legs = plan_legs(&outputs, None).map_err(ApiError::bad)?;
    recording::check_legs(&legs).map_err(ApiError::bad)?;
    Ok(outputs)
}

fn validate_slate(slate: Option<SlateSettings>) -> ApiResult<Option<SlateSettings>> {
    let Some(mut slate) = slate else {
        return Ok(None);
    };
    slate.title = slate.title.trim().to_string();
    slate::check(&slate).map_err(ApiError::bad)?;
    Ok(Some(slate))
}
