import React, { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { Copy } from "lucide-react";
import { toast } from "sonner";
import { commands } from "@/bindings";
import { SettingContainer } from "@/components/ui";
import { Button } from "../../ui/Button";
import { SettingsGroup } from "../../ui/SettingsGroup";

const Snippet: React.FC<{ title: string; about: string; text: string }> = ({
  title,
  about,
  text,
}) => {
  const { t } = useTranslation();
  const copy = async () => {
    await writeText(text);
    toast.success(t("meetings.agents.copied"));
  };
  return (
    <SettingContainer
      title={title}
      description={about}
      descriptionMode="inline"
      layout="stacked"
      grouped
    >
      <div className="flex items-start gap-2">
        <pre className="min-w-0 flex-1 cursor-text select-text overflow-x-auto rounded-lg bg-mid-gray/10 p-2 text-xs">
          {text}
        </pre>
        <Button
          size="sm"
          variant="secondary"
          className="flex items-center gap-1.5"
          aria-label={`${t("meetings.agents.copy")}: ${title}`}
          onClick={() => void copy()}
        >
          <Copy className="h-3.5 w-3.5" />
          {t("meetings.agents.copy")}
        </Button>
      </div>
    </SettingContainer>
  );
};

/** How to connect an AI agent to the meetings: see mcp.rs. */
export const MeetingAgents: React.FC = () => {
  const { t } = useTranslation();
  const [program, setProgram] = useState<string | null>(null);

  useEffect(() => {
    void commands.getMcpProgram().then((result) => {
      if (result.status === "ok") setProgram(result.data);
    });
  }, []);

  if (!program) return null;
  const quoted = `'${program.replace(/'/g, `'\\''`)}'`;
  return (
    <SettingsGroup
      title={t("meetings.agents.title")}
      description={t("meetings.agents.about")}
    >
      <Snippet
        title={t("meetings.agents.claudeCode")}
        about={t("meetings.agents.claudeCodeDescription")}
        text={`claude mcp add --scope user voxbar -- ${quoted} --mcp`}
      />
      <Snippet
        title={t("meetings.agents.other")}
        about={t("meetings.agents.otherDescription")}
        text={JSON.stringify(
          { mcpServers: { voxbar: { command: program, args: ["--mcp"] } } },
          null,
          2,
        )}
      />
    </SettingsGroup>
  );
};
