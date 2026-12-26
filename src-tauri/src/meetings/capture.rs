//! Records the microphone and the call to disk while the meeting runs. The
//! Swift bridge delivers audio; one writer thread resamples it, keeps both
//! tracks on the same timeline, and saves every couple of seconds so a crash
//! costs moments, not the meeting.

use super::align::SAMPLE_RATE;
use crate::audio_toolkit::audio::FrameResampler;
use anyhow::{anyhow, Context, Result};
use log::{error, info, warn};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const MIC_FILE: &str = "me.wav";
pub const SYSTEM_FILE: &str = "others.wav";

const SAVE_EVERY: Duration = Duration::from_secs(2);
const LEVELS_EVERY: Duration = Duration::from_millis(200);
/// Clock disagreement tolerated before a track is put back in step.
const MAX_SKEW_SECS: f64 = 0.1;
/// Louder than digital silence: proof the source really delivers sound.
const HEARD_LEVEL: f32 = 0.0005;
const WAV_HEADER: u64 = 44;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    Mic,
    System,
}

/// What the recording reports while it runs.
#[derive(Debug, Clone, Default)]
pub struct CaptureStatus {
    pub elapsed_ms: u64,
    pub mic_level: f32,
    pub system_level: f32,
    pub mic_heard: bool,
    pub system_heard: bool,
    pub mic_name: Option<String>,
    pub mic_error: Option<String>,
    pub system_error: Option<String>,
    /// The disk refused a write; the recording ended here.
    pub write_error: Option<String>,
}

/// 16 kHz audio for live transcription, stamped with its place in the meeting.
pub struct LiveAudio {
    pub track: Track,
    pub position: usize,
    pub samples: Vec<f32>,
}

enum Message {
    Audio {
        track: Track,
        samples: Vec<f32>,
        rate: u32,
        host: f64,
    },
    Event {
        code: i32,
        detail: String,
    },
    Stop {
        host: f64,
    },
}

/// A finished recording.
pub struct Recorded {
    pub duration_ms: u64,
    pub status: CaptureStatus,
}

pub struct Capture {
    source: Option<bridge::Source>,
    messages: mpsc::Sender<Message>,
    writer: Option<JoinHandle<Recorded>>,
}

impl Capture {
    pub fn start(
        dir: &Path,
        mic: Option<&str>,
        live: Option<mpsc::Sender<LiveAudio>>,
        on_status: impl Fn(&CaptureStatus) + Send + 'static,
    ) -> Result<Self> {
        let mic_track = TrackWriter::create(&dir.join(MIC_FILE))?;
        let system_track = TrackWriter::create(&dir.join(SYSTEM_FILE))?;
        let (messages, inbox) = mpsc::channel();
        let started = bridge::now();
        let source = bridge::Source::start(mic, messages.clone())?;
        let writer = std::thread::Builder::new()
            .name("meeting-writer".into())
            .spawn(move || run_writer(inbox, started, mic_track, system_track, live, on_status))?;
        Ok(Self {
            source: Some(source),
            messages,
            writer: Some(writer),
        })
    }

    pub fn stop(mut self) -> Result<Recorded> {
        self.finish()
            .ok_or_else(|| anyhow!("the meeting writer stopped unexpectedly"))
    }

    fn finish(&mut self) -> Option<Recorded> {
        let host = bridge::now();
        self.source.take();
        let _ = self.messages.send(Message::Stop { host });
        self.writer.take()?.join().ok()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.finish();
    }
}

