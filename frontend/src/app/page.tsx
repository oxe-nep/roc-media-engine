"use client";

import { useEffect, useState } from "react";
import StreamGrid from "@/components/StreamGrid";
import TcGrid from "@/components/TcGrid";
import DecodeGrid from "@/components/DecodeGrid";
import CommentatorGrid from "@/components/CommentatorGrid";
import SystemStatus from "@/components/SystemStatus";
import LibraryModal from "@/components/LibraryModal";
import SettingsModal from "@/components/SettingsModal";
import { DashboardProvider } from "@/hooks/useDashboard";
import St2110Home from "@/components/st2110/St2110Home";
import { fetchSt2110 } from "@/lib/api";

/** ST 2110 nodes get their own UI (`?classic` keeps the old dashboard). */
export default function Home() {
  const [mode, setMode] = useState<"unknown" | "st2110" | "classic">("unknown");
  useEffect(() => {
    if (new URLSearchParams(window.location.search).has("classic")) {
      setMode("classic");
      return;
    }
    fetchSt2110()
      .then((s) => setMode(s ? "st2110" : "classic"))
      .catch(() => setMode("classic"));
  }, []);
  if (mode === "unknown") return null;
  if (mode === "st2110") {
    return (
      <DashboardProvider>
        <St2110Home />
      </DashboardProvider>
    );
  }
  return <ClassicHome />;
}

function ClassicHome() {
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [libraryOpen, setLibraryOpen] = useState(false);
  const [anyRecording, setAnyRecording] = useState(false);

  useEffect(() => {
    const openLibrary = () => setLibraryOpen(true);
    const onRecState = (e: Event) => {
      const detail = (e as CustomEvent<{ anyRecording?: boolean }>).detail;
      setAnyRecording(!!detail?.anyRecording);
    };
    window.addEventListener("roc-open-library", openLibrary);
    window.addEventListener("roc-recording-state", onRecState);
    return () => {
      window.removeEventListener("roc-open-library", openLibrary);
      window.removeEventListener("roc-recording-state", onRecState);
    };
  }, []);

  return (
    <DashboardProvider>
      <header className="compact-header">
        <div className="header-brand">
          <img src="/nep-logo.svg" alt="NEP" className="nep-logo" />
        </div>
        <div className="header-actions">
          <SystemStatus />
          <button
            type="button"
            className="header-icon-btn"
            onClick={() => setLibraryOpen(true)}
            title="Media Library"
            aria-label="Media Library"
          >
            <i className="fa-solid fa-folder-open" aria-hidden />
          </button>
          <button
            type="button"
            className="header-icon-btn"
            onClick={() => setSettingsOpen(true)}
            title="Settings"
            aria-label="Settings"
          >
            <i className="fa-solid fa-gear" aria-hidden />
          </button>
        </div>
      </header>
      <StreamGrid />
      <DecodeGrid />
      <TcGrid />
      <CommentatorGrid />
      <SettingsModal
        open={settingsOpen}
        onClose={() => setSettingsOpen(false)}
        anyRecording={anyRecording}
      />
      <LibraryModal
        open={libraryOpen}
        onClose={() => {
          setLibraryOpen(false);
          window.dispatchEvent(new Event("roc-library-changed"));
        }}
      />
    </DashboardProvider>
  );
}
