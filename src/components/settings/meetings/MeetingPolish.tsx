import React, { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { commands, type MeetingState, type PolishSettings } from "@/bindings";
import { Dropdown, SettingContainer } from "@/components/ui";
import { Button } from "../../ui/Button";
import { Input } from "../../ui/Input";
import { SettingsGroup } from "../../ui/SettingsGroup";
import { Textarea } from "../../ui/Textarea";
import { run } from "./useMeetings";

/** What corrects a transcript when the user asks for it. */
export const MeetingPolish: React.FC<{ state: MeetingState }> = ({ state }) => {
  const { t } = useTranslation();
  const [key, setKey] = useState("");
  const [testing, setTesting] = useState(false);
  const { settings } = state;
  const { polish } = settings;

  const save = (change: Partial<PolishSettings>) =>
    void run(
      t,
      commands.setMeetingSettings({
        ...settings,
        polish: { ...polish, ...change },
      }),
    );

  const saveKey = async () => {
    if (key.trim() && (await run(t, commands.setMeetingPolishKey(key)))) {
      setKey("");
    }
  };

  const test = async () => {
    setTesting(true);
    const answer = await run(t, commands.testMeetingPolish());
    setTesting(false);
    if (answer) {
      toast.success(
        t("meetings.polish.testOk", { answer: answer.data.slice(0, 200) }),
      );
    }
  };

  const text = (field: "base_url" | "model", placeholder: string) => (
    <Input
      key={polish[field]}
      className="w-72"
      variant="compact"
      defaultValue={polish[field]}
      placeholder={placeholder}
      spellCheck={false}
      aria-label={t(
        field === "model" ? "meetings.polish.model" : "meetings.polish.url",
      )}
      onBlur={(event) => {
        const value = event.target.value.trim();
        if (value !== polish[field]) save({ [field]: value });
      }}
    />
  );

  return (
    <SettingsGroup title={t("meetings.polish.title")}>
      <SettingContainer
        title={t("meetings.polish.engine")}
        description={t("meetings.polish.engineDescription")}
        descriptionMode="inline"
        grouped
      >
        <Dropdown
          options={[
            {
              value: "page",
              label: t("meetings.polish.enginePage"),
              description: t("meetings.polish.enginePageDescription"),
            },
            {
              value: "own",
              label: t("meetings.polish.engineOwn"),
              description: t("meetings.polish.engineOwnDescription"),
            },
          ]}
          selectedValue={polish.own_server ? "own" : "page"}
          onSelect={(value) => save({ own_server: value === "own" })}
        />
      </SettingContainer>
      {polish.own_server && (
        <>
          <SettingContainer
            title={t("meetings.polish.url")}
            description={t("meetings.polish.urlDescription")}
            descriptionMode="inline"
            grouped
          >
            {text("base_url", "http://localhost:8000/v1")}
          </SettingContainer>
          <SettingContainer
            title={t("meetings.polish.model")}
            description={t("meetings.polish.modelDescription")}
            descriptionMode="inline"
            grouped
          >
            {text("model", "")}
          </SettingContainer>
          <SettingContainer
            title={t("meetings.polish.key")}
            description={t("meetings.polish.keyDescription")}
            descriptionMode="inline"
            grouped
          >
            <div className="flex items-center gap-2">
              <Input
                type="password"
                className="w-72"
                variant="compact"
                value={key}
                autoComplete="off"
                placeholder={
                  state.polish_key ? t("meetings.polish.keySaved") : ""
                }
                aria-label={t("meetings.polish.key")}
                onChange={(event) => setKey(event.target.value)}
                onBlur={() => void saveKey()}
              />
              {state.polish_key && (
                <Button
                  size="sm"
                  variant="danger-ghost"
                  onClick={() => void run(t, commands.setMeetingPolishKey(""))}
                >
                  {t("meetings.polish.keyRemove")}
                </Button>
              )}
            </div>
          </SettingContainer>
        </>
      )}
      <SettingContainer
        title={t("meetings.polish.instructions")}
        description={t("meetings.polish.instructionsDescription")}
        descriptionMode="inline"
        layout="stacked"
        grouped
      >
        <Textarea
          key={polish.instructions}
          className="w-full"
          rows={2}
          defaultValue={polish.instructions}
          aria-label={t("meetings.polish.instructions")}
          onBlur={(event) => {
            if (event.target.value !== polish.instructions) {
              save({ instructions: event.target.value });
            }
          }}
        />
      </SettingContainer>
      <div className="flex justify-end px-4 py-2">
        <Button
          size="sm"
          variant="secondary"
          disabled={testing}
          onClick={() => void test()}
        >
          {t(testing ? "meetings.polish.testing" : "meetings.polish.test")}
        </Button>
      </div>
    </SettingsGroup>
  );
};
