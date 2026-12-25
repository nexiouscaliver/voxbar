//! Pure logic that turns two audio tracks into one attributed transcript:
//! where speech is, who is speaking, and which mic lines are only the
//! speakers' sound leaking back into the microphone. No I/O and no models,
//! so all of it is unit-tested.

use super::{TranscriptLine, SPEAKER_OTHERS};
use crate::hindi_script::transliterate_devanagari_to_roman;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

pub const SAMPLE_RATE: usize = 16_000;
pub const FRAME: usize = 480;

const ONSET_FRAMES: usize = 3;
const HANGOVER_FRAMES: usize = 20;
const PAD_SAMPLES: usize = SAMPLE_RATE / 5;
/// Longest clip handed to a model. Every catalog model takes 30 s.
const MAX_CLIP: usize = 28 * SAMPLE_RATE;
/// Where to look for a quiet spot when a long clip must be cut.
const CUT_SEARCH: usize = 6 * SAMPLE_RATE;
const JOIN_GAP: usize = SAMPLE_RATE;
const MIN_PIECE: usize = SAMPLE_RATE * 3 / 10;

pub fn ms(samples: usize) -> i64 {
    (samples * 1000 / SAMPLE_RATE) as i64
}

fn samples(ms: i64) -> usize {
    ms.max(0) as usize * SAMPLE_RATE / 1000
}

/// Turns per-frame voice decisions into speech ranges, incrementally, so the
/// live and final passes segment identically.
#[derive(Default)]
pub struct Segmenter {
    frame: usize,
    voiced_run: usize,
    silent_run: usize,
    start: Option<usize>,
}

impl Segmenter {
    /// Feed the next frame. Returns a finished speech range, in samples.
    pub fn push(&mut self, voiced: bool) -> Option<Range<usize>> {
        self.frame += 1;
        if voiced {
            self.voiced_run += 1;
            self.silent_run = 0;
        } else {
            self.voiced_run = 0;
            self.silent_run += 1;
        }
        match self.start {
            None if self.voiced_run >= ONSET_FRAMES => {
                self.start =
                    Some(((self.frame - ONSET_FRAMES) * FRAME).saturating_sub(PAD_SAMPLES));
                None
            }
            Some(start) if self.silent_run >= HANGOVER_FRAMES => {
                self.start = None;
                Some(start..(self.frame - self.silent_run) * FRAME + PAD_SAMPLES)
            }
            _ => None,
        }
    }

    /// Start of the speech still in progress, if any.
    pub fn open_start(&self) -> Option<usize> {
        self.start
    }

    /// End the speech in progress here (stop, or a live clip grown too long).
    pub fn cut(&mut self) -> Option<Range<usize>> {
        let start = self.start.take()?;
        self.voiced_run = 0;
        Some(start..self.frame * FRAME)
    }
}

/// Cut `audio` into clips no longer than a model accepts, at the quietest
/// spot available so words are not split. Ranges are relative to `audio`.
pub fn split_long(audio: &[f32]) -> Vec<Range<usize>> {
    let mut clips = Vec::new();
    let mut start = 0;
    while audio.len() - start > MAX_CLIP {
        let limit = start + MAX_CLIP;
        let cut = (limit - CUT_SEARCH..limit)
            .step_by(FRAME)
            .min_by(|&a, &b| energy(audio, a).total_cmp(&energy(audio, b)))
            .map_or(limit, |at| at + FRAME / 2);
        clips.push(start..cut);
        start = cut;
    }
    clips.push(start..audio.len());
    clips
}

/// The quietest spot in the middle third, for cutting a clip in two.
pub fn quiet_middle(audio: &[f32]) -> usize {
    (audio.len() / 3..audio.len() * 2 / 3)
        .step_by(FRAME)
        .min_by(|&a, &b| energy(audio, a).total_cmp(&energy(audio, b)))
        .map_or(audio.len() / 2, |at| at + FRAME / 2)
}

fn energy(audio: &[f32], at: usize) -> f32 {
    let end = (at + FRAME).min(audio.len());
    audio
        .get(at..end)
        .unwrap_or(&[])
        .iter()
        .map(|s| s * s)
        .sum()
}

/// One stretch of one voice, on the meeting's sample timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub range: Range<usize>,
    pub speaker: u32,
}

