use anyhow::Result;
use chrono::Timelike;
use gstreamer::{self as gst, prelude::*};

use super::{add_chain, InputSource};
use crate::api::types::{
    AudioTestSignal, SourceCapabilitiesDto, SourceType, TestSourceConfig, VideoTestPattern,
};
use crate::pipeline::{capsfilter, make_el, make_video_el, set_property};

pub struct TestSource {
    id: String,
    name: String,
    config: TestSourceConfig,
}

impl TestSource {
    pub fn new(id: String, name: String, config: TestSourceConfig) -> Self {
        Self { id, name, config }
    }
}

/// How much the checkers are blown up: 8px squares become 64px.
const CHECKER_SCALE: u32 = 8;

fn build_bin(id: &str, cfg: &TestSourceConfig) -> Result<gst::Bin> {
    let bin = gst::Bin::with_name(&format!("testsrc-bin-{id}"));

    let vsrc = make_el("videotestsrc", &format!("vsrc-{id}"))?;
    vsrc.set_property("is-live", true);
    set_property(&vsrc, "pattern", pattern_gst_name(cfg.pattern))?;
    let video_caps = |width: u32, height: u32| {
        // videotestsrc draws limited range whatever it negotiates; unlabelled,
        // a full-range consumer (a JPEG encoder) mislabels it.
        gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("colorimetry", "bt709")
            .field("width", width as i32)
            .field("height", height as i32)
            .field(
                "framerate",
                gst::Fraction::new(cfg.fps_num as i32, cfg.fps_den as i32),
            )
            .build()
    };
    let vcaps = capsfilter(&format!("vcaps-{id}"), video_caps(cfg.width, cfg.height))?;
    let vconv = make_video_el("videoconvert", &format!("vconv-{id}"))?;
    if cfg.pattern == VideoTestPattern::Checkers {
        // videotestsrc's checkers are red and green and at most 8px: 4:2:0
        // chroma and any downscale (a thumbnail) blend them to a flat
        // yellow-green. Drawn small and blown up, the squares stay visible.
        let small = capsfilter(
            &format!("vcaps-small-{id}"),
            video_caps(
                cfg.width.div_ceil(CHECKER_SCALE),
                cfg.height.div_ceil(CHECKER_SCALE),
            ),
        )?;
        let scale = make_video_el("videoscale", &format!("vscale-{id}"))?;
        set_property(&scale, "method", "nearest-neighbour")?;
        add_chain(&bin, &[&vsrc, &small, &scale, &vcaps, &vconv], "video")?;
    } else {
        add_chain(&bin, &[&vsrc, &vcaps, &vconv], "video")?;
    }

    let asrc = make_el("audiotestsrc", &format!("asrc-{id}"))?;
    asrc.set_property("is-live", true);
    set_property(&asrc, "wave", signal_gst_wave(cfg.audio_signal))?;
    if cfg.audio_signal == AudioTestSignal::Tone && cfg.frequency > 0.0 {
        asrc.set_property("freq", cfg.frequency);
    }
    let acaps = capsfilter(
        &format!("acaps-{id}"),
        gst::Caps::builder("audio/x-raw")
            .field("channels", cfg.channels as i32)
            .build(),
    )?;
    let aconv = make_el("audioconvert", &format!("aconv-{id}"))?;
    add_chain(&bin, &[&asrc, &aconv, &acaps], "audio")?;

    Ok(bin)
}

