//! Pull-mode MP4/MOV demuxer.
//!
//! Flow: scan top-level boxes until `moov` is found (it may be after
//! `mdat`), hand `ftyp` + `moov` to mp4parse, build a validated sample index
//! per supported track, then push samples in decode-time order. All sizes
//! read from the file are bounded before any allocation or pull.

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use std::sync::{LazyLock, Mutex};

use mp4parse::{AudioCodecSpecific, CodecType, SampleEntry, VideoCodecSpecific};

use crate::sampletable::{self, SampleInfo};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new("rsmp4demux", gst::DebugColorFlags::empty(), Some("Rust MP4 demuxer"))
});

/// Largest ftyp/moov we will read into memory.
const MAX_HEADER_BOX_SIZE: u64 = 64 * 1024 * 1024;
/// Largest single sample we will pull.
const MAX_SAMPLE_SIZE: u32 = 64 * 1024 * 1024;
/// Stop scanning for moov after this many top-level boxes.
const MAX_TOP_LEVEL_BOXES: usize = 4096;

struct Stream {
    pad: gst::Pad,
    samples: Vec<SampleInfo>,
    timescale: u64,
    next: usize,
    is_video: bool,
    discont: bool,
}

impl Stream {
    fn to_time(&self, ts: u64) -> gst::ClockTime {
        let ns = (ts as u128 * 1_000_000_000u128) / self.timescale as u128;
        gst::ClockTime::from_nseconds(ns.min(u64::MAX as u128 - 1) as u64)
    }

    fn to_time_signed(&self, ts: i64) -> gst::ClockTime {
        self.to_time(ts.max(0) as u64)
    }
}

struct State {
    parsed: bool,
    streams: Vec<Stream>,
    duration: Option<gst::ClockTime>,
    segment: gst::FormattedSegment<gst::ClockTime>,
    seqnum: gst::Seqnum,
    need_segment: bool,
    flow_combiner: gst_base::UniqueFlowCombiner,
}

impl Default for State {
    fn default() -> Self {
        State {
            parsed: false,
            streams: Vec::new(),
            duration: None,
            segment: gst::FormattedSegment::new(),
            seqnum: gst::Seqnum::next(),
            need_segment: true,
            flow_combiner: gst_base::UniqueFlowCombiner::new(),
        }
    }
}

pub struct Mp4Demux {
    sinkpad: gst::Pad,
    state: Mutex<State>,
}

#[glib::object_subclass]
impl ObjectSubclass for Mp4Demux {
    const NAME: &'static str = "GstRsMp4Demux";
    type Type = super::Mp4Demux;
    type ParentType = gst::Element;

    fn with_class(klass: &Self::Class) -> Self {
        let templ = klass.pad_template("sink").unwrap();
        let sinkpad = gst::Pad::builder_from_template(&templ)
            .activate_function(|pad, parent| {
                Mp4Demux::catch_panic_pad_function(
                    parent,
                    || Err(gst::loggable_error!(CAT, "panic in activate")),
                    |demux| demux.sink_activate(pad),
                )
            })
            .activatemode_function(|pad, parent, mode, active| {
                Mp4Demux::catch_panic_pad_function(
                    parent,
                    || Err(gst::loggable_error!(CAT, "panic in activatemode")),
                    |demux| demux.sink_activatemode(pad, mode, active),
                )
            })
            .build();

        Mp4Demux { sinkpad, state: Mutex::new(State::default()) }
    }
}

impl ObjectImpl for Mp4Demux {
    fn constructed(&self) {
        self.parent_constructed();
        self.obj().add_pad(&self.sinkpad).unwrap();
    }
}

impl GstObjectImpl for Mp4Demux {}

