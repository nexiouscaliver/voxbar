import React, { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Circle, Square } from "lucide-react";
import {
  commands,
  type MeetingLevelEvent,
  type MeetingState,
  type TranscriptLine,
} from "@/bindings";
import { Alert } from "../../ui/Alert";
import { Button } from "../../ui/Button";
import { SettingsGroup } from "../../ui/SettingsGroup";
import { formatClock, meterPercent } from "./meetingFormat";
import { TranscriptLines } from "./TranscriptLines";
import { run } from "./useMeetings";

/** Long enough that a normal call has made some sound. */
const SILENCE_HINT_MS = 20_000;

const Meter: React.FC<{ label: string; level: number }> = ({
  label,
  level,
}) => (
  <div className="flex items-center gap-3">
    <span className="w-48 shrink-0 truncate text-xs text-secondary">
      {label}
    </span>
    <div className="h-1.5 flex-1 overflow-hidden rounded-full bg-mid-gray/20">
      <div
        className="h-full rounded-full bg-background-ui transition-[width] duration-200"
        style={{ width: `${meterPercent(level)}%` }}
      />
    </div>
  </div>
);

interface MeetingRecorderProps {
  state: MeetingState;
  level: MeetingLevelEvent | null;
  liveLines: TranscriptLine[];
  onFinished: (id: string) => void;
}

export const MeetingRecorder: React.FC<MeetingRecorderProps> = ({
  state,
  level,
  liveLines,
  onFinished,
}) => {
  const { t } = useTranslation();
  const [busy, setBusy] = useState(false);
  const liveEnd = useRef<HTMLDivElement>(null);
  const recording = state.recording !== null;

  useEffect(() => {
    liveEnd.current?.scrollIntoView({ block: "nearest" });
  }, [liveLines]);

  const start = async () => {
    setBusy(true);
    await run(t, commands.startMeeting());
    setBusy(false);
  };

  const stop = async () => {
    setBusy(true);
    const result = await run(t, commands.stopMeeting());
    setBusy(false);
    if (result?.data) onFinished(result.data);
  };

  const problems = [
    level?.write_error &&
      t("meetings.writeProblem", { error: level.write_error }),
    level?.system_error &&
      t("meetings.systemProblem", { error: level.system_error }),
    level?.mic_error && t("meetings.micProblem", { error: level.mic_error }),
    level?.live_error &&
      t("meetings.liveProblem", {
        error: t(`meetings.errors.${level.live_error}`, {
          defaultValue: level.live_error,
        }),
      }),
    level &&
      !level.system_heard &&
      !level.system_error &&
      level.elapsed_ms > SILENCE_HINT_MS &&
      t("meetings.systemSilent"),
  ].filter((problem): problem is string => Boolean(problem));

  return (
    <SettingsGroup
      title={t("meetings.title")}
      description={t("meetings.description")}
    >
      {!state.supported ? (
        <Alert variant="info" contained>
          {t("meetings.unsupported")}
        </Alert>
      ) : (
        <div className="space-y-3 p-4">
          <div className="flex items-center justify-between gap-4">
            {recording ? (
              <div className="flex items-center gap-2" role="status">
                <Circle className="h-3 w-3 animate-pulse fill-error text-error" />
                <span className="text-sm font-medium">
                  {t("meetings.recording")}
                </span>
                <span className="text-sm tabular-nums">
                  {formatClock(level?.elapsed_ms ?? 0)}
                </span>
              </div>
            ) : (
              <p className="text-xs text-secondary">{t("meetings.consent")}</p>
            )}
            {recording && state.settings.pill !== "off" && (
              <Button
                variant="ghost"
                className="ms-auto shrink-0"
                onClick={() =>
                  void run(t, commands.hideMeetingPill(!state.pill_away))
                }
              >
                {t(
                  state.pill_away
                    ? "meetings.pill.showAgain"
                    : "meetings.pill.hideShort",
                )}
              </Button>
            )}
            {recording ? (
              <Button
                variant="danger"
                className="flex shrink-0 items-center gap-2"
                disabled={busy}
                onClick={() => void stop()}
              >
                <Square className="h-3.5 w-3.5 fill-current" />
                {busy ? t("meetings.stopping") : t("meetings.stop")}
              </Button>
            ) : (
              <Button
                className="flex shrink-0 items-center gap-2"
                disabled={busy}
                onClick={() => void start()}
              >
                <Circle className="h-3.5 w-3.5 fill-current" />
                {busy ? t("meetings.starting") : t("meetings.start")}
              </Button>
            )}
          </div>

          {recording && (
            <div className="space-y-2">
              <Meter
                label={t("meetings.call")}
                level={level?.system_level ?? 0}
              />
              <Meter
                label={level?.mic_name ?? t("meetings.you")}
                level={level?.mic_level ?? 0}
              />
            </div>
          )}

          {recording &&
            problems.map((problem) => (
              <Alert key={problem} variant="warning">
                {problem}
              </Alert>
            ))}

          {recording && state.live && (
            <div className="space-y-2 border-t border-mid-gray/20 pt-3">
              <h3 className="text-xs font-semibold text-text/70">
                {t("meetings.live.title")}
              </h3>
              <div className="max-h-64 overflow-y-auto">
                {liveLines.length === 0 ? (
                  <p className="text-xs text-secondary">
                    {t("meetings.live.waiting")}
                  </p>
                ) : (
                  <TranscriptLines meeting={null} lines={liveLines} />
                )}
                <div ref={liveEnd} />
              </div>
            </div>
          )}
        </div>
      )}
    </SettingsGroup>
  );
};
