import type { TranscriptLine } from "@/bindings";

/** Every edit returns a new list, so the old one can be kept for undo. */

export const setText = (
  lines: TranscriptLine[],
  index: number,
  text: string,
): TranscriptLine[] =>
  text.trim() === ""
    ? removeLine(lines, index)
    : lines.map((line, i) =>
        i === index ? { ...line, text: text.trim() } : line,
      );

export const setSpeaker = (
  lines: TranscriptLine[],
  index: number,
  speaker: string,
): TranscriptLine[] =>
  lines.map((line, i) => (i === index ? { ...line, speaker } : line));

export const removeLine = (
  lines: TranscriptLine[],
  index: number,
): TranscriptLine[] => lines.filter((_, i) => i !== index);

export const removeAfter = (
  lines: TranscriptLine[],
  index: number,
): TranscriptLine[] => lines.slice(0, index + 1);

export const removeBefore = (
  lines: TranscriptLine[],
  index: number,
): TranscriptLine[] => lines.slice(index);

/** Join a line to the one above it, which keeps its speaker. */
export const joinUp = (
  lines: TranscriptLine[],
  index: number,
): TranscriptLine[] => {
  if (index <= 0 || index >= lines.length) return lines;
  const above = lines[index - 1];
  const line = lines[index];
  const joined = {
    ...above,
    end_ms: Math.max(above.end_ms, line.end_ms),
    text: `${above.text} ${line.text}`,
  };
  return [...lines.slice(0, index - 1), joined, ...lines.slice(index + 1)];
};

/** Split a line in two at a place in its text. The time of the split is
 * estimated from how far into the text it is. */
export const splitLine = (
  lines: TranscriptLine[],
  index: number,
  at: number,
): TranscriptLine[] => {
  const line = lines[index];
  const first = line.text.slice(0, at).trim();
  const second = line.text.slice(at).trim();
  if (!first || !second) return lines;
  const middle = Math.round(
    line.start_ms + ((line.end_ms - line.start_ms) * at) / line.text.length,
  );
  return [
    ...lines.slice(0, index),
    { ...line, end_ms: middle, text: first },
    { ...line, start_ms: middle, text: second },
    ...lines.slice(index + 1),
  ];
};

/** Everything one speaker said becomes another's. */
export const mergeSpeakers = (
  lines: TranscriptLine[],
  from: string,
  into: string,
): TranscriptLine[] =>
  lines.map((line) =>
    line.speaker === from ? { ...line, speaker: into } : line,
  );

const escape = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** Whole words only, in any case: a misheard name is wrong everywhere, but
 * "Ram" must not change "Program". */
const wholeWord = (find: string) =>
  new RegExp(
    `(?<![\\p{L}\\p{N}])${escape(find.trim())}(?![\\p{L}\\p{N}])`,
    "giu",
  );

export const countMatches = (lines: TranscriptLine[], find: string): number =>
  find.trim() === ""
    ? 0
    : lines.reduce(
        (sum, line) => sum + (line.text.match(wholeWord(find))?.length ?? 0),
        0,
      );

export const replaceAll = (
  lines: TranscriptLine[],
  find: string,
  replacement: string,
): TranscriptLine[] =>
  find.trim() === ""
    ? lines
    : lines
        .map((line) => ({
          ...line,
          text: line.text
            .replace(wholeWord(find), () => replacement.trim())
            .replace(/\s{2,}/g, " ")
            .trim(),
        }))
        .filter((line) => line.text !== "");

export interface SpeakerSummary {
  key: string;
  lines: number;
  ms: number;
}

/** Who speaks, in order of appearance, and how much. */
export const speakers = (lines: TranscriptLine[]): SpeakerSummary[] => {
  const found = new Map<string, SpeakerSummary>();
  for (const line of lines) {
    const entry = found.get(line.speaker) ?? {
      key: line.speaker,
      lines: 0,
      ms: 0,
    };
    entry.lines += 1;
    entry.ms += line.end_ms - line.start_ms;
    found.set(line.speaker, entry);
  }
  return [...found.values()];
};

/** A key no line uses yet, nor any name given earlier. */
export const newSpeaker = (
  lines: TranscriptLine[],
  names: Partial<Record<string, string>>,
): string => {
  const taken = new Set([
    ...lines.map((line) => line.speaker),
    ...Object.keys(names),
  ]);
  let number = 1;
  while (taken.has(`s${number}`)) number += 1;
  return `s${number}`;
};
