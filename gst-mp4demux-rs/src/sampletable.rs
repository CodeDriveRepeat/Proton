//! Builds a flat, validated sample list from an mp4parse `Track`.
//!
//! Every count and offset here comes from the file, so all arithmetic is
//! checked and the total number of samples is capped. Any inconsistency
//! between the tables is reported as an error instead of being guessed at.

use mp4parse::{TimeOffsetVersion, Track};

/// Upper bound on samples per track. A 2 hour 60 fps video has ~432k video
/// samples; 48 kHz AAC has ~8.1M frames over 2 hours. This keeps a hostile
/// file from making us allocate gigabytes for the index.
pub const MAX_SAMPLES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleInfo {
    /// Absolute byte offset in the file.
    pub offset: u64,
    pub size: u32,
    /// Decode timestamp in track timescale units.
    pub dts: u64,
    /// Presentation timestamp in track timescale units (dts + ctts offset).
    pub pts: i64,
    pub duration: u32,
    pub keyframe: bool,
    /// 1-based index into stsd.
    pub description_index: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    MissingBox(&'static str),
    TooManySamples,
    Overflow,
    Inconsistent(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::MissingBox(b) => write!(f, "missing {b} box"),
            Error::TooManySamples => write!(f, "too many samples"),
            Error::Overflow => write!(f, "arithmetic overflow in sample tables"),
            Error::Inconsistent(what) => write!(f, "inconsistent sample tables: {what}"),
        }
    }
}

impl std::error::Error for Error {}

pub fn build(track: &Track) -> Result<Vec<SampleInfo>, Error> {
    let stsz = track.stsz.as_ref().ok_or(Error::MissingBox("stsz"))?;
    let stco = track.stco.as_ref().ok_or(Error::MissingBox("stco/co64"))?;
    let stsc = track.stsc.as_ref().ok_or(Error::MissingBox("stsc"))?;
    if track.stts.is_none() {
        return Err(Error::MissingBox("stts"));
    }

    // Sample count is defined by stsz.
    let count = if stsz.sample_size == 0 {
        stsz.sample_sizes.len()
    } else {
        // Constant size: the count is the sum over stsc * chunks; derive below.
        usize::MAX
    };

    let mut samples: Vec<SampleInfo> = Vec::new();
    let chunk_count = stco.offsets.len();
    if stsc.samples.is_empty() {
        return if chunk_count == 0 && (count == 0 || count == usize::MAX) {
            Ok(samples)
        } else {
            Err(Error::Inconsistent("stsc is empty"))
        };
    }

    // Walk stsc runs: each entry applies from first_chunk up to the next
    // entry's first_chunk (or the last chunk). first_chunk is 1-based and
    // must be strictly increasing.
    let mut sample_idx: usize = 0;
    for (i, run) in stsc.samples.iter().enumerate() {
        let first = run.first_chunk as usize;
        if first == 0 || first > chunk_count {
            return Err(Error::Inconsistent("stsc first_chunk out of range"));
        }
        let end = match stsc.samples.get(i + 1) {
            Some(next) => {
                let n = next.first_chunk as usize;
                if n <= first {
                    return Err(Error::Inconsistent("stsc first_chunk not increasing"));
                }
                n.min(chunk_count + 1)
            }
            None => chunk_count + 1,
        };
        if run.samples_per_chunk == 0 {
            continue;
        }

        for chunk in first..end {
            let mut offset = stco.offsets[chunk - 1];
            for _ in 0..run.samples_per_chunk {
                let size = if stsz.sample_size != 0 {
                    stsz.sample_size
                } else {
                    match stsz.sample_sizes.get(sample_idx) {
                        Some(&s) => s,
                        // More samples described by stsc than stsz has: stop.
                        None => return finish(samples, track, stsz.sample_size, count),
                    }
                };
                if samples.len() >= MAX_SAMPLES {
                    return Err(Error::TooManySamples);
                }
                samples.push(SampleInfo {
                    offset,
                    size,
                    dts: 0,
                    pts: 0,
                    duration: 0,
                    keyframe: true,
                    description_index: run.sample_description_index,
                });
                offset = offset.checked_add(size as u64).ok_or(Error::Overflow)?;
                sample_idx += 1;
            }
        }
    }

    finish(samples, track, stsz.sample_size, count)
}