impl ElementImpl for Mp4Demux {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Rust MP4 Demuxer",
                "Codec/Demuxer",
                "Demultiplexes MP4/MOV files using the memory-safe mp4parse crate",
                "CodeDriveRepeat",
            )
        });
        Some(&*META)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let sink_caps = gst::Caps::builder("video/quicktime")
                .build()
                .into_iter()
                .chain(gst::Caps::builder("audio/x-m4a").build().into_iter())
                .chain(gst::Caps::builder("application/x-3gp").build().into_iter())
                .map(|(s, _)| s.to_owned())
                .collect::<gst::Caps>();
            vec![
                gst::PadTemplate::new("sink", gst::PadDirection::Sink, gst::PadPresence::Always, &sink_caps)
                    .unwrap(),
                gst::PadTemplate::new("video_%u", gst::PadDirection::Src, gst::PadPresence::Sometimes, &gst::Caps::new_any())
                    .unwrap(),
                gst::PadTemplate::new("audio_%u", gst::PadDirection::Src, gst::PadPresence::Sometimes, &gst::Caps::new_any())
                    .unwrap(),
            ]
        });
        TEMPLATES.as_ref()
    }

    fn change_state(&self, transition: gst::StateChange) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        let ret = self.parent_change_state(transition)?;
        if transition == gst::StateChange::PausedToReady {
            let streams = std::mem::take(&mut *self.state.lock().unwrap()).streams;
            for s in streams {
                let _ = self.obj().remove_pad(&s.pad);
            }
        }
        Ok(ret)
    }
}

impl Mp4Demux {
    fn sink_activate(&self, pad: &gst::Pad) -> Result<(), gst::LoggableError> {
        let mut query = gst::query::Scheduling::new();
        if !pad.peer_query(&mut query)
            || !query.has_scheduling_mode_with_flags(gst::PadMode::Pull, gst::SchedulingFlags::SEEKABLE)
        {
            return Err(gst::loggable_error!(CAT, "upstream does not support pull mode"));
        }
        pad.activate_mode(gst::PadMode::Pull, true)
            .map_err(|_| gst::loggable_error!(CAT, "failed to activate pull mode"))
    }

    fn sink_activatemode(&self, _pad: &gst::Pad, mode: gst::PadMode, active: bool) -> Result<(), gst::LoggableError> {
        if mode != gst::PadMode::Pull {
            return Err(gst::loggable_error!(CAT, "only pull mode is supported"));
        }
        if active {
            self.start_task()
        } else {
            self.sinkpad
                .stop_task()
                .map_err(|_| gst::loggable_error!(CAT, "failed to stop task"))
        }
    }

    fn start_task(&self) -> Result<(), gst::LoggableError> {
        let weak = self.obj().downgrade();
        self.sinkpad
            .start_task(move || {
                if let Some(obj) = weak.upgrade() {
                    obj.imp().task_loop();
                }
            })
            .map_err(|_| gst::loggable_error!(CAT, "failed to start task"))
    }

    fn task_loop(&self) {
        let err = match self.task_iteration() {
            Ok(()) => return,
            Err(err) => err,
        };
        let _ = self.sinkpad.pause_task();
        let (pads, seqnum) = {
            let state = self.state.lock().unwrap();
            (state.streams.iter().map(|s| s.pad.clone()).collect::<Vec<_>>(), state.seqnum)
        };
        // Running out of data before any stream exists means a truncated or
        // broken header; downstream has no pad to receive EOS, so post an
        // error or the pipeline waits forever.
        if pads.is_empty() && err != gst::FlowError::Flushing {
            gst::element_imp_error!(self, gst::StreamError::Demux, ["could not read a usable header ({err:?})"]);
            return;
        }
        match err {
            gst::FlowError::Flushing => {}
            gst::FlowError::Eos => {
                for pad in pads {
                    pad.push_event(gst::event::Eos::builder().seqnum(seqnum).build());
                }
            }
            err => {
                gst::element_imp_error!(self, gst::StreamError::Failed, ["Streaming stopped, reason {:?}", err]);
                for pad in pads {
                    pad.push_event(gst::event::Eos::builder().seqnum(seqnum).build());
                }
            }
        }
    }

