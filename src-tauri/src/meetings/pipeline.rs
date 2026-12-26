//! The quality pass over a finished recording. Finds the speech on each
//! track, works out who is talking with the speaker model, then runs the
//! chosen model on every clip. Slow is fine here; right is the point.

use super::align::{self, Segmenter, Turn, FRAME, SAMPLE_RATE};
use super::{TranscriptLine, SPEAKER_ME};
use crate::audio_toolkit::{SileroVad, VoiceActivityDetector};
use crate::engine_supervisor::{EngineError, EngineSupervisor, LoadSpec};
use anyhow::{anyhow, bail, Context, Result};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::io::BufReader;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use transcribe_cpp::{Diarize, RunOptions};

/// How much the speaker model hears at once, and how much consecutive
/// windows share so voices can be matched between them.
const SPEAKER_WINDOW: usize = 10 * 60 * SAMPLE_RATE;
const SPEAKER_OVERLAP: usize = 2 * 60 * SAMPLE_RATE;
/// Clips are widened by this much so edge words are heard whole.
const CLIP_PAD: usize = SAMPLE_RATE / 10;
pub const VAD_THRESHOLD: f32 = 0.35;
/// Clips shorter than this are not split any further.
const MIN_RETRY: usize = 6 * SAMPLE_RATE;
/// This many clips failing in a row means the model is broken, not the audio.
const MAX_FAILURES_IN_A_ROW: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Listening,
    Speakers,
    Transcribing,
}

pub struct Plan {
    pub mic: PathBuf,
    pub system: PathBuf,
    pub vad: PathBuf,
    pub model: LoadSpec,
    /// Absent: remote voices share one "Others" label.
    pub speaker_model: Option<LoadSpec>,
    /// `None` lets the model detect it.
    pub language: Option<String>,
    /// Write Hindi in Roman letters, whichever script the model uses.
    pub hinglish: bool,
    pub vocabulary: Vec<String>,
}

pub struct Outcome {
    pub lines: Vec<TranscriptLine>,
    /// Clips the model could not transcribe.
    pub skipped: usize,
}

/// The user stopped the job; not a failure.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub struct Job<'a> {
    pub engine: &'a EngineSupervisor,
    pub cancelled: &'a AtomicBool,
    /// Wait while set, between steps.
    pub paused: &'a AtomicBool,
    pub progress: &'a dyn Fn(Stage, usize, usize),
}

struct Clip {
    from_mic: bool,
    range: Range<usize>,
    speaker: String,
}