/// The speaker model numbers voices afresh in every window. Map a window's
/// numbers onto the meeting's by who talks at the same moment in the part
/// both windows cover; a voice with no match there is new.
pub fn stitch_window(
    known: &mut Vec<Turn>,
    window: Vec<Turn>,
    overlap: Range<usize>,
    next_speaker: &mut u32,
) {
    let mut shared: HashMap<(u32, u32), usize> = HashMap::new();
    for new in &window {
        for old in known.iter() {
            let time = overlap_len(&clamp(&new.range, &overlap), &clamp(&old.range, &overlap));
            if time > 0 {
                *shared.entry((new.speaker, old.speaker)).or_default() += time;
            }
        }
    }
    let mut pairs: Vec<_> = shared.into_iter().collect();
    pairs.sort_by_key(|&(pair, time)| (std::cmp::Reverse(time), pair));
    let mut names: BTreeMap<u32, u32> = BTreeMap::new();
    for ((new, old), _) in pairs {
        if !names.contains_key(&new) && !names.values().any(|&taken| taken == old) {
            names.insert(new, old);
        }
    }
    // Each window owns the timeline from the middle of its overlap onward.
    let seam = (overlap.start + overlap.end) / 2;
    known.retain_mut(|turn| {
        turn.range.end = turn.range.end.min(seam);
        turn.range.start < turn.range.end
    });
    for mut turn in window {
        turn.range.start = turn.range.start.max(seam);
        if turn.range.start >= turn.range.end {
            continue;
        }
        turn.speaker = *names.entry(turn.speaker).or_insert_with(|| {
            let id = *next_speaker;
            *next_speaker += 1;
            id
        });
        known.push(turn);
    }
}

fn clamp(range: &Range<usize>, to: &Range<usize>) -> Range<usize> {
    range.start.max(to.start)..range.end.min(to.end)
}

fn overlap_len(a: &Range<usize>, b: &Range<usize>) -> usize {
    a.end.min(b.end).saturating_sub(a.start.max(b.start))
}

/// Divide speech between voices: cut where the speaker changes, then join
/// neighbouring pieces of the same voice so the model gets full sentences.
pub fn assign_speakers(speech: &[Range<usize>], turns: &[Turn]) -> Vec<Turn> {
    let mut turns = turns.to_vec();
    turns.sort_by_key(|t| (t.range.start, t.range.end));
    let mut pieces: Vec<Turn> = Vec::new();
    for range in speech {
        let mut cuts = vec![range.start];
        for pair in turns.windows(2) {
            if pair[0].speaker != pair[1].speaker {
                let at = (pair[0].range.end + pair[1].range.start) / 2;
                let last = *cuts.last().unwrap_or(&range.start);
                if at >= last + MIN_PIECE && at + MIN_PIECE <= range.end {
                    cuts.push(at);
                }
            }
        }
        cuts.push(range.end);
        for cut in cuts.windows(2) {
            let piece = cut[0]..cut[1];
            let speaker = speaker_of(&piece, &turns)
                .or_else(|| pieces.last().map(|p| p.speaker))
                .unwrap_or(1);
            match pieces.last_mut() {
                Some(last)
                    if last.speaker == speaker
                        && piece.start.saturating_sub(last.range.end) <= JOIN_GAP
                        && piece.end - last.range.start <= MAX_CLIP =>
                {
                    last.range.end = piece.end;
                }
                _ => pieces.push(Turn {
                    range: piece,
                    speaker,
                }),
            }
        }
    }
    pieces
}

/// Who speaks most in `piece`, or whoever is nearest when the speaker model
/// marked nobody there.
fn speaker_of(piece: &Range<usize>, turns: &[Turn]) -> Option<u32> {
    let mut time: BTreeMap<u32, usize> = BTreeMap::new();
    for turn in turns {
        let len = overlap_len(piece, &turn.range);
        if len > 0 {
            *time.entry(turn.speaker).or_default() += len;
        }
    }
    if let Some((speaker, _)) = time.into_iter().max_by_key(|&(_, len)| len) {
        return Some(speaker);
    }
    turns
        .iter()
        .min_by_key(|t| {
            t.range.start.saturating_sub(piece.end) + piece.start.saturating_sub(t.range.end)
        })
        .map(|t| t.speaker)
}

