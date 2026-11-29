//! Recording sessions on the [`SourceManager`]: reserving and starting a
//! session's legs, marking it, noting a leg that fails, and taking it out of
//! the active set to stop. Like the rest of the manager, nothing here blocks:
//! see [`super::manager`] for how starts and stops run off its lock.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use chrono::Utc;
use gstreamer::{self as gst, prelude::*};
use tokio::sync::watch;
use tracing::{info, warn};
use uuid::Uuid;

use crate::api::types::{
    MarkRequest, MarkerDto, MarkerUpdate, RecordingSessionDto, RecordingStatus, SessionClockDto,
    StartRecordingRequest,
};
use crate::pipeline::monitor::MonitorPipeline;
use crate::pipeline::profile::RecordingProfile;
use crate::pipeline::recording::{self, OnLegError, OnLegFile, RecordingLeg};
use crate::pipeline::timecode::fps_text;

use super::manager::SourceManager;

/// Resolves to a stopping session's final DTO once its legs have finished.
pub type StopResult = watch::Receiver<Option<RecordingSessionDto>>;

pub(super) struct ActiveSession {
    pub(super) legs: Vec<RecordingLeg>,
    pub(super) dto: RecordingSessionDto,
    /// Legs that have failed while recording (each reports only once).
    pub(super) failed_legs: usize,
    /// What the outputs encode, to count the session against the node's capacity.
    pub(super) outputs_key: String,
    pub(super) started: Instant,
}

impl ActiveSession {
    fn dropped_frames(&self) -> Vec<u64> {
        self.legs.iter().map(RecordingLeg::dropped_frames).collect()
    }

    fn files(&self) -> Vec<Vec<String>> {
        self.legs.iter().map(RecordingLeg::files).collect()
    }

    /// The session's clock, with its first frame once one has arrived.
    fn clock(&self) -> Option<SessionClockDto> {
        let first = self.legs.iter().filter_map(RecordingLeg::first_frame).min();
        self.dto.clock.clone().map(|c| SessionClockDto {
            first_frame_us: first.map(|t| t.useconds()),
            first_frame_utc: first
                .zip(c.utc_offset_us)
                .and_then(|(t, offset)| {
                    chrono::DateTime::from_timestamp_micros(t.useconds() as i64 + offset)
                })
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            ..c
        })
    }
}

/// How far past now a marker's press time may be: the clocks of the browser's
/// controller and this node agree only to within a little.
const MARK_LEEWAY: gst::ClockTime = gst::ClockTime::from_mseconds(500);

/// Why a session couldn't be marked.
#[derive(Debug)]
pub enum MarkError {
    /// It isn't recording here.
    NotActive,
    /// It hasn't recorded a frame yet.
    NotYet,
    /// The time is outside what it has recorded.
    OutOfRange,
}

/// Set what `update` gives of a marker's note and colour.
pub fn apply_marker_update(marker: &mut MarkerDto, update: &MarkerUpdate) {
    if let Some(note) = &update.note {
        marker.note = note.clone();
    }
    if let Some(color) = update.color {
        marker.color = color;
    }
}

/// A synchronized start may be at most this far ahead.
const MAX_START_LEAD: Duration = Duration::from_secs(10);

/// A session taken out of the active set whose legs still have to drain and
/// close their files. The caller runs it on a spawned task.
pub struct StopJob {
    pub legs: Vec<RecordingLeg>,
    pub dto: RecordingSessionDto,
    /// Publish the final DTO here, then call [`SourceManager::finish_stop`].
    pub tx: watch::Sender<Option<RecordingSessionDto>>,
}

/// A recording reserved by [`SourceManager::begin_start_recording`]: no
/// other start takes its source or paths until it's finished.
pub(super) struct Reservation {
    pub(super) source_id: String,
    pub(super) paths: Vec<PathBuf>,
}

/// A recording's legs to start off the lock with [`RecordingStart::run`].
#[must_use]
pub struct RecordingStart {
    monitor: Arc<MonitorPipeline>,
    legs: Vec<(PathBuf, RecordingProfile)>,
    on_error: OnLegError,
    on_file: OnLegFile,
    start_at: Option<gst::ClockTime>,
    utc_offset_us: Option<i64>,
    dto: RecordingSessionDto,
    outputs_key: String,
}

impl RecordingStart {
    /// Start the legs. Blocks.
    pub fn run(self) -> StartedRecording {
        let legs = recording::start_legs(
            &self.monitor,
            &self.dto.id[..8],
            &self.legs,
            &self.on_error,
            &self.on_file,
            self.start_at,
            self.utc_offset_us,
        );
        StartedRecording { start: self, legs }
    }
}