impl InputSource for TestSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn set_name(&mut self, name: &str) {
        self.name = name.to_string();
    }

    fn source_type(&self) -> SourceType {
        SourceType::Test
    }

    fn capabilities(&self) -> Option<SourceCapabilitiesDto> {
        Some(SourceCapabilitiesDto {
            max_width: self.config.width,
            max_height: self.config.height,
            fps_num: self.config.fps_num,
            fps_den: self.config.fps_den,
            audio_channels: self.config.channels,
        })
    }

    fn fingerprint(&self) -> String {
        format!("{:?}", self.config)
    }

    fn build_bin(&self) -> Result<gst::Element> {
        Ok(build_bin(&self.id, &self.config)?.upcast())
    }

    fn timecode(&self) -> Option<String> {
        let now = chrono::Local::now();
        let fps = self.config.fps_num as f64 / self.config.fps_den.max(1) as f64;
        // nanosecond() exceeds 1e9 during a leap second; keep frames in range.
        let frac = (now.nanosecond() as f64 / 1_000_000_000.0).min(0.999_999);
        let frames = (frac * fps) as u32;
        Some(format!(
            "{:02}:{:02}:{:02}:{frames:02}",
            now.hour(),
            now.minute(),
            now.second()
        ))
    }
}

fn pattern_gst_name(pattern: VideoTestPattern) -> &'static str {
    match pattern {
        VideoTestPattern::Smpte => "smpte",
        VideoTestPattern::Snow => "snow",
        VideoTestPattern::Black => "black",
        VideoTestPattern::White => "white",
        VideoTestPattern::Ball => "ball",
        VideoTestPattern::Smpte75 => "smpte75",
        VideoTestPattern::Checkers => "checkers-8",
    }
}

fn signal_gst_wave(signal: AudioTestSignal) -> &'static str {
    match signal {
        AudioTestSignal::Tone => "sine",
        AudioTestSignal::Silence => "silence",
        AudioTestSignal::PinkNoise => "pink-noise",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer_app as gst_app;

    /// One RGB frame of a test source, scaled down to thumbnail size.
    fn thumbnail_rgb(pattern: VideoTestPattern) -> Vec<u8> {
        gst::init().unwrap();
        let cfg = TestSourceConfig {
            pattern,
            width: 1920,
            height: 1080,
            fps_num: 30,
            fps_den: 1,
            audio_signal: AudioTestSignal::Silence,
            frequency: 440.0,
            channels: 2,
        };
        let pipeline = gst::Pipeline::new();
        let bin = build_bin("t", &cfg).unwrap();
        let scale = make_el("videoscale", "scale").unwrap();
        let convert = make_el("videoconvert", "convert").unwrap();
        let caps = capsfilter(
            "caps",
            "video/x-raw,format=RGB,width=320,height=180"
                .parse()
                .unwrap(),
        )
        .unwrap();
        let sink = gst_app::AppSink::builder().sync(false).build();
        let audio = make_el("fakesink", "audio").unwrap();
        pipeline
            .add_many([
                bin.upcast_ref(),
                &scale,
                &convert,
                &caps,
                sink.upcast_ref(),
                &audio,
            ])
            .unwrap();
        bin.link_pads(Some("video"), &scale, None).unwrap();
        bin.link_pads(Some("audio"), &audio, None).unwrap();
        gst::Element::link_many([&scale, &convert, &caps, sink.upcast_ref()]).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(10))
            .expect("no frame");
        pipeline.set_state(gst::State::Null).unwrap();

        let info = gstreamer_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
        let buffer = sample.buffer().unwrap();
        let map = buffer.map_readable().unwrap();
        let stride = info.stride()[0] as usize;
        (0..180)
            .flat_map(|y| map[y * stride..y * stride + 320 * 3].to_vec())
            .collect()
    }

    /// Checkers stay red and green squares in a thumbnail, not a flat blend.
    #[test]
    fn checkers_survive_a_thumbnail() {
        let rgb = thumbnail_rgb(VideoTestPattern::Checkers);
        let (mut red, mut green) = (0, 0);
        for px in rgb.as_chunks::<3>().0 {
            let (r, g) = (px[0] as i32, px[1] as i32);
            red += (r - g > 100) as usize;
            green += (g - r > 100) as usize;
        }
        let total = rgb.len() / 3;
        assert!(red > total / 4, "red {red} of {total}");
        assert!(green > total / 4, "green {green} of {total}");
    }
}