    fn pull_exact(&self, offset: u64, size: u32) -> Result<gst::Buffer, gst::FlowError> {
        let buf = self.sinkpad.pull_range(offset, size)?;
        if buf.size() != size as usize {
            gst::warning!(CAT, imp = self, "short read at {offset}: wanted {size}, got {}", buf.size());
            return Err(gst::FlowError::Eos);
        }
        Ok(buf)
    }

    /// Reads ftyp and moov. Returns the concatenated bytes for mp4parse.
    fn read_header_boxes(&self) -> Result<Vec<u8>, gst::FlowError> {
        let mut offset = 0u64;
        let mut out = Vec::new();
        for _ in 0..MAX_TOP_LEVEL_BOXES {
            let hdr = match self.sinkpad.pull_range(offset, 16) {
                Ok(b) => b,
                Err(gst::FlowError::Eos) => break,
                Err(e) => return Err(e),
            };
            let map = hdr.map_readable().map_err(|_| gst::FlowError::Error)?;
            let d = map.as_slice();
            if d.len() < 8 {
                break;
            }
            let size32 = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) as u64;
            let fourcc = [d[4], d[5], d[6], d[7]];
            let (size, header_len) = match size32 {
                1 if d.len() >= 16 => (
                    u64::from_be_bytes([d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]]),
                    16,
                ),
                // size 0 means "to end of file"; only acceptable for the final box.
                0 => break,
                1 => break,
                n => (n, 8),
            };
            drop(map);
            if size < header_len {
                gst::element_imp_error!(self, gst::StreamError::Demux, ["invalid box size {size} at {offset}"]);
                return Err(gst::FlowError::Error);
            }
            if &fourcc == b"ftyp" || &fourcc == b"moov" {
                if size > MAX_HEADER_BOX_SIZE {
                    gst::element_imp_error!(self, gst::StreamError::Demux, ["header box too large: {size} bytes"]);
                    return Err(gst::FlowError::Error);
                }
                let buf = self.pull_exact(offset, size as u32)?;
                let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                out.extend_from_slice(map.as_slice());
                if &fourcc == b"moov" {
                    return Ok(out);
                }
            }
            offset = offset.checked_add(size).ok_or(gst::FlowError::Error)?;
        }
        gst::element_imp_error!(self, gst::StreamError::Demux, ["no moov box found"]);
        Err(gst::FlowError::Error)
    }

    fn parse_header(&self) -> Result<(), gst::FlowError> {
        let bytes = self.read_header_boxes()?;
        let ctx = match mp4parse::read_mp4(&mut std::io::Cursor::new(&bytes)) {
            Ok(ctx) => ctx,
            Err(err) => {
                gst::element_imp_error!(self, gst::StreamError::Demux, ["failed to parse moov: {err:?}"]);
                return Err(gst::FlowError::Error);
            }
        };

        let obj = self.obj();
        let mut streams = Vec::new();
        let mut n_video = 0u32;
        let mut n_audio = 0u32;
        let group_id = gst::GroupId::next();

        for track in ctx.tracks.iter() {
            let Some(entry) = track.stsd.as_ref().and_then(|stsd| stsd.descriptions.first()) else {
                continue;
            };
            let Some((caps, is_video)) = caps_for_entry(entry) else {
                gst::info!(CAT, imp = self, "skipping track {:?}: unsupported codec", track.track_id);
                continue;
            };
            let Some(timescale) = track.timescale.as_ref().map(|t| t.0).filter(|&t| t > 0) else {
                gst::warning!(CAT, imp = self, "skipping track {:?}: no timescale", track.track_id);
                continue;
            };
            let samples = match sampletable::build(track) {
                Ok(s) if !s.is_empty() => s,
                Ok(_) => continue,
                Err(err) => {
                    gst::warning!(CAT, imp = self, "skipping track {:?}: {err}", track.track_id);
                    continue;
                }
            };

            let (templ, name) = if is_video {
                n_video += 1;
                ("video_%u", format!("video_{}", n_video - 1))
            } else {
                n_audio += 1;
                ("audio_%u", format!("audio_{}", n_audio - 1))
            };
            let templ = obj.element_class().pad_template(templ).unwrap();
            let pad = gst::Pad::builder_from_template(&templ)
                .name(name.as_str())
                .event_function(|pad, parent, event| {
                    Mp4Demux::catch_panic_pad_function(parent, || false, |demux| demux.src_event(pad, event))
                })
                .query_function(|pad, parent, query| {
                    Mp4Demux::catch_panic_pad_function(parent, || false, |demux| demux.src_query(pad, query))
                })
                .build();
            pad.set_active(true).map_err(|_| gst::FlowError::Error)?;
            let stream_id = pad.create_stream_id(&*obj, Some(&track.track_id.unwrap_or(0).to_string()));
            pad.push_event(gst::event::StreamStart::builder(&stream_id).group_id(group_id).build());
            pad.push_event(gst::event::Caps::new(&caps));

            streams.push(Stream { pad, samples, timescale, next: 0, is_video, discont: true });
        }

        if streams.is_empty() {
            gst::element_imp_error!(self, gst::StreamError::CodecNotFound, ["no supported tracks in file"]);
            return Err(gst::FlowError::NotNegotiated);
        }

        let duration = streams
            .iter()
            .filter_map(|s| s.samples.last().map(|l| s.to_time(l.dts.saturating_add(l.duration as u64))))
            .max();

        {
            let mut state = self.state.lock().unwrap();
            for s in &streams {
                state.flow_combiner.add_pad(&s.pad);
            }
            state.duration = duration;
            state.streams = streams;
            state.parsed = true;
            state.need_segment = true;
        }
        let pads: Vec<_> = self.state.lock().unwrap().streams.iter().map(|s| s.pad.clone()).collect();
        for pad in pads {
            obj.add_pad(&pad).map_err(|_| gst::FlowError::Error)?;
        }
        obj.no_more_pads();
        Ok(())
    }

    fn task_iteration(&self) -> Result<(), gst::FlowError> {
        if !self.state.lock().unwrap().parsed {
            self.parse_header()?;
        }

        // Pending segment, sent outside the lock.
        let pending = {
            let mut state = self.state.lock().unwrap();
            if state.need_segment {
                state.need_segment = false;
                let ev = gst::event::Segment::builder(&state.segment).seqnum(state.seqnum).build();
                Some((ev, state.streams.iter().map(|s| s.pad.clone()).collect::<Vec<_>>()))
            } else {
                None
            }
        };
        if let Some((ev, pads)) = pending {
            for pad in pads {
                pad.push_event(ev.clone());
            }
        }

        // Pick the stream whose next sample has the earliest decode time.
        let (pad, sample, pts, dts, duration, discont) = {
            let mut state = self.state.lock().unwrap();
            let pick = state
                .streams
                .iter()
                .enumerate()
                .filter(|(_, s)| s.next < s.samples.len())
                .min_by_key(|(_, s)| s.to_time(s.samples[s.next].dts))
                .map(|(i, _)| i);
            let Some(i) = pick else { return Err(gst::FlowError::Eos) };
            let s = &mut state.streams[i];
            let sample = s.samples[s.next];
            s.next += 1;
            let discont = std::mem::replace(&mut s.discont, false);
            (
                s.pad.clone(),
                sample,
                s.to_time_signed(sample.pts),
                s.to_time(sample.dts),
                s.to_time(sample.duration as u64),
                discont,
            )
        };

        if sample.size > MAX_SAMPLE_SIZE {
            gst::element_imp_error!(self, gst::StreamError::Demux, ["sample too large: {} bytes", sample.size]);
            return Err(gst::FlowError::Error);
        }

        let mut buf = if sample.size == 0 { gst::Buffer::new() } else { self.pull_exact(sample.offset, sample.size)? };
        {
            let b = buf.make_mut();
            b.set_pts(pts);
            b.set_dts(dts);
            b.set_duration(duration);
            if !sample.keyframe {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
            if discont {
                b.set_flags(gst::BufferFlags::DISCONT);
            }
        }

        let res = pad.push(buf);
        let combined = self.state.lock().unwrap().flow_combiner.update_pad_flow(&pad, res);
        combined.map(|_| ())
    }

    fn src_query(&self, pad: &gst::Pad, query: &mut gst::QueryRef) -> bool {
        match query.view_mut() {
            gst::QueryViewMut::Duration(q) if q.format() == gst::Format::Time => {
                match self.state.lock().unwrap().duration {
                    Some(d) => {
                        q.set(d);
                        true
                    }
                    None => false,
                }
            }
            gst::QueryViewMut::Seeking(q) if q.format() == gst::Format::Time => {
                let d = self.state.lock().unwrap().duration;
                q.set(d.is_some(), gst::ClockTime::ZERO, d);
                true
            }
            _ => gst::Pad::query_default(pad, Some(&*self.obj()), query),
        }
    }

    fn src_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
        match event.view() {
            gst::EventView::Seek(ev) => self.handle_seek(ev),
            _ => gst::Pad::event_default(pad, Some(&*self.obj()), event),
        }
    }

    fn handle_seek(&self, ev: &gst::event::Seek) -> bool {
        let (rate, flags, start_type, start, _stop_type, _stop) = ev.get();
        if rate != 1.0 || !flags.contains(gst::SeekFlags::FLUSH) || start_type != gst::SeekType::Set {
            gst::debug!(CAT, imp = self, "unsupported seek: rate {rate}, flags {flags:?}");
            return false;
        }
        let start = match start {
            gst::GenericFormattedValue::Time(t) => t.unwrap_or(gst::ClockTime::ZERO),
            _ => return false,
        };
        let seqnum = ev.seqnum();

        let pads: Vec<_> = self.state.lock().unwrap().streams.iter().map(|s| s.pad.clone()).collect();
        for pad in &pads {
            pad.push_event(gst::event::FlushStart::builder().seqnum(seqnum).build());
        }
        self.sinkpad.push_event(gst::event::FlushStart::builder().seqnum(seqnum).build());
        let _ = self.sinkpad.pause_task();
        let stream_lock = self.sinkpad.stream_lock();
        self.sinkpad.push_event(gst::event::FlushStop::builder(true).seqnum(seqnum).build());

        {
            let mut state = self.state.lock().unwrap();
            // Snap to the keyframe at or before the target on the video stream,
            // then start every stream at that time.
            let mut actual = start;
            if let Some(v) = state.streams.iter().find(|s| s.is_video) {
                if let Some(k) = v
                    .samples
                    .iter()
                    .filter(|x| x.keyframe && v.to_time_signed(x.pts) <= start)
                    .last()
                {
                    actual = v.to_time(k.dts);
                }
            }
            for s in state.streams.iter_mut() {
                let idx = if s.is_video {
                    s.samples
                        .iter()
                        .rposition(|x| x.keyframe && s.to_time(x.dts) <= actual)
                        .unwrap_or(0)
                } else {
                    s.samples.iter().position(|x| s.to_time(x.dts) >= actual).unwrap_or(s.samples.len())
                };
                s.next = idx;
                s.discont = true;
            }
            let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
            let seg_start = if flags.contains(gst::SeekFlags::KEY_UNIT) { actual } else { start };
            segment.set_start(seg_start);
            segment.set_time(seg_start);
            segment.set_position(seg_start);
            segment.set_duration(state.duration);
            state.segment = segment;
            state.seqnum = seqnum;
            state.need_segment = true;
            state.flow_combiner.reset();
        }

        for pad in &pads {
            pad.push_event(gst::event::FlushStop::builder(true).seqnum(seqnum).build());
        }
        drop(stream_lock);
        self.start_task().is_ok()
    }
}

