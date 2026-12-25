import React, { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import { ChevronDown, ExternalLink, EyeOff, Square } from "lucide-react";
import { commands, events, type MeetingLevelEvent } from "@/bindings";
import {
  formatClock,
  meterPercent,
} from "../components/settings/meetings/meetingFormat";
import { meetingError } from "../components/settings/meetings/useMeetings";

const Level: React.FC<{ label: string; level: number }> = ({
  label,
  level,
}) => (
  <div className="flex items-center gap-2">
    <span className="w-28 shrink-0 truncate text-[11px] text-secondary">
      {label}
    </span>
    <div className="h-1 flex-1 overflow-hidden rounded-full bg-mid-gray/25">
      <div
        className="h-full rounded-full bg-success transition-[width] duration-200"
        style={{ width: `${meterPercent(level)}%` }}
      />
    </div>
  </div>
);

/** Pixels the pointer may wander during a click. */
const DRAG_FROM = 4;

/** Drag the window by anything in it, buttons too, without the drop also
 * counting as a click. */
const useDrag = () => {
  const from = useRef<{ x: number; y: number } | null>(null);
  const dragged = useRef(false);

  // On the page, not the pill: a quick pointer is off the pill at once.
  useEffect(() => {
    const move = (event: PointerEvent) => {
      const start = from.current;
      if (!start || !(event.buttons & 1)) return;
      const far = Math.hypot(event.clientX - start.x, event.clientY - start.y);
      if (far < DRAG_FROM) return;
      from.current = null;
      dragged.current = true;
      void commands.dragMeetingPill(start.x, start.y);
    };
    window.addEventListener("pointermove", move);
    return () => window.removeEventListener("pointermove", move);
  }, []);

  return {
    onPointerDown: (event: React.PointerEvent) => {
      dragged.current = false;
      from.current =
        event.button === 0 ? { x: event.clientX, y: event.clientY } : null;
    },
    onClickCapture: (event: React.MouseEvent) => {
      if (dragged.current) event.stopPropagation();
      dragged.current = false;
    },
  };
};

/** The window is sized in src-tauri/src/meetings/pill.rs to fit each form. */
export const MeetingPill: React.FC = () => {
  const { t } = useTranslation();
  const [level, setLevel] = useState<MeetingLevelEvent | null>(null);
  const [open, setOpen] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const drag = useDrag();

  useEffect(() => {
    const listeners = [
      events.meetingLevelEvent.listen((event) => setLevel(event.payload)),
      // Shown again for the next meeting: start closed, from zero.
      listen("meeting-pill-shown", () => {
        setOpen(false);
        setStopping(false);
        setError(null);
        setLevel(null);
      }),
    ];
    return () => {
      listeners.forEach((listener) => void listener.then((stop) => stop()));
    };
  }, []);

  const toggle = (next: boolean) => {
    setOpen(next);
    void commands.openMeetingPill(next);
  };

  const stop = async () => {
    setStopping(true);
    const result = await commands.stopMeeting();
    if (result.status === "error") {
      setStopping(false);
      setError(meetingError(t, result.error));
    }
  };

  const time = formatClock(level?.elapsed_ms ?? 0);
  const problem =
    error ??
    level?.write_error ??
    level?.system_error ??
    level?.mic_error ??
    null;
  const dot = (
    <span
      className={`h-2 w-2 shrink-0 animate-pulse rounded-full motion-reduce:animate-none ${
        problem ? "bg-error" : "bg-success"
      }`}
    />
  );
  const surface =
    "border border-mid-gray/30 bg-background text-text shadow-md select-none";

  if (!open) {
    return (
      <div className="flex h-full items-center justify-center" {...drag}>
        <button
          type="button"
          className={`flex h-8 cursor-pointer items-center gap-2 rounded-full px-3 ${surface}`}
          aria-label={t("meetings.pill.open", { time })}
          aria-expanded={false}
          onClick={() => toggle(true)}
        >
          {dot}
          <span className="text-xs font-medium tabular-nums">{time}</span>
        </button>
      </div>
    );
  }

  return (
    <div className="h-full p-1.5" {...drag}>
      <div
        className={`flex h-full flex-col justify-between rounded-xl p-3 ${surface}`}
      >
        <div className="flex items-center gap-2">
          {dot}
          <span className="flex-1 truncate text-xs font-medium">
            {t("meetings.recording")}
            <span className="ms-2 tabular-nums">{time}</span>
          </span>
          <button
            type="button"
            className="cursor-pointer rounded p-1 hover:bg-mid-gray/20"
            aria-label={t("meetings.pill.hide")}
            title={t("meetings.pill.hide")}
            onClick={() => void commands.hideMeetingPill(true)}
          >
            <EyeOff className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            className="cursor-pointer rounded p-1 hover:bg-mid-gray/20"
            aria-label={t("meetings.pill.close")}
            aria-expanded
            onClick={() => toggle(false)}
          >
            <ChevronDown className="h-3.5 w-3.5" />
          </button>
        </div>
        {problem ? (
          <p className="line-clamp-2 text-[11px] text-error" role="alert">
            {error ? t("meetings.pill.stopFailed", { error }) : problem}
          </p>
        ) : (
          <div className="space-y-1.5">
            <Level
              label={t("meetings.call")}
              level={level?.system_level ?? 0}
            />
            <Level
              label={level?.mic_name ?? t("meetings.you")}
              level={level?.mic_level ?? 0}
            />
          </div>
        )}
        <div className="flex items-center gap-2">
          <button
            type="button"
            className="flex flex-1 cursor-pointer items-center justify-center gap-1.5 rounded-md bg-red-600 px-2 py-1 text-xs font-medium text-white disabled:opacity-60"
            disabled={stopping}
            onClick={() => void stop()}
          >
            <Square className="h-3 w-3 fill-current" />
            {stopping ? t("meetings.stopping") : t("meetings.stop")}
          </button>
          <button
            type="button"
            className="cursor-pointer rounded-md p-1.5 hover:bg-mid-gray/20"
            aria-label={t("meetings.pill.page")}
            title={t("meetings.pill.page")}
            onClick={() => void commands.showMeetingsPage()}
          >
            <ExternalLink className="h-3.5 w-3.5" />
          </button>
        </div>
      </div>
    </div>
  );
};
