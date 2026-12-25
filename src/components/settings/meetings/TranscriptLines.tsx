import React from "react";
import { useTranslation } from "react-i18next";
import type { Meeting, TranscriptLine } from "@/bindings";
import { formatClock, speakerLabel } from "./meetingFormat";

interface TranscriptLinesProps {
  meeting: Meeting | null;
  lines: TranscriptLine[];
  /** Makes speaker names clickable. */
  onSpeaker?: (speaker: string, name: string) => void;
}

export const TranscriptLines: React.FC<TranscriptLinesProps> = ({
  meeting,
  lines,
  onSpeaker,
}) => {
  const { t } = useTranslation();
  return (
    <ol className="space-y-3">
      {lines.map((line) => {
        const label = speakerLabel(meeting, line.speaker);
        const name =
          typeof label === "string"
            ? label
            : t(label.key, { number: label.number });
        return (
          <li key={`${line.start_ms}-${line.speaker}`}>
            <div className="flex items-baseline gap-2">
              {onSpeaker ? (
                <button
                  type="button"
                  className="text-sm font-semibold cursor-pointer hover:underline"
                  title={t("meetings.detail.renameSpeaker", { name })}
                  onClick={() => onSpeaker(line.speaker, name)}
                >
                  {name}
                </button>
              ) : (
                <span className="text-sm font-semibold">{name}</span>
              )}
              <span className="text-xs text-secondary tabular-nums">
                {formatClock(line.start_ms)}
              </span>
            </div>
            <p className="text-sm select-text cursor-text">{line.text}</p>
          </li>
        );
      })}
    </ol>
  );
};