/// An echo is heard at the moment the call says it. Word times are estimated
/// from their place in the line, so allow for uneven speech. Repeating the
/// call's words later is the user talking.
const ECHO_WINDOW_MS: i64 = 4_000;
/// Shared words in a row that mark an echo. Shorter runs are the common
/// words any two sentences share.
const ECHO_RUN: usize = 3;
/// Words between echoes worth keeping. Shorter runs are the two passes
/// hearing one word differently.
const OWN_RUN: usize = 4;

/// Take out of the mic lines whatever only repeats the call at that moment:
/// on open speakers the mic hears the other side too. Works word by word, so
/// a line holding both an echo and the user's own words keeps the latter.
pub fn remove_echo(mic: Vec<TranscriptLine>, call: &[TranscriptLine]) -> Vec<TranscriptLine> {
    mic.into_iter()
        .filter_map(|mut line| {
            line.text = own_words(&line, call)?;
            Some(line)
        })
        .collect()
}

fn own_words(line: &TranscriptLine, call: &[TranscriptLine]) -> Option<String> {
    // Each written word with its comparable form; punctuation has none.
    let said: Vec<(&str, String)> = line
        .text
        .split_whitespace()
        .map(|w| (w, normalize(w)))
        .filter(|(_, n)| !n.is_empty())
        .collect();
    if said.is_empty() {
        return None;
    }
    let heard: Vec<(i64, String)> = call
        .iter()
        .filter(|c| {
            c.start_ms <= line.end_ms + ECHO_WINDOW_MS && c.end_ms + ECHO_WINDOW_MS >= line.start_ms
        })
        .flat_map(|c| {
            let words = c.text.split_whitespace().map(normalize);
            timed(c, words.filter(|n| !n.is_empty()).collect())
        })
        .collect();
    let words = timed(line, said.iter().map(|(_, n)| n.clone()).collect());
    let mut echo = shared_words(&words, &heard);
    if echo.iter().all(|&e| e) {
        return None;
    }
    flip_short_runs(&mut echo, true, ECHO_RUN);
    if !echo.contains(&true) {
        return Some(line.text.clone());
    }
    flip_short_runs(&mut echo, false, OWN_RUN);
    let kept: Vec<&str> = said
        .iter()
        .zip(&echo)
        .filter(|(_, &echo)| !echo)
        .map(|((word, _), _)| *word)
        .collect();
    (!kept.is_empty()).then(|| kept.join(" "))
}

/// Words with their estimated times, spread evenly over the line.
fn timed(line: &TranscriptLine, words: Vec<String>) -> Vec<(i64, String)> {
    let count = words.len().max(1) as i64;
    let length = line.end_ms - line.start_ms;
    words
        .into_iter()
        .enumerate()
        .map(|(i, word)| (line.start_ms + length * i as i64 / count, word))
        .collect()
}

fn normalize(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Hindi in Roman letters, without the scraps the Hinglish model leaves at
/// the end of a clip: "nan", or a word in a script nobody spoke.
pub fn tidy_hinglish(text: &str) -> String {
    let foreign = |c: char| {
        c.is_alphabetic()
            && !matches!(c, '\0'..='\u{024F}' | '\u{0900}'..='\u{097F}' | '\u{1E00}'..='\u{1EFF}')
    };
    let words: Vec<&str> = text
        .split_whitespace()
        .filter(|word| !word.contains(foreign))
        .collect();
    let mut text = words.join(" ");
    while let Some(rest) = text.strip_suffix("nan") {
        if rest.ends_with(char::is_alphabetic) {
            break;
        }
        text.truncate(rest.trim_end().len());
    }
    transliterate_devanagari_to_roman(&text)
}

/// Hinglish has no fixed spelling: the two passes may write "karein" and
/// "karen" for one word.
fn same_word(a: &str, b: &str) -> bool {
    a == b
        || (a.chars().count().min(b.chars().count()) >= 4
            && strsim::normalized_levenshtein(a, b) >= 0.75)
}

/// Flip every run of `value` shorter than `shortest`.
fn flip_short_runs(flags: &mut [bool], value: bool, shortest: usize) {
    for run in flags.chunk_by_mut(|a, b| a == b) {
        if run[0] == value && run.len() < shortest {
            run.fill(!value);
        }
    }
}

/// Which words of `a` belong to the longest common subsequence with `b`,
/// counting only words said at about the same time.
fn shared_words(a: &[(i64, String)], b: &[(i64, String)]) -> Vec<bool> {
    let same = |i: usize, j: usize| {
        (a[i].0 - b[j].0).abs() <= ECHO_WINDOW_MS && same_word(&a[i].1, &b[j].1)
    };
    let width = b.len() + 1;
    let mut best = vec![0u32; (a.len() + 1) * width];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            best[i * width + j] = if same(i, j) {
                best[(i + 1) * width + j + 1] + 1
            } else {
                best[(i + 1) * width + j].max(best[i * width + j + 1])
            };
        }
    }
    let mut shared = vec![false; a.len()];
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if same(i, j) {
            shared[i] = true;
            i += 1;
            j += 1;
        } else if best[(i + 1) * width + j] >= best[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    shared
}

