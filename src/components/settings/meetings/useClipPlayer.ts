import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { commands, type TranscriptLine } from "@/bindings";
import { run } from "./useMeetings";

/** A little before and after, so the first and last words are whole. */
const PAD_MS = 300;

/** Plays one line of a meeting's recording at a time. */
export const useClipPlayer = (meetingId: string) => {
  const { t } = useTranslation();
  const audio = useRef<HTMLAudioElement | null>(null);
  const wanted = useRef<string | null>(null);
  const [playing, setPlaying] = useState<string | null>(null);

  const stop = useCallback(() => {
    wanted.current = null;
    audio.current?.pause();
    audio.current = null;
    setPlaying(null);
  }, []);

  useEffect(() => stop, [stop]);

  const toggle = async (line: TranscriptLine) => {
    const key = clipKey(line);
    const wasPlaying = playing === key;
    stop();
    if (wasPlaying) return;
    wanted.current = key;
    setPlaying(key);
    const clip = await run(
      t,
      commands.getMeetingClip(
        meetingId,
        Math.max(0, line.start_ms - PAD_MS),
        line.end_ms + PAD_MS,
      ),
    );
    // Another line may have been chosen meanwhile.
    if (wanted.current !== key) return;
    if (!clip) {
      stop();
      return;
    }
    const element = new Audio(`data:audio/wav;base64,${clip.data}`);
    element.onended = stop;
    audio.current = element;
    await element.play().catch(stop);
  };

  return { playing, toggle };
};

export const clipKey = (line: TranscriptLine) =>
  `${line.start_ms}-${line.speaker}`;
