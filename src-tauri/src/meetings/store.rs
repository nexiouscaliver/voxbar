//! Meetings on disk. Each is a folder the user can open and keep:
//! `meeting.json`, `me.wav`, `others.wav`, and once transcribed
//! `transcript.json` and `transcript.md`.

use super::capture::{repair_wav, MIC_FILE, SYSTEM_FILE};
use super::notes::NotePreset;
use super::pipeline::Report;
use super::polish::PolishPreset;
use super::{
    Meeting, MeetingDetail, MeetingNote, MeetingStatus, TranscriptLine, SPEAKER_ME, SPEAKER_OTHERS,
};
use anyhow::{Context, Result};
use chrono::{Local, TimeZone};
use log::{error, info, warn};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const INFO_FILE: &str = "meeting.json";
const TRANSCRIPT_FILE: &str = "transcript.json";
/// The models' version, kept once the user changes the transcript.
const ORIGINAL_FILE: &str = "transcript.original.json";
/// What a language model's corrections replaced.
const UNPOLISHED_FILE: &str = "transcript.uncorrected.json";
const MARKDOWN_FILE: &str = "transcript.md";
/// How the transcript was made: see [`super::pipeline::Report`].
const REPORT_FILE: &str = "how.json";
/// Documents written from the transcript, and a copy to read.
const NOTES_FILE: &str = "notes.json";
const NOTES_MARKDOWN_FILE: &str = "notes.md";
pub const LIVE_FILE: &str = "live.json";

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The meeting's folder. Ids come back from the UI, so one that could
    /// point outside the meetings folder is refused.
    pub fn folder(&self, id: &str) -> Result<PathBuf, String> {
        let safe = !id.is_empty() && id.chars().all(|c| c.is_ascii_digit() || c == '-');
        if !safe {
            return Err(format!("invalid meeting id: {id}"));
        }
        Ok(self.root.join(id))
    }

    pub fn create(&self) -> Result<Meeting> {
        let now = Local::now();
        fs::create_dir_all(&self.root)?;
        let base = now.format("%Y-%m-%d-%H%M%S").to_string();
        let mut id = base.clone();
        let mut copy = 2;
        while let Err(e) = fs::create_dir(self.root.join(&id)) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e).context("creating the meeting folder");
            }
            id = format!("{base}-{copy}");
            copy += 1;
        }
        let meeting = Meeting {
            id,
            title: String::new(),
            started_at: now.timestamp(),
            duration_ms: 0,
            status: MeetingStatus::Recording,
            interrupted: false,
            mic_heard: false,
            system_heard: false,
            error: None,
            model: None,
            skipped: 0,
            call_end_ms: None,
            whole: false,
            edited: false,
            polished_by: None,
            polished_as: None,
            speaker_names: BTreeMap::new(),
        };
        write_json(&self.root.join(&meeting.id).join(INFO_FILE), &meeting)?;
        Ok(meeting)
    }

    pub fn load(&self, id: &str) -> Result<Meeting, String> {
        read_json(&self.folder(id)?.join(INFO_FILE)).map_err(|e| format!("{e:#}"))
    }

    pub fn save(&self, meeting: &Meeting) -> Result<()> {
        let folder = self.root.join(&meeting.id);
        write_json(&folder.join(INFO_FILE), meeting)?;
        // Names appear in the exported transcript too.
        if let Ok(lines) = read_json::<Vec<TranscriptLine>>(&folder.join(TRANSCRIPT_FILE)) {
            write_file(
                &folder.join(MARKDOWN_FILE),
                markdown(meeting, &lines).as_bytes(),
            )?;
        }
        Ok(())
    }

    pub fn save_transcript(
        &self,
        meeting: &Meeting,
        lines: &[TranscriptLine],
        report: &Report,
    ) -> Result<()> {
        let folder = self.root.join(&meeting.id);
        write_json(&folder.join(REPORT_FILE), report)?;
        for stale in [ORIGINAL_FILE, UNPOLISHED_FILE] {
            remove_if_there(&folder.join(stale))?;
        }
        write_json(&folder.join(TRANSCRIPT_FILE), &lines)?;
        self.save(meeting)
    }

    pub fn save_edited(&self, id: &str, mut lines: Vec<TranscriptLine>) -> Result<(), String> {
        let folder = self.folder(id)?;
        let mut meeting = self.load(id)?;
        if meeting.status != MeetingStatus::Transcribed {
            return Err("not-transcribed".into());
        }
        lines.sort_by_key(|l| (l.start_ms, l.end_ms));
        meeting.edited = true;
        let write = || -> Result<()> {
            let original = folder.join(ORIGINAL_FILE);
            if !original.exists() {
                write_file(&original, &fs::read(folder.join(TRANSCRIPT_FILE))?)?;
            }
            write_json(&folder.join(TRANSCRIPT_FILE), &lines)?;
            self.save(&meeting)
        };
        write().map_err(|e| format!("{e:#}"))
    }

    /// Save a language model's corrections; [`Self::unpolish`] takes them back.
    pub fn save_polished(
        &self,
        id: &str,
        lines: Vec<TranscriptLine>,
        model: String,
        preset: PolishPreset,
    ) -> Result<(), String> {
        let folder = self.folder(id)?;
        // A second round of corrections still goes back to before the first.
        let before = folder.join(UNPOLISHED_FILE);
        if !before.exists() {
            fs::read(folder.join(TRANSCRIPT_FILE))
                .map_err(anyhow::Error::from)
                .and_then(|bytes| write_file(&before, &bytes))
                .map_err(|e| format!("{e:#}"))?;
        }
        self.save_edited(id, lines)?;
        let mut meeting = self.load(id)?;
        meeting.polished_by = Some(model);
        meeting.polished_as = Some(preset);
        self.save(&meeting).map_err(|e| format!("{e:#}"))
    }

    pub fn unpolish(&self, id: &str) -> Result<(), String> {
        let folder = self.folder(id)?;
        let before = folder.join(UNPOLISHED_FILE);
        if !before.exists() {
            return Ok(());
        }
        let lines = read_json(&before).map_err(|e| format!("{e:#}"))?;
        self.save_edited(id, lines)?;
        remove_if_there(&before).map_err(|e| format!("{e:#}"))?;
        let mut meeting = self.load(id)?;
        meeting.polished_by = None;
        meeting.polished_as = None;
        self.save(&meeting).map_err(|e| format!("{e:#}"))
    }

    /// How the transcript was made.
    pub fn report(&self, id: &str) -> Result<Report, String> {
        read_json(&self.folder(id)?.join(REPORT_FILE))
            .map_err(|_| "nothing was noted about how this transcript was made".into())
    }

    /// Lines as they are now.
    pub fn lines(&self, id: &str) -> Result<Vec<TranscriptLine>, String> {
        read_json(&self.folder(id)?.join(TRANSCRIPT_FILE)).map_err(|_| "not-transcribed".into())
    }

    pub fn restore(&self, id: &str) -> Result<(), String> {
        let folder = self.folder(id)?;
        let mut meeting = self.load(id)?;
        let original = folder.join(ORIGINAL_FILE);
        if !original.exists() {
            return Ok(());
        }
        remove_if_there(&folder.join(UNPOLISHED_FILE)).map_err(|e| format!("{e:#}"))?;
        fs::rename(&original, folder.join(TRANSCRIPT_FILE)).map_err(|e| e.to_string())?;
        meeting.edited = false;
        meeting.polished_by = None;
        meeting.polished_as = None;
        self.save(&meeting).map_err(|e| format!("{e:#}"))
    }

    /// Newest first.
    pub fn list(&self) -> Vec<Meeting> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut meetings: Vec<Meeting> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path().join(INFO_FILE);
                if !path.exists() {
                    return None;
                }
                read_json(&path)
                    .inspect_err(|e| warn!("Skipping an unreadable meeting: {e:#}"))
                    .ok()
            })
            .collect();
        meetings.sort_by(|a, b| b.id.cmp(&a.id));
        meetings
    }

    pub fn detail(&self, id: &str) -> Result<MeetingDetail, String> {
        let folder = self.folder(id)?;
        let meeting = self.load(id)?;
        let lines: Vec<TranscriptLine> = if meeting.status == MeetingStatus::Transcribed {
            read_json(&folder.join(TRANSCRIPT_FILE)).map_err(|e| format!("{e:#}"))?
        } else {
            Vec::new()
        };
        Ok(MeetingDetail {
            markdown: markdown(&meeting, &lines),
            live_lines: read_json(&folder.join(LIVE_FILE)).unwrap_or_default(),
            notes: self.notes(id)?,
            meeting,
            lines,
        })
    }

    /// Documents written from the transcript, oldest first.
    pub fn notes(&self, id: &str) -> Result<Vec<MeetingNote>, String> {
        let path = self.folder(id)?.join(NOTES_FILE);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut notes: Vec<MeetingNote> = read_json(&path).map_err(|e| format!("{e:#}"))?;
        let now = self.transcript_text(id).map(|text| fingerprint(&text));
        for note in &mut notes {
            note.outdated = now.as_ref() != Ok(&note.made_from);
        }
        Ok(notes)
    }

    /// Save a document in place of the last one of its kind.
    pub fn save_note(&self, id: &str, note: MeetingNote) -> Result<(), String> {
        let mut notes = self.notes(id)?;
        match notes.iter_mut().find(|old| old.preset == note.preset) {
            Some(old) => *old = note,
            None => notes.push(note),
        }
        self.write_notes(id, &notes)
    }

    /// Change a document's words. Without any, it goes.
    pub fn edit_note(&self, id: &str, preset: NotePreset, text: &str) -> Result<(), String> {
        let mut notes = self.notes(id)?;
        if text.trim().is_empty() {
            notes.retain(|note| note.preset != preset);
        } else {
            let note = notes
                .iter_mut()
                .find(|note| note.preset == preset)
                .ok_or("there is no such note")?;
            note.text = text.trim().into();
            note.edited = true;
        }
        self.write_notes(id, &notes)
    }

    fn write_notes(&self, id: &str, notes: &[MeetingNote]) -> Result<(), String> {
        let folder = self.folder(id)?;
        let write = || -> Result<()> {
            if notes.is_empty() {
                remove_if_there(&folder.join(NOTES_FILE))?;
                return remove_if_there(&folder.join(NOTES_MARKDOWN_FILE));
            }
            write_json(&folder.join(NOTES_FILE), &notes)?;
            let mut out = String::new();
            for note in notes {
                out.push_str(&format!("# {}\n\n{}\n\n", note.preset.title(), note.text));
            }
            write_file(&folder.join(NOTES_MARKDOWN_FILE), out.as_bytes())
        };
        write().map_err(|e| format!("{e:#}"))
    }

    /// The transcript as a language model reads it, a line for each.
    pub fn transcript_text(&self, id: &str) -> Result<String, String> {
        let meeting = self.load(id)?;
        Ok(self
            .lines(id)?
            .iter()
            .map(|line| {
                format!(
                    "[{}] {}: {}\n",
                    clock(line.start_ms),
                    speaker_name(&meeting, &line.speaker),
                    line.text.replace('\n', " ")
                )
            })
            .collect())
    }

    /// What a language model is told about the meeting, besides the words.
    pub fn about(&self, id: &str) -> Result<String, String> {
        let meeting = self.load(id)?;
        let mut people: Vec<String> = Vec::new();
        for line in self.lines(id)? {
            let name = speaker_name(&meeting, &line.speaker);
            if !people.contains(&name) {
                people.push(name);
            }
        }
        let mut about = String::new();
        if !meeting.title.is_empty() {
            about.push_str(&format!("Title: {}\n", meeting.title));
        }
        // With the weekday, "by Friday" can be understood.
        if let Some(date) = Local.timestamp_opt(meeting.started_at, 0).single() {
            about.push_str(&format!("Date: {}\n", date.format("%A, %-d %B %Y, %H:%M")));
        }
        about.push_str(&format!("People: {}\n", people.join(", ")));
        Ok(about)
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        fs::remove_dir_all(self.folder(id)?).map_err(|e| e.to_string())
    }

    /// Rescue recordings that never got to finish.
    pub fn recover(&self) {
        for mut meeting in self.list() {
            if meeting.status != MeetingStatus::Recording {
                continue;
            }
            let folder = self.root.join(&meeting.id);
            for file in [MIC_FILE, SYSTEM_FILE] {
                match repair_wav(&folder.join(file)) {
                    Ok(length) => meeting.duration_ms = meeting.duration_ms.max(length),
                    Err(e) => warn!("Meeting {}: {file} not recovered: {e:#}", meeting.id),
                }
            }
            meeting.status = MeetingStatus::Recorded;
            meeting.interrupted = true;
            meeting.mic_heard = true;
            meeting.system_heard = true;
            match self.save(&meeting) {
                Ok(()) => info!("Recovered interrupted meeting {}", meeting.id),
                Err(e) => error!("Meeting {} not recovered: {e:#}", meeting.id),
            }
        }
    }

    #[cfg(unix)]
    pub fn free_bytes(&self) -> Option<u64> {
        use std::os::unix::ffi::OsStrExt;
        let mut path = self.root.as_path();
        while !path.exists() {
            path = path.parent()?;
        }
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: a valid C string and an out-pointer that is only read when
        // the call reports success.
        let stats = unsafe {
            if libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) != 0 {
                return None;
            }
            stats.assume_init()
        };
        #[allow(clippy::unnecessary_cast)]
        Some(stats.f_bavail as u64 * stats.f_frsize as u64)
    }
}

