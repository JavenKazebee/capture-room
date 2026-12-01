//! Video converted once for every consumer that wants the same format.
//!
//! ```text
//! vtee ─ queue → valve → videoconvert → format → appsink = converted producer
//! ```
//!
//! Each consumer would otherwise convert the source's frames itself: two
//! legs encoding I420 from an NDI source's UYVY do the same conversion
//! twice, and several multithreaded converts per source contend for the
//! cores. A consumer that names its encoder's format takes this branch
//! instead, and its own `videoconvert` is then passthrough. A branch is made
//! the first time a format is asked for and stays with the monitor; its
//! valve is closed while nobody takes it, so it costs nothing then.
//!
//! The convert is in the monitor, but it can't fail a consumer's way: any
//! raw format converts to any other, and the leaky queue keeps a slow
//! convert from holding up the tee. What it drops there each consumer
//! counts as its own ([`Feed::dropped`]), as it would have dropped them at
//! its appsrc when it converted for itself.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gstreamer::{self as gst, prelude::*};
use gstreamer_utils::{ConsumptionLink, StreamProducer};

use super::monitor::{producer_queue, producer_sink};
use super::{capsfilter, link_tee, make_el, make_video_el};

/// One format's branch off the monitor's video tee.
pub struct Converted {
    pub format: &'static str,
    pub producer: StreamProducer,
    queue: gst::Element,
    valve: gst::Element,
    users: Mutex<usize>,
    /// Buffers into and out of the queue: the rest, less what it holds, it
    /// dropped.
    queued: Arc<AtomicU64>,
    dequeued: Arc<AtomicU64>,
}

impl Converted {
    /// Add a branch converting `vtee`'s video to `format`, running, with its
    /// valve closed.
    pub fn add(
        pipeline: &gst::Pipeline,
        vtee: &gst::Element,
        format: &'static str,
    ) -> Result<Self> {
        let name = |part: &str| format!("conv-{format}-{part}");
        let queue = producer_queue(&name("queue"), true)?;
        let valve = make_el("valve", &name("valve"))?;
        valve.set_property("drop", true);
        let caps = capsfilter(
            &name("caps"),
            gst::Caps::builder("video/x-raw")
                .field("format", format)
                .build(),
        )?;
        let appsink = producer_sink(&name("producer"));
        let chain = [
            queue.clone(),
            valve.clone(),
            make_video_el("videoconvert", &name("convert"))?,
            caps,
            appsink.clone().upcast(),
        ];
        pipeline
            .add_many(&chain)
            .with_context(|| format!("add {format} branch"))?;
        let linked = gst::Element::link_many(&chain)
            .with_context(|| format!("link {format} branch"))
            .and_then(|()| {
                for el in &chain {
                    el.sync_state_with_parent()
                        .with_context(|| format!("start {}", el.name()))?;
                }
                link_tee(vtee, &queue)
            });
        if let Err(e) = linked {
            for el in &chain {
                let _ = el.set_state(gst::State::Null);
            }
            let _ = pipeline.remove_many(&chain);
            return Err(e);
        }

        let queued = count_buffers(&queue, "sink")?;
        let dequeued = count_buffers(&queue, "src")?;
        Ok(Self {
            format,
            producer: StreamProducer::from(&appsink),
            queue,
            valve,
            users: Mutex::new(0),
            queued,
            dequeued,
        })
    }

    /// Buffers the queue has dropped so far.
    fn dropped(&self) -> u64 {
        let held = u64::from(self.queue.property::<u32>("current-level-buffers"));
        // Read out before in, so a buffer passing between the reads isn't
        // taken for a drop.
        let out = self.dequeued.load(Ordering::Acquire);
        self.queued
            .load(Ordering::Acquire)
            .saturating_sub(out)
            .saturating_sub(held)
    }

    fn take(&self) {
        let mut users = self.users.lock().unwrap();
        *users += 1;
        if *users == 1 {
            self.valve.set_property("drop", false);
        }
    }

    fn release(&self) {
        let mut users = self.users.lock().unwrap();
        *users = users.saturating_sub(1);
        if *users == 0 {
            self.valve.set_property("drop", true);
        }
    }
}

fn count_buffers(el: &gst::Element, pad: &str) -> Result<Arc<AtomicU64>> {
    let count = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&count);
    el.static_pad(pad)
        .with_context(|| format!("{} {pad} pad", el.name()))?
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counter.fetch_add(1, Ordering::AcqRel);
            gst::PadProbeReturn::Ok
        });
    Ok(count)
}

/// A consumer's connection to the monitor's producers; dropping it stops the
/// feed.
pub struct Feed {
    // Dropped first: the consumer stops taking before the branch can close.
    _links: Vec<ConsumptionLink>,
    converted: Option<Use>,
}

impl Feed {
    pub(super) fn new(links: Vec<ConsumptionLink>, converted: Option<Arc<Converted>>) -> Self {
        let converted = converted.map(|branch| {
            branch.take();
            Use {
                dropped_before: branch.dropped(),
                branch,
            }
        });
        Self {
            _links: links,
            converted,
        }
    }

    /// Video frames the shared convert dropped since this feed began.
    pub fn dropped(&self) -> u64 {
        self.converted
            .as_ref()
            .map_or(0, |u| u.branch.dropped().saturating_sub(u.dropped_before))
    }
}

struct Use {
    branch: Arc<Converted>,
    dropped_before: u64,
}

impl Drop for Use {
    fn drop(&mut self) {
        self.branch.release();
    }
}