/// Samples per loudness value in the envelopes `hears_call` compares.
pub const ENVELOPE_STEP: usize = SAMPLE_RATE / 20;

pub fn loudness(step: &[f32]) -> f32 {
    (step.iter().map(|s| s * s).sum::<f32>() / step.len().max(1) as f32 + 1e-10).ln()
}

/// Whether the mic hears the call (open speakers): while the call talks, the
/// mic's loudness then follows it, a little later. Only those moments count;
/// the user's own voice, louder and in between, would hide the echo.
pub fn hears_call(mic: &[f32], call: &[f32], call_speech: &[Range<usize>]) -> bool {
    let steps: Vec<usize> = call_speech
        .iter()
        .flat_map(|r| r.start / ENVELOPE_STEP..r.end / ENVELOPE_STEP)
        .collect();
    (0..=10).any(|lag| {
        let (mic, call): (Vec<f32>, Vec<f32>) = steps
            .iter()
            .filter_map(|&at| Some((*mic.get(at + lag)?, *call.get(at)?)))
            .unzip();
        correlation(&mic, &call) > ECHO_CORRELATION
    })
}

const ECHO_CORRELATION: f32 = 0.4;

fn correlation(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    if n < 40 {
        return 0.0;
    }
    let (a, b) = (&a[..n], &b[..n]);
    let mean = |v: &[f32]| v.iter().sum::<f32>() / n as f32;
    let (ma, mb) = (mean(a), mean(b));
    let (mut top, mut va, mut vb) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        top += (x - ma) * (y - mb);
        va += (x - ma) * (x - ma);
        vb += (y - mb) * (y - mb);
    }
    if va <= f32::EPSILON || vb <= f32::EPSILON {
        return 0.0;
    }
    top / (va * vb).sqrt()
}

/// Cut mic speech where the call starts and stops talking, so the user's own
/// words and the call's echo land in separate lines and only the echo is
/// dropped.
pub fn cut_at_call_speech(mic: &[Range<usize>], call: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut edges: Vec<usize> = call.iter().flat_map(|r| [r.start, r.end]).collect();
    edges.sort_unstable();
    let mut out = Vec::new();
    for range in mic {
        let mut start = range.start;
        for &edge in &edges {
            if edge >= start + MIN_PIECE && edge + MIN_PIECE <= range.end {
                out.push(start..edge);
                start = edge;
            }
        }
        out.push(start..range.end);
    }
    out
}

/// Least voice, in frames, that makes a piece worth transcribing: a quarter
/// of a second. Models invent words for the near-silent scraps below it.
const MIN_OWN_FRAMES: usize = 8;
/// An echo trails the call by up to this many frames.
const ECHO_TAIL_FRAMES: usize = 8;
/// How far above the room's noise a voice is, in `loudness` units (8 dB).
const ABOVE_NOISE: f32 = 1.84;

/// The voice detector stays on for a moment after a sound ends. Clear the
/// frames that are no louder than the track's background.
pub fn quiet_is_not_voice(voiced: &mut [bool], levels: &[f32]) {
    let mut sorted = levels.to_vec();
    sorted.sort_by(f32::total_cmp);
    let Some(&noise) = sorted.get(sorted.len() / 10) else {
        return;
    };
    for (voice, &level) in voiced.iter_mut().zip(levels) {
        *voice &= level > noise + ABOVE_NOISE;
    }
}

/// Whether a piece of mic speech between the call's lines holds the user's
/// voice rather than the tail of an echo. A piece during the call's speech
/// always stays: the user may be talking over it, and its words decide.
pub fn own_voice(
    piece: &Range<usize>,
    mic_voiced: &[bool],
    call_speech: &[Range<usize>],
    call_voiced: &[bool],
) -> bool {
    if call_speech.iter().any(|r| overlap_len(piece, r) > 0) {
        return true;
    }
    let call_talks = |frame: usize| {
        let end = (frame + 1).min(call_voiced.len());
        let start = frame.saturating_sub(ECHO_TAIL_FRAMES).min(end);
        call_voiced[start..end].contains(&true)
    };
    (piece.start / FRAME..piece.end / FRAME)
        .filter(|&f| mic_voiced.get(f) == Some(&true) && !call_talks(f))
        .count()
        >= MIN_OWN_FRAMES
}

