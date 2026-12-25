import React, { useState } from "react";
import { useTranslation } from "react-i18next";
import { ChevronRight } from "lucide-react";
import { formatDateTime } from "@/utils/dateFormat";
import { SettingsGroup } from "../../ui/SettingsGroup";
import { MeetingDetailView } from "./MeetingDetailView";
import { formatClock } from "./meetingFormat";
import { MeetingAgents } from "./MeetingAgents";
import { MeetingPolish } from "./MeetingPolish";
import { MeetingOptions, MeetingReminders } from "./MeetingOptions";
import { MeetingRecorder } from "./MeetingRecorder";
import { useMeetings } from "./useMeetings";

/**
 * Record a call (whatever the Mac plays, plus the microphone) and transcribe
 * it afterwards with a high-quality model. The recording is independent of
 * dictation: its own files, its own model, its own process.
 */
export const MeetingsSettings: React.FC = () => {
  const { t, i18n } = useTranslation();
  const { state, meetings, level, liveLines } = useMeetings();
  const [openId, setOpenId] = useState<string | null>(null);

  if (!state) return null;

  const open = meetings.find((meeting) => meeting.id === openId);
  if (open) {
    return (
      <MeetingDetailView
        key={open.id}
        meeting={open}
        state={state}
        onBack={() => setOpenId(null)}
      />
    );
  }

  return (
    <div className="max-w-3xl w-full mx-auto space-y-6">
      <MeetingRecorder
        state={state}
        level={level}
        liveLines={liveLines}
        onFinished={setOpenId}
      />
      {state.supported && <MeetingOptions state={state} />}
      {state.supported && <MeetingReminders state={state} />}
      {state.supported && <MeetingPolish state={state} />}
      {state.supported && <MeetingAgents />}
      <SettingsGroup title={t("meetings.list.title")}>
        {meetings.length === 0 ? (
          <p className="p-4 text-sm text-secondary">
            {t("meetings.list.empty")}
          </p>
        ) : (
          meetings.map((meeting) => {
            const date = formatDateTime(
              String(meeting.started_at),
              i18n.language,
            );
            return (
              <button
                key={meeting.id}
                type="button"
                className="flex w-full cursor-pointer items-center justify-between gap-3 px-4 py-3 text-start hover:bg-mid-gray/10"
                onClick={() => setOpenId(meeting.id)}
              >
                <span className="min-w-0">
                  <span className="block truncate text-sm font-medium">
                    {meeting.title || t("meetings.list.untitled", { date })}
                  </span>
                  <span className="block text-xs text-secondary">
                    {[
                      meeting.title && date,
                      formatClock(meeting.duration_ms),
                      t(
                        meeting.status === "transcribed"
                          ? "meetings.list.transcribed"
                          : "meetings.list.recorded",
                      ),
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  </span>
                </span>
                <ChevronRight className="h-4 w-4 shrink-0 text-secondary rtl:rotate-180" />
              </button>
            );
          })
        )}
      </SettingsGroup>
    </div>
  );
};
