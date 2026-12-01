//! GStreamer pipelines. Each source has one always-on [`MonitorPipeline`];
//! everything that consumes it (a recording leg, an output, a replay buffer)
//! runs in its own pipeline fed by the monitor's [`StreamProducer`]s, an
//! appsink fanning out to appsrcs. Not a tee: a tee passes a branch's error
//! back to the source, so one failing leg would stop the monitor and every
//! other leg.
//!
//! Consumers share the monitor's clock and base time. Each appsrc holds
//! 500 ms and drops the oldest when full, so a slow encoder drops frames in
//! its own leg only.

pub mod converted;
pub mod monitor;
pub mod output;
pub mod paths;
pub mod profile;
pub mod recording;
pub mod replay;
pub mod rtsp;
pub mod slate;
pub mod timecode;
pub mod whep;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result};
use gstreamer::{self as gst, glib, prelude::*};
use gstreamer_app as gst_app;
use gstreamer_utils::StreamProducer;
use tokio::sync::watch;
use tracing::warn;

use converted::Feed;
use monitor::MonitorPipeline;

use crate::api::types::ChannelLevelDto;

/// The most recent value a pipeline produced, shared between the GStreamer
/// thread that writes it and the API that reads it. Clones share storage.
#[derive(Debug)]
pub struct Latest<T>(Arc<Mutex<Option<T>>>);

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }
}

impl<T> Clone for Latest<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: Clone> Latest<T> {
    pub fn set(&self, value: T) {
        *self.0.lock().unwrap() = Some(value);
    }

    /// `None` until the first value arrives.
    pub fn get(&self) -> Option<T> {
        self.0.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }
}

/// Latest per-channel audio levels from the `level` element.
pub type AudioMeter = Latest<Vec<ChannelLevelDto>>;
/// Latest thumbnail JPEG.
pub type ThumbnailStore = Latest<Thumbnail>;

/// A thumbnail JPEG, numbered so a client can tell a new one from one it has.
/// Numbers are unique across monitors, so a restarted one never repeats one.
#[derive(Debug, Clone)]
pub struct Thumbnail {
    pub seq: u64,
    pub jpeg: axum::body::Bytes,
}

static NEXT_THUMBNAIL: AtomicU64 = AtomicU64::new(1);
/// Marked whenever any monitor stores a thumbnail, so thumbnail sockets wake
/// for new frames rather than poll.
static THUMBNAILS_CHANGED: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);

impl ThumbnailStore {
    fn store(&self, jpeg: &[u8]) {
        self.set(Thumbnail {
            seq: NEXT_THUMBNAIL.fetch_add(1, Ordering::Relaxed),
            jpeg: axum::body::Bytes::copy_from_slice(jpeg),
        });
        THUMBNAILS_CHANGED.send_replace(());
    }
}

/// Changes whenever any monitor has a new thumbnail.
pub fn thumbnails_changed() -> watch::Receiver<()> {
    THUMBNAILS_CHANGED.subscribe()
}

/// The first error a pipeline posted, kept to show: a pipeline stops after
/// one, so later errors only follow from it. Clones share storage.
#[derive(Debug, Clone, Default)]
pub struct FirstError(Arc<Mutex<Option<String>>>);

impl FirstError {
    /// Keep `err` (see [`describe_error`]) unless one is already kept:
    /// whether it was the first.
    pub fn set(&self, err: &gst::message::Error) -> bool {
        let mut first = self.0.lock().unwrap();
        if first.is_some() {
            return false;
        }
        *first = Some(describe_error(err));
        true
    }