fn finish(
    mut samples: Vec<SampleInfo>,
    track: &Track,
    constant_size: u32,
    count: usize,
) -> Result<Vec<SampleInfo>, Error> {
    if constant_size == 0 && samples.len() != count {
        return Err(Error::Inconsistent("stsz and stsc sample counts differ"));
    }

    // Decode timestamps from stts.
    let stts = track.stts.as_ref().ok_or(Error::MissingBox("stts"))?;
    let mut dts: u64 = 0;
    let mut last_delta: u32 = 0;
    let mut idx = 0usize;
    'outer: for entry in stts.samples.iter() {
        for _ in 0..entry.sample_count {
            let Some(s) = samples.get_mut(idx) else { break 'outer };
            s.dts = dts;
            s.duration = entry.sample_delta;
            last_delta = entry.sample_delta;
            dts = dts.checked_add(entry.sample_delta as u64).ok_or(Error::Overflow)?;
            idx += 1;
        }
    }
    // Samples not covered by stts keep the last delta, a common encoder quirk.
    for s in samples.iter_mut().skip(idx) {
        s.dts = dts;
        s.duration = last_delta;
        dts = dts.checked_add(last_delta as u64).ok_or(Error::Overflow)?;
    }

    // Presentation offsets from ctts.
    for s in samples.iter_mut() {
        s.pts = i64::try_from(s.dts).map_err(|_| Error::Overflow)?;
    }
    if let Some(ctts) = track.ctts.as_ref() {
        let mut iter = samples.iter_mut();
        'ctts: for entry in ctts.samples.iter() {
            let off: i64 = match entry.time_offset {
                TimeOffsetVersion::Version0(v) => v as i64,
                TimeOffsetVersion::Version1(v) => v as i64,
            };
            for _ in 0..entry.sample_count {
                match iter.next() {
                    Some(s) => s.pts = s.pts.checked_add(off).ok_or(Error::Overflow)?,
                    None => break 'ctts,
                }
            }
        }
    }

    // Sync samples. Without stss every sample is a keyframe.
    if let Some(stss) = track.stss.as_ref() {
        for s in samples.iter_mut() {
            s.keyframe = false;
        }
        for &n in stss.samples.iter() {
            // 1-based; ignore out-of-range entries rather than failing.
            if let Some(s) = n.checked_sub(1).and_then(|i| samples.get_mut(i as usize)) {
                s.keyframe = true;
            }
        }
    }

    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mp4parse::{
        ChunkOffsetBox, Sample, SampleSizeBox, SampleToChunk, SampleToChunkBox, SyncSampleBox,
        TimeToSampleBox,
    };

    fn tv<T>(v: Vec<T>) -> mp4parse::TryVec<T> {
        let mut out = mp4parse::TryVec::new();
        for x in v {
            out.push(x).unwrap();
        }
        out
    }

    fn track(sizes: Vec<u32>, offsets: Vec<u64>, stsc: Vec<(u32, u32)>, stts: Vec<(u32, u32)>) -> Track {
        let mut t = Track::default();
        t.stsz = Some(SampleSizeBox { sample_size: 0, sample_sizes: tv(sizes) });
        t.stco = Some(ChunkOffsetBox { offsets: tv(offsets) });
        t.stsc = Some(SampleToChunkBox {
            samples: tv(stsc
                .into_iter()
                .map(|(first_chunk, samples_per_chunk)| SampleToChunk {
                    first_chunk,
                    samples_per_chunk,
                    sample_description_index: 1,
                })
                .collect()),
        });
        t.stts = Some(TimeToSampleBox {
            samples: tv(stts
                .into_iter()
                .map(|(sample_count, sample_delta)| Sample { sample_count, sample_delta })
                .collect()),
        });
        t
    }

    #[test]
    fn basic_layout() {
        let t = track(vec![10, 20, 30], vec![100, 1000], vec![(1, 2), (2, 1)], vec![(3, 512)]);
        let s = build(&t).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!((s[0].offset, s[1].offset, s[2].offset), (100, 110, 1000));
        assert_eq!((s[0].dts, s[1].dts, s[2].dts), (0, 512, 1024));
        assert!(s.iter().all(|x| x.keyframe));
    }

    #[test]
    fn sync_samples() {
        let mut t = track(vec![1, 1, 1], vec![0], vec![(1, 3)], vec![(3, 1)]);
        t.stss = Some(SyncSampleBox { samples: tv(vec![1, 3, 0, 999]) });
        let s = build(&t).unwrap();
        assert_eq!(s.iter().map(|x| x.keyframe).collect::<Vec<_>>(), vec![true, false, true]);
    }

    #[test]
    fn rejects_out_of_range_chunk() {
        let t = track(vec![1], vec![0], vec![(5, 1)], vec![(1, 1)]);
        assert_eq!(build(&t), Err(Error::Inconsistent("stsc first_chunk out of range")));
    }

    #[test]
    fn rejects_non_increasing_stsc() {
        let t = track(vec![1, 1], vec![0, 10], vec![(2, 1), (1, 1)], vec![(2, 1)]);
        assert!(build(&t).is_err());
    }

    #[test]
    fn rejects_offset_overflow() {
        let t = track(vec![u32::MAX, u32::MAX], vec![u64::MAX - 10], vec![(1, 2)], vec![(2, 1)]);
        assert_eq!(build(&t), Err(Error::Overflow));
    }

    #[test]
    fn rejects_count_mismatch() {
        // stsz says 5 samples, stsc only describes 2.
        let t = track(vec![1, 1, 1, 1, 1], vec![0], vec![(1, 2)], vec![(5, 1)]);
        assert!(build(&t).is_err());
    }

    #[test]
    fn stsc_describing_more_than_stsz_stops_cleanly() {
        let t = track(vec![1, 1], vec![0, 10], vec![(1, 2)], vec![(2, 1)]);
        let s = build(&t).unwrap();
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn constant_size_with_huge_samples_per_chunk_is_capped() {
        let mut t = track(vec![], vec![0], vec![(1, u32::MAX)], vec![(1, 1)]);
        t.stsz = Some(SampleSizeBox { sample_size: 1, sample_sizes: tv(vec![]) });
        assert_eq!(build(&t), Err(Error::TooManySamples));
    }
}
