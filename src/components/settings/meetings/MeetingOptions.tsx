import React, { useMemo } from "react";
import { useTranslation } from "react-i18next";
import { Download } from "lucide-react";
import {
  commands,
  type MeetingSettings,
  type MeetingState,
  type ModelInfo,
  type PillPosition,
} from "@/bindings";
import { getLanguageLabel } from "@/lib/constants/languages";
import { formatModelSize } from "@/lib/utils/format";
import { useModelStore } from "@/stores/modelStore";
import { Button } from "../../ui/Button";
import { Dropdown, SettingContainer, ToggleSwitch } from "@/components/ui";
import { SettingsGroup } from "../../ui/SettingsGroup";
import { run } from "./useMeetings";

/** Must match HINGLISH_MODEL_ID in src-tauri/src/managers/model.rs. */
const HINGLISH_MODEL = "hinglish-apex";
const HINGLISH = "hi-Latn";

const DownloadRow: React.FC<{ model: ModelInfo }> = ({ model }) => {
  const { t } = useTranslation();
  const { downloadModel, downloadingModels, downloadProgress } =
    useModelStore();
  return (
    <div className="flex justify-end px-4 py-2">
      {model.id in downloadingModels ? (
        <span className="text-xs text-secondary" role="status">
          {t("meetings.settings.downloading", {
            name: model.name,
            percent: Math.round(downloadProgress[model.id]?.percentage ?? 0),
          })}
        </span>
      ) : (
        <Button
          size="sm"
          variant="primary-soft"
          className="flex items-center gap-1.5"
          onClick={() => void downloadModel(model.id)}
        >
          <Download className="h-3.5 w-3.5" />
          {t("meetings.settings.download", {
            name: model.name,
            size: formatModelSize(model.size_mb),
          })}
        </Button>
      )}
    </div>
  );
};

export const MeetingOptions: React.FC<{ state: MeetingState }> = ({
  state,
}) => {
  const { t } = useTranslation();
  const models = useModelStore((store) => store.models);
  const { settings } = state;

  const save = (change: Partial<MeetingSettings>) =>
    void run(t, commands.setMeetingSettings({ ...settings, ...change }));

  const usable = useMemo(
    () =>
      models.filter(
        (model) =>
          model.engine_type === "TranscribeCpp" &&
          // Old downloads superseded by the catalog are offered only when
          // already here, as on the Models page.
          (model.is_downloaded ||
            model.id === HINGLISH_MODEL ||
            !(typeof model.source === "object" && "Url" in model.source)),
      ),
    [models],
  );
  const find = (id: string | null) => usable.find((model) => model.id === id);

  const options = (compare: (a: ModelInfo, b: ModelInfo) => number) =>
    [...usable].sort(compare).map((model) => ({
      value: model.id,
      label: model.name,
      description: [
        t("meetings.settings.accuracy", {
          score: Math.round(model.accuracy_score * 100),
        }),
        formatModelSize(model.size_mb),
        !model.is_downloaded && t("meetings.settings.notDownloaded"),
      ]
        .filter(Boolean)
        .join(" · "),
    }));

  const model = find(settings.model);
  const liveModel = find(settings.live_model);
  const speakerModel = find(state.speaker_model);
  const englishModel = find(state.english_model);
  const languages = model?.supported_languages ?? [];
  // A model that cannot detect the language needs one named; the backend
  // then falls back to English, so show that rather than "Automatic".
  const canDetect = model?.supports_language_detection ?? true;
  const hinglish =
    settings.model === HINGLISH_MODEL ||
    (settings.language === HINGLISH && languages.includes("hi"));
  const language = hinglish
    ? HINGLISH
    : settings.language !== "auto" && languages.includes(settings.language)
      ? settings.language
      : canDetect
        ? "auto"
        : (languages.find((code) => code.startsWith("en")) ??
          languages[0] ??
          "auto");

  // Mixed speech needs the model trained for it, live and after, so the
  // language brings its model along and leaving takes it away again.
  const chooseLanguage = (value: string) => {
    if (value === HINGLISH) {
      save({
        language: value,
        model: HINGLISH_MODEL,
        live_model: HINGLISH_MODEL,
      });
      return;
    }
    save({
      language: value,
      model: settings.model === HINGLISH_MODEL ? "" : settings.model,
      live_model:
        settings.live_model === HINGLISH_MODEL ? "" : settings.live_model,
    });
  };

  return (
    <SettingsGroup title={t("meetings.settings.title")}>
      <SettingContainer
        title={t("meetings.settings.model")}
        description={t("meetings.settings.modelDescription")}
        descriptionMode="inline"
        grouped
      >
        <Dropdown
          options={options((a, b) => b.accuracy_score - a.accuracy_score)}
          selectedValue={settings.model}
          onSelect={(value) => save({ model: value })}
        />
      </SettingContainer>
      {model && !model.is_downloaded && <DownloadRow model={model} />}

      <SettingContainer
        title={t("meetings.settings.language")}
        description={t("meetings.settings.languageDescription")}
        descriptionMode="inline"
        grouped
      >
        <Dropdown
          options={[
            {
              value: HINGLISH,
              label: t("meetings.settings.languageHinglish"),
              description: t("meetings.settings.languageHinglishDescription"),
            },
            ...(canDetect
              ? [{ value: "auto", label: t("meetings.settings.languageAuto") }]
              : []),
            ...languages.map((code) => ({
              value: code,
              label: getLanguageLabel(code) ?? code,
            })),
          ]}
          selectedValue={language}
          onSelect={chooseLanguage}
        />
      </SettingContainer>

      {settings.model === HINGLISH_MODEL &&
        englishModel &&
        !englishModel.is_downloaded && (
          <>
            <p className="px-4 pt-2 text-xs text-secondary">
              {t("meetings.settings.englishModelMissing")}
            </p>
            <DownloadRow model={englishModel} />
          </>
        )}

      <ToggleSwitch
        label={t("meetings.settings.speakers")}
        description={t("meetings.settings.speakersDescription")}
        descriptionMode="inline"
        grouped
        checked={settings.separate_speakers}
        onChange={(checked) => save({ separate_speakers: checked })}
      />
      {settings.separate_speakers &&
        speakerModel &&
        !speakerModel.is_downloaded && <DownloadRow model={speakerModel} />}

      <ToggleSwitch
        label={t("meetings.settings.live")}
        description={t("meetings.settings.liveDescription")}
        descriptionMode="inline"
        grouped
        checked={settings.live_enabled}
        onChange={(checked) => save({ live_enabled: checked })}
      />
      {settings.live_enabled && (
        <SettingContainer
          title={t("meetings.settings.liveModel")}
          description={t("meetings.settings.liveModelDescription")}
          descriptionMode="inline"
          grouped
        >
          <Dropdown
            options={options((a, b) => b.speed_score - a.speed_score)}
            selectedValue={settings.live_model}
            onSelect={(value) => save({ live_model: value })}
          />
        </SettingContainer>
      )}
      {settings.live_enabled && liveModel && !liveModel.is_downloaded && (
        <DownloadRow model={liveModel} />
      )}
    </SettingsGroup>
  );
};