    pub fn get(&self) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

/// Set `pipeline` playing. If it won't, stop it and fail with the error its
/// bus handler kept in `first` (so the handler must be a sync one), or
/// `fallback` when it posted none.
pub(crate) fn start_or_reason(
    pipeline: &gst::Pipeline,
    first: &FirstError,
    fallback: &str,
) -> Result<()> {
    if set_state(pipeline, gst::State::Playing).is_ok() {
        return Ok(());
    }
    let _ = set_state(pipeline, gst::State::Null);
    Err(anyhow::anyhow!(first
        .get()
        .unwrap_or_else(|| fallback.into())))
}

/// GStreamer's streaming errors are a generic "Internal data stream error"
/// with the real reason only in the debug text ("… reason not-negotiated
/// (-4)"); surface it.
pub(crate) fn describe_error(err: &gst::message::Error) -> String {
    let reason = err.debug().and_then(|d| {
        d.split("reason ")
            .nth(1)
            .map(|r| r.split(' ').next().unwrap_or(r).to_string())
    });
    match reason.as_deref() {
        Some("not-negotiated") => format!(
            "{} (not-negotiated: the encoder's output isn't accepted by this container or format)",
            err.error()
        ),
        Some(reason) => format!("{} ({reason})", err.error()),
        None => err.error().to_string(),
    }
}

/// Change `pipeline`'s state on a thread outside the tokio runtime. Some
/// elements run their own runtime and block on it while changing state
/// (`whipserversrc`), which panics — and aborts, across the FFI boundary —
/// on a thread that's already inside one, as ours are.
pub(crate) fn set_state(
    pipeline: &gst::Pipeline,
    state: gst::State,
) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
    if tokio::runtime::Handle::try_current().is_err() {
        return pipeline.set_state(state);
    }
    std::thread::scope(|s| {
        s.spawn(|| pipeline.set_state(state))
            .join()
            .unwrap_or(Err(gst::StateChangeError))
    })
}

/// Keep the SRT library running for the life of the process. The SRT plugin
/// starts it with its first element and shuts it down with its last, and a
/// shutdown racing another element's start (pipelines start on several
/// threads) leaves that one with an invalid socket. Call before building an
/// SRT element.
///
/// It's let go at exit, before the library's own static destructors run:
/// left running, its threads outlive them and the process crashes on the way
/// out. On Windows they run when the DLL unloads, after `ExitProcess` has
/// killed those threads, and abort.
pub(crate) fn hold_srt() {
    let mut held = SRT_HELD.lock().unwrap();
    if held.is_some() {
        return;
    }
    *held = gst::ElementFactory::make("srtsink").build().ok();
    if held.is_some() {
        static RELEASE: std::sync::Once = std::sync::Once::new();
        // Registered after the library loaded, so it runs before its destructors.
        RELEASE.call_once(|| unsafe {
            atexit(release_srt_at_exit);
        });
    }
}

static SRT_HELD: Mutex<Option<gst::Element>> = Mutex::new(None);

// The C runtime's own: the libc crate is a dependency on Unix only.
extern "C" {
    fn atexit(cb: extern "C" fn()) -> std::ffi::c_int;
}

/// Let go of [`hold_srt`]'s hold. `atexit` covers returning from `main`;
/// call this before `std::process::exit`, which on Windows ends the process
/// without running `atexit` handlers.
pub(crate) fn release_srt() {
    if let Ok(mut held) = SRT_HELD.lock() {
        held.take();
    }
}

extern "C" fn release_srt_at_exit() {
    release_srt();
}

pub(crate) fn make_el(factory: &str, name: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .with_context(|| format!("create {factory} (is its GStreamer plugin installed?)"))
}

/// A `videoconvert` or `videoscale` for full-size frames. Both default to one
/// thread, which can't keep up with several 4K feeds; 0 means one per core.
/// Nothing is spent when caps match, since the element is then passthrough.
pub(crate) fn make_video_el(factory: &str, name: &str) -> Result<gst::Element> {
    let el = make_el(factory, name)?;
    el.set_property("n-threads", 0u32);
    Ok(el)
}

/// Set a property from its string form. `set_property_from_str` panics on an
/// unknown property or value, and plugin builds differ between versions and
/// platforms (encoder options, enum nicks), so either is an error instead.
pub(crate) fn set_property(el: &gst::Element, name: &str, value: &str) -> Result<()> {
    let factory = el.factory().map(|f| f.name()).unwrap_or_default();
    let pspec = el
        .find_property(name)
        .with_context(|| format!("{factory} has no `{name}` property"))?;
    let value = glib::Value::deserialize(value, pspec.value_type())
        .map_err(|_| anyhow::anyhow!("{factory} can't set `{name}` to `{value}`"))?;
    el.set_property_from_value(name, &value);
    Ok(())
}