/// Merge the tracks in time order, joining a speaker's consecutive lines
/// into one paragraph.
pub fn merge_lines(mut lines: Vec<TranscriptLine>) -> Vec<TranscriptLine> {
    const PARAGRAPH_GAP_MS: i64 = 2_000;
    const PARAGRAPH_MAX_MS: i64 = 60_000;
    lines.retain(|l| !l.text.trim().is_empty());
    lines.sort_by_key(|l| (l.start_ms, l.end_ms));
    let mut out: Vec<TranscriptLine> = Vec::new();
    for line in lines {
        match out.last_mut() {
            Some(last)
                if last.speaker == line.speaker
                    && line.start_ms - last.end_ms <= PARAGRAPH_GAP_MS
                    && line.end_ms - last.start_ms <= PARAGRAPH_MAX_MS =>
            {
                last.text.push(' ');
                last.text.push_str(line.text.trim());
                last.end_ms = last.end_ms.max(line.end_ms);
            }
            _ => out.push(TranscriptLine {
                text: line.text.trim().to_string(),
                ..line
            }),
        }
    }
    out
}

/// Number remote voices 1, 2, 3 by who speaks first.
pub fn speaker_keys(pieces: &[Turn], separated: bool) -> Vec<String> {
    let mut order: Vec<u32> = Vec::new();
    pieces
        .iter()
        .map(|piece| {
            if !separated {
                return SPEAKER_OTHERS.to_string();
            }
            let at = order
                .iter()
                .position(|&s| s == piece.speaker)
                .unwrap_or_else(|| {
                    order.push(piece.speaker);
                    order.len() - 1
                });
            format!("s{}", at + 1)
        })
        .collect()
}