/// For [`SourceManager::finish_start_recording`].
#[must_use]
pub struct StartedRecording {
    start: RecordingStart,
    legs: Result<Vec<RecordingLeg>>,
}

/// A leg that failed while its session ran; applied with [`SourceManager::note_leg_failure`].
pub struct LegFailure {
    pub session_id: String,
    pub path: PathBuf,
    pub error: String,
}

pub struct NotedFailure {
    pub source_id: String,
    pub error: String,
    /// Every leg has now failed, so nothing is being recorded.
    pub all_failed: bool,
}

pub enum StopOutcome {
    /// This call gets to do the work.
    Start(Box<StopJob>),
    /// A stop for this session is already in flight; wait on its result.
    Join(StopResult),
    /// Not active and not stopping. The caller falls back to the DB for an
    /// orphaned row (e.g. after a crash).
    NotFound,
}

impl SourceManager {
    /// Reserve a recording of `req.source_id` with `legs`, one per
    /// `req.outputs`, for [`RecordingStart::run`] to start off the lock and
    /// [`Self::finish_start_recording`] to add. With `req.start_at` on this
    /// node's clock domain, legs begin at the first frame due at or after it;
    /// otherwise now. `utc_offset_us` maps the domain to UTC, for timecode.
    pub fn begin_start_recording(
        &mut self,
        req: &StartRecordingRequest,
        legs: &[(PathBuf, RecordingProfile)],
        utc_offset_us: Option<i64>,
    ) -> Result<RecordingStart> {
        let source_id = req.source_id.as_str();
        let outputs = &req.outputs;
        if self.is_recording(source_id) {
            bail!("source {source_id} already has an active recording");
        }
        let monitor = self
            .monitors
            .get(source_id)
            .ok_or_else(|| anyhow::anyhow!("no monitor running for source {source_id}"))?;
        // Another start may have taken a path since it was picked. Paths are
        // reserved under this lock until the files are open, so the check
        // can't race. Recording into a file truncates it; a failed start
        // deletes it.
        for (path, _) in legs {
            let active = self
                .sessions
                .values()
                .any(|s| s.dto.output_paths.iter().any(|p| Path::new(p) == path))
                || self.reserved.values().any(|r| r.paths.contains(path));
            if active || path.exists() {
                bail!("{} already exists", path.display());
            }
        }

        // A source still on a previous clock (busy when it changed) can't be
        // placed on the shared one.
        let on_node_clock = monitor.clock() == &self.clock;
        let start_at = match req.start_at.as_ref() {
            Some(at) if on_node_clock && at.domain == self.clock_domain => {
                let at = gst::ClockTime::from_useconds(at.time_us);
                let now = self.clock.time().unwrap_or(gst::ClockTime::ZERO);
                if at > now + gst::ClockTime::try_from(MAX_START_LEAD).unwrap() {
                    bail!(
                        "the start time is {:.1} s away; at most {} s ahead is allowed",
                        (at - now).seconds_f64(),
                        MAX_START_LEAD.as_secs()
                    );
                }
                if at < now {
                    warn!(source = source_id, late = %(now - at), "synchronized start arrived late");
                }
                Some(at)
            }
            Some(at) => {
                warn!(
                    source = source_id,
                    wanted = %at.domain,
                    have = %self.clock_domain,
                    on_node_clock,
                    "not on the requested clock; starting now"
                );
                None
            }
            None => None,
        };
        // Off the node clock, this machine's own wall clock maps it.
        let utc_offset_us = on_node_clock
            .then_some(utc_offset_us)
            .flatten()
            .or_else(|| crate::clock::local_utc_offset_us(monitor.clock()));
        let session_clock = on_node_clock.then(|| SessionClockDto {
            domain: self.clock_domain.clone(),
            start_at_us: start_at.map(|t| t.useconds()),
            first_frame_us: None,
            utc_offset_us,
            first_frame_utc: None,
        });

        let id = Uuid::new_v4().to_string();
        let failures = self.leg_failures.clone();
        let session_id = id.clone();
        let on_error: OnLegError = Arc::new(move |path, error| {
            let _ = failures.send(LegFailure {
                session_id: session_id.clone(),
                path: path.to_path_buf(),
                error,
            });
        });
        let files_tx = self.leg_files.clone();
        let files_session = id.clone();
        let on_file: OnLegFile = Arc::new(move || {
            let _ = files_tx.send(files_session.clone());
        });

        let dto = RecordingSessionDto {
            id,
            source_id: source_id.to_string(),
            preset_id: req.preset_id.clone().unwrap_or_default(),
            source_name: self
                .get_source(source_id)
                .map(|s| s.display_name().to_string()),
            preset_name: req.preset_name.clone(),
            started_at: Utc::now().to_rfc3339(),
            stopped_at: None,
            outputs: outputs
                .iter()
                .zip(legs)
                .map(|(o, (_, profile))| profile.session_output(&o.name, o.preview))
                .collect(),
            output_paths: legs.iter().map(|(p, _)| p.display().to_string()).collect(),
            dropped_frames: vec![0; legs.len()],
            files: Vec::new(),
            status: RecordingStatus::Active,
            error_message: None,
            clock: session_clock,
            markers: Vec::new(),
        };
        self.reserved.insert(
            dto.id.clone(),
            Reservation {
                source_id: source_id.to_string(),
                paths: legs.iter().map(|(p, _)| p.clone()).collect(),
            },
        );
        Ok(RecordingStart {
            monitor: Arc::clone(monitor),
            legs: legs.to_vec(),
            on_error,
            on_file,
            start_at,
            utc_offset_us,
            dto,
            outputs_key: crate::capacity::outputs_key(outputs),
        })
    }