/// A free loopback port for a signaller (`whipserversrc`, `whepserversink`).
pub(crate) fn loopback_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

/// For requests to the node's own signallers on loopback. A system or env
/// proxy would otherwise be sent them.
pub(crate) fn loopback_http() -> &'static reqwest::Client {
    static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build the loopback HTTP client")
    });
    &HTTP
}

pub(crate) fn capsfilter(name: &str, caps: gst::Caps) -> Result<gst::Element> {
    gst::ElementFactory::make("capsfilter")
        .name(name)
        .property("caps", caps)
        .build()
        .with_context(|| format!("create {name}"))
}

/// Set `audioconvert`'s `mix-matrix`: a row of input gains per output
/// channel. It has to be set before the element negotiates.
pub(crate) fn set_mix_matrix(aconv: &gst::Element, rows: &[Vec<f32>]) {
    let matrix = gst::Array::new(
        rows.iter()
            .map(|row| gst::Array::new(row.iter().copied()).to_send_value()),
    );
    aconv.set_property("mix-matrix", matrix);
}

/// `capssetter` relabelling audio as plain numbered channels
/// (`channel-mask` 0), samples untouched. On GStreamer 1.24 `audioconvert`
/// with a mix matrix won't negotiate mask 0 for fewer than 9 channels unless
/// it's also the input's count, so the caps ahead of this leave the mask open.
pub(crate) fn numbered_channels(name: &str) -> Result<gst::Element> {
    gst::ElementFactory::make("capssetter")
        .name(name)
        .property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("channel-mask", gst::Bitmask::new(0))
                .build(),
        )
        .build()
        .with_context(|| format!("create {name}"))
}

/// Link a new request pad of `tee` to `sink`'s static sink pad.
pub(super) fn link_tee(tee: &gst::Element, sink: &gst::Element) -> Result<()> {
    tee.request_pad_simple("src_%u")
        .with_context(|| format!("{} request pad", tee.name()))?
        .link(
            &sink
                .static_pad("sink")
                .with_context(|| format!("{} sink pad", sink.name()))?,
        )
        .with_context(|| format!("link {} → {}", tee.name(), sink.name()))?;
    Ok(())
}

/// An appsrc for a monitor's stream: live, time format, and a leaky 500 ms
/// queue so a slow encoder only drops frames here. Configured at build time
/// because a base source only adopts its format before it starts.
pub(crate) fn consumer(name: &str) -> gst_app::AppSrc {
    let src = gst_app::AppSrc::builder().name(name).build();
    StreamProducer::configure_consumer(&src);
    src
}

/// A pipeline the monitor feeds at two appsrcs (see [`consumer`]): an
/// output's, a recording leg's or a replay buffer's. Dropping it stops the
/// feed, then the pipeline.
pub(crate) struct ConsumerPipeline {
    pub pipeline: gst::Pipeline,
    pub video_src: gst_app::AppSrc,
    pub audio_src: gst_app::AppSrc,
    /// The first error the pipeline hit, as its bus handler keeps it.
    pub error: FirstError,
    /// The connection to the monitor's producers; dropping it stops the feed.
    feed: Option<Feed>,
    /// Frames the shared convert dropped for earlier feeds.
    dropped_before: u64,
}

impl ConsumerPipeline {
    /// A pipeline called `name` and its appsrcs, not yet added to it.
    pub fn new(name: &str) -> Self {
        Self {
            pipeline: gst::Pipeline::with_name(name),
            video_src: consumer("video-src"),
            audio_src: consumer("audio-src"),
            error: FirstError::default(),
            feed: None,
            dropped_before: 0,
        }
    }

    /// Start taking `monitor`'s streams.
    pub fn connect(&mut self, monitor: &MonitorPipeline) -> Result<()> {
        self.connect_as(monitor, None)
    }

    /// [`Self::connect`], taking video already converted to `format`, which
    /// the monitor shares between consumers asking for the same one.
    pub fn connect_as(
        &mut self,
        monitor: &MonitorPipeline,
        format: Option<&'static str>,
    ) -> Result<()> {
        self.disconnect();
        self.feed = Some(monitor.feed_as(format, &self.video_src, &self.audio_src)?);
        Ok(())
    }

