"use client";

import { useEffect, useState } from "react";
import SystemStatus from "@/components/SystemStatus";
import LibraryModal from "@/components/LibraryModal";
import StatsView from "./StatsView";
import { St2110Provider, useSt2110 } from "./useSt2110";
import InputsView from "./InputsView";
import OutputsView from "./OutputsView";
import MediaView from "./MediaView";
import SettingsView from "./SettingsView";

type Tab = "inputs" | "outputs" | "media" | "settings" | "system";
const TABS: { id: Tab; label: string; icon: string }[] = [
  { id: "inputs", label: "Channels", icon: "fa-table-cells" },
  { id: "outputs", label: "Outputs", icon: "fa-tower-broadcast" },
  { id: "media", label: "Playout media", icon: "fa-film" },
  { id: "settings", label: "Settings", icon: "fa-sliders" },
  { id: "system", label: "System", icon: "fa-gauge" },
];

function tabFromHash(): Tab {
  if (typeof window === "undefined") return "inputs";
  const h = window.location.hash.replace("#", "");
  return (TABS.find((t) => t.id === h)?.id ?? "inputs") as Tab;
}

/** The ST 2110 node's UI: inputs, outputs, media, system. */
export default function St2110Home() {
  return (
    <St2110Provider>
      <Shell />
    </St2110Provider>
  );
}

function Shell() {
  const [tab, setTab] = useState<Tab>("inputs");
  const { error } = useSt2110();
  const [library, setLibrary] = useState(false);

  useEffect(() => {
    const open = () => setLibrary(true);
    window.addEventListener("roc-open-library", open);
    return () => window.removeEventListener("roc-open-library", open);
  }, []);

  useEffect(() => {
    setTab(tabFromHash());
    const onHash = () => setTab(tabFromHash());
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  const go = (t: Tab) => {
    window.history.replaceState(null, "", `#${t}`);
    setTab(t);
  };

  return (
    <>
      <header className="compact-header s2-header">
        <div className="header-brand">
          {/* eslint-disable-next-line @next/next/no-img-element */}
          <img src="/nep-logo.svg" alt="NEP" className="nep-logo" />
          <nav className="s2-tabs" aria-label="Sections">
            {TABS.map((t) => (
              <button key={t.id} type="button" className={`s2-tab${tab === t.id ? " active" : ""}`} onClick={() => go(t.id)}>
                <i className={`fa-solid ${t.icon}`} aria-hidden /> {t.label}
              </button>
            ))}
          </nav>
        </div>
        <div className="header-actions">
          <a className="s2-btn" href="/meters" target="_blank" rel="noopener">
            <i className="fa-solid fa-sliders" aria-hidden /> Audio monitor
          </a>
          <a className="s2-btn" href="/scopes" target="_blank" rel="noopener">
            <i className="fa-solid fa-wave-square" aria-hidden /> Scopes
          </a>
          <button type="button" className="s2-btn" onClick={() => setLibrary(true)}>
            <i className="fa-solid fa-folder-open" aria-hidden /> Recordings
          </button>
          <SystemStatus />
        </div>
      </header>
      {error ? <div className="s2-err s2-banner">Engine: {error}</div> : null}
      {tab === "inputs" ? <InputsView /> : null}
      {tab === "outputs" ? <OutputsView /> : null}
      {tab === "media" ? <MediaView /> : null}
      {tab === "settings" ? <SettingsView /> : null}
      {tab === "system" ? (
        <StatsView />
      ) : null}
      <LibraryModal
        open={library}
        onClose={() => {
          setLibrary(false);
          window.dispatchEvent(new Event("roc-library-changed"));
        }}
      />
    </>
  );
}