    /// Add a recording whose legs have started, and release its reservation.
    /// If its source's monitor was replaced meanwhile, nothing would feed
    /// them: the legs come back with the error, to discard off the lock.
    pub fn finish_start_recording(
        &mut self,
        started: StartedRecording,
    ) -> Result<RecordingSessionDto, (anyhow::Error, Vec<RecordingLeg>)> {
        let StartedRecording { start, legs } = started;
        self.reserved.remove(&start.dto.id);
        let legs = legs.map_err(|e| (e, Vec::new()))?;
        let source_id = start.dto.source_id.clone();
        if !self.is_current(&source_id, &start.monitor) {
            return Err((
                anyhow::anyhow!("source {source_id} restarted while its recording started"),
                legs,
            ));
        }
        let dto = RecordingSessionDto {
            files: legs.iter().map(RecordingLeg::files).collect(),
            ..start.dto
        };
        info!(
            id = %dto.id,
            source = %source_id,
            legs = legs.len(),
            start_at = ?start.start_at,
            "recording started"
        );
        self.sessions.insert(
            dto.id.clone(),
            ActiveSession {
                legs,
                dto: dto.clone(),
                failed_legs: 0,
                outputs_key: start.outputs_key,
                started: Instant::now(),
            },
        );
        Ok(dto)
    }

    /// Active sessions, with their live dropped-frame counts.
    pub fn active_sessions(&self) -> Vec<RecordingSessionDto> {
        self.sessions
            .keys()
            .filter_map(|id| self.active_session(id))
            .collect()
    }

    /// Every active leg's files and how long its session has recorded.
    pub fn active_leg_files(&self) -> Vec<(Vec<String>, Duration)> {
        self.sessions
            .values()
            .flat_map(|s| s.legs.iter().map(|leg| (leg.files(), s.started.elapsed())))
            .collect()
    }

    /// Mark an active session at `at` (its clock's time) when that's on the
    /// session's clock, otherwise now on its monitor's clock. The marker
    /// carries the timecode the session's files have at that moment.
    pub fn mark_session(
        &mut self,
        session_id: &str,
        req: &MarkRequest,
    ) -> std::result::Result<(RecordingSessionDto, MarkerDto), MarkError> {
        let session = self.sessions.get(session_id).ok_or(MarkError::NotActive)?;
        let monitor_clock = self
            .monitors
            .get(&session.dto.source_id)
            .map(|m| m.clock().clone())
            .ok_or(MarkError::NotActive)?;
        let domain = session.dto.clock.as_ref().map(|c| c.domain.as_str());
        let now = monitor_clock.time().ok_or(MarkError::NotYet)?;
        let at = match &req.at {
            Some(at) if Some(at.domain.as_str()) == domain => {
                gst::ClockTime::from_useconds(at.time_us)
            }
            _ => now,
        };
        let first = session
            .legs
            .iter()
            .filter_map(RecordingLeg::first_frame)
            .min()
            .ok_or(MarkError::NotYet)?;
        // A press is at most a round trip old; one from the future or from
        // before the recording is for another take.
        if at < first || at > now + MARK_LEEWAY {
            return Err(MarkError::OutOfRange);
        }
        let tc = session.legs.iter().find_map(|leg| leg.timecode_at(at));
        let marker = MarkerDto {
            id: Uuid::new_v4().to_string(),
            press_id: req.press_id.clone(),
            at_us: at.useconds() as i64,
            fps: tc.as_ref().map(|tc| fps_text(tc.fps())),
            timecode: tc.map(|tc| tc.to_string()),
            note: req.note.clone().unwrap_or_default(),
            color: req.color.unwrap_or_default(),
            created_at: Utc::now().to_rfc3339(),
        };
        let session = self.sessions.get_mut(session_id).expect("looked up above");
        let markers = &mut session.dto.markers;
        let i = markers.partition_point(|m| m.at_us <= marker.at_us);
        markers.insert(i, marker.clone());
        Ok((
            self.active_session(session_id).expect("still active"),
            marker,
        ))
    }

