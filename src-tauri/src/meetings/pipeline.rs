//! The quality pass over a finished recording. Finds the speech on each
//! track, works out who is talking with the speaker model and voice
//! fingerprints, then runs the chosen model on every clip. Slow is fine here;
//! right is the point. How each line came about is kept in a [`Report`].

use super::align::{self, Choice, Segmenter, Turn, FRAME, SAMPLE_RATE};
use super::voiceprint::{self, Voiceprints};
use super::{TranscriptLine, SPEAKER_ME, SPEAKER_OTHERS};
use crate::audio_toolkit::{SileroVad, VoiceActivityDetector};
use crate::engine_supervisor::{EngineError, EngineSupervisor, LoadSpec, LoadedInfo};
use anyhow::{anyhow, bail, Context, Result};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::BTreeMap;
use std::io::BufReader;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use transcribe_cpp::{Diarize, RunExtension, RunOptions, TimestampKind, WhisperRunOptions};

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
/// Speech needed for a fingerprint worth trusting, and the most to use.
const MIN_PRINT: usize = 2 * SAMPLE_RATE;
const MAX_PRINT: usize = 20 * SAMPLE_RATE;
/// Average log probability per token below which Whisper is guessing.
const UNSURE: f32 = -0.8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Listening,
    Speakers,
    Transcribing,
    /// A language model is correcting the words.
    Polishing,
    /// A language model is writing a document from them.
    Writing,
}

pub struct Plan {
    pub mic: PathBuf,
    pub system: PathBuf,
    pub vad: PathBuf,
    pub model: LoadSpec,
    /// For mixed Hindi and English: the model believed on English clips,
    /// while `model` is the Hinglish one.
    pub english_model: Option<LoadSpec>,
    /// Folder the voice fingerprint model is kept in.
    pub voiceprints: PathBuf,
    /// Transcribe what was recorded after the call ended too.
    pub whole: bool,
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
    pub report: Report,
}

/// How a transcript was made, so that a doubtful line can be traced.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Report {
    /// Where the call ended, when the recording ran on after it.
    pub call_end_ms: Option<i64>,
    /// The mic heard the call through the speakers.
    pub echo: bool,
    /// The speaker model marked who talks when.
    pub speakers_separated: bool,
    /// Voice fingerprints checked those marks.
    pub voices_checked: bool,
    pub clips: Vec<ClipReport>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClipReport {
    pub start_ms: i64,
    pub end_ms: i64,
    /// `mic` or `call`.
    pub track: String,
    pub speaker: String,
    /// How alike this clip and its speaker's voice are: about 0.7 for one
    /// person, near 0 for two.
    pub voice_match: Option<f32>,
    pub text: String,
    /// Mixed speech: which model was believed, and what the other one wrote.
    pub chosen: Option<Choice>,
    pub other_text: Option<String>,
    /// Why the clip is not in the transcript.
    pub dropped: Option<String>,
}

impl ClipReport {
    fn dropped_mic(range: &Range<usize>, why: &str) -> Self {
        Self {
            start_ms: align::ms(range.start),
            end_ms: align::ms(range.end),
            track: "mic".into(),
            speaker: SPEAKER_ME.into(),
            voice_match: None,
            text: String::new(),
            chosen: None,
            other_text: None,
            dropped: Some(why.into()),
        }
    }
}

/// The voices on the call, to know them again in the mic's echo.
struct CallVoices {
    prints: Voiceprints,
    voices: Vec<Vec<f32>>,
}

impl CallVoices {
    fn are_heard_in(&mut self, mic: &TrackAudio, piece: &Range<usize>) -> bool {
        print_of(&mut self.prints, mic, std::slice::from_ref(piece)).is_some_and(|print| {
            self.voices
                .iter()
                .any(|voice| voiceprint::alike(voice, &print) >= align::SAME_VOICE)
        })
    }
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
    voice_match: Option<f32>,
}

