import { useRef, useState } from "react";
import { Activity, ArrowLeft, CalendarClock, Download, FolderOpen, Globe, Rss, Search, Settings2, Share2, ShieldCheck, X } from "lucide-react";
import type { DownloadSettings } from "./App";
import "./Settings.css";

const sections = [
  ["general", "General", Settings2, "Appearance, theme, dark, light, accent color, interface size, zoom, startup, tray, updates, clipboard"],
  ["downloads", "Downloads", Download, "Default folder, files, delete, remove, ZIP extraction, Windows security, connections, speed limit, network, proxy"],
  ["performance", "Performance", Activity, "Calibration, speed test, tuning, hardware diagnostics, storage, memory, CPU"],
  ["queues", "Queues", CalendarClock, "Schedule, pause, times, weekly, start, stop"],
  ["automation", "Automation", Rss, "RSS, Atom, feed subscriptions, watched folders, review links"],
  ["categories", "File categories", FolderOpen, "Folders, file types, extensions, organize, sorting, rules"],
  ["torrents", "Torrents", Share2, "Sharing, seeding, peers, ratio, upload, encryption, proxy, interfaces, DHT"],
  ["browser", "Browser", Globe, "Extension, companion, Chrome, Edge, Brave, Firefox, permissions, cookies, browser session, capture, repair"],
  ["privacy", "Privacy", ShieldCheck, "Analytics, data sharing, reports, local history, crash logs, tracking, reliability"],
] as const;
export type SettingsSection = (typeof sections)[number][0];

const fields: Partial<Record<SettingsSection, (keyof DownloadSettings)[]>> = {
  general: ["autoUpdate", "launchOnStart", "minimizeToTray", "clipboardMonitoring"],
  downloads: ["defaultDownloadDir", "deleteFilesOnRemove", "autoExtractZip", "windowsAttachmentCheck", "speedLimitBps",
    "maxConcurrentDownloads", "connectionsPerDownload", "minSegmentSizeMb", "networkProxy", "maxRequestsPerOrigin"],
  categories: ["categories", "sortIntoCategoryFolders"],
  performance: ["performanceAuto"],
  torrents: ["torrent"],
};

export function changedSections(edits: Partial<DownloadSettings>) {
  return sections.filter(([id]) => fields[id]?.some(key => key in edits));
}

// Section names open at the top. Specific searches can take the user straight to a lower group.
function showMatch(id: SettingsSection, term: string) {
  const targets: Partial<Record<SettingsSection, [string, string][]>> = {
    general: [["startup tray updates clipboard", "#background-settings-title"]],
    browser: [["permissions cookies browser session capture", "#companion-permissions"], ["repair", "#companion-repair-title"]],
    downloads: [["network proxy", "#network-settings-title"], ["connections", "#connection-settings-title"], ["speed limit", "#limit-settings-title"]],
    categories: [["organize", "#existing-files-title"]],
    torrents: [["interfaces proxy", ".torrent-settings .settings-more"]],
    privacy: [["local history crash logs", ".privacy-card:last-of-type"], ["reliability reports", ".delivery-status"]],
    automation: [["watched folders", "#automation-folder-title"], ["review links", "#automation-review-title"]],
    performance: [["tuning", "#performance-auto-title"]],
  };
  const target = targets[id]?.find(([words]) => words.includes(term));
  if (!target) return;
  const group = document.querySelector(target[1]);
  if (group instanceof HTMLDetailsElement) group.open = true;
  group?.closest(".card")?.scrollIntoView({ block: "nearest" });
}

export function SettingsNav({ current, onSelect, onBack, edits }: {
  current: SettingsSection;
  onSelect: (id: SettingsSection) => void;
  onBack: () => void;
  edits: Partial<DownloadSettings>;
}) {
  const [query, setQuery] = useState("");
  const finder = useRef<HTMLInputElement>(null);
  const term = query.trim().toLowerCase();
  const matches = sections.filter(([, label,, words]) => (label + ", " + words).toLowerCase().includes(term));
  const dirtySections = changedSections(edits);
  const select = (id: SettingsSection) => {
    setQuery("");
    onSelect(id);
    requestAnimationFrame(() => {
      document.getElementById("settings-tab-" + id)?.focus();
      if (term) showMatch(id, term);
    });
  };

  return <>
    <button className="back-chip" type="button" aria-label="Back to downloads" onClick={onBack}>
      <ArrowLeft size={16}/> Downloads
    </button>
    <span className="rail-divider" aria-hidden="true" />
    <div className="view-tabs settings-index" role="tablist" aria-label="Settings sections"
      onKeyDown={event => {
        const at = sections.findIndex(([id]) => id === current);
        const next = { ArrowRight: at + 1, ArrowLeft: at - 1, Home: 0, End: sections.length - 1 }[event.key];
        if (next === undefined) return;
        event.preventDefault();
        select(sections[(next + sections.length) % sections.length][0]);
      }}>
      {sections.map(([id, label, Icon]) => {
        const dirty = dirtySections.some(([key]) => key === id);
        return <button key={id} type="button" role="tab" className="rail-tab" id={"settings-tab-" + id}
          aria-label={label} aria-selected={current === id} aria-controls="settings-panel" aria-description={dirty ? "Unsaved changes" : undefined}
          tabIndex={current === id ? 0 : -1} onClick={() => select(id)}>
          <Icon size={16} aria-hidden="true"/>{label}
          {dirty && <i aria-hidden="true" title="Unsaved changes" />}
        </button>;
      })}
    </div>
    <div className="settings-finder" onBlur={event => {
      if (!event.currentTarget.contains(event.relatedTarget)) setQuery("");
    }} onKeyDown={event => {
      if (event.key === "Escape") {
        event.stopPropagation();
        setQuery("");
        document.getElementById("settings-tab-" + current)?.focus();
      }
    }}>
      <label title="Find a setting">
        <Search size={17} aria-hidden="true"/>
        <input ref={finder} placeholder="Find a setting" aria-label="Find a setting" value={query} autoComplete="off"
          onChange={event => setQuery(event.target.value)}
          onKeyDown={event => {
            if (event.key === "Enter" && matches.length && term) select(matches[0][0]);
            if (event.key === "ArrowDown" && term) {
              event.preventDefault();
              event.currentTarget.closest(".settings-finder")?.querySelector<HTMLButtonElement>(".settings-results button")?.focus();
            }
          }}/>
      </label>
      {query && <button className="clear-search" type="button" aria-label="Clear search" onClick={() => {
        setQuery("");
        finder.current?.focus();
      }}><X size={15}/></button>}
      {term && <div className="settings-results">
        {!matches.length && <p role="status">No results. Try “speed” or “folder”.</p>}
        {matches.map(([id, label, Icon, words]) =>
          <button type="button" key={id} onClick={() => select(id)} onKeyDown={event => {
            if (event.key === "ArrowDown" || event.key === "ArrowUp") {
              event.preventDefault();
              const sibling = event.key === "ArrowDown" ? event.currentTarget.nextElementSibling : event.currentTarget.previousElementSibling;
              (sibling instanceof HTMLElement ? sibling : finder.current)?.focus();
            }
          }}>
            <Icon size={16} aria-hidden="true"/>{label}
            <small>{words.split(", ").find(word => word.toLowerCase().includes(term))}</small>
          </button>)}
      </div>}
    </div>
  </>;
}