fn run_writer(
    inbox: mpsc::Receiver<Message>,
    started: f64,
    mut mic: TrackWriter,
    mut system: TrackWriter,
    live: Option<mpsc::Sender<LiveAudio>>,
    on_status: impl Fn(&CaptureStatus),
) -> Recorded {
    let mut status = CaptureStatus::default();
    let mut last_save = Instant::now();
    let mut last_levels = Instant::now();
    let end = loop {
        let message = match inbox.recv_timeout(LEVELS_EVERY) {
            Ok(message) => Some(message),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break bridge::now(),
        };
        match message {
            Some(Message::Audio {
                track,
                samples,
                rate,
                host,
            }) if status.write_error.is_none() => {
                let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                let (writer, level, heard) = match track {
                    Track::Mic => (&mut mic, &mut status.mic_level, &mut status.mic_heard),
                    Track::System => (
                        &mut system,
                        &mut status.system_level,
                        &mut status.system_heard,
                    ),
                };
                *level = level.max(peak);
                *heard |= peak > HEARD_LEVEL;
                let result = writer.push(&samples, rate, host - started, |position, frame| {
                    if let Some(live) = &live {
                        let _ = live.send(LiveAudio {
                            track,
                            position,
                            samples: frame.to_vec(),
                        });
                    }
                });
                if let Err(e) = result {
                    error!("Meeting recording write failed: {e:#}");
                    status.write_error = Some(format!("{e:#}"));
                }
            }
            Some(Message::Audio { .. }) | None => {}
            Some(Message::Event { code, detail }) => note_event(&mut status, code, detail),
            Some(Message::Stop { host }) => break host,
        }
        if last_save.elapsed() >= SAVE_EVERY {
            last_save = Instant::now();
            for writer in [&mut mic, &mut system] {
                if let Err(e) = writer.save() {
                    error!("Meeting recording save failed: {e:#}");
                    status.write_error = Some(format!("{e:#}"));
                }
            }
        }
        if last_levels.elapsed() >= LEVELS_EVERY {
            last_levels = Instant::now();
            status.elapsed_ms = ((bridge::now() - started).max(0.0) * 1000.0) as u64;
            on_status(&status);
            status.mic_level = 0.0;
            status.system_level = 0.0;
        }
    };
    let length = if status.write_error.is_some() {
        mic.written.max(system.written)
    } else {
        ((end - started).max(0.0) * SAMPLE_RATE as f64) as usize
    };
    for writer in [&mut mic, &mut system] {
        if let Err(e) = writer.finish(length) {
            error!("Closing a meeting track failed: {e:#}");
            status.write_error.get_or_insert(format!("{e:#}"));
        }
    }
    Recorded {
        duration_ms: (length * 1000 / SAMPLE_RATE) as u64,
        status,
    }
}

// Codes of MeetingCaptureEvent in swift/meeting_capture.swift.
fn note_event(status: &mut CaptureStatus, code: i32, detail: String) {
    if code == 4 && status.mic_error.as_ref() == Some(&detail) {
        return;
    }
    info!("Meeting capture event {code}: {detail}");
    match code {
        1 | 5 => status.system_error = None,
        2 => status.mic_error = None,
        3 => status.system_error = Some(detail),
        4 => {
            status.mic_error = Some(detail);
            status.mic_name = None;
        }
        6 => {
            status.mic_error = None;
            status.mic_name = Some(detail);
        }
        _ => warn!("Unknown meeting capture event {code}"),
    }
}

/// One track on disk: 16 kHz mono 16-bit WAV, aligned to the meeting clock.
struct TrackWriter {
    wav: hound::WavWriter<BufWriter<File>>,
    resampler: Option<(u32, FrameResampler)>,
    /// Samples on disk.
    written: usize,
    /// Meeting time of the next input sample, in seconds.
    next: f64,
}

impl TrackWriter {
    fn create(path: &Path) -> Result<Self> {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE as u32,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        Ok(Self {
            wav: hound::WavWriter::create(path, spec)
                .with_context(|| format!("creating {}", path.display()))?,
            resampler: None,
            written: 0,
            next: 0.0,
        })
    }

    /// `at` is when these samples were captured, in meeting seconds. A gap (a
    /// device switch) becomes silence and an overlap is trimmed, so a word at
    /// 12:34 on one track is at 12:34 on the other.
    fn push(
        &mut self,
        mut samples: &[f32],
        rate: u32,
        at: f64,
        mut on_frame: impl FnMut(usize, &[f32]),
    ) -> Result<()> {
        if self.resampler.as_ref().is_some_and(|(r, _)| *r != rate) {
            self.flush(&mut on_frame)?;
        }
        let skew = at - self.next;
        if skew > MAX_SKEW_SECS {
            self.flush(&mut on_frame)?;
            self.pad_to((at * SAMPLE_RATE as f64) as usize)?;
            self.next = at;
        } else if skew < -MAX_SKEW_SECS {
            let late = ((-skew * rate as f64) as usize).min(samples.len());
            samples = &samples[late..];
        }
        self.next += samples.len() as f64 / rate as f64;

        let (_, resampler) = self.resampler.get_or_insert_with(|| {
            let frame = Duration::from_millis(30);
            (rate, FrameResampler::new(rate as usize, SAMPLE_RATE, frame))
        });
        let mut result = Ok(());
        let (wav, written) = (&mut self.wav, &mut self.written);
        resampler.push(samples, |frame| {
            if result.is_ok() {
                result = write_frame(wav, written, frame, &mut on_frame);
            }
        });
        result
    }

