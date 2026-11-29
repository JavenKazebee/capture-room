//! WHEP output: a channel's program over WebRTC. Each output runs a
//! `whepserversink` whose signaller listens on its own localhost port; the
//! API proxies `/whep/<path>` to it (`api::whep`), so every channel shares
//! one address and cross-origin pages can connect. Media is encoded per
//! viewer and goes over ICE.
//!
//! Each viewer costs a full encode (x264 where there's no hardware encoder
//! `webrtcsink` can drive, as on macOS), so an output takes at most
//! [`MAX_VIEWERS`] at once. The resolution stays the program's: these are
//! real outputs that players on the network take, not just previews.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result};
use gstreamer::{self as gst, glib, prelude::*};

use super::make_el;
use super::monitor::MonitorPipeline;
use super::output::{count_receivers, OutputPipeline, OutputSink, PipelineOutput, RunningOutput};

/// Elements a WHEP output needs.
pub const WHEP_ELEMENTS: &[&str] = &["whepserversink", "webrtcbin", "nicesink", "opusenc"];

/// Viewers one output takes at once: a few people checking the program in
/// browsers, without every one costing a CPU encode.
pub const MAX_VIEWERS: u32 = 4;

struct Mount {
    port: u16,
    viewers: Arc<AtomicU32>,
}

/// Mount path → its signaller's local port and viewer count.
static MOUNTS: LazyLock<Mutex<HashMap<String, Mount>>> = LazyLock::new(Mutex::default);

/// The local port serving mount path `path` (like `/main`).
pub fn port(path: &str) -> Option<u16> {
    MOUNTS.lock().unwrap().get(path).map(|m| m.port)
}

/// Whether the output at `path` has [`MAX_VIEWERS`] already.
pub fn full(path: &str) -> bool {
    MOUNTS
        .lock()
        .unwrap()
        .get(path)
        .is_some_and(|m| m.viewers.load(Ordering::Relaxed) >= MAX_VIEWERS)
}

/// Rank encoders `webrtcsink` can't drive NONE so it doesn't pick them, and
/// others create them by name. VideoToolbox fails its negotiation;
/// `webrtcsink` can't set AMF's or Media Foundation's bitrate per viewer,
/// and amfh264enc would otherwise beat x264enc (same rank, sorted by name).
/// It drives `nvh264enc`/`nvh265enc` (PRIMARY + 1) and `qsvh264enc` (PRIMARY
/// on Windows) by name, but not `qsvh265enc` or the `*device<N>enc` a second
/// GPU registers. VA-API encoders
/// register at NONE, but `webrtcsink` drives them (bitrate per viewer
/// included), so they're ranked above x264enc. Call before
/// registering the WebRTC plugin, which lists encoders once.
pub fn hide_unsupported_encoders() {
    let unsupported = [
        "vtenc_",
        "amfh26",
        "mfh26",
        "nvh264device",
        "nvh265device",
        "qsvh264device",
        "qsvh265",
    ];
    for factory in gst::ElementFactory::factories_with_type(
        gst::ElementFactoryType::VIDEO_ENCODER,
        gst::Rank::NONE,
    ) {
        if unsupported.iter().any(|p| factory.name().starts_with(p)) {
            factory.set_rank(gst::Rank::NONE);
        }
    }
    if let Some(factory) = gst::ElementFactory::find("vah264enc") {
        factory.set_rank(gst::Rank::PRIMARY + 1);
    }
}

/// Served at `/whep<path>` on the node's API port.
pub struct WhepOutput {
    pub path: String,
    pub bitrate_kbps: u32,
}

impl OutputSink for WhepOutput {
    fn label(&self) -> String {
        format!("WHEP {}", self.path)
    }

    fn start(&self, monitor: &Arc<MonitorPipeline>) -> Result<Box<dyn RunningOutput>> {
        if port(&self.path).is_some() {
            anyhow::bail!("another channel serves {} over WHEP", self.path);
        }
        let port = super::loopback_port().context("find a port for WHEP")?;
        let pipeline = self.build(port)?;
        let viewers = pipeline.receivers.clone().context("WHEP viewer count")?;
        let output = PipelineOutput::start(monitor, self.label(), pipeline)?;
        MOUNTS
            .lock()
            .unwrap()
            .insert(self.path.clone(), Mount { port, viewers });
        Ok(Box::new(WhepMount {
            output,
            path: self.path.clone(),
        }))
    }
}

