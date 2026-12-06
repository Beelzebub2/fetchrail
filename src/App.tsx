import { ChangeEvent, CSSProperties, FormEvent, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open } from "@tauri-apps/plugin-dialog";
import { Modal } from "./Modal";
import {
  Activity,
  ArrowLeft,
  ArrowRight,
  CalendarClock,
  ClipboardPaste,
  Check,
  ChevronDown,
  ChevronRight,
  CircleX,
  Download,
  Ellipsis,
  FolderOpen,
  Globe,
  Info,
  Link,
  ListChecks,
  Minus,
  Monitor,
  Moon,
  PanelBottom,
  Pause,
  Pipette,
  Play,
  Plus,
  Power,
  Puzzle,
  RotateCw,
  Rss,
  Search,
  Settings,
  Settings2,
  Share2,
  Sun,
  Trash2,
  X,
} from "lucide-react";
import "./App.css";
import { PRESETS, accentColors, accentField, accentHex, accentSpot, distance, spotOf, type AccentSpot } from "./accent";
import { INTERFACE_SCALES, useInterfaceScale } from "./interfaceScale";
import { PageHead } from "./PageHead";
import { PerformanceInvitation, PerformancePage, type PerformanceView } from "./Performance";
import { AutomationPage, type AutomationPending } from "./Automation";
import { DownloadHealth } from "./DownloadHealth";
import { AnalyticsPrompt, PrivacySettings } from "./Privacy";
import type { AnalyticsConsent } from "./Privacy";
import { usePlatformCapabilities } from "./platform";
import { TorrentImportDialog, TorrentInspector, TorrentRow, TorrentSettingsFields } from "./Torrents";
import type { TorrentImport, TorrentSummary, TorrentSettings } from "./Torrents";
import { useVirtualizer } from "@tanstack/react-virtual";

type DownloadStatus =
  | "queued"
  | "scheduled"
  | "connecting"
  | "downloading"
  | "metadata" | "checking" | "stalled" | "seeding"
  | "paused"
  | "merging"
  | "completed"
  | "failed"
  | "cancelled";

type SegmentProgress = {
  start: number;
  length: number | null;
  downloadedBytes: number;
  speedBps: number;
  active: boolean;
  waiting?: boolean;
};

export type DownloadRecord = {
  handoffId?: string;
  handoffCommitted?: boolean;
  handoffDisposition?: string;
  finalizingPhase?: string | null;
  securityScanMs?: number | null;
  tcpConnections?: number;
  tcpConnectionsLowerBound?: boolean;
  http1Requests?: number;
  http2Streams?: number;
  autoRetry?: boolean;
  nextRetryAt?: string | null;
  failureCategory?: string;
  expectedSha256?: string | null;
  mirrorCount?: number;
  mirrorStatus?: Array<{ source: number; ready: boolean; reason?: string; attempts: number; failures: number }>;
  torrent?: TorrentSummary;
  speedLimitBps: number;
  id: string;
  url: string;
  fileName: string;
  destination: string;
  status: DownloadStatus;
  totalBytes: number | null;
  downloadedBytes: number;
  speedBps: number;
  etaSeconds: number | null;
  mergedBytes: number;
  connections: number;
  requestedConnections: number | null;
  receivingConnections?: number;
  connectingConnections?: number;
  plannedRanges?: number;
  error: string | null;
  createdAt: string;
  finishedAt: string | null;
  queue: string;
  queuePriority?: number;
  archiveExtraction?: { state: "extracting" | "complete" | "failed"; directory?: string; files?: number; bytes?: number; message?: string };
  scheduledFor: string | null;
  segments: SegmentProgress[];
  resumeSupported: boolean | null;
  completionOptions: CompletionOptions;
};

export type CompletionOptions = {
  showCompleteDialog: boolean;
  hangUp: boolean;
  exitApp: boolean;
  turnOffComputer: boolean;
  forceShutdown: boolean;
  connectionId?: string | null;
};

type Theme = "dark" | "light";
// A #rrggbb color, or a preset name an older version saved.
type Accent = string;
type Appearance = { theme: Theme; accent: Accent };

type Category = {
  name: string;
  extensions: string[];
  folder: string;
};

type UpdateStatus =
  | { state: "unmanaged"; owner?: string; message?: string }
  | { state: "idle" | "checking" | "current" }
  | { state: "downloading"; version: string; percent: number }
  | { state: "ready"; version: string }
  | { state: "failed"; message: string };

type SetupInfo = {
  mode: "install" | "uninstall";
  version: string;
  dir: string;
  installed: boolean;
  desktopShortcut: boolean;
  // What is saved from an earlier installation, or what a new one starts with.
  theme: Theme;
  accent: Accent;
  downloadDir: string;
  sortsIntoFolders: boolean;
  launchOnStart: boolean;
};

export type DownloadSettings = Appearance & {
  runtimeWarning?: string;
  analyticsConsent: AnalyticsConsent;
  qualityConsent?: AnalyticsConsent & { decidedAt?: string; appVersion?: string };
  localCrashHistory?: boolean;
  torrent: TorrentSettings;
  speedLimitBps: number;
  maxRequestsPerOrigin: number;
  networkProxy: { mode: "none" | "http" | "socks5"; host: string; port: number };
  autoUpdate: boolean;
  categories: Category[];
  sortIntoCategoryFolders: boolean;
  // What "Remove from list" does with a download's file; null asks each time.
  deleteFilesOnRemove: boolean | null;
  defaultDownloadDir: string;
  maxConcurrentDownloads: number;
  connectionsPerDownload: number;
  performanceAuto: boolean;
  minSegmentSizeMb: number;
  windowsAttachmentCheck: boolean;
  launchOnStart: boolean;
  clipboardMonitoring: boolean;
  autoExtractZip: boolean;
  autoExtractSince?: string | null;
  minimizeToTray: boolean;
};

type WeeklyWindow = { daysMask: number; startMinute: number; endMinute: number };

type QueueRecord = {
  name: string;
  paused: boolean;
  startsAt: string | null;
  stopsAt: string | null;
  weeklyWindows: WeeklyWindow[];
};

type OrganizeReport = {
  moved: number;
  renamed: number;
  skipped: number;
  foldersRemoved: number;
  failed: number;
  errors: string[];
};

type StartMode = "now" | "paused" | "schedule";

type EngineOverview = {
  uploadSpeedBps: number;
  seeding: number;
  active: number;
  queued: number;
  completed: number;
  failed: number;
  currentSpeedBps: number;
};

type PartState = "done" | "receiving" | "connecting" | "paused" | "stopped" | "waiting";

type Part = {
  start: number;
  length: number | null;
  downloaded: number;
  fraction: number;
  speed: number;
  state: PartState;
};

const activeStatuses = new Set<DownloadStatus>([
  "queued",
  "scheduled",
  "connecting",
  "downloading",
  "merging",
  "metadata", "checking", "stalled", "seeding",
]);

const runningStatuses = new Set<DownloadStatus>(["connecting", "downloading", "merging"]);

const filterTitles: Record<string, string> = {
  torrents: "Torrents", seeding: "Seeding", paused: "Paused",
  all: "All downloads",
  active: "Active",
  completed: "Completed",
  failed: "Failed",
};

// The list's sections when it is grouped by status, in the order they are shown.
const statusSections: [string, DownloadStatus[]][] = [
  ["Downloading", ["connecting", "downloading", "merging", "metadata", "checking", "stalled"]],
  ["Waiting", ["queued", "scheduled"]],
  ["Paused", ["paused"]],
  ["Failed", ["failed"]],
  ["Seeding", ["seeding"]],
  ["Completed", ["completed"]],
  ["Cancelled", ["cancelled"]],
];

// A section heading or a download: one flat list, so a long one stays virtualized.
type ListEntry =
  | { kind: "section"; id: string; title: string; count: number; note: string; tone: "live" | "failed" | "idle"; queue?: QueueRecord }
  | { kind: "row"; item: DownloadRecord };

const settingsSections = [
  ["general", "General", Settings2],
  ["downloads", "Downloads", Download],
  ["performance", "Performance", Activity],
  ["queues", "Queues", CalendarClock],
  ["automation", "Automation", Rss],
  ["categories", "File categories", FolderOpen],
  ["torrents", "Torrents", Share2],
  ["browser", "Browser", Globe],
  ["privacy", "Privacy", Monitor],
] as const;
type SettingsSection = (typeof settingsSections)[number][0];

const connectionChoices = [0, 1, 2, 4, 8, 16, 32];

const isTauri = () => "__TAURI_INTERNALS__" in window;

// Colors the whole app with an accent without saving it.
function paintAccent(spot: AccentSpot, theme: Theme) {
  for (const [name, value] of Object.entries(accentColors(spot, theme))) document.documentElement.style.setProperty(name, value);
}

export function applyLook(look: Appearance) {
  document.documentElement.dataset.theme = look.theme;
  paintAccent(accentSpot(look.accent), look.theme);
  for (const key of ["theme", "accent"] as const) localStorage.setItem(key, look[key]);
}

// The saved look is applied before the first paint; the engine's settings confirm it a moment later.
applyLook({ theme: localStorage.getItem("theme") === "light" ? "light" : "dark", accent: localStorage.getItem("accent") ?? "ember" });

// These two mirror the engine's folder_for: a file's ending picks its category, a category its folder.
function categoryFor(fileName: string, settings: DownloadSettings) {
  const dot = fileName.lastIndexOf(".");
  const ending = dot > 0 ? fileName.slice(dot + 1).toLowerCase() : "";
  return (ending && settings.categories.find((category) => category.extensions.includes(ending))) || null;
}

function folderOf(category: Category | null, settings: DownloadSettings) {
  const base = settings.defaultDownloadDir;
  if (!category?.folder) return base;
  if (/^([a-z]:[\\/]|[\\/])/i.test(category.folder)) return category.folder;
  return base.replace(/[\\/]+$/, "") + (base.includes("/") ? "/" : "\\") + category.folder;
}

const differ = (a: unknown, b: unknown) => JSON.stringify(a ?? null) !== JSON.stringify(b ?? null);

// How many settings the draft changes. The look applies at once, so it never counts.
function unsavedCount(draft: DownloadSettings, saved: DownloadSettings) {
  const keys = (Object.keys(draft) as (keyof DownloadSettings)[]).filter((key) => !["theme", "accent", "torrent"].includes(key));
  const torrentKeys = Object.keys(draft.torrent) as (keyof TorrentSettings)[];
  return (
    keys.filter((key) => differ(draft[key], saved[key])).length +
    torrentKeys.filter((key) => differ(draft.torrent[key], saved.torrent[key])).length
  );
}

// The rail's one underline: it glides to whichever tab is current, in either set of tabs.
// `layout` names everything that can move a tab, so the bar is only measured when one may have moved.
function useTabGlide(layout: string) {
  const strip = useRef<HTMLDivElement>(null);
  const bar = useRef<HTMLSpanElement>(null);
  useLayoutEffect(() => {
    const place = () => {
      if (!strip.current || !bar.current) return;
      const tab = strip.current.querySelector<HTMLElement>(".rail-tab:is(.active,[aria-selected=true])");
      if (!tab) {
        bar.current.style.opacity = "0";
        return;
      }
      // Offsets ignore transforms, so a tab that is still rising into place is measured where it will rest.
      let x = 0;
      let y = 0;
      for (let at: HTMLElement | null = tab; at && at !== strip.current; at = at.offsetParent as HTMLElement | null) {
        x += at.offsetLeft;
        y += at.offsetTop;
      }
      bar.current.style.opacity = "1";
      bar.current.style.transform = `translate(${x + 12}px,${y + tab.offsetHeight - 2}px) scaleX(${(tab.offsetWidth - 24) / 100})`;
    };
    place();
    let live = true;
    window.addEventListener("resize", place);
    void document.fonts.ready.then(() => live && place());
    return () => {
      live = false;
      window.removeEventListener("resize", place);
    };
  }, [layout]);
  return { strip, bar };
}

// True for a moment after `view` changes, so a list plays its entrance once rather than on every scroll.
function useEntering(view: string) {
  const [settled, setSettled] = useState<string | null>(null);
  useEffect(() => {
    const timer = setTimeout(() => setSettled(view), 900);
    return () => clearTimeout(timer);
  }, [view]);
  return settled !== view;
}

function updateNote(update: UpdateStatus) {
  switch (update.state) {
    case "unmanaged":
      return update.message ?? "This copy was not installed with Fetchrail Setup, so it does not update itself.";
    case "checking":
      return "Checking for a new version…";
    case "downloading":
      return `Downloading ${update.version}… ${update.percent}%`;
    case "ready":
      return `${update.version} is in place and starts with the next launch.`;
    case "current":
      return "You have the latest version.";
    case "failed":
      return "Could not check for updates: " + update.message;
    default:
      return "Not checked yet.";
  }
}

function nameFromUrl(url: string) {
  try {
    return decodeURIComponent(new URL(url).pathname.split("/").filter(Boolean).pop() ?? "");
  } catch {
    return "";
  }
}

const directDownloadSchemes = new Set(["http:", "https:", "ftp:", "ftps:", "ftpes:", "sftp:"]);

function directDownloadScheme(source: string): string | null {
  try {
    const url = new URL(source);
    return url.hostname && directDownloadSchemes.has(url.protocol)
      && (url.protocol !== "sftp:" || url.username) ? url.protocol : null;
  } catch {
    return null;
  }
}

function missingSftpUsername(source: string): boolean {
  try {
    const url = new URL(source);
    return url.protocol === "sftp:" && !!url.hostname && !url.username;
  } catch {
    return false;
  }
}

function isBrowserDownloadUrl(source: string) {
  return ["http:", "https:"].includes(directDownloadScheme(source) ?? "");
}

// Sizes and byte ranges pass `fine` so neighbouring gigabyte values stay distinguishable.
export function formatBytes(value: number | null, fine = false) {
  if (value == null) return "Unknown";
  if (value < 1024) return String(value) + " B";
  const units = ["KiB", "MiB", "GiB", "TiB"];
  let amount = value;
  let index = -1;
  do {
    amount /= 1024;
    index += 1;
  } while (amount >= 1024 && index < units.length - 1);
  const numeric = fine && index >= 2 ? amount.toFixed(2) : amount >= 100 ? amount.toFixed(0) : amount.toFixed(1);
  return numeric + " " + units[index];
}

export function formatSpeed(value: number) {
  if (!Number.isFinite(value) || value<=0) return "—";
  const unit=Math.min(3,Math.floor(Math.log10(Math.max(1,value))/3));
  return `${(value/1000**unit).toFixed(unit===0?0:1)} ${["B/s","kB/s","MB/s","GB/s"][unit]}`;
}

export function formatEta(value: number | null) {
  if (value == null || !Number.isFinite(value)) return "—";
  if (value <= 0) return "Done";
  const hours = Math.floor(value / 3600);
  const minutes = Math.floor((value % 3600) / 60);
  const seconds = Math.floor(value % 60);
  if (hours) return String(hours) + "h " + String(minutes) + "m";
  if (minutes) return String(minutes) + "m " + String(seconds) + "s";
  return String(seconds) + "s";
}

function formatDateTime(value: string) {
  const date = new Date(value);
  return Number.isNaN(date.getTime())
    ? "Invalid date"
    : date.toLocaleString([], { dateStyle: "short", timeStyle: "short" });
}

function queueWaitNote(queue: QueueRecord | undefined) {
  if (!queue) return "";
  if (queue.paused) return `${queue.name} is paused`;
  if (queue.startsAt && new Date(queue.startsAt).getTime() > Date.now()) return `${queue.name} starts ${formatDateTime(queue.startsAt)}`;
  if (queue.stopsAt && new Date(queue.stopsAt).getTime() <= Date.now()) return `${queue.name} schedule has ended`;
  if (queue.weeklyWindows?.length && !weeklyActiveNow(queue.weeklyWindows, new Date())) return `${queue.name} waits for its weekly hours`;
  return "";
}

function weeklyActiveNow(windows: WeeklyWindow[], date: Date) {
  const weekday = (date.getDay() + 6) % 7;
  const minute = date.getHours() * 60 + date.getMinutes();
  return windows.some(window => window.startMinute < window.endMinute
    ? Boolean(window.daysMask & (1 << weekday)) && minute >= window.startMinute && minute < window.endMinute
    : Boolean(window.daysMask & (1 << weekday)) && minute >= window.startMinute
      || Boolean(window.daysMask & (1 << ((weekday + 6) % 7))) && minute < window.endMinute);
}

function hostOf(url: string) {
  try {
    const parsed = new URL(url);
    return ["ftp:", "ftps:", "ftpes:", "sftp:"].includes(parsed.protocol)
      ? `${parsed.protocol.slice(0, -1).toUpperCase()} · ${parsed.host}`
      : parsed.host;
  } catch {
    return url;
  }
}

function toDateTimeLocalValue(value: string) {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return "";
  const offset = date.getTimezoneOffset() * 60_000;
  return new Date(date.getTime() - offset).toISOString().slice(0, 16);
}

function defaultScheduleValue() {
  return toDateTimeLocalValue(new Date(Date.now() + 30 * 60_000).toISOString());
}

export function progressOf(item: DownloadRecord) {
  if (item.status === "completed") return 100;
  if (item.status === "merging") {
    const total = item.totalBytes ?? item.downloadedBytes;
    return total > 0 ? Math.min(100, ((item.mergedBytes ?? 0) / total) * 100) : 100;
  }
  if (!item.totalBytes || item.totalBytes <= 0) return 0;
  return Math.min(100, (item.downloadedBytes / item.totalBytes) * 100);
}

export function statusLabel(status: DownloadStatus) {
  const labels: Record<DownloadStatus, string> = {
    queued: "Queued",
    scheduled: "Scheduled",
    connecting: "Connecting",
    downloading: "Downloading",
    metadata: "Fetching metadata", checking: "Verifying files", stalled: "Waiting for data", seeding: "Sharing",
    paused: "Paused",
    merging: "Joining parts",
    completed: "Completed",
    failed: "Failed",
    cancelled: "Cancelled",
  };
  return labels[status];
}

// Byte sections may group several ranges; request counts are reported separately.
export function partsOf(item: DownloadRecord): Part[] {
  const segments = item.segments.length
    ? item.segments
    : [{ start: 0, length: item.totalBytes, downloadedBytes: item.downloadedBytes, speedBps: item.speedBps, active: false, waiting: false }];
  return segments.map((segment) => {
    const complete = segment.length != null && segment.downloadedBytes >= segment.length;
    const state: PartState =
      complete || item.status === "merging" || item.status === "completed"
        ? "done"
        : item.status === "downloading"
          ? segment.active
            ? "receiving"
            : segment.waiting ? "waiting" : "connecting"
          : item.status === "paused"
            ? "paused"
            : item.status === "failed" || item.status === "cancelled"
              ? "stopped"
              : "waiting";
    return {
      start: segment.start,
      length: segment.length,
      downloaded: segment.downloadedBytes,
      fraction: state === "done" ? 1 : segment.length ? Math.min(1, segment.downloadedBytes / segment.length) : 0,
      speed: segment.speedBps,
      state,
    };
  });
}

export function connectionCounts(item:DownloadRecord) {
  const parts=partsOf(item);
  const valid=(value:number|undefined,fallback:number)=>typeof value==="number"&&Number.isInteger(value)&&value>=0&&value<=32 ? value : fallback;
  return {
    receiving:item.status==="downloading" ? valid(item.receivingConnections,parts.filter(p=>p.state==="receiving").length):0,
    connecting:item.status==="downloading" ? valid(item.connectingConnections,parts.filter(p=>p.state==="connecting").length):0,
  };
}

function partNote(part: Part) {
  const notes: Record<PartState, string> = {
    done: "Done",
    receiving: formatSpeed(part.speed),
    connecting: "Connecting",
    paused: "Paused",
    stopped: "Stopped",
    waiting: "Waiting",
  };
  return notes[part.state];
}

export function Logo({ size = 30 }: { size?: number }) {
  return (
    <svg className="logo" width={size} height={size} viewBox="0 0 48 48" aria-hidden="true">
      <rect width="48" height="48" rx="12" />
      <g transform="translate(24 24) scale(.78) translate(-24 -24)">
        <path d="M37 7 24 19" />
        <path className="cut" d="M11 7 28 22.7" />
        <path d="M11 7 28 22.7" />
        <path d="M11 18 24 30" />
        <path className="cut" d="M37 18 20 33.7" />
        <path d="M37 18 20 33.7" />
        <path className="cut" d="M11 29 24 41" />
        <path d="M11 29 24 41" />
        <path d="M37 29 24 41" />
      </g>
    </svg>
  );
}

export function Strands({ parts, className = "" }: { parts: Part[]; className?: string }) {
  return (
    <div className={"strands " + className}>
      {parts.map((part, index) => (
        <span key={index} style={{ flexGrow: part.length || 1 }}>
          <i
            className={"fill " + part.state + (part.length == null && part.state === "receiving" ? " unknown" : "")}
            style={{ width: part.fraction * 100 + "%" }}
          />
        </span>
      ))}
    </div>
  );
}

