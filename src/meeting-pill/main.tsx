import React from "react";
import ReactDOM from "react-dom/client";
import { listen } from "@tauri-apps/api/event";
import { ErrorBoundary } from "../components/ErrorBoundary";
import type { Theme } from "@/bindings";
import i18n from "@/i18n";
import {
  applyTheme,
  getStoredTheme,
  syncThemeFromSettings,
} from "@/lib/utils/theme";
import {
  overlayCacheStorage,
  readCachedLanguage,
} from "../overlay/overlayBootstrap";
import { MeetingPill } from "./MeetingPill";
import "../App.css";

// Its own webview, so theme and language are set here too, as the dictation
// overlay does.
applyTheme(getStoredTheme());
syncThemeFromSettings();
void listen<Theme>("theme-changed", (event) => applyTheme(event.payload));

const followLanguage = () => {
  const language = readCachedLanguage(overlayCacheStorage());
  if (language) void i18n.changeLanguage(language);
};
followLanguage();
void listen("meeting-pill-shown", followLanguage);

const Nothing: React.FC = () => null;

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <ErrorBoundary context="meeting pill" fallback={Nothing}>
      <MeetingPill />
    </ErrorBoundary>
  </React.StrictMode>,
);
