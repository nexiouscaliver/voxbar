import React, { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { ask } from "@tauri-apps/plugin-dialog";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import {
  ArrowLeft,
  Copy,
  FolderOpen,
  Pencil,
  Sparkles,
  Trash2,
  Undo2,
} from "lucide-react";
import { toast } from "sonner";
import {
  commands,
  type Meeting,
  type MeetingDetail,
  type MeetingState,
} from "@/bindings";
import { formatDateTime } from "@/utils/dateFormat";
import { Alert } from "../../ui/Alert";
import { Button } from "../../ui/Button";
import { Input } from "../../ui/Input";
import { SettingsGroup } from "../../ui/SettingsGroup";
import { formatClock } from "./meetingFormat";
import { TranscriptEditor } from "./TranscriptEditor";
import { TranscriptLines } from "./TranscriptLines";
import { meetingError, run } from "./useMeetings";

interface MeetingDetailViewProps {
  /** The list's copy; a change means the detail must be read again. */
  meeting: Meeting;
  state: MeetingState;
  onBack: () => void;
}

export const MeetingDetailView: React.FC<MeetingDetailViewProps> = ({
  meeting,
  state,
  onBack,
}) => {
  const { t, i18n } = useTranslation();
  const [detail, setDetail] = useState<MeetingDetail | null>(null);
  const [title, setTitle] = useState(meeting.title ?? "");
  const [speaker, setSpeaker] = useState<{ key: string; name: string } | null>(
    null,
  );
  const [editing, setEditing] = useState(false);
  const id = meeting.id;
  const job = state.job;
  const working = job?.id === id;

  const load = useCallback(async () => {
    const result = await commands.getMeeting(id);
    if (result.status === "ok") setDetail(result.data);
    else toast.error(result.error);
  }, [id]);

  useEffect(() => {
    void load();
  }, [load, meeting]);

  const date = formatDateTime(String(meeting.started_at), i18n.language);
  const transcribed = meeting.status === "transcribed";

  const saveTitle = () => {
    if (title.trim() !== (meeting.title ?? "")) {
      void run(t, commands.renameMeeting(id, title));
    }
  };

  const saveSpeaker = () => {
    if (speaker) {
      void run(t, commands.renameMeetingSpeaker(id, speaker.key, speaker.name));
    }
    setSpeaker(null);
  };

  const remove = async () => {
    const confirmed = await ask(t("meetings.detail.deleteConfirm"), {
      title: t("meetings.detail.deleteTitle"),
      kind: "warning",
    });
    if (confirmed && (await run(t, commands.deleteMeeting(id)))) onBack();
  };

  const transcribe = async (whole: boolean) => {
    const sure =
      !meeting.edited ||
      (await ask(t("meetings.detail.againConfirm"), {
        title: t("meetings.detail.againTitle"),
        kind: "warning",
      }));
    if (sure && (await run(t, commands.transcribeMeeting(id, whole)))) {
      setEditing(false);
    }
  };

  const copyId = async () => {
    await writeText(id);
    toast.success(t("meetings.detail.idCopied"));
  };

  const copy = async () => {
    if (!detail) return;
    await writeText(detail.markdown);
    toast.success(t("meetings.detail.copied"));
  };

  const progress = () => {
    if (!job) return "";
    if (state.recording && job.stage !== "polishing")
      return t("meetings.stage.paused");
    const percent = job.total ? Math.round((job.done / job.total) * 100) : 0;
    return t(`meetings.stage.${job.stage}`, { percent });
  };

  const live = detail?.live_lines ?? [];

  return (
    <div className="max-w-3xl w-full mx-auto space-y-4">
      <Button
        variant="ghost"
        size="sm"
        className="flex items-center gap-1.5"
        onClick={onBack}
      >
        <ArrowLeft className="h-3.5 w-3.5 rtl:rotate-180" />
        {t("meetings.detail.back")}
      </Button>

      <div className="space-y-2 px-1">
        <Input
          className="w-full"
          value={title}
          placeholder={t("meetings.list.untitled", { date })}
          aria-label={t("meetings.detail.rename")}
          onChange={(event) => setTitle(event.target.value)}
          onBlur={saveTitle}
          onKeyDown={(event) => {
            if (event.key === "Enter") event.currentTarget.blur();
          }}
        />
        <p className="text-xs text-secondary">
          {[
            date,
            formatClock(meeting.duration_ms),
            meeting.model &&
              t("meetings.detail.model", { model: meeting.model }),
            meeting.polished_by
              ? t("meetings.detail.polishedBy", { model: meeting.polished_by })
              : meeting.edited && t("meetings.detail.edited"),
          ]
            .filter(Boolean)
            .join(" · ")}
        </p>
        <button
          type="button"
          className="cursor-pointer font-mono text-xs text-secondary hover:text-text hover:underline"
          title={t("meetings.detail.id", { id })}
          aria-label={t("meetings.detail.id", { id })}
          onClick={() => void copyId()}
        >
          {t("meetings.detail.idLabel", { id })}
        </button>
      </div>

      <div className="flex flex-wrap items-center gap-2 px-1">
        {working ? (
          <>
            <span className="text-sm" role="status">
              {progress()}
            </span>
            <Button
              size="sm"
              variant="secondary"
              onClick={() => void run(t, commands.cancelMeetingTranscription())}
            >
              {t("meetings.detail.cancel")}
            </Button>
          </>
        ) : (
          <Button
            size="sm"
            variant={transcribed ? "secondary" : "primary"}
            onClick={() => void transcribe(false)}
          >
            {t(
              transcribed
                ? "meetings.detail.again"
                : "meetings.detail.transcribe",
            )}
          </Button>
        )}
        {transcribed && !working && (
          <Button
            size="sm"
            variant="secondary"
            className="flex items-center gap-1.5"
            aria-pressed={editing}
            onClick={() => setEditing(!editing)}
          >
            <Pencil className="h-3.5 w-3.5" />
            {t(editing ? "meetings.detail.editDone" : "meetings.detail.edit")}
          </Button>
        )}
        {transcribed && !working && (
          <Button
            size="sm"
            variant="secondary"
            className="flex items-center gap-1.5"
            disabled={job !== null}
            onClick={() => void run(t, commands.polishMeeting(id))}
          >
            <Sparkles className="h-3.5 w-3.5" />
            {t("meetings.detail.polish")}
          </Button>
        )}
        {transcribed && !working && meeting.polished_by && (
          <Button
            size="sm"
            variant="secondary"
            className="flex items-center gap-1.5"
            onClick={() => void run(t, commands.unpolishMeeting(id))}
          >
            <Undo2 className="h-3.5 w-3.5" />
            {t("meetings.detail.unpolish")}
          </Button>
        )}
        {transcribed && (
          <Button
            size="sm"
            variant="secondary"
            className="flex items-center gap-1.5"
            onClick={() => void copy()}
          >
            <Copy className="h-3.5 w-3.5" />
            {t("meetings.detail.copy")}
          </Button>
        )}
        <Button
          size="sm"
          variant="secondary"
          className="flex items-center gap-1.5"
          onClick={() => void run(t, commands.openMeetingFolder(id))}
        >
          <FolderOpen className="h-3.5 w-3.5" />
          {t("meetings.detail.folder")}
        </Button>
        <Button
          size="sm"
          variant="danger-ghost"
          className="flex items-center gap-1.5"
          disabled={working}
          onClick={() => void remove()}
        >
          <Trash2 className="h-3.5 w-3.5" />
          {t("meetings.detail.delete")}
        </Button>
      </div>

      {meeting.interrupted && (
        <Alert variant="info">{t("meetings.list.interrupted")}</Alert>
      )}
      {meeting.error && !working && (
        <Alert variant="error">
          {t("meetings.detail.failed", {
            error: meetingError(t, meeting.error),
          })}
        </Alert>
      )}
      {transcribed && !working && meeting.call_end_ms != null && (
        <Alert variant="info">
          <div className="flex flex-wrap items-center gap-2">
            <span>
              {t(
                meeting.whole
                  ? "meetings.detail.callEndedAll"
                  : "meetings.detail.callEnded",
                {
                  end: formatClock(meeting.call_end_ms),
                  extra: formatClock(meeting.duration_ms - meeting.call_end_ms),
                },
              )}
            </span>
            <Button
              size="sm"
              variant="secondary"
              onClick={() => void transcribe(!meeting.whole)}
            >
              {t(
                meeting.whole
                  ? "meetings.detail.transcribeCall"
                  : "meetings.detail.transcribeWhole",
              )}
            </Button>
          </div>
        </Alert>
      )}
      {transcribed && (meeting.skipped ?? 0) > 0 && (
        <Alert variant="warning">
          {t("meetings.detail.skipped", { count: meeting.skipped })}
        </Alert>
      )}

      {speaker && (
        <form
          className="flex items-center gap-2 px-1"
          onSubmit={(event) => {
            event.preventDefault();
            saveSpeaker();
          }}
        >
          <Input
            autoFocus
            className="flex-1"
            value={speaker.name}
            aria-label={t("meetings.detail.renameSpeaker", {
              name: speaker.name,
            })}
            onFocus={(event) => event.target.select()}
            onChange={(event) =>
              setSpeaker({ ...speaker, name: event.target.value })
            }
            onKeyDown={(event) => {
              if (event.key === "Escape") setSpeaker(null);
            }}
          />
          <Button size="sm" type="submit">
            {t("meetings.detail.saveName")}
          </Button>
        </form>
      )}

      {detail && transcribed && (
        <SettingsGroup>
          <div className="p-4">
            {editing && !working ? (
              <TranscriptEditor meeting={meeting} lines={detail.lines} />
            ) : detail.lines.length === 0 ? (
              <p className="text-sm text-secondary">
                {t("meetings.detail.noSpeech")}
              </p>
            ) : (
              <>
                <p className="mb-3 text-xs text-secondary">
                  {t("meetings.detail.speakersHint")}
                </p>
                <TranscriptLines
                  meeting={meeting}
                  lines={detail.lines}
                  onSpeaker={(key, name) => setSpeaker({ key, name })}
                />
              </>
            )}
          </div>
        </SettingsGroup>
      )}
      {detail && !transcribed && live.length > 0 && (
        <SettingsGroup title={t("meetings.live.title")}>
          <div className="p-4">
            <p className="mb-3 text-xs text-secondary">
              {t("meetings.live.rough")}
            </p>
            <TranscriptLines meeting={meeting} lines={live} />
          </div>
        </SettingsGroup>
      )}
    </div>
  );
};
