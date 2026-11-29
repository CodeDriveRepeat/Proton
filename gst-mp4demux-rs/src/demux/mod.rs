use gst::glib;
use gst::prelude::*;

mod imp;

glib::wrapper! {
    pub struct Mp4Demux(ObjectSubclass<imp::Mp4Demux>) @extends gst::Element, gst::Object;
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    // MARGINAL so it is never picked by accident; Proton raises the rank
    // through GST_PLUGIN_FEATURE_RANK when it wants this demuxer.
    gst::Element::register(
        Some(plugin),
        "rsmp4demux",
        gst::Rank::MARGINAL,
        Mp4Demux::static_type(),
    )
}
