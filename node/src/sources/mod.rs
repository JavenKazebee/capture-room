//! Input sources. Each type implements [`InputSource`] and builds a bin with
//! `video` and `audio` pads for its monitor. All are configured (a
//! `SourceConfig` in `configured_sources`) except NDI, which is discovered.
//! A new type adds a `SourceConfig` variant and a case in [`configured`].
//!
//! Types that need an optional GStreamer element are unavailable without it
//! (`NodeStatus::source_types`) rather than stopping the node; only
//! [`crate::plugins`]' required elements fail startup.

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use gstreamer::{self as gst, prelude::*};

#[cfg(target_os = "macos")]
mod avf;
pub mod channel;
pub mod decklink;
pub mod device;
pub mod file;
pub mod live;
pub mod ltc;
pub mod manager;
pub mod ndi;
mod player;
pub mod portal;
pub mod privacy;
pub mod recording_sessions;
pub mod stream;
pub mod test;
pub mod whip;
#[cfg(target_os = "linux")]
pub mod x11;

use crate::api::types::{
    ConfiguredSourceDto, LinkState, LtcState, OutputConfig, SourceCapabilitiesDto, SourceConfig,
    SourceType,
};

/// A source's id and display name, which every [`InputSource`] carries.
pub struct Named {
    pub id: String,
    pub name: String,
}

/// Every input source. A source is a cheap description a rescan can rebuild;
/// [`InputSource::build_bin`] makes a fresh bin each time a monitor starts.
pub trait InputSource: Send + Sync {
    fn named(&self) -> &Named;
    fn named_mut(&mut self) -> &mut Named;

    fn id(&self) -> &str {
        &self.named().id
    }

    fn display_name(&self) -> &str {
        &self.named().name
    }

    /// Rename a source a rescan keeps: the name is never part of a
    /// fingerprint, so a rename doesn't restart anything.
    fn set_name(&mut self, name: &str) {
        name.clone_into(&mut self.named_mut().name);
    }

    fn source_type(&self) -> SourceType;
    /// The source's format, if known before it starts producing.
    fn capabilities(&self) -> Option<SourceCapabilitiesDto>;

    /// A rescan keeps a source and its monitor only if id and fingerprint
    /// match. Leaves out the name.
    fn fingerprint(&self) -> String;

    /// A new `gst::Bin` with src ghost pads `"video"` and `"audio"`; the
    /// monitor pipeline drives its state.
    fn build_bin(&self) -> Result<gst::Element>;

    /// Current timecode as `HH:MM:SS:FF`, if the source has one.
    fn timecode(&self) -> Option<String> {
        None
    }

    /// Whether a live source is delivering frames (`None` for other
    /// sources). Only meaningful while its monitor runs.
    fn link(&self) -> Option<LinkState> {
        None
    }

    /// How its LTC input is doing (`None` without one set). Only meaningful
    /// while its monitor runs.
    fn ltc(&self) -> Option<LtcState> {
        None
    }

    fn playout(&self) -> Option<&Arc<channel::Playout>> {
        None
    }

    fn outputs(&self) -> &[OutputConfig] {
        &[]
    }

    /// This source replaces `old` (same id, changed config): take over
    /// whatever should outlive the change.
    fn adopt(&mut self, _old: &dyn InputSource) {}
}

/// The source a stored config describes; `devices` resolves capture and audio devices.
pub fn configured(
    dto: &ConfiguredSourceDto,
    devices: &Arc<device::LocalDevices>,
) -> Box<dyn InputSource> {
    let (id, name) = (dto.id.clone(), dto.name.clone());
    match &dto.config {
        SourceConfig::Test(cfg) => Box::new(test::TestSource::new(id, name, cfg.clone())),
        SourceConfig::File(cfg) => Box::new(file::FileSource::new(id, name, cfg.clone())),
        SourceConfig::Stream(cfg) => Box::new(stream::StreamSource::new(
            id,
            name,
            cfg.clone(),
            devices.clone(),
        )),
        SourceConfig::Device(cfg) => Box::new(device::DeviceSource::new(
            id,
            name,
            cfg.clone(),
            devices.clone(),
        )),
        SourceConfig::Channel(cfg) => Box::new(channel::ChannelSource::new(id, name, cfg.clone())),
        SourceConfig::Whip(cfg) => Box::new(whip::WhipSource::new(
            id,
            name,
            cfg.clone(),
            devices.clone(),
        )),
        SourceConfig::Decklink(cfg) => Box::new(decklink::DecklinkSource::new(
            id,
            name,
            cfg.clone(),
            devices.clone(),
        )),
    }
}

/// Add `chain` to `bin`, link it in order, and ghost its last element as `name`.
fn add_chain(bin: &gst::Bin, chain: &[&gst::Element], name: &str) -> Result<()> {
    bin.add_many(chain.iter().copied())
        .with_context(|| format!("add {name} elements to {}", bin.name()))?;
    gst::Element::link_many(chain.iter().copied())
        .with_context(|| format!("link {name} chain in {}", bin.name()))?;
    add_ghost_pad(bin, chain.last().context("empty chain")?, name)
}

/// Expose `element`'s src pad on `bin` as the ghost pad `name`.
pub(crate) fn add_ghost_pad(bin: &gst::Bin, element: &gst::Element, name: &str) -> Result<()> {
    let target = element
        .static_pad("src")
        .with_context(|| format!("{} src pad", element.name()))?;
    bin.add_pad(&ghost_pad(&target, name)?)
        .with_context(|| format!("add {name} ghost pad"))?;
    Ok(())
}

/// A ghost pad `name` for `target`, not yet added to a bin.
pub(crate) fn ghost_pad(target: &gst::Pad, name: &str) -> Result<gst::Pad> {
    Ok(gst::GhostPad::builder_with_target(target)
        .map_err(|e| anyhow!("{name} ghost pad: {e}"))?
        .name(name)
        .build()
        .upcast())
}