    /// Keep the pipeline's first error in [`Self::error`] and call `on_first`
    /// with it. Errors and EOS stay on the bus for whoever waits on it; the
    /// rest is dropped so a long-running pipeline doesn't pile up messages.
    /// Runs on the streaming thread that posted the error, so `on_first`
    /// must not block.
    pub fn watch_errors(
        &self,
        on_first: impl Fn(&gst::message::Error) + Send + Sync + 'static,
    ) -> Result<()> {
        self.watch_errors_and(on_first, |_| {})
    }

    /// [`Self::watch_errors`], also handing `on_element` each element
    /// message's structure.
    pub fn watch_errors_and(
        &self,
        on_first: impl Fn(&gst::message::Error) + Send + Sync + 'static,
        on_element: impl Fn(&gst::StructureRef) + Send + Sync + 'static,
    ) -> Result<()> {
        let first = self.error.clone();
        self.pipeline
            .bus()
            .with_context(|| format!("{} has no bus", self.pipeline.name()))?
            .set_sync_handler(move |_, msg| match msg.view() {
                gst::MessageView::Error(err) => {
                    if first.set(err) {
                        on_first(err);
                    }
                    gst::BusSyncReply::Pass
                }
                gst::MessageView::Eos(_) => gst::BusSyncReply::Pass,
                gst::MessageView::Element(e) => {
                    if let Some(s) = e.structure() {
                        on_element(s);
                    }
                    gst::BusSyncReply::Drop
                }
                _ => gst::BusSyncReply::Drop,
            });
        Ok(())
    }

    /// Link the video appsrc through `before`, a new `videoconvert`, then
    /// `then` (both already in the pipeline), in order: the last element
    /// linked.
    pub fn video_chain(
        &self,
        before: &[&gst::Element],
        then: &[&gst::Element],
    ) -> Result<gst::Element> {
        let convert = [make_video_el("videoconvert", "vconv")?];
        self.chain(self.video_src.upcast_ref(), before, &convert, then, "video")
    }

    /// Link the audio appsrc through `before`, a new `audioconvert →
    /// audioresample` (so `then` can take any format; the `audioconvert` is
    /// `aconv`), then `then` (both already in the pipeline), in order: the
    /// last element linked.
    pub fn audio_chain(
        &self,
        before: &[&gst::Element],
        then: &[&gst::Element],
    ) -> Result<gst::Element> {
        let convert = [
            make_el("audioconvert", "aconv")?,
            make_el("audioresample", "aresample")?,
        ];
        self.chain(self.audio_src.upcast_ref(), before, &convert, then, "audio")
    }

    fn chain(
        &self,
        src: &gst::Element,
        before: &[&gst::Element],
        convert: &[gst::Element],
        then: &[&gst::Element],
        kind: &str,
    ) -> Result<gst::Element> {
        self.pipeline
            .add_many(convert)
            .with_context(|| format!("add {kind} convert"))?;
        let chain: Vec<&gst::Element> = std::iter::once(src)
            .chain(before.iter().copied())
            .chain(convert)
            .chain(then.iter().copied())
            .collect();
        gst::Element::link_many(chain.iter().copied())
            .with_context(|| format!("link {} {kind}", self.pipeline.name()))?;
        Ok(chain[chain.len() - 1].clone())
    }

    pub fn disconnect(&mut self) {
        if let Some(feed) = self.feed.take() {
            self.dropped_before += feed.dropped();
        }
    }

    /// Stop the feed, then the pipeline.
    pub fn stop(&mut self) {
        self.disconnect();
        let _ = set_state(&self.pipeline, gst::State::Null);
    }

    /// Video frames dropped because the appsrc's 500 ms queue overflowed,
    /// or before it by a shared convert that fell behind. Read from the
    /// appsrc, not the `ConsumptionLink`, whose count also includes keyframe
    /// waits.
    pub fn dropped_frames(&self) -> u64 {
        let shared = self.dropped_before + self.feed.as_ref().map_or(0, Feed::dropped);
        self.video_src.property::<u64>("dropped") + shared
    }
}