function App() {
  const [downloads, setDownloads] = useState<DownloadRecord[]>([]);
  const [settings, setSettings] = useState<DownloadSettings | null>(null);
  const [queues, setQueues] = useState<QueueRecord[]>([]);
  const overview = useMemo(() => downloads.reduce<EngineOverview>((totals, item) => {
    if (["connecting", "downloading", "merging", "metadata", "checking", "stalled"].includes(item.status)) totals.active++;
    if (["queued", "scheduled"].includes(item.status)) totals.queued++;
    if (item.status === "completed" || item.torrent?.selectedReady) totals.completed++;
    if (item.status === "failed") totals.failed++;
    if (item.status === "seeding") totals.seeding++;
    if (item.status === "downloading") totals.currentSpeedBps += item.speedBps;
    totals.uploadSpeedBps += item.torrent?.uploadSpeedBps ?? 0;
    return totals;
  }, { active: 0, queued: 0, completed: 0, failed: 0, currentSpeedBps: 0, uploadSpeedBps: 0, seeding: 0 }), [downloads]);
  const samples = useSpeedSamples(overview.currentSpeedBps);
  const interfaceScale = useInterfaceScale(isTauri());
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState("all");
  const [groupBy, setGroupBy] = useState<"status" | "queue">(() => (localStorage.getItem("groupBy") === "queue" ? "queue" : "status"));
  const [showAdd, setShowAdd] = useState(false);
  const [showSettings, setShowSettings] = useState(false);
  const [settingsSection, setSettingsSection] = useState<SettingsSection>("general");
  const [performanceView, setPerformanceView] = useState<PerformanceView>("calibration");
  // Unsaved settings are kept as changes on top of what is saved, so they outlive a visit to the downloads.
  const [edits, setEdits] = useState<Partial<DownloadSettings>>({});
  const [saveState, setSaveState] = useState<"idle" | "saving" | "done">("idle");
  const [organizing, setOrganizing] = useState<"sort" | "flatten" | null>(null);
  const saveTimer = useRef(0);
  const savingSettings = useRef<DownloadSettings | null>(null);
  const savedBar = useRef({ done: false, text: "" });
  const [url, setUrl] = useState("");
  const [downloadLimit, setDownloadLimit] = useState(0);
  const [expectedSha256, setExpectedSha256] = useState("");
  const [mirrorUrls, setMirrorUrls] = useState("");
  const [metalinkFileName, setMetalinkFileName] = useState("");
  const [metalinkSize, setMetalinkSize] = useState<number | null>(null);
  const [useBrowserSession, setUseBrowserSession] = useState(false);
  const [batchError, setBatchError] = useState<string | null>(null);
  const [directory, setDirectory] = useState("");
  const [selectedQueue, setSelectedQueue] = useState("Default");
  const [startMode, setStartMode] = useState<StartMode>("now");
  const [connections, setConnections] = useState(0);
  const [scheduledLocal, setScheduledLocal] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [recovery, setRecovery] = useState<{ error: string; files: { name: string; backupAvailable: boolean }[] } | null>(null);
  const [update, setUpdate] = useState<UpdateStatus>({ state: "idle" });
  const [version, setVersion] = useState("");
  const [torrentSources, setTorrentSources] = useState<string[]>([]);
  const [clipboardLinks, setClipboardLinks] = useState<string[]>([]);
  const [torrentImport, setTorrentImport] = useState<TorrentImport | null>(null);
  const [selectedTorrent, setSelectedTorrent] = useState<string | null>(null);
  const [removing, setRemoving] = useState<DownloadRecord | null>(null);
  const importing = useRef(false);
  useEffect(() => {
    if (!torrentSources.length || torrentImport || importing.current || !settings) return;
    importing.current = true;
    const source = torrentSources[0];
    void invoke<TorrentImport>("import_torrent", { request: { source } }).then(setTorrentImport).catch(e => setMessage(String(e))).finally(() => {
      setTorrentSources(current => current.slice(1)); importing.current = false;
    });
  }, [torrentSources, torrentImport, settings]);
  useEffect(() => {
    if (!isTauri()) return;
    const stop = getCurrentWindow().onDragDropEvent(event => {
      if (event.payload.type === "drop") { const paths = event.payload.paths; setTorrentSources(current => [...current, ...paths.filter(path => path.toLowerCase().endsWith(".torrent"))]); }
    });
    const handoff = listen<string[]>("fetchrail://torrent-sources", event => setTorrentSources(current => [...new Set([...current, ...event.payload])]));
    return () => { void stop.then(fn => fn()); void handoff.then(fn => fn()); };
  }, []);
  useEffect(() => {
    if (!isTauri()) return;
    const subscription = listen<string[]>("fetchrail://clipboard-links", (event) => {
      if (!event.payload?.length) return;
      setClipboardLinks(event.payload.slice(0, 10));
    });
    return () => { void subscription.then(unlisten => unlisten()); };
  }, []);
  useEffect(() => {
    if (settings?.clipboardMonitoring === false) setClipboardLinks([]);
  }, [settings?.clipboardMonitoring]);
  const torrentSelected = downloads.find(item => item.id === selectedTorrent && item.torrent);
  const listScroll = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (settings && isTauri()) {
      void invoke("frontend_ready").catch((error) => setMessage(String(error)));
    }
  }, [settings]);

  useEffect(() => {
    if (settings) applyLook(settings);
  }, [settings]);

  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let booting = true;
    const buffered: (() => void)[] = [];
    const accept = (action: () => void) => { if (!disposed) { if (booting) buffered.push(action); else action(); } };

    const unlisten = listen<DownloadRecord>("fetchrail://download-updated", (event) => accept(() => {
      setDownloads((current) => {
        const exists = current.some((item) => item.id === event.payload.id);
        const next = exists
          ? current.map((item) => (item.id === event.payload.id ? event.payload : item))
          : [event.payload, ...current];
        return next.sort(
          (a, b) =>
            new Date(b.createdAt).getTime() - new Date(a.createdAt).getTime(),
        );
      });
    }));

    const unlistenRemoved = listen<string>("fetchrail://download-removed", (event) =>
      accept(() => setDownloads((current) => current.filter((item) => item.id !== event.payload))),
    );
    const unlistenTorrents = listen<DownloadRecord[]>("fetchrail://torrent-updated", event => accept(() => {
      const changed = new Map(event.payload.map(item => [item.id, item]));
      setDownloads(current => {
        const known = new Set(current.map(item => item.id));
        return [...event.payload.filter(item => !known.has(item.id)), ...current.map(item => changed.get(item.id) ?? item)];
      });
    }));
    const unlistenQueues = listen<QueueRecord[]>("fetchrail://queues-updated", (event) => accept(() => {
      setQueues(event.payload);
      setSelectedQueue((current) =>
        event.payload.some((queue) => queue.name === current)
          ? current
          : event.payload[0]?.name ?? "Default",
      );
    }));
    const unlistenProgress = listen<DownloadRecord[]>("fetchrail://downloads-progress", event => accept(() => {
      const changed = new Map(event.payload.map(item => [item.id, item]));
      setDownloads(current => current.map(item => changed.get(item.id) ?? item));
    }));
    const unlistenSettings = listen<DownloadSettings>("fetchrail://settings-updated", (event) => accept(() => { setSettings(event.payload); if (event.payload.runtimeWarning) setMessage(event.payload.runtimeWarning); }));
    const unlistenUpdate = listen<UpdateStatus>("fetchrail://update-status", (event) => { if (!disposed) setUpdate(event.payload); });
    const unlistenCompletion = listen<{ id: string; message: string }>("fetchrail://completion-error", (event) => { if (!disposed) setMessage(event.payload.message); });
    void Promise.all([unlisten, unlistenRemoved, unlistenTorrents, unlistenQueues, unlistenProgress, unlistenSettings])
      .then(async () => {
        if (disposed) return;
        const [items, currentSettings, currentQueues] = await Promise.all([
          invoke<DownloadRecord[]>("list_downloads"), invoke<DownloadSettings>("get_settings"), invoke<QueueRecord[]>("list_queues"),
        ]);
        if (disposed) return;
        setDownloads(items); setSettings(currentSettings); setQueues(currentQueues);
        setSelectedQueue(current => currentQueues.some(queue => queue.name === current) ? current : currentQueues[0]?.name ?? "Default");
        booting = false;
        for (const action of buffered.splice(0)) action();
      }).catch(error => {
        if (disposed) return;
        booting = false; for (const action of buffered.splice(0)) action();
        setMessage(String(error)); void invoke<typeof recovery>("recovery_status").then(value => !disposed && setRecovery(value)).catch(e => !disposed && setMessage(String(e)));
      });
    void invoke<UpdateStatus>("update_status").then((status) => !disposed && setUpdate(status));
    void getVersion().then((current) => !disposed && setVersion(current));

    return () => {
      disposed = true;
      for (const pending of [unlisten, unlistenRemoved, unlistenTorrents, unlistenProgress, unlistenQueues, unlistenSettings, unlistenUpdate, unlistenCompletion]) void pending.then(stop => stop()).catch(() => {});
    };
  }, []);

  // A queue filter outlives its queue only until the queue list says it is gone.
  const activeFilter =
    filter in filterTitles || queues.some((queue) => "queue:" + queue.name === filter) ? filter : "all";

  const filtered = useMemo(() => {
    const term = query.trim().toLowerCase();
    return downloads.filter((item) => {
      if (activeFilter === "active" && !activeStatuses.has(item.status)) return false;
      if (activeFilter === "completed" && item.status !== "completed" && !item.torrent?.selectedReady) return false;
      if (activeFilter === "torrents" && !item.torrent) return false;
      if (activeFilter === "seeding" && item.status !== "seeding") return false;
      if (activeFilter === "paused" && item.status !== "paused") return false;
      if (activeFilter === "failed" && item.status !== "failed") return false;
      if (activeFilter.startsWith("queue:") && item.queue !== activeFilter.slice(6)) return false;
      if (!term) return true;
      return (
        item.fileName.toLowerCase().includes(term) ||
        item.url.toLowerCase().includes(term) ||
        item.destination.toLowerCase().includes(term) ||
        item.queue.toLowerCase().includes(term)
      );
    });
  }, [downloads, query, activeFilter]);

  const entries = useMemo<ListEntry[]>(() => {
    const groups =
      groupBy === "queue"
        ? [...new Set([...queues.map((queue) => queue.name), ...filtered.map((item) => item.queue)])].map((name) => {
            const queue = queues.find((entry) => entry.name === name);
            const items = filtered.filter((item) => item.queue === name);
            const live = items.some((item) => runningStatuses.has(item.status));
            return { id: "queue:" + name, title: name, queue, items, note: queueWaitNote(queue), tone: live ? "live" as const : "idle" as const };
          })
        : statusSections.map(([title, statuses]) => {
            const items = filtered.filter((item) => statuses.includes(item.status));
            const tone = title === "Downloading" ? "live" as const : title === "Failed" ? "failed" as const : "idle" as const;
            // The combined speed lives in the top rail alone; a section heading repeating it was noise.
            return { id: "status:" + title, title, queue: undefined, items, note: "", tone };
          });
    return groups
      .filter((group) => group.items.length)
      .flatMap((group): ListEntry[] => [
        { kind: "section", id: group.id, title: group.title, count: group.items.length, note: group.note, tone: group.tone, queue: group.queue },
        ...group.items.map((item): ListEntry => ({ kind: "row", item })),
      ]);
  }, [filtered, groupBy, queues]);
  const virtualRows = useVirtualizer({
    count: entries.length,
    getScrollElement: () => listScroll.current,
    estimateSize: (index) => (entries[index].kind === "section" ? 44 : 70),
    overscan: 6,
    getItemKey: (index) => {
      const entry = entries[index];
      return entry.kind === "section" ? entry.id : entry.item.id;
    },
  });

  const openConnections = useMemo(
    () =>
      downloads
        .filter((item) => item.status === "downloading")
        .reduce((count, item) => {const live=connectionCounts(item);return count+live.receiving+live.connecting;}, 0),
    [downloads],
  );

  async function importMetalinkFile(file: File | undefined) {
    if (!file) return;
    setBatchError(null);
    setMessage(null);
    try {
      if (file.size > 512 * 1024) throw new Error("Metalink exceeds the 512 KiB limit.");
      const xml = await file.text();
      const imported = await invoke<{ fileName: string; size: number | null; expectedSha256: string; urls: string[] }>("inspect_metalink", { xml });
      setUrl(imported.urls[0]);
      setMirrorUrls(imported.urls.slice(1).join("\n"));
      setExpectedSha256(imported.expectedSha256);
      setMetalinkFileName(imported.fileName);
      setMetalinkSize(imported.size);
      setUseBrowserSession(false);
      setShowAdd(true);
    } catch (error) {
      setBatchError(String(error));
      setMessage(String(error));
    }
  }

  async function addDownload(event: FormEvent) {
    event.preventDefault();
    if (!url.trim() || !isTauri()) return;
    let scheduledFor: string | null = null;
    if (startMode === "schedule") {
      const when = new Date(scheduledLocal);
      if (!scheduledLocal || Number.isNaN(when.getTime()) || when.getTime() <= Date.now()) {
        setMessage("Choose a future date and time for the scheduled download.");
        return;
      }
      scheduledFor = when.toISOString();
    }
    setBusy(true);
    setMessage(null);
    setBatchError(null);
    try {
      const allUrls = url.trim().split(/\s+/).filter(Boolean);
      const torrentUrls = allUrls.filter(source => source.startsWith("magnet:") || (isBrowserDownloadUrl(source) && /\.torrent(?:[?#]|$)/i.test(source)));
      const urls = allUrls.filter(source => !torrentUrls.includes(source));
      const extraMirrors = mirrorUrls.trim().split(/\s+/).filter(Boolean);
      if (extraMirrors.length && (urls.length !== 1 || torrentUrls.length || !expectedSha256.trim() || useBrowserSession)) {
        throw new Error("Mirror acceleration needs one direct HTTP(S) file link and a trusted SHA-256, without a browser session.");
      }
      if (extraMirrors.length > 7 || extraMirrors.some(source => !isBrowserDownloadUrl(source))) {
        throw new Error("Use at most seven additional HTTP(S) mirror URLs.");
      }
      if (urls.some(missingSftpUsername)) throw new Error("SFTP links require a username, for example sftp://user@files.example.com/archive.zip.");
      if (urls.some(source => !directDownloadScheme(source))) throw new Error("Enter valid HTTP, HTTPS, FTP, FTPS, FTPES, or SFTP file URLs.");
      if (useBrowserSession && urls.some(source => !isBrowserDownloadUrl(source))) {
        throw new Error("Browser sessions support HTTP and HTTPS links only. Turn off Use browser session for FTP, FTPS, FTPES, or SFTP files.");
      }
      if (expectedSha256.trim() && (urls.length !== 1 || torrentUrls.length)) throw new Error("Use an expected SHA-256 with one direct file link at a time.");
      setTorrentSources(current => [...current, ...torrentUrls]);
      if (!urls.length) { setUrl(""); setShowAdd(false); return; }
      const requests = urls.map((item) => ({
          url: item,
          directory: directory.trim() || null,
          fileName: metalinkFileName || null,
          expectedBytes: metalinkSize,
          metalinkSize,
          mirrorUrls: extraMirrors.length ? extraMirrors : null,
          queue: selectedQueue,
          scheduledFor,
          startPaused: startMode === "paused",
          connections: connections || null,
          speedLimitBps: downloadLimit * 1024,
          expectedSha256: expectedSha256.trim() || null,
        }));
      if (useBrowserSession) {
        await invoke("request_browser_downloads", { requests });
        setUrl("");
        setExpectedSha256("");
        setShowAdd(false);
        setMessage("Waiting for browser sign-in. Open the Fetchrail companion in your signed-in browser window and choose Use this window. Pending links expire after 15 minutes or when Fetchrail closes.");
        return;
      }
      const result = await invoke<{ accepted: DownloadRecord[]; errors: { index: number; message: string }[] }>("add_downloads", { requests });
      if (result.errors.length) {
        setUrl(result.errors.map((error) => urls[error.index]).join("\n"));
        const error = `${result.accepted.length} added. ${result.errors.length} rejected: ${result.errors[0].message}`;
        setBatchError(error);
        setMessage(error);
        return;
      }
      setUrl("");
      setExpectedSha256("");
      setMirrorUrls("");
      setMetalinkFileName("");
      setMetalinkSize(null);
      setStartMode("now");
      setScheduledLocal("");
      setShowAdd(false);
      if (startMode === "now" && result.accepted.length === 1) {
        await invoke("show_download_progress", { id: result.accepted[0].id }).catch((error) => setMessage(String(error)));
      }
    } catch (error) {
      setBatchError(String(error));
      setMessage(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function command(
    name: string,
    id: string,
    extra: Record<string, unknown> = {},
  ): Promise<boolean> {
    setMessage(null);
    try {
      await invoke(name, { id, ...extra });
      if (name === "remove_download") {
        setDownloads((items) => items.filter((item) => item.id !== id));
      }
      return true;
    } catch (error) {
      setMessage(String(error));
      return false;
    }
  }

  async function queueCommand(
    name: "create_queue" | "delete_queue" | "set_queue_paused" | "schedule_queue" | "schedule_queue_weekly",
    args: Record<string, unknown>,
  ) {
    setBusy(true);
    setMessage(null);
    try {
      const updated = await invoke<QueueRecord[]>(name, args);
      setQueues(updated);
      setSelectedQueue((current) =>
        updated.some((queue) => queue.name === current)
          ? current
          : updated[0]?.name ?? "Default",
      );
      return true;
    } catch (error) {
      setMessage(String(error));
      return false;
    } finally {
      setBusy(false);
    }
  }

  async function chooseDirectory() {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") setDirectory(selected);
  }

  async function saveSettings() {
    if (!draft || !unsaved || organizing || savingSettings.current) return;
    savingSettings.current = draft;
    setBusy(true);
    setSaveState("saving");
    setMessage(null);
    try {
      const saved = await invoke<DownloadSettings>("patch_settings", { patch: edits });
      setSettings(saved);
      if (saved.runtimeWarning) setMessage(saved.runtimeWarning);
      setEdits((current) => Object.fromEntries(
        Object.entries(current).filter(([key, value]) => differ(value, draft[key as keyof DownloadSettings]))
      ) as Partial<DownloadSettings>);
      setSaveState("done");
      // The bar says so for a moment, then leaves.
      clearTimeout(saveTimer.current);
      saveTimer.current = window.setTimeout(() => setSaveState("idle"), 1300);
    } catch (error) {
      setMessage(String(error));
      setSaveState("idle");
    } finally {
      savingSettings.current = null;
      setBusy(false);
    }
  }

  // A change back to what is saved is dropped; kept, it would undo a value that is saved from elsewhere later.
  function editSettings(change: Partial<DownloadSettings>) {
    if (!settings) return;
    setEdits((current) => {
      if (savingSettings.current) return { ...current, ...change };
      const changed = Object.entries({ ...current, ...change }).filter(([key, value]) => differ(value, settings[key as keyof DownloadSettings]));
      return Object.fromEntries(changed) as Partial<DownloadSettings>;
    });
  }

  // The look and a remembered answer apply at once, on top of the saved settings rather than an unsaved draft.
  async function applySettings(change: Partial<DownloadSettings>) {
    if (!settings) return;
    try {
      const saved = await invoke<DownloadSettings>("patch_settings", { patch: change });
      setSettings(saved);
      if (saved.runtimeWarning) setMessage(saved.runtimeWarning);
    } catch (error) {
      setMessage(String(error));
    }
  }

  // Removing asks what to do with the file, unless an earlier answer was remembered.
  function requestRemove(item: DownloadRecord) {
    const remembered = settings?.deleteFilesOnRemove;
    if (remembered == null) setRemoving(item);
    else void command("remove_download", item.id, { deleteFile: remembered });
  }

  async function confirmRemove(item: DownloadRecord, deleteFile: boolean, remember: boolean) {
    setRemoving(null);
    if ((await command("remove_download", item.id, { deleteFile })) && remember) {
      await applySettings({ deleteFilesOnRemove: deleteFile });
    }
  }

  function show(next: string) {
    setFilter(next);
    setShowSettings(false);
  }

  function openSettings(section: SettingsSection) {
    setSettingsSection(section);
    setShowSettings(true);
  }

  function closeAdd() {
    if (busy) return;
    setShowAdd(false);
    setStartMode("now");
  }

  const draft = useMemo(() => (settings ? { ...settings, ...edits } : null), [settings, edits]);
  const unsaved = settings && draft ? unsavedCount(draft, settings) : 0;
  const inSettings = showSettings && settings != null && draft != null;
  // The bar keeps its last message while it slides away, so it never reads "0 unsaved changes".
  if (unsaved) savedBar.current = { done: false, text: `${unsaved} unsaved ${unsaved === 1 ? "change" : "changes"}` };
  else if (saveState === "done") savedBar.current = { done: true, text: "Settings saved" };
  const barShown = inSettings && settingsSection !== "privacy" && !(settingsSection === "performance" && performanceView === "diagnostics") && (unsaved > 0 || saveState !== "idle");

  const shown = (id: string) => !inSettings && activeFilter === id;
  const tabClass = (id: string) => (shown(id) ? "rail-tab active" : "rail-tab");
  const torrentCount = useMemo(() => downloads.filter((item) => item.torrent).length, [downloads]);
  const tabCounts = [downloads.length, overview.active + overview.queued, overview.completed, overview.failed, torrentCount, overview.seeding];
  const glide = useTabGlide([inSettings, settingsSection, activeFilter, ...tabCounts].join());
  const entering = useEntering(inSettings ? "" : activeFilter + groupBy);
  const dark = (settings?.theme ?? "dark") === "dark";
  const dialogConnections = connections || settings?.connectionsPerDownload || 8;
  // Without a chosen folder, the engine files the download under its category.
  const dialogCategory = settings?.sortIntoCategoryFolders ? categoryFor(nameFromUrl(url), settings) : null;
  const hasFileTransferLinks = url.trim().split(/\s+/).some(source => ["ftp:", "ftps:", "ftpes:", "sftp:"].includes(directDownloadScheme(source) ?? ""));

  // Each settings section opens at its top, not wherever the last one was scrolled to.
  const content = useRef<HTMLElement>(null);
  useLayoutEffect(() => {
    if (inSettings) content.current?.scrollTo({ top: 0 });
  }, [inSettings, settingsSection]);

  // Ctrl+S saves the settings while they are open; the form's own submit keeps the usual checks.
  useEffect(() => {
    if (!inSettings) return;
    const save = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === "s") {
        event.preventDefault();
        document.querySelector<HTMLFormElement>("#settings-form")?.requestSubmit();
      }
    };
    window.addEventListener("keydown", save);
    return () => window.removeEventListener("keydown", save);
  }, [inSettings]);

  async function chooseAnalytics(enabled: boolean) {
    setSettings(await invoke<DownloadSettings>("set_analytics_consent", { enabled }));
  }

  if (recovery) return <main className="app-shell" style={{ padding: 32 }}><h1>Recover saved downloads</h1><p role="alert">{recovery.error}</p><p>Your files and broken state were preserved. Restore a validated previous snapshot, or open the private state folder to export the broken files for repair.</p>{recovery.files.map(file => <p key={file.name}>{file.name} <button disabled={!file.backupAvailable} onClick={() => void invoke("restore_state_backup", { name: file.name }).catch(e => setMessage(String(e)))}>Restore last valid state</button></p>)}<button onClick={() => void invoke("open_recovery_files").catch(e => setMessage(String(e)))}>Open preserved files</button><button onClick={() => void invoke("restart_app").catch(e => setMessage(String(e)))}>Retry startup</button>{message && <p role="alert">{message}</p>}</main>;

  return (
    <div className="app-shell">
      <AnalyticsPrompt settings={settings} onChoice={chooseAnalytics} />
      <header className="top-rail">
        <div className="rail-main">
          <div className="brand">
            <Logo />
            Fetchrail
          </div>

          <form className="add-bar" onSubmit={addDownload}>
            <div className="add-field">
              <Link size={18} />
              <input
                value={url}
                onChange={(event) => setUrl(event.target.value)}
                placeholder="Paste an HTTP, FTP, FTPES, SFTP, or magnet link"
                aria-label="Link to download"
                type="url"
              />
              <button
                type="button"
                className="icon-button"
                onClick={() => setShowAdd(true)}
                title="Download options"
                aria-label="Download options"
              >
                <Settings2 size={16} />
              </button>
            </div>
            <button className="primary-button" disabled={busy || !url.trim()}>
              <Download size={16} />
              {useBrowserSession ? "Use browser" : "Download"}
            </button>
            <button type="button" className="secondary-button" onClick={() => void open({ multiple: true, filters: [{ name: "Torrent", extensions: ["torrent"] }] }).then(paths => { if (paths) setTorrentSources(current => [...current, ...typeof paths === "string" ? [paths] : paths]); }).catch(e => setMessage(String(e)))}><FolderOpen size={16} /> Open torrent</button>
          </form>

          <div className="rail-tools">
            {update.state === "ready" && (
              <button
                className="secondary-button update-ready"
                onClick={() => void invoke("restart_app").catch((error) => setMessage(String(error)))}
                title={`Restart to finish updating to ${update.version}`}
              >
                <RotateCw size={16} />
                Restart to update
                <span className="count">{update.version}</span>
              </button>
            )}
            <Throughput overview={overview} connections={openConnections} samples={samples} />
            <button
              className="icon-button"
              onClick={() => void applySettings({ theme: dark ? "light" : "dark" })}
              title={dark ? "Switch to light theme" : "Switch to dark theme"}
              aria-label={dark ? "Switch to light theme" : "Switch to dark theme"}
            >
              {dark ? <Sun size={16} /> : <Moon size={16} />}
            </button>
            <button
              className="icon-button"
              onClick={() => setShowSettings(!showSettings)}
              title={unsaved && !inSettings ? "Settings, with unsaved changes" : "Settings"}
              aria-label="Settings"
              aria-pressed={inSettings}
            >
              <Settings size={16} className="gear" />
              <span className={unsaved && !inSettings ? "dot on" : "dot"} aria-hidden="true" />
            </button>
          </div>
        </div>

        {settings?.clipboardMonitoring && clipboardLinks.length > 0 && (
          <section className="clipboard-suggestion" aria-label="Copied download link" role="status">
            <ClipboardPaste size={17} aria-hidden="true" />
            <div className="grow">
              <strong>{clipboardLinks.length === 1 ? "Download link copied" : `${clipboardLinks.length} download links copied`}</strong>
              <span>Review before adding. Clipboard links never start downloads automatically.</span>
            </div>
            <button type="button" className="secondary-button" onClick={() => {
              setUrl(clipboardLinks.join("\n")); setClipboardLinks([]); setShowAdd(true);
            }}>Review links</button>
            <button type="button" className="icon-button" title="Dismiss copied links" aria-label="Dismiss copied links" onClick={() => setClipboardLinks([])}><X size={16} /></button>
          </section>
        )}

        <div className="rail-tabs" data-mode={inSettings ? "settings" : "downloads"} ref={glide.strip}>
          {inSettings ? (
            <>
              <button className="back-chip" onClick={() => setShowSettings(false)}>
                <ArrowLeft size={16} /> Downloads
              </button>
              <span className="rail-divider" aria-hidden="true" />
              <div
                className="view-tabs"
                role="tablist"
                aria-label="Settings sections"
                onKeyDown={(event) => {
                  // Arrow keys, Home and End move between sections, as in any tab strip.
                  const ids = settingsSections.map(([id]) => id);
                  const at = ids.indexOf(settingsSection);
                  const step = { ArrowRight: at + 1, ArrowLeft: at - 1, Home: 0, End: ids.length - 1 }[event.key];
                  if (step === undefined) return;
                  event.preventDefault();
                  const next = ids[(step + ids.length) % ids.length];
                  setSettingsSection(next);
                  document.getElementById("settings-tab-" + next)?.focus();
                }}
              >
                {settingsSections.map(([id, label, Icon]) => (
                  <button
                    key={id}
                    role="tab"
                    className="rail-tab"
                    id={"settings-tab-" + id}
                    aria-selected={settingsSection === id}
                    aria-controls="settings-panel"
                    tabIndex={settingsSection === id ? 0 : -1}
                    onClick={() => setSettingsSection(id)}
                  >
                    <Icon size={16} />
                    {label}
                  </button>
                ))}
              </div>
              <span className={unsaved ? "save-state dirty" : "save-state"} role="status">
                <i aria-hidden="true" />
                {unsaved ? savedBar.current.text : "All changes saved"}
              </span>
            </>
          ) : (
            <>
              <nav className="view-tabs" aria-label="Views">
                <button className={tabClass("all")} onClick={() => show("all")}>
                  All downloads <span className="count">{downloads.length}</span>
                </button>
                <button className={tabClass("active")} onClick={() => show("active")}>
                  Active <span className="count">{overview.active + overview.queued}</span>
                </button>
                <button className={tabClass("completed")} onClick={() => show("completed")}>
                  Completed <span className="count">{overview.completed}</span>
                </button>
                <button className={tabClass("failed")} onClick={() => show("failed")}>
                  Failed <span className={overview.failed ? "count alert" : "count"}>{overview.failed}</span>
                </button>
                <span className="rail-divider" aria-hidden="true" />
                <button className={tabClass("torrents")} onClick={() => show("torrents")}>
                  Torrents <span className="count">{torrentCount}</span>
                </button>
                <button className={tabClass("seeding")} onClick={() => show("seeding")}>
                  Seeding <span className="count">{overview.seeding}</span>
                </button>
                <button className={tabClass("paused")} onClick={() => show("paused")}>Paused</button>
              </nav>

              <nav className="queue-pills" aria-label="Queues">
                <span className="overline">Queues</span>
                {queues.map((queue) => {
                  const items = downloads.filter((item) => item.queue === queue.name);
                  const id = "queue:" + queue.name;
                  return (
                    <button
                      key={queue.name}
                      className={shown(id) ? "queue-pill active" : "queue-pill"}
                      onClick={() => show(shown(id) ? "all" : id)}
                      title={queueWaitNote(queue) || undefined}
                    >
                      {queue.paused ? (
                        <Pause size={12} />
                      ) : (
                        <span className={items.some((item) => runningStatuses.has(item.status)) ? "queue-dot live" : "queue-dot"} />
                      )}
                      {queue.name}
                      {queue.paused && <small>paused</small>}
                      <span className="count">{items.length}</span>
                    </button>
                  );
                })}
                <button
                  className="icon-button small"
                  onClick={() => openSettings("queues")}
                  title="Add or manage queues"
                  aria-label="Add or manage queues"
                >
                  <Plus size={16} />
                </button>
              </nav>
            </>
          )}
          <span className="tab-glide" ref={glide.bar} aria-hidden="true" />
        </div>
      </header>

      <main className={inSettings ? "content" : "content transfers"} ref={content}>
        {inSettings ? (
          <SettingsPage
            settings={settings}
            draft={draft}
            queues={queues}
            busy={busy}
            version={version}
            update={update}
            samples={samples}
            interfaceScale={interfaceScale}
            section={settingsSection}
            performanceView={performanceView}
            onPerformanceView={setPerformanceView}
            organizing={organizing}
            onOrganizing={setOrganizing}
            onChange={editSettings}
            onSave={() => void saveSettings()}
            onRestart={() => void invoke("restart_app").catch((error) => setMessage(String(error)))}
            onAppearance={applySettings}
            onAnalytics={chooseAnalytics}
            onCreateQueue={(name) => queueCommand("create_queue", { name })}
            onDeleteQueue={(name) => queueCommand("delete_queue", { name })}
            onToggleQueue={(name, paused) => queueCommand("set_queue_paused", { name, paused })}
            onScheduleQueue={(name, startsAt, stopsAt) => queueCommand("schedule_queue", { name, startsAt, stopsAt })}
            onWeeklyQueue={(name, weeklyWindows) => queueCommand("schedule_queue_weekly", { name, weeklyWindows })}
            onReviewAutomation={(suggestion) => {
              if (suggestion.kind === "torrent") {
                setTorrentSources(current => current.includes(suggestion.target) ? current : [...current, suggestion.target]);
              } else {
                setUrl(suggestion.target);
                setSelectedQueue(queues.some(queue => queue.name === suggestion.queue) ? suggestion.queue : queues[0]?.name ?? "Default");
                setShowAdd(true);
              }
              setShowSettings(false);
            }}
          />
        ) : (
          <>
            <PerformanceInvitation onOpen={() => { setPerformanceView("calibration"); setShowSettings(true); setSettingsSection("performance"); }} />
            <div className="list-head">
              <h1 className="sr-only">{filterTitles[activeFilter] ?? activeFilter.slice(6)}</h1>
              <div className="group-by">
                <span className="overline" id="group-by-label">Group by</span>
                <div className="segmented" role="group" aria-labelledby="group-by-label">
                  {(["status", "queue"] as const).map((mode) => (
                    <button
                      key={mode}
                      aria-pressed={groupBy === mode}
                      onClick={() => {
                        setGroupBy(mode);
                        localStorage.setItem("groupBy", mode);
                      }}
                    >
                      {mode === "status" ? "Status" : "Queue"}
                    </button>
                  ))}
                </div>
              </div>
              <div className="search">
                <Search size={15} />
                <input
                  value={query}
                  onChange={(event) => setQuery(event.target.value)}
                  placeholder="Search name, site or queue"
                  aria-label="Search downloads"
                />
              </div>
            </div>

            {filtered.length === 0 ? (
              <div className="empty-state">
                <div className="empty-icon"><Logo size={56} /></div>
                <h2>{downloads.length ? "No matching downloads" : "Ready when you are"}</h2>
                <p>
                  {downloads.length
                    ? "Try another search or filter."
                    : "Paste a link or magnet, or open a .torrent file."}
                </p>
                {!downloads.length && (
                  <button className="secondary-button" onClick={() => setShowAdd(true)}>
                    <Plus size={16} /> Add your first download
                  </button>
                )}
              </div>
            ) : (
              <div className={entering ? "download-list transfer-scroll entering" : "download-list transfer-scroll"} ref={listScroll}>
                <div style={{ height: virtualRows.getTotalSize(), position: "relative" }}>
                  {virtualRows.getVirtualItems().map(row => { const entry = entries[row.index]; return <div key={row.key} data-index={row.index} ref={virtualRows.measureElement} style={{ position: "absolute", top: 0, left: 0, width: "100%", transform: `translateY(${row.start}px)`, "--i": row.index } as CSSProperties}>
                    {entry.kind === "section"
                      ? <ListSection entry={entry} busy={busy} onToggleQueue={(name, paused) => queueCommand("set_queue_paused", { name, paused })} />
                      : entry.item.torrent ? <TorrentRow item={entry.item} selected={selectedTorrent === entry.item.id} onSelect={() => setSelectedTorrent(entry.item.id)} command={command} /> : <DownloadRow item={entry.item} queues={queues} command={command} onRemove={requestRemove} />}
                  </div>; })}
                </div>
              </div>
            )}
          </>
        )}
        {!inSettings && torrentSelected && <TorrentInspector key={torrentSelected.id} item={torrentSelected} onClose={() => setSelectedTorrent(null)} command={command} onError={setMessage} />}
      </main>

      <div className={barShown ? "save-dock shown" : "save-dock"} role="region" aria-label="Unsaved settings" inert={!barShown}>
        <span>
          {savedBar.current.done ? <Check size={18} /> : <i aria-hidden="true" />}
          {savedBar.current.text}
        </span>
        {!savedBar.current.done && (
          <>
            <button type="button" className="ghost-button" disabled={busy || organizing !== null} onClick={() => setEdits({})}>
              Discard
            </button>
            <button className="primary-button" form="settings-form" disabled={busy || organizing !== null} title="Save settings (Ctrl+S)" aria-keyshortcuts="Control+S">
              {saveState === "saving" ? "Saving…" : "Save settings"}
            </button>
          </>
        )}
      </div>

      {message && (
        <div className="toast" role="alert">
          <CircleX size={18} />
          <span>{message}</span>
          <button className="icon-button small" onClick={() => setMessage(null)} aria-label="Dismiss error">
            <X size={16} />
          </button>
        </div>
      )}
      {removing && (
        <RemoveDialog
          key={removing.id}
          item={removing}
          onCancel={() => setRemoving(null)}
          onConfirm={(deleteFile, remember) => void confirmRemove(removing, deleteFile, remember)}
        />
      )}
      {torrentImport && settings && <TorrentImportDialog key={torrentImport.id} initial={torrentImport} defaultDirectory={directory || settings.defaultDownloadDir} queues={queues.map(queue => queue.name)} onClose={() => setTorrentImport(null)} onAdded={item => { setDownloads(current => current.some(r => r.id === item.id) ? current : [item, ...current]); setSelectedTorrent(item.id); }} onError={setMessage} />}

      {showAdd && (
        <Modal label="add-download-title" busy={busy} onClose={closeAdd}>
          <form
            className="modal form"
            onSubmit={addDownload}
            onMouseDown={(e) => e.stopPropagation()}
          >
            <div className="modal-head">
              <div>
                <h2 id="add-download-title">New downloads</h2>
                <p>Paste HTTP, HTTPS, FTP, FTPS, FTPES, or SFTP file links, one per line. FTPES uses explicit FTP over TLS. For pages with several download buttons, use Browse download pages in the browser companion.</p>
              </div>
              <button
                type="button"
                className="icon-button"
                onClick={closeAdd}
                aria-label="Close new download dialog"
              >
                <X size={18} />
              </button>
            </div>
            <label>
              Download URLs
              <textarea
                autoFocus
                className="mono"
                value={url}
                onChange={(event) => { setUrl(event.target.value); setMetalinkFileName(""); setMetalinkSize(null); }}
                placeholder={"https://example.com/archive.zip\nsftp://user@files.example.com/archive.zip"}
                rows={3}
                spellCheck={false}
                required
              />
            </label>
            <div className="metalink-import">
              <label>
                Import Metalink (.meta4)
                <input type="file" accept=".meta4,.metalink,application/metalink4+xml,application/xml"
                  aria-label="Choose a Metalink file"
                  onChange={event => {
                    void importMetalinkFile(event.target.files?.[0]);
                    event.target.value = "";
                  }} />
              </label>
              <p className="hint">Reads a local manifest for review. No file is downloaded until you confirm the URLs and checksum.</p>
              {metalinkFileName && <p className="hint" role="status">Metalink file: {metalinkFileName}{metalinkSize ? ` · ${formatBytes(metalinkSize, true)}` : ""}</p>}
            </div>
            <label>
              Alternative mirror URLs (optional, up to seven)
              <textarea className="mono" rows={2} spellCheck={false} value={mirrorUrls}
                onChange={event => setMirrorUrls(event.target.value)}
                placeholder={"https://mirror-a.example.com/archive.zip\nhttps://mirror-b.example.com/archive.zip"} />
            </label>
            <p className="hint">Mirrors use parallel HTTP(S) connections and per-source range checks. A trusted SHA-256 is required; the final result is verified before publishing. Mirror links cannot use browser-session credentials.</p>
            <label>
              <span className="label-line">
                Save to
                <small>{directory.trim() ? "Chosen folder" : `Sorted as ${dialogCategory?.name ?? "General"}`}</small>
              </span>
              <div className="path-input">
                <input
                  value={directory}
                  onChange={(e) => setDirectory(e.target.value)}
                  placeholder={settings ? folderOf(dialogCategory, settings) : ""}
                />
                <button type="button" className="secondary-button" onClick={chooseDirectory}>
                  <FolderOpen size={16} /> Browse
                </button>
              </div>
            </label>
            <label>Expected SHA-256 (optional, one file)<input className="mono" value={expectedSha256} onChange={event => setExpectedSha256(event.target.value)} pattern="[0-9a-fA-F]{64}" placeholder="64 hexadecimal characters" spellCheck={false} /></label>
            {hasFileTransferLinks && <p className="hint">FTP, FTPS, FTPES, and SFTP use one stream by default. A trusted expected SHA-256 enables verified parallel downloads and pause/resume where the server supports it.</p>}
            <label className="check"><input type="checkbox" checked={useBrowserSession} onChange={event => setUseBrowserSession(event.target.checked)} /> Use browser session for signed-in sites or private repositories</label>
            {useBrowserSession && <p className="hint">Open the companion in the regular or private window where you are signed in, then choose Use this window to start these downloads.</p>}
            {useBrowserSession && hasFileTransferLinks && <p className="hint" role="status">Browser sessions are for HTTP and HTTPS only. Uncheck Use browser session to download FTP, FTPS, FTPES, or SFTP files directly.</p>}
            <fieldset className="choice-field">
              <legend>
                Connections
                <small>
                  {connections === 0
                    ? `Auto uses your default, up to ${dialogConnections}`
                    : connections === 1
                      ? "One connection, no splitting"
                      : `Up to ${connections} connections`}
                </small>
              </legend>
              <div className="choices">
                {connectionChoices.map((count) => (
                  <label key={count} className="choice mono">
                    <input
                      type="radio"
                      name="connections"
                      checked={connections === count}
                      onChange={() => setConnections(count)}
                    />
                    {count || "Auto"}
                  </label>
                ))}
              </div>
              <div className="strands preview" key={dialogConnections} aria-hidden="true">
                {Array.from({ length: dialogConnections }, (_, index) => <span key={index} />)}
              </div>
            </fieldset>
            <div className="add-grid">
              <label>
                Queue
                <select
                  value={selectedQueue}
                  onChange={(event) => setSelectedQueue(event.target.value)}
                  aria-label="Download queue"
                >
                  {queues.map((queue) => (
                    <option key={queue.name} value={queue.name}>
                      {queue.name}{queue.paused ? " (paused)" : ""}
                    </option>
                  ))}
                </select>
              </label>
              <fieldset className="choice-field">
                <legend>Start</legend>
                <div className="choices">
                  {(["now", "paused", "schedule"] as StartMode[]).map((mode) => (
                    <label key={mode} className="choice">
                      <input
                        type="radio"
                        name="start-mode"
                        value={mode}
                        checked={startMode === mode}
                        onChange={() => {
                          setStartMode(mode);
                          if (mode === "schedule" && !scheduledLocal) {
                            setScheduledLocal(defaultScheduleValue());
                          }
                        }}
                      />
                      {mode === "schedule" && <CalendarClock size={15} />}
                      {mode === "now" ? "Now" : mode === "paused" ? "Paused" : "Schedule"}
                    </label>
                  ))}
                </div>
              </fieldset>
            </div>
            {startMode === "schedule" && (
              <label>
                Start date and time
                <input
                  type="datetime-local"
                  value={scheduledLocal}
                  onChange={(event) => setScheduledLocal(event.target.value)}
                  required
                />
              </label>
            )}
            <label>
              Speed limit for each file (KiB/s, 0 = unlimited)
              <input type="number" min={0} max={1_000_000} step={1} value={downloadLimit} onChange={(event) => setDownloadLimit(Number(event.target.value))} />
            </label>
            {batchError && <p role="alert" className="extension-error">{batchError}</p>}
            <div className="modal-actions">
              <button type="button" className="ghost-button" onClick={closeAdd}>
                Cancel
              </button>
              <button className="primary-button" disabled={busy || !url.trim()}>
                {startMode === "schedule" ? <CalendarClock size={16} /> : <Download size={16} />}
                {busy ? "Adding…" : useBrowserSession ? "Use browser" : startMode === "schedule" ? "Schedule downloads" : startMode === "paused" ? "Add paused" : "Download"}
              </button>
            </div>
          </form>
        </Modal>
      )}
    </div>
  );
}

// One sample a second of the combined download speed, newest last.
function useSpeedSamples(speed: number) {
  const latest = useRef(speed);
  latest.current = speed;
  const [samples, setSamples] = useState<number[]>(() => Array(40).fill(0));

  useEffect(() => {
    const timer = setInterval(
      () => setSamples((current) => [...current.slice(1), latest.current]),
      1000,
    );
    return () => clearInterval(timer);
  }, []);

  return samples;
}

// The samples as points of a 200-wide graph, leaving a little air above `peak`.
function sparkPoints(samples: number[], peak: number, height: number) {
  return samples.map(
    (value, index) =>
      ((index * 200) / (samples.length - 1)).toFixed(1) + "," + (height - 2 - (value / peak) * (height - 6)).toFixed(1),
  );
}

// The one place the combined speed is shown: download with its recent graph, upload under it while torrents share,
// and the counts behind them one click away. Rows show only their own speeds.
function Throughput({ overview, connections, samples }: { overview: EngineOverview; connections: number; samples: number[] }) {
  const points = sparkPoints(samples, Math.max(...samples, 1) * 1.2, 44);
  const [amount, unit] =
    overview.currentSpeedBps > 0 ? formatSpeed(overview.currentSpeedBps).split(" ") : ["0", "MB/s"];
  const uploading = overview.uploadSpeedBps > 0;
  const down = overview.currentSpeedBps > 0 ? formatSpeed(overview.currentSpeedBps) : "idle";
  return (
    <>
      <button
        type="button"
        className={overview.currentSpeedBps > 0 || uploading ? "throughput" : "throughput idle"}
        popoverTarget="throughput-details"
        style={{ anchorName: "--throughput" } as CSSProperties}
        aria-label={`Download speed ${down}${uploading ? `, upload ${formatSpeed(overview.uploadSpeedBps)}` : ""}. Show transfer details`}
      >
        <svg className="spark" viewBox="0 0 200 44" preserveAspectRatio="none" aria-hidden="true">
          <path d={"M0,44 L" + points.join(" L") + " L200,44 Z"} />
          <polyline points={points.join(" ")} />
        </svg>
        <span className="rates">
          <span className="speed mono">
            <strong>{amount}</strong>
            <span>{unit}</span>
          </span>
          {uploading && <span className="upload mono">↑ {formatSpeed(overview.uploadSpeedBps)}</span>}
        </span>
      </button>
      <div className="menu throughput-details" popover="auto" id="throughput-details" style={{ positionAnchor: "--throughput" } as CSSProperties}>
        <span className="overline">All transfers</span>
        <dl>
          <div>
            <dt>Download</dt>
            <dd className="mono">↓ {formatSpeed(overview.currentSpeedBps)}</dd>
          </div>
          <div>
            <dt>Upload</dt>
            <dd className="mono">↑ {formatSpeed(overview.uploadSpeedBps)}</dd>
          </div>
          <div>
            <dt>Downloads</dt>
            <dd>
              {overview.active} active{overview.queued ? ` · ${overview.queued} waiting` : ""}
            </dd>
          </div>
          <div>
            <dt>Connections</dt>
            <dd>{connections} open</dd>
          </div>
          {overview.seeding > 0 && (
            <div>
              <dt>Sharing</dt>
              <dd>{overview.seeding} {overview.seeding === 1 ? "torrent" : "torrents"}</dd>
            </div>
          )}
        </dl>
        <small>The graph shows the last 40 seconds of download speed.</small>
      </div>
    </>
  );
}

function ListSection({
  entry,
  busy,
  onToggleQueue,
}: {
  entry: Extract<ListEntry, { kind: "section" }>;
  busy: boolean;
  onToggleQueue: (name: string, paused: boolean) => Promise<boolean>;
}) {
  const queue = entry.queue;
  return (
    <div className={"list-section " + entry.tone}>
      {queue?.paused ? <Pause size={14} /> : <span className="dot" />}
      <h2>{entry.title}</h2>
      <span className="count">{entry.count}</span>
      <span className="note">{entry.note}</span>
      {queue && (
        <input
          className="switch"
          type="checkbox"
          checked={!queue.paused}
          disabled={busy}
          onChange={(event) => void onToggleQueue(queue.name, !event.target.checked)}
          aria-label={`${queue.name} queue active`}
          title={queue.paused ? "Resume queue" : "Pause queue"}
        />
      )}
    </div>
  );
}

// Asked before a download leaves the list; the answer can be remembered, and changed in the settings.
function RemoveDialog({
  item,
  onCancel,
  onConfirm,
}: {
  item: DownloadRecord;
  onCancel: () => void;
  onConfirm: (deleteFile: boolean, remember: boolean) => void;
}) {
  const [deleteFile, setDeleteFile] = useState(false);
  const [remember, setRemember] = useState(false);
  const finished = item.status === "completed";
  return (
    <Modal label="remove-download-title" onClose={onCancel}>
      <form
        className="modal compact form"
        onSubmit={(event) => {
          event.preventDefault();
          onConfirm(deleteFile, remember);
        }}
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div className="modal-head">
          <div>
            <h2 id="remove-download-title">Remove from list?</h2>
            <p>{item.fileName}</p>
          </div>
          <button type="button" className="icon-button" onClick={onCancel} aria-label="Close remove dialog">
            <X size={18} />
          </button>
        </div>
        <label className="check">
          <input type="checkbox" checked={deleteFile} onChange={(event) => setDeleteFile(event.target.checked)} />
          Also delete the file from disk
        </label>
        {!finished && (
          <p className="hint">This download is not finished, so it has no file yet. Its partial data is deleted either way.</p>
        )}
        <label className="check">
          <input type="checkbox" checked={remember} onChange={(event) => setRemember(event.target.checked)} />
          Remember my choice and don't ask again
        </label>
        {remember && <p className="hint">You can change this in Settings, under Downloads.</p>}
        <div className="modal-actions">
          <button type="button" className="ghost-button" autoFocus onClick={onCancel}>
            Cancel
          </button>
          <button className="primary-button">
            <Trash2 size={16} /> {deleteFile && finished ? "Remove and delete file" : "Remove"}
          </button>
        </div>
      </form>
    </Modal>
  );
}

function DownloadRow({
  item,
  queues,
  command,
  onRemove,
}: {
  item: DownloadRecord;
  queues: QueueRecord[];
  command: (name: string, id: string, extra?: Record<string, unknown>) => Promise<boolean>;
  onRemove: (item: DownloadRecord) => void;
}) {
  const progress = progressOf(item);
  const [expanded, setExpanded] = useState(false);
  const [editingSchedule, setEditingSchedule] = useState(false);
  const [scheduleDraft, setScheduleDraft] = useState("");
  const [editingLimit, setEditingLimit] = useState(false);
  const [limitDraft, setLimitDraft] = useState(0);
  const [editingSource, setEditingSource] = useState(false);
  const [sourceDraft, setSourceDraft] = useState("");
  const [reuseVerifiedParts, setReuseVerifiedParts] = useState(false);
  const running = runningStatuses.has(item.status);
  const canPause = ["queued", "scheduled", "connecting", "downloading"].includes(item.status);
  const provisional = !!item.handoffId && !item.handoffCommitted;
  const canResume = !provisional && ["paused", "failed", "cancelled"].includes(item.status);
  const canSchedule = !provisional && ["queued", "scheduled", "paused", "failed", "cancelled"].includes(item.status);
  // Longer endings would be cut mid-word in the badge.
  const ending = item.fileName.includes(".") ? item.fileName.split(".").pop() ?? "" : "";
  const extension = ending && ending.length <= 4 ? ending.toUpperCase() : "FILE";
  const menuId = "menu-" + item.id;
  const anchor = "--menu-" + item.id;
  const panelId = "connections-" + item.id;

  const parts = partsOf(item);
  const split = item.segments.length > 0;
  const live = connectionCounts(item);
  const count = (state: PartState) => state==="receiving" ? live.receiving : state==="connecting" ? live.connecting : parts.filter((part) => part.state === state).length;
  const requested = item.requestedConnections ?? item.connections;
  const summary =
    item.status === "completed"
      ? (item.plannedRanges??item.connections) > 1
        ? `Completed ${item.plannedRanges??item.connections} sections`
        : "Single connection"
      : item.status === "merging"
        ? item.finalizingPhase === "security_scan"
          ? "Windows security scan"
          : "Finalizing downloaded file"
        : !split
          ? `Opens up to ${requested} connections when it starts`
          : item.status === "downloading"
            ? [
                `${count("receiving")} receiving`,
                count("connecting") && `${count("connecting")} connecting`,
                count("done") && `${count("done")} sections done`,
              ]
                .filter(Boolean)
                .join(" · ")
            : item.status === "failed" || item.status === "cancelled"
              ? `${parts.length} parts kept for retry`
              : `${parts.length} parts kept on disk`;

  // Statuses whose caption is a byte count; the rest say what the download is waiting for.
  const sized = ["downloading", "paused", "failed", "cancelled"].includes(item.status);
  const sizes = formatBytes(item.downloadedBytes, true) + " of " + formatBytes(item.totalBytes, true);
  const caption =
    item.status === "downloading"
      ? sizes
      : sized
        ? statusLabel(item.status) + " · " + sizes
        : item.status === "queued"
          ? queueWaitNote(queues.find((queue) => queue.name === item.queue))
            ? `Waiting · ${queueWaitNote(queues.find((queue) => queue.name === item.queue))}`
            : "Waiting for a free slot"
          : item.status === "scheduled" && item.scheduledFor
            ? "Starts " + formatDateTime(item.scheduledFor)
            : statusLabel(item.status) + "…";

  return (
    <article className={"download-row " + item.status + (expanded ? " expanded" : "")}>
      <div className="row-main">
        <button
          className="icon-button"
          onClick={() => setExpanded(!expanded)}
          aria-expanded={expanded}
          aria-controls={panelId}
          title={expanded ? "Hide download details" : "Show download details"}
          aria-label={`${expanded ? "Hide" : "Show"} download details for ${item.fileName}`}
        >
          <ChevronRight size={16} className="chevron" />
        </button>
        <div className="file-badge">{extension}</div>
        <div className="col-name">
          <strong title={item.fileName}>{item.fileName}</strong>
          {item.error ? (
            <span className="error-text" title={item.error}>{item.error}</span>
          ) : (
            <span title={item.url}>{hostOf(item.url)} · {item.queue}{item.mirrorCount && item.mirrorCount > 1 ? ` · ${item.mirrorCount} sources` : ""}</span>
          )}
        </div>
        <div className="col-progress">
          {item.status === "completed" ? (
            <div className="progress-line">
              <span>
                <Check size={14} />
                Completed{item.finishedAt ? " " + formatDateTime(item.finishedAt) : ""}
              </span>
              <span className="mono">{formatBytes(item.totalBytes ?? item.downloadedBytes, true)}</span>
            </div>
          ) : item.status === "merging" ? (
            <>
              <div className="progress-line">
                <span><RotateCw size={14} className="merge-spinner" />{item.finalizingPhase === "security_scan" ? "Windows security scan…" : progress < 100 ? "Joining parts" : "Saving file…"}</span>
                <span className="mono">{Math.floor(progress)}%</span>
              </div>
              <div
                className="merge-progress"
                role="progressbar"
                aria-label={`Joining parts for ${item.fileName}`}
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={Math.floor(progress)}
                aria-valuetext={`${Math.floor(progress)}% joined${item.finalizingPhase === "security_scan" ? ", Windows security scan" : progress === 100 ? ", saving file" : ""}`}
              >
                <i className="merge-fill" style={{ width: `${progress}%` }} />
              </div>
              <small className="merge-detail mono">
                {formatBytes(item.mergedBytes ?? 0, true)} of {formatBytes(item.totalBytes ?? item.downloadedBytes, true)} joined
              </small>
            </>
          ) : (
            <>
              <div className={sized ? "progress-line mono" : "progress-line"}>
                <span>
                  {item.status === "scheduled" && <CalendarClock size={14} />}
                  {caption}
                </span>
                {sized && !!item.totalBytes && (
                  <span>{progress.toFixed(progress > 0 && progress < 10 ? 1 : 0)}%</span>
                )}
              </div>
              <div
                role="progressbar"
                aria-label={`${item.fileName} progress`}
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={Math.round(progress)}
              >
                <Strands parts={parts} className={parts.length > 16 ? "dense" : ""} />
              </div>
            </>
          )}
        </div>
        {/* Waiting, paused and finished rows leave speed and time blank rather than repeating dashes. */}
        <div className="col-speed">
          {running && <span className="mono">{formatSpeed(item.speedBps)}</span>}
          {item.status === "downloading" && (
            <small title={`${item.plannedRanges ?? parts.length} byte sections queued; requested up to ${requested} connections`}>
              {live.receiving + live.connecting} of {item.connections} connections
            </small>
          )}
          {item.status === "merging" && <small>{item.finalizingPhase === "security_scan" ? "Security scan" : "Disk write"}</small>}
        </div>
        <div className="col-eta">
          {running && <span className="mono">{formatEta(item.etaSeconds)}</span>}
          {running && item.etaSeconds != null && item.etaSeconds > 0 && <small>{item.torrent ? "left" : "to receive"}</small>}
        </div>
        <div className="row-actions">
          {canPause && (
            <button
              className="icon-button"
              onClick={() => command("pause_download", item.id)}
              title="Pause"
              aria-label={`Pause ${item.fileName}`}
            >
              <Pause size={16} />
            </button>
          )}
          {canResume && (
            <button
              className="icon-button accent"
              onClick={() => command("resume_download", item.id)}
              title={item.status === "failed" ? "Retry" : "Resume"}
              aria-label={`${item.status === "failed" ? "Retry" : "Resume"} ${item.fileName}`}
            >
              {item.status === "failed" ? <RotateCw size={16} /> : <Play size={16} />}
            </button>
          )}
          <button
            className="icon-button"
            onClick={() => command("reveal_download", item.id)}
            title="Show in folder"
            aria-label={`Show ${item.fileName} in folder`}
          >
            <FolderOpen size={16} />
          </button>
          <button
            className="icon-button"
            popoverTarget={menuId}
            style={{ anchorName: anchor }}
            title="More"
            aria-label={`More actions for ${item.fileName}`}
          >
            <Ellipsis size={16} />
          </button>
          <div className="menu" popover="auto" id={menuId} style={{ positionAnchor: anchor }}>
            {!provisional && ["paused", "failed"].includes(item.status) && <button popoverTarget={menuId} popoverTargetAction="hide" onClick={() => { setSourceDraft(""); setReuseVerifiedParts(false); setEditingSource(true); }}>Update download link…</button>}
            {item.status === "completed" && !item.torrent && item.fileName.toLowerCase().endsWith(".zip") && (
              <button popoverTarget={menuId} popoverTargetAction="hide"
                disabled={["extracting", "complete"].includes(item.archiveExtraction?.state ?? "")}
                onClick={() => void command("extract_archive", item.id)}>
                <FolderOpen size={15} /> {item.archiveExtraction?.state === "failed" ? "Retry ZIP extraction" : item.archiveExtraction?.state === "complete" ? "ZIP extracted" : item.archiveExtraction?.state === "extracting" ? "Extracting ZIP…" : "Extract ZIP…"}
              </button>
            )}
            <button popoverTarget={menuId} popoverTargetAction="hide" onClick={() => void command("set_download_retry", item.id, { enabled: item.autoRetry === false })}>Automatic retry: {item.autoRetry === false ? "off" : "on"}</button>
            {item.nextRetryAt && <button popoverTarget={menuId} popoverTargetAction="hide" onClick={() => void command("resume_download", item.id)}>Retry now · planned {formatDateTime(item.nextRetryAt)}</button>}
            <button popoverTarget={menuId} popoverTargetAction="hide" onClick={() => { setLimitDraft(item.speedLimitBps / 1024); setEditingLimit(true); }}>
              Speed limit…
            </button>
            <button
              popoverTarget={menuId}
              popoverTargetAction="hide"
              onClick={() => command("show_download_progress", item.id)}
            >
              <Activity size={15} /> Download progress…
            </button>
            {canSchedule && (
              <button
                popoverTarget={menuId}
                popoverTargetAction="hide"
                onClick={() => {
                  setScheduleDraft(item.scheduledFor ? toDateTimeLocalValue(item.scheduledFor) : defaultScheduleValue());
                  setEditingSchedule(true);
                }}
              >
                <CalendarClock size={15} /> Schedule…
              </button>
            )}
            <label>
              Queue
              <select
                value={item.queue}
                disabled={running}
                onChange={(event) => void command("assign_queue", item.id, { queue: event.target.value })}
                aria-label={`Queue for ${item.fileName}`}
              >
                {queues.map((queue) => (
                  <option key={queue.name} value={queue.name}>{queue.name}</option>
                ))}
              </select>
            </label>
            {!provisional && !["completed", "cancelled"].includes(item.status) && (
              <label>
                Download priority
                <select
                  value={item.queuePriority ?? 2}
                  onChange={(event) => void command("set_download_priority", item.id, { priority: Number(event.target.value) })}
                  aria-label={`Priority for ${item.fileName}`}
                >
                  <option value={0}>Low</option>
                  <option value={1}>Below normal</option>
                  <option value={2}>Normal</option>
                  <option value={3}>High</option>
                  <option value={4}>Urgent</option>
                </select>
              </label>
            )}
            {!["completed", "cancelled", "merging"].includes(item.status) && (
              <button
                popoverTarget={menuId}
                popoverTargetAction="hide"
                onClick={() => command("cancel_download", item.id)}
              >
                <X size={15} /> Cancel download
              </button>
            )}
            <button
              className="danger"
              popoverTarget={menuId}
              popoverTargetAction="hide"
              onClick={() => onRemove(item)}
            >
              <Trash2 size={15} /> Remove from list
            </button>
          </div>
        </div>
      </div>
      {editingSchedule && (
        <div className="row-schedule" role="group" aria-label={`Schedule ${item.fileName}`}>
          <input
            type="datetime-local"
            value={scheduleDraft}
            onChange={(event) => setScheduleDraft(event.target.value)}
            aria-label="Scheduled start time"
          />
          <button
            type="button"
            className="secondary-button"
            disabled={!scheduleDraft}
            onClick={async () => {
              const when = new Date(scheduleDraft);
              if (Number.isNaN(when.getTime())) return;
              if (await command("schedule_download", item.id, { scheduledFor: when.toISOString() })) {
                setEditingSchedule(false);
              }
            }}
          >
            Set schedule
          </button>
          {item.scheduledFor && (
            <button
              type="button"
              className="ghost-button"
              onClick={async () => {
                if (await command("schedule_download", item.id, { scheduledFor: null })) {
                  setEditingSchedule(false);
                }
              }}
            >
              Start now
            </button>
          )}
          <button type="button" className="ghost-button" onClick={() => setEditingSchedule(false)}>
            Cancel
          </button>
        </div>
      )}
      {item.archiveExtraction && (
        <div className="archive-extraction-note" role="status">
          {item.archiveExtraction.state === "extracting" && "Extracting ZIP safely into its own folder…"}
          {item.archiveExtraction.state === "complete" && `Extracted ${item.archiveExtraction.files ?? 0} files beside the original ZIP: ${item.archiveExtraction.directory ?? ""}`}
          {item.archiveExtraction.state === "failed" && `ZIP extraction failed: ${item.archiveExtraction.message ?? "Please try again."}`}
        </div>
      )}
      {/* Kept mounted so the lanes can fan out and fold back; inert keeps the folded panel out of the tab order. */}
      {editingLimit && (
        <div className="row-schedule" role="group" aria-label={`Speed limit for ${item.fileName}`}>
          <label>KiB/s (0 = unlimited) <input type="number" min={0} max={1_000_000} step={1} value={limitDraft} onChange={(event) => setLimitDraft(Number(event.target.value))} /></label>
          <button type="button" className="secondary-button" disabled={!Number.isFinite(limitDraft) || limitDraft < 0} onClick={async () => {
            if (await command("set_download_speed_limit", item.id, { speedLimitBps: Math.round(limitDraft * 1024) })) setEditingLimit(false);
          }}>Apply</button>
          <button type="button" className="ghost-button" onClick={() => setEditingLimit(false)}>Cancel</button>
        </div>
      )}
      {editingSource && (
        <div className="row-schedule" role="group" aria-label={`Update download link for ${item.fileName}`}>
          <label>New file URL (HTTP, HTTPS, FTP, FTPS, FTPES, SFTP)
            <input type="url" value={sourceDraft} onChange={e => setSourceDraft(e.target.value)} />
          </label>
          <label>
            <input type="checkbox" checked={reuseVerifiedParts} disabled={!item.expectedSha256} onChange={e => setReuseVerifiedParts(e.target.checked)} />
            Attempt to reuse downloaded bytes using the trusted expected SHA-256
          </label>
          <span>{reuseVerifiedParts
            ? "On resume, Fetchrail checks saved range hashes and the new file size. It verifies the complete SHA-256 before publishing; incompatible parts are preserved separately and downloaded again."
            : "The previous partial file is preserved in recovery storage. The new link starts from the beginning."}</span>
          {!item.expectedSha256 && <span>Verified recovery requires an expected SHA-256 supplied when the download was created. Matching ETags alone are not enough.</span>}
          <button className="secondary-button" disabled={!directDownloadScheme(sourceDraft)} onClick={async () => {
            if (await command("replace_download_source", item.id, { source: sourceDraft, reuseVerifiedParts })) setEditingSource(false);
          }}>Save link</button>
          <button className="ghost-button" onClick={() => setEditingSource(false)}>Cancel</button>
        </div>
      )}
      <div className="connections" id={panelId} inert={!expanded}>
        <div>
          <div className="connections-body">
            <div className="connections-head">
              <span className="overline">Connections</span>
              <span>{summary}</span>
            </div>
            {split && (
              <>
                <Strands parts={parts} className={item.status === "merging" ? "map merged" : "map"} />
                {item.totalBytes != null && (
                  <div className="axis mono">
                    <span>0</span>
                    <span>{formatBytes(item.totalBytes / 2, true)}</span>
                    <span>{formatBytes(item.totalBytes, true)}</span>
                  </div>
                )}
                <div className="lanes">
                  {parts.map((part, index) => (
                    <div key={index} className="lane" style={{ "--i": index } as CSSProperties}>
                      <span className="mono">{String(index + 1).padStart(2, "0")}</span>
                      <span className="mono range">
                        {part.start ? formatBytes(part.start, true) : "0"} –{" "}
                        {part.length != null ? formatBytes(part.start + part.length, true) : "end"}
                      </span>
                      <Strands parts={[part]} className="thin" />
                      <span className="mono percent">
                        {part.length ? Math.floor(part.fraction * 100) + "%" : formatBytes(part.downloaded)}
                      </span>
                      <span className={"note " + part.state}>{partNote(part)}</span>
                    </div>
                  ))}
                </div>
              </>
            )}
            <dl className="details">
              <dt>From</dt>
              <dd className="mono" title={item.url}>{item.url}</dd>
              <dt>To</dt>
              <dd className="mono" title={item.destination}>{item.destination}</dd>
              <dt>Queue</dt>
              <dd>{item.queue} · Added {formatDateTime(item.createdAt)}</dd>
              <dt>Speed limit</dt>
              <dd>{item.speedLimitBps ? formatSpeed(item.speedLimitBps) : "Unlimited"}</dd>
              {!!item.mirrorCount && item.mirrorCount > 1 && <>
                <dt>Mirror sources</dt>
                <dd>{item.mirrorStatus?.filter(source => source.ready).length ?? 1} of {item.mirrorCount} eligible · SHA-256 required</dd>
              </>}
            </dl>
            {!!item.mirrorStatus?.length && <div className="mirror-diagnostics" aria-label="Mirror transfer diagnostics">
              {item.mirrorStatus.map(source => <div key={source.source}>
                <strong>Source {source.source}</strong>
                <span>{source.ready ? "Verified range support" : (source.reason ?? "Not eligible").replace(/_/g, " ")}</span>
                <small className="mono">{source.attempts} requests · {source.failures} failed</small>
              </div>)}
            </div>}
            {expanded && <DownloadHealth id={item.id} />}
          </div>
        </div>
      </div>
    </article>
  );
}

// The theme and accent pickers, shared by Settings and by setup.
function LookFields({ look, onChange }: { look: Appearance; onChange: (look: Partial<Appearance>) => void }) {
  return (
    <div className="looks">
      <fieldset className="choice-field">
        <legend>Theme</legend>
        <div className="theme-cards">
          {(["dark", "light"] as Theme[]).map((theme) => (
            <label key={theme} className="look-card">
              <input type="radio" name="theme" checked={look.theme === theme} onChange={() => onChange({ theme })} />
              <span className={"theme-preview " + theme} aria-hidden="true">
                <span><i /><i /><i /></span>
                {[62, 34, 81].map((width) => (
                  <span key={width}><i /><i /><i style={{ "--w": width + "%" } as CSSProperties} /></span>
                ))}
              </span>
              <span className="look-name">
                {theme === "dark" ? <Moon size={15} /> : <Sun size={15} />}
                {theme === "dark" ? "Dark" : "Light"}
              </span>
              <span className="tick" aria-hidden="true"><Check size={13} /></span>
            </label>
          ))}
        </div>
      </fieldset>
      <AccentPicker accent={look.accent} theme={look.theme} onChange={(accent) => onChange({ accent })} />
    </div>
  );
}

type EyeDropperWindow = { EyeDropper?: new () => { open: () => Promise<{ sRGBHex: string }> } };
const EyeDropper = (window as unknown as EyeDropperWindow).EyeDropper;
const presetSpots = Object.entries(PRESETS).map(([name, hex]) => ({ name: name[0].toUpperCase() + name.slice(1), ...accentSpot(hex) }));
const unit = (value: number) => Math.min(1, Math.max(0, value));

// Any color, picked on a field of hue across and vibrance down. The app is its own preview: it
// recolors as the thumb moves, and the color is saved once the thumb settles.
function AccentPicker({ accent, theme, onChange }: { accent: Accent; theme: Theme; onChange: (accent: Accent) => void }) {
  const [spot, setSpot] = useState(() => accentSpot(accent));
  const [dragging, setDragging] = useState<"" | "pressed" | "moving">("");
  const [draft, setDraft] = useState<string | null>(null);
  // A color asked for by hex or from the screen, which may be shown brighter or darker.
  const [asked, setAsked] = useState<string | null>(null);
  const latest = useRef(spot);
  const saved = useRef(accent);
  const pending = useRef<string | null>(null);
  const timer = useRef(0);
  const box = useRef<DOMRect | null>(null);
  const thumb = useRef<HTMLButtonElement>(null);
  const report = useRef(onChange);
  report.current = onChange;
  const ring = useRef(0);
  const colors = useMemo(() => accentColors(spot, theme), [spot, theme]);
  const field = useMemo(() => accentField(theme), [theme]);
  const swatches = useMemo(() => presetSpots.map((preset) => accentColors(preset, theme)["--accent"]), [theme]);
  const match = presetSpots.findIndex((preset) => Math.abs(preset.x - spot.x) < 0.004 && Math.abs(preset.v - spot.v) < 0.01);
  if (match >= 0) ring.current = match;
  const shown = colors["--accent"].toUpperCase();

  useLayoutEffect(() => paintAccent(spot, theme), [spot, theme]);
  useEffect(() => {
    if (accent === saved.current) return;
    saved.current = accent;
    move(accentSpot(accent));
    setAsked(null);
  }, [accent]);
  // A change made just before Settings closes is still saved.
  useEffect(() => flush, []);

  function move(next: AccentSpot) {
    latest.current = next;
    setSpot(next);
  }

  function flush() {
    window.clearTimeout(timer.current);
    if (pending.current === null) return;
    saved.current = pending.current;
    report.current(pending.current);
    pending.current = null;
  }

  function save(next: AccentSpot, wait = 0) {
    const hex = accentHex(next);
    pending.current = hex === saved.current ? null : hex;
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(flush, wait);
  }

  function pointAt(event: React.PointerEvent) {
    const { left, top, width, height } = box.current!;
    return { x: unit((event.clientX - left) / width), v: 1 - unit((event.clientY - top) / height) };
  }

  function press(event: React.PointerEvent<HTMLDivElement>) {
    if (event.button !== 0) return;
    event.currentTarget.setPointerCapture(event.pointerId);
    box.current = event.currentTarget.getBoundingClientRect();
    // A press springs the thumb over; only moving makes it follow the pointer closely.
    setDragging("pressed");
    setAsked(null);
    move(pointAt(event));
  }

  function follow(event: React.PointerEvent<HTMLDivElement>) {
    if (!dragging) return;
    setDragging("moving");
    move(pointAt(event));
  }

  function release() {
    if (!dragging) return;
    setDragging("");
    save(latest.current);
    // Arrow keys fine-tune next; focusing on press would lose to the browser's own mousedown focus.
    thumb.current?.focus({ preventScroll: true });
  }

  function nudge(event: React.KeyboardEvent) {
    const step = event.shiftKey ? 0.05 : 0.01;
    const arrow = ({ ArrowLeft: [-step, 0], ArrowRight: [step, 0], ArrowUp: [0, step], ArrowDown: [0, -step] } as Record<string, number[]>)[event.key];
    if (!arrow) return;
    event.preventDefault();
    const next = { x: unit(latest.current.x + arrow[0]), v: unit(latest.current.v + arrow[1]) };
    move(next);
    setAsked(null);
    save(next, 400);
  }

  function type(event: ChangeEvent<HTMLInputElement>) {
    const text = event.target.value, next = spotOf(text, theme, latest.current.x);
    setDraft(text);
    if (!next) return;
    move(next);
    setAsked(text);
    save(next, 400);
  }

  async function sample() {
    try {
      const { sRGBHex } = await new EyeDropper!().open();
      const next = spotOf(sRGBHex, theme, latest.current.x);
      if (!next) return;
      move(next);
      setAsked(sRGBHex);
      save(next);
    } catch {
      // Closed with Escape.
    }
  }

  return (
    <fieldset className="choice-field">
      <legend>
        Accent
        <small>{match >= 0 ? presetSpots[match].name : "Custom"} · <span className="mono">{shown}</span></small>
      </legend>
      <div className={"accent-picker " + dragging}>
        <div className="accent-tools">
          <div className="accent-presets" role="group" aria-label="Presets">
            <span className="accent-ring" style={{ transform: `translateX(${ring.current * 50}px)`, opacity: match < 0 ? 0 : 1 }} aria-hidden="true" />
            {presetSpots.map((preset, index) => (
              <button
                key={preset.name}
                type="button"
                className="accent-preset"
                title={preset.name}
                aria-label={preset.name}
                aria-pressed={index === match}
                onClick={() => {
                  move(preset);
                  setAsked(null);
                  save(preset);
                }}
              >
                <span style={{ background: swatches[index] }} />
              </button>
            ))}
          </div>
          <input
            className="mono accent-hex"
            aria-label="Hex color"
            value={draft ?? shown}
            onChange={type}
            onBlur={() => setDraft(null)}
            onKeyDown={(event) => {
              // Enter would otherwise submit the form around the picker.
              if (event.key === "Enter") {
                event.preventDefault();
                event.currentTarget.blur();
              }
            }}
            maxLength={7}
            spellCheck={false}
            autoComplete="off"
          />
          {EyeDropper && (
            <button type="button" className="secondary-button accent-sample" title="Pick from screen" aria-label="Pick a color from the screen" onClick={sample}>
              <Pipette size={16} />
            </button>
          )}
        </div>
        <div className="accent-field" style={{ background: field }} onPointerDown={press} onPointerMove={follow} onPointerUp={release} onPointerCancel={release}>
          <div className="accent-thumb" style={{ transform: `translate(${spot.x * 100}%, ${(1 - spot.v) * 100}%)` }}>
            <button ref={thumb} type="button" aria-label={`Accent ${shown}, vibrance ${Math.round(spot.v * 100)}%. Arrow keys move it.`} onKeyDown={nudge} />
            <span className="accent-loupe mono" aria-hidden="true"><i />{shown}</span>
          </div>
        </div>
        <p className="accent-note">
          {asked !== null && distance(asked, shown) > 0.02 ? (
            <><Info size={14} />Shown as {shown} so text stays readable</>
          ) : (
            "Drag across for hue and down for softer; arrow keys fine-tune"
          )}
        </p>
      </div>
    </fieldset>
  );
}

function SettingsPage({
  settings,
  draft,
  queues,
  busy,
  version,
  update,
  samples,
  interfaceScale,
  section,
  performanceView,
  onPerformanceView,
  organizing,
  onOrganizing,
  onChange,
  onSave,
  onRestart,
  onAppearance,
  onAnalytics,
  onCreateQueue,
  onDeleteQueue,
  onToggleQueue,
  onScheduleQueue,
  onWeeklyQueue,
  onReviewAutomation,
}: {
  settings: DownloadSettings;
  // The saved settings with the unsaved changes on top.
  draft: DownloadSettings;
  queues: QueueRecord[];
  busy: boolean;
  version: string;
  update: UpdateStatus;
  samples: number[];
  interfaceScale: ReturnType<typeof useInterfaceScale>;
  section: SettingsSection;
  performanceView: PerformanceView;
  onPerformanceView: (view: PerformanceView) => void;
  organizing: "sort" | "flatten" | null;
  onOrganizing: (mode: "sort" | "flatten" | null) => void;
  onChange: (change: Partial<DownloadSettings>) => void;
  onSave: () => void;
  onRestart: () => void;
  onAppearance: (look: Partial<Appearance>) => Promise<void>;
  onAnalytics: (enabled: boolean) => Promise<void>;
  onCreateQueue: (name: string) => Promise<boolean>;
  onDeleteQueue: (name: string) => Promise<boolean>;
  onToggleQueue: (name: string, paused: boolean) => Promise<boolean>;
  onScheduleQueue: (name: string, startsAt: string | null, stopsAt: string | null) => Promise<boolean>;
  onWeeklyQueue: (name: string, weeklyWindows: WeeklyWindow[]) => Promise<boolean>;
  onReviewAutomation: (suggestion: AutomationPending) => void;
}) {
  const capabilities = usePlatformCapabilities();
  const [queueName, setQueueName] = useState("");
  const [openingExtension, setOpeningExtension] = useState(false);
  const [extensionError, setExtensionError] = useState<string | null>(null);
  const [integrationNote, setIntegrationNote] = useState<string | null>(null);
  const [organizeNote, setOrganizeNote] = useState<string | null>(null);
  const [organizeError, setOrganizeError] = useState<string | null>(null);
  const folderSettingsChanged = draft.defaultDownloadDir !== settings.defaultDownloadDir
    || draft.sortIntoCategoryFolders !== settings.sortIntoCategoryFolders
    || JSON.stringify(draft.categories) !== JSON.stringify(settings.categories);
  const parts = Math.min(32, Math.max(1, draft.connectionsPerDownload || 1));
  const files = Math.min(12, Math.max(1, draft.maxConcurrentDownloads || 1));
  // The queue timeline starts at the moment the settings were opened.
  const [now] = useState(() => Date.now());
  // One category's endings are open for editing at a time.
  const [openCategory, setOpenCategory] = useState<number | null>(null);
  const endingOwners = useMemo(() => {
    const owners = new Map<string, number[]>();
    draft.categories.forEach((category, index) =>
      category.extensions.forEach((ending) => {
        const list = owners.get(ending) ?? [];
        if (!list.includes(index)) owners.set(ending, [...list, index]);
      }),
    );
    return owners;
  }, [draft.categories]);

  async function organizeExisting(mode: "sort" | "flatten") {
    if (folderSettingsChanged) {
      setOrganizeError("Save your folder and category settings before organizing existing files.");
      return;
    }
    onOrganizing(mode);
    setOrganizeNote(null);
    setOrganizeError(null);
    try {
      const report = await invoke<OrganizeReport>("organize_existing_downloads", { mode });
      const noun = report.moved === 1 ? "file" : "files";
      setOrganizeNote(`Moved ${report.moved} ${noun}. ${report.renamed ? `${report.renamed} renamed to avoid overwriting files. ` : ""}${report.foldersRemoved ? `${report.foldersRemoved} empty category folders removed. ` : ""}${report.skipped} skipped.`);
      if (report.failed) {
        setOrganizeError(`${report.failed} files could not be moved. ${report.errors.join(" · ")}`);
      }
    } catch (error) {
      setOrganizeError(String(error));
    } finally {
      onOrganizing(null);
    }
  }

  // The Browser page leads with the companion for the default browser; the other stays one click away.
  const [defaultBrowser, setDefaultBrowser] = useState<"chromium" | "firefox" | null | undefined>(undefined);
  const [otherBrowsers, setOtherBrowsers] = useState(false);
  useEffect(() => {
    if (section !== "browser" || defaultBrowser !== undefined) return;
    invoke<string | null>("default_browser")
      .then((browser) => setDefaultBrowser(browser === "firefox" || browser === "chromium" ? browser : null))
      .catch(() => setDefaultBrowser(null));
  }, [section, defaultBrowser]);
  // Any browser that is not Firefox can use the Chromium companion.
  const family = defaultBrowser ?? "chromium";
  const companions: ("chromium" | "firefox")[] = otherBrowsers ? ["chromium", "firefox"] : [family];

  async function openExtension(where: "chrome-store" | "firefox-store" | "chromium" | "firefox") {
    setOpeningExtension(true);
    setExtensionError(null);
    try {
      if (where === "chrome-store") await invoke("open_browser_extension_store", { browser: "chromium" });
      else if (where === "firefox-store") await invoke("open_browser_extension_store", { browser: "firefox" });
      else await invoke("open_browser_extension_folder", { browser: where });
    } catch (error) {
      setExtensionError(String(error));
    } finally {
      setOpeningExtension(false);
    }
  }

  async function chooseDefaultDirectory() {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") onChange({ defaultDownloadDir: selected });
  }

  return (
    <form
      className="settings form"
      id="settings-form"
      onSubmit={(event) => {
        event.preventDefault();
        onSave();
      }}
    >
      {/* Keyed by section, so each one rises in when it is opened. */}
      <div className="settings-panel" id="settings-panel" role="tabpanel" aria-labelledby={"settings-tab-" + section} key={section}>
        {section === "performance" && <PerformancePage settings={settings} draft={draft} onChange={onChange} view={performanceView} onViewChange={onPerformanceView} />}
        {section === "privacy" && <PrivacySettings settings={settings} onChoice={onAnalytics} />}
        {section === "general" && (
          <section aria-labelledby="general-settings-title">
            <PageHead id="general-settings-title" icon={Settings2} title="General">
              How Fetchrail looks, starts and keeps itself up to date.
            </PageHead>
            <div className="board">
              <section className="card major rise d1" aria-labelledby="appearance-settings-title">
                <div className="card-head">
                  <h2 id="appearance-settings-title">Appearance</h2>
                  <p>Applies right away, to the app and the browser companion.</p>
                </div>
                {/* The look applies at once, so it is never one of the unsaved changes. */}
                <LookFields look={draft} onChange={(look) => void onAppearance(look)} />
                {/* Kept on this computer only: the right size depends on the screen. */}
                <fieldset className="choice-field">
                  <legend>
                    Interface size
                    <small>
                      {interfaceScale.choice
                        ? "Ctrl+0 returns to automatic"
                        : `Automatic: ${Math.round(interfaceScale.automatic * 100)}% for this screen`}
                    </small>
                  </legend>
                  <div className="choices">
                    {INTERFACE_SCALES.map((size) => (
                      <label key={size} className="choice">
                        <input
                          type="radio"
                          name="interface-scale"
                          checked={interfaceScale.choice === size}
                          onChange={() => interfaceScale.choose(size)}
                        />
                        {size ? `${Math.round(size * 100)}%` : "Automatic"}
                      </label>
                    ))}
                  </div>
                </fieldset>
              </section>

              <div className="card-stack minor">
                <section className="card rise d2" aria-labelledby="background-settings-title">
                  <div className="card-head">
                    <h2 id="background-settings-title">Background behavior</h2>
                    <p>Keep scheduled downloads available with less interruption.</p>
                  </div>
                  <div className="rows">
                    <label>
                      <span className="tile" aria-hidden="true"><Power size={18} /></span>
                      <span className="grow">
                        <strong>Launch when you sign in</strong>
                        <small>{capabilities?.startup.reason ?? "Checking desktop startup support…"}</small>
                      </span>
                      <input
                        className="switch"
                        type="checkbox"
                        checked={draft.launchOnStart}
                        disabled={!capabilities?.startup.available}
                        onChange={(event) => onChange({ launchOnStart: event.target.checked })}
                      />
                    </label>
                    <label>
                      <span className="tile" aria-hidden="true"><PanelBottom size={18} /></span>
                      <span className="grow">
                        <strong>Minimize to tray on close</strong>
                        <small>{capabilities?.tray.available ? "Keep downloads and schedules running when the window closes." : "Close minimizes to the taskbar when the desktop has no usable tray."}</small>
                      </span>
                      <input
                        className="switch"
                        type="checkbox"
                        checked={draft.minimizeToTray}
                        onChange={(event) => onChange({ minimizeToTray: event.target.checked })}
                      />
                    </label>
                    <label>
                      <span className="tile" aria-hidden="true"><ClipboardPaste size={18} /></span>
                      <span className="grow">
                        <strong>Suggest links copied to clipboard</strong>
                        <small>Off by default. Only checks for download links and asks before adding. Never saves or uploads clipboard history. Linux requires wl-paste (Wayland) or xclip (X11).</small>
                      </span>
                      <input
                        className="switch"
                        type="checkbox"
                        checked={draft.clipboardMonitoring}
                        onChange={(event) => onChange({ clipboardMonitoring: event.target.checked })}
                      />
                    </label>
                    <label>
                      <span className="tile" aria-hidden="true"><RotateCw size={18} /></span>
                      <span className="grow">
                        <strong>Install updates automatically</strong>
                        <small>New versions are downloaded in the background and start with the next launch.</small>
                      </span>
                      <input
                        className="switch"
                        type="checkbox"
                        checked={draft.autoUpdate}
                        disabled={update.state === "unmanaged"}
                        onChange={(event) => onChange({ autoUpdate: event.target.checked })}
                      />
                    </label>
                  </div>
                </section>

                <section className="card version-card rise d3" aria-label="Version and updates">
                  <div className="update-row">
                    <Logo size={40} />
                    <div className="grow">
                      <strong>Fetchrail {version}</strong>
                      <small role="status">{updateNote(update)}</small>
                    </div>
                    {update.state === "ready" ? (
                      <button type="button" className="primary-button" onClick={onRestart}>
                        <RotateCw size={16} /> Restart to update
                      </button>
                    ) : (
                      <button
                        type="button"
                        className="secondary-button"
                        disabled={["unmanaged", "checking", "downloading"].includes(update.state)}
                        onClick={() => void invoke("check_for_update")}
                      >
                        <RotateCw size={16} className={update.state === "checking" ? "spin" : undefined} /> Check for updates
                      </button>
                    )}
                  </div>
                </section>
              </div>
            </div>
          </section>
        )}

        {section === "downloads" && (
          <section aria-labelledby="download-settings-title">
            <PageHead id="download-settings-title" icon={Download} title="Downloads">
              Where files land and how many connections Fetchrail opens.
            </PageHead>
            <div className="board">
              <div className="card-stack major">
                <section className="card rise d1" aria-labelledby="connection-settings-title">
                  <div className="card-head">
                    <h2 id="connection-settings-title">Connections</h2>
                    <p>Each file is split into parts that download side by side, then join into one file.</p>
                  </div>
                  <div className="setting-grid">
                    <Stepper
                      label="Simultaneous downloads"
                      min={1}
                      max={12}
                      value={draft.maxConcurrentDownloads}
                      onChange={(value) => onChange({ maxConcurrentDownloads: value })}
                    />
                    <Stepper
                      label="Connections per download"
                      min={1}
                      max={32}
                      value={draft.connectionsPerDownload}
                      onChange={(value) => onChange({ connectionsPerDownload: value })}
                    />
                    <Stepper
                      label="Minimum part size (MiB)"
                      min={1}
                      max={128}
                      value={draft.minSegmentSizeMb}
                      onChange={(value) => onChange({ minSegmentSizeMb: value })}
                    />
                  </div>
                  <div>
                    {/* Not keyed by its size: strands that stay keep still, and only the new ones grow in. */}
                    <div className="load-preview" aria-hidden="true">
                      {Array.from({ length: files }, (_, file) => (
                        <div key={file} className="strands preview">
                          {Array.from({ length: parts }, (_, index) => <span key={index} />)}
                        </div>
                      ))}
                    </div>
                    <p className="load-note">
                      <b className="mono">{files}</b> at once, <b className="mono">{parts}</b> {parts === 1 ? "connection" : "connections"} each:
                      up to <b className="mono">{Math.min(64, files * parts)}</b> active HTTP requests, with a shared per-server limit of <b className="mono">{draft.maxRequestsPerOrigin ?? 32}</b>.
                    </p>
                    <p className="hint">A server that cannot send parts of a file gets a single connection.</p>
                  </div>
                </section>

                <section className="card rise d2" aria-labelledby="file-settings-title">
                  <div className="card-head">
                    <h2 id="file-settings-title">Files</h2>
                    <p>Where new downloads are saved, and what happens to a file when you remove its download.</p>
                  </div>
                  <label>
                    Default download folder
                    <div className="path-input">
                      <input
                        value={draft.defaultDownloadDir}
                        onChange={(e) => onChange({ defaultDownloadDir: e.target.value })}
                      />
                      <button type="button" className="secondary-button" onClick={chooseDefaultDirectory}>
                        <FolderOpen size={16} /> Browse
                      </button>
                    </div>
                  </label>
                  <fieldset className="choice-field">
                    <legend>
                      Removing a download from the list
                      <small>
                        {draft.deleteFilesOnRemove == null
                          ? "Asks what to do with its file"
                          : draft.deleteFilesOnRemove
                            ? "Deletes its file too, without asking"
                            : "Leaves its file on disk, without asking"}
                      </small>
                    </legend>
                    <div className="choices">
                      {([[null, "Ask each time"], [false, "Keep the file"], [true, "Delete the file"]] as const).map(([choice, label]) => (
                        <label key={label} className="choice">
                          <input
                            type="radio"
                            name="remove-files"
                            checked={(draft.deleteFilesOnRemove ?? null) === choice}
                            onChange={() => onChange({ deleteFilesOnRemove: choice })}
                          />
                          {label}
                        </label>
                      ))}
                    </div>
                  </fieldset>
                  <label className="switch-label" style={{ marginTop: 12 }}>
                    <span>
                      <strong>Automatically extract new ZIP downloads</strong>
                      <small>Off by default. Only future completed ZIP files; keeps each original archive and creates a separate folder. Files with unsafe paths or excessive expansion are rejected.</small>
                    </span>
                    <input className="switch" type="checkbox" checked={draft.autoExtractZip === true} onChange={event => onChange({ autoExtractZip: event.target.checked })} />
                  </label>
                  {capabilities?.os === "windows" && (
                    <div className="windows-check">
                      <div className="windows-check-row">
                        <label className="check">
                          <input
                            type="checkbox"
                            checked={draft.windowsAttachmentCheck !== false}
                            onChange={(event) => onChange({ windowsAttachmentCheck: event.target.checked })}
                          />
                          Check downloads with Windows security (recommended)
                        </label>
                        <details className="windows-check-info">
                          <summary aria-label="About Windows download security checks" title="About Windows download security checks"><Info size={16} /></summary>
                          <p>Windows can run antivirus and attachment-policy checks before saving. On this computer, ~20 GB files took 14–25 seconds to finalize in tests, including verification and publishing. Checks may take longer; there is no fixed maximum. Turning this off skips Windows attachment approval. SHA-256 and Internet-origin marking stay on, and Defender real-time protection is unchanged.</p>
                        </details>
                      </div>
                      {draft.windowsAttachmentCheck === false && (
                        <p className="windows-check-warning" role="alert">Windows will no longer be asked to approve downloaded files before Fetchrail completes them. Unsafe files may reach your downloads folder.</p>
                      )}
                    </div>
                  )}
                </section>
              </div>

              <section className="card minor rise d2" aria-labelledby="limit-settings-title">
                <div className="card-head split tight">
                  <div>
                    <h2 id="limit-settings-title">Speed limit</h2>
                    <p>Shared by every file and connection; applies when saved.</p>
                  </div>
                  <strong className="limit-readout mono">{draft.speedLimitBps > 0 ? formatSpeed(draft.speedLimitBps) : "Unlimited"}</strong>
                </div>
                <LimitGraph samples={samples} limit={draft.speedLimitBps} />
                <div className="choices" role="group" aria-label="Speed limit presets">
                  {[0, 1, 5, 10].map((megabytes) => (
                    <button
                      key={megabytes}
                      type="button"
                      className="choice"
                      aria-pressed={draft.speedLimitBps === megabytes * 1024 * 1024}
                      onClick={() => onChange({ speedLimitBps: megabytes * 1024 * 1024 })}
                    >
                      {megabytes ? `${megabytes} MiB/s` : "Unlimited"}
                    </button>
                  ))}
                </div>
                <label>
                  Total speed limit (KiB/s)
                  <input type="number" min={0} max={1_000_000} step={1} value={draft.speedLimitBps / 1024} onChange={(event) => onChange({ speedLimitBps: Math.round(Number(event.target.value) * 1024) })} />
                  <small>0 = unlimited.</small>
                </label>
              </section>
              <section className="card minor rise d3" aria-labelledby="network-settings-title">
                <div className="card-head">
                  <h2 id="network-settings-title">Network routing</h2>
                  <p>Control requests to individual websites and optional desktop HTTP proxy routing.</p>
                </div>
                <label>
                  Maximum simultaneous HTTP requests per website
                  <input type="number" min={1} max={32} step={1}
                    value={draft.maxRequestsPerOrigin}
                    onChange={event => onChange({ maxRequestsPerOrigin: Number(event.target.value) })} />
                  <small>1–32. Applies immediately across downloads. Servers' Retry-After limits remain in effect.</small>
                </label>
                <div className="setting-grid">
                  <label>
                    HTTP/HTTPS downloads proxy
                    <select value={draft.networkProxy?.mode ?? "none"}
                      onChange={event => onChange({ networkProxy: { ...(draft.networkProxy ?? { host: "", port: 0 }), mode: event.target.value as "none" | "http" | "socks5" } })}>
                      <option value="none">System/default routing</option>
                      <option value="http">HTTP proxy</option>
                      <option value="socks5">SOCKS5 (remote DNS)</option>
                    </select>
                  </label>
                  <label>
                    Proxy host
                    <input type="text" spellCheck={false} autoComplete="off" placeholder="proxy.example.com"
                      disabled={!draft.networkProxy || draft.networkProxy.mode === "none"}
                      value={draft.networkProxy?.host ?? ""}
                      onChange={event => onChange({ networkProxy: { ...(draft.networkProxy ?? { mode: "none", port: 0 }), host: event.target.value } })} />
                  </label>
                  <label>
                    Proxy port
                    <input type="number" min={1} max={65535} step={1}
                      disabled={!draft.networkProxy || draft.networkProxy.mode === "none"}
                      value={draft.networkProxy?.port ?? 0}
                      onChange={event => onChange({ networkProxy: { ...(draft.networkProxy ?? { mode: "none", host: "" }), port: Number(event.target.value) } })} />
                  </label>
                </div>
                <p className="hint">Proxy changes take effect only after a complete application restart; until then, downloads still use the previously active network route. No automatic direct fallback occurs when a selected proxy fails. Authenticated proxies are not supported. FTP/SFTP and torrents have separate transport/proxy settings; this is not a VPN kill switch.</p>
              </section>
            </div>
          </section>
        )}

        {section === "queues" && (
          <section aria-labelledby="queue-settings-title">
            <PageHead
              id="queue-settings-title"
              icon={CalendarClock}
              title="Queues"
              actions={
                <div className="queue-create">
                  <input
                    value={queueName}
                    onChange={(event) => setQueueName(event.target.value)}
                    placeholder="New queue name"
                    aria-label="New queue name"
                    maxLength={48}
                  />
                  <button
                    type="button"
                    className="secondary-button"
                    disabled={busy || !queueName.trim()}
                    onClick={async () => {
                      if (await onCreateQueue(queueName.trim())) setQueueName("");
                    }}
                  >
                    <Plus size={16} /> Add queue
                  </button>
                </div>
              }
            >
              Schedules start and stop a queue's transfers automatically, in your local time, while Fetchrail runs.
            </PageHead>
            <section className="card rise d1" aria-label="Queue schedules">
              <div>
                <div className="queue-settings-item axis" aria-hidden="true">
                  <span className="overline">Queue</span>
                  <div className="mono"><span>Now</span><span>+6 h</span><span>+12 h</span><span>+18 h</span><span>+24 h</span></div>
                  <span />
                </div>
                {queues.map((queue) => {
                  const span = queue.weeklyWindows?.length ? null : scheduleWindow(queue, now);
                  const scheduled = queue.startsAt || queue.stopsAt;
                  return (
                    <div className="queue-settings-item" key={queue.name}>
                      <div className="grow">
                        <strong>{queue.name}</strong>
                        <small>{queueWaitNote(queue) || (queue.stopsAt ? `Runs until ${formatDateTime(queue.stopsAt)}` : "Ready to start downloads")}</small>
                      </div>
                      <div className="queue-plan">
                        <div className={queue.paused ? "queue-track paused" : "queue-track"} aria-hidden="true">
                          {!!queue.weeklyWindows?.length && <span className="queue-track-weekly">Recurring weekly hours</span>}
                          {span && (
                            <i className={scheduled ? "" : "open"} style={{ left: span.left + "%", width: span.width + "%" }}>
                              {scheduled ? scheduleLabel(queue) : "No schedule"}
                            </i>
                          )}
                        </div>
                        <QueueSchedule key={`${queue.name}:${queue.startsAt}:${queue.stopsAt}`} queue={queue} busy={busy} save={onScheduleQueue} />
                        <WeeklySchedule key={`${queue.name}:${JSON.stringify(queue.weeklyWindows)}`} queue={queue} busy={busy} save={onWeeklyQueue} />
                      </div>
                      <div className="queue-controls">
                        <label className="switch-label">
                          {queue.paused ? "Paused" : "Active"}
                          <input
                            className="switch"
                            type="checkbox"
                            checked={!queue.paused}
                            disabled={busy}
                            onChange={(event) => void onToggleQueue(queue.name, !event.target.checked)}
                          />
                        </label>
                        <button
                          type="button"
                          className="icon-button"
                          disabled={busy || queue.name.toLowerCase() === "default"}
                          onClick={() => void onDeleteQueue(queue.name)}
                          aria-label={`Delete ${queue.name} queue`}
                          title={queue.name.toLowerCase() === "default" ? "The Default queue cannot be deleted" : "Delete queue"}
                        >
                          <Trash2 size={16} />
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
              <p className="hint">Adding, pausing, scheduling and deleting a queue apply right away. The Default queue cannot be deleted.</p>
            </section>
          </section>
        )}

        {section === "automation" && <AutomationPage queues={queues.map(queue => queue.name)} onReview={onReviewAutomation} />}

        {section === "categories" && (
          <section aria-labelledby="category-settings-title">
            <PageHead id="category-settings-title" icon={FolderOpen} title="File categories">
              Sort downloads into folders by their file ending, and tidy up files you already have.
            </PageHead>
            <div className="card-stack">
              <section className="card rise d1" aria-labelledby="category-rules-title">
                {/* The switch sits on the rules it turns on and off, instead of in a card of its own. */}
                <div className="card-head split">
                  <div>
                    <h2 id="category-rules-title">Rules</h2>
                    <p>
                      A file goes to the first category that lists its ending. A folder name is a folder inside your default
                      download folder; a full path is used as it is.
                    </p>
                  </div>
                  <label className="switch-label sort-switch">
                    <ListChecks size={16} aria-hidden="true" />
                    Automatically sort new downloads
                    <input
                      className="switch"
                      type="checkbox"
                      checked={draft.sortIntoCategoryFolders}
                      onChange={(event) => onChange({ sortIntoCategoryFolders: event.target.checked })}
                    />
                  </label>
                </div>
                {!draft.sortIntoCategoryFolders && (
                  <p className="hint sort-off">
                    Sorting is off: new downloads go straight to your default download folder. Folders you choose for a
                    download still apply, and the rules below are still used to organize existing files.
                  </p>
                )}
                <div className="categories">
                  <div className="category overline" aria-hidden="true">
                    <span>Category</span>
                    <span>File endings</span>
                    <span />
                    <span>Folder</span>
                  </div>
                  {draft.categories.map((category, index) => (
                    <CategoryRule
                      key={index}
                      category={category}
                      index={index}
                      expanded={openCategory === index}
                      owners={endingOwners}
                      names={draft.categories.map((entry) => entry.name)}
                      onToggle={() => setOpenCategory(openCategory === index ? null : index)}
                      onChange={(patch) =>
                        onChange({ categories: draft.categories.map((entry, at) => (at === index ? { ...entry, ...patch } : entry)) })
                      }
                      onRemove={() => {
                        onChange({ categories: draft.categories.filter((_, at) => at !== index) });
                        setOpenCategory((current) => (current === null || current === index ? null : current > index ? current - 1 : current));
                      }}
                    />
                  ))}
                  <div className="category rest">
                    <strong>General</strong>
                    <span>Every other file</span>
                    <ArrowRight size={16} className="route" aria-hidden="true" />
                    <span className="mono" title={draft.defaultDownloadDir}>{draft.defaultDownloadDir}</span>
                  </div>
                </div>
                <div className="extension-actions">
                  <button
                    type="button"
                    className="secondary-button"
                    onClick={() => {
                      const at = draft.categories.length;
                      onChange({ categories: [...draft.categories, { name: "", extensions: [], folder: "" }] });
                      setOpenCategory(at);
                      requestAnimationFrame(() => document.querySelector<HTMLInputElement>(`[data-category-name="${at}"]`)?.focus());
                    }}
                  >
                    <Plus size={16} /> Add category
                  </button>
                  <button type="button" className="secondary-button" disabled={busy || organizing !== null || folderSettingsChanged} onClick={() => void organizeExisting("sort")}>
                    <FolderOpen size={16} /> {organizing === "sort" ? "Organizing…" : "Organize existing files"}
                  </button>
                  <button type="button" className="ghost-button" disabled={busy || organizing !== null || folderSettingsChanged || draft.sortIntoCategoryFolders} onClick={() => void organizeExisting("flatten")}>
                    <RotateCw size={16} /> {organizing === "flatten" ? "Moving files back…" : "Move files back to Downloads"}
                  </button>
                </div>
                <p className="hint">Organize sorts loose files in your default download folder by the saved rules. Moving files back also removes empty category folders. Files in use, unfinished downloads and other subfolders are left alone, and no existing file is overwritten.</p>
                {folderSettingsChanged && <p className="hint">Save your category settings before organizing existing files.</p>}
                {organizeNote && <p className="hint" role="status">{organizeNote}</p>}
                {organizeError && <p className="extension-error" role="alert">{organizeError}</p>}
              </section>
            </div>
          </section>
        )}

        {section === "torrents" && <TorrentSettingsFields value={draft.torrent} onChange={(torrent) => onChange({ torrent })} />}

        {section === "browser" && (
          <section aria-labelledby="extension-settings-title">
            <PageHead id="extension-settings-title" icon={Globe} title="Browser companion">
              Sends downloads from your browser to Fetchrail.
            </PageHead>
            <div className="board">
              <section className="card major rise d1" aria-labelledby="companion-store-title">
                <span className="overline">Recommended</span>
                <div className="card-head">
                  <h2 id="companion-store-title">
                    {companions.length > 1 ? "Install from your browser's store" : family === "firefox" ? "Install from Firefox Add-ons" : "Install from the Chrome Web Store"}
                  </h2>
                  <p>
                    {defaultBrowser && companions.length === 1 ? "Chosen for your default browser. " : ""}Get the official companion; your browser installs
                    approved updates by itself.
                  </p>
                </div>
                {defaultBrowser !== undefined && (
                  <div className="store-choices">
                    {companions.map((browser) => (
                      <div key={browser} className="store-choice">
                        <strong>
                          {browser === "firefox" ? "Firefox" : "Chrome and Chromium browsers"}
                          {defaultBrowser === browser && <span className="store-default">Default browser</span>}
                        </strong>
                        <small>{browser === "firefox" ? "Signed and listed by Mozilla" : "Chrome, Edge, Brave, Vivaldi and other Chromium-based browsers"}</small>
                        <button type="button" className="primary-button" disabled={openingExtension} onClick={() => void openExtension(browser === "firefox" ? "firefox-store" : "chrome-store")}>
                          <Puzzle size={16} /> {browser === "firefox" ? "Get from Firefox Add-ons" : "Get from Chrome Web Store"}
                        </button>
                      </div>
                    ))}
                  </div>
                )}
                <div className="store-foot">
                  <p className="hint">If you loaded the unpacked companion before, disable it when installing the store version to avoid duplicate download capture.</p>
                  <button type="button" className="ghost-button" aria-expanded={otherBrowsers} onClick={() => setOtherBrowsers(!otherBrowsers)}>
                    {otherBrowsers ? "Show only my browser" : "Using another browser?"}
                  </button>
                </div>
              </section>

              <section className="card minor rise d2" aria-labelledby="companion-manual-title">
                <div className="card-head">
                  <h2 id="companion-manual-title">Manual installation</h2>
                  <p>Load the copy bundled with Fetchrail yourself, for a browser without store access.</p>
                </div>
                {defaultBrowser !== undefined &&
                  companions.map((browser) => (
                    <div key={browser} className="manual-browser">
                      {companions.length > 1 && <strong className="manual-title">{browser === "firefox" ? "Firefox" : "Chrome and Chromium browsers"}</strong>}
                      <ol className="steps">
                        <li>
                          <span className="mono" aria-hidden="true">1</span>
                          <strong>{browser === "firefox" ? "Open the Firefox folder" : "Open the extension folder"}</strong>
                          <button type="button" className="secondary-button" disabled={openingExtension} onClick={() => void openExtension(browser)}>
                            <FolderOpen size={16} /> {browser === "firefox" ? "Firefox folder" : "Open extension folder"}
                          </button>
                        </li>
                        <li>
                          <span className="mono" aria-hidden="true">2</span>
                          <strong>{browser === "firefox" ? "In Firefox, open about:debugging and choose This Firefox" : "In Chrome or another Chromium browser, enable Developer mode"}</strong>
                        </li>
                        <li>
                          <span className="mono" aria-hidden="true">3</span>
                          <strong>{browser === "firefox" ? "Choose Load Temporary Add-on and select manifest.json in this folder" : "Choose Load unpacked and select this folder"}</strong>
                        </li>
                      </ol>
                    </div>
                  ))}
                <p className="hint">
                  Unpacked companions follow the version bundled with Fetchrail after their panels close.
                  {companions.includes("firefox") ? " Firefox removes a temporary add-on when it restarts; the store version stays installed." : ""}
                </p>
              </section>

              <section className="card rise d3" aria-labelledby="companion-repair-title">
                <div className="card-head split">
                  <div>
                    <h2 id="companion-repair-title">Not catching downloads?</h2>
                    <p>Repair registers Fetchrail with your browsers again. Diagnostics leave out URLs, cookies, tokens and private paths.</p>
                  </div>
                  <div className="extension-actions">
                    <button type="button" className="secondary-button" disabled={openingExtension} onClick={async () => { setOpeningExtension(true); setExtensionError(null); try { const status = await invoke<{reason:string}>("repair_browser_integration"); setIntegrationNote(status.reason); } catch(error) { setExtensionError(String(error)); } finally { setOpeningExtension(false); } }}>Repair integration</button>
                    <button type="button" className="ghost-button" onClick={async () => { try { const diagnostics = await invoke("platform_diagnostics"); await navigator.clipboard.writeText(JSON.stringify(diagnostics, null, 2)); setIntegrationNote("Desktop diagnostics copied. URLs, cookies, tokens and private paths are excluded."); } catch(error) { setExtensionError(String(error)); } }}>Copy desktop diagnostics</button>
                  </div>
                </div>
                {extensionError && <p className="extension-error" role="alert">{extensionError}</p>}
                {integrationNote && <p className="hint" role="status">{integrationNote}</p>}
                {capabilities?.os === "linux" && <p className="hint">{capabilities.browserIntegration.reason} Firefox Snap/Flatpak needs the native-messaging portal supplied by its desktop. If capture is unavailable, the companion keeps the download in the browser.</p>}
              </section>
            </div>
          </section>
        )}
      </div>
    </form>
  );
}

function Stepper({
  label,
  value,
  min,
  max,
  onChange,
}: {
  label: string;
  value: number;
  min: number;
  max: number;
  onChange: (value: number) => void;
}) {
  const step = (by: number) => onChange(Math.min(max, Math.max(min, (value || min) + by)));
  return (
    <div className="field">
      {label}
      <div className="stepper">
        <button type="button" className="icon-button" disabled={value <= min} onClick={() => step(-1)} aria-label={`Decrease ${label.toLowerCase()}`}>
          <Minus size={16} />
        </button>
        <input type="number" min={min} max={max} value={value} onChange={(event) => onChange(Number(event.target.value))} aria-label={label} />
        <button type="button" className="icon-button" disabled={value >= max} onClick={() => step(1)} aria-label={`Increase ${label.toLowerCase()}`}>
          <Plus size={16} />
        </button>
      </div>
    </div>
  );
}

// What was typed or pasted as endings: spaces, commas, semicolons and new lines separate them, and a leading dot or "*." is dropped.
export function parseEndings(typed: string) {
  return typed.toLowerCase().split(/[\s,;]+/).map((ending) => ending.replace(/^\*?\.+/, "").replace(/^\*$/, "")).filter(Boolean);
}

const endingCount = (count: number) => `${count} ${count === 1 ? "ending" : "endings"}`;

// One category on a single line, however many endings it has; its endings open below it for editing.
function CategoryRule({
  category,
  index,
  expanded,
  owners,
  names,
  onToggle,
  onChange,
  onRemove,
}: {
  category: Category;
  index: number;
  expanded: boolean;
  // Which categories list each ending, in list order.
  owners: Map<string, number[]>;
  names: string[];
  onToggle: () => void;
  onChange: (patch: Partial<Category>) => void;
  onRemove: () => void;
}) {
  const id = "endings-" + index;
  const name = category.name || "this category";
  const endings = category.extensions.filter(Boolean);
  const count = endingCount(endings.length);
  return (
    <div className={expanded ? "category-rule open" : "category-rule"}>
      <div className="category">
        <input
          value={category.name}
          onChange={(event) => onChange({ name: event.target.value })}
          placeholder="Name"
          aria-label="Category name"
          maxLength={32}
          data-category-name={index}
        />
        <button
          type="button"
          className="endings-summary"
          id={id + "-toggle"}
          aria-expanded={expanded}
          aria-controls={id}
          aria-label={`${expanded ? "Close" : "Edit"} file endings for ${name}, ${count}`}
          onClick={onToggle}
        >
          <span className="endings-preview mono" aria-hidden="true">
            {endings.length ? endings.slice(0, 24).map((ending) => <span key={ending}>{ending}</span>) : <em>Add file endings</em>}
          </span>
          <span className="endings-count">{count}</span>
          <ChevronDown size={16} className="chevron" />
        </button>
        <ArrowRight size={16} className="route" aria-hidden="true" />
        <input
          className="mono"
          value={category.folder}
          onChange={(event) => onChange({ folder: event.target.value })}
          placeholder="Folder"
          aria-label={`Folder for ${name}`}
          spellCheck={false}
        />
        <button
          type="button"
          className="icon-button"
          onClick={async () => {
            const selected = await open({ directory: true, multiple: false });
            if (typeof selected === "string") onChange({ folder: selected });
          }}
          title="Choose folder"
          aria-label={`Choose folder for ${name}`}
        >
          <FolderOpen size={16} />
        </button>
        <button type="button" className="icon-button" onClick={onRemove} title="Remove category" aria-label={`Remove ${name}`}>
          <Trash2 size={16} />
        </button>
      </div>
      {expanded && (
        <EndingsEditor
          id={id}
          name={name}
          endings={endings}
          index={index}
          owners={owners}
          names={names}
          onChange={(extensions) => onChange({ extensions })}
          onDone={() => {
            onToggle();
            document.getElementById(id + "-toggle")?.focus();
          }}
        />
      )}
    </div>
  );
}

// Adds several endings at once, filters a long list and removes single ones; the list scrolls inside a fixed height.
function EndingsEditor({
  id,
  name,
  endings,
  index,
  owners,
  names,
  onChange,
  onDone,
}: {
  id: string;
  name: string;
  endings: string[];
  index: number;
  owners: Map<string, number[]>;
  names: string[];
  onChange: (endings: string[]) => void;
  onDone: () => void;
}) {
  const [text, setText] = useState("");
  const [filter, setFilter] = useState("");
  const [note, setNote] = useState("");
  const [fresh, setFresh] = useState<string[]>([]);
  const [undo, setUndo] = useState<{ ending: string; at: number } | null>(null);
  const list = useRef<HTMLUListElement>(null);
  const term = parseEndings(filter)[0] ?? "";
  const shown = term ? endings.filter((ending) => ending.includes(term)) : endings;
  // An ending an earlier category also lists never reaches this one.
  const firstOwner = (ending: string) => (owners.get(ending) ?? []).find((at) => at !== index);
  const shadowed = (ending: string) => (owners.get(ending)?.[0] ?? index) < index;
  const hidden = endings.filter(shadowed).length;

  function add(typed: string) {
    const parsed = parseEndings(typed);
    setText("");
    if (!parsed.length) return;
    const added = [...new Set(parsed)].filter((ending) => !endings.includes(ending));
    const repeated = parsed.length - added.length;
    const shared = added.filter((ending) => firstOwner(ending) !== undefined);
    if (added.length) {
      onChange([...endings, ...added]);
      // New endings join the end of the list, so it scrolls to show them.
      requestAnimationFrame(() => list.current?.scrollTo({ top: list.current.scrollHeight }));
    }
    setFresh(added);
    setUndo(null);
    setFilter("");
    setNote(
      [
        added.length ? (added.length <= 4 ? `Added ${added.join(", ")}` : `Added ${added.length} endings`) : "",
        repeated ? `${repeated} already listed` : "",
        shared.length ? `${shared.slice(0, 3).join(", ")}${shared.length > 3 ? "…" : ""} also in ${names[firstOwner(shared[0])!] || "another category"}` : "",
      ].filter(Boolean).join(" · ") || "Nothing to add",
    );
  }

  function remove(ending: string) {
    const at = endings.indexOf(ending);
    const position = shown.indexOf(ending);
    onChange(endings.filter((entry) => entry !== ending));
    setUndo({ ending, at });
    setFresh([]);
    setNote(`Removed ${ending}`);
    // Keyboard focus moves on to the neighbouring ending instead of falling back to the page.
    requestAnimationFrame(() => {
      const buttons = list.current?.querySelectorAll("button");
      const next = buttons?.[Math.min(position, buttons.length - 1)];
      if (next) next.focus();
      else document.getElementById(id + "-add")?.focus();
    });
  }

  return (
    <div
      className="endings-editor"
      id={id}
      role="group"
      aria-label={`File endings for ${name}`}
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.stopPropagation();
          onDone();
        }
      }}
    >
      <div className="endings-tools">
        <label className="endings-field add">
          <Plus size={15} aria-hidden="true" />
          <input
            id={id + "-add"}
            className="mono"
            value={text}
            onChange={(event) => (/[\s,;]/.test(event.target.value) ? add(event.target.value) : setText(event.target.value))}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                add(text);
              }
            }}
            onBlur={() => text.trim() && add(text)}
            placeholder="Add endings: mkv, mp4 webm"
            aria-label={`Add file endings to ${name}`}
            spellCheck={false}
            autoComplete="off"
          />
          <button type="button" className="primary-button" disabled={!text.trim()} onMouseDown={(event) => event.preventDefault()} onClick={() => add(text)}>
            Add
          </button>
        </label>
        {endings.length > 12 && (
          <label className="endings-field">
            <Search size={15} aria-hidden="true" />
            <input
              type="search"
              value={filter}
              onChange={(event) => setFilter(event.target.value)}
              onKeyDown={(event) => event.key === "Enter" && event.preventDefault()}
              placeholder={`Filter ${endingCount(endings.length)}`}
              aria-label={`Filter file endings for ${name}`}
              spellCheck={false}
              autoComplete="off"
            />
          </label>
        )}
      </div>
      <ul className="endings-list" ref={list} aria-label={`${endingCount(shown.length)}${term ? ` matching ${term}` : ""}`}>
        {shown.map((ending) => (
          <li
            key={ending}
            className={(fresh.includes(ending) ? "fresh " : "") + (shadowed(ending) ? "shadowed" : "")}
            title={shadowed(ending) ? `${names[owners.get(ending)![0]] || "An earlier category"} is higher in the list, so it gets .${ending} files` : undefined}
          >
            <span className="mono">{ending}</span>
            <button type="button" onClick={() => remove(ending)} aria-label={`Remove ${ending}`}>
              <X size={12} />
            </button>
          </li>
        ))}
        {!shown.length && <li className="endings-empty">{term ? `No ending matches “${term}”.` : "No endings yet. Files that match no category go to General."}</li>}
      </ul>
      <div className="endings-foot">
        <span role="status">
          {note ||
            (hidden
              ? `${endingCount(hidden)} dimmed: a category higher in the list already takes ${hidden === 1 ? "it" : "them"}.`
              : "Separate several endings with spaces, commas or Enter.")}
        </span>
        {undo && (
          <button
            type="button"
            className="ghost-button"
            onClick={() => {
              if (!endings.includes(undo.ending)) onChange([...endings.slice(0, undo.at), undo.ending, ...endings.slice(undo.at)]);
              setFresh([undo.ending]);
              setNote(`Restored ${undo.ending}`);
              setUndo(null);
            }}
          >
            Undo
          </button>
        )}
        <button type="button" className="secondary-button" onClick={onDone}>
          Done
        </button>
      </div>
    </div>
  );
}

// The recent speed with the limit drawn across it, so a limit can be judged against real traffic.
function LimitGraph({ samples, limit }: { samples: number[]; limit: number }) {
  const peak = Math.max(...samples, limit * 1.25, 1) * 1.2;
  const points = sparkPoints(samples, peak, 84);
  const level = 82 - (limit / peak) * 78;
  return (
    <div className="limit-graph">
      <svg className="spark" viewBox="0 0 200 84" preserveAspectRatio="none" aria-hidden="true">
        <path d={"M0,84 L" + points.join(" L") + " L200,84 Z"} />
        <polyline points={points.join(" ")} />
        {limit > 0 && <line x1="0" x2="200" y1={level} y2={level} />}
      </svg>
      <p>
        <span>Last 40 seconds</span>
        <span>{limit > 0 ? "Dashed line: the limit" : "No limit set"}</span>
      </p>
    </div>
  );
}

// Where a queue's schedule falls within the next 24 hours, as percentages of the timeline.
function scheduleWindow(queue: QueueRecord, now: number) {
  const day = 24 * 3_600_000;
  const start = queue.startsAt ? new Date(queue.startsAt).getTime() : now;
  const stop = queue.stopsAt ? new Date(queue.stopsAt).getTime() : now + day;
  const left = Math.max(0, (start - now) / day) * 100;
  const right = Math.min(1, (stop - now) / day) * 100;
  return right > left ? { left, width: right - left } : null;
}

function scheduleLabel(queue: QueueRecord) {
  const time = (value: string) => new Date(value).toLocaleTimeString([], { timeStyle: "short" });
  if (queue.startsAt && queue.stopsAt) return time(queue.startsAt) + " – " + time(queue.stopsAt);
  return queue.startsAt ? "From " + time(queue.startsAt) : queue.stopsAt ? "Until " + time(queue.stopsAt) : "";
}

// The window a browser hand-over opens: confirm where the file goes, then start it, keep it for later or drop it.
function QueueSchedule({ queue, busy, save }: { queue: QueueRecord; busy: boolean; save: (name: string, start: string | null, stop: string | null) => Promise<boolean> }) {
  const [start, setStart] = useState(queue.startsAt ? toDateTimeLocalValue(queue.startsAt) : "");
  const [stop, setStop] = useState(queue.stopsAt ? toDateTimeLocalValue(queue.stopsAt) : "");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  return <div className="queue-window">
    <label>Start <input type="datetime-local" value={start} onChange={(event) => setStart(event.target.value)} /></label>
    <label>Stop <input type="datetime-local" value={stop} onChange={(event) => setStop(event.target.value)} /></label>
    <button type="button" className="secondary-button" disabled={busy || saving} onClick={async () => {
      const from = start ? new Date(start) : null;
      const until = stop ? new Date(stop) : null;
      if ((from && !Number.isFinite(from.getTime())) || (until && (!Number.isFinite(until.getTime()) || until.getTime() <= (from?.getTime() ?? Date.now())))) { setError("Choose a stop time after the start time."); return; }
      setSaving(true); setError("");
      try { await save(queue.name, from?.toISOString() ?? null, until?.toISOString() ?? null); } finally { setSaving(false); }
    }}>Save schedule</button>
    {(queue.startsAt || queue.stopsAt) && <button type="button" className="ghost-button" disabled={busy || saving} onClick={() => void save(queue.name, null, null)}>Clear</button>}
    {error && <small role="alert">{error}</small>}
  </div>;
}

const weekdays = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const timeValue = (minute: number) => `${String(Math.floor(minute / 60)).padStart(2, "0")}:${String(minute % 60).padStart(2, "0")}`;
function WeeklySchedule({ queue, busy, save }: { queue: QueueRecord; busy: boolean; save: (name: string, windows: WeeklyWindow[]) => Promise<boolean> }) {
  const [windows, setWindows] = useState<WeeklyWindow[]>(queue.weeklyWindows ?? []);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const update = (index: number, patch: Partial<WeeklyWindow>) => setWindows(previous => previous.map((window, i) => i === index ? { ...window, ...patch } : window));
  const timeChanged = (index: number, field: "startMinute" | "endMinute", text: string) => {
    const match = /^(\d\d):(\d\d)$/.exec(text);
    if (!match) return;
    update(index, { [field]: Number(match[1]) * 60 + Number(match[2]) });
  };
  return <details className="weekly-editor">
    <summary>Weekly recurring hours {windows.length ? `(${windows.length} windows)` : "(disabled)"}</summary>
    <p className="hint">Local computer time, including daylight-saving changes. Each window starts on the chosen days; overnight hours continue into the following morning. Empty means no weekly restriction. One-time dates still apply separately.</p>
    {windows.map((window, index) => <div key={index} className="weekly-window">
      <div className="weekly-days" role="group" aria-label={`Days for weekly window ${index + 1}`}>
        {weekdays.map((day, bit) => <button key={day} type="button" aria-pressed={Boolean(window.daysMask & (1 << bit))} disabled={busy || saving}
          onClick={() => update(index, { daysMask: window.daysMask ^ (1 << bit) })}>{day}</button>)}
      </div>
      <div className="weekly-hours">
        <label>From <input aria-label={`Window ${index + 1} start`} type="time" value={timeValue(window.startMinute)} onChange={event => timeChanged(index, "startMinute", event.target.value)} /></label>
        <label>Until <input aria-label={`Window ${index + 1} end`} type="time" value={timeValue(window.endMinute)} onChange={event => timeChanged(index, "endMinute", event.target.value)} /></label>
        <button type="button" className="ghost-button" disabled={busy || saving} onClick={() => setWindows(current => current.filter((_, at) => at !== index))}>Remove</button>
      </div>
    </div>)}
    <div className="weekly-actions">
      <button type="button" className="secondary-button" disabled={busy || saving || windows.length >= 14} onClick={() => setWindows(current => [...current, { daysMask: 31, startMinute: 9 * 60, endMinute: 17 * 60 }])}>Add weekly window</button>
      <button type="button" className="secondary-button" disabled={busy || saving} onClick={async () => {
        if (windows.some(window => !window.daysMask || window.daysMask > 127 || window.startMinute === window.endMinute || window.startMinute >= 1440 || window.endMinute >= 1440)) {
          setError("Choose at least one day and different valid start/end times for every window."); return;
        }
        setError(""); setSaving(true);
        try { if (!(await save(queue.name, windows))) setError("Unable to save weekly hours. Check the app message for details."); }
        finally { setSaving(false); }
      }}>Save weekly hours</button>
    </div>
    {error && <small role="alert">{error}</small>}
  </details>;
}

function promptFolderOf(destination: string, fileName: string): string {
  const prefix = destination.slice(0, Math.max(0, destination.length - fileName.length));
  if (/^[A-Za-z]:[\\/]+$/.test(prefix)) return prefix[0] + ":\\";
  if (/^\/+$/.test(prefix)) return "/";
  return prefix.replace(/[\\/]+$/, "");
}

export function DownloadPrompt({ id }: { id: string }) {
  const grouped = id === "pending";
  const [downloads, setDownloads] = useState<DownloadRecord[]>([]);
  const [item, setItem] = useState<DownloadRecord | null>(null);
  const [settings, setSettings] = useState<DownloadSettings | null>(null);
  const [category, setCategory] = useState("");
  const [folder, setFolder] = useState("");
  const [name, setName] = useState("");
  const [remember, setRemember] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const drafts = useRef(new Map<string, { category: string; folder: string; name: string; remember: boolean }>());
  const selection = useRef<string | null>(null);
  const refreshRef = useRef<() => Promise<void>>(async () => {});

  function selectItem(next: DownloadRecord) {
    if (item) drafts.current.set(item.id, { category, folder, name, remember });
    const draft = drafts.current.get(next.id)!;
    selection.current = next.id;
    setItem(next); setCategory(draft.category); setFolder(draft.folder); setName(draft.name); setRemember(draft.remember);
  }

  useEffect(() => {
    let disposed = false, booting = true, generation = 0;
    let currentSettings: DownloadSettings;
    let known = new Set<string>();
    const buffered: (() => void)[] = [];
    const accept = (action: () => void) => { if (!disposed) { if (booting) buffered.push(action); else action(); } };
    const refresh = async () => {
      const version = ++generation;
      const all = await invoke<DownloadRecord[]>(grouped ? "pending_download_prompts" : "list_downloads");
      if (disposed || version !== generation) return;
      const pending = grouped ? all : all.filter(record => record.id === id);
      known = new Set(pending.map(record => record.id));
      for (const key of drafts.current.keys()) if (!known.has(key)) drafts.current.delete(key);
      for (const record of pending) if (!drafts.current.has(record.id)) drafts.current.set(record.id, {
        category: currentSettings.sortIntoCategoryFolders ? categoryFor(record.fileName, currentSettings)?.name ?? "" : "",
        folder: promptFolderOf(record.destination, record.fileName), name: record.fileName, remember: false,
      });
      setDownloads(pending);
      const next = pending.find(record => record.id === selection.current) ?? pending[0];
      if (!next) { selection.current = null; setItem(null); if (!grouped) await getCurrentWindow().destroy(); return; }
      if (selection.current !== next.id) {
        const draft = drafts.current.get(next.id)!;
        selection.current = next.id;
        setCategory(draft.category); setFolder(draft.folder); setName(draft.name); setRemember(draft.remember);
      }
      setItem(next);
    };
    const reload = () => { void refresh().catch(error => { if (!disposed) setMessage(String(error)); }); };
    refreshRef.current = refresh;
    const unlistenSettings = listen<DownloadSettings>("fetchrail://settings-updated", event => accept(() => {
      currentSettings = event.payload; setSettings(event.payload); applyLook(event.payload);
    }));
    const unlisten = listen<DownloadRecord>("fetchrail://download-updated", event => accept(() => {
      if (!known.has(event.payload.id)) return;
      if (grouped) reload();
      else if (event.payload.status !== "paused") {
        if (event.payload.status !== "cancelled") void invoke("show_download_progress", { id }).catch(error => { if (!disposed) setMessage(String(error)); });
        void getCurrentWindow().destroy();
      }
    }));
    const unlistenRemoved = listen<string>("fetchrail://download-removed", event => accept(() => { if (known.has(event.payload)) reload(); }));
    const unlistenAdded = listen<string>("fetchrail://download-prompt-added", () => accept(reload));
    Promise.all([unlistenSettings, unlisten, unlistenRemoved, unlistenAdded])
      .then(() => invoke<DownloadSettings>("get_settings"))
      .then(async current => {
        if (disposed) return;
        currentSettings = current; setSettings(current); applyLook(current);
        await refresh();
        booting = false; buffered.splice(0).forEach(action => action());
      }).catch(error => { if (!disposed) { booting = false; buffered.splice(0).forEach(action => action()); setMessage(String(error)); } });
    return () => {
      disposed = true;
      for (const pending of [unlisten, unlistenRemoved, unlistenSettings, unlistenAdded]) void pending.then(stop => stop()).catch(() => {});
    };
  }, [id, grouped]);

  async function finish(action: "start" | "later" | "cancel") {
    if (!settings || busy) return;
    setBusy(true); setMessage(null);
    const done: string[] = [], errors: string[] = [];
    for (const record of downloads) {
      const draft = record.id === item?.id ? { category, folder, name, remember } : drafts.current.get(record.id)!;
      try {
        if (action === "cancel") await invoke(grouped ? "dismiss_download_prompt" : "remove_download", { id: record.id, deleteFile: false });
        else {
          if (draft.remember) await invoke("remember_download_folder", { category: draft.category || null, directory: draft.folder });
          await invoke("place_download", { id: record.id, directory: draft.folder, fileName: draft.name });
          if (action === "start") {
            if (downloads.length === 1) await invoke("show_download_progress", { id: record.id });
            await invoke("resume_download", { id: record.id });
          }
        }
        done.push(record.id);
      } catch (error) { errors.push(record.fileName + ": " + String(error)); }
    }
    try {
      if (grouped) {
        await invoke("finish_download_prompts", { ids: done, showDownloads: action === "start" && downloads.length > 1 });
        await refreshRef.current();
      } else if (!errors.length) await getCurrentWindow().destroy();
    } catch (error) { errors.push(String(error)); }
    setMessage(errors.length ? errors.join(" · ") : null); setBusy(false);
  }

  if (!item || !settings) {
    return <div className="prompt">{message && <p className="extension-error" role="alert">{message}</p>}</div>;
  }

  const size = item.totalBytes == null ? "Unknown size" : formatBytes(item.totalBytes, true);

  return (
    <form
      className="prompt form"
      onSubmit={(event) => {
        event.preventDefault();
        void finish("start");
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape") void finish("cancel");
      }}
    >
      <div className="prompt-head">
        <Logo size={34} />
        <div>
          <h1>{downloads.length > 1 ? "Download " + downloads.length + " files" : "Download file info"}</h1>
          <p className="mono">{downloads.length > 1 ? "Review each file below, then start the group." : size + " · " + hostOf(item.url)}</p>
        </div>
      </div>
      {downloads.length > 1 && <div className="prompt-files" role="group" aria-label="Captured files">
        {downloads.map(record => <button key={record.id} type="button" className="prompt-file" aria-pressed={record.id === item.id} disabled={busy} onClick={() => selectItem(record)}>
          <span>{record.id === item.id ? name : drafts.current.get(record.id)?.name ?? record.fileName}</span>
          <small>{record.totalBytes == null ? "Unknown size" : formatBytes(record.totalBytes, true)}</small>
        </button>)}
      </div>}
      <fieldset className="prompt-fields" disabled={busy}>
      <label>
        URL
        <input className="mono" value={item.url} readOnly />
      </label>
      <div className="prompt-grid">
        <label>
          Category
          <select
            value={category}
            onChange={(event) => {
              const next = settings.categories.find((entry) => entry.name === event.target.value) ?? null;
              setCategory(next?.name ?? "");
              setFolder(folderOf(next, settings));
            }}
          >
            <option value="">General</option>
            {settings.categories.map((entry) => (
              <option key={entry.name} value={entry.name}>{entry.name}</option>
            ))}
          </select>
        </label>
        <label>
          File name
          <input className="mono" value={name} onChange={(event) => setName(event.target.value)} required spellCheck={false} />
        </label>
      </div>
      <label>
        Save to
        <div className="path-input">
          <input value={folder} onChange={(event) => setFolder(event.target.value)} required spellCheck={false} />
          <button
            type="button"
            className="secondary-button"
            onClick={async () => {
              const selected = await open({ directory: true, multiple: false, defaultPath: folder });
              if (typeof selected === "string") setFolder(selected);
            }}
          >
            <FolderOpen size={16} /> Browse
          </button>
        </div>
      </label>
      <label className="check">
        <input type="checkbox" checked={remember} onChange={(event) => setRemember(event.target.checked)} />
        Remember this folder for {category || "General"}
      </label>
      </fieldset>
      {message && <p className="extension-error" role="alert">{message}</p>}
      <div className="prompt-actions">
        <button type="button" className="ghost-button" disabled={busy} onClick={() => void finish("cancel")}>
          {downloads.length > 1 ? "Cancel all" : "Cancel"}
        </button>
        <button type="button" className="secondary-button" disabled={busy} onClick={() => void finish("later")}>
          Download later
        </button>
        <button className="primary-button" disabled={busy} autoFocus>
          <Download size={16} /> {downloads.length > 1 ? "Start downloads" : "Start download"}
        </button>
      </div>
    </form>
  );
}

const setupSteps = ["Location", "Make it yours", "Install"];
// What the install does, with the share of the progress each part is shown for.
const setupTasks: [string, number, number][] = [
  ["Copying Fetchrail", 0, 40],
  ["Adding shortcuts", 40, 72],
  ["Saving your preferences", 72, 100],
];
// Where each strand of the drawing starts, and how far into its loop its dashes begin.
const setupStrands = [[12, 0], [34, .4], [56, 1.1], [78, .7], [102, 1.5], [124, .2], [146, .9], [168, 1.3]];

// Eight bars fill one after another, and close into one when the work is done.
function SetupBars({ percent }: { percent: number }) {
  return (
    <div className="setup-bars" aria-hidden="true">
      {Array.from({ length: 8 }, (_, index) => (
        <span key={index}><i style={{ width: Math.max(0, Math.min(100, percent * 1.6 - index * 8)) + "%" }} /></span>
      ))}
    </div>
  );
}

// The setup program: this window is all there is to installing or removing Fetchrail.
export function Setup() {
  const [info, setInfo] = useState<SetupInfo | null>(null);
  const [step, setStep] = useState(1);
  const [dir, setDir] = useState("");
  const [desktopShortcut, setDesktopShortcut] = useState(true);
  const [launchOnStart, setLaunchOnStart] = useState(false);
  const [look, setLook] = useState<Appearance>({ theme: "dark", accent: "ember" });
  const [downloadDir, setDownloadDir] = useState("");
  const [removeData, setRemoveData] = useState(false);
  const [phase, setPhase] = useState<"ready" | "working" | "done">("ready");
  const [percent, setPercent] = useState(0);
  const [message, setMessage] = useState<string | null>(null);
  const starting = useRef(0);
  const started = useRef(false);

  // Setup wears the look that is picked in it.
  function choose(change: Partial<Appearance>) {
    const next = { ...look, ...change };
    setLook(next);
    applyLook(next);
  }

  useEffect(() => {
    invoke<SetupInfo>("setup_info")
      .then((current) => {
        setInfo(current);
        setDir(current.dir);
        setDesktopShortcut(current.desktopShortcut);
        setLaunchOnStart(current.launchOnStart);
        setDownloadDir(current.downloadDir);
        choose({ theme: current.theme, accent: current.accent });
      })
      .catch((error) => setMessage(String(error)));
  }, []);

  const removing = info?.mode === "uninstall";

  // Starts the installed app with what was chosen here; this window closes with it.
  function finish() {
    if (started.current) return;
    started.current = true;
    clearTimeout(starting.current);
    setMessage(null);
    invoke("setup_finish", { choices: { launchOnStart, ...look, downloadDir } }).catch((error) => {
      started.current = false;
      setMessage(String(error));
    });
  }

  async function run() {
    setPhase("working");
    setMessage(null);
    setPercent(0);
    try {
      if (removing) {
        // The process ends itself a moment after this returns.
        await invoke("setup_uninstall", { removeData });
      } else {
        setStep(3);
        // Copying takes an instant; the bars get a moment to be seen filling, and wait near the end when it does not.
        const work = { done: false, failed: false };
        const install = invoke("setup_install", { options: { dir, desktopShortcut, downloadDir } });
        install.then(() => (work.done = true), () => (work.failed = true));
        for (let filled = 0; filled < 100 && !work.failed; ) {
          await new Promise((resolve) => setTimeout(resolve, 90));
          filled = Math.min(work.done ? 100 : 96, filled + 4);
          setPercent(filled);
        }
        await install;
        starting.current = window.setTimeout(finish, 900);
      }
      setPercent(100);
      setPhase("done");
    } catch (error) {
      setMessage(String(error));
      setPhase("ready");
      setPercent(0);
      if (!removing) setStep(2);
    }
  }

  const tagline =
    phase === "done"
      ? removing
        ? "Fetchrail was removed."
        : "Fetchrail is installed."
      : removing
        ? "Remove Fetchrail from this PC?"
        : "Many connections, one file.";

  return (
    <form
      className="setup form"
      data-phase={phase}
      onSubmit={(event) => {
        event.preventDefault();
        if (removing || step === 2) void run();
        else if (step === 1) setStep(2);
      }}
    >
      <header data-tauri-drag-region>
        <span data-tauri-drag-region>Fetchrail Setup</span>
        <button type="button" className="icon-button small" onClick={() => void getCurrentWindow().minimize()} aria-label="Minimize">
          <Minus size={16} />
        </button>
        <button
          type="button"
          className="icon-button small"
          disabled={phase !== "ready"}
          onClick={() => void getCurrentWindow().destroy()}
          aria-label="Close"
        >
          <X size={16} />
        </button>
      </header>
      <div className="setup-panes">
        <aside className="setup-side">
          <Logo size={64} />
          <h1>Fetchrail</h1>
          <p role="status">{tagline}</p>
          <svg className="setup-art" viewBox="0 0 280 180" aria-hidden="true">
            {["base", "flow"].map((layer) => (
              <g key={layer} className={layer}>
                {setupStrands.map(([y, delay]) => (
                  <path key={y} d={`M4 ${y}C110 ${y} 120 90 204 90`} style={{ animationDelay: -delay + "s" }} />
                ))}
              </g>
            ))}
            <path className="out" d="M204 90H270" />
            {setupStrands.map(([y]) => <circle key={y} cx="4" cy={y} r="3" />)}
          </svg>
          <small>{info ? `Version ${info.version} · for this Windows account only` : ""}</small>
        </aside>

        <div className="setup-main">
          {!removing && (
            <div className="setup-steps" data-step={step}>
              <ol>
                {setupSteps.map((name, index) => {
                  const state = step > index + 1 || phase === "done" ? "done" : step === index + 1 ? "now" : "wait";
                  return (
                    <li key={name} data-state={state} aria-current={state === "now" ? "step" : undefined}>
                      <span aria-hidden="true"><b>{index + 1}</b><Check size={13} /></span>
                      {name}
                    </li>
                  );
                })}
              </ol>
              <div className="setup-track" aria-hidden="true"><i /></div>
            </div>
          )}

          {/* Keyed by step, so each one rises in when it is reached. */}
          <div className="setup-body" key={removing ? 0 : step}>
            {info && removing && (
              <>
                <div className="rise">
                  <h2>{phase === "done" ? "Fetchrail was removed" : "Remove Fetchrail from this PC?"}</h2>
                  <p role="status">
                    {phase === "done"
                      ? "Thanks for trying it. Setup closes by itself."
                      : phase === "working"
                        ? "Removing…"
                        : "The app, its shortcuts and its browser integration will be removed."}
                  </p>
                </div>
                <div className="rows rise d1">
                  <label>
                    <span className="tile" aria-hidden="true"><Trash2 size={18} /></span>
                    <span className="grow">
                      <strong>Also delete my download history and settings</strong>
                      <small>The files you downloaded stay where they are.</small>
                    </span>
                    <input className="switch" type="checkbox" checked={removeData} disabled={phase !== "ready"} onChange={(event) => setRemoveData(event.target.checked)} />
                  </label>
                </div>
                <div className="rise d2"><SetupBars percent={percent} /></div>
              </>
            )}
            {info && !removing && step === 1 && (
              <>
                <div className="rise">
                  <h2>Where should Fetchrail live?</h2>
                  <p>Pick the folder, then choose how you want to reach it.</p>
                </div>
                <label className="rise d1">
                  <span className="label-line">
                    Install to
                    {info.installed && <small>Replaces the copy already here</small>}
                  </span>
                  <div className="path-input">
                    <input value={dir} onChange={(event) => setDir(event.target.value)} disabled={info.installed} required spellCheck={false} />
                    <button
                      type="button"
                      className="secondary-button"
                      disabled={info.installed}
                      onClick={async () => {
                        const selected = await open({ directory: true, multiple: false });
                        if (typeof selected === "string") setDir(selected.replace(/[\\/]+$/, "") + "\\Fetchrail");
                      }}
                    >
                      <FolderOpen size={16} /> Browse
                    </button>
                  </div>
                </label>
                <div className="rows rise d2">
                  <label>
                    <span className="tile" aria-hidden="true"><Monitor size={18} /></span>
                    <span className="grow">
                      <strong>Desktop shortcut</strong>
                      <small>Put Fetchrail on your desktop.</small>
                    </span>
                    <input className="switch" type="checkbox" checked={desktopShortcut} onChange={(event) => setDesktopShortcut(event.target.checked)} />
                  </label>
                  <label>
                    <span className="tile" aria-hidden="true"><Power size={18} /></span>
                    <span className="grow">
                      <strong>Start with Windows</strong>
                      <small>Launch after you sign in, so scheduled queues can start on time.</small>
                    </span>
                    <input className="switch" type="checkbox" checked={launchOnStart} onChange={(event) => setLaunchOnStart(event.target.checked)} />
                  </label>
                </div>
              </>
            )}
            {info && !removing && step === 2 && (
              <>
                <div className="rise">
                  <h2>Make it yours</h2>
                  <p>Everything here can be changed later in Settings.</p>
                </div>
                <div className="rise d1">
                  <LookFields look={look} onChange={choose} />
                </div>
                <label className="rise d2">
                  <span className="label-line">
                    Save downloads to
                    {info.sortsIntoFolders && <small>Sorted into folders by file type</small>}
                  </span>
                  <div className="path-input">
                    <input value={downloadDir} onChange={(event) => setDownloadDir(event.target.value)} required spellCheck={false} />
                    <button
                      type="button"
                      className="secondary-button"
                      onClick={async () => {
                        const selected = await open({ directory: true, multiple: false, defaultPath: downloadDir });
                        if (typeof selected === "string") setDownloadDir(selected);
                      }}
                    >
                      <FolderOpen size={16} /> Browse
                    </button>
                  </div>
                </label>
              </>
            )}
            {info && !removing && step === 3 && (
              <>
                <div className="rise">
                  <h2>{phase === "done" ? "Fetchrail is installed" : info.installed ? "Updating Fetchrail…" : "Installing Fetchrail…"}</h2>
                  <p role="status">{phase === "done" ? "Starting it now…" : "This takes a few seconds."}</p>
                </div>
                <div
                  className="setup-progress rise d1"
                  role="progressbar"
                  aria-label={info.installed ? "Updating Fetchrail" : "Installing Fetchrail"}
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={percent}
                >
                  <strong className="mono">{percent}%</strong>
                  <SetupBars percent={percent} />
                </div>
                <div className="rise d2">
                  {setupTasks.map(([name, from, to]) => (
                    <div key={name} className="setup-task" data-state={percent >= to ? "done" : phase === "working" && percent >= from ? "busy" : "wait"}>
                      <span aria-hidden="true"><Check size={12} /></span>
                      {name}
                    </div>
                  ))}
                </div>
              </>
            )}
            {message && <p className="extension-error" role="alert">{message}</p>}
          </div>

          <div className="setup-foot">
            {removing ? (
              <>
                <span />
                {phase !== "done" && (
                  <button className="primary-button danger" disabled={phase !== "ready"} autoFocus>
                    {phase === "working" ? "Removing…" : "Uninstall"}
                  </button>
                )}
              </>
            ) : step === 1 ? (
              <>
                <span />
                <button className="primary-button" disabled={!info} autoFocus>
                  Continue <ArrowRight size={16} />
                </button>
              </>
            ) : step === 2 ? (
              <>
                <button type="button" className="ghost-button" onClick={() => setStep(1)}>
                  <ArrowLeft size={16} /> Back
                </button>
                <button className="primary-button">{info?.installed ? "Update" : "Install"}</button>
              </>
            ) : (
              <>
                <span>{phase === "done" ? "Setup closes by itself." : ""}</span>
                <button type="button" className="primary-button" disabled={phase !== "done"} onClick={finish}>
                  Open Fetchrail
                </button>
              </>
            )}
          </div>
        </div>
      </div>
    </form>
  );
}

export default App;