impl Job<'_> {
    pub fn run(&self, plan: Plan) -> Result<Outcome> {
        (self.progress)(Stage::Listening, 0, 2);
        let mic = self.scan(&plan.mic, &plan.vad)?;
        (self.progress)(Stage::Listening, 1, 2);
        let call = self.scan(&plan.system, &plan.vad)?;
        (self.progress)(Stage::Listening, 2, 2);

        // Nothing came out of the Mac: people were in the room with the mic,
        // so it is the mic that holds several voices.
        let in_person = call.speech.is_empty();
        let shared = if in_person { &mic } else { &call };
        let turns = match plan.speaker_model {
            Some(model) if !shared.speech.is_empty() => {
                self.speakers(model, shared).map(Some).or_else(|e| {
                    if e.is::<Cancelled>() {
                        return Err(e);
                    }
                    // The words matter more than the labels.
                    warn!("Speaker separation failed, continuing without it: {e:#}");
                    Ok(None)
                })?
            }
            _ => None,
        };
        let pieces = align::assign_speakers(&shared.speech, turns.as_deref().unwrap_or(&[]));
        let keys = align::speaker_keys(&pieces, turns.is_some_and(|t| !t.is_empty()));
        let mut clips = Vec::new();
        for (piece, speaker) in pieces.into_iter().zip(keys) {
            clips.extend(self.clips(shared, piece.range, &speaker, in_person)?);
        }

        let echo = !in_person && align::hears_call(&mic.envelope, &call.envelope, &call.speech);
        if !in_person {
            let speech = if echo {
                info!("Meeting: the mic hears the call; separating its echo");
                let mut pieces = align::cut_at_call_speech(&mic.speech, &call.speech);
                pieces.retain(|piece| {
                    align::own_voice(piece, &mic.voiced, &call.speech, &call.voiced)
                });
                pieces
            } else {
                mic.speech.clone()
            };
            for range in speech {
                clips.extend(self.clips(&mic, range, SPEAKER_ME, true)?);
            }
        }
        clips.sort_by_key(|c| c.range.start);

        let (mut lines, skipped) = self.words(
            &plan.model,
            plan.language,
            plan.vocabulary,
            clips,
            &mic,
            &call,
        )?;
        if plan.hinglish {
            for line in &mut lines {
                line.text = align::tidy_hinglish(&line.text);
            }
        }
        let (mine, theirs): (Vec<_>, Vec<_>) =
            lines.into_iter().partition(|l| l.speaker == SPEAKER_ME);
        let mut lines = align::remove_echo(mine, &theirs);
        lines.extend(theirs);
        Ok(Outcome {
            lines: align::merge_lines(lines),
            skipped,
        })
    }

    fn check(&self) -> Result<()> {
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return Err(Cancelled.into());
            }
            if !self.paused.load(Ordering::SeqCst) {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }

    /// Find the speech on one track, reading it in small steps: a long
    /// meeting never sits in memory whole.
    fn scan(&self, path: &Path, vad: &Path) -> Result<TrackAudio> {
        let mut reader = open(path)?;
        let length = reader.len() as usize;
        let mut vad = SileroVad::new(vad, VAD_THRESHOLD)?;
        let mut segmenter = Segmenter::default();
        let mut speech = Vec::new();
        let mut voiced = Vec::with_capacity(length / FRAME + 1);
        let mut levels = Vec::with_capacity(length / FRAME + 1);
        let mut envelope = Vec::with_capacity(length / align::ENVELOPE_STEP + 1);
        let mut step = Vec::with_capacity(align::ENVELOPE_STEP);
        let mut frame = Vec::with_capacity(FRAME);
        for sample in reader.samples::<i16>() {
            let sample = sample? as f32 / i16::MAX as f32;
            step.push(sample);
            if step.len() == align::ENVELOPE_STEP {
                envelope.push(align::loudness(&step));
                step.clear();
            }
            frame.push(sample);
            if frame.len() == FRAME {
                let voice = vad.is_voice(&frame)?;
                voiced.push(voice);
                levels.push(align::loudness(&frame));
                speech.extend(segmenter.push(voice));
                frame.clear();
                self.check()?;
            }
        }
        speech.extend(segmenter.cut());
        align::quiet_is_not_voice(&mut voiced, &levels);
        Ok(TrackAudio {
            path: path.to_path_buf(),
            length,
            speech,
            voiced,
            envelope,
        })
    }

    fn speakers(&self, model: LoadSpec, track: &TrackAudio) -> Result<Vec<Turn>> {
        self.load(model)?;
        let advance = SPEAKER_WINDOW - SPEAKER_OVERLAP;
        let count = track
            .length
            .saturating_sub(SPEAKER_OVERLAP)
            .div_ceil(advance)
            .max(1);
        let mut turns: Vec<Turn> = Vec::new();
        let mut next_speaker = 1;
        for index in 0..count {
            (self.progress)(Stage::Speakers, index, count);
            self.check()?;
            let start = index * advance;
            let end = (start + SPEAKER_WINDOW).min(track.length);
            let quiet = !track.speech.iter().any(|r| r.start < end && r.end > start);
            if quiet {
                continue;
            }
            let options = RunOptions {
                diarize: Diarize::On,
                ..Default::default()
            };
            let result = self.run_model(track.read(start..end)?, options)?;
            let mut window: Vec<Turn> = result
                .speaker_segments
                .iter()
                .filter(|s| s.speaker_id > 0 && s.t1_ms > s.t0_ms)
                .map(|s| align::turn_from_ms(s.t0_ms, s.t1_ms, start, s.speaker_id as u32))
                .collect();
            if window.is_empty() {
                window = result
                    .segments
                    .iter()
                    .filter(|s| s.speaker_id > 0 && s.t1_ms > s.t0_ms)
                    .map(|s| align::turn_from_ms(s.t0_ms, s.t1_ms, start, s.speaker_id as u32))
                    .collect();
            }
            let overlap = if index == 0 {
                0..0
            } else {
                start..(start + SPEAKER_OVERLAP).min(end)
            };
            align::stitch_window(&mut turns, window, overlap, &mut next_speaker);
        }
        (self.progress)(Stage::Speakers, count, count);
        Ok(turns)
    }

    fn clips(
        &self,
        track: &TrackAudio,
        range: Range<usize>,
        speaker: &str,
        from_mic: bool,
    ) -> Result<Vec<Clip>> {
        let start = range.start;
        let audio = track.read(range)?;
        Ok(align::split_long(&audio)
            .into_iter()
            .map(|r| Clip {
                from_mic,
                range: start + r.start..start + r.end,
                speaker: speaker.to_string(),
            })
            .collect())
    }

    fn words(
        &self,
        model: &LoadSpec,
        language: Option<String>,
        vocabulary: Vec<String>,
        clips: Vec<Clip>,
        mic: &TrackAudio,
        call: &TrackAudio,
    ) -> Result<(Vec<TranscriptLine>, usize)> {
        let count = clips.len();
        if count == 0 {
            return Ok((Vec::new(), 0));
        }
        (self.progress)(Stage::Transcribing, 0, count);
        self.load(LoadSpec {
            path: model.path.clone(),
            backend: model.backend,
            device: model.device.clone(),
        })?;
        let mut lines = Vec::with_capacity(count);
        let mut skipped = 0;
        let mut failures = 0;
        for (index, clip) in clips.into_iter().enumerate() {
            self.check()?;
            let track = if clip.from_mic { mic } else { call };
            let padded = clip.range.start.saturating_sub(CLIP_PAD)..clip.range.end + CLIP_PAD;
            let options = RunOptions {
                language: language.clone(),
                vocabulary: vocabulary.clone(),
                ..Default::default()
            };
            match self.text(track.read(padded)?, &options) {
                Ok(text) => {
                    failures = 0;
                    lines.push(TranscriptLine {
                        speaker: clip.speaker,
                        start_ms: align::ms(clip.range.start),
                        end_ms: align::ms(clip.range.end),
                        text,
                    });
                }
                Err(e) if e.is::<Cancelled>() => return Err(e),
                Err(e) => {
                    failures += 1;
                    skipped += 1;
                    if failures >= MAX_FAILURES_IN_A_ROW || skipped == count {
                        return Err(e);
                    }
                    warn!(
                        "Meeting clip at {} ms failed: {e:#}",
                        align::ms(clip.range.start)
                    );
                }
            }
            (self.progress)(Stage::Transcribing, index + 1, count);
        }
        Ok((lines, skipped))
    }

    /// The words in a clip. Some models give up part-way through dense speech
    /// (Hindi script costs them many tokens a word), so a clip that fails is
    /// tried again in halves before it counts as lost.
    fn text(&self, audio: Vec<f32>, options: &RunOptions) -> Result<String> {
        let whole = self.run_model(audio.clone(), options.clone());
        let error = match whole {
            Ok(result) => return Ok(result.text),
            Err(e) if e.is::<Cancelled>() || audio.len() < MIN_RETRY => return Err(e),
            Err(e) => e,
        };
        self.check()?;
        info!("Retrying a meeting clip in halves: {error:#}");
        let (first, second) = audio.split_at(align::quiet_middle(&audio));
        let first = self.text(first.to_vec(), options)?;
        let second = self.text(second.to_vec(), options)?;
        Ok(format!("{} {}", first.trim(), second.trim()))
    }

    fn load(&self, model: LoadSpec) -> Result<()> {
        self.check()?;
        let name = model.path.display().to_string();
        self.engine
            .load(model)
            .map_err(|e| anyhow!("loading {name}: {e}"))?;
        Ok(())
    }

    fn run_model(
        &self,
        audio: Vec<f32>,
        options: RunOptions,
    ) -> Result<transcribe_cpp::Transcript> {
        match self.engine.transcribe(audio, options) {
            Ok(result) => Ok(result),
            Err(EngineError::Cancelled) => Err(Cancelled.into()),
            Err(e) => bail!("{e}"),
        }
    }
}