/// Maps an mp4parse sample entry to caps. Returns (caps, is_video).
fn caps_for_entry(entry: &SampleEntry) -> Option<(gst::Caps, bool)> {
    match entry {
        SampleEntry::Video(v) => {
            let (w, h) = (v.width as i32, v.height as i32);
            let caps = match (&v.codec_type, &v.codec_specific) {
                (CodecType::H264, VideoCodecSpecific::AVCConfig(avcc)) => gst::Caps::builder("video/x-h264")
                    .field("stream-format", "avc")
                    .field("alignment", "au")
                    .field("codec_data", gst::Buffer::from_slice(avcc.to_vec()))
                    .field("width", w)
                    .field("height", h)
                    .build(),
                (CodecType::VP9, _) => gst::Caps::builder("video/x-vp9").field("width", w).field("height", h).build(),
                (CodecType::VP8, _) => gst::Caps::builder("video/x-vp8").field("width", w).field("height", h).build(),
                (CodecType::AV1, VideoCodecSpecific::AV1Config(c)) => gst::Caps::builder("video/x-av1")
                    .field("stream-format", "obu-stream")
                    .field("alignment", "tu")
                    .field("codec_data", gst::Buffer::from_slice(c.raw_config.to_vec()))
                    .field("width", w)
                    .field("height", h)
                    .build(),
                _ => return None,
            };
            Some((caps, true))
        }
        SampleEntry::Audio(a) => {
            let caps = match (&a.codec_type, &a.codec_specific) {
                (CodecType::AAC, AudioCodecSpecific::ES_Descriptor(es)) => {
                    let rate = es.audio_sample_rate.map(|r| r as i32).unwrap_or(a.samplerate as i32);
                    let channels = es.audio_channel_count.map(|c| c as i32).unwrap_or(a.channelcount as i32);
                    let mut b = gst::Caps::builder("audio/mpeg")
                        .field("mpegversion", 4i32)
                        .field("stream-format", "raw")
                        .field("framed", true)
                        .field("rate", rate)
                        .field("channels", channels);
                    if !es.decoder_specific_data.is_empty() {
                        b = b.field("codec_data", gst::Buffer::from_slice(es.decoder_specific_data.to_vec()));
                    }
                    b.build()
                }
                (CodecType::MP3, _) => gst::Caps::builder("audio/mpeg")
                    .field("mpegversion", 1i32)
                    .field("layer", 3i32)
                    .field("parsed", false)
                    .field("rate", a.samplerate as i32)
                    .field("channels", a.channelcount as i32)
                    .build(),
                (CodecType::Opus, AudioCodecSpecific::OpusSpecificBox(op)) => {
                    let mut head = Vec::new();
                    mp4parse::serialize_opus_header(op, &mut head).ok()?;
                    // Minimal OpusTags: magic, empty vendor string, no comments.
                    let mut tags = b"OpusTags".to_vec();
                    tags.extend_from_slice(&0u32.to_le_bytes());
                    tags.extend_from_slice(&0u32.to_le_bytes());
                    let mut head = gst::Buffer::from_slice(head);
                    let mut tags = gst::Buffer::from_slice(tags);
                    head.make_mut().set_flags(gst::BufferFlags::HEADER);
                    tags.make_mut().set_flags(gst::BufferFlags::HEADER);
                    gst::Caps::builder("audio/x-opus")
                        .field("channel-mapping-family", 0i32)
                        .field("streamheader", gst::Array::new([head.to_send_value(), tags.to_send_value()]))
                        .build()
                }
                _ => return None,
            };
            Some((caps, false))
        }
        SampleEntry::Unknown => None,
    }
}
