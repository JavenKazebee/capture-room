//! Benchmarks and capacity at `/api/v1/node`: measuring what this machine
//! can record, and checking a start against it.

use std::sync::Arc;

use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};

use crate::api::error::{ApiError, ApiResult};
use crate::api::recordings::build_legs;
use crate::api::types::{
    BenchmarkRequest, BenchmarkRunDto, CapacityCheckDto, CapacityCheckRequest, ChannelConfig,
    NodeCapacityDto, PresetEstimateDto, PresetEstimateRequest, StartRecordingRequest,
    VolumeCheckDto,
};
use crate::benchmark;
use crate::capacity::{Capacity, Load, Setup};
use crate::db;
use crate::pipeline::monitor::SourceFormat;
use crate::state::AppState;
use crate::storage;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/benchmarks", get(get_benchmarks).post(post_benchmark))
        .route(
            "/benchmarks/{id}",
            get(get_benchmark).delete(delete_benchmark),
        )
        .route("/benchmarks/{id}/cancel", post(post_cancel_benchmark))
        .route("/capacity", get(get_capacity))
        .route("/capacity/check", post(post_capacity_check))
        .route("/capacity/estimate", post(post_capacity_estimate))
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
