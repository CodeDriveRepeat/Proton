# rsmp4demux

A memory-safe MP4/MOV demuxer for GStreamer, used by the CodeDriveRepeat
Proton fork as a replacement for the C `qtdemux`, which has a long history of
memory-safety CVEs.

- Box parsing: [mp4parse](https://crates.io/crates/mp4parse), the Rust MP4
  parser used by Firefox (no `unsafe` code).
- Sample index: `src/sampletable.rs`, all arithmetic checked, sample count
  capped, inconsistent tables rejected.
- This crate itself is `#![forbid(unsafe_code)]`.

## Supported

Video: H.264 (avc1/avc3), VP8, VP9, AV1. Audio: AAC, MP3, Opus.
Pull mode, flushing seeks (snapped to the previous keyframe), duration and
seeking queries.

## Not yet supported

- HEVC/H.265 (not parsed by mp4parse)
- Edit lists (AAC priming is not trimmed, so audio can start ~20 ms early)
- Fragmented MP4 (moof), push mode, reverse playback

## Using it in Proton

Opt-in for now: set `PROTON_GST_RS_MP4DEMUX=1` in a game's launch options.
The launcher then ranks `rsmp4demux` above `qtdemux`.

## Testing

    cargo test
    GST_PLUGIN_PATH=target/release GST_PLUGIN_FEATURE_RANK=rsmp4demux:300 \
        gst-launch-1.0 filesrc location=file.mp4 ! decodebin ! fakesink