    fn flush(&mut self, on_frame: &mut impl FnMut(usize, &[f32])) -> Result<()> {
        let Some((_, mut resampler)) = self.resampler.take() else {
            return Ok(());
        };
        let mut result = Ok(());
        resampler.finish(|frame| {
            if result.is_ok() {
                result = write_frame(&mut self.wav, &mut self.written, frame, on_frame);
            }
        });
        result
    }

    fn pad_to(&mut self, length: usize) -> Result<()> {
        while self.written < length {
            self.wav.write_sample(0i16)?;
            self.written += 1;
        }
        Ok(())
    }

    /// Bring the file and its header up to date, playable as it stands.
    fn save(&mut self) -> Result<()> {
        Ok(self.wav.flush()?)
    }

    fn finish(&mut self, length: usize) -> Result<()> {
        self.flush(&mut |_, _| {})?;
        self.pad_to(length)?;
        self.save()
    }
}

fn write_frame(
    wav: &mut hound::WavWriter<BufWriter<File>>,
    written: &mut usize,
    frame: &[f32],
    on_frame: &mut impl FnMut(usize, &[f32]),
) -> Result<()> {
    on_frame(*written, frame);
    for sample in frame {
        wav.write_sample((sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)?;
    }
    *written += frame.len();
    Ok(())
}

/// After a crash the audio can run past what the header claims. Make the
/// header match the file, and return the length in milliseconds.
pub fn repair_wav(path: &Path) -> Result<u64> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let length = file.metadata()?.len();
    if length < WAV_HEADER {
        return Err(anyhow!("{} has no audio", path.display()));
    }
    let data = (length - WAV_HEADER) & !1;
    file.seek(SeekFrom::Start(4))?;
    file.write_all(&((WAV_HEADER - 8 + data) as u32).to_le_bytes())?;
    file.seek(SeekFrom::Start(WAV_HEADER - 4))?;
    file.write_all(&(data as u32).to_le_bytes())?;
    Ok(data / 2 * 1000 / SAMPLE_RATE as u64)
}

