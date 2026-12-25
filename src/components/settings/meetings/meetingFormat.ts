import type { Meeting } from "@/bindings";

/** 3_725_000 -> "1:02:05"; under an hour, "2:05". */
export const formatClock = (ms: number): string => {
  const total = Math.max(0, Math.floor(ms / 1000));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor(total / 60) % 60;
  const seconds = String(total % 60).padStart(2, "0");
  return hours > 0
    ? `${hours}:${String(minutes).padStart(2, "0")}:${seconds}`
    : `${minutes}:${seconds}`;
};

/** Peak level (0..1) to a meter width in percent, on a 60 dB scale so
 * ordinary speech is visible. */
export const meterPercent = (level: number): number => {
  if (level <= 0.001) return 0;
  return Math.min(100, Math.round((1 + Math.log10(level) / 3) * 100));
};

type Label = { key: string; number?: number };

/** The user's name for a speaker, or which translated label to show. */
export const speakerLabel = (
  meeting: Pick<Meeting, "speaker_names"> | null,
  speaker: string,
): string | Label => {
  const name = meeting?.speaker_names?.[speaker];
  if (name) return name;
  const number = /^s(\d+)$/.exec(speaker);
  if (number) {
    return { key: "meetings.speaker.numbered", number: Number(number[1]) };
  }
  return {
    key: speaker === "me" ? "meetings.speaker.me" : "meetings.speaker.others",
  };
};
