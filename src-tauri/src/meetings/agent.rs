//! The running app's side of the MCP server: a socket only this user can
//! open, taking the actions that need the app, so that one process alone
//! ever changes a meeting.

use super::{MeetingManager, MeetingProgress, NotePreset, PolishPreset, TranscriptLine};
use anyhow::{Context, Result};
use log::{error, warn};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// A request with a whole transcript's edits stays far below this.
const MAX_REQUEST: u64 = 8 * 1024 * 1024;
const PATIENCE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Status,
    Transcribe {
        id: String,
        whole: bool,
    },
    Cancel,
    Rename {
        id: String,
        title: String,
    },
    RenameSpeaker {
        id: String,
        speaker: String,
        name: String,
    },
    Edit {
        id: String,
        revision: String,
        edits: Vec<LineEdit>,
    },
    Restore {
        id: String,
    },
    Polish {
        id: String,
        #[serde(default)]
        preset: PolishPreset,
    },
    WriteNote {
        id: String,
        preset: NotePreset,
    },
    Unpolish {
        id: String,
    },
}

/// One change to a numbered line, counted from 1.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineEdit {
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A speaker key, such as `me` or `s2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    #[serde(default)]
    pub delete: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Reply {
    pub error: Option<String>,
    pub recording: Option<String>,
    pub job: Option<MeetingProgress>,
    /// Why the last work of a language model failed.
    pub polish_failure: Option<String>,
}

pub fn socket(data: &Path) -> PathBuf {
    data.join("agent.sock")
}

/// Changes when the transcript does, so edits to an old copy are refused.
pub fn revision(lines: &[TranscriptLine]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for line in lines {
        hash.update(format!(
            "{}\0{}\0{}\0",
            line.start_ms, line.speaker, line.text
        ));
    }
    hash.finalize()[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn apply(
    lines: Vec<TranscriptLine>,
    revision_seen: &str,
    edits: &[LineEdit],
) -> Result<Vec<TranscriptLine>, String> {
    if revision(&lines) != revision_seen {
        return Err("the transcript changed since you read it; read it again".into());
    }
    let mut lines: Vec<Option<TranscriptLine>> = lines.into_iter().map(Some).collect();
    for edit in edits {
        let slot = edit
            .line
            .checked_sub(1)
            .and_then(|i| lines.get_mut(i))
            .ok_or_else(|| format!("there is no line {}", edit.line))?;
        let Some(line) = slot else {
            return Err(format!("line {} is edited after it is deleted", edit.line));
        };
        if let Some(speaker) = &edit.speaker {
            let known = speaker == super::SPEAKER_ME
                || speaker == super::SPEAKER_OTHERS
                || speaker
                    .strip_prefix('s')
                    .is_some_and(|n| n.parse::<u16>().is_ok_and(|n| n > 0));
            if !known {
                return Err(format!(
                    "\"{speaker}\" is not a speaker key; use me, others, or s1, s2 and so on"
                ));
            }
            line.speaker.clone_from(speaker);
        }
        if let Some(text) = &edit.text {
            line.text = text.trim().to_string();
        }
        if edit.delete || line.text.is_empty() {
            *slot = None;
        }
    }
    Ok(lines.into_iter().flatten().collect())
}

/// Answer agents until the app quits.
pub fn listen(manager: Arc<MeetingManager>, data: &Path) {
    let path = socket(data);
    let listener = match bind(&path) {
        Ok(listener) => listener,
        Err(e) => {
            error!("AI agents cannot reach VoxBar: {e:#}");
            return;
        }
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let result = stream
                .map_err(anyhow::Error::from)
                .and_then(|stream| answer(&manager, stream));
            if let Err(e) = result {
                warn!("An AI agent's request failed: {e:#}");
            }
        }
    });
}

fn bind(path: &Path) -> Result<UnixListener> {
    // A socket left by a crash. VoxBar runs once, so nobody else owns it.
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let listener = UnixListener::bind(path).with_context(|| path.display().to_string())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn answer(manager: &Arc<MeetingManager>, stream: UnixStream) -> Result<()> {
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let mut request = String::new();
    BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut request)?;
    let result = serde_json::from_str(&request)
        .map_err(|e| e.to_string())
        .and_then(|action| perform(manager, action));
    let state = manager.state();
    let reply = Reply {
        error: result.err(),
        recording: state.recording.map(|m| m.id),
        job: state.job,
        polish_failure: super::lock(&manager.polish_failure).clone(),
    };
    writeln!(&stream, "{}", serde_json::to_string(&reply)?)?;
    Ok(())
}

fn perform(manager: &Arc<MeetingManager>, action: Action) -> Result<(), String> {
    match action {
        Action::Status => Ok(()),
        Action::Transcribe { id, whole } => manager.transcribe(&id, whole),
        Action::Cancel => {
            manager.cancel_transcription();
            Ok(())
        }
        Action::Rename { id, title } => manager.rename(&id, &title),
        Action::RenameSpeaker { id, speaker, name } => manager.rename_speaker(&id, &speaker, &name),
        Action::Edit {
            id,
            revision,
            edits,
        } => {
            let lines = manager.store.lines(&id)?;
            manager.save_lines(&id, apply(lines, &revision, &edits)?)
        }
        Action::Restore { id } => manager.restore_lines(&id),
        Action::Polish { id, preset } => manager.polish(&id, preset),
        Action::WriteNote { id, preset } => manager.write_note(&id, preset),
        Action::Unpolish { id } => manager.unpolish(&id),
    }
}

/// The MCP server's side.
pub fn send(data: &Path, action: &Action) -> Result<Reply> {
    let stream = UnixStream::connect(socket(data))?;
    stream.set_read_timeout(Some(PATIENCE))?;
    writeln!(&stream, "{}", serde_json::to_string(action)?)?;
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply)?;
    serde_json::from_str(&reply).context("VoxBar gave no answer")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines() -> Vec<TranscriptLine> {
        ["one", "two", "three"]
            .iter()
            .enumerate()
            .map(|(i, text)| TranscriptLine {
                speaker: "s1".into(),
                start_ms: i as i64 * 1_000,
                end_ms: i as i64 * 1_000 + 900,
                text: (*text).into(),
            })
            .collect()
    }

    #[test]
    fn edits_count_lines_as_the_agent_saw_them() {
        let seen = revision(&lines());
        let edits: Vec<LineEdit> = serde_json::from_str(
            r#"[{"line":1,"delete":true},{"line":2,"text":" Two. "},{"line":3,"speaker":"me"}]"#,
        )
        .unwrap();
        let edited = apply(lines(), &seen, &edits).unwrap();
        assert_eq!(edited.len(), 2);
        assert_eq!(edited[0].text, "Two.");
        assert_eq!(
            (edited[1].speaker.as_str(), edited[1].start_ms),
            ("me", 2_000)
        );
        // The same edits again would hit other lines.
        assert!(apply(edited, &seen, &edits).unwrap_err().contains("again"));
    }

    #[test]
    fn edits_that_make_no_sense_change_nothing() {
        let seen = revision(&lines());
        for edit in [
            LineEdit {
                line: 0,
                ..Default::default()
            },
            LineEdit {
                line: 4,
                ..Default::default()
            },
            LineEdit {
                line: 1,
                speaker: Some("Asha".into()),
                ..Default::default()
            },
        ] {
            assert!(apply(lines(), &seen, &[edit]).is_err());
        }
    }
}