impl Job<'_> {
    pub fn run(&self, plan: Plan) -> Result<Outcome> {
        (self.progress)(Stage::Listening, 0, 2);
        let (cancelled, paused) = (self.cancelled, self.paused);
        let (mic, call) = std::thread::scope(|scope| {
            let mic = scope.spawn(|| scan(&plan.mic, &plan.vad, cancelled, paused));
            let call = scan(&plan.system, &plan.vad, cancelled, paused);
            (mic.join(), call)
        });
        let mut mic = mic.map_err(|_| anyhow!("reading the microphone track crashed"))??;
        let mut call = call?;
        (self.progress)(Stage::Listening, 2, 2);

        let mut report = Report::default();
        if let Some(end) = align::call_end(&call.levels, &call.speech) {
            report.call_end_ms = Some(align::ms(end));
            if !plan.whole {
                info!("Meeting: the call ended at {} ms", align::ms(end));
                mic.end_at(end);
                call.end_at(end);
            }
        }

        // Nothing came out of the Mac: people were in the room with the mic,
        // so it is the mic that holds several voices.
        let in_person = call.speech.is_empty();
        let shared = if in_person { &mic } else { &call };
        let (mut clips, voices) = self.shared_clips(&plan, shared, in_person, &mut report)?;

        if !in_person {
            // Headphones may come off mid-meeting, so ask again as it goes.
            let echo = align::echo_stretches(&mic.envelope, &call.envelope, &call.speech);
            report.echo = !echo.is_empty();
            let mut speech = mic.speech.clone();
            if report.echo {
                info!("Meeting: the mic hears the call; separating its echo");
                let hears = |piece: &Range<usize>| {
                    echo.iter()
                        .any(|e| e.start < piece.end && piece.start < e.end)
                };
                let (echoing, clear): (Vec<_>, Vec<_>) = speech.into_iter().partition(hears);
                speech = align::cut_at_call_speech(&echoing, &call.speech);
                speech.retain(|piece| {
                    align::own_voice(piece, &mic.voiced, &call.speech, &call.voiced)
                });
                if let Some(mut voices) = voices {
                    speech.retain(|piece| {
                        let theirs = voices.are_heard_in(&mic, piece);
                        if theirs {
                            report.clips.push(ClipReport::dropped_mic(
                                piece,
                                "a call speaker's voice, through your speakers",
                            ));
                        }
                        !theirs
                    });
                }
                speech.extend(clear);
            }
            let quietest = align::quietest_voice(&mic.levels, &mic.voiced);
            for range in speech {
                if align::clip_level(&mic.levels, &range) < quietest {
                    report
                        .clips
                        .push(ClipReport::dropped_mic(&range, "too quiet to be you"));
                    continue;
                }
                clips.extend(self.clips(&mic, range, SPEAKER_ME, true, None)?);
            }
        }
        clips.sort_by_key(|c| c.range.start);

        let (lines, skipped) = self.lines(&plan, clips, &mic, &call, &mut report)?;
        let (mine, theirs): (Vec<_>, Vec<_>) =
            lines.into_iter().partition(|l| l.speaker == SPEAKER_ME);
        let mut lines = align::remove_echo(mine, &theirs);
        for clip in &mut report.clips {
            let gone = clip.speaker == SPEAKER_ME
                && clip.dropped.is_none()
                && !lines.iter().any(|l| l.start_ms == clip.start_ms);
            if gone {
                clip.dropped = Some("echo of the call".into());
            }
        }
        report.clips.sort_by_key(|c| (c.start_ms, c.end_ms));
        lines.extend(theirs);
        let mut lines = align::merge_lines(lines);
        // Someone whose every clip was dropped leaves a gap in the numbers.
        let names = align::renumber_speakers(&mut lines);
        for clip in &mut report.clips {
            if let Some(name) = names.get(&clip.speaker) {
                clip.speaker.clone_from(name);
            } else if clip.speaker != SPEAKER_ME {
                clip.speaker = SPEAKER_OTHERS.into();
            }
        }
        Ok(Outcome {
            lines,
            skipped,
            report,
        })
    }

    /// Clips of the track several people talk on, each with its speaker.
    fn shared_clips(
        &self,
        plan: &Plan,
        track: &TrackAudio,
        from_mic: bool,
        report: &mut Report,
    ) -> Result<(Vec<Clip>, Option<CallVoices>)> {
        let mut turns = None;
        let mut prints = None;
        if let Some(model) = plan
            .speaker_model
            .as_ref()
            .filter(|_| !track.speech.is_empty())
        {
            // The words matter more than the labels: go on without them.
            prints = voiceprint::fetch(&plan.voiceprints)
                .and_then(|model| Voiceprints::load(&model))
                .inspect_err(|e| warn!("Continuing without voice fingerprints: {e:#}"))
                .ok();
            turns = match self.speakers(model, track, prints.as_mut()) {
                Ok(turns) => Some(turns),
                Err(e) if e.is::<Cancelled>() => return Err(e),
                Err(e) => {
                    warn!("Speaker separation failed, continuing without it: {e:#}");
                    None
                }
            };
        }
        let separated = turns.as_ref().is_some_and(|t| !t.is_empty());
        let mut pieces = align::assign_speakers(&track.speech, turns.as_deref().unwrap_or(&[]));
        let mut matches = vec![None; pieces.len()];
        let mut voices = Vec::new();
        if let Some(prints) = prints.as_mut().filter(|_| separated) {
            let mut heard = Vec::with_capacity(pieces.len());
            for piece in &pieces {
                self.check()?;
                heard.push(print_of(prints, track, std::slice::from_ref(&piece.range)));
            }
            matches = align::settle_speakers(&mut pieces, &heard);
            voices = align::average_voices(&pieces, &heard)
                .into_values()
                .collect();
            report.voices_checked = true;
        }
        report.speakers_separated = separated;
        let keys = align::speaker_keys(&pieces, separated);
        let mut clips = Vec::new();
        for ((piece, speaker), voice_match) in pieces.into_iter().zip(keys).zip(matches) {
            clips.extend(self.clips(track, piece.range, &speaker, from_mic, voice_match)?);
        }
        let voices = prints.map(|prints| CallVoices { prints, voices });
        Ok((clips, voices))
    }

    /// Transcribe the clips. Mixed speech goes through both models, and each
    /// clip is believed from the one that knows its language.
    fn lines(
        &self,
        plan: &Plan,
        clips: Vec<Clip>,
        mic: &TrackAudio,
        call: &TrackAudio,
        report: &mut Report,
    ) -> Result<(Vec<TranscriptLine>, usize)> {
        let passes = 1 + usize::from(plan.english_model.is_some());
        let total = clips.len() * passes;
        let mixed = plan.english_model.is_some();
        let mut words = Words {
            language: plan.language.clone(),
            vocabulary: &plan.vocabulary,
            unsure_is_empty: mixed,
            done: 0,
            total,
        };
        let mut texts = self.words(&plan.model, &clips, mic, call, &mut words)?;
        if plan.hinglish {
            for text in texts.iter_mut().flatten() {
                // Only silence is written "nan"; keep that for `choose`.
                if !(mixed && align::is_nothing(text)) {
                    *text = align::tidy_hinglish(text);
                }
            }
        }
        let mut english = vec![None; clips.len()];
        if let Some(model) = &plan.english_model {
            words.language = Some("en".into());
            words.unsure_is_empty = false;
            english = self.words(model, &clips, mic, call, &mut words)?;
        }

        let mut lines = Vec::with_capacity(clips.len());
        let mut skipped = 0;
        for ((clip, text), english) in clips.into_iter().zip(texts).zip(english) {
            if text.is_none() && english.is_none() {
                skipped += 1;
                continue;
            }
            let (text, english) = (text.unwrap_or_default(), english.unwrap_or_default());
            let choice = mixed.then(|| align::choose(&text, &english));
            let (text, other) = match choice {
                Some(Choice::English) => (english, Some(text)),
                Some(_) => (text, Some(english)),
                None => (text, None),
            };
            let silent = choice == Some(Choice::Silence) || text.trim().is_empty();
            report.clips.push(ClipReport {
                start_ms: align::ms(clip.range.start),
                end_ms: align::ms(clip.range.end),
                track: if clip.from_mic { "mic" } else { "call" }.into(),
                speaker: clip.speaker.clone(),
                voice_match: clip.voice_match,
                text: text.clone(),
                chosen: choice,
                other_text: other,
                dropped: silent.then(|| "no speech heard".into()),
            });
            if !silent {
                lines.push(TranscriptLine {
                    speaker: clip.speaker,
                    start_ms: align::ms(clip.range.start),
                    end_ms: align::ms(clip.range.end),
                    text,
                });
            }
        }
        Ok((lines, skipped))
    }

    fn check(&self) -> Result<()> {
        check(self.cancelled, self.paused)
    }

    fn speakers(
        &self,
        model: &LoadSpec,
        track: &TrackAudio,
        mut prints: Option<&mut Voiceprints>,
    ) -> Result<Vec<Turn>> {
        self.load(model)?;
        // What each of the meeting's voices sounded like when first heard.
        let mut voices: BTreeMap<u32, Vec<f32>> = BTreeMap::new();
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
            let mut sounds: BTreeMap<u32, Vec<f32>> = BTreeMap::new();
            if let Some(prints) = prints.as_deref_mut() {
                let mut spoken: BTreeMap<u32, Vec<Range<usize>>> = BTreeMap::new();
                for turn in &window {
                    spoken
                        .entry(turn.speaker)
                        .or_default()
                        .push(turn.range.clone());
                }
                for (speaker, mut ranges) in spoken {
                    ranges.sort_by_key(|r| std::cmp::Reverse(r.len()));
                    if let Some(print) = print_of(prints, track, &ranges) {
                        sounds.insert(speaker, print);
                    }
                }
            }
            let heard = sounds
                .iter()
                .filter_map(|(&speaker, print)| Some((speaker, align::recognize(print, &voices)?)))
                .collect();
            let names =
                align::stitch_window(&mut turns, window, overlap, &mut next_speaker, &heard);
            for (speaker, print) in sounds {
                if let Some(&name) = names.get(&speaker) {
                    voices.entry(name).or_insert(print);
                }
            }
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
        voice_match: Option<f32>,
    ) -> Result<Vec<Clip>> {
        let start = range.start;
        let audio = track.read(range)?;
        Ok(align::split_long(&audio)
            .into_iter()
            .map(|r| Clip {
                from_mic,
                range: start + r.start..start + r.end,
                speaker: speaker.to_string(),
                voice_match,
            })
            .collect())
    }

    /// What `model` hears in each clip; `None` where it failed.
    fn words(
        &self,
        model: &LoadSpec,
        clips: &[Clip],
        mic: &TrackAudio,
        call: &TrackAudio,
        words: &mut Words,
    ) -> Result<Vec<Option<String>>> {
        if clips.is_empty() {
            return Ok(Vec::new());
        }
        (self.progress)(Stage::Transcribing, words.done, words.total);
        let arch = self.load(model)?.arch;
        let options = RunOptions {
            language: words.language.clone(),
            vocabulary: words.vocabulary.to_vec(),
            ..word_options(&arch, words.unsure_is_empty)
        };
        let mut texts = Vec::with_capacity(clips.len());
        let mut failures = 0;
        for clip in clips {
            self.check()?;
            let track = if clip.from_mic { mic } else { call };
            let padded = clip.range.start.saturating_sub(CLIP_PAD)..clip.range.end + CLIP_PAD;
            match self.text(track.read(padded)?, &options) {
                Ok(text) => {
                    failures = 0;
                    texts.push(Some(align::unloop(&text)));
                }
                Err(e) if e.is::<Cancelled>() => return Err(e),
                Err(e) => {
                    failures += 1;
                    if failures >= MAX_FAILURES_IN_A_ROW || failures == clips.len() {
                        return Err(e);
                    }
                    warn!(
                        "Meeting clip at {} ms failed: {e:#}",
                        align::ms(clip.range.start)
                    );
                    texts.push(None);
                }
            }
            words.done += 1;
            (self.progress)(Stage::Transcribing, words.done, words.total);
        }
        Ok(texts)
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

    fn load(&self, model: &LoadSpec) -> Result<LoadedInfo> {
        self.check()?;
        self.engine
            .load(LoadSpec {
                path: model.path.clone(),
                backend: model.backend,
                device: model.device.clone(),
            })
            .map_err(|e| anyhow!("loading {}: {e}", model.path.display()))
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

/// Wait while paused; an error once cancelled.
fn check(cancelled: &AtomicBool, paused: &AtomicBool) -> Result<()> {
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(Cancelled.into());
        }
        if !paused.load(Ordering::SeqCst) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Find the speech on one track, reading it in small steps: a long
/// meeting never sits in memory whole.
fn scan(
    path: &Path,
    vad: &Path,
    cancelled: &AtomicBool,
    paused: &AtomicBool,
) -> Result<TrackAudio> {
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
            check(cancelled, paused)?;
        }
    }
    speech.extend(segmenter.cut());
    align::quiet_is_not_voice(&mut voiced, &levels);
    Ok(TrackAudio {
        path: path.to_path_buf(),
        length,
        speech,
        voiced,
        levels,
        envelope,
    })
}