impl Drop for ConsumerPipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Run `pipeline` on the monitor's `clock` and `base_time`, so forwarded
/// timestamps mean the same running time on both sides.
pub(super) fn share_clock(pipeline: &gst::Pipeline, clock: &gst::Clock, base_time: gst::ClockTime) {
    pipeline.use_clock(Some(clock));
    pipeline.set_base_time(base_time);
    pipeline.set_start_time(gst::ClockTime::NONE);
}

/// Clear the delta-unit flag on everything `vtenc_prores` puts out. Every
/// ProRes frame is a keyframe, but it marks them deltas: left as is, the
/// muxer's keyframe table lists almost none of them and splitmuxsink never
/// finds a frame to split at.
pub(super) fn mark_prores_keyframes(venc: &gst::Element) -> Result<()> {
    venc.static_pad("src")
        .context("encoder src pad")?
        .add_probe(gst::PadProbeType::BUFFER, |_, info| {
            if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_mut() {
                buffer.make_mut().unset_flags(gst::BufferFlags::DELTA_UNIT);
            }
            gst::PadProbeReturn::Ok
        });
    Ok(())
}

/// A 10 s audio queue, so the muxer can hold audio while the video encoder
/// produces its first frames without the appsrc's 500 ms limit dropping it.
pub(super) fn audio_hold_queue() -> Result<gst::Element> {
    gst::ElementFactory::make("queue")
        .name("aq")
        .property("max-size-time", gst::ClockTime::from_seconds(10).nseconds())
        .property("max-size-bytes", 0u32)
        .property("max-size-buffers", 0u32)
        .build()
        .context("create audio queue")
}

/// The end of a PCM chain into qtmux: 24-bit, and an `audiorate`, as qtmux
/// fails on PCM that jumps ("timestamps are drifting"): a file source's
/// loop, a dropout. It fills gaps with silence and trims overlaps, from the
/// first sample on.
pub(super) fn pcm_tail() -> Result<[gst::Element; 2]> {
    let caps = capsfilter(
        "apcm-caps",
        gst::Caps::builder("audio/x-raw")
            .field("format", "S24LE")
            .build(),
    )?;
    let rate = gst::ElementFactory::make("audiorate")
        .name("arate")
        .property("skip-to-first", true)
        .build()
        .context("create audiorate")?;
    Ok([caps, rate])
}

/// The first of `encoders` that `build` succeeds with, logging those that
/// fail. A hardware encoder can be listed and still fail to open (no
/// device, a rate control the driver lacks), so the next is tried.
pub(super) fn first_that_builds<E: Copy + Into<&'static str>, T>(
    encoders: &[E],
    mut build: impl FnMut(E) -> Result<T>,
) -> Result<T> {
    let mut last_err = None;
    for &encoder in encoders {
        match build(encoder) {
            Ok(built) => return Ok(built),
            Err(e) => {
                let name: &'static str = encoder.into();
                warn!(encoder = name, error = %format!("{e:#}"), "encoder unavailable, trying the next");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no encoder available")))
}

/// Delete `path`, logging rather than returning a failure: for files a
/// pipeline leaves behind. One already gone is fine. Whether it was deleted.
pub(super) fn remove_quietly(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            warn!(path = ?path, error = %e, "can't delete file");
            false
        }
    }
}

pub(super) fn handle_level_message(s: &gst::StructureRef, meter: &AudioMeter) {
    use gstreamer::glib;

    let Ok(peak_arr) = s.get::<glib::ValueArray>("peak") else {
        return;
    };
    let Ok(rms_arr) = s.get::<glib::ValueArray>("rms") else {
        return;
    };

    let channels = peak_arr
        .iter()
        .zip(rms_arr.iter())
        .filter_map(|(p, r)| {
            Some(ChannelLevelDto {
                peak_db: p.get::<f64>().ok()?,
                rms_db: r.get::<f64>().ok()?,
            })
        })
        .collect();

    meter.set(channels);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_property_checks_name_and_value() {
        gst::init().unwrap();
        let queue = make_el("queue", "q").unwrap();
        set_property(&queue, "leaky", "downstream").unwrap();
        assert!(set_property(&queue, "nope", "1").is_err());
        assert!(set_property(&queue, "leaky", "sideways").is_err());
    }
}
