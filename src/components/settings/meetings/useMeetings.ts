import { useCallback, useEffect, useState } from "react";
import type { TFunction } from "i18next";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import {
  commands,
  events,
  type Meeting,
  type MeetingLevelEvent,
  type MeetingState,
  type TranscriptLine,
} from "@/bindings";

type Result<T> = { status: "ok"; data: T } | { status: "error"; error: string };

/** The backend sends codes for the failures a person can act on; anything
 * else is a raw message, shown as it is. */
export const meetingError = (t: TFunction, error: string): string =>
  t(`meetings.errors.${error}`, { defaultValue: error });

/** Run a command and toast its failure. Resolves to null when it failed. */
export const run = async <T>(
  t: TFunction,
  command: Promise<Result<T>>,
): Promise<{ data: T } | null> => {
  const result = await command;
  if (result.status === "ok") return { data: result.data };
  toast.error(meetingError(t, result.error));
  return null;
};

export const useMeetings = () => {
  const { t } = useTranslation();
  const [state, setState] = useState<MeetingState | null>(null);
  const [meetings, setMeetings] = useState<Meeting[]>([]);
  const [level, setLevel] = useState<MeetingLevelEvent | null>(null);
  const [liveLines, setLiveLines] = useState<TranscriptLine[]>([]);

  const refresh = useCallback(async () => {
    const [next, list] = await Promise.all([
      commands.getMeetingState(),
      commands.listMeetings(),
    ]);
    if (next.status === "ok") {
      setState(next.data);
      setLiveLines(next.data.live_lines);
      if (!next.data.recording) setLevel(null);
    }
    if (list.status === "ok") setMeetings(list.data);
  }, []);

  useEffect(() => {
    void refresh();
    const listeners = [
      events.meetingsChangedEvent.listen(() => void refresh()),
      events.meetingLevelEvent.listen((event) => setLevel(event.payload)),
      events.meetingLiveEvent.listen((event) =>
        setLiveLines(event.payload.lines),
      ),
    ];
    listeners.push(
      events.meetingPolishFailedEvent.listen((event) =>
        toast.error(
          t(
            event.payload.note
              ? "meetings.notes.failed"
              : "meetings.detail.polishFailed",
            {
              error: meetingError(t, event.payload.error),
            },
          ),
        ),
      ),
    );
    return () => {
      listeners.forEach((listener) => void listener.then((stop) => stop()));
    };
  }, [refresh, t]);

  return { state, meetings, level, liveLines };
};
