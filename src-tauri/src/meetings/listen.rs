//! Cutting a stretch out of a recording to hear it again.

use super::align::SAMPLE_RATE;
use super::capture::{MIC_FILE, SYSTEM_FILE};
use anyhow::{bail, Context, Result};
use std::path::Path;

/// Longest stretch at once: about 10 MB of audio.
const MAX_MS: i64 = 5 * 60 * 1000;

/// Both tracks together, as 16 kHz mono WAV.
pub fn clip(folder: &Path, start_ms: i64, end_ms: i64) -> Result<Vec<u8>> {
    if start_ms < 0 || end_ms <= start_ms || end_ms - start_ms > MAX_MS {
        bail!("ask for between a moment and five minutes of audio");
    }
    let mic = read(&folder.join(MIC_FILE), start_ms, end_ms)?;
    let call = read(&folder.join(SYSTEM_FILE), start_ms, end_ms)?;
    let length = mic.len().max(call.len());
    if length == 0 {
        bail!("the recording ends before that");
    }
    let at = |track: &[i16], i: usize| i32::from(track.get(i).copied().unwrap_or(0));
    let mut out = std::io::Cursor::new(Vec::with_capacity(44 + length * 2));
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE as u32,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::new(&mut out, spec)?;
    for i in 0..length {
        let mixed = at(&mic, i) + at(&call, i);
        wav.write_sample(mixed.clamp(i16::MIN.into(), i16::MAX.into()) as i16)?;
    }
    wav.finalize()?;
    Ok(out.into_inner())
}

fn read(path: &Path, start_ms: i64, end_ms: i64) -> Result<Vec<i16>> {
    let mut wav =
        hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let sample = |ms: i64| ((ms as u64 * SAMPLE_RATE as u64 / 1000) as u32).min(wav.len());
    let (start, end) = (sample(start_ms), sample(end_ms));
    wav.seek(start)?;
    Ok(wav
        .samples::<i16>()
        .take((end - start) as usize)
        .collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_holds_both_tracks_without_overflowing() {
        let dir = tempfile::tempdir().unwrap();
        for (file, value, seconds) in [(MIC_FILE, 30_000_i16, 2), (SYSTEM_FILE, 10_000, 3)] {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut wav = hound::WavWriter::create(dir.path().join(file), spec).unwrap();
            (0..seconds * 16_000).for_each(|_| wav.write_sample(value).unwrap());
            wav.finalize().unwrap();
        }
        let wav = clip(dir.path(), 1_500, 9_000).unwrap();
        let mut wav = hound::WavReader::new(std::io::Cursor::new(wav)).unwrap();
        let samples: Vec<i16> = wav.samples().map(Result::unwrap).collect();
        assert_eq!(samples.len(), 24_000);
        assert_eq!((samples[0], samples[23_999]), (i16::MAX, 10_000));
        for (start, end) in [(5, 5), (-1, 5), (0, MAX_MS + 1), (60_000, 61_000)] {
            assert!(clip(dir.path(), start, end).is_err());
        }
    }
}
