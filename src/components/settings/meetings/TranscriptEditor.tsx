import React, { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { ask } from "@tauri-apps/plugin-dialog";
import {
  ArrowDownToLine,
  ArrowUpToLine,
  ListCollapse,
  Play,
  Square,
  Trash2,
  Undo2,
} from "lucide-react";
import { commands, type Meeting, type TranscriptLine } from "@/bindings";
import { Button } from "../../ui/Button";
import { Input } from "../../ui/Input";
import { formatClock, speakerLabel } from "./meetingFormat";
import * as edits from "./transcriptEdits";
import { clipKey, useClipPlayer } from "./useClipPlayer";
import { run } from "./useMeetings";

const NEW_SPEAKER = "new";

const IconButton: React.FC<{
  label: string;
  onClick: () => void;
  children: React.ReactNode;
}> = ({ label, onClick, children }) => (
  <button
    type="button"
    className="cursor-pointer rounded p-1 text-secondary hover:bg-mid-gray/20 hover:text-text"
    title={label}
    aria-label={label}
    onClick={onClick}
  >
    {children}
  </button>
);

const LineText: React.FC<{
  text: string;
  onSave: (text: string) => void;
  onSplit: (at: number) => void;
}> = ({ text, onSave, onSplit }) => {
  const { t } = useTranslation();
  const [draft, setDraft] = useState<string | null>(null);
  const box = useRef<HTMLTextAreaElement>(null);

  // As tall as its text.
  useEffect(() => {
    const element = box.current;
    if (!element) return;
    element.style.height = "auto";
    element.style.height = `${element.scrollHeight}px`;
  }, [draft]);

  if (draft === null) {
    return (
      <button
        type="button"
        className="w-full cursor-text rounded px-1 text-start text-sm hover:bg-mid-gray/10"
        onClick={() => setDraft(text)}
      >
        {text}
      </button>
    );
  }
  const finish = () => {
    if (draft.trim() !== text) onSave(draft);
    setDraft(null);
  };
  return (
    <div className="space-y-1">
      <textarea
        ref={box}
        autoFocus
        rows={1}
        className="w-full resize-none rounded border border-mid-gray/30 bg-background px-1 text-sm"
        aria-label={t("meetings.edit.text")}
        value={draft}
        onChange={(event) => setDraft(event.target.value)}
        onBlur={finish}
        onKeyDown={(event) => {
          if (event.key === "Escape") setDraft(null);
          if (event.key === "Enter" && !event.shiftKey) {
            event.preventDefault();
            finish();
          }
        }}
      />
      <Button
        size="sm"
        variant="ghost"
        // Before the box loses focus, and with it the caret.
        onMouseDown={(event) => {
          event.preventDefault();
          const at = box.current?.selectionStart ?? 0;
          if (draft === text) onSplit(at);
          setDraft(null);
        }}
        disabled={draft !== text}
      >
        {t("meetings.edit.split")}
      </Button>
    </div>
  );
};

interface TranscriptEditorProps {
  meeting: Meeting;
  lines: TranscriptLine[];
}

export const TranscriptEditor: React.FC<TranscriptEditorProps> = ({
  meeting,
  lines: saved,
}) => {
  const { t } = useTranslation();
  const [lines, setLines] = useState(saved);
  const [history, setHistory] = useState<TranscriptLine[][]>([]);
  const [find, setFind] = useState("");
  const [replacement, setReplacement] = useState("");
  const player = useClipPlayer(meeting.id);
  const id = meeting.id;

  useEffect(() => setLines(saved), [saved]);

  const names = meeting.speaker_names ?? {};
  const nameOf = (key: string) => {
    const label = speakerLabel(meeting, key);
    return typeof label === "string"
      ? label
      : t(label.key, { number: label.number });
  };

  const store = async (next: TranscriptLine[]) => {
    const before = lines;
    setLines(next);
    if (!(await run(t, commands.saveMeetingLines(id, next)))) {
      setLines(before);
      return false;
    }
    return true;
  };

  const change = async (next: TranscriptLine[]) => {
    if (next === lines) return;
    const before = lines;
    if (await store(next)) setHistory((past) => [...past, before]);
  };

  const undo = async () => {
    const before = history[history.length - 1];
    if (before && (await store(before))) {
      setHistory((past) => past.slice(0, -1));
    }
  };

  const restore = async () => {
    const confirmed = await ask(t("meetings.edit.restoreConfirm"), {
      title: t("meetings.edit.restore"),
      kind: "warning",
    });
    if (confirmed && (await run(t, commands.restoreMeetingLines(id)))) {
      setHistory([]);
    }
  };

  const people = edits.speakers(lines);
  const matches = edits.countMatches(lines, find);

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center gap-2">
        <p className="flex-1 text-xs text-secondary">
          {t("meetings.edit.hint")}
        </p>
        <Button
          size="sm"
          variant="secondary"
          className="flex items-center gap-1.5"
          disabled={history.length === 0}
          onClick={() => void undo()}
        >
          <Undo2 className="h-3.5 w-3.5" />
          {t("meetings.edit.undo")}
        </Button>
        <Button
          size="sm"
          variant="secondary"
          disabled={!meeting.edited}
          onClick={() => void restore()}
        >
          {t("meetings.edit.restore")}
        </Button>
      </div>

      <section className="space-y-2">
        <h3 className="text-xs font-semibold text-text/70">
          {t("meetings.edit.speakers")}
        </h3>
        {people.map((person) => (
          <div key={person.key} className="flex items-center gap-2">
            <Input
              key={nameOf(person.key)}
              className="w-44"
              defaultValue={nameOf(person.key)}
              aria-label={t("meetings.detail.renameSpeaker", {
                name: nameOf(person.key),
              })}
              onBlur={(event) => {
                const name = event.target.value.trim();
                if (name !== nameOf(person.key)) {
                  void run(
                    t,
                    commands.renameMeetingSpeaker(id, person.key, name),
                  );
                }
              }}
              onKeyDown={(event) => {
                if (event.key === "Enter") event.currentTarget.blur();
              }}
            />
            <span className="flex-1 text-xs text-secondary">
              {t("meetings.edit.speakerLines", {
                count: person.lines,
                time: formatClock(person.ms),
              })}
            </span>
            {people.length > 1 && (
              <select
                className="rounded border border-mid-gray/30 bg-background px-1 py-0.5 text-xs"
                aria-label={t("meetings.edit.mergeLabel", {
                  name: nameOf(person.key),
                })}
                value=""
                onChange={(event) =>
                  void change(
                    edits.mergeSpeakers(lines, person.key, event.target.value),
                  )
                }
              >
                <option value="">{t("meetings.edit.merge")}</option>
                {people
                  .filter((other) => other.key !== person.key)
                  .map((other) => (
                    <option key={other.key} value={other.key}>
                      {nameOf(other.key)}
                    </option>
                  ))}
              </select>
            )}
          </div>
        ))}
      </section>

      <form
        className="flex flex-wrap items-center gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          if (matches > 0) {
            void change(edits.replaceAll(lines, find, replacement));
            setFind("");
            setReplacement("");
          }
        }}
      >
        <Input
          className="min-w-0 flex-1"
          value={find}
          placeholder={t("meetings.edit.find")}
          aria-label={t("meetings.edit.find")}
          onChange={(event) => setFind(event.target.value)}
        />
        <Input
          className="min-w-0 flex-1"
          value={replacement}
          placeholder={t("meetings.edit.replace")}
          aria-label={t("meetings.edit.replace")}
          onChange={(event) => setReplacement(event.target.value)}
        />
        <Button size="sm" type="submit" disabled={matches === 0}>
          {t("meetings.edit.replaceAll", { count: matches })}
        </Button>
      </form>

      <ol className="space-y-3">
        {lines.map((line, index) => {
          const key = clipKey(line);
          return (
            <li key={`${key}-${index}`}>
              <div className="flex flex-wrap items-center gap-2">
                <select
                  className="rounded border border-mid-gray/30 bg-background px-1 py-0.5 text-sm font-semibold"
                  aria-label={t("meetings.edit.lineSpeaker")}
                  value={line.speaker}
                  onChange={(event) => {
                    const speaker =
                      event.target.value === NEW_SPEAKER
                        ? edits.newSpeaker(lines, names)
                        : event.target.value;
                    void change(edits.setSpeaker(lines, index, speaker));
                  }}
                >
                  {people.map((person) => (
                    <option key={person.key} value={person.key}>
                      {nameOf(person.key)}
                    </option>
                  ))}
                  <option value={NEW_SPEAKER}>
                    {t("meetings.edit.newSpeaker")}
                  </option>
                </select>
                <span className="flex-1 text-xs text-secondary tabular-nums">
                  {formatClock(line.start_ms)}
                </span>
                <IconButton
                  label={t(
                    player.playing === key
                      ? "meetings.edit.stop"
                      : "meetings.edit.play",
                  )}
                  onClick={() => void player.toggle(line)}
                >
                  {player.playing === key ? (
                    <Square className="h-3.5 w-3.5 fill-current" />
                  ) : (
                    <Play className="h-3.5 w-3.5" />
                  )}
                </IconButton>
                {index > 0 && (
                  <IconButton
                    label={t("meetings.edit.join")}
                    onClick={() => void change(edits.joinUp(lines, index))}
                  >
                    <ListCollapse className="h-3.5 w-3.5" />
                  </IconButton>
                )}
                {index > 0 && (
                  <IconButton
                    label={t("meetings.edit.removeBefore")}
                    onClick={() =>
                      void change(edits.removeBefore(lines, index))
                    }
                  >
                    <ArrowUpToLine className="h-3.5 w-3.5" />
                  </IconButton>
                )}
                {index < lines.length - 1 && (
                  <IconButton
                    label={t("meetings.edit.removeAfter")}
                    onClick={() => void change(edits.removeAfter(lines, index))}
                  >
                    <ArrowDownToLine className="h-3.5 w-3.5" />
                  </IconButton>
                )}
                <IconButton
                  label={t("meetings.edit.remove")}
                  onClick={() => void change(edits.removeLine(lines, index))}
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </IconButton>
              </div>
              <LineText
                text={line.text}
                onSave={(text) =>
                  void change(edits.setText(lines, index, text))
                }
                onSplit={(at) => void change(edits.splitLine(lines, index, at))}
              />
            </li>
          );
        })}
      </ol>
    </div>
  );
};