struct TrackAudio {
    path: PathBuf,
    length: usize,
    speech: Vec<Range<usize>>,
    /// Whether each frame holds a voice above the room's noise.
    voiced: Vec<bool>,
    /// Loudness of each frame.
    levels: Vec<f32>,
    envelope: Vec<f32>,
}

/// The fingerprint of the voice in these stretches, if there is enough of it.
fn print_of(
    prints: &mut Voiceprints,
    track: &TrackAudio,
    ranges: &[Range<usize>],
) -> Option<Vec<f32>> {
    let mut audio = Vec::new();
    for range in ranges {
        let room = MAX_PRINT.saturating_sub(audio.len());
        audio.extend(
            track
                .read(range.start..range.end.min(range.start + room))
                .ok()?,
        );
    }
    if audio.len() < MIN_PRINT {
        return None;
    }
    prints
        .of(&audio)
        .inspect_err(|e| warn!("Voice fingerprint failed: {e:#}"))
        .ok()
}

/// One pass of a model over the clips.
struct Words<'a> {
    language: Option<String>,
    vocabulary: &'a [String],
    /// A Whisper model unsure of a clip returns nothing: another decides.
    unsure_is_empty: bool,
    done: usize,
    total: usize,
}

/// How to run `arch` for exact words. Whisper is kept from its two ways of
/// inventing them: when unsure it retries with ever more random choices and
/// keeps the last, and models trained without timestamps talk on past the
/// end of the speech when asked for them.
pub fn word_options(arch: &str, unsure_is_empty: bool) -> RunOptions {
    let whisper = WhisperRunOptions {
        temperature_inc: Some(0.0),
        // Always "no speech"; the confidence below then decides alone.
        no_speech_thold: unsure_is_empty.then_some(-1.0),
        logprob_thold: unsure_is_empty.then_some(UNSURE),
        ..Default::default()
    };
    RunOptions {
        timestamps: TimestampKind::None,
        family: (arch == "whisper").then_some(RunExtension::Whisper(whisper)),
        ..Default::default()
    }
}

impl TrackAudio {
    /// Forget everything recorded after `end`.
    fn end_at(&mut self, end: usize) {
        self.length = self.length.min(end);
        self.speech.retain(|r| r.start < end);
        self.voiced.truncate(end / FRAME);
        self.levels.truncate(end / FRAME);
        self.envelope.truncate(end / align::ENVELOPE_STEP);
        if let Some(last) = self.speech.last_mut() {
            last.end = last.end.min(end);
        }
    }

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
    /// SPEAKER_MODEL=.. [HINGLISH=1] [ENGLISH_MODEL=..] [WHOLE=1] [REPORT=<json>] cargo test --lib meetings::pipeline -- --ignored --nocapture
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
            english_model: std::env::var("ENGLISH_MODEL").ok().map(spec),
            voiceprints: std::env::var("VOICEPRINTS")
                .map_or_else(|_| std::env::temp_dir(), PathBuf::from),
            whole: std::env::var_os("WHOLE").is_some(),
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
        if let Ok(path) = std::env::var("REPORT") {
            std::fs::write(path, serde_json::to_vec_pretty(&outcome.report).unwrap()).unwrap();
        }
        assert_eq!(outcome.skipped, 0);
        assert!(!outcome.lines.is_empty());
    }
}