struct TrackAudio {
    path: PathBuf,
    length: usize,
    speech: Vec<Range<usize>>,
    /// Whether each frame holds a voice above the room's noise.
    voiced: Vec<bool>,
    envelope: Vec<f32>,
}

impl TrackAudio {
    fn read(&self, range: Range<usize>) -> Result<Vec<f32>> {
        let mut reader = open(&self.path)?;
        let end = range.end.min(self.length);
        let start = range.start.min(end);
        reader.seek(start as u32)?;
        reader
            .samples::<i16>()
            .take(end - start)
            .map(|s| Ok(s? as f32 / i16::MAX as f32))
            .collect()
    }
}

fn open(path: &Path) -> Result<hound::WavReader<BufReader<std::fs::File>>> {
    let reader =
        hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let spec = reader.spec();
    if spec.sample_rate as usize != SAMPLE_RATE || spec.channels != 1 || spec.bits_per_sample != 16
    {
        bail!("{} is not a VoxBar meeting track", path.display());
    }
    Ok(reader)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_supervisor::DeviceSelector;
    use transcribe_cpp::Backend;

    /// Runs the real models over a meeting folder and prints the transcript.
    /// HANDY_TRANSCRIBE_WORKER_EXE=<voxbar binary> MEETING_DIR=.. MODEL=..
    /// SPEAKER_MODEL=.. [HINGLISH=1] cargo test --lib meetings::pipeline -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_meeting() {
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
        let spec = |path: String| LoadSpec {
            path: path.into(),
            backend: Backend::Auto,
            device: DeviceSelector::Auto,
        };
        let dir = PathBuf::from(var("MEETING_DIR"));
        let engine = EngineSupervisor::new(true);
        let started = std::time::Instant::now();
        let outcome = Job {
            engine: &engine,
            cancelled: &AtomicBool::new(false),
            paused: &AtomicBool::new(false),
            progress: &|stage, done, total| {
                eprintln!("[{:>6.1?}] {stage:?} {done}/{total}", started.elapsed())
            },
        }
        .run(Plan {
            mic: dir.join(super::super::capture::MIC_FILE),
            system: dir.join(super::super::capture::SYSTEM_FILE),
            vad: "resources/models/silero_vad_v4.onnx".into(),
            model: spec(var("MODEL")),
            speaker_model: std::env::var("SPEAKER_MODEL").ok().map(spec),
            language: Some("en".into()),
            hinglish: std::env::var_os("HINGLISH").is_some(),
            vocabulary: vec![],
        })
        .unwrap();
        for line in &outcome.lines {
            println!(
                "{:>7} {:>7} {}: {}",
                line.start_ms, line.end_ms, line.speaker, line.text
            );
        }
        assert_eq!(outcome.skipped, 0);
        assert!(!outcome.lines.is_empty());
    }
}
