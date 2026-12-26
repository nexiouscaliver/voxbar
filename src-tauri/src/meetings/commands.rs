//! Tauri commands for the Meetings page.

use super::{
    Meeting, MeetingDetail, MeetingManager, MeetingSettings, MeetingState, NotePreset,
    PolishPreset, TranscriptLine,
};
use base64::Engine;
use std::sync::Arc;
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

type Meetings<'a> = State<'a, Arc<MeetingManager>>;

/// Opening audio devices and closing files can block.
async fn blocking<T: Send + 'static>(
    meetings: Meetings<'_>,
    work: impl FnOnce(Arc<MeetingManager>) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let meetings = Arc::clone(&meetings);
    tauri::async_runtime::spawn_blocking(move || work(meetings))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn get_meeting_state(meetings: Meetings<'_>) -> Result<MeetingState, String> {
    blocking(meetings, |m| Ok(m.state())).await
}

#[tauri::command]
#[specta::specta]
pub async fn start_meeting(meetings: Meetings<'_>) -> Result<(), String> {
    blocking(meetings, |m| m.start()).await
}

/// Returns the finished meeting's id.
#[tauri::command]
#[specta::specta]
pub async fn stop_meeting(meetings: Meetings<'_>) -> Result<Option<String>, String> {
    blocking(meetings, |m| m.stop()).await
}

#[tauri::command]
#[specta::specta]
pub async fn list_meetings(meetings: Meetings<'_>) -> Result<Vec<Meeting>, String> {
    blocking(meetings, |m| Ok(m.list())).await
}

#[tauri::command]
#[specta::specta]
pub async fn get_meeting(meetings: Meetings<'_>, id: String) -> Result<MeetingDetail, String> {
    blocking(meetings, move |m| m.detail(&id)).await
}

#[tauri::command]
#[specta::specta]
pub async fn transcribe_meeting(
    meetings: Meetings<'_>,
    id: String,
    whole: bool,
) -> Result<(), String> {
    blocking(meetings, move |m| m.transcribe(&id, whole)).await
}

#[tauri::command]
#[specta::specta]
pub async fn cancel_meeting_transcription(meetings: Meetings<'_>) -> Result<(), String> {
    meetings.cancel_transcription();
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn rename_meeting(
    meetings: Meetings<'_>,
    id: String,
    title: String,
) -> Result<(), String> {
    blocking(meetings, move |m| m.rename(&id, &title)).await
}

#[tauri::command]
#[specta::specta]
pub async fn rename_meeting_speaker(
    meetings: Meetings<'_>,
    id: String,
    speaker: String,
    name: String,
) -> Result<(), String> {
    blocking(meetings, move |m| m.rename_speaker(&id, &speaker, &name)).await
}

#[tauri::command]
#[specta::specta]
pub async fn delete_meeting(meetings: Meetings<'_>, id: String) -> Result<(), String> {
    blocking(meetings, move |m| m.delete(&id)).await
}

#[tauri::command]
#[specta::specta]
pub async fn open_meeting_folder(
    app: AppHandle,
    meetings: Meetings<'_>,
    id: String,
) -> Result<(), String> {
    let folder = meetings.folder(&id)?;
    app.opener()
        .open_path(folder.to_string_lossy(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn set_meeting_settings(
    meetings: Meetings<'_>,
    settings: MeetingSettings,
) -> Result<(), String> {
    blocking(meetings, move |m| {
        m.save_settings(settings);
        Ok(())
    })
    .await
}

/// Open or close the pill's card.
#[tauri::command]
#[specta::specta]
pub async fn open_meeting_pill(app: AppHandle, open: bool) -> Result<(), String> {
    super::pill::resize(&app, open);
    Ok(())
}

/// The pointer drags the pill, having taken hold of it at this point.
#[tauri::command]
#[specta::specta]
pub async fn drag_meeting_pill(meetings: Meetings<'_>, x: f64, y: f64) -> Result<(), String> {
    meetings.drag_pill((x, y));
    Ok(())
}

/// Hide the pill for this recording, or bring it back.
#[tauri::command]
#[specta::specta]
pub async fn hide_meeting_pill(meetings: Meetings<'_>, hide: bool) -> Result<(), String> {
    meetings.set_pill_away(hide);
    Ok(())
}

/// Bring VoxBar forward on the Meetings page.
#[tauri::command]
#[specta::specta]
pub async fn show_meetings_page(app: AppHandle) -> Result<(), String> {
    crate::persistent_notice::open_target(&app, "meeting-reminder", "meetings");
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn save_meeting_lines(
    meetings: Meetings<'_>,
    id: String,
    lines: Vec<TranscriptLine>,
) -> Result<(), String> {
    blocking(meetings, move |m| m.save_lines(&id, lines)).await
}

#[tauri::command]
#[specta::specta]
pub async fn restore_meeting_lines(meetings: Meetings<'_>, id: String) -> Result<(), String> {
    blocking(meetings, move |m| m.restore_lines(&id)).await
}

/// Part of the recording as a base64 WAV file.
#[tauri::command]
#[specta::specta]
pub async fn get_meeting_clip(
    meetings: Meetings<'_>,
    id: String,
    start_ms: i64,
    end_ms: i64,
) -> Result<String, String> {
    blocking(meetings, move |m| {
        let wav = m.clip(&id, start_ms, end_ms)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(wav))
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn polish_meeting(
    meetings: Meetings<'_>,
    id: String,
    preset: PolishPreset,
) -> Result<(), String> {
    blocking(meetings, move |m| m.polish(&id, preset)).await
}

/// Write a document from the transcript, in place of the last of its kind.
#[tauri::command]
#[specta::specta]
pub async fn write_meeting_note(
    meetings: Meetings<'_>,
    id: String,
    preset: NotePreset,
) -> Result<(), String> {
    blocking(meetings, move |m| m.write_note(&id, preset)).await
}

/// Change a document's words. Empty text deletes it.
#[tauri::command]
#[specta::specta]
pub async fn edit_meeting_note(
    meetings: Meetings<'_>,
    id: String,
    preset: NotePreset,
    text: String,
) -> Result<(), String> {
    blocking(meetings, move |m| m.edit_note(&id, preset, &text)).await
}

#[tauri::command]
#[specta::specta]
pub async fn unpolish_meeting(meetings: Meetings<'_>, id: String) -> Result<(), String> {
    blocking(meetings, move |m| m.unpolish(&id)).await
}

/// Returns what the model answered.
#[tauri::command]
#[specta::specta]
pub async fn test_meeting_polish(meetings: Meetings<'_>) -> Result<String, String> {
    blocking(meetings, |m| m.test_polish()).await
}

/// An empty key removes the saved one. Keys are never sent back to the page.
#[tauri::command]
#[specta::specta]
pub async fn set_meeting_polish_key(meetings: Meetings<'_>, key: String) -> Result<(), String> {
    blocking(meetings, move |m| {
        m.set_polish_key(&key);
        Ok(())
    })
    .await
}

/// What an AI agent runs, with `--mcp`, to reach the meetings.
#[tauri::command]
#[specta::specta]
pub fn get_mcp_program() -> Result<String, String> {
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(program.to_string_lossy().into_owned())
}