pub fn supported() -> bool {
    bridge::supported()
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod bridge {
    use super::{Message, Track};
    use anyhow::{anyhow, Result};
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::sync::mpsc::Sender;

    type AudioCallback = extern "C" fn(*mut c_void, i32, *const f32, i32, f64, f64);
    type EventCallback = extern "C" fn(*mut c_void, i32, *const c_char);

    extern "C" {
        fn meeting_capture_supported() -> i32;
        fn meeting_capture_now() -> f64;
        fn meeting_capture_start(
            context: *mut c_void,
            mic_name: *const c_char,
            audio: AudioCallback,
            event: EventCallback,
            error: *mut *mut c_char,
        ) -> *mut c_void;
        fn meeting_capture_stop(handle: *mut c_void);
    }

    pub fn supported() -> bool {
        // SAFETY: takes nothing and only reads the OS version.
        unsafe { meeting_capture_supported() == 1 }
    }

    pub fn now() -> f64 {
        // SAFETY: takes nothing and only reads the host clock.
        unsafe { meeting_capture_now() }
    }

    pub struct Source {
        handle: *mut c_void,
        context: *mut Sender<Message>,
    }

    // SAFETY: the bridge serializes start/stop itself, and `Sender` is Send
    // and Sync, so the context may be used from its audio queues.
    unsafe impl Send for Source {}

    impl Source {
        pub fn start(mic: Option<&str>, messages: Sender<Message>) -> Result<Self> {
            let mic = mic.map(CString::new).transpose()?;
            let context = Box::into_raw(Box::new(messages));
            let mut error: *mut c_char = std::ptr::null_mut();
            // SAFETY: the context outlives the capture (freed in Drop after
            // stop, or below when nothing started); `mic` and `error` live
            // through the call.
            let handle = unsafe {
                meeting_capture_start(
                    context.cast(),
                    mic.as_ref().map_or(std::ptr::null(), |m| m.as_ptr()),
                    on_audio,
                    on_event,
                    &mut error,
                )
            };
            if handle.is_null() {
                // SAFETY: a failed start leaves no callback running, and a
                // non-null error is a strdup'd string we own.
                let reason = unsafe {
                    drop(Box::from_raw(context));
                    if error.is_null() {
                        "unknown error".to_string()
                    } else {
                        let text = CStr::from_ptr(error).to_string_lossy().into_owned();
                        libc::free(error.cast());
                        text
                    }
                };
                return Err(anyhow!(reason));
            }
            Ok(Self { handle, context })
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            // SAFETY: stop guarantees no callback runs after it returns, so
            // the context is no longer shared.
            unsafe {
                meeting_capture_stop(self.handle);
                drop(Box::from_raw(self.context));
            }
        }
    }

    extern "C" fn on_audio(
        context: *mut c_void,
        track: i32,
        samples: *const f32,
        count: i32,
        rate: f64,
        host: f64,
    ) {
        // SAFETY: the bridge passes our context back with `count` valid
        // samples, for the duration of this call.
        let (messages, samples) = unsafe {
            (
                &*context.cast::<Sender<Message>>(),
                std::slice::from_raw_parts(samples, count.max(0) as usize),
            )
        };
        let _ = messages.send(Message::Audio {
            track: if track == 0 {
                Track::Mic
            } else {
                Track::System
            },
            samples: samples.to_vec(),
            rate: rate as u32,
            host,
        });
    }

    extern "C" fn on_event(context: *mut c_void, code: i32, detail: *const c_char) {
        // SAFETY: as above; `detail` is a NUL-terminated string.
        let (messages, detail) = unsafe {
            (
                &*context.cast::<Sender<Message>>(),
                CStr::from_ptr(detail).to_string_lossy().into_owned(),
            )
        };
        let _ = messages.send(Message::Event { code, detail });
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod bridge {
    use super::Message;
    use anyhow::{anyhow, Result};
    use std::sync::mpsc::Sender;
    use std::time::Instant;

    pub struct Source;

    impl Source {
        pub fn start(_mic: Option<&str>, _messages: Sender<Message>) -> Result<Self> {
            Err(anyhow!(
                "Recording meetings needs an Apple silicon Mac with macOS 14.2 or later"
            ))
        }
    }

    pub fn supported() -> bool {
        false
    }

    pub fn now() -> f64 {
        static START: once_cell::sync::Lazy<Instant> = once_cell::sync::Lazy::new(Instant::now);
        START.elapsed().as_secs_f64()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_toolkit::read_wav_samples;

    fn tone(rate: usize, secs: f64) -> Vec<f32> {
        (0..(rate as f64 * secs) as usize)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5)
            .collect()
    }

    fn push_all(track: &mut TrackWriter, audio: &[f32], rate: u32, start: f64) {
        for (i, chunk) in audio.chunks(512).enumerate() {
            let at = start + (i * 512) as f64 / rate as f64;
            track.push(chunk, rate, at, |_, _| {}).unwrap();
        }
    }

    fn loud(samples: &[f32]) -> bool {
        samples.iter().any(|s| s.abs() > 0.3)
    }

    /// AirPods connecting mid-call: the source goes away for a second and
    /// comes back at another sample rate.
    #[test]
    fn device_switch_keeps_the_timeline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        let mut track = TrackWriter::create(&path).unwrap();
        push_all(&mut track, &tone(48_000, 2.0), 48_000, 0.0);
        push_all(&mut track, &tone(24_000, 2.0), 24_000, 3.0);
        track.finish(6 * SAMPLE_RATE).unwrap();
        drop(track);
        let audio = read_wav_samples(&path).unwrap();
        let s = SAMPLE_RATE;
        assert_eq!(audio.len(), 6 * s);
        assert!(loud(&audio[s..2 * s - 800]));
        assert!(!loud(&audio[2 * s + 1600..3 * s - 800]));
        assert!(loud(&audio[3 * s + 800..5 * s - 800]));
        assert!(!loud(&audio[5 * s + 1600..]));
    }

    #[test]
    fn overlapping_audio_is_not_recorded_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        let mut track = TrackWriter::create(&path).unwrap();
        push_all(&mut track, &tone(16_000, 2.0), 16_000, 0.0);
        track
            .push(&tone(16_000, 1.0), 16_000, 1.5, |_, _| {})
            .unwrap();
        track.finish(0).unwrap();
        let seconds = track.written as f64 / SAMPLE_RATE as f64;
        assert!((seconds - 2.5).abs() < 0.05, "{seconds}");
    }

    /// What a crash leaves behind: audio past the last saved header.
    #[test]
    fn crashed_recording_is_repaired_to_its_full_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        let mut track = TrackWriter::create(&path).unwrap();
        push_all(&mut track, &tone(16_000, 3.0), 16_000, 0.0);
        track.save().unwrap();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&vec![1u8; SAMPLE_RATE * 2 + 1]).unwrap();
        assert_eq!(repair_wav(&path).unwrap(), 4_000);
        assert_eq!(read_wav_samples(&path).unwrap().len(), 4 * SAMPLE_RATE);
    }
}
