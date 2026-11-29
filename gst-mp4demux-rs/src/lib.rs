#![forbid(unsafe_code)]
//! rsmp4demux: an MP4/MOV demuxer written in safe Rust.
//!
//! Box parsing is done by Mozilla's mp4parse (no unsafe code, fuzzed as part
//! of Firefox). This crate turns its sample tables into a validated index
//! and pushes samples downstream.

use gst::glib;

mod demux;
pub mod sampletable;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    demux::register(plugin)
}

gst::plugin_define!(
    rsmp4demux,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "MPL-2.0",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