impl WhepOutput {
    fn build(&self, port: u16) -> Result<OutputPipeline> {
        let mut output = OutputPipeline::new(&format!("output-whep-{}", self.path))?;
        let consumer = &output.consumer;
        // Opus in browsers is stereo: a wider program is mixed down.
        let stereo = super::capsfilter(
            "stereo",
            gst::Caps::builder("audio/x-raw")
                .field("channels", 2)
                .build(),
        )?;
        let sink = make_el("whepserversink", "whep")?;
        // H.264 first (every browser has it), VP8 for players without it.
        let video_caps: gst::Caps = "video/x-h264; video/x-vp8"
            .parse()
            .context("WHEP video caps")?;
        sink.set_property("video-caps", video_caps);
        let bitrate = self.bitrate_kbps.saturating_mul(1000);
        sink.set_property("max-bitrate", bitrate);
        sink.set_property("start-bitrate", bitrate.min(2_000_000));
        // A LAN output: no STUN server to ask.
        sink.set_property("stun-server", None::<String>);
        let signaller = sink.property::<glib::Object>("signaller");
        signaller.set_property("host-addr", format!("http://127.0.0.1:{port}"));
        signaller.set_property("stun-server", None::<String>);

        let receivers = count_receivers(&sink, "consumer-added", "consumer-removed");

        consumer
            .pipeline
            .add_many([&stereo, &sink])
            .context("add WHEP output")?;
        let video_pad = sink
            .request_pad_simple("video_%u")
            .context("WHEP video pad")?;
        let audio_pad = sink
            .request_pad_simple("audio_%u")
            .context("WHEP audio pad")?;
        consumer
            .video_chain(&[], &[])?
            .static_pad("src")
            .context("videoconvert src pad")?
            .link(&video_pad)
            .context("link WHEP video → sink")?;
        consumer
            .audio_chain(&[], &[&stereo])?
            .static_pad("src")
            .context("stereo src pad")?
            .link(&audio_pad)
            .context("link WHEP audio → sink")?;
        output.receivers = Some(receivers);
        Ok(output)
    }
}

struct WhepMount {
    output: PipelineOutput,
    path: String,
}

impl RunningOutput for WhepMount {
    fn error(&self) -> Option<String> {
        self.output.error()
    }

    fn receivers(&self) -> Option<u32> {
        self.output.receivers()
    }

    fn dropped_frames(&self) -> Option<u64> {
        self.output.dropped_frames()
    }
}

impl Drop for WhepMount {
    fn drop(&mut self) {
        MOUNTS.lock().unwrap().remove(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::api::types::{ChannelConfig, MonitorSettingsDto, VideoFormat};
    use crate::pipeline::output::OutputLeg;
    use crate::sources::channel::ChannelSource;

    /// Change state off the runtime: the WebRTC elements block on their own.
    fn off_runtime(p: &gst::Pipeline, state: gst::State) {
        crate::pipeline::set_state(p, state).unwrap();
    }

    /// A viewer (`whepclientsrc`) watches a 5.1 channel (mixed down to
    /// stereo) through the API's `/whep` route; the output counts it, and
    /// is gone once stopped.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "real-time (~10 s); run with --ignored"]
    async fn viewer_receives_through_the_api() {
        gst::init().unwrap();
        hide_unsupported_encoders();
        gstrswebrtc::plugin_register_static().unwrap();
        let channel = ChannelSource::new(
            "c".into(),
            "c".into(),
            ChannelConfig {
                format: VideoFormat {
                    width: 640,
                    height: 360,
                    fps_num: 30,
                    fps_den: 1,
                },
                audio_channels: 6,
                outputs: vec![],
            },
        );
        let mon = Arc::new(
            MonitorPipeline::new(
                &channel,
                &MonitorSettingsDto::default(),
                &gst::SystemClock::obtain(),
            )
            .unwrap(),
        );
        let leg = OutputLeg::start(
            &mon,
            &WhepOutput {
                path: "/whep-test".into(),
                bitrate_kbps: 2000,
            },
        )
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, crate::api::whep::router::<()>()).await });

        // Answers once the signaller is up (it starts with the stream).
        let endpoint = format!("http://127.0.0.1:{api}/whep/whep-test");
        let http = crate::pipeline::loopback_http();
        let mut ready = false;
        for _ in 0..50 {
            let resp = http
                .request(reqwest::Method::OPTIONS, &endpoint)
                .send()
                .await;
            if resp.is_ok_and(|r| r.status().is_success()) {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(ready, "the endpoint answers");

        let viewer = gst::Pipeline::new();
        let src = make_el("whepclientsrc", "src").unwrap();
        src.property::<glib::Object>("signaller")
            .set_property("whep-endpoint", &endpoint);
        src.set_property("stun-server", None::<String>);
        viewer.add(&src).unwrap();
        let frames = Arc::new(AtomicU32::new(0));
        let audio = Arc::new(AtomicU32::new(0));
        let (f, a) = (frames.clone(), audio.clone());
        src.connect_pad_added(move |src, pad| {
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .build()
                .unwrap();
            let count = if pad.name().starts_with("video") {
                f.clone()
            } else {
                a.clone()
            };
            sink.static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    count.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            let bin = src.parent().unwrap().downcast::<gst::Bin>().unwrap();
            bin.add(&sink).unwrap();
            sink.sync_state_with_parent().unwrap();
            pad.link(&sink.static_pad("sink").unwrap()).unwrap();
        });
        off_runtime(&viewer, gst::State::Playing);

        for _ in 0..100 {
            if frames.load(Ordering::Relaxed) > 30 && audio.load(Ordering::Relaxed) > 10 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let receivers = leg.receivers();
        off_runtime(&viewer, gst::State::Null);
        assert!(
            frames.load(Ordering::Relaxed) > 30,
            "video frames: {}",
            frames.load(Ordering::Relaxed)
        );
        assert!(audio.load(Ordering::Relaxed) > 10, "audio buffers");
        assert_eq!(receivers, Some(1));
        assert_eq!(leg.error(), None);

        drop(leg);
        assert_eq!(port("/whep-test"), None);
        mon.stop().unwrap();
    }
}
