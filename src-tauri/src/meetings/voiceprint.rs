//! Voice fingerprints: a small network turns a few seconds of speech into a
//! vector that points the same way for the same person. The speaker model
//! only hears ten minutes at a time and numbers voices afresh in each; these
//! tell whether its "voice 1" is someone the meeting already knows.

use anyhow::{anyhow, bail, Context, Result};
use ort::{session::Session, value::Value};
use rustfft::{num_complex::Complex32, Fft, FftPlanner};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// CAM++ from 3D-Speaker (Apache-2.0), pinned by hash. 28 MB.
const URL: &str = "https://huggingface.co/csukuangfj/speaker-embedding-models/resolve/main/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx";
const SHA256: &str = "53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b";
const FILE: &str = "voiceprint-campplus.onnx";

const WINDOW: usize = 400;
const HOP: usize = 160;
const FFT: usize = 512;
const MELS: usize = 80;

/// Where the model is, fetching it the first time.
pub fn fetch(folder: &Path) -> Result<PathBuf> {
    let path = folder.join(FILE);
    if path.exists() {
        return Ok(path);
    }
    let bytes = tauri::async_runtime::block_on(async {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(300))
            .build()?;
        client
            .get(URL)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await
    })
    .context("downloading the voice fingerprint model")?;
    if format!("{:x}", Sha256::digest(&bytes)) != SHA256 {
        bail!("the voice fingerprint model did not download correctly");
    }
    std::fs::create_dir_all(folder)?;
    let partial = folder.join(format!("{FILE}.partial"));
    std::fs::write(&partial, &bytes)?;
    std::fs::rename(&partial, &path)?;
    Ok(path)
}

pub struct Voiceprints {
    session: Session,
    input: String,
    features: Features,
}

impl Voiceprints {
    pub fn load(model: &Path) -> Result<Self> {
        let session = Session::builder()
            .and_then(|mut b| b.commit_from_file(model))
            .map_err(|e| anyhow!("loading the voice fingerprint model: {e}"))?;
        let input = session
            .inputs()
            .first()
            .map(|i| i.name().to_string())
            .context("the voice fingerprint model has no input")?;
        Ok(Self {
            session,
            input,
            features: Features::new(),
        })
    }

    /// The fingerprint of `audio`, as a unit vector.
    pub fn of(&mut self, audio: &[f32]) -> Result<Vec<f32>> {
        let features = self.features.of(audio);
        let frames = features.len() / MELS;
        if frames == 0 {
            bail!("too short for a voice fingerprint");
        }
        let input = Value::from_array(([1, frames, MELS], features)).map_err(|e| anyhow!("{e}"))?;
        let output = self
            .session
            .run(ort::inputs![self.input.as_str() => input])
            .map_err(|e| anyhow!("{e}"))?;
        let (_, print) = output[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("{e}"))?;
        Ok(unit(print.to_vec()))
    }
}

pub fn unit(mut v: Vec<f32>) -> Vec<f32> {
    let length = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if length > 0.0 {
        v.iter_mut().for_each(|x| *x /= length);
    }
    v
}

/// How alike two fingerprints are: about 0.7 for one person, near 0 for two.
pub fn alike(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Kaldi-style log mel features, which the model was trained on.
struct Features {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    /// For each band: its first FFT bin and the weights from there.
    bands: Vec<(usize, Vec<f32>)>,
}

impl Features {
    fn new() -> Self {
        let window = (0..WINDOW)
            .map(|i| {
                let phase = std::f32::consts::TAU * i as f32 / (WINDOW - 1) as f32;
                (0.5 - 0.5 * phase.cos()).powf(0.85)
            })
            .collect();
        let mel = |hz: f32| 1127.0 * (1.0 + hz / 700.0).ln();
        let (low, high) = (mel(20.0), mel(8000.0));
        let step = (high - low) / (MELS + 1) as f32;
        let bands = (0..MELS)
            .map(|band| {
                let left = low + band as f32 * step;
                let (centre, right) = (left + step, left + 2.0 * step);
                let weight = |bin: usize| {
                    let at = mel(bin as f32 * 16_000.0 / FFT as f32);
                    ((at - left) / (centre - left)).min((right - at) / (right - centre))
                };
                let bins: Vec<usize> = (0..FFT / 2).filter(|&b| weight(b) > 0.0).collect();
                let first = bins.first().copied().unwrap_or(0);
                (first, bins.into_iter().map(weight).collect())
            })
            .collect();
        Self {
            fft: FftPlanner::new().plan_fft_forward(FFT),
            window,
            bands,
        }
    }

    /// Frames of `MELS` values, each band centred on its mean.
    fn of(&self, audio: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        for frame in audio.windows(WINDOW).step_by(HOP) {
            let mean = frame.iter().sum::<f32>() / WINDOW as f32;
            let mut buffer = vec![Complex32::default(); FFT];
            for i in 0..WINDOW {
                let previous = frame[i.saturating_sub(1)] - mean;
                buffer[i].re = (frame[i] - mean - 0.97 * previous) * self.window[i];
            }
            self.fft.process(&mut buffer);
            for (first, weights) in &self.bands {
                let energy: f32 = weights
                    .iter()
                    .zip(&buffer[*first..])
                    .map(|(w, bin)| w * bin.norm_sqr())
                    .sum();
                out.push(energy.max(f32::EPSILON).ln());
            }
        }
        let frames = (out.len() / MELS).max(1) as f32;
        for band in 0..MELS {
            let mean = out.iter().skip(band).step_by(MELS).sum::<f32>() / frames;
            out.iter_mut()
                .skip(band)
                .step_by(MELS)
                .for_each(|v| *v -= mean);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn features_follow_pitch_and_ignore_loudness() {
        // A low tone, then a high one.
        let tones = |gain: f32| -> Vec<f32> {
            (0..32_000)
                .map(|i| {
                    let hz = if i < 16_000 { 300.0 } else { 3000.0 };
                    let tone = (std::f32::consts::TAU * hz * i as f32 / 16_000.0).sin();
                    // Some hiss: no real recording has empty bands.
                    let hiss = (i as u32).wrapping_mul(2_654_435_761) as f32 / u32::MAX as f32;
                    gain * (tone + 0.1 * (hiss - 0.5))
                })
                .collect()
        };
        let features = Features::new();
        let (loud, soft) = (features.of(&tones(0.8)), features.of(&tones(0.2)));
        assert_eq!(loud.len(), 198 * MELS);
        let loudest = |frame: usize| {
            (0..MELS)
                .max_by(|&a, &b| loud[frame * MELS + a].total_cmp(&loud[frame * MELS + b]))
                .unwrap()
        };
        assert!(loudest(20) < loudest(150));
        let gap = loud.iter().zip(&soft).map(|(a, b)| (a - b).abs());
        assert!(gap.sum::<f32>() / (loud.len() as f32) < 0.3);
    }

    /// VOICEPRINT=<model> A=<wav> B=<wav> cargo test voiceprint -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_voices() {
        let var = |name: &str| std::env::var(name).unwrap();
        let mut prints = Voiceprints::load(Path::new(&var("VOICEPRINT"))).unwrap();
        let mut print = |name: &str| {
            let mut wav = hound::WavReader::open(var(name)).unwrap();
            let audio: Vec<f32> = wav
                .samples::<i16>()
                .map(|s| s.unwrap() as f32 / 32768.0)
                .collect();
            prints.of(&audio).unwrap()
        };
        let (a, b) = (print("A"), print("B"));
        println!("alike {:.3}", alike(&a, &b));
        println!("first {:?}", &a[..5]);
    }
}