/// Changes when the text does.
pub fn fingerprint(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_file(path, &serde_json::to_vec_pretty(value)?)
}

fn remove_if_there(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Replace a file in one step, so a crash leaves the old one or the new one.
fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let partial = path.with_extension("partial");
    let mut file =
        fs::File::create(&partial).with_context(|| format!("writing {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&partial, path).with_context(|| format!("writing {}", path.display()))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
}

pub fn speaker_name(meeting: &Meeting, key: &str) -> String {
    if let Some(name) = meeting.speaker_names.get(key) {
        return name.clone();
    }
    match key {
        SPEAKER_ME => "Me".into(),
        SPEAKER_OTHERS => "Others".into(),
        _ => format!("Speaker {}", key.trim_start_matches('s')),
    }
}

pub fn clock(ms: i64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn markdown(meeting: &Meeting, lines: &[TranscriptLine]) -> String {
    let date = Local
        .timestamp_opt(meeting.started_at, 0)
        .single()
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let title = if meeting.title.is_empty() {
        format!("Meeting {date}")
    } else {
        meeting.title.clone()
    };
    let mut out = format!(
        "# {title}\n\n- Date: {date}\n- Duration: {}\n",
        clock(meeting.duration_ms as i64)
    );
    if let Some(model) = &meeting.model {
        out.push_str(&format!("- Transcribed with: {model}\n"));
    }
    for line in lines {
        out.push_str(&format!(
            "\n**{}** [{}]\n{}\n",
            speaker_name(meeting, &line.speaker),
            clock(line.start_ms),
            line.text
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("meetings"));
        (dir, store)
    }

    #[test]
    fn ids_cannot_leave_the_meetings_folder() {
        let (_dir, store) = store();
        for id in ["", "..", "../x", "/etc", "a/b", "."] {
            assert!(store.folder(id).is_err(), "{id}");
            assert!(store.delete(id).is_err(), "{id}");
        }
    }

    #[test]
    fn meetings_started_in_the_same_second_are_separate() {
        let (_dir, store) = store();
        let ids: Vec<_> = (0..3).map(|_| store.create().unwrap().id).collect();
        assert_eq!(store.list().len(), 3);
        assert!(ids.iter().all(|id| store.folder(id).is_ok()));
    }

    #[test]
    fn interrupted_recording_is_recovered_once() {
        let (_dir, store) = store();
        let meeting = store.create().unwrap();
        let folder = store.folder(&meeting.id).unwrap();
        // A header that never learned its length, then two seconds of audio.
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut wav = hound::WavWriter::create(folder.join(SYSTEM_FILE), spec).unwrap();
        wav.flush().unwrap();
        drop(wav);
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(folder.join(SYSTEM_FILE))
            .unwrap();
        file.write_all(&[0; 64_000]).unwrap();

        store.recover();
        let recovered = store.load(&meeting.id).unwrap();
        assert_eq!(recovered.status, MeetingStatus::Recorded);
        assert!(recovered.interrupted);
        assert_eq!(recovered.duration_ms, 2_000);
    }

    #[test]
    fn edits_keep_the_models_version_until_the_next_transcription() {
        let (_dir, store) = store();
        let mut meeting = store.create().unwrap();
        let line = |at, text: &str| TranscriptLine {
            speaker: "s1".into(),
            start_ms: at,
            end_ms: at + 500,
            text: text.into(),
        };
        let id = meeting.id.clone();
        assert_eq!(
            store.save_edited(&id, vec![]),
            Err("not-transcribed".into())
        );
        meeting.status = MeetingStatus::Transcribed;
        let written = [line(0, "devloper"), line(1_000, "junk")];
        store
            .save_transcript(&meeting, &written, &Report::default())
            .unwrap();
        store
            .save_edited(&id, vec![line(900, "later"), line(0, "Developer")])
            .unwrap();
        store.save_edited(&id, vec![line(0, "Developer!")]).unwrap();
        let edited = store.detail(&id).unwrap();
        assert!(edited.meeting.edited);
        assert_eq!(edited.lines, [line(0, "Developer!")]);
        assert!(edited.markdown.contains("Developer!"));

        store.restore(&id).unwrap();
        let restored = store.detail(&id).unwrap();
        assert!(!restored.meeting.edited);
        assert_eq!(restored.lines, written);

        store.save_edited(&id, vec![]).unwrap();
        meeting.edited = false;
        store
            .save_transcript(&meeting, &[line(0, "again")], &Report::default())
            .unwrap();
        store.restore(&id).unwrap();
        assert_eq!(store.detail(&id).unwrap().lines, [line(0, "again")]);
    }

    #[test]
    fn corrections_can_be_taken_back_without_losing_earlier_edits() {
        let (_dir, store) = store();
        let mut meeting = store.create().unwrap();
        meeting.status = MeetingStatus::Transcribed;
        let id = meeting.id.clone();
        let line = |text: &str| {
            vec![TranscriptLine {
                speaker: "me".into(),
                start_ms: 0,
                end_ms: 500,
                text: text.into(),
            }]
        };
        store
            .save_transcript(&meeting, &line("written"), &Report::default())
            .unwrap();
        store.save_edited(&id, line("edited")).unwrap();
        store
            .save_polished(&id, line("polished"), "A".into(), PolishPreset::Fix)
            .unwrap();
        store
            .save_polished(
                &id,
                line("polished twice"),
                "B".into(),
                PolishPreset::English,
            )
            .unwrap();
        assert_eq!(store.load(&id).unwrap().polished_by, Some("B".into()));
        store.unpolish(&id).unwrap();
        assert_eq!(store.lines(&id).unwrap(), line("edited"));
        assert_eq!(store.load(&id).unwrap().polished_by, None);
        store.restore(&id).unwrap();
        assert_eq!(store.lines(&id).unwrap(), line("written"));
    }

    #[test]
    fn notes_are_kept_beside_the_transcript_and_know_when_it_changed() {
        let (_dir, store) = store();
        let mut meeting = store.create().unwrap();
        meeting.status = MeetingStatus::Transcribed;
        let id = meeting.id.clone();
        let line = |text: &str| TranscriptLine {
            speaker: "s1".into(),
            start_ms: 61_000,
            end_ms: 62_000,
            text: text.into(),
        };
        store
            .save_transcript(&meeting, &[line("Ship on Friday")], &Report::default())
            .unwrap();
        let text = store.transcript_text(&id).unwrap();
        assert_eq!(text, "[00:01:01] Speaker 1: Ship on Friday\n");
        assert!(store.about(&id).unwrap().ends_with("People: Speaker 1\n"));

        let note = |preset, text: &str| MeetingNote {
            preset,
            text: text.into(),
            model: "m".into(),
            made_at: 1,
            made_from: fingerprint(&store.transcript_text(&id).unwrap()),
            edited: false,
            outdated: false,
        };
        let read = || store.detail(&id).unwrap().notes;
        store
            .save_note(&id, note(NotePreset::ToDo, "- [ ] Ship"))
            .unwrap();
        store
            .save_note(&id, note(NotePreset::Summary, "Short."))
            .unwrap();
        store
            .save_note(&id, note(NotePreset::ToDo, "- [ ] Ship it"))
            .unwrap();
        assert_eq!(read().len(), 2);
        assert_eq!(
            (read()[0].text.as_str(), read()[0].outdated),
            ("- [ ] Ship it", false)
        );

        // A new name changes what the notes should say.
        meeting.speaker_names.insert("s1".into(), "Asha".into());
        store.save(&meeting).unwrap();
        assert!(read().iter().all(|note| note.outdated));

        store
            .edit_note(&id, NotePreset::ToDo, "- [x] Ship it")
            .unwrap();
        assert!(read()[0].edited && !read()[1].edited);
        let exported = store.folder(&id).unwrap().join(NOTES_MARKDOWN_FILE);
        assert!(fs::read_to_string(&exported)
            .unwrap()
            .contains("# To-do list\n\n- [x] Ship it"));
        assert!(store.edit_note(&id, NotePreset::Minutes, "x").is_err());
        store.edit_note(&id, NotePreset::ToDo, " ").unwrap();
        store.edit_note(&id, NotePreset::Summary, "").unwrap();
        assert!(read().is_empty() && !exported.exists());
    }

    #[test]
    fn renaming_a_speaker_updates_the_exported_transcript() {
        let (_dir, store) = store();
        let mut meeting = store.create().unwrap();
        meeting.status = MeetingStatus::Transcribed;
        let lines =
            [("s1", 61_000, "Hello"), ("me", 65_000, "Hi")].map(|(s, at, text)| TranscriptLine {
                speaker: s.into(),
                start_ms: at,
                end_ms: at + 1_000,
                text: text.into(),
            });
        store
            .save_transcript(&meeting, &lines, &Report::default())
            .unwrap();
        let path = store.folder(&meeting.id).unwrap().join(MARKDOWN_FILE);
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("**Speaker 1** [00:01:01]\nHello"));

        meeting.speaker_names.insert("s1".into(), "Priya".into());
        store.save(&meeting).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("**Priya** [00:01:01]\nHello"));
        assert!(text.contains("**Me** [00:01:05]\nHi"));
        assert_eq!(store.detail(&meeting.id).unwrap().markdown, text);
    }
}
