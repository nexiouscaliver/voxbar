//! Optional rough transcript while the meeting runs, from a small model in
//! its own process. It only ever reads a copy of the audio, so nothing here
//! can hurt the recording.

use super::align::{self, Segmenter, FRAME, SAMPLE_RATE};
use super::capture::{LiveAudio, Track};
use super::pipeline::{word_options, VAD_THRESHOLD};
use super::{TranscriptLine, SPEAKER_ME, SPEAKER_OTHERS};
use crate::audio_toolkit::{SileroVad, VoiceActivityDetector};
use crate::engine_supervisor::{EngineSupervisor, LoadSpec};
use anyhow::{anyhow, Result};
use log::{error, warn};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use transcribe_cpp::RunOptions;

/// Long monologues are shown in pieces rather than after a long wait.
const MAX_LIVE_CLIP: usize = 12 * SAMPLE_RATE;
/// Further behind than this, skip ahead: a live view that lags is useless,
/// and the recording has everything.
const MAX_LAG: Duration = Duration::from_secs(45);

pub struct Live {
    engine: Arc<EngineSupervisor>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Live {
    pub fn start(
        model: LoadSpec,
        vad: &Path,
        language: Option<String>,
        hinglish: bool,
        gpu_allowed: bool,
        on_lines: impl Fn(&[TranscriptLine]) + Send + 'static,
        on_error: impl Fn(String) + Send + 'static,
    ) -> Result<(Self, mpsc::Sender<LiveAudio>)> {
        let mut tracks = [LiveTrack::new(vad)?, LiveTrack::new(vad)?];
        let (audio, inbox) = mpsc::channel::<LiveAudio>();
        let engine = Arc::new(EngineSupervisor::new(gpu_allowed));
        let stop = Arc::new(AtomicBool::new(false));
        let (worker_engine, worker_stop) = (Arc::clone(&engine), Arc::clone(&stop));
        let worker = std::thread::Builder::new()
            .name("meeting-live".into())
            .spawn(move || {
                let started = Instant::now();
                let arch = match worker_engine.load(model) {
                    Ok(loaded) => loaded.arch,
                    Err(e) => {
                        error!("Live meeting transcription could not start: {e}");
                        on_error(e.to_string());
                        return;
                    }
                };
                let mut lines: Vec<TranscriptLine> = Vec::new();
                while let Ok(chunk) = inbox.recv() {
                    if worker_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let track = chunk.track;
                    let at = Duration::from_millis(align::ms(chunk.position) as u64);
                    let behind = started.elapsed().saturating_sub(at) > MAX_LAG;
                    let clips = match tracks[track as usize].push(chunk) {
                        Ok(clips) => clips,
                        Err(e) => {
                            warn!("Live meeting voice detection failed: {e:#}");
                            continue;
                        }
                    };
                    if behind {
                        continue;
                    }
                    for (range, samples) in clips {
                        let options = RunOptions {
                            language: language.clone(),
                            ..word_options(&arch, false)
                        };
                        let text = match worker_engine.transcribe(samples, options) {
                            Ok(result) if hinglish => align::tidy_hinglish(&result.text),
                            Ok(result) => result.text,
                            Err(e) => {
                                warn!("Live meeting clip failed: {e}");
                                continue;
                            }
                        };
                        let speaker = match track {
                            Track::Mic => SPEAKER_ME,
                            Track::System => SPEAKER_OTHERS,
                        };
                        lines.push(TranscriptLine {
                            speaker: speaker.into(),
                            start_ms: align::ms(range.start),
                            end_ms: align::ms(range.end),
                            text,
                        });
                        lines = tidy(lines);
                        on_lines(&lines);
                    }
                }
            })
            .map_err(|e| anyhow!("starting live transcription: {e}"))?;
        Ok((
            Self {
                engine,
                stop,
                worker: Some(worker),
            },
            audio,
        ))
    }

    /// Stop at once; the last words are in the recording.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.engine.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.engine.unload();
    }
}

fn tidy(lines: Vec<TranscriptLine>) -> Vec<TranscriptLine> {
    let (mine, theirs): (Vec<_>, Vec<_>) = lines.into_iter().partition(|l| l.speaker == SPEAKER_ME);
    let mut lines = align::remove_echo(mine, &theirs);
    lines.extend(theirs);
    lines.retain(|l| !l.text.trim().is_empty());
    lines.sort_by_key(|l| l.start_ms);
    lines
}

/// Finds clips in one track's audio as it arrives.
struct LiveTrack {
    vad: SileroVad,
    segmenter: Segmenter,
    /// Meeting position the segmenter counts from.
    origin: usize,
    /// Recent audio, starting at `buffer_start` past `origin`.
    buffer: Vec<f32>,
    buffer_start: usize,
}

impl LiveTrack {
    fn new(vad: &Path) -> Result<Self> {
        Ok(Self {
            vad: SileroVad::new(vad, VAD_THRESHOLD)?,
            segmenter: Segmenter::default(),
            origin: 0,
            buffer: Vec::new(),
            buffer_start: 0,
        })
    }

    fn push(&mut self, chunk: LiveAudio) -> Result<Vec<(Range<usize>, Vec<f32>)>> {
        let mut clips = Vec::new();
        let expected = self.origin + self.buffer_start + self.buffer.len();
        if chunk.position != expected {
            // The source was away for a moment (a device switch).
            if let Some(range) = self.segmenter.cut() {
                clips.push(self.take(range));
            }
            self.segmenter = Segmenter::default();
            self.vad.reset();
            self.origin = chunk.position;
            self.buffer.clear();
            self.buffer_start = 0;
        }
        for frame in chunk.samples.as_chunks::<FRAME>().0 {
            let voiced = self.vad.is_voice(frame)?;
            self.buffer.extend_from_slice(frame);
            let mut done = self.segmenter.push(voiced);
            let position = self.buffer_start + self.buffer.len();
            match self.segmenter.open_start() {
                Some(start) if position - start >= MAX_LIVE_CLIP => done = self.segmenter.cut(),
                Some(_) => {}
                None if done.is_none() && self.buffer.len() > 2 * SAMPLE_RATE => {
                    // Silence: keep only the lead-in a new clip may need.
                    let drop = self.buffer.len() - SAMPLE_RATE;
                    self.buffer.drain(..drop);
                    self.buffer_start += drop;
                }
                None => {}
            }
            if let Some(range) = done {
                clips.push(self.take(range));
            }
        }
        Ok(clips)
    }

    fn take(&self, range: Range<usize>) -> (Range<usize>, Vec<f32>) {
        let from = range.start.saturating_sub(self.buffer_start);
        let to = (range.end - self.buffer_start).min(self.buffer.len());
        (
            self.origin + range.start..self.origin + range.end,
            self.buffer[from.min(to)..to].to_vec(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_is_removed_even_when_the_call_line_arrives_second() {
        let line = |speaker: &str, start_ms, text: &str| TranscriptLine {
            speaker: speaker.into(),
            start_ms,
            end_ms: start_ms + 2_000,
            text: text.into(),
        };
        let lines = tidy(vec![
            line(SPEAKER_ME, 1_100, "we ship on friday then"),
            line(SPEAKER_OTHERS, 1_000, "We ship on Friday, then."),
            line(SPEAKER_ME, 4_000, "Sounds good to me"),
            line(SPEAKER_OTHERS, 7_000, " "),
        ]);
        let texts: Vec<_> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["We ship on Friday, then.", "Sounds good to me"]);
    }
}
