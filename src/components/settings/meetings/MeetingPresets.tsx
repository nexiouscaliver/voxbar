import React, { useState } from "react";
import { useTranslation } from "react-i18next";
import { ask } from "@tauri-apps/plugin-dialog";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import {
  BookOpen,
  Check,
  CircleHelp,
  ClipboardList,
  Copy,
  FileText,
  Gavel,
  GraduationCap,
  Languages,
  ListChecks,
  ListOrdered,
  type LucideIcon,
  Mail,
  MessageSquare,
  Pencil,
  RefreshCw,
  Sparkles,
  SpellCheck,
  StickyNote,
  Trash2,
  Undo2,
} from "lucide-react";
import { toast } from "sonner";
import {
  commands,
  type Meeting,
  type MeetingNote,
  type NotePreset,
  type PolishPreset,
} from "@/bindings";
import { MarkdownContent } from "@/components/whats-new/MarkdownContent";
import { toggleTask } from "@/lib/markdownTasks";
import { formatDateTime } from "@/utils/dateFormat";
import { Alert } from "../../ui/Alert";
import { Button } from "../../ui/Button";
import { SettingsGroup } from "../../ui/SettingsGroup";
import { Textarea } from "../../ui/Textarea";
import { run } from "./useMeetings";

const NOTES: [NotePreset, LucideIcon][] = [
  ["summary", FileText],
  ["key_notes", StickyNote],
  ["to_do", ListChecks],
  ["decisions", Gavel],
  ["minutes", ClipboardList],
  ["open_questions", CircleHelp],
  ["chapters", ListOrdered],
  ["study_notes", GraduationCap],
  ["requirements", BookOpen],
  ["follow_up_email", Mail],
  ["chat_update", MessageSquare],
];

const CHANGES: [PolishPreset, LucideIcon][] = [
  ["fix", SpellCheck],
  ["tidy", Sparkles],
  ["english", Languages],
];

const Chip: React.FC<{
  preset: NotePreset | PolishPreset;
  icon: LucideIcon;
  disabled: boolean;
  written?: boolean;
  open?: boolean;
  onClick: () => void;
}> = ({ preset, icon: Icon, disabled, written, open, onClick }) => {
  const { t } = useTranslation();
  return (
    <Button
      size="sm"
      variant={open ? "primary-soft" : "secondary"}
      className="flex items-center gap-1.5"
      title={t(`meetings.presets.${preset}.about`)}
      disabled={disabled}
      aria-pressed={open}
      onClick={onClick}
    >
      <Icon className="h-3.5 w-3.5 text-logo-primary" />
      {t(`meetings.presets.${preset}.name`)}
      {written && (
        <Check
          className="h-3.5 w-3.5 text-logo-primary"
          aria-label={t("meetings.notes.written")}
        />
      )}
    </Button>
  );
};