/** What reminds the user that a recording is running. */
export const MeetingReminders: React.FC<{ state: MeetingState }> = ({
  state,
}) => {
  const { t } = useTranslation();
  const { settings } = state;
  const save = (change: Partial<MeetingSettings>) =>
    void run(t, commands.setMeetingSettings({ ...settings, ...change }));

  return (
    <SettingsGroup title={t("meetings.settings.whileRecording")}>
      <SettingContainer
        title={t("meetings.settings.pill")}
        description={t("meetings.settings.pillDescription")}
        descriptionMode="inline"
        grouped
      >
        <Dropdown
          options={[
            { value: "bottom", label: t("meetings.settings.pillBottom") },
            { value: "top", label: t("meetings.settings.pillTop") },
            { value: "off", label: t("meetings.settings.pillOff") },
          ]}
          // Dragged elsewhere: neither is ticked, and picking one goes back.
          selectedValue={
            settings.pill !== "off" && settings.pill_spot
              ? null
              : (settings.pill ?? "bottom")
          }
          placeholder={t("meetings.settings.pillDragged")}
          onSelect={(value) =>
            save({ pill: value as PillPosition, pill_spot: null })
          }
        />
      </SettingContainer>
      {settings.pill !== "off" && (
        <ToggleSwitch
          label={t("meetings.settings.pillShared")}
          description={t("meetings.settings.pillSharedDescription")}
          descriptionMode="inline"
          grouped
          checked={settings.pill_hides_when_shared ?? true}
          onChange={(checked) => save({ pill_hides_when_shared: checked })}
        />
      )}
      <ToggleSwitch
        label={t("meetings.settings.reminders")}
        description={t("meetings.settings.remindersDescription")}
        descriptionMode="inline"
        grouped
        checked={settings.reminders ?? true}
        onChange={(checked) => save({ reminders: checked })}
      />
    </SettingsGroup>
  );
};