    /// Change an active session's marker; `None` if it has no such marker.
    pub fn update_active_marker(
        &mut self,
        session_id: &str,
        marker_id: &str,
        update: &MarkerUpdate,
    ) -> Option<(RecordingSessionDto, MarkerDto)> {
        let session = self.sessions.get_mut(session_id)?;
        let marker = session.dto.markers.iter_mut().find(|m| m.id == marker_id)?;
        apply_marker_update(marker, update);
        let marker = marker.clone();
        Some((self.active_session(session_id)?, marker))
    }

    /// Remove an active session's marker; `None` if it has no such marker.
    pub fn delete_active_marker(
        &mut self,
        session_id: &str,
        marker_id: &str,
    ) -> Option<RecordingSessionDto> {
        let markers = &mut self.sessions.get_mut(session_id)?.dto.markers;
        let i = markers.iter().position(|m| m.id == marker_id)?;
        markers.remove(i);
        self.active_session(session_id)
    }

    fn active_session(&self, session_id: &str) -> Option<RecordingSessionDto> {
        let s = self.sessions.get(session_id)?;
        Some(RecordingSessionDto {
            dropped_frames: s.dropped_frames(),
            files: s.files(),
            clock: s.clock(),
            ..s.dto.clone()
        })
    }

    /// Take a session out of the active set and hand back the detach work.
    ///
    /// Run the job (and the persist/notify after it) on a spawned task, not
    /// inline in the HTTP handler: a dropped handler future (client disconnect)
    /// cancels detach mid-flight, orphaning a branch that keeps recording and
    /// that no later stop can reach. A second call while the first runs gets
    /// `StopOutcome::Join` on the same result.
    pub fn begin_stop_recording(&mut self, session_id: &str) -> StopOutcome {
        if let Some(job) = self.take_session(session_id) {
            StopOutcome::Start(Box::new(job))
        } else if let Some(rx) = self.stopping.get(session_id) {
            StopOutcome::Join(rx.clone())
        } else {
            StopOutcome::NotFound
        }
    }

    /// Record a leg failure on its running session; its other legs keep
    /// recording. `None` if the session is no longer active.
    pub fn note_leg_failure(&mut self, failure: &LegFailure) -> Option<NotedFailure> {
        let session = self.sessions.get_mut(&failure.session_id)?;
        session.failed_legs += 1;
        let msg = format!("{}: {}", failure.path.display(), failure.error);
        let error = match session.dto.error_message.take() {
            Some(prev) => format!("{prev}; {msg}"),
            None => msg,
        };
        session.dto.error_message = Some(error.clone());
        Some(NotedFailure {
            source_id: session.dto.source_id.clone(),
            error,
            all_failed: session.failed_legs >= session.legs.len(),
        })
    }

    /// Clear the "stopping" marker once a [`StopJob`] has published its result.
    pub fn finish_stop(&mut self, session_id: &str) {
        self.stopping.remove(session_id);
    }

    pub(super) fn take_session(&mut self, session_id: &str) -> Option<StopJob> {
        let session = self.sessions.remove(session_id)?;
        // Nothing is fed to the legs once they're stopping, so this is final.
        let dto = RecordingSessionDto {
            dropped_frames: session.dropped_frames(),
            files: session.files(),
            clock: session.clock(),
            ..session.dto
        };
        let legs = session.legs;
        let (tx, rx) = watch::channel(None);
        self.stopping.insert(session_id.to_string(), rx);
        Some(StopJob { legs, dto, tx })
    }
}