const Note: React.FC<{
  id: string;
  note: MeetingNote;
  /** The language model is at work on something. */
  busy: boolean;
  /** This meeting cannot be changed right now. */
  locked: boolean;
}> = ({ id, note, busy, locked }) => {
  const { t, i18n } = useTranslation();
  const [draft, setDraft] = useState<string | null>(null);

  const save = (text: string) =>
    run(t, commands.editMeetingNote(id, note.preset, text));

  const again = async () => {
    const sure =
      !note.edited ||
      (await ask(t("meetings.notes.againConfirm"), {
        title: t("meetings.notes.again"),
        kind: "warning",
      }));
    if (sure) void run(t, commands.writeMeetingNote(id, note.preset));
  };

  const remove = async () => {
    const sure = await ask(t("meetings.notes.deleteConfirm"), {
      title: t("meetings.notes.delete"),
      kind: "warning",
    });
    if (sure) void save("");
  };

  const copy = async () => {
    await writeText(note.text);
    toast.success(t("meetings.detail.copied"));
  };

  return (
    <div className="space-y-3 p-4">
      <div className="flex flex-wrap items-center gap-2">
        <p className="me-auto text-xs text-secondary">
          {t("meetings.notes.by", {
            model: note.model,
            date: formatDateTime(String(note.made_at), i18n.language),
          })}
        </p>
        {draft === null ? (
          <>
            <Button
              size="sm"
              variant="secondary"
              className="flex items-center gap-1.5"
              onClick={() => void copy()}
            >
              <Copy className="h-3.5 w-3.5" />
              {t("meetings.notes.copy")}
            </Button>
            <Button
              size="sm"
              variant="secondary"
              className="flex items-center gap-1.5"
              disabled={locked}
              onClick={() => setDraft(note.text)}
            >
              <Pencil className="h-3.5 w-3.5" />
              {t("meetings.notes.edit")}
            </Button>
            <Button
              size="sm"
              variant="secondary"
              className="flex items-center gap-1.5"
              disabled={busy}
              onClick={() => void again()}
            >
              <RefreshCw className="h-3.5 w-3.5" />
              {t("meetings.notes.again")}
            </Button>
            <Button
              size="sm"
              variant="danger-ghost"
              className="flex items-center gap-1.5"
              disabled={locked}
              onClick={() => void remove()}
            >
              <Trash2 className="h-3.5 w-3.5" />
              {t("meetings.notes.delete")}
            </Button>
          </>
        ) : (
          <>
            <Button size="sm" variant="ghost" onClick={() => setDraft(null)}>
              {t("meetings.detail.cancel")}
            </Button>
            <Button
              size="sm"
              disabled={locked || !draft.trim()}
              onClick={() =>
                void save(draft).then((saved) => saved && setDraft(null))
              }
            >
              {t("meetings.notes.save")}
            </Button>
          </>
        )}
      </div>
      {note.outdated && (
        <Alert variant="info">{t("meetings.notes.outdated")}</Alert>
      )}
      {draft === null ? (
        <MarkdownContent
          markdown={note.text}
          onTick={(line) => {
            if (!locked) void save(toggleTask(note.text, line));
          }}
        />
      ) : (
        <Textarea
          autoFocus
          className="w-full font-mono"
          rows={Math.min(24, draft.split("\n").length + 2)}
          value={draft}
          aria-label={t(`meetings.presets.${note.preset}.name`)}
          onChange={(event) => setDraft(event.target.value)}
        />
      )}
    </div>
  );
};

interface MeetingPresetsProps {
  meeting: Meeting;
  notes: MeetingNote[];
  /** The one job there can be is running, on this meeting or another. */
  busy: boolean;
  /** It is running on this one. */
  working: boolean;
}

/** What the language model can make of a transcript. */
export const MeetingPresets: React.FC<MeetingPresetsProps> = ({
  meeting,
  notes,
  busy,
  working,
}) => {
  const { t } = useTranslation();
  const [open, setOpen] = useState<NotePreset | null>(null);
  const id = meeting.id;
  const note = notes.find(({ preset }) => preset === open);

  const choose = (preset: NotePreset, written: boolean) => {
    if (open === preset && written) return setOpen(null);
    setOpen(preset);
    if (!written) void run(t, commands.writeMeetingNote(id, preset));
  };

  return (
    <>
      <SettingsGroup title={t("meetings.notes.title")}>
        <div className="space-y-3 p-4">
          <div className="flex flex-wrap gap-2">
            {NOTES.map(([preset, icon]) => {
              const written = notes.some((made) => made.preset === preset);
              return (
                <Chip
                  key={preset}
                  preset={preset}
                  icon={icon}
                  disabled={busy && !written}
                  written={written}
                  open={written && open === preset}
                  onClick={() => choose(preset, written)}
                />
              );
            })}
          </div>
          <p className="text-xs text-secondary">{t("meetings.notes.hint")}</p>
        </div>
        {note && (
          <Note
            key={note.preset}
            id={id}
            note={note}
            busy={busy}
            locked={working}
          />
        )}
      </SettingsGroup>
      <SettingsGroup title={t("meetings.notes.changeTitle")}>
        <div className="flex flex-wrap gap-2 p-4">
          {CHANGES.map(([preset, icon]) => (
            <Chip
              key={preset}
              preset={preset}
              icon={icon}
              disabled={busy}
              onClick={() => void run(t, commands.polishMeeting(id, preset))}
            />
          ))}
          {meeting.polished_by && !working && (
            <Button
              size="sm"
              variant="ghost"
              className="flex items-center gap-1.5"
              onClick={() => void run(t, commands.unpolishMeeting(id))}
            >
              <Undo2 className="h-3.5 w-3.5" />
              {t("meetings.detail.unpolish")}
            </Button>
          )}
        </div>
      </SettingsGroup>
    </>
  );
};