pub fn turn_from_ms(start_ms: i64, end_ms: i64, offset: usize, speaker: u32) -> Turn {
    Turn {
        range: offset + samples(start_ms)..offset + samples(end_ms),
        speaker,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: usize = SAMPLE_RATE;

    fn line(speaker: &str, start_ms: i64, end_ms: i64, text: &str) -> TranscriptLine {
        TranscriptLine {
            speaker: speaker.into(),
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    fn turn(start: usize, end: usize, speaker: u32) -> Turn {
        Turn {
            range: start * S..end * S,
            speaker,
        }
    }

    #[test]
    fn segmenter_ignores_clicks_and_keeps_short_pauses_together() {
        let mut seg = Segmenter::default();
        let mut found = Vec::new();
        let pattern = [
            (2, true),
            (40, false),
            (30, true),
            (10, false),
            (30, true),
            (30, false),
        ];
        for (count, voiced) in pattern {
            for _ in 0..count {
                found.extend(seg.push(voiced));
            }
        }
        // The 2-frame click is ignored; the 10-frame pause does not split.
        assert_eq!(
            found,
            vec![42 * FRAME - PAD_SAMPLES..112 * FRAME + PAD_SAMPLES]
        );
        assert_eq!(seg.open_start(), None);
    }

    #[test]
    fn segmenter_cut_returns_speech_in_progress() {
        let mut seg = Segmenter::default();
        for _ in 0..50 {
            assert_eq!(seg.push(true), None);
        }
        assert_eq!(seg.cut(), Some(0..50 * FRAME));
        assert_eq!(seg.cut(), None);
    }

    #[test]
    fn long_speech_is_cut_in_the_quiet_spot_without_losing_samples() {
        let mut audio = vec![0.5f32; 40 * S];
        audio[25 * S..25 * S + 2 * FRAME].fill(0.0);
        let clips = split_long(&audio);
        assert_eq!(clips.len(), 2);
        assert!((25 * S..25 * S + 2 * FRAME).contains(&clips[0].end));
        assert_eq!(clips[0].end, clips[1].start);
        assert_eq!(clips[1].end, 40 * S);
        assert!(clips.iter().all(|c| c.len() <= MAX_CLIP));
    }

    #[test]
    fn clips_are_halved_at_a_pause() {
        let mut audio = vec![0.5f32; 12 * S];
        audio[7 * S..7 * S + 2 * FRAME].fill(0.0);
        assert!((7 * S..7 * S + 2 * FRAME).contains(&quiet_middle(&audio)));
    }

    #[test]
    fn windows_keep_the_same_person_under_one_number() {
        let mut known = vec![turn(0, 50, 1), turn(50, 80, 2), turn(80, 100, 1)];
        let mut next = 3;
        // The second window starts at 60 s and numbers the voices the other
        // way round, plus someone new.
        let window = vec![turn(60, 80, 1), turn(80, 110, 2), turn(110, 130, 3)];
        stitch_window(&mut known, window, 60 * S..100 * S, &mut next);
        assert_eq!(
            known,
            vec![
                turn(0, 50, 1),
                turn(50, 80, 2),
                turn(80, 110, 1),
                turn(110, 130, 3)
            ]
        );
        assert_eq!(next, 4);
    }

    #[test]
    fn speech_is_cut_where_the_speaker_changes() {
        let pieces = assign_speakers(&[0..20 * S], &[turn(0, 9, 4), turn(11, 20, 7)]);
        assert_eq!(pieces, vec![turn(0, 10, 4), turn(10, 20, 7)]);
        assert_eq!(speaker_keys(&pieces, true), ["s1", "s2"]);
        assert_eq!(speaker_keys(&pieces, false), ["others", "others"]);
    }

    #[test]
    fn unmarked_speech_goes_to_the_nearest_voice_and_nothing_is_dropped() {
        let pieces = assign_speakers(
            &[0..2 * S, 30 * S..32 * S],
            &[turn(0, 2, 1), turn(33, 40, 2)],
        );
        assert_eq!(pieces, vec![turn(0, 2, 1), turn(30, 32, 2)]);
        assert_eq!(assign_speakers(&[0..S], &[]).len(), 1);
    }

    #[test]
    fn echo_is_dropped_and_the_users_words_are_kept() {
        let call = [line(
            "s1",
            0,
            5_000,
            "Let's move the launch to Friday, if QA agrees.",
        )];
        let mic = vec![
            line(
                "me",
                200,
                5_200,
                "lets move the launch to friday if QA agree",
            ),
            line("me", 5_100, 6_000, "Friday works for me."),
            line("me", 4_000, 4_300, "Okay."),
            line(
                "me",
                60_000,
                63_000,
                "Let's move the launch to Friday, if QA agrees.",
            ),
        ];
        let kept: Vec<_> = remove_echo(mic, &call)
            .into_iter()
            .map(|l| l.start_ms)
            .collect();
        assert_eq!(kept, [5_100, 4_000, 60_000]);
    }

    #[test]
    fn users_words_survive_in_a_line_that_also_holds_echo() {
        let call = [
            line(
                "s3",
                3_000,
                7_000,
                "Roughly 2% of active users, mostly on Android 9.",
            ),
            line("s1", 7_000, 11_000, "Then we should not ship on Thursday."),
        ];
        let mic = vec![line(
            "me",
            0,
            15_000,
            "How many customers are affected by that? Roughly 2% of active users, mostly on \
             Android nine. Then we should not ship on Thursday. I agree, I'll tell the sales \
             team on Monday.",
        )];
        assert_eq!(
            remove_echo(mic, &call)[0].text,
            "How many customers are affected by that? I agree, I'll tell the sales team on Monday."
        );
    }

    #[test]
    fn hinglish_is_tidied_without_touching_words() {
        for (raw, tidy) in [
            (
                "Ek achchhi team aur customer.nan",
                "Ek achchhi team aur customer.",
            ),
            ("rahne vaale log ab. \u{432}nan", "rahne vaale log ab."),
            (
                "kaamyaab nahin hai. \u{d575} \u{d575}nan",
                "kaamyaab nahin hai.",
            ),
            ("oopar hota hai. nan", "oopar hota hai."),
            ("Order one Punjabi butternan", "Order one Punjabi butternan"),
            ("nan", ""),
            ("यह office है", "yah office hai"),
        ] {
            assert_eq!(tidy_hinglish(raw), tidy);
        }
    }

    #[test]
    fn echo_is_found_despite_hinglish_spelling() {
        let call = [line(
            "s1",
            0,
            5_000,
            "Kal ka meeting postpone karein, client busy rahega",
        )];
        let mic = vec![line(
            "me",
            200,
            5_200,
            "kal ka meeting postpone karen client busy raheega",
        )];
        assert_eq!(remove_echo(mic, &call), vec![]);
        let reply = "Thik hai, main client ko bata deta hoon";
        let mic = vec![line("me", 5_200, 8_000, reply)];
        assert_eq!(remove_echo(mic, &call)[0].text, reply);
    }

    #[test]
    fn repeating_a_phrase_from_earlier_is_not_echo() {
        let call = [line(
            "s3",
            57_070,
            61_280,
            "I can own the Android fix and share a test build.",
        )];
        let text = "Perfect. So the action items are refunds for billing, the Android fix, and \
                    the cost breakdown.";
        let mic = vec![line("me", 61_280, 68_600, text)];
        assert_eq!(remove_echo(mic, &call)[0].text, text);
    }

    #[test]
    fn echo_detection_tells_speakers_from_headphones() {
        // Bursts of noise-like signal with an irregular rhythm.
        let burst = |seed: usize| -> Vec<f32> {
            (0..60 * S)
                .map(|i| {
                    let block = i / (S / 3);
                    let on = (block * 7919 + seed * 104_729) % 13 < 6;
                    let noise = ((i * 1_103_515_245 + 12_345) % 65_536) as f32 / 65_536.0 - 0.5;
                    if on {
                        noise * 0.4
                    } else {
                        noise * 0.001
                    }
                })
                .collect()
        };
        let envelope =
            |audio: &[f32]| -> Vec<f32> { audio.chunks(ENVELOPE_STEP).map(loudness).collect() };
        let call = burst(1);
        let mut echo = vec![0.0; S / 10];
        echo.extend(call.iter().map(|s| s * 0.1));
        let call = envelope(&call);
        // The call talks in the first 40 s; then the user does, far louder.
        let speech = [0..40 * S];
        for (i, sample) in echo.iter_mut().enumerate().skip(41 * S) {
            *sample = if i % 2 == 0 { 0.8 } else { -0.8 };
        }
        assert!(hears_call(&envelope(&echo), &call, &speech));
        assert!(!hears_call(&envelope(&burst(5)), &call, &speech));
        assert!(!hears_call(&envelope(&vec![0.0; 60 * S]), &call, &speech));
    }

    #[test]
    fn mic_speech_is_cut_at_call_edges() {
        let cuts = cut_at_call_speech(&[0..10 * S], &[2 * S..6 * S]);
        assert_eq!(cuts, vec![0..2 * S, 2 * S..6 * S, 6 * S..10 * S]);
    }

    #[test]
    fn echo_tails_are_not_the_users_voice() {
        // The detector lags: still "voice" after the room has gone quiet.
        let mut lagging = vec![false, true, true, true, false];
        quiet_is_not_voice(&mut lagging, &[-9.0, -3.0, -2.5, -8.8, -9.1]);
        assert_eq!(lagging, [false, true, true, false, false]);

        // The call talks in frames 0..50 and 70..120; the mic hears it four
        // frames late, and in the second case the user answers in between.
        let call_voiced: Vec<bool> = (0..130).map(|f| f < 50 || (70..120).contains(&f)).collect();
        let call_speech = [0..55 * FRAME, 68 * FRAME..125 * FRAME];
        let gap = 55 * FRAME..68 * FRAME;
        let echo: Vec<bool> = (0..130)
            .map(|f: usize| call_voiced[f.saturating_sub(4)])
            .collect();
        assert!(!own_voice(&gap, &echo, &call_speech, &call_voiced));
        let answer: Vec<bool> = (0..130).map(|f| echo[f] || (58..68).contains(&f)).collect();
        assert!(own_voice(&gap, &answer, &call_speech, &call_voiced));
        assert!(own_voice(
            &(10 * FRAME..20 * FRAME),
            &echo,
            &call_speech,
            &call_voiced
        ));
    }

    #[test]
    fn merging_orders_by_time_and_joins_one_voice() {
        let merged = merge_lines(vec![
            line("s1", 4_000, 5_000, "there."),
            line("me", 6_000, 7_000, "Hi."),
            line("s1", 1_000, 3_500, "Hello"),
            line("me", 8_000, 8_100, "  "),
        ]);
        assert_eq!(
            merged,
            vec![
                line("s1", 1_000, 5_000, "Hello there."),
                line("me", 6_000, 7_000, "Hi.")
            ]
        );
    }
}
