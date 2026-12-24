import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./style.css";
import { initWindowControls } from "./window-controls";

// Phase 3 (native chrome): internal pages / panels / NTP are real
// local-page tabs loading internal.html#<page> in the content renderer
// (webview label internal-*). The same bundle still serves the web
// chrome strip from index.html as the fallback; IS_INTERNAL switches
// this instance to "page only" — no tab strip / toolbar / bookmarks
// bar, no set_overlay, the panel/NTP fills the whole viewport.
const IS_INTERNAL =
  location.pathname.endsWith("internal.html") ||
  document.body.classList.contains("internal-only");
if (IS_INTERNAL) document.body.classList.add("internal-only");
if (!IS_INTERNAL) initWindowControls();

// Apply the cached resolved theme immediately so a light-theme profile
// does not flash dark before the first snapshot arrives. The snapshot
// render re-applies from settings (the source of truth).
try {
  const cachedTheme = localStorage.getItem("vayuna-theme-resolved");
  if (cachedTheme === "light" || cachedTheme === "dark") {
    document.documentElement.dataset.theme = cachedTheme;
  }
} catch { /* storage unavailable: dark default */ }

async function toggleFullscreen(): Promise<void> {
  const fs = await invoke<boolean>("toggle_fullscreen").catch(() => false);
  document.body.classList.toggle("fullscreen", fs);
}

// Vayuna chrome UI. Rust owns all state; this renders snapshots pushed on
// "vayuna://state" and sends commands back. No framework, no timers
// polling — event-driven only, so the chrome renderer stays idle-cheap.

const IS_SIDEPANEL = location.search.includes("sidepanel");
if (IS_SIDEPANEL) document.body.classList.add("sidepanel-mode");
const FISHGL_URL =
  "https://webglsamples.org/aquarium/aquarium.html?numFish=500";
const PANEL_HEIGHT = 440;
const READER_HEIGHT = 560;
const GROUP_COLORS = [
  "#5ec8d8", "#7ee08a", "#f2c14e", "#f28c5a",
  "#e86a92", "#b48ce8", "#6a8ce8", "#9aa0ae",
];

interface Tab {
  id: number;
  url: string;
  title: string;
  pinned: boolean;
  groupId: number | null;
  state: "live" | "hidden" | "suspended" | "cold";
  loading: boolean;
  audio: boolean;
  muted: boolean;
  scrollY: number;
  crashed?: boolean;
}

interface Settings {
  searchEngine: string;
  suspendMins: number;
  discardMins: number;
  maxLoadedTabs: number;
  bookmarksBarMode: string; // "always" | "newtab" | "never"
  theme: string; // "dark" | "light" | "system"
  dohMode: string; // "off" | "automatic" | "secure"
  dohProvider: string; // "cloudflare" | "google" | "quad9" | "custom"
  dohCustomTemplate: string;
  blockThirdPartyCookies: boolean;
  searchSuggestions: boolean;
  defaultZoom: string; // "very-small"|"small"|"medium"|"large"|"very-large"
  adblock: boolean;
  httpsFirst: boolean;
  mruTabSwitch: boolean;
  translateLang: string;
  readerFontPx: number;
  consentDone: boolean;
  consentFilterUpdates: boolean;
  consentCrashReports: boolean;
  verticalTabs: boolean;
  nativeChrome?: boolean;
  splitRatio: number;
  sidePanelOpen: boolean;
  vaultAutolockMins: number;
  accent: string;
  uiVersion: number;
  downloadDir: string;
  askDownloadLocation: boolean;
  googleClientId: string;
  syncProvider: string;
  syncFolder: string;
  webdavUrl: string;
  webdavUser: string;
  webdavPass: string;
  syncAuto: boolean;
  syncPassphrase: string;
  syncLastAt: number;
  gpuPreset: string;
  gpuExtraArgs: string;
  showHomeButton: boolean;
  homepageUrl: string;
  startupMode: string;
  customSearchUrl: string;
  clearOnExit: boolean;
  uboOfferDismissed: boolean;
  memorySaverLevel: string; // "balanced" | "aggressive"
  reduceSiteIsolation: boolean;
}

interface TabGroup {
  id: number;
  name: string;
  color: string;
  collapsed: boolean;
}

interface ExtensionInfo {
  id: string;
  name: string;
  version: string;
  manifestVersion: number;
  path: string;
  enabled: boolean;
  lastError: string;
  pinned: boolean;
  hasPopup: boolean;
  hasOptions: boolean;
  iconDataUrl?: string;
}

interface Address {
  id: number;
  name: string;
  street: string;
  city: string;
  state: string;
  zip: string;
  country: string;
  phone: string;
  email: string;
}

interface ExtensionsReport {
  extensions: ExtensionInfo[];
  errors: string[];
}

interface PermissionRule {
  host: string;
  kind: string;
  decision: string;
}

interface PermissionRequest {
  host: string;
  kind: string;
  tabId: number;
}

interface ImportSource {
  browser: string;
  bookmarksPath: string;
  historyPath: string;
  bookmarksExists: boolean;
  historyExists: boolean;
}

interface ReaderBlock {
  t: string;
  text: string;
}

interface ReaderDoc {
  title: string;
  url: string;
  blocks: ReaderBlock[];
}

interface Bookmark {
  id: number;
  url: string;
  title: string;
  folder: string;
}

interface Download {
  id: number;
  url: string;
  path: string;
  filename: string;
  state: string;
  startedAt: number;
  receivedBytes: number;
  totalBytes: number;
}

interface Snapshot {
  tabs: Tab[];
  activeId: number;
  settings: Settings;
  bookmarks: Bookmark[];
  downloads: Download[];
  args: string;
  safeMode: boolean;
  activeGpuPreset: string;
  blockedCount: number;
  activeZoom: number;
  activeBookmarked: boolean;
  groups: TabGroup[];
  neverSleep: string[];
  mru: number[];
  profileName: string;
  profiles: string[];
  split: { leftId: number; rightId: number; focusedId: number } | null;
  workspaces: { name: string; tabCount: number; updatedAt: number }[];
  activeWorkspace: string | null;
  adblockDisabledSites: string[];
  filterRuleCount: number;
  bookmarksBarVisible: boolean;
  defaultZoomFactor: number;
  appMode: boolean;
  nativeChrome?: boolean;
}

interface VaultEntry {
  id: string;
  site: string;
  username: string;
  password: string;
  notes: string;
  updatedAt: number;
}
interface VaultStatus {
  exists: boolean;
  unlocked: boolean;
  entryCount: number;
  autolockMins: number;
}
interface TabSearchResult {
  kind: string;
  tabId: number | null;
  title: string;
  url: string;
  score: number;
}

interface Suggestion {
  url: string;
  title: string;
  kind: string;
}

interface HistoryEntry {
  id: number;
  url: string;
  title: string;
  visitedAt: number;
}

const $ = <T extends HTMLElement>(sel: string) =>
  document.querySelector<T>(sel)!;

const tabsEl = $("#tabs");
const omnibox = $<HTMLInputElement>("#omnibox");
const bookmarksBar = $("#bookmarks-bar");
const suggestionsEl = $("#suggestions");
const findBar = $("#find-bar");
const findInput = $<HTMLInputElement>("#find-input");
const panel = $("#panel");
const panelTitle = $("#panel-title");
const panelActions = $("#panel-actions");
const panelBody = $("#panel-body");
const permissionBar = $("#permission-bar");
const consentBanner = $("#consent-banner");
const contextMenu = $("#context-menu");
const ntpEl = $("#ntp");
const dropdownEl = $("#dropdown");
const extPopupFrame = $("#ext-popup-frame");
const pinnedExtEl = $("#pinned-extensions");

let snap: Snapshot | null = null;
let overlayHeight = 0;
let overlaySeq = 0;
let lastOverlaySync = 0;
type PanelKind =
  | "benchmark"
  | "bookmarks"
  | "history"
  | "downloads"
  | "settings"
  | "extensions"
  | "reader"
  | "consent"
  | "vault"
  | "workspaces"
  | "tabsearch"
  | "reading"
  | "sitesettings"
  | "taskmanager"
  | "addresses"
  | null;
let panelKind: PanelKind = null;
let permissionQueue: PermissionRequest[] = [];
let menuHeight = 0;
let menuX = 0;
let menuOpenedAt = 0;
let suggestions: Suggestion[] = [];
let suggestionIndex = -1;
let suggestionQuery = "";
let suggestionSeq = 0;
/// Exact rendered rect of the suggestions dropdown (CSS px, window
/// coords). The Rust shape region must match this — no wider, no
/// offset — or the reveal paints a dark bar beyond the rows.
let suggestionRect = { x: 0, width: 0, revealHeight: 0 };
type DropdownKind = "extensions" | "downloads" | "bookmarks" | "overflow" | "folder" | "main" | "siteinfo" | null;
let folderBookmarks: Bookmark[] = [];
let folderName = "";
let overflowBookmarks: Bookmark[] = [];
let dropdownKind: DropdownKind = null;
let dropdownHeight = 0;
/// Site-info dropdown anchor x, measured from the omnibox rect when
/// opened (compact toolbar widths make a hardcoded offset wrong).
let siteInfoX = 8;
let dropdownOpenedAt = 0;
// Extension toolbar popup: Rust owns the popup webview; the frontend
// reveals a shaped overlay frame of exactly its rect (+4px border).
const EXT_POPUP_W = 380;
const EXT_POPUP_FRAME_W = EXT_POPUP_W + 8;
let extPopup: { extId: string; x: number; tabId: number; label?: string } | null = null;
let toolbarExtensions: ExtensionInfo[] = [];

function activeTab(): Tab | undefined {
  return snap?.tabs.find((t) => t.id === snap?.activeId);
}

type InternalPage = "settings" | "downloads" | "history" | "extensions" | "bookmarks" | "benchmark" | "reading" | "sitesettings" | "taskmanager";
const INTERNAL_PAGES: InternalPage[] = [
  "settings", "downloads", "history", "extensions", "bookmarks", "benchmark", "reading", "sitesettings", "taskmanager",
];

function internalPageOf(url: string | undefined): InternalPage | null {
  if (!url) return null;
  const m = /^vayuna:\/\/([a-z]+)\/?$/.exec(url);
  return m && (INTERNAL_PAGES as string[]).includes(m[1])
    ? (m[1] as InternalPage)
    : null;
}

function activeInternalPage(): InternalPage | null {
  return internalPageOf(activeTab()?.url);
}

// Hash routes for internal.html#<page>: the vayuna:// internal pages,
// the new tab page, and the former overlay panels (each has a renderer
// already, so each becomes a real internal page tab in native mode).
type InternalPanelPage =
  | "vault" | "workspaces" | "tabsearch" | "reader" | "addresses" | "consent";
type InternalRoute = InternalPage | "newtab" | InternalPanelPage;
const INTERNAL_ROUTES: InternalRoute[] = [
  ...INTERNAL_PAGES,
  "newtab",
  "vault", "workspaces", "tabsearch", "reader", "addresses", "consent",
];
const INTERNAL_ROUTE_TITLES: Record<InternalRoute, string> = {
  settings: "Settings",
  downloads: "Downloads",
  history: "History",
  extensions: "Extensions",
  bookmarks: "Bookmarks",
  benchmark: "Benchmark",
  reading: "Reading list",
  sitesettings: "Site settings",
  taskmanager: "Task manager",
  newtab: "New tab",
  vault: "Password vault",
  workspaces: "Workspaces",
  tabsearch: "Search tabs",
  reader: "Reader",
  addresses: "Fill address",
  consent: "Welcome to Vayuna",
};

/// Exact routing: internal.html#settings (a leading "#/" is tolerated,
/// anything after the page name is ignored). Missing/unknown -> newtab.
function parseInternalRoute(hash: string = location.hash): InternalRoute {
  const m = /^#\/?([a-z]+)/.exec(hash.trim().toLowerCase());
  return m && (INTERNAL_ROUTES as string[]).includes(m[1])
    ? (m[1] as InternalRoute)
    : "newtab";
}

let internalRoute: InternalRoute | null = IS_INTERNAL
  ? parseInternalRoute()
  : null;
/// True once the route has rendered with a snapshot available (or the
/// route needs no snapshot), so snapshot renders don't rebuild it and
/// lose scroll/focus/typed input.
let internalRouteRendered = false;
/// Workspaces route: rebuild only when the workspace list / active
/// workspace actually changes (switching from this page included).
let internalWorkspacesSig = -1;
function workspacesSig(): number {
  return sigHash([
    snap?.activeWorkspace,
    ...(snap?.workspaces ?? []).flatMap((w) => [w.name, w.tabCount]),
  ]);
}

/// Is this internal tab the snapshot's active tab? Used to keep
/// broadcast events (shortcuts) from acting in every open internal
/// tab at once. Accepts both logical (vayuna://settings) and actual
/// (internal.html#settings) tab URLs from Rust.
function internalRouteIsActiveTab(): boolean {
  if (!IS_INTERNAL || !snap || !internalRoute) return false;
  const tab = activeTab();
  if (!tab) return false;
  if (internalRoute === "newtab") {
    return (
      tab.url === "about:blank" ||
      tab.url === "vayuna://newtab" ||
      tab.url.includes("internal.html#newtab")
    );
  }
  return (
    activeInternalPage() === internalRoute ||
    tab.url === `vayuna://${internalRoute}` ||
    tab.url.includes(`internal.html#${internalRoute}`)
  );
}

/// Panel actually on screen: an explicit panel, else the internal page
/// of the active tab (chrome://settings-style tab). In internal mode
/// the hash route is the truth — the snapshot's active tab may be a
/// different tab entirely while this one sits in the background.
function effectivePanelKind(): PanelKind {
  if (IS_INTERNAL) {
    return (
      panelKind ??
      (internalRoute && internalRoute !== "newtab" ? internalRoute : null)
    );
  }
  return panelKind ?? activeInternalPage();
}

function openInternalTab(page: InternalPage) {
  closeDropdown();
  closeMenu();
  hideSuggestions();
  void invoke("new_tab", { url: `vayuna://${page}` });
}

function faviconUrl(url: string): string | null {
  try {
    const u = new URL(url);
    if (u.protocol === "http:" || u.protocol === "https:") {
      return `${u.origin}/favicon.ico`;
    }
  } catch {
    /* about:blank etc. */
  }
  return null;
}

function escapeHtml(s: string): string {
  return s
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

const VAYUNA_VERSION = "1.0.0-beta.1";

const GITHUB_URL = "https://github.com/SRIYANK";

/// Accent presets. Neutral (Helium-like white/grey) is the default; the
/// rest are user-selectable in Settings > Appearance. Each preset has a
/// dark and a light variant: the dark-theme pastels wash out on white,
/// so light variants are deeper for contrast (neutral becomes dark
/// grey/black-on-white instead of white-on-dark).
interface AccentVariant { accent: string; strong: string; soft: string; on: string }
const ACCENTS: Record<string, { label: string; dark: AccentVariant; light: AccentVariant }> = {
  neutral: {
    label: "Neutral",
    dark: { accent: "#b8c0cc", strong: "#e8eaed", soft: "rgba(232,234,237,.12)", on: "#202124" },
    light: { accent: "#5f6368", strong: "#202124", soft: "rgba(32,33,36,.10)", on: "#ffffff" },
  },
  terminal: {
    label: "Terminal Green",
    dark: { accent: "#2fe673", strong: "#33ff99", soft: "rgba(47,230,115,.14)", on: "#04150b" },
    light: { accent: "#137333", strong: "#0b5727", soft: "rgba(19,115,51,.12)", on: "#ffffff" },
  },
  cyan: {
    label: "Cyan",
    dark: { accent: "#22d3ee", strong: "#67e8f9", soft: "rgba(34,211,238,.14)", on: "#04202a" },
    light: { accent: "#0b7285", strong: "#095a6a", soft: "rgba(11,114,133,.12)", on: "#ffffff" },
  },
  blue: {
    label: "Chrome Blue",
    dark: { accent: "#8ab4f8", strong: "#aecbfa", soft: "rgba(138,180,248,.16)", on: "#0b1a33" },
    light: { accent: "#0b57d0", strong: "#0842a0", soft: "rgba(11,87,208,.12)", on: "#ffffff" },
  },
  violet: {
    label: "Violet",
    dark: { accent: "#b48ce8", strong: "#d0a9f5", soft: "rgba(180,140,232,.16)", on: "#1d0b33" },
    light: { accent: "#8430ce", strong: "#681da8", soft: "rgba(132,48,206,.12)", on: "#ffffff" },
  },
  amber: {
    label: "Amber",
    dark: { accent: "#f2c14e", strong: "#ffd97a", soft: "rgba(242,193,78,.16)", on: "#2a1c04" },
    light: { accent: "#935f00", strong: "#7a4300", soft: "rgba(147,95,0,.12)", on: "#ffffff" },
  },
  rose: {
    label: "Rose",
    dark: { accent: "#f28ba8", strong: "#ffb3c6", soft: "rgba(242,139,168,.16)", on: "#330b18" },
    light: { accent: "#c2185b", strong: "#9c1449", soft: "rgba(194,24,91,.12)", on: "#ffffff" },
  },
};

let currentAccent = "neutral";

function resolvedTheme(): "dark" | "light" {
  return document.documentElement.dataset.theme === "light" ? "light" : "dark";
}

function applyAccent(name: string | undefined) {
  currentAccent = name && ACCENTS[name] ? name : "neutral";
  const a = ACCENTS[currentAccent][resolvedTheme()];
  const root = document.documentElement.style;
  root.setProperty("--accent", a.accent);
  root.setProperty("--accent-strong", a.strong);
  root.setProperty("--accent-soft", a.soft);
  root.setProperty("--on-accent", a.on);
  // Toggle ON track: saturated accent (deepened in dark so the
  // white knob reads); neutral accent falls back to Chrome green,
  // matching native toggle_colors().
  const light = resolvedTheme() === "light";
  const switchOn =
    currentAccent === "neutral"
      ? light
        ? "#137333"
        : "#1e8e3e"
      : light
        ? a.accent
        : `color-mix(in srgb, ${a.accent} 72%, black)`;
  root.setProperty("--switch-on", switchOn);
}

/// Theme setting "dark" | "light" | "system". System follows the
/// chrome webview's prefers-color-scheme (Windows app theme) and the
/// matchMedia listener below re-applies on change. Content pages are
/// unaffected: this only flips chrome CSS variables.
function applyTheme(setting: string | undefined) {
  const resolved: "dark" | "light" =
    setting === "light"
      ? "light"
      : setting === "system" &&
          window.matchMedia("(prefers-color-scheme: light)").matches
        ? "light"
        : "dark";
  if (document.documentElement.dataset.theme !== resolved) {
    document.documentElement.dataset.theme = resolved;
    try {
      localStorage.setItem("vayuna-theme-resolved", resolved);
    } catch { /* ignore */ }
    // Settings swatches show the per-theme accent colour.
    document.querySelectorAll<HTMLElement>(".accent-swatch").forEach((sw) => {
      const a = ACCENTS[sw.dataset.accent ?? ""];
      if (a) sw.style.setProperty("--sw", a[resolved].accent);
    });
  }
  applyAccent(currentAccent);
}

window
  .matchMedia("(prefers-color-scheme: light)")
  .addEventListener("change", () => {
    if (snap?.settings.theme === "system") applyTheme("system");
  });

/// Vayuna mark: a bold wind-swept V — the left arm curves like a gust
/// streaking in, the right arm rises sharp, with two wind lines feeding
/// into it, on a neutral dark squircle. In-browser surfaces are
/// monochrome/neutral: the mark follows the chosen accent (neutral by
/// default); `mono` forces black-and-white (new tab page). The app/taskbar
/// icon keeps its brand colours. `id` keeps gradient ids unique.
function vayunaLogo(size: number, id: string, mono = false): string {
  const c1 = mono ? "#9aa0a6" : "var(--accent)";
  const c2 = mono ? "#e8eaed" : "var(--accent-strong)";
  return `<svg class="vayuna-logo" width="${size}" height="${size}" viewBox="0 0 120 120" fill="none" aria-hidden="true">
    <defs>
      <linearGradient id="vg-${id}" x1="18" y1="102" x2="102" y2="18" gradientUnits="userSpaceOnUse">
        <stop offset="0" style="stop-color:${c1}"/><stop offset="1" style="stop-color:${c2}"/>
      </linearGradient>
    </defs>
    <rect x="4" y="4" width="112" height="112" rx="30" fill="#26282c"/>
    <rect x="4" y="4" width="112" height="112" rx="30" fill="none" stroke="rgba(255,255,255,.14)" stroke-width="2"/>
    <path d="M14 44h26" stroke="url(#vg-${id})" stroke-width="6" stroke-linecap="round" opacity=".45"/>
    <path d="M10 60h22" stroke="url(#vg-${id})" stroke-width="6" stroke-linecap="round" opacity=".28"/>
    <path d="M28 26c7 22 16 44 28 68 2.4 4.8 9.6 4.8 12 0L94 26H74L62 62 48 26z" fill="url(#vg-${id})"/>
    <path d="M62 62 74 26h20L68 94c-2.4 4.8-9.6 4.8-12 0z" fill="#ffffff" opacity=".18"/>
    <circle cx="97" cy="84" r="4" fill="url(#vg-${id})"/>
  </svg>`;
}

// --- overlay (chrome expansion over the page) ---

let overlayShape = "";
function setOverlay(
  height: number,
  force = false,
  shape: { x: number; width: number } | null = null,
) {
  // Internal tab: this webview IS the content area. There is no chrome
  // strip to expand and no region to shape — never invoke set_overlay.
  if (IS_INTERNAL) {
    document.documentElement.style.setProperty(
      "--overlay-h",
      `${window.innerHeight}px`,
    );
    return;
  }
  document.documentElement.style.setProperty("--overlay-h", `${height}px`);
  const shapeKey = shape ? `${shape.x}:${shape.width}` : "";
  if (height === overlayHeight && shapeKey === overlayShape && !force) return;
  overlayHeight = height;
  overlayShape = shapeKey;
  // Sequence number: Tauri commands run on an async runtime and can land
  // out of order (open panel 440 -> close 0 arriving reversed left a
  // stuck empty 440px block over the page). Rust ignores stale seqs.
  // Timestamp-based: a chrome reload resets a plain counter to 0 and
  // Rust would ignore every set_overlay as stale, leaving ghost rects.
  overlaySeq = Math.max(overlaySeq + 1, Date.now());
  void invoke("set_overlay", {
    height,
    seq: overlaySeq,
    x: shape ? shape.x : null,
    width: shape ? shape.width : null,
  });
}

const FULL_PANELS = new Set([
  "bookmarks",
  "settings",
  "history",
  "downloads",
  "extensions",
  "vault",
  "workspaces",
  "tabsearch",
  "reading",
  "sitesettings",
]);

function stripHeight(): number {
  // Internal tab: strip DOM is display:none (offsetHeight 0 would hit
  // the ||36 / ||44 fallbacks and shrink every overlay by 80px).
  if (IS_INTERNAL) return 0;
  return (
    ($("#tab-strip").offsetHeight || 36) +
    ($("#toolbar").offsetHeight || 44) +
    ($("#bookmarks-bar").offsetHeight || 0)
  );
}

/// Tallest overlay that fits below the strip. Every overlay height is
/// clamped to this (JS measurement AND Rust region) so a menu taller
/// than the window scrolls internally instead of revealing a region
/// past the window edge.
function maxOverlayHeight(): number {
  return Math.max(0, window.innerHeight - stripHeight());
}
function clampOverlay(h: number): number {
  return Math.min(Math.max(0, h), maxOverlayHeight());
}
/// Measured height of an overlay element (+ its vertical margins),
/// clamped to the window. Never estimate from item counts.
function measuredOverlay(el: HTMLElement): number {
  if (el.hidden) return 0;
  const cs = getComputedStyle(el);
  const margins =
    (parseFloat(cs.marginTop) || 0) + (parseFloat(cs.marginBottom) || 0);
  return clampOverlay(el.offsetHeight + margins + 4);
}

function fullOverlayHeight(): number {
  return maxOverlayHeight();
}

function panelHeight(): number {
  if (IS_INTERNAL) return window.innerHeight;
  if (panelKind === "reader") return clampOverlay(READER_HEIGHT);
  if (panelKind && FULL_PANELS.has(panelKind)) return fullOverlayHeight();
  return clampOverlay(PANEL_HEIGHT);
}

/// Terminal new-tab page shows when the active tab is about:blank and
/// nothing else (panel/menu/suggestions/find) is using the overlay.
function ntpShouldShow(): boolean {
  // Internal tab: the hash route alone decides (the active tab in the
  // snapshot may be some other tab; vertical/app mode are strip modes).
  if (IS_INTERNAL) return internalRoute === "newtab" && !panelKind;
  if (IS_SIDEPANEL || !snap || panelKind || snap.settings.verticalTabs || snap.appMode) return false;
  if (!contextMenu.hidden || suggestions.length > 0 || !findBar.hidden)
    return false;
  if (dropdownKind || extPopup || activeInternalPage()) return false;
  const tab = activeTab();
  return !!tab && tab.url === "about:blank";
}

/// Pin the suggestions dropdown exactly under the omnibox: same left,
/// same width, 6px below the omnibox pill (Helium/Chrome style).
/// Measured from live rects, so bookmarks-bar mode, pinned-extension
/// buttons, home button, zoom badge, window resize and vertical-tabs
/// all stay correct. Top is relative to #overlay, whose top is the
/// strip bottom. It must never go negative: #overlay is
/// overflow:hidden, so a card overlapping the bookmarks bar (the old
/// negative-top design) had its top row clipped at the strip bottom.
/// Clamp to 6px below the strip bottom instead — with the bookmarks
/// bar visible the card sits fully below it; hidden, it sits 6px
/// below the toolbar, same as the other dropdowns.
function positionSuggestions() {
  // Internal tab: omnibox is hidden (zero rect) — never position from it.
  if (IS_INTERNAL || suggestionsEl.hidden) return;
  const wrap = $("#omnibox-wrap").getBoundingClientRect();
  const overlay = $("#overlay").getBoundingClientRect();
  const left = Math.round(wrap.left - overlay.left);
  const width = Math.round(wrap.width);
  const top = Math.max(6, Math.round(wrap.bottom - overlay.top) + 6);
  suggestionsEl.style.left = `${left}px`;
  suggestionsEl.style.width = `${width}px`;
  suggestionsEl.style.top = `${top}px`;
  suggestionRect = {
    x: Math.round(wrap.left),
    width,
    // Reveal height is measured from the strip bottom (overlay top)
    // to the dropdown's bottom edge + 4px, never the element height
    // alone (top includes the 6px gap below the strip).
    revealHeight: Math.max(0, top + suggestionsEl.offsetHeight + 4),
  };
}

/// The chrome webview expands by the tallest visible overlay component.
function updateOverlay(force = false) {
  if (IS_INTERNAL) {
    // No-op-ish: keep NTP visibility in sync with the route and the
    // overlay CSS var at full height; panel/NTP fill the viewport via
    // CSS (body.internal-only). No set_overlay invoke, ever.
    ntpEl.hidden = !ntpShouldShow();
    document.documentElement.style.setProperty(
      "--overlay-h",
      `${window.innerHeight}px`,
    );
    return;
  }
  const showNtp = ntpShouldShow();
  ntpEl.hidden = !showNtp;
  const internal = !panelKind ? activeInternalPage() : null;
  let height = 0;
  if (showNtp) height = Math.max(height, fullOverlayHeight());
  if (internal) height = Math.max(height, fullOverlayHeight());
  if (panelKind) height = Math.max(height, panelHeight());
  if (dropdownKind) height = Math.max(height, clampOverlay(dropdownHeight));
  if (!findBar.hidden) height = Math.max(height, measuredOverlay(findBar));
  if (suggestions.length > 0) {
    positionSuggestions();
    height = Math.max(height, clampOverlay(suggestionRect.revealHeight));
  }
  if (!permissionBar.hidden)
    height = Math.max(height, measuredOverlay(permissionBar));
  if (!consentBanner.hidden)
    height = Math.max(height, measuredOverlay(consentBanner));
  if (!contextMenu.hidden) height = Math.max(height, clampOverlay(menuHeight));
  if (extPopup) height = Math.max(height, clampOverlay(492));
  height = clampOverlay(height);
  // Shaped reveal: menus/suggestions/find reveal only their own rect.
  let shape: { x: number; width: number } | null = null;
  if (!panelKind && !showNtp && !internal) {
    const W = window.innerWidth;
    const clampShape = (x: number, width: number) => {
      const w = Math.min(width, Math.max(120, W - 8));
      return { x: Math.max(0, Math.min(x, W - w)), width: w };
    };
    if (!permissionBar.hidden || !consentBanner.hidden)
      shape = clampShape(10, W - 20);
    else if (extPopup && !contextMenu.hidden) {
      // Union rect so a notice/menu next to the popup is not clipped
      // by the popup-shaped reveal.
      const x0 = Math.min(extPopup.x - 4, menuX);
      const x1 = Math.max(extPopup.x - 4 + EXT_POPUP_FRAME_W, menuX + 280);
      shape = clampShape(x0, x1 - x0);
    } else if (extPopup) shape = clampShape(extPopup.x - 4, EXT_POPUP_FRAME_W);
    else if (dropdownKind === "main") shape = clampShape(W - 348, 340);
    else if (dropdownKind === "siteinfo") shape = clampShape(siteInfoX, 360);
    else if (dropdownKind) shape = clampShape(W - 368, 360);
    else if (!contextMenu.hidden) shape = clampShape(menuX, 280);
    else if (suggestions.length > 0)
      shape = clampShape(suggestionRect.x, suggestionRect.width);
    else if (!findBar.hidden) shape = clampShape(0, 440);
    else if (!permissionBar.hidden || !consentBanner.hidden)
      shape = clampShape(10, W - 20);
  }
  setOverlay(height, force, shape);
}

function closeMenu() {
  contextMenu.hidden = true;
  contextMenu.innerHTML = "";
  menuHeight = 0;
  updateOverlay();
}

function closeDropdown() {
  if (!dropdownKind) return;
  dropdownKind = null;
  dropdownEl.hidden = true;
  dropdownEl.innerHTML = "";
  dropdownHeight = 0;
  updateOverlay();
}

function clearPanelDom() {
  // Destroy, don't just hide: a rendered settings/history/taskmanager
  // panel is hundreds of DOM nodes + favicon bitmaps retained in the
  // UI renderer for the whole session otherwise. Rebuilt on open.
  panelBody.innerHTML = "";
  panelActions.innerHTML = "";
  panelTitle.textContent = "";
}

function closeOverlay() {
  if (IS_INTERNAL) {
    // This tab IS the page: dismiss transient layers only (notice
    // menu, find bar, suggestions). The route panel/NTP stays on
    // screen — closing the tab is the native strip's job. Callers
    // that navigate (history/bookmark click, autofill, workspace
    // switch) still run their invoke after this.
    closeDropdown();
    hideSuggestions();
    closeMenu();
    findBar.hidden = true;
    updateOverlay(true);
    return;
  }
  closeExtPopup();
  panelKind = null;
  panel.hidden = true;
  panel.classList.remove("full", "internal");
  clearPanelDom();
  closeDropdown();
  consentBanner.hidden = true;
  findBar.hidden = true;
  hideSuggestions();
  closeMenu();
  // If the active tab is an internal page, bring it back on screen.
  syncInternalPage(true);
  updateOverlay(true);
  // Self-heal: re-send the collapsed height shortly after, in case the
  // first command raced with the panel-open command in Rust.
  window.setTimeout(() => {
    if (
      !panelKind && !dropdownKind && contextMenu.hidden &&
      findBar.hidden && suggestions.length === 0 && !extPopup &&
      permissionBar.hidden && consentBanner.hidden
    ) {
      updateOverlay(true);
    }
  }, 350);
}

function hideSuggestions() {
  suggestionSeq++;
  suggestions = [];
  suggestionIndex = -1;
  suggestionsEl.hidden = true;
  suggestionsEl.innerHTML = "";
  updateOverlay();
}

// --- context menu (tab / group) ---

interface MenuItem {
  label: string;
  action?: () => void;
  disabled?: boolean;
  separator?: boolean;
}

function showMenu(x: number, items: MenuItem[]) {
  contextMenu.innerHTML = "";
  for (const item of items) {
    if (item.separator) {
      const sep = document.createElement("div");
      sep.className = "menu-separator";
      contextMenu.appendChild(sep);
      continue;
    }
    const el = document.createElement("button");
    el.className = "menu-item";
    el.textContent = item.label;
    el.disabled = !!item.disabled;
    el.addEventListener("click", () => {
      closeMenu();
      item.action?.();
    });
    contextMenu.appendChild(el);
  }
  contextMenu.hidden = false;
  contextMenu.style.maxHeight = `${Math.max(80, maxOverlayHeight() - 8)}px`;
  contextMenu.style.overflowY = "auto";
  const width = 280;
  menuX = Math.max(4, Math.min(x, window.innerWidth - width - 8));
  contextMenu.style.left = `${menuX}px`;
  // Actual rendered height (separators are shorter than items);
  // overestimating leaves a dark bar under the menu in the shaped region.
  menuHeight = clampOverlay(contextMenu.offsetHeight + 4);
  menuOpenedAt = performance.now();
  updateOverlay();
}

// --- rendering ---

function hostOf(url: string): string | null {
  try {
    return new URL(url).hostname.toLowerCase() || null;
  } catch {
    return null;
  }
}

function tabMenu(tab: Tab, x: number) {
  if (!snap) return;
  const host = hostOf(tab.url);
  const neverSleep = host ? snap.neverSleep.includes(host) : false;
  const items: MenuItem[] = [
    {
      label: "Duplicate tab",
      action: () => void invoke("duplicate_tab", { id: tab.id }),
    },
    {
      label: "Move tab to new window",
      disabled: !!internalPageOf(tab.url) || tab.url === "about:blank",
      action: () =>
        void invoke("move_tab_to_new_window", { id: tab.id }).catch((e) =>
          showNotice(String(e)),
        ),
    },
    {
      label: tab.muted ? "Unmute tab" : "Mute tab",
      action: () => void invoke("toggle_mute_tab", { id: tab.id }),
    },
    {
      label: tab.pinned ? "Unpin tab" : "Pin tab",
      action: () => void invoke("toggle_pin", { id: tab.id }),
    },
    {
      label:
        tab.state === "cold"
          ? "Tab is hibernated (discarded)"
          : "Hibernate tab now",
      disabled: tab.state === "cold",
      action: () =>
        void invoke("hibernate_tab", { id: tab.id }).catch((e) =>
          showNotice(String(e)),
        ),
    },
    {
      label: host
        ? neverSleep
          ? `Allow ${host} to sleep`
          : `Never sleep ${host}`
        : "Never sleep this site",
      disabled: !host,
      action: () => {
        if (host) void invoke("toggle_never_sleep", { host });
      },
    },
    { label: "", separator: true },
    {
      label: "New group with this tab",
      action: () => {
        const name = `Group ${snap!.groups.length + 1}`;
        const color = GROUP_COLORS[snap!.groups.length % GROUP_COLORS.length];
        void invoke("create_group", { name, color, tabId: tab.id });
      },
    },
  ];
  for (const group of snap.groups) {
    if (tab.groupId !== group.id) {
      items.push({
        label: `Add to group “${group.name}”`,
        action: () =>
          void invoke("assign_tab_group", { tabId: tab.id, groupId: group.id }),
      });
    }
  }
  if (tab.groupId !== null) {
    items.push({
      label: "Remove from group",
      action: () =>
        void invoke("assign_tab_group", { tabId: tab.id, groupId: null }),
    });
  }
  items.push(
    {
      label: snap.split ? "Exit split view" : "Open in split view",
      action: () =>
        void invoke("toggle_split", {
          otherId: snap!.split ? null : tab.id === snap!.activeId ? null : tab.id,
        }).catch((e) => showNotice(String(e))),
    },
    { label: "", separator: true },
    {
      label: "Close tab",
      action: () => void invoke("close_tab", { id: tab.id }),
    },
  );
  showMenu(x, items);
}

function groupMenu(group: TabGroup, x: number) {
  const items: MenuItem[] = [
    {
      label: group.collapsed ? "Expand group" : "Collapse group",
      action: () => void invoke("toggle_group_collapsed", { id: group.id }),
    },
    {
      label: "Rename group…",
      action: () => openGroupRename(group),
    },
  ];
  for (const color of GROUP_COLORS) {
    items.push({
      label: `${color === group.color ? "●" : "○"} Colour ${color}`,
      action: () => void invoke("set_group_color", { id: group.id, color }),
    });
  }
  items.push(
    { label: "", separator: true },
    {
      label: "Ungroup all tabs",
      action: () => {
        for (const tab of snap?.tabs.filter((t) => t.groupId === group.id) ??
          []) {
          void invoke("assign_tab_group", { tabId: tab.id, groupId: null });
        }
      },
    },
    {
      label: "Delete group (tabs stay open)",
      action: () => void invoke("delete_group", { id: group.id }),
    },
  );
  showMenu(x, items);
}

function openGroupRename(group: TabGroup) {
  panelKind = "settings";
  panel.classList.remove("internal");
  panel.hidden = false;
  findBar.hidden = true;
  hideSuggestions();
  panelTitle.textContent = "Rename group";
  panelActions.innerHTML = "";
  panelBody.innerHTML = `
    <div class="settings-grid">
      <label for="group-name">Group name</label>
      <input id="group-name" type="text" maxlength="40" />
    </div>`;
  const input = $<HTMLInputElement>("#group-name");
  input.value = group.name;
  updateOverlay();
  input.focus();
  input.select();
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      void invoke("rename_group", { id: group.id, name: input.value });
      closeOverlay();
      void invoke("focus_content");
    }
  });
}

function showNotice(text: string) {
  showMenu(window.innerWidth / 2 - 140, [{ label: text, disabled: true }]);
}

// --- extension toolbar pinning + popups (Chunk C) ---

const PIN_SVG =
  '<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor" aria-hidden="true"><path d="M16 9V4h1a1 1 0 0 0 0-2H7a1 1 0 0 0 0 2h1v5c0 1.66-1.34 3-3 3H4v2h7v7a1 1 0 0 0 2 0v-7h7v-2h-1c-1.66 0-3-1.34-3-3z"/></svg>';

function extIconEl(ext: ExtensionInfo): HTMLElement {
  if (ext.iconDataUrl) {
    const img = document.createElement("img");
    img.className = "ext-icon";
    img.src = ext.iconDataUrl;
    img.alt = "";
    return img;
  }
  const letter = document.createElement("span");
  letter.className = "ext-letter";
  letter.textContent = (ext.name || "E").charAt(0).toUpperCase();
  return letter;
}

function extPinButton(ext: ExtensionInfo, after?: () => void): HTMLButtonElement {
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "ext-pin-btn" + (ext.pinned ? " on" : "");
  btn.innerHTML = PIN_SVG;
  btn.title = ext.pinned
    ? `Unpin ${ext.name} from toolbar`
    : `Pin ${ext.name} to toolbar`;
  btn.addEventListener("click", async (e) => {
    e.stopPropagation();
    await invoke("set_extension_pinned", { id: ext.id, pinned: !ext.pinned })
      .catch((err) => showNotice(String(err)));
    await refreshToolbarExtensions();
    after?.();
  });
  return btn;
}

function closeExtPopup(invokeRust = true) {
  if (!extPopup) return;
  extPopup = null;
  extPopupFrame.hidden = true;
  updateOverlay();
  if (invokeRust) void invoke("close_extension_popup").catch(() => {});
}

async function openExtPopup(ext: ExtensionInfo, anchorX: number) {
  if (IS_INTERNAL) return;
  if (!ext.enabled) {
    showNotice(`${ext.name} is disabled — enable it first.`);
    return;
  }
  if (extPopup?.extId === ext.id) {
    closeExtPopup();
    return;
  }
  closeDropdown();
  closeMenu();
  hideSuggestions();
  const x = snap?.settings.verticalTabs
    ? 248 // right of the 240px chrome column, over the content
    : Math.max(
        4,
        Math.min(anchorX - EXT_POPUP_W + 30, window.innerWidth - EXT_POPUP_FRAME_W - 4),
      );
  // Reveal the frame first so the popup webview lands inside it
  // instead of flashing over the page; cleared below if Rust opens
  // options/extensions instead or errors.
  extPopup = { extId: ext.id, x, tabId: snap?.activeId ?? 0 };
  extPopupFrame.style.left = `${x - 4}px`;
  extPopupFrame.style.height = `${Math.min(488, Math.max(128, maxOverlayHeight() - 4))}px`;
  extPopupFrame.hidden = false;
  updateOverlay(true);
  try {
    const result = await invoke<string>("open_extension_popup", { id: ext.id, x });
    if (result.startsWith("popup:")) {
      if (extPopup?.extId === ext.id) extPopup.label = result.slice(6);
    } else {
      closeExtPopup(false);
      if (result === "extensions") openInternalTab("extensions");
    }
  } catch (e) {
    closeExtPopup(false);
    showNotice(String(e));
  }
}

function extContextMenu(ext: ExtensionInfo, x: number) {
  closeExtPopup();
  const items: MenuItem[] = [];
  if (ext.hasPopup) {
    items.push({
      label: `Open ${ext.name} popup`,
      action: () => void openExtPopup(ext, x + 260),
    });
    items.push({
      label: "Open popup in tab",
      action: () =>
        void invoke("open_extension_page", { id: ext.id, page: "popup" })
          .catch((e) => showNotice(String(e))),
    });
    items.push({
      label: "Open popup file (no extension APIs)",
      action: () =>
        void invoke("open_extension_page", { id: ext.id, page: "popup-file" })
          .catch((e) => showNotice(String(e))),
    });
  }
  if (ext.hasOptions) {
    items.push({
      label: "Options",
      action: () =>
        void invoke("open_extension_page", { id: ext.id, page: "options" })
          .catch((e) => showNotice(String(e))),
    });
  }
  items.push({
    label: ext.pinned ? "Unpin from toolbar" : "Pin to toolbar",
    action: async () => {
      await invoke("set_extension_pinned", { id: ext.id, pinned: !ext.pinned })
        .catch((e) => showNotice(String(e)));
      await refreshToolbarExtensions();
    },
  });
  items.push({
    label: "Manage extensions",
    action: () => openInternalTab("extensions"),
  });
  showMenu(x, items);
}

/// Pinned + enabled extensions in the toolbar, capped at 6; the rest
/// live in the extensions dropdown (Chrome overflow behaviour).
function renderPinnedExtensions() {
  pinnedExtEl.innerHTML = "";
  const pinned = toolbarExtensions.filter((e) => e.pinned && e.enabled);
  for (const ext of pinned.slice(0, 6)) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "pinned-ext-btn";
    btn.title = ext.hasPopup
      ? ext.name
      : ext.hasOptions
        ? `${ext.name} (options)`
        : ext.name;
    btn.appendChild(extIconEl(ext));
    btn.addEventListener("click", () => {
      const rect = btn.getBoundingClientRect();
      void openExtPopup(ext, rect.right);
    });
    btn.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      extContextMenu(ext, e.clientX);
    });
    pinnedExtEl.appendChild(btn);
  }
  if (pinned.length > 6) {
    const more = document.createElement("button");
    more.type = "button";
    more.className = "pinned-ext-btn pinned-ext-more";
    more.textContent = `+${pinned.length - 6}`;
    more.title = `${pinned.length - 6} more pinned extensions (in the extensions menu)`;
    more.addEventListener("click", () => toggleDropdown("extensions"));
    pinnedExtEl.appendChild(more);
  }
}

async function refreshToolbarExtensions() {
  if (IS_INTERNAL) return;
  const report = await invoke<ExtensionsReport>("list_extensions").catch(
    () => null,
  );
  if (!report) return;
  toolbarExtensions = report.extensions;
  renderPinnedExtensions();
}

// Cheap FNV-1a hash for render signatures: building joined strings
// of every tab/bookmark URL on every snapshot emit allocated KBs of
// garbage per title/navigation tick. Hashing is O(n) with zero
// allocation; collision risk only skips one chrome repaint.
function sigHash(parts: (string | number | boolean | null | undefined)[]): number {
  let h = 0x811c9dc5;
  for (const part of parts) {
    const str = String(part ?? "");
    for (let i = 0; i < str.length; i++) {
      h ^= str.charCodeAt(i);
      h = Math.imul(h, 0x01000193);
    }
    h ^= 0x7c;
    h = Math.imul(h, 0x01000193);
  }
  return h >>> 0;
}

let tabsSignature = -1;
function renderTabs() {
  if (!snap) return;
  // Perf: snapshots arrive on navigation/title/audio/download ticks;
  // rebuilding tab DOM (and refetching favicons) when nothing tab-
  // visible changed is wasted chrome-renderer work.
  const signature = sigHash([
    snap.activeId,
    ...snap.tabs.flatMap((t) => [
      t.id, t.url, t.title, t.pinned, t.groupId, t.state, t.loading, t.audio, t.muted, t.crashed,
    ]),
    ...snap.groups.flatMap((g) => [g.id, g.name, g.color, g.collapsed]),
    snap.split ? `${snap.split.leftId}-${snap.split.rightId}` : "",
  ]);
  if (signature === tabsSignature) return;
  tabsSignature = signature;
  // #new-tab lives inside #tabs as the last flex child; preserve the
  // node (and its click listener) across tab DOM rebuilds.
  const newTabBtn = tabsEl.querySelector("#new-tab");
  tabsEl.innerHTML = "";
  const groupsById = new Map(snap.groups.map((g) => [g.id, g]));
  let lastGroupId: number | null | undefined = undefined;

  for (const tab of snap.tabs) {
    const group = tab.groupId !== null ? groupsById.get(tab.groupId) : undefined;
    // Group chip before the first tab of each contiguous group run.
    if (group && tab.groupId !== lastGroupId) {
      const chip = document.createElement("div");
      chip.className = "group-chip" + (group.collapsed ? " collapsed" : "");
      chip.style.background = group.color;
      const count = snap.tabs.filter((t) => t.groupId === group.id).length;
      chip.textContent = `${group.collapsed ? "▸" : "▾"} ${group.name} (${count})`;
      chip.title = `Group “${group.name}” — click to ${group.collapsed ? "expand" : "collapse"}, right-click for options`;
      chip.addEventListener("click", () =>
        void invoke("toggle_group_collapsed", { id: group.id }),
      );
      chip.addEventListener("contextmenu", (e) => {
        e.preventDefault();
        groupMenu(group, e.clientX);
      });
      tabsEl.appendChild(chip);
    }
    lastGroupId = tab.groupId;

    // Collapsed group hides its tabs — except the active tab, always shown.
    if (group?.collapsed && tab.id !== snap.activeId) continue;

    const el = document.createElement("div");
    el.className =
      "tab" +
      (tab.id === snap.activeId ? " active" : "") +
      (tab.pinned ? " pinned" : "") +
      (tab.state === "cold" ? " cold" : "") +
      (tab.state === "suspended" ? " suspended" : "") +
      (tab.crashed ? " crashed" : "") +
      (snap.split &&
      (tab.id === snap.split.leftId || tab.id === snap.split.rightId)
        ? " in-split"
        : "");
    if (group) el.style.boxShadow = `inset 0 -3px 0 ${group.color}`;
    el.title = `${tab.crashed ? "Crashed — reloading…\n" : ""}${tab.title}\n${tab.url}${
      tab.state === "cold"
        ? "\n(discarded — click to reload)"
        : tab.state === "suspended"
          ? "\n(suspended)"
          : ""
    }\nRight-click: tab menu · Middle-click: close`;
    el.dataset.id = String(tab.id);

    if (tab.loading) {
      const spinner = document.createElement("span");
      spinner.className = "tab-spinner";
      el.appendChild(spinner);
    } else if (internalPageOf(tab.url) || tab.url === "about:blank") {
      const mark = document.createElement("span");
      mark.className = "tab-favicon-mark";
      mark.innerHTML = vayunaLogo(16, `tab-${tab.id}`);
      el.appendChild(mark);
    } else {
      const fav = faviconUrl(tab.url);
      if (fav) {
        const img = document.createElement("img");
        img.className = "tab-favicon";
        img.width = 16;
        img.height = 16;
        img.decoding = "async";
        img.src = fav;
        img.alt = "";
        img.onerror = () => {
          const letter = document.createElement("span");
          letter.className = "tab-favicon-letter";
          letter.textContent = (tab.title || "V").charAt(0).toUpperCase();
          img.replaceWith(letter);
        };
        el.appendChild(img);
      } else {
        const letter = document.createElement("span");
        letter.className = "tab-favicon-letter";
        letter.textContent = "V";
        el.appendChild(letter);
      }
    }

    const title = document.createElement("span");
    title.className = "tab-title";
    title.textContent = tab.crashed
      ? "Crashed — reloading…"
      : tab.title || "New tab";
    el.appendChild(title);

    if (tab.audio || tab.muted) {
      const audio = document.createElement("span");
      audio.className = "tab-audio" + (tab.muted ? " muted" : "");
      audio.innerHTML =
        '<svg viewBox="0 0 24 24" width="14" height="14" fill="currentColor"><path d="M3 9v6h4l5 5V4L7 9H3zm13.5 3a4.5 4.5 0 0 0-2.5-4v8a4.5 4.5 0 0 0 2.5-4zM14 3.2v2.1a7 7 0 0 1 0 13.4v2.1a9 9 0 0 0 0-17.6z"/></svg>';
      audio.title = tab.muted ? "Muted — click to unmute" : "Playing audio — click to mute";
      audio.addEventListener("click", (e) => {
        e.stopPropagation();
        void invoke("toggle_mute_tab", { id: tab.id });
      });
      el.appendChild(audio);
    }

    const close = document.createElement("button");
    close.className = "tab-close";
    close.innerHTML =
      '<svg viewBox="0 0 24 24" width="14" height="14" fill="currentColor"><path d="M19 6.41 17.59 5 12 10.59 6.41 5 5 6.41 10.59 12 5 17.59 6.41 19 12 13.41 17.59 19 19 17.59 13.41 12z"/></svg>';
    close.title = "Close tab (Ctrl+W)";
    close.addEventListener("click", (e) => {
      e.stopPropagation();
      void invoke("close_tab", { id: tab.id });
    });
    el.appendChild(close);

    el.addEventListener("click", () => {
      if (tab.id !== snap?.activeId) {
        void invoke("activate_tab", { id: tab.id });
      }
    });
    el.addEventListener("auxclick", (e) => {
      if (e.button === 1) {
        e.preventDefault();
        void invoke("close_tab", { id: tab.id });
      }
    });
    el.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      tabMenu(tab, e.clientX);
    });
    // Drag to reorder (HTML5 drag; Rust persists the new order).
    el.draggable = true;
    el.addEventListener("dragstart", (e) => {
      e.dataTransfer?.setData("text/vayuna-tab", String(tab.id));
      el.classList.add("dragging");
    });
    el.addEventListener("dragend", () => el.classList.remove("dragging"));
    el.addEventListener("dragover", (e) => {
      e.preventDefault();
      el.classList.add("drag-over");
    });
    el.addEventListener("dragleave", () => el.classList.remove("drag-over"));
    el.addEventListener("drop", (e) => {
      e.preventDefault();
      el.classList.remove("drag-over");
      const draggedId = Number(e.dataTransfer?.getData("text/vayuna-tab"));
      if (!draggedId || draggedId === tab.id || !snap) return;
      const toIndex = snap.tabs.findIndex((t) => t.id === tab.id);
      void invoke("reorder_tab", { id: draggedId, toIndex });
    });

    tabsEl.appendChild(el);
    if (tab.id === snap.activeId) {
      el.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
  }
  if (newTabBtn) tabsEl.appendChild(newTabBtn);
}

type BarEntry =
  | { kind: "bookmark"; bm: Bookmark }
  | { kind: "folder"; name: string; items: Bookmark[] };
let barEntries: BarEntry[] = [];

let bookmarksSignature = -1;
function renderBookmarks() {
  if (!snap) return;
  // Perf: skip DOM rebuild + overflow layout (offsetWidth thrash)
  // when bookmarks/visibility/width are unchanged. Width is in the
  // signature so resize still reflows the overflow >> button.
  const signature = sigHash([
    snap.bookmarksBarVisible,
    bookmarksBar.clientWidth,
    ...snap.bookmarks.flatMap((b) => [b.id, b.url, b.title, b.folder]),
  ]);
  if (signature === bookmarksSignature) return;
  bookmarksSignature = signature;
  // Visibility is computed in Rust (mode + has-bookmarks + active
  // tab URL) and carried in the snapshot, so the strip height Rust
  // reserves and what renders here can never diverge.
  bookmarksBar.hidden = !snap.bookmarksBarVisible;
  bookmarksBar.innerHTML = "";
  barEntries = [];
  overflowBookmarks = [];
  // Bar hidden (websites in newtab mode / never): build NO bookmark
  // DOM. Previously every bookmark (user has many) stayed in the UI
  // renderer as a node + favicon bitmap even while invisible.
  if (!snap.bookmarksBarVisible || snap.bookmarks.length === 0) return;
  // Top-level bookmarks inline; folders as one button each (Chrome).
  const folders = new Map<string, Bookmark[]>();
  for (const bm of snap.bookmarks) {
    if (bm.folder) {
      const list = folders.get(bm.folder) ?? [];
      list.push(bm);
      folders.set(bm.folder, list);
    } else {
      barEntries.push({ kind: "bookmark", bm });
    }
  }
  for (const [name, items] of [...folders.entries()].sort((a, b) =>
    a[0].localeCompare(b[0]),
  )) {
    barEntries.push({ kind: "folder", name, items });
  }
  for (const entry of barEntries) {
    const el = document.createElement("div");
    el.className = "bookmark-item";
    if (entry.kind === "folder") {
      el.title = `${entry.name} (${entry.items.length} bookmarks)`;
      el.innerHTML = `<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor" aria-hidden="true"><path d="M10 4H4a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-8z"/></svg>`;
      const label = document.createElement("span");
      label.textContent = entry.name;
      el.appendChild(label);
      const chevron = document.createElement("span");
      chevron.innerHTML = `<svg viewBox="0 0 24 24" width="12" height="12" fill="currentColor" aria-hidden="true"><path d="M7.41 8.59 12 13.17l4.59-4.58L18 10l-6 6-6-6z"/></svg>`;
      chevron.style.display = "inline-flex";
      chevron.style.flex = "none";
      el.appendChild(chevron);
      el.addEventListener("click", () => {
        folderName = entry.name;
        folderBookmarks = entry.items;
        toggleDropdown("folder");
      });
    } else {
      const bm = entry.bm;
      el.title = `${bm.title}\n${bm.url}\nCtrl+click: new tab · Right-click: remove`;
      const fav = faviconUrl(bm.url);
      if (fav) {
        const img = document.createElement("img");
        img.width = 16;
        img.height = 16;
        img.decoding = "async";
        img.src = fav;
        img.alt = "";
        img.onerror = () => img.remove();
        el.appendChild(img);
      }
      const label = document.createElement("span");
      label.textContent = bm.title || bm.url;
      el.appendChild(label);
      el.addEventListener("click", (e) => {
        if (e.ctrlKey || e.metaKey) {
          void invoke("new_tab", { url: bm.url });
        } else {
          void invoke("navigate", { input: bm.url });
        }
      });
      el.addEventListener("auxclick", (e) => {
        if (e.button === 1) {
          e.preventDefault();
          void invoke("new_tab", { url: bm.url });
        }
      });
      el.addEventListener("contextmenu", (e) => {
        e.preventDefault();
        void invoke("remove_bookmark", { id: bm.id });
      });
    }
    bookmarksBar.appendChild(el);
  }
  layoutBookmarksBar();
}

/// Chrome-style overflow: only bookmarks that fit stay on the bar; the
/// rest hide behind a >> button opening a dropdown (like NTP Show More).
function layoutBookmarksBar() {
  if (!snap || bookmarksBar.hidden) { overflowBookmarks = []; return; }
  const items = Array.from(bookmarksBar.querySelectorAll<HTMLElement>(".bookmark-item"));
  for (const el of items) el.style.display = "";
  bookmarksBar.querySelector(".bookmark-overflow")?.remove();
  overflowBookmarks = [];
  const barWidth = bookmarksBar.clientWidth;
  if (!barWidth) return;
  const reserve = 32; // >> button (28) + gap (4)
  let used = 16; // bar padding
  let cut = items.length;
  for (let i = 0; i < items.length; i++) {
    const w = items[i].offsetWidth + 4;
    if (used + w > barWidth - reserve && i < items.length - 0) {
      // Only cut if something actually overflows the full width.
      let total = used;
      for (let j = i; j < items.length; j++) total += items[j].offsetWidth + 4;
      if (total > barWidth - 8) { cut = i; break; }
    }
    used += w;
  }
  if (cut >= items.length) return;
  overflowBookmarks = barEntries
    .slice(cut)
    .flatMap((e) => (e.kind === "folder" ? e.items : [e.bm]));
  // Remove overflow nodes outright (data kept in overflowBookmarks
  // for the >> dropdown); display:none would keep node + favicon
  // bitmap alive in the UI renderer. Resize rebuilds via signature.
  for (let i = cut; i < items.length; i++) items[i].remove();
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "bookmark-overflow";
  btn.title = `${overflowBookmarks.length} more bookmarks`;
  btn.innerHTML = `<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor"><path d="M6.41 6 5 7.41 9.58 12 5 16.59 6.41 18l6-6zM13 6l-1.41 1.41L16.17 12l-4.58 4.59L13 18l6-6z"/></svg>`;
  btn.addEventListener("click", () => toggleDropdown("overflow"));
  bookmarksBar.appendChild(btn);
}

let lastReloadIcon = "";
let lastStarIcon = "";
let lastSiteIcon = "";
function render(next: Snapshot) {
  snap = next;
  if (IS_INTERNAL) {
    document.body.classList.remove("app-mode", "vertical");
    currentAccent = snap.settings.accent ?? "neutral";
    applyTheme(snap.settings.theme);
    if (snap.settings.consentDone) consentBanner.hidden = true;
    syncInternalRoute();
    return;
  }
  document.body.classList.toggle("app-mode", !!snap.appMode);
  document.body.classList.toggle(
    "vertical",
    snap.settings.verticalTabs && !snap.appMode,
  );
  // Extension popup closes when the active tab changes.
  if (extPopup && extPopup.tabId !== snap.activeId) closeExtPopup(false);
  const appTitle = $("#app-title");
  appTitle.hidden = !snap.appMode;
  if (snap.appMode) appTitle.textContent = activeTab()?.title ?? "Vayuna";
  renderTabs();
  if (IS_SIDEPANEL) renderSidePanel();
  renderBookmarks();
  $("#home-btn").hidden = !snap.settings.showHomeButton;

  const tab = activeTab();
  if (document.activeElement !== omnibox) {
    omnibox.value = tab && tab.url !== "about:blank" ? tab.url : "";
  }
  document.title = tab?.title ? `${tab.title} — Vayuna` : "Vayuna";

  const reloadBtn = $("#reload");
  const reloadIcon = tab?.loading
    ? '<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor"><path d="M19 6.41 17.59 5 12 10.59 6.41 5 5 6.41 10.59 12 5 17.59 6.41 19 12 13.41 17.59 19 19 17.59 13.41 12z"/></svg>'
    : '<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor"><path d="M17.65 6.35A8 8 0 1 0 19.73 14h-2.08a6 6 0 1 1-1.41-6.24L13 11h7V4z"/></svg>';
  if (reloadIcon !== lastReloadIcon) {
    lastReloadIcon = reloadIcon;
    reloadBtn.innerHTML = reloadIcon;
  }
  reloadBtn.title = tab?.loading ? "Stop (Esc)" : "Reload (Ctrl+R)";

  const star = $("#bookmark-btn");
  const starIcon = snap.activeBookmarked
    ? '<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor"><path d="M12 17.27 18.18 21l-1.64-7.03L22 9.24l-7.19-.61L12 2 9.19 8.63 2 9.24l5.46 4.73L5.82 21z"/></svg>'
    : '<svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor"><path d="M22 9.24l-7.19-.62L12 2 9.19 8.63 2 9.24l5.46 4.73L5.82 21 12 17.27 18.18 21l-1.63-7.03z"/></svg>';
  if (starIcon !== lastStarIcon) {
    lastStarIcon = starIcon;
    star.innerHTML = starIcon;
  }
  star.classList.toggle("on", snap.activeBookmarked);

  const zoomBadge = $<HTMLButtonElement>("#zoom-badge");
  zoomBadge.hidden =
    Math.abs(snap.activeZoom - snap.defaultZoomFactor) < 0.01;
  zoomBadge.textContent = `${Math.round(snap.activeZoom * 100)}%`;
  zoomBadge.title = `Reset zoom to ${Math.round(snap.defaultZoomFactor * 100)}% (page zoom default)`;

  const activeDownloads = snap.downloads.filter(
    (d) => d.state === "downloading",
  );
  const dlBadge = $("#dl-badge");
  dlBadge.hidden = activeDownloads.length === 0;
  dlBadge.textContent = String(activeDownloads.length);
  const dlProgress = $("#dl-progress");
  const dlFill = $("#dl-progress-fill");
  dlProgress.hidden = activeDownloads.length === 0;
  if (activeDownloads.length > 0) {
    const received = activeDownloads.reduce((a, d) => a + Math.max(0, d.receivedBytes), 0);
    const total = activeDownloads.reduce((a, d) => a + Math.max(0, d.totalBytes), 0);
    const pct = total > 0 ? Math.min(100, (received / total) * 100) : 40;
    dlFill.style.width = `${pct}%`;
    dlFill.classList.toggle("indeterminate", total <= 0);
    $("#downloads-btn").title = total > 0
      ? `Downloading… ${Math.round(pct)}% (${fmtBytes(received)} of ${fmtBytes(total)})`
      : "Downloading…";
  } else {
    $("#downloads-btn").title = "Downloads (Ctrl+J)";
  }
  const siteBtn = $("#site-info-btn");
  const secure = tab?.url.startsWith("https://");
  const internal = !tab || tab.url === "about:blank" || !!internalPageOf(tab.url);
  const siteIcon = internal
    ? '<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor"><path d="M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20zm1 15h-2v-6h2zm0-8h-2V7h2z"/></svg>'
    : secure
      ? '<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor"><path d="M18 8h-1V6a5 5 0 0 0-10 0v2H6a2 2 0 0 0-2 2v10a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V10a2 2 0 0 0-2-2zm-6 9a2 2 0 1 1 0-4 2 2 0 0 1 0 4zm3.1-9H8.9V6a3.1 3.1 0 0 1 6.2 0z"/></svg>'
      : '<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor"><path d="M12 2 1 21h22zm1 14h-2v2h2zm0-6h-2v4h2z"/></svg>';
  if (siteIcon !== lastSiteIcon) {
    lastSiteIcon = siteIcon;
    siteBtn.innerHTML = siteIcon;
  }
  siteBtn.classList.toggle("insecure", !internal && !secure);

  const badge = $("#args-badge");
  const where = [
    snap.profileName !== "Default" ? snap.profileName : "",
    snap.activeWorkspace ? `ws:${snap.activeWorkspace}` : "",
    snap.split ? "split" : "",
  ].filter(Boolean).join(" · ");
  badge.textContent =
    (where ? `${where} · ` : "") +
    (snap.safeMode ? "safe mode (no GPU args)" : snap.args);
  badge.title = `WebView2 args: ${snap.args}`;

  currentAccent = snap.settings.accent ?? "neutral";
  applyTheme(snap.settings.theme);
  syncInternalPage();
  if (dropdownKind === "downloads") { renderDownloadsDropdown(); dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4); }
  syncNtp();

  // Overlay watchdog: if no overlay component is visible, force Rust back
  // to collapsed height on every state render (throttled). Self-heals any
  // JS/Rust overlay desync within a second of the next state change.
  const now = Date.now();
  if (
    !panelKind &&
    findBar.hidden &&
    suggestions.length === 0 &&
    permissionBar.hidden &&
    consentBanner.hidden &&
    contextMenu.hidden &&
    !dropdownKind &&
    !extPopup &&
    !activeInternalPage() &&
    ntpEl.hidden &&
    now - lastOverlaySync > 1000
  ) {
    lastOverlaySync = now;
    updateOverlay(true);
  }
}

// --- new tab page (clean black & white, pure CSS/SVG, no images) ---

let ntpSignature: number | string = "";
// History aggregated per host (schema has no visit-count column, so
// frequency is derived from history rows).
let ntpHistory: { url: string; title: string; host: string; count: number }[] = [];
let ntpHistoryLoaded = false;
let ntpExpanded = false;
let ntpWasShowing = false;
const NTP_TILE_LIMIT = 14;

function loadNtpHistory() {
  void invoke<HistoryEntry[]>("history_list", { limit: 500 })
    .then((entries) => {
      const byHost = new Map<string, { url: string; title: string; host: string; count: number }>();
      for (const e of entries) { // newest first
        const host = hostOf(e.url);
        if (!host) continue;
        const cur = byHost.get(host);
        if (cur) cur.count += 1;
        else byHost.set(host, { url: e.url, title: e.title || host, host, count: 1 });
      }
      ntpHistory = [...byHost.values()]; // recent-first order preserved
      ntpSignature = ""; // force rebuild with history tiles
      syncNtp();
    })
    .catch(() => {});
}

function syncNtp() {
  if (!snap) return;
  const show = ntpShouldShow();
  if (!show) {
    ntpExpanded = false; // expansion resets on new NTP
    // Destroy NTP DOM + aggregated history while browsing: tiles,
    // favicon bitmaps and the 500-entry history aggregate otherwise
    // sit in the UI renderer all session. Rebuilt/reloaded on show
    // (loadNtpHistory runs on the show transition below).
    if (ntpWasShowing) {
      ntpEl.innerHTML = "";
      ntpSignature = "";
      ntpHistory = [];
    }
  }
  if (show && !ntpWasShowing && ntpHistoryLoaded) loadNtpHistory();
  ntpWasShowing = show;
  const status = ntpEl.querySelector<HTMLElement>(".ntp-status");
  if (status) {
    status.textContent =
      `${snap.tabs.length} tab${snap.tabs.length === 1 ? "" : "s"} open` +
      ` · ${snap.blockedCount} trackers blocked` +
      ` · profile ${snap.profileName}`;
  }
  const signature = sigHash([
    ...snap.bookmarks.map((b) => b.url),
    ...ntpHistory.flatMap((h) => [h.host, h.count]),
    ntpExpanded ? "expanded" : "collapsed",
  ]);
  if (show && signature !== ntpSignature) {
    ntpSignature = signature;
    renderNtp();
  }
  if (show && !ntpHistoryLoaded) {
    ntpHistoryLoaded = true;
    loadNtpHistory();
  }
  updateOverlay();
}

function renderNtp() {
  if (!snap) return;
  const defaults = [
    { url: "https://www.youtube.com", title: "YouTube" },
    { url: "https://github.com", title: "GitHub" },
    { url: "https://duckduckgo.com", title: "DuckDuckGo" },
    { url: "https://en.wikipedia.org", title: "Wikipedia" },
  ];
  // Mix: frequent (most-visited hosts) first, then recent, then
  // bookmarks — deduped by host so one site never takes two boxes.
  const tiles: { url: string; title: string; tag: string }[] = [];
  const seenHosts = new Set<string>();
  const push = (url: string, title: string, tag: string) => {
    const host = hostOf(url) || url;
    if (seenHosts.has(host)) return;
    seenHosts.add(host);
    tiles.push({ url, title: title || host, tag });
  };
  const frequent = ntpHistory.filter((h) => h.count >= 3)
    .sort((a, b) => b.count - a.count).slice(0, 7);
  for (const h of frequent) push(h.url, h.title, "frequent");
  for (const h of ntpHistory) push(h.url, h.title, "recent");
  for (const b of snap.bookmarks) push(b.url, b.title, "bookmark");
  if (tiles.length < 4) for (const d of defaults) push(d.url, d.title, "shortcut");

  const hasMore = tiles.length > NTP_TILE_LIMIT;
  const visible = ntpExpanded ? tiles : tiles.slice(0, NTP_TILE_LIMIT);
  const tileHtml = visible.map((t) => {
    const fav = faviconUrl(t.url);
    const letter = escapeHtml((t.title || "V").charAt(0).toUpperCase());
    return `<button type="button" class="ntp-tile" data-url="${escapeHtml(t.url)}" title="${escapeHtml(t.url)}">
      <span class="ntp-tile-icon">${fav ? `<img width="22" height="22" decoding="async" src="${escapeHtml(fav)}" alt="" onerror="this.replaceWith(document.createTextNode('${letter}'))" />` : letter}</span>
      <span class="ntp-tile-name">${escapeHtml(t.title)}</span>
      <span class="ntp-tile-tag">${t.tag}</span>
    </button>`;
  }).join("");
  const moreHtml = hasMore
    ? `<button type="button" class="ntp-tile ntp-tile-more" id="ntp-more">
        <span class="ntp-tile-icon">${ntpExpanded ? "−" : "+"}</span>
        <span class="ntp-tile-name">${ntpExpanded ? "Show Less" : "Show More"}</span>
        <span class="ntp-tile-tag">${ntpExpanded ? `${NTP_TILE_LIMIT} boxes` : `${tiles.length - NTP_TILE_LIMIT} more`}</span>
      </button>`
    : "";
  ntpEl.innerHTML = `
    <div class="ntp-inner">
      <div class="ntp-logo-wrap">${vayunaLogo(104, "ntp", true)}</div>
      <div class="ntp-wordmark">VAYUNA</div>
      <div class="ntp-tagline">The wind-fast browser</div>
      <form class="ntp-prompt" id="ntp-form">
        <svg class="ntp-search-icon" viewBox="0 0 24 24" width="18" height="18" fill="currentColor" aria-hidden="true"><path d="M15.5 14h-.79l-.28-.27a6.5 6.5 0 1 0-.7.7l.27.28v.79l5 4.99L20.49 19zm-6 0A4.5 4.5 0 1 1 14 9.5 4.5 4.5 0 0 1 9.5 14z"/></svg>
        <input id="ntp-input" type="text" spellcheck="false" autocomplete="off"
          placeholder="Search or type a URL" />
      </form>
      <div class="ntp-tiles">${tileHtml}${moreHtml}</div>
      <div class="ntp-status"></div>
      <div class="ntp-footer">vayuna v${VAYUNA_VERSION} · tauri + rust + webview2 · no telemetry, ever</div>
      <div class="ntp-madeby">made by <a href="${GITHUB_URL}" id="ntp-github">SRIYANK</a></div>
    </div>`;
  const input = ntpEl.querySelector<HTMLInputElement>("#ntp-input")!;
  ntpEl.querySelector<HTMLFormElement>("#ntp-form")!.addEventListener("submit", (e) => {
    e.preventDefault();
    const value = input.value.trim();
    if (value) void invoke("navigate", { input: value });
  });
  ntpEl.querySelectorAll<HTMLElement>(".ntp-tile[data-url]").forEach((tile) => {
    tile.addEventListener("click", (e) => {
      const url = tile.dataset.url!;
      if ((e as MouseEvent).ctrlKey || (e as MouseEvent).metaKey)
        void invoke("new_tab", { url });
      else void invoke("navigate", { input: url });
    });
  });
  ntpEl.querySelector<HTMLElement>("#ntp-more")?.addEventListener("click", () => {
    ntpExpanded = !ntpExpanded;
    ntpSignature = "";
    syncNtp();
    if (!ntpExpanded) ntpEl.scrollTop = 0;
  });
  ntpEl.querySelector<HTMLElement>("#ntp-github")?.addEventListener("click", (e) => {
    e.preventDefault();
    if ((e as MouseEvent).ctrlKey || (e as MouseEvent).metaKey)
      void invoke("new_tab", { url: GITHUB_URL });
    else void invoke("navigate", { input: GITHUB_URL });
  });
  const status = ntpEl.querySelector<HTMLElement>(".ntp-status");
  if (status && snap) {
    status.textContent =
      `${snap.tabs.length} tab${snap.tabs.length === 1 ? "" : "s"} open` +
      ` · ${snap.blockedCount} trackers blocked` +
      ` · profile ${snap.profileName}`;
  }
}


// --- internal pages as tabs (vayuna://settings etc.) ---

let renderedInternalPage: InternalPage | null = null;

function renderInternalPage(page: InternalPage) {
  panel.hidden = false;
  panel.classList.add("full", "internal");
  panelBody.scrollTop = 0;
  if (page === "settings") renderSettingsPanel();
  else if (page === "downloads") renderDownloadsPanel();
  else if (page === "history") void renderHistoryPanel();
  else if (page === "extensions") void renderExtensionsPanel();
  else if (page === "benchmark") renderBenchmarkPanel();
  else if (page === "reading") void renderReadingPanel();
  else if (page === "sitesettings") void renderSiteSettingsPanel();
  else if (page === "taskmanager") renderTaskManagerPanel();
  else renderBookmarksPanel();
  requestAnimationFrame(() => updateOverlay(true));
}

/// Open the hash route in this internal tab: internal pages and the
/// former panels render into #panel at full viewport height, newtab
/// renders the NTP. Reused on load, on hashchange (Rust reusing the
/// webview for another internal page) and on the first snapshot.
function openInternalRoute(route: InternalRoute) {
  internalRoute = route;
  // Routes that fetch their own data can render before the first
  // snapshot; the rest guard on !snap and must re-render once it
  // arrives (syncInternalRoute), or they would stay blank.
  internalRouteRendered =
    !!snap ||
    route === "vault" ||
    route === "tabsearch" ||
    route === "addresses" ||
    route === "taskmanager";
  if (route !== "taskmanager") stopTaskManagerRefresh();
  // Transient chrome layers never carry across routes.
  dropdownKind = null;
  dropdownEl.hidden = true;
  dropdownEl.innerHTML = "";
  dropdownHeight = 0;
  contextMenu.hidden = true;
  contextMenu.innerHTML = "";
  menuHeight = 0;
  suggestions = [];
  suggestionIndex = -1;
  suggestionsEl.hidden = true;
  suggestionsEl.innerHTML = "";
  findBar.hidden = true;
  extPopup = null;
  extPopupFrame.hidden = true;
  if (route !== "newtab") consentBanner.hidden = true;
  document.title = `${INTERNAL_ROUTE_TITLES[route]} — Vayuna`;

  if (route === "newtab") {
    panelKind = null;
    renderedInternalPage = null;
    panel.hidden = true;
    panel.classList.remove("full", "internal");
    clearPanelDom();
    ntpEl.hidden = false;
    syncNtp();
    updateOverlay(true);
    return;
  }
  // Destroy NTP DOM/history aggregate when leaving the NTP route.
  ntpEl.hidden = true;
  ntpEl.innerHTML = "";
  ntpSignature = "";
  ntpHistory = [];
  ntpWasShowing = false;
  panel.hidden = false;
  panelBody.scrollTop = 0;
  if ((INTERNAL_PAGES as string[]).includes(route)) {
    panelKind = null;
    renderedInternalPage = route as InternalPage;
    renderInternalPage(route as InternalPage);
  } else {
    // Former overlay panel as a full-height page. Header stays
    // visible (title + reader A-/A+ actions live there); the close
    // button is hidden by CSS — this is a tab now.
    renderedInternalPage = null;
    panelKind = route as Exclude<PanelKind, null>;
    panel.classList.add("full");
    panel.classList.remove("internal");
    if (route === "vault") void renderVaultPanel();
    else if (route === "workspaces") {
      internalWorkspacesSig = workspacesSig();
      renderWorkspacesPanel();
    }
    else if (route === "tabsearch") renderTabSearchPanel();
    else if (route === "reader") void renderReaderPanel();
    else if (route === "addresses") void renderAddressesPanel();
    else renderConsentPanel();
    requestAnimationFrame(() => updateOverlay(true));
  }
  updateOverlay(true);
}

/// Snapshot-driven route sync for internal tabs: render once (when the
/// snapshot first lands), then only live-update downloads and the NTP
/// status/tiles. Everything else keeps scroll/focus/typed input.
function syncInternalRoute(force = false) {
  if (!IS_INTERNAL || !internalRoute) return;
  if (
    force ||
    !internalRouteRendered ||
    (internalRoute !== "newtab" && panel.hidden)
  ) {
    openInternalRoute(internalRoute);
    return;
  }
  if (internalRoute === "downloads") renderDownloadsPanel();
  else if (internalRoute === "newtab") syncNtp();
  else if (
    internalRoute === "workspaces" &&
    workspacesSig() !== internalWorkspacesSig
  ) {
    openInternalRoute(internalRoute);
  }
}

/// Keep the overlay in sync with the active tab's internal page.
/// Rebuilds only when the page changes (or forced, e.g. after a panel
/// that was covering it closes) so settings scroll/focus survive
/// snapshot renders.
function syncInternalPage(force = false) {
  if (IS_INTERNAL) {
    syncInternalRoute(force);
    return;
  }
  if (IS_SIDEPANEL) return;
  const page = activeInternalPage();
  // Task manager sampling runs only while its page is the visible
  // internal page: switching tabs / opening a panel stops the timer
  // (zero background CPU — it is a perf feature, not a cost).
  if (page !== "taskmanager" || panelKind) stopTaskManagerRefresh();
  if (panelKind) return; // explicit panel covers it; restored on close
  if (!page) {
    if (renderedInternalPage) {
      renderedInternalPage = null;
      panel.hidden = true;
      panel.classList.remove("full", "internal");
      clearPanelDom();
    }
    return;
  }
  if (force || renderedInternalPage !== page || panel.hidden) {
    renderedInternalPage = page;
    renderInternalPage(page);
  } else if (page === "downloads") {
    renderDownloadsPanel(); // live progress, cheap
  }
}

const BOOKMARKS_BAR_MODES: [string, string][] = [
  ["always", "Always show"],
  ["newtab", "Only on new tab page"],
  ["never", "Never show"],
];

function bookmarksBarModeSelect(): HTMLSelectElement {
  const select = document.createElement("select");
  select.className = "panel-actions-select";
  select.title = "Bookmarks bar (Ctrl+Shift+B cycles)";
  for (const [value, label] of BOOKMARKS_BAR_MODES) {
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = label;
    select.appendChild(opt);
  }
  select.value = snap?.settings.bookmarksBarMode ?? "newtab";
  select.addEventListener("change", async () => {
    if (!snap) return;
    render(await invoke<Snapshot>("set_settings", {
      settings: { ...snap.settings, bookmarksBarMode: select.value },
    }));
    if (effectivePanelKind() === "bookmarks") renderBookmarksPanel();
  });
  return select;
}

function renderBookmarksPanel() {
  if (!snap) return;
  panelTitle.textContent = "Bookmarks";
  panelActions.innerHTML = "";
  panelBody.innerHTML = "";
  const wrap = document.createElement("div");
  wrap.className = "internal-list";
  // Controls live in the body: internal pages hide the panel header.
  const toolbar = document.createElement("div");
  toolbar.className = "panel-toolbar";
  const modeLabel = document.createElement("span");
  modeLabel.className = "hint";
  modeLabel.textContent = "Bookmarks bar:";
  toolbar.appendChild(modeLabel);
  toolbar.appendChild(bookmarksBarModeSelect());
  const exportBtn = document.createElement("button");
  exportBtn.className = "row-btn";
  exportBtn.textContent = "Export HTML";
  exportBtn.title = "Netscape bookmark file (Chrome/Firefox import format), saved to your downloads folder";
  exportBtn.addEventListener("click", async () => {
    try {
      const path = await invoke<string>("export_bookmarks");
      showNotice(`Bookmarks exported: ${path}`);
    } catch (e) {
      showNotice(String(e));
    }
  });
  toolbar.appendChild(exportBtn);
  wrap.appendChild(toolbar);
  if (snap.bookmarks.length === 0) {
    wrap.innerHTML = `<div class="panel-empty">No bookmarks yet. Press Ctrl+D on a page to bookmark it.</div>`;
  }
  const groups = new Map<string, Bookmark[]>();
  for (const bm of snap.bookmarks) {
    const key = bm.folder || "";
    const list = groups.get(key) ?? [];
    list.push(bm);
    groups.set(key, list);
  }
  const folderNames = [...groups.keys()].sort((a, b) =>
    a === "" ? -1 : b === "" ? 1 : a.localeCompare(b),
  );
  for (const folder of folderNames) {
    if (folder) {
      const h = document.createElement("h3");
      h.className = "settings-h";
      h.textContent = folder;
      wrap.appendChild(h);
    }
    for (const bm of groups.get(folder)!) {
      const row = document.createElement("div");
      row.className = "list-row";
      const fav = faviconUrl(bm.url);
      row.innerHTML = `${fav ? `<img class="row-favicon" width="16" height="16" decoding="async" src="${escapeHtml(fav)}" alt="" onerror="this.remove()" />` : ""}
        <div class="row-main">
          <div class="row-title">${escapeHtml(bm.title || bm.url)}</div>
          <div class="row-sub">${escapeHtml(bm.url)}</div>
        </div>`;
      const folderInput = document.createElement("input");
      folderInput.className = "folder-input";
      folderInput.placeholder = "Folder";
      folderInput.value = bm.folder;
      folderInput.title = "Folder name (empty = top level). Enter to save.";
      folderInput.addEventListener("click", (e) => e.stopPropagation());
      folderInput.addEventListener("keydown", async (e) => {
        e.stopPropagation();
        if (e.key === "Enter") {
          await invoke("set_bookmark_folder", { id: bm.id, folder: folderInput.value });
          render(await invoke<Snapshot>("get_state"));
          if (effectivePanelKind() === "bookmarks") renderBookmarksPanel();
        }
      });
      folderInput.addEventListener("blur", async () => {
        if (folderInput.value.trim() !== bm.folder) {
          await invoke("set_bookmark_folder", { id: bm.id, folder: folderInput.value });
          render(await invoke<Snapshot>("get_state"));
          if (effectivePanelKind() === "bookmarks") renderBookmarksPanel();
        }
      });
      row.appendChild(folderInput);
      const del = document.createElement("button");
      del.className = "row-btn";
      del.textContent = "Remove";
      del.addEventListener("click", async (e) => {
        e.stopPropagation();
        await invoke("remove_bookmark", { id: bm.id });
        render(await invoke<Snapshot>("get_state"));
        if (effectivePanelKind() === "bookmarks") renderBookmarksPanel();
      });
      row.appendChild(del);
      row.addEventListener("click", (e) => {
        if (e.ctrlKey || e.metaKey) void invoke("new_tab", { url: bm.url });
        else void invoke("navigate", { input: bm.url });
      });
      wrap.appendChild(row);
    }
  }
  panelBody.appendChild(wrap);
}


interface SiteSettingsData {
  permissions: PermissionRule[];
  adblockExceptions: string[];
  neverSleep: string[];
  zoom: { host: string; factor: number }[];
}

/// vayuna://sitesettings — every per-host rule Vayuna remembers,
/// grouped by host, with revoke/remove and an add form. Stores:
/// permissions, adblock exceptions, never-sleep, per-host zoom.
/// Clear cookies/data reuses the site-info clear_site_data command.
async function renderSiteSettingsPanel() {
  panelTitle.textContent = "Site settings";
  panelActions.innerHTML = "";
  const data = await invoke<SiteSettingsData>("site_settings_data").catch(
    (): SiteSettingsData => ({
      permissions: [], adblockExceptions: [], neverSleep: [], zoom: [],
    }),
  );
  if (effectivePanelKind() !== "sitesettings") return;
  panelBody.innerHTML = "";
  const wrap = document.createElement("div");
  wrap.className = "internal-list";

  const intro = document.createElement("div");
  intro.className = "hint";
  intro.style.marginBottom = "14px";
  intro.textContent =
    "Per-site rules Vayuna remembers. Unknown permission requests are " +
    "denied until you allow them. Revoking takes effect on the next " +
    "request / reload.";
  wrap.appendChild(intro);

  // Add-a-rule form.
  const addCard = document.createElement("section");
  addCard.className = "set-card";
  addCard.innerHTML = `
    <h2 class="set-sec-title">Add a site rule</h2>
    <div class="ext-install">
      <input id="ss-host" type="text" spellcheck="false" placeholder="example.com" />
      <select id="ss-kind" class="panel-actions-select">
        <option value="never-sleep">Never sleep</option>
        <option value="adblock-exception">Adblock exception (allow ads)</option>
        <option value="camera">Camera</option>
        <option value="microphone">Microphone</option>
        <option value="geolocation">Location</option>
        <option value="notifications">Notifications</option>
        <option value="clipboard-read">Clipboard read</option>
      </select>
      <select id="ss-decision" class="panel-actions-select" hidden>
        <option value="allow">Allow</option>
        <option value="block">Block</option>
      </select>
      <button id="ss-add" class="row-btn">Add</button>
    </div>
    <div class="hint" id="ss-add-result"></div>`;
  wrap.appendChild(addCard);
  const kindSel = addCard.querySelector<HTMLSelectElement>("#ss-kind")!;
  const decisionSel = addCard.querySelector<HTMLSelectElement>("#ss-decision")!;
  kindSel.addEventListener("change", () => {
    decisionSel.hidden =
      kindSel.value === "never-sleep" || kindSel.value === "adblock-exception";
  });
  const refresh = async () => {
    render(await invoke<Snapshot>("get_state"));
    if (effectivePanelKind() === "sitesettings") void renderSiteSettingsPanel();
  };
  addCard.querySelector("#ss-add")!.addEventListener("click", async () => {
    const host = addCard
      .querySelector<HTMLInputElement>("#ss-host")!
      .value.trim()
      .toLowerCase()
      .replace(/^https?:\/\//, "")
      .replace(/\/.*$/, "");
    const result = addCard.querySelector<HTMLElement>("#ss-add-result")!;
    if (!host || !host.includes(".")) {
      result.textContent = "Enter a host like example.com first.";
      return;
    }
    if (kindSel.value === "never-sleep") {
      await invoke("set_never_sleep", { host, enabled: true });
    } else if (kindSel.value === "adblock-exception") {
      await invoke("set_adblock_exception", { host, enabled: true });
    } else {
      await invoke("set_permission", {
        host, kind: kindSel.value, decision: decisionSel.value,
        tabId: null, reload: false,
      });
    }
    await refresh();
  });

  // Group every store by host.
  const hosts = new Map<string, string[]>();
  const note = (host: string, label: string) => {
    const list = hosts.get(host) ?? [];
    list.push(label);
    hosts.set(host, list);
  };
  for (const p of data.permissions) note(p.host, `${p.kind}: ${p.decision}`);
  for (const h of data.adblockExceptions) note(h, "adblock off");
  for (const h of data.neverSleep) note(h, "never sleep");
  for (const z of data.zoom) note(z.host, `zoom ${Math.round(z.factor * 100)}%`);

  if (hosts.size === 0) {
    const empty = document.createElement("div");
    empty.className = "panel-empty";
    empty.textContent =
      "No per-site rules yet. They appear here when a site asks for a " +
      "permission, or you add one above.";
    wrap.appendChild(empty);
  }
  for (const host of [...hosts.keys()].sort()) {
    const card = document.createElement("section");
    card.className = "set-card";
    const head = document.createElement("div");
    head.className = "set-row";
    head.innerHTML = `<div class="set-text"><label>${escapeHtml(host)}</label>
      <div class="hint">${escapeHtml(hosts.get(host)!.join(" · "))}</div></div>`;
    const clearBtn = document.createElement("button");
    clearBtn.className = "row-btn";
    clearBtn.textContent = "Clear cookies & data";
    clearBtn.addEventListener("click", async () => {
      try {
        showNotice(await invoke<string>("clear_site_data", { host }));
      } catch (e) {
        showNotice(String(e));
      }
      await refresh();
    });
    head.appendChild(clearBtn);
    card.appendChild(head);

    const ruleRow = (label: string, btnLabel: string, action: () => Promise<unknown>) => {
      const row = document.createElement("div");
      row.className = "set-row";
      row.innerHTML = `<div class="set-text"><label>${escapeHtml(label)}</label></div>`;
      const btn = document.createElement("button");
      btn.className = "row-btn";
      btn.textContent = btnLabel;
      btn.addEventListener("click", async () => {
        await action();
        await refresh();
      });
      row.appendChild(btn);
      card.appendChild(row);
    };
    for (const p of data.permissions.filter((x) => x.host === host)) {
      ruleRow(`${p.kind} — ${p.decision}`, "Revoke", () =>
        invoke("delete_permission", { host, kind: p.kind }));
    }
    if (data.adblockExceptions.includes(host)) {
      ruleRow("Ad/tracker blocking off on this site", "Re-enable blocking", () =>
        invoke("set_adblock_exception", { host, enabled: false }));
    }
    if (data.neverSleep.includes(host)) {
      ruleRow("Never sleep (exempt from suspend/discard)", "Allow sleep", () =>
        invoke("set_never_sleep", { host, enabled: false }));
    }
    const zoom = data.zoom.find((z) => z.host === host);
    if (zoom) {
      ruleRow(`Zoom ${Math.round(zoom.factor * 100)}%`, "Reset to default", () =>
        invoke("remove_zoom", { host }));
    }
    wrap.appendChild(card);
  }
  panelBody.appendChild(wrap);
}

interface ReadingItem {
  id: number;
  url: string;
  title: string;
  addedAt: number;
  read: boolean;
}

async function renderReadingPanel() {
  panelTitle.textContent = "Reading list";
  panelActions.innerHTML = "";
  const add = document.createElement("button");
  add.textContent = "Add current page";
  add.addEventListener("click", async () => {
    const ok = await invoke<boolean>("reading_add_current");
    showNotice(ok ? "Added to reading list." : "Open a web page first.");
    void renderReadingPanel();
  });
  panelActions.appendChild(add);
  const items = await invoke<ReadingItem[]>("reading_list").catch(() => []);
  if (effectivePanelKind() !== "reading") return;
  panelBody.innerHTML = "";
  const wrap = document.createElement("div");
  wrap.className = "internal-list";
  if (items.length === 0) {
    wrap.innerHTML = `<div class="panel-empty">Nothing saved yet. Use the menu → "Add to reading list" on any page.</div>`;
  }
  for (const item of items) {
    const row = document.createElement("div");
    row.className = "list-row";
    const fav = faviconUrl(item.url);
    row.innerHTML = `${fav ? `<img class="row-favicon" width="16" height="16" decoding="async" src="${escapeHtml(fav)}" alt="" onerror="this.remove()" />` : ""}
      <div class="row-main">
        <div class="row-title">${escapeHtml(item.title || item.url)}${item.read ? ' <span class="mv-badge">Read</span>' : ""}</div>
        <div class="row-sub">${escapeHtml(item.url)} · ${escapeHtml(new Date(item.addedAt * 1000).toLocaleString())}</div>
      </div>`;
    const toggle = document.createElement("button");
    toggle.className = "row-btn";
    toggle.textContent = item.read ? "Mark unread" : "Mark read";
    toggle.addEventListener("click", async (e) => {
      e.stopPropagation();
      await invoke("reading_set_read", { id: item.id, read: !item.read });
      void renderReadingPanel();
    });
    row.appendChild(toggle);
    const del = document.createElement("button");
    del.className = "row-btn";
    del.textContent = "Remove";
    del.addEventListener("click", async (e) => {
      e.stopPropagation();
      await invoke("reading_remove", { id: item.id });
      void renderReadingPanel();
    });
    row.appendChild(del);
    row.addEventListener("click", (e) => {
      if (e.ctrlKey || e.metaKey) void invoke("new_tab", { url: item.url });
      else void invoke("navigate", { input: item.url });
    });
    wrap.appendChild(row);
  }
  panelBody.appendChild(wrap);
}

function gpuPresetLabel(id: string): string {
  switch (id) {
    case "balanced": return "Balanced";
    case "maxfps": return "Fast (stable)";
    case "experimental": return "Experimental GPU";
    case "experimental-vulkan": return "Experimental Vulkan";
    case "safe": return "Safe";
    case "safe-env": return "Safe (VAYUNA_SAFE_MODE)";
    case "env-override": return "Env override (VAYUNA_BROWSER_ARGS)";
    default: return id;
  }
}

function openGpuStatus() {
  // WebView2 supports edge://gpu in a content tab (Microsoft's own
  // WebView2 feedback threads use it to verify GPU flags). If a future
  // runtime blocks internal schemes, the tab simply fails to load and
  // Settings -> About still shows the exact args this launch used.
  void invoke("new_tab", { url: "edge://gpu" }).catch((e) =>
    showNotice(`Could not open edge://gpu: ${String(e)}`));
}

function renderBenchmarkPanel() {
  if (!snap) return;
  panelTitle.textContent = "Benchmark";
  panelActions.innerHTML = "";
  const tests: { name: string; url: string; note: string }[] = [
    { name: "FishGL Aquarium — 500 fish", url: "https://webglsamples.org/aquarium/aquarium.html?numFish=500", note: "WebGL frame rate. The headline Vayuna vs Thorium test." },
    { name: "FishGL Aquarium — 1000 fish", url: "https://webglsamples.org/aquarium/aquarium.html?numFish=1000", note: "Heavier WebGL load; separates GPU presets." },
    { name: "MotionMark 1.3", url: "https://browserbench.org/MotionMark1.3/", note: "Graphics / animation throughput." },
    { name: "Speedometer 3", url: "https://browserbench.org/Speedometer3.0/", note: "Web-app responsiveness (DOM/JS). Higher is better." },
    { name: "JetStream 2", url: "https://browserbench.org/JetStream2.2/", note: "JavaScript / WebAssembly performance. Higher is better." },
  ];
  panelBody.innerHTML = `
    <div class="internal-list">
      <div class="set-card">
        <h2 class="set-sec-title">Benchmarks</h2>
        <div class="hint" style="margin-bottom:12px">
          Protocol for honest numbers: use a <strong>release build</strong>
          (<code>npm run tauri build</code>), same window size and zoom (100%)
          in every browser, 30s warm-up, 60s measurement, 3 runs alternating
          browsers, report the median. Compare against Thorium / Jello /
          Helium / Edge. GPU preset changes (Settings → Performance) apply
          after restart. For FishGL: restart between presets, same window
          size, note whether fps sits at the display refresh (vsync cap)
          or above it — a capped result measures the monitor, not the GPU.
        </div>
        <div class="set-row"><div class="set-text"><label>Active GPU preset</label>
          <div class="hint">Selected preset in Settings may differ until restart.</div></div>
          <span class="set-value">${escapeHtml(gpuPresetLabel(snap.activeGpuPreset))}</span></div>
        <div class="set-row"><div class="set-text"><label>Active browser args</label>
          <div class="hint">Exact AdditionalBrowserArguments for this launch.</div></div>
          <span class="set-value set-args">${escapeHtml(snap.args)}</span></div>
        <div class="set-row"><div class="set-text"><label>GPU status</label>
          <div class="hint">edge://gpu — verify ANGLE backend, rasterization, compositing and blocklist status actually took effect.</div></div>
          <button class="row-btn" id="bench-gpu-status">Open edge://gpu</button></div>
        ${tests.map((t) => `
          <div class="set-row"><div class="set-text"><label>${t.name}</label>
            <div class="hint">${t.note}</div></div>
            <button class="row-btn bench-open" data-url="${t.url}">Open in tab</button></div>`).join("")}
      </div>
    </div>`;
  panelBody.querySelector("#bench-gpu-status")?.addEventListener("click", openGpuStatus);
  panelBody.querySelectorAll<HTMLElement>(".bench-open").forEach((btn) => {
    btn.addEventListener("click", () =>
      void invoke("new_tab", { url: btn.dataset.url! }));
  });
}

// --- task manager (vayuna://taskmanager, Shift+Esc) ---

interface TaskRow {
  name: string;
  kind: string;
  group: string; // "tabs" | "browser" (Helium/Chrome grouping)
  pid: number;
  cpuPercent: number | null;
  memoryBytes: number;
  privateBytes: number;
  tabId: number | null;
  tabTitle: string | null;
  tabUrl: string | null;
  canEnd: boolean;
}

interface TaskManagerData {
  rows: TaskRow[];
  totalCpuPercent: number | null;
  totalMemoryBytes: number;
  totalPrivateBytes: number;
  processCount: number;
  source: string;
  note: string | null;
}

type TaskSortKey = "name" | "memoryBytes" | "privateBytes" | "cpuPercent" | "pid";
let taskSortKey: TaskSortKey = "memoryBytes";
let taskSortDesc = true;
let taskManagerTimer: number | null = null;
let taskManagerInFlight = false;
type TaskGroup = "tabs" | "browser" | "all";
// Helium defaults to Tabs & extensions; totals line always shows
// the full-browser total so the grouped view never understates RAM.
let taskGroup: TaskGroup = "tabs";
let taskManagerLast: TaskManagerData | null = null;

function stopTaskManagerRefresh() {
  if (taskManagerTimer !== null) {
    window.clearInterval(taskManagerTimer);
    taskManagerTimer = null;
  }
}

function fmtCpu(v: number | null): string {
  return v === null ? "—" : `${v.toFixed(1)}%`;
}

function renderTaskManagerPanel() {
  panelTitle.textContent = "Task manager";
  panelActions.innerHTML = "";
  panelBody.innerHTML = `
    <div class="internal-list tm-wrap">
      <div class="set-card">
        <h2 class="set-sec-title">Task manager</h2>
        <div class="hint" style="margin-bottom:12px">
          Every process Vayuna owns, live. Memory is private working
          set (resident RAM, same metric as Windows Task Manager);
          Private is committed private bytes including paged-out
          memory, so it reads higher. CPU is % of total machine (all
          cores). Updates every second while this page is open —
          sampling stops when you switch away.
        </div>
        <div class="tm-groups" role="tablist">
          <button class="tm-group-btn" data-group="tabs" role="tab">Tabs &amp; extensions</button>
          <button class="tm-group-btn" data-group="browser" role="tab">Browser</button>
          <button class="tm-group-btn" data-group="all" role="tab">All tasks</button>
        </div>
        <div class="tm-totals" id="tm-totals">Sampling…</div>
        <table class="tm-table">
          <thead><tr>
            <th data-sort="name" class="tm-task">Task</th>
            <th data-sort="memoryBytes" class="tm-num">Memory</th>
            <th data-sort="privateBytes" class="tm-num">Private</th>
            <th data-sort="cpuPercent" class="tm-num">CPU</th>
            <th data-sort="pid" class="tm-num">PID</th>
            <th class="tm-act"></th>
          </tr></thead>
          <tbody id="tm-rows"></tbody>
        </table>
        <div class="hint tm-note" id="tm-note"></div>
      </div>
    </div>`;

  const paint = (data: TaskManagerData) => {
    const totals = panelBody.querySelector<HTMLElement>("#tm-totals");
    const tbody = panelBody.querySelector<HTMLElement>("#tm-rows");
    const note = panelBody.querySelector<HTMLElement>("#tm-note");
    if (!totals || !tbody || !note) return;
    panelBody
      .querySelectorAll<HTMLButtonElement>(".tm-group-btn")
      .forEach((btn) => {
        const active = btn.dataset.group === taskGroup;
        btn.classList.toggle("tm-group-active", active);
        btn.setAttribute("aria-selected", String(active));
      });
    const visible =
      taskGroup === "all"
        ? data.rows
        : data.rows.filter((r) => r.group === taskGroup);
    const groupMemory = visible.reduce((sum, r) => sum + r.memoryBytes, 0);
    const groupCpuValues = visible
      .map((r) => r.cpuPercent)
      .filter((v): v is number => v !== null);
    const groupCpu = groupCpuValues.length
      ? groupCpuValues.reduce((a, b) => a + b, 0)
      : null;
    const groupLabel =
      taskGroup === "tabs"
        ? "Tabs & extensions"
        : taskGroup === "browser"
          ? "Browser"
          : "All tasks";
    totals.innerHTML =
      (taskGroup === "all"
        ? ""
        : `<strong>${groupLabel}: ${visible.length} processes</strong>` +
          ` · <strong>${fmtBytes(groupMemory)}</strong> memory` +
          ` · <strong>${fmtCpu(groupCpu)}</strong> CPU<br>`) +
      `<strong>All Vayuna: ${data.processCount} processes</strong>` +
      ` · <strong>${fmtBytes(data.totalMemoryBytes)}</strong> memory` +
      ` · ${fmtBytes(data.totalPrivateBytes)} private` +
      ` · <strong>${fmtCpu(data.totalCpuPercent)}</strong> total CPU` +
      ` <span class="tm-source">(${escapeHtml(data.source)})</span>`;
    const rows = [...visible].sort((a, b) => {
      const av = a[taskSortKey];
      const bv = b[taskSortKey];
      const cmp =
        typeof av === "string" && typeof bv === "string"
          ? av.localeCompare(bv)
          : (typeof av === "number" ? av : -1) -
            (typeof bv === "number" ? bv : -1);
      return taskSortDesc ? -cmp : cmp;
    });
    tbody.innerHTML = rows.length
      ? rows
          .map((r) => {
            const sub = r.tabUrl
              ? `<div class="tm-sub">${escapeHtml(r.tabUrl)}</div>`
              : "";
            const end = r.canEnd && r.tabId !== null
              ? `<button class="row-btn tm-end" data-tab="${r.tabId}" title="Close this tab (restorable with Ctrl+Shift+T)">End process</button>`
              : "";
            return `<tr>
              <td class="tm-task"><span class="tm-kind tm-kind-${escapeHtml(r.kind)}"></span>${escapeHtml(r.name)}${sub}</td>
              <td class="tm-num">${fmtBytes(r.memoryBytes)}</td>
              <td class="tm-num">${fmtBytes(r.privateBytes)}</td>
              <td class="tm-num">${fmtCpu(r.cpuPercent)}</td>
              <td class="tm-num tm-pid">${r.pid}</td>
              <td class="tm-act">${end}</td>
            </tr>`;
          })
          .join("")
      : `<tr><td class="tm-empty" colspan="6">No processes in this group.</td></tr>`;
    tbody.querySelectorAll<HTMLButtonElement>(".tm-end").forEach((btn) => {
      btn.addEventListener("click", async () => {
        btn.disabled = true;
        try {
          await invoke("task_manager_end", { tabId: Number(btn.dataset.tab) });
        } catch (e) {
          showNotice(String(e));
        }
        void refresh();
      });
    });
    note.textContent =
      (data.note ? `${data.note} ` : "") +
      "Tabs & extensions matches Helium/Chrome's first view; " +
      "Browser holds the shell, WebView2 browser/GPU/" +
      "utility and idle renderers. All Vayuna totals above always " +
      "cover every process. WebView2 child processes appear as " +
      "msedgewebview2.exe in Windows Task Manager's Details tab. " +
      "End process closes the tab (Ctrl+Shift+T restores it); " +
      "browser/GPU/utility processes can't be ended individually.";
    panelBody.querySelectorAll<HTMLElement>(".tm-table th[data-sort]").forEach((th) => {
      const key = th.dataset.sort as TaskSortKey;
      th.classList.toggle("tm-sorted", key === taskSortKey);
      th.dataset.dir = key === taskSortKey ? (taskSortDesc ? "▼" : "▲") : "";
    });
  };

  const refresh = async () => {
    if (taskManagerInFlight) return;
    if (effectivePanelKind() !== "taskmanager") {
      stopTaskManagerRefresh();
      return;
    }
    taskManagerInFlight = true;
    try {
      // Bounded wait: a wedged sample must not freeze the page on
      // "Sampling…" forever. Rust also guards in-flight and
      // returns its cached sample, so the next tick recovers.
      const data = await Promise.race([
        invoke<TaskManagerData>("task_manager_data"),
        new Promise<never>((_, reject) =>
          window.setTimeout(
            () => reject(new Error("sampling timed out")),
            5000,
          ),
        ),
      ]);
      if (effectivePanelKind() !== "taskmanager") return;
      taskManagerLast = data;
      paint(data);
    } catch (e) {
      const totals = panelBody.querySelector<HTMLElement>("#tm-totals");
      if (totals) totals.textContent = `Task manager unavailable: ${String(e)}`;
    } finally {
      taskManagerInFlight = false;
    }
  };

  panelBody
    .querySelectorAll<HTMLButtonElement>(".tm-group-btn")
    .forEach((btn) => {
      btn.addEventListener("click", () => {
        taskGroup = btn.dataset.group as TaskGroup;
        // Instant regroup from the last sample; next 1s tick refreshes.
        if (taskManagerLast) paint(taskManagerLast);
        else void refresh();
      });
    });
  panelBody.querySelectorAll<HTMLElement>(".tm-table th[data-sort]").forEach((th) => {
    th.addEventListener("click", () => {
      const key = th.dataset.sort as TaskSortKey;
      if (taskSortKey === key) taskSortDesc = !taskSortDesc;
      else {
        taskSortKey = key;
        taskSortDesc = key !== "name";
      }
      if (taskManagerLast) paint(taskManagerLast);
      else void refresh();
    });
  });

  void refresh();
  stopTaskManagerRefresh();
  taskManagerTimer = window.setInterval(() => void refresh(), 1000);
}

// --- minified toolbar dropdowns (Chrome-style) ---

function toggleDropdown(kind: Exclude<DropdownKind, null>) {
  // Internal tab: toolbar dropdowns belong to the native strip.
  if (IS_INTERNAL) return;
  if (dropdownKind === kind) {
    closeDropdown();
    return;
  }
  closeMenu();
  hideSuggestions();
  closeExtPopup();
  dropdownKind = kind;
  dropdownOpenedAt = performance.now();
  dropdownEl.hidden = false;
  dropdownEl.style.maxHeight = `${Math.max(80, maxOverlayHeight() - 8)}px`;
  dropdownEl.classList.toggle("main-menu", kind === "main");
  dropdownEl.classList.toggle("site-info", kind === "siteinfo");
  if (kind === "siteinfo") {
    siteInfoX = Math.max(8, Math.round($("#omnibox-wrap").getBoundingClientRect().left));
    dropdownEl.style.left = `${siteInfoX}px`;
  } else {
    dropdownEl.style.left = "";
  }
  if (kind === "downloads") renderDownloadsDropdown();
  else if (kind === "bookmarks") renderBookmarksDropdown();
  else if (kind === "overflow") renderOverflowDropdown();
  else if (kind === "folder") renderFolderDropdown();
  else if (kind === "main") renderMainMenu();
  else if (kind === "siteinfo") void renderSiteInfo();
  else void renderExtensionsDropdown();
  dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4);
  updateOverlay(true);
}

function dropdownShell(title: string, footerLabel: string, footerPage: InternalPage): HTMLElement {
  dropdownEl.innerHTML = `
    <div class="dd-head">${escapeHtml(title)}</div>
    <div class="dd-body"></div>
    <button type="button" class="dd-footer">${escapeHtml(footerLabel)}</button>`;
  dropdownEl.querySelector(".dd-footer")!.addEventListener("click", () => {
    closeDropdown();
    openInternalTab(footerPage);
  });
  return dropdownEl.querySelector<HTMLElement>(".dd-body")!;
}

function ddRow(title: string, sub: string): HTMLDivElement {
  const row = document.createElement("div");
  row.className = "dd-row";
  row.innerHTML = `<div class="row-main">
      <div class="row-title">${escapeHtml(title)}</div>
      <div class="row-sub">${escapeHtml(sub)}</div>
    </div>`;
  return row;
}

function renderDownloadsDropdown() {
  if (!snap) return;
  const body = dropdownShell("Downloads", "Open downloads page", "downloads");
  if (snap.downloads.length === 0) {
    body.innerHTML = `<div class="dd-empty">No downloads yet.</div>`;
    return;
  }
  for (const dl of snap.downloads.slice(0, 6)) {
    const row = ddRow(dl.filename, `${dl.state} · ${new Date(dl.startedAt * 1000).toLocaleString()}`);
    if (dl.state === "downloading" || dl.state === "paused") {
      const prog = document.createElement("div");
      prog.innerHTML = downloadProgressHtml(dl);
      row.querySelector(".row-main")?.appendChild(prog);
      const mk = (label: string, action: string) => {
        const b = document.createElement("button");
        b.className = "row-btn";
        b.textContent = label;
        b.addEventListener("click", async (e) => {
          e.stopPropagation();
          try { await invoke("download_action", { url: dl.url, action }); }
          catch (err) { showNotice(String(err)); }
          render(await invoke<Snapshot>("get_state"));
          if (dropdownKind === "downloads") {
            renderDownloadsDropdown();
            dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4);
            updateOverlay(true);
          }
        });
        row.appendChild(b);
      };
      if (dl.state === "downloading") mk("Pause", "pause");
      else mk("Resume", "resume");
      mk("Cancel", "cancel");
    }
    if (dl.state === "complete") {
      row.classList.add("clickable");
      row.title = "Open file";
      row.addEventListener("click", () => {
        closeDropdown();
        void invoke("open_download", { path: dl.path });
      });
    }
    body.appendChild(row);
  }
}

function renderBookmarksDropdown() {
  if (!snap) return;
  const body = dropdownShell("Bookmarks", "Open bookmarks page", "bookmarks");
  if (snap.bookmarks.length === 0) {
    body.innerHTML = `<div class="dd-empty">No bookmarks yet. Ctrl+D bookmarks this page.</div>`;
    return;
  }
  for (const bm of snap.bookmarks.slice(0, 8)) {
    const row = ddRow(bm.title || bm.url, bm.url);
    row.classList.add("clickable");
    row.addEventListener("click", (e) => {
      closeDropdown();
      if (e.ctrlKey || e.metaKey) void invoke("new_tab", { url: bm.url });
      else void invoke("navigate", { input: bm.url });
    });
    body.appendChild(row);
  }
}

function renderOverflowDropdown() {
  const body = dropdownShell("More bookmarks", "Open bookmarks page", "bookmarks");
  if (overflowBookmarks.length === 0) {
    body.innerHTML = `<div class="dd-empty">Nothing hidden.</div>`;
    return;
  }
  for (const bm of overflowBookmarks) {
    const row = ddRow(bm.title || bm.url, bm.url);
    row.classList.add("clickable");
    row.addEventListener("click", (e) => {
      closeDropdown();
      if (e.ctrlKey || e.metaKey) void invoke("new_tab", { url: bm.url });
      else void invoke("navigate", { input: bm.url });
    });
    row.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      void invoke("remove_bookmark", { id: bm.id });
    });
    body.appendChild(row);
  }
}

function renderFolderDropdown() {
  const body = dropdownShell(folderName || "Folder", "Open bookmarks page", "bookmarks");
  for (const bm of folderBookmarks) {
    const row = ddRow(bm.title || bm.url, bm.url);
    row.classList.add("clickable");
    row.addEventListener("click", (e) => {
      closeDropdown();
      if (e.ctrlKey || e.metaKey) void invoke("new_tab", { url: bm.url });
      else void invoke("navigate", { input: bm.url });
    });
    row.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      void invoke("remove_bookmark", { id: bm.id });
    });
    body.appendChild(row);
  }
}

async function renderExtensionsDropdown() {
  const body = dropdownShell("Extensions", "Manage extensions", "extensions");
  body.innerHTML = `<div class="dd-empty">Loading…</div>`;
  dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4);
  updateOverlay(true);
  const report = await invoke<ExtensionsReport>("list_extensions");
  if (dropdownKind !== "extensions") return;
  toolbarExtensions = report.extensions;
  renderPinnedExtensions();
  body.innerHTML = "";
  if (report.extensions.length === 0) {
    body.innerHTML = `<div class="dd-empty">No extensions installed. uBlock Origin Lite (MV3) works — install it from Manage extensions, then pin it here.</div>`;
  }
  const pinnedCount = report.extensions.filter((e) => e.pinned && e.enabled).length;
  if (pinnedCount > 6) {
    const note = document.createElement("div");
    note.className = "dd-empty";
    note.textContent = `${pinnedCount} pinned — the first 6 show in the toolbar, the rest live here. Click an extension to open its popup.`;
    body.appendChild(note);
  }
  for (const ext of report.extensions) {
    const row = ddRow(
      ext.name,
      `${ext.version} · MV${ext.manifestVersion}${ext.hasPopup ? " · popup" : ext.hasOptions ? " · options" : ""}${ext.enabled ? "" : " · disabled"}${ext.lastError ? " · " + ext.lastError : ""}`,
    );
    row.classList.add("clickable");
    row.title = ext.hasPopup
      ? `Open ${ext.name} popup`
      : ext.hasOptions
        ? `Open ${ext.name} options`
        : ext.name;
    row.prepend(extIconEl(ext));
    row.addEventListener("click", () => {
      void openExtPopup(ext, window.innerWidth - 16);
    });
    row.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      extContextMenu(ext, e.clientX);
    });
    row.appendChild(extPinButton(ext, () => void renderExtensionsDropdown()));
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.className = "set-switch";
    toggle.checked = ext.enabled;
    toggle.title = ext.enabled ? "Disable" : "Enable";
    toggle.addEventListener("click", (e) => e.stopPropagation());
    toggle.addEventListener("change", async () => {
      await invoke("set_extension_enabled", { id: ext.id, enabled: toggle.checked });
      await refreshToolbarExtensions();
    });
    row.appendChild(toggle);
    body.appendChild(row);
  }
  dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4);
  updateOverlay(true);
}


// --- hamburger main menu + site info (Chrome-style dropdowns) ---

interface MainMenuItem {
  label: string;
  icon: string;
  shortcut?: string;
  action?: () => void;
  separator?: boolean;
  disabled?: boolean;
}

const MI = {
  tab: "M19 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V5a2 2 0 0 0-2-2zm0 16H5V8h14zM7 5h4v2H7z",
  incognito: "M12 2a5 5 0 0 1 5 5v1h3a2 2 0 0 1 2 2v3a4 4 0 0 1-4 4h-.5a4 4 0 0 1-3.2-1.6L12 12.9l-2.3 2.5A4 4 0 0 1 6.5 17H6a4 4 0 0 1-4-4v-3a2 2 0 0 1 2-2h3V7a5 5 0 0 1 5-5z",
  history: "M13 3a9 9 0 0 0-9 9H1l4 4 4-4H6a7 7 0 1 1 7 7 7 7 0 0 1-7-7H4a9 9 0 1 0 9-9zm-1 5v5l4.28 2.54.72-1.21-3.5-2.08V8z",
  download: "M19 9h-4V3H9v6H5l7 7zM5 18v2h14v-2z",
  bookmark: "M17 3H7a2 2 0 0 0-2 2v16l7-3 7 3V5a2 2 0 0 0-2-2zm0 15-7-3-7 3V5h14z",
  puzzle: "M20.5 11H19V7a2 2 0 0 0-2-2h-4V3.5a2.5 2.5 0 0 0-5 0V5H4a2 2 0 0 0-2 2v3.5a2.5 2.5 0 0 0 0 5V19a2 2 0 0 0 2 2h3.5a2.5 2.5 0 0 0 5 0H17a2 2 0 0 0 2-2v-4h1.5a2.5 2.5 0 0 0 0-5z",
  reader: "M18 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V4a2 2 0 0 0-2-2zM6 4h5v8l-2.5-1.5L6 12z",
  translate: "M12.87 15.07l-2.54-2.51.03-.03A14.2 14.2 0 0 0 18.2 6h1.8V4h-6V2h-2v2H5.83v2h1.66a11.4 11.4 0 0 0 2.04 3.91l-2.63 2.63 1.41 1.41 2.66-2.66a13.7 13.7 0 0 0 2.35 1.69l-1.45 1.09zM5.6 6h5.72a12.6 12.6 0 0 1-2.85 3.83A10.4 10.4 0 0 1 5.6 6zm13.4 12h-1.85l-1.34-3.4h-3.62L10.85 18H9l3.83-9.6h1.34zm-4.05-4.8L13.5 9.55l-1.45 3.65z",
  key: "M12.65 10A6 6 0 1 0 7 16.65V22h3v-3h3v-3h3l1.35-1.35A6 6 0 0 0 12.65 10zM7 14a2 2 0 1 1 0-4 2 2 0 0 1 0 4z",
  split: "M3 5v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2zm8 14H5V5h6zm8 0h-6V5h6z",
  side: "M3 5v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2zm14 14h-2V5h2z",
  folder: "M10 4H4a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-8z",
  search: "M15.5 14h-.79l-.28-.27a6.5 6.5 0 1 0-.7.7l.27.28v.79l5 4.99L20.49 19zm-6 0A4.5 4.5 0 1 1 14 9.5 4.5 4.5 0 0 1 9.5 14z",
  gear: "M19.14 12.94a7.07 7.07 0 0 0 0-1.88l2.03-1.58-1.93-3.34-2.4.96a7.03 7.03 0 0 0-1.62-.94L14.85 3H9.15l-.36 2.6a7.03 7.03 0 0 0-1.62.94l-2.4-.96-1.93 3.34 2.03 1.58a7.07 7.07 0 0 0 0 1.88l-2.03 1.58 1.93 3.34 2.4-.96c.49.38 1.03.7 1.62.94l.36 2.6h5.7l.36-2.6c.59-.24 1.13-.56 1.62-.94l2.4.96 1.93-3.34zM12 15.5A3.5 3.5 0 1 1 15.5 12 3.5 3.5 0 0 1 12 15.5z",
  print: "M19 8H5a3 3 0 0 0-3 3v6h4v4h12v-4h4v-6a3 3 0 0 0-3-3zm-3 11H8v-5h8zm3-7a1 1 0 1 1 0-2 1 1 0 0 1 0 2zm-1-9H6v4h12z",
  find: "M15.5 14h-.79l-.28-.27a6.5 6.5 0 1 0-.7.7l.27.28v.79l5 4.99L20.49 19zm-6 0A4.5 4.5 0 1 1 14 9.5 4.5 4.5 0 0 1 9.5 14z",
  pip: "M19 7h-8v6h8zm2-4H3a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h18a2 2 0 0 0 2-2V5a2 2 0 0 0-2-2zm0 16H3V5h18z",
  code: "M9.4 16.6 4.8 12l4.6-4.6L8 6l-6 6 6 6zm5.2 0 4.6-4.6-4.6-4.6L16 6l6 6-6 6z",
  trash: "M6 19a2 2 0 0 0 2 2h8a2 2 0 0 0 2-2V7H6zM19 4h-3.5l-1-1h-5l-1 1H5v2h14z",
  save: "M17 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V7l-4-4zm-5 16a3 3 0 1 1 0-6 3 3 0 0 1 0 6zm3-10H5V5h10z",
  full: "M7 14H5v5h5v-2H7zm-2-4h2V7h3V5H5zm12 7h-3v2h5v-5h-2zM14 5v2h3v3h2V5z",
  home: "M10 20v-6h4v6h5v-8h3L12 3 2 12h3v8z",
  chart: "M5 9.2h3V19H5V9.2zM10.6 5h2.8v14h-2.8V5zm5.6 8H19v6h-2.8v-6z",
};

function mainMenuItems(): MainMenuItem[] {
  const zoomPct = Math.round((snap?.activeZoom ?? 1) * 100);
  return [
    { label: "New tab", icon: MI.tab, shortcut: "Ctrl+T", action: () => void invoke("new_tab", { url: null }) },
    { label: "New window", icon: MI.tab, shortcut: "Ctrl+N", action: () => void invoke("new_window").catch((e) => showNotice(String(e))) },
    { label: "New incognito window", icon: MI.incognito, shortcut: "Ctrl+Shift+N", action: () => void invoke("open_incognito_window", { url: null }) },
    { label: "", icon: "", separator: true },
    { label: "History", icon: MI.history, shortcut: "Ctrl+H", action: () => openInternalTab("history") },
    { label: "Downloads", icon: MI.download, shortcut: "Ctrl+J", action: () => openInternalTab("downloads") },
    { label: "Bookmarks", icon: MI.bookmark, shortcut: "Ctrl+Shift+O", action: () => openInternalTab("bookmarks") },
    { label: "Reading list", icon: MI.reader, action: () => openInternalTab("reading") },
    { label: "Add to reading list", icon: MI.bookmark, action: () => void invoke<boolean>("reading_add_current").then((ok) => showNotice(ok ? "Added to reading list." : "Open a web page first.")) },
    { label: "Extensions", icon: MI.puzzle, action: () => openInternalTab("extensions") },
    { label: "Site settings", icon: MI.gear, action: () => openInternalTab("sitesettings") },
    { label: "Task manager", icon: MI.chart, shortcut: "Shift+Esc", action: () => openInternalTab("taskmanager") },
    { label: "", icon: "", separator: true },
    { label: "Reader mode", icon: MI.reader, shortcut: "Ctrl+Shift+R", action: () => openPanel("reader") },
    { label: "Translate page", icon: MI.translate, action: () => void invoke("translate_active").catch((e) => showNotice(String(e))) },
    { label: "Password vault", icon: MI.key, action: () => openPanel("vault") },
    { label: "Fill address", icon: MI.home, action: () => void fillAddressAction() },
    { label: "Create desktop shortcut", icon: MI.save, action: () => void createShortcutAction(false) },
    { label: "Install as app (desktop shortcut)", icon: MI.full, action: () => void createShortcutAction(true) },
    { label: "Split view", icon: MI.split, action: () => void invoke("toggle_split", { otherId: null }).catch((e) => showNotice(String(e))) },
    { label: "Side panel", icon: MI.side, shortcut: "Ctrl+Shift+S", action: () => void invoke("toggle_side_panel") },
    { label: "Workspaces", icon: MI.folder, action: () => openPanel("workspaces") },
    { label: "Search tabs", icon: MI.search, shortcut: "Ctrl+Shift+A", action: () => openPanel("tabsearch") },
    { label: "", icon: "", separator: true },
    { label: `Zoom ${zoomPct}%`, icon: MI.search, shortcut: "Ctrl +/−/0", action: () => void invoke("zoom", { direction: 0 }) },
    { label: "Find in page", icon: MI.find, shortcut: "Ctrl+F", action: () => openFind() },
    { label: "Print", icon: MI.print, shortcut: "Ctrl+P", action: () => void invoke("print_page") },
    { label: "Save page", icon: MI.save, shortcut: "Ctrl+S", action: () => void invoke("save_page").catch((e) => showNotice(String(e))) },
    { label: "Screenshot page", icon: MI.pip, action: () => void invoke<string>("screenshot_page").then((path) => showNotice(`Screenshot saved: ${path}`)).catch((e) => showNotice(String(e))) },
    { label: "Picture in picture", icon: MI.pip, action: () => void invoke("picture_in_picture").catch((e) => showNotice(String(e))) },
    { label: "View source", icon: MI.code, action: () => { const t = activeTab(); if (t && !internalPageOf(t.url)) void invoke("navigate", { input: `view-source:${t.url}` }); } },
    { label: "Developer tools", icon: MI.code, shortcut: "F12", action: () => void invoke("open_devtools").catch((e) => showNotice(String(e))) },
    { label: "Fullscreen", icon: MI.full, shortcut: "F11", action: () => void toggleFullscreen() },
    { label: "", icon: "", separator: true },
    { label: "Clear browsing data", icon: MI.trash, shortcut: "Ctrl+Shift+Del", action: () => openClearData() },
    { label: "Settings", icon: MI.gear, action: () => openInternalTab("settings") },
  ];
}

function renderMainMenu() {
  dropdownEl.classList.add("main-menu");
  dropdownEl.innerHTML = "";
  const body = document.createElement("div");
  body.className = "dd-body main-menu-body";
  for (const item of mainMenuItems()) {
    if (item.separator) {
      const sep = document.createElement("div");
      sep.className = "menu-separator";
      body.appendChild(sep);
      continue;
    }
    const el = document.createElement("button");
    el.className = "main-menu-item";
    el.disabled = !!item.disabled;
    el.innerHTML = `<svg viewBox="0 0 24 24" width="18" height="18" fill="currentColor" aria-hidden="true"><path d="${item.icon}"/></svg><span class="mm-label">${escapeHtml(item.label)}</span>${item.shortcut ? `<span class="mm-shortcut">${escapeHtml(item.shortcut)}</span>` : ""}`;
    el.addEventListener("click", () => {
      closeDropdown();
      item.action?.();
    });
    body.appendChild(el);
  }
  // Zoom row with +/- controls.
  const zoomRow = document.createElement("div");
  zoomRow.className = "main-menu-zoom";
  zoomRow.innerHTML = `<span>Zoom</span><button type="button" data-z="-1">−</button><span class="mm-zoom-pct">${Math.round((snap?.activeZoom ?? 1) * 100)}%</span><button type="button" data-z="1">+</button><button type="button" data-z="0">Reset</button>`;
  zoomRow.querySelectorAll<HTMLButtonElement>("button").forEach((b) => {
    b.addEventListener("click", async () => {
      await invoke("zoom", { direction: Number(b.dataset.z) });
      render(await invoke<Snapshot>("get_state"));
      if (dropdownKind === "main") { renderMainMenu(); dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4); updateOverlay(true); }
    });
  });
  body.appendChild(zoomRow);
  dropdownEl.appendChild(body);
}

function openClearData() {
  openInternalTab("settings");
  window.setTimeout(() => {
    document.getElementById("set-sec-privacy")?.scrollIntoView({ behavior: "smooth" });
    document.getElementById("clear-data-box")?.scrollIntoView({ behavior: "smooth", block: "center" });
  }, 350);
}

async function renderSiteInfo() {
  dropdownEl.classList.remove("main-menu");
  const tab = activeTab();
  const host = tab ? hostOf(tab.url) : null;
  const secure = tab?.url.startsWith("https://");
  const body = dropdownShell(host ?? "Site information", "Site settings", "sitesettings");
  const adblockOff = host ? snap?.adblockDisabledSites.includes(host) : false;
  body.innerHTML = `
    <div class="dd-row"><div class="row-main">
      <div class="row-title">${secure ? "Connection is secure" : tab?.url.startsWith("http://") ? "Connection is not secure" : "Internal page"}</div>
      <div class="row-sub">${escapeHtml(tab?.url ?? "")}</div>
    </div></div>
    <div class="dd-row"><div class="row-main">
      <div class="row-title">Ad/tracker blocking</div>
      <div class="row-sub">${adblockOff ? "Disabled on this site" : "Enabled on this site"} · ${snap?.blockedCount ?? 0} blocked this session</div>
    </div></div>
    <div id="site-perms" class="dd-empty">Loading permissions…</div>`;
  if (host) {
    const btn = document.createElement("button");
    btn.className = "row-btn dd-site-btn";
    btn.textContent = adblockOff ? `Enable blocking on ${host}` : `Disable blocking on ${host}`;
    btn.addEventListener("click", async () => {
      await invoke("toggle_adblock_site", { host });
      render(await invoke<Snapshot>("get_state"));
      closeDropdown();
    });
    body.appendChild(btn);
    const clearBtn = document.createElement("button");
    clearBtn.className = "row-btn dd-site-btn";
    clearBtn.textContent = `Clear cookies & site data for ${host}`;
    clearBtn.addEventListener("click", async () => {
      try {
        showNotice(await invoke<string>("clear_site_data", { host }));
      } catch (e) {
        showNotice(String(e));
      }
      render(await invoke<Snapshot>("get_state"));
      closeDropdown();
      dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4);
    });
    body.appendChild(clearBtn);
  }
  dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4);
  updateOverlay(true);
  const perms = await invoke<PermissionRule[]>("list_permissions").catch(() => []);
  if (dropdownKind !== "siteinfo") return;
  const el = body.querySelector<HTMLElement>("#site-perms");
  if (el) {
    const mine = perms.filter((p) => p.host === host);
    el.textContent = mine.length
      ? mine.map((p) => `${p.kind}: ${p.decision}`).join(" · ")
      : "No remembered permissions for this site. Unknown requests are denied until you allow them.";
  }
  dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4);
  updateOverlay(true);
}

function fmtBytes(n: number): string {
  if (!n || n <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return `${v.toFixed(v >= 100 ? 0 : 1)} ${units[i]}`;
}

function downloadProgressHtml(dl: Download): string {
  if (dl.state !== "downloading" && dl.state !== "paused") return "";
  const pct = dl.totalBytes > 0
    ? Math.min(100, Math.round((dl.receivedBytes / dl.totalBytes) * 100))
    : null;
  return `<div class="dl-bar"><div class="dl-bar-fill${pct === null ? " indeterminate" : ""}" style="width:${pct ?? 40}%"></div></div>
    <div class="row-sub">${fmtBytes(dl.receivedBytes)}${dl.totalBytes > 0 ? ` of ${fmtBytes(dl.totalBytes)} · ${pct}%` : " downloaded"}</div>`;
}

// --- panels ---

function openPanel(kind: Exclude<PanelKind, null>) {
  if (IS_INTERNAL) {
    // Panels are internal-page tabs in native mode: opening one from
    // inside another internal page opens a new tab (vayuna://vault
    // etc.), it does not replace this page or overlay it.
    closeDropdown();
    closeMenu();
    hideSuggestions();
    void invoke("new_tab", { url: `vayuna://${kind}` });
    return;
  }
  // Settings/downloads/history/extensions/bookmarks are internal tabs
  // now (vayuna://settings etc.), not overlay panels.
  if ((INTERNAL_PAGES as string[]).includes(kind)) {
    openInternalTab(kind as InternalPage);
    return;
  }
  closeDropdown();
  if (panelKind === kind && kind !== "consent") {
    closeOverlay();
    void invoke("focus_content");
    return;
  }
  panelKind = kind;
  panel.classList.toggle("full", FULL_PANELS.has(kind));
  panel.classList.remove("internal");
  hideSuggestions();
  closeMenu();
  findBar.hidden = true;
  panel.hidden = false;
  if (kind === "history") void renderHistoryPanel();
  else if (kind === "downloads") renderDownloadsPanel();
  else if (kind === "extensions") void renderExtensionsPanel();
  else if (kind === "reader") void renderReaderPanel();
  else if (kind === "consent") renderConsentPanel();
  else if (kind === "vault") void renderVaultPanel();
  else if (kind === "addresses") void renderAddressesPanel();
  else if (kind === "workspaces") renderWorkspacesPanel();
  else if (kind === "tabsearch") renderTabSearchPanel();
  else if (kind === "bookmarks") renderBookmarksPanel();
  else renderSettingsPanel();
  // Expand after content is in the DOM, on the next frame, so the
  // enlarged chrome surface paints the panel instead of blank bg.
  requestAnimationFrame(() => updateOverlay(true));
}

function renderConsentPanel() {
  if (!snap) return;
  panelTitle.textContent = "Welcome to Vayuna";
  panelActions.innerHTML = "";
  panelBody.innerHTML = `
    <div class="consent">
      <p>Vayuna makes <strong>no requests of its own</strong> — no analytics,
      no telemetry, no account. A few optional services could exist in
      future (filter-list updates, crash reports). They stay
      <strong>off unless you turn them on here</strong>, and nothing runs
      before you choose. Ad/tracker blocking is built in and works offline.</p>
      <label class="consent-row">
        <input type="checkbox" id="consent-filter" />
        Allow filter-list updates (not implemented yet — stays off until it exists)
      </label>
      <label class="consent-row">
        <input type="checkbox" id="consent-crash" />
        Allow crash reports (not implemented yet — stays off until it exists)
      </label>
      <p class="hint">You can change these any time in Settings. Importing
      bookmarks/history from another browser is in Settings too, and only
      runs when you click it.</p>
      <button id="consent-start" class="primary-btn">Start browsing</button>
    </div>`;
  const filter = $<HTMLInputElement>("#consent-filter");
  const crash = $<HTMLInputElement>("#consent-crash");
  filter.checked = snap.settings.consentFilterUpdates;
  crash.checked = snap.settings.consentCrashReports;
  $("#consent-start").addEventListener("click", async () => {
    render(
      await invoke<Snapshot>("set_consent", {
        filterUpdates: filter.checked,
        crashReports: crash.checked,
      }),
    );
    closeOverlay();
    void invoke("focus_content");
  });
}


interface CatalogEntry {
  id: string;
  name: string;
  description: string;
  mv: number;
  downloadUrl: string;
  pageUrl: string;
  note: string;
}

async function renderExtensionCatalog(
  refresh: () => Promise<void>,
  result: HTMLElement,
) {
  const host = document.querySelector<HTMLElement>("#ext-catalog");
  if (!host) return;
  const [catalog, report] = await Promise.all([
    invoke<CatalogEntry[]>("list_extension_catalog").catch(() => []),
    invoke<ExtensionsReport>("list_extensions").catch(() => ({ extensions: [], errors: [] } as unknown as ExtensionsReport)),
  ]);
  if (effectivePanelKind() !== "extensions") return;
  host.innerHTML = "";
  for (const entry of catalog) {
    const installed = report.extensions.find(
      (e) => e.name.toLowerCase() === entry.name.toLowerCase(),
    );
    const card = document.createElement("div");
    card.className = "list-row ext-row catalog-card";
    card.innerHTML = `<div class="row-main">
        <div class="row-title">${escapeHtml(entry.name)}
          <span class="mv-badge${entry.mv === 2 ? " mv-bad" : ""}">MV${entry.mv}</span>
          ${installed ? '<span class="mv-badge mv-ok">Installed</span>' : ""}</div>
        <div class="row-sub">${escapeHtml(entry.description)}<br>${escapeHtml(entry.note)}</div>
      </div>`;
    if (entry.mv === 2) {
      const btn = document.createElement("button");
      btn.className = "row-btn";
      btn.textContent = "Incompatible";
      btn.disabled = true;
      card.appendChild(btn);
    } else if (installed) {
      const toggle = document.createElement("input");
      toggle.type = "checkbox";
      toggle.checked = installed.enabled;
      toggle.title = installed.enabled ? "Disable" : "Enable";
      toggle.addEventListener("change", async () => {
        await invoke("set_extension_enabled", { id: installed.id, enabled: toggle.checked });
        window.setTimeout(() => void refresh(), 600);
      });
      card.appendChild(toggle);
      const remove = document.createElement("button");
      remove.className = "row-btn";
      remove.textContent = "Remove";
      remove.addEventListener("click", async () => {
        await invoke("remove_extension", { id: installed.id });
        if (snap && installed.name.toLowerCase().includes("ublock origin lite")) {
          render(await invoke<Snapshot>("set_settings", {
            settings: { ...snap.settings, uboOfferDismissed: true },
          }));
        }
        void refresh();
        void renderExtensionCatalog(refresh, result);
      });
      card.appendChild(remove);
    } else {
      const btn = document.createElement("button");
      btn.className = "primary-btn";
      btn.textContent = entry.downloadUrl ? "Install" : "Get";
      btn.addEventListener("click", async () => {
        if (entry.downloadUrl) {
          result.textContent = `Installing ${entry.name}…`;
          try {
            const info = await invoke<ExtensionInfo>("install_extension_from_url", { url: entry.downloadUrl });
            result.textContent = `Installed ${info.name} ${info.version}.`;
          } catch (e) {
            result.textContent = `Install failed: ${String(e)}`;
          }
          void refresh();
          void renderExtensionCatalog(refresh, result);
        } else {
          await invoke("new_tab", { url: entry.pageUrl });
          result.textContent = `Opened the official ${entry.name} releases page — download the .zip, then install it with the path box at the top (or paste its direct URL).`;
        }
      });
      card.appendChild(btn);
    }
    host.appendChild(card);
  }
}

async function renderExtensionsPanel() {
  panelTitle.textContent = "Extensions";
  panelActions.innerHTML = "";
  panelBody.innerHTML = `
    <div id="ext-ubo-offer"></div>
    <div class="ext-install">
      <input id="ext-path" type="text" spellcheck="false"
        placeholder="Path to unpacked extension folder, .crx, or .zip" />
      <button id="ext-install-btn" class="primary-btn">Install</button>
    </div>
    <p class="hint ext-hint">WebView2 supports a Microsoft-controlled
    <strong>MV3 subset</strong>: many MV3 extensions work, MV2 extensions
    (full uBlock Origin etc.) generally will not load. Pin an extension
    to the toolbar to open its popup. Extensions do not run in incognito
    windows. Installs take effect via profile sync; a page reload may be
    needed. <strong>Nothing installs itself:</strong> every extension here
    was installed by you (catalog, file/URL, or import below — import only
    runs when you click Scan/Install), and removing or disabling one
    sticks across restarts, rebuilds and reinstalls.</p>
    <div id="ext-result"></div>
    <h3 class="settings-h">Import from another browser</h3>
    <p class="hint ext-hint">Copy extensions from Thorium (or Chrome / Edge / Brave)
    into Vayuna — same extension set for fair benchmarks. MV2 extensions are
    listed but marked incompatible; they generally will not load in WebView2.</p>
    <div class="ext-install">
      <select id="ext-import-browser">
        <option value="thorium">Thorium</option>
        <option value="chrome">Chrome</option>
        <option value="edge">Edge</option>
        <option value="brave">Brave</option>
      </select>
      <button id="ext-import-scan" class="primary-btn">Scan</button>
      <button id="ext-import-all" class="row-btn" hidden>Install all compatible</button>
    </div>
    <div id="ext-import-list"></div>
    <div id="ext-list"></div>
    <h3 class="settings-h">Discover — extensions that work in Vayuna</h3>
    <p class="hint ext-hint">Brave installs straight from the Chrome Web
    Store because it is a Chromium fork with Chromium's extension system.
    Vayuna runs on WebView2, and Google blocks Web Store installs from
    non-Chrome browsers, so that path does not exist here. Closest honest
    equivalent: this curated catalog of MV3 extensions with official
    builds (one click to the official releases page, or paste a direct
    .zip/.crx URL below), install from file, and manual import from
    Thorium/Chrome/Edge/Brave above.</p>
    <div class="ext-install">
      <input id="ext-url" type="text" spellcheck="false"
        placeholder="Direct .zip / .crx download URL" />
      <button id="ext-url-btn" class="primary-btn">Install from URL</button>
    </div>
    <div id="ext-catalog"></div>`;
  const pathInput = $<HTMLInputElement>("#ext-path");
  const result = $("#ext-result");
  $("#ext-install-btn").addEventListener("click", async () => {
    const path = pathInput.value.trim();
    if (!path) return;
    result.textContent = "Installing…";
    try {
      const info = await invoke<ExtensionInfo>("install_extension", { path });
      result.textContent =
        `Installed ${info.name} ${info.version} (MV${info.manifestVersion}).` +
        (info.lastError ? ` ${info.lastError}` : "");
      pathInput.value = "";
    } catch (e) {
      result.textContent = `Install failed: ${String(e)}`;
    }
    void refreshExtensionsList();
  });
  $("#ext-url-btn").addEventListener("click", async () => {
    const url = $<HTMLInputElement>("#ext-url").value.trim();
    if (!url) return;
    result.textContent = "Downloading extension…";
    try {
      const info = await invoke<ExtensionInfo>("install_extension_from_url", { url });
      result.textContent =
        `Installed ${info.name} ${info.version} (MV${info.manifestVersion}).` +
        (info.lastError ? ` ${info.lastError}` : "");
    } catch (e) {
      result.textContent = `Install failed: ${String(e)}`;
    }
    void refreshExtensionsList();
  });
  interface FoundExtension {
    browser: string; profile: string; extId: string; name: string;
    version: string; manifestVersion: number; path: string;
    alreadyInstalled: boolean;
  }
  interface ExtensionScan {
    browser: string; userDataDir: string;
    found: FoundExtension[]; error: string;
  }
  let lastScan: ExtensionScan | null = null;
  const importList = $("#ext-import-list");
  const installFound = async (f: FoundExtension): Promise<string> => {
    try {
      const info = await invoke<ExtensionInfo>("install_extension", { path: f.path });
      return `Installed ${info.name} ${info.version} (MV${info.manifestVersion}).` +
        (info.lastError ? ` ${info.lastError}` : "");
    } catch (e) {
      return `Failed: ${f.name} — ${String(e)}`;
    }
  };
  $("#ext-import-scan").addEventListener("click", async () => {
    const browser = $<HTMLSelectElement>("#ext-import-browser").value;
    importList.innerHTML = `<div class="panel-empty">Scanning…</div>`;
    const scan = await invoke<ExtensionScan>("scan_browser_extensions", { browser })
      .catch((e) => ({ browser, userDataDir: "", found: [], error: String(e) } as ExtensionScan));
    lastScan = scan;
    importList.innerHTML = "";
    $("#ext-import-all").hidden = scan.found.length === 0;
    if (scan.error) {
      importList.innerHTML = `<div class="panel-empty">${escapeHtml(scan.error)}</div>`;
      return;
    }
    if (scan.found.length === 0) {
      importList.innerHTML = `<div class="panel-empty">No extensions found in ${escapeHtml(scan.userDataDir)}.</div>`;
      return;
    }
    for (const f of scan.found) {
      const row = document.createElement("div");
      row.className = "list-row ext-row";
      row.innerHTML = `<div class="row-main">
          <div class="row-title">${escapeHtml(f.name)}
            <span class="mv-badge${f.manifestVersion === 2 ? " mv-bad" : ""}">MV${f.manifestVersion}</span>
            ${f.alreadyInstalled ? '<span class="mv-badge mv-ok">Installed</span>' : ""}</div>
          <div class="row-sub">${escapeHtml(f.version)} · ${escapeHtml(f.profile)} · ${escapeHtml(f.path)}${f.manifestVersion === 2 ? "<br>MV2: generally will not load in WebView2." : ""}</div>
        </div>`;
      const btn = document.createElement("button");
      btn.className = f.manifestVersion === 2 ? "row-btn" : "primary-btn";
      btn.textContent = f.alreadyInstalled ? "Reinstall" : "Install";
      btn.addEventListener("click", async () => {
        btn.disabled = true;
        result.textContent = await installFound(f);
        btn.disabled = false;
        void refreshExtensionsList();
      });
      row.appendChild(btn);
      importList.appendChild(row);
    }
  });
  $("#ext-import-all").addEventListener("click", async () => {
    if (!lastScan) return;
    const compatible = lastScan.found.filter((f) => f.manifestVersion >= 3);
    const lines: string[] = [];
    for (const f of compatible) {
      lines.push(await installFound(f));
      result.textContent = lines.join("\n");
    }
    const skipped = lastScan.found.length - compatible.length;
    result.textContent =
      lines.join("\n") +
      (skipped ? `\nSkipped ${skipped} MV2 extension(s) (incompatible with WebView2).` : "");
    void refreshExtensionsList();
  });
  void renderExtensionCatalog(refreshExtensionsList, result);

  async function refreshExtensionsList() {
    const report = await invoke<ExtensionsReport>("list_extensions");
    if (effectivePanelKind() !== "extensions") return;
    // First-run offer: uBlock Origin Lite is the only recommended
    // preinstall. It is not bundled and Vayuna makes no requests of
    // its own, so a fresh profile gets this one-click offer instead
    // of a silent download. Dismissing (or removing uBO Lite) sets
    // uboOfferDismissed and it never comes back.
    const offer = document.querySelector<HTMLElement>("#ext-ubo-offer");
    if (offer) {
      const hasUbo = report.extensions.some((e) =>
        e.name.toLowerCase().includes("ublock origin lite"),
      );
      if (!hasUbo && snap && !snap.settings.uboOfferDismissed) {
        offer.innerHTML = `<div class="list-row ext-row ubo-offer">
          <div class="row-main">
            <div class="row-title">Recommended: uBlock Origin Lite</div>
            <div class="row-sub">The only extension Vayuna suggests by
            default — MV3 ad/tracker blocking on top of Vayuna's built-in
            blocker. Everything else is manual. Full uBlock Origin is
            MV2 and does not run in WebView2; Lite is the edition that
            does.</div>
          </div>
          <button class="primary-btn" id="ubo-get">Get uBlock Origin Lite</button>
          <button class="row-btn" id="ubo-dismiss">No thanks</button>
        </div>`;
        offer.querySelector("#ubo-get")!.addEventListener("click", async () => {
          await invoke("new_tab", {
            url: "https://github.com/uBlockOrigin/uBOL-home/releases",
          });
          result.textContent =
            "Opened the official uBlock Origin Lite releases — download the latest .zip, then install it with the path box above (or paste its direct URL below).";
        });
        offer.querySelector("#ubo-dismiss")!.addEventListener("click", async () => {
          if (!snap) return;
          render(await invoke<Snapshot>("set_settings", {
            settings: { ...snap.settings, uboOfferDismissed: true },
          }));
          void refreshExtensionsList();
        });
      } else {
        offer.innerHTML = "";
      }
    }
    const list = $("#ext-list");
    list.innerHTML = "";
    if (report.extensions.length === 0) {
      list.innerHTML = `<div class="panel-empty">No extensions installed.</div>`;
    }
    toolbarExtensions = report.extensions;
    renderPinnedExtensions();
    for (const ext of report.extensions) {
      const row = document.createElement("div");
      row.className = "list-row ext-row";
      row.innerHTML = `<div class="row-main">
          <div class="row-title">${escapeHtml(ext.name)}
            <span class="mv-badge">MV${ext.manifestVersion}</span>${ext.pinned ? '<span class="mv-badge mv-ok">Pinned</span>' : ""}</div>
          <div class="row-sub">${escapeHtml(ext.version)} · ${escapeHtml(ext.path)}${
            ext.lastError ? `<br><span class="ext-error">${escapeHtml(ext.lastError)}</span>` : ""
          }</div>
        </div>`;
      row.prepend(extIconEl(ext));
      row.appendChild(extPinButton(ext, () => void refreshExtensionsList()));
      if (ext.hasPopup || ext.hasOptions) {
        const open = document.createElement("button");
        open.className = "row-btn";
        open.textContent = ext.hasPopup ? "Open popup" : "Options";
        open.addEventListener("click", () =>
          void openExtPopup(ext, window.innerWidth - 16),
        );
        row.appendChild(open);
      }
      const toggle = document.createElement("input");
      toggle.type = "checkbox";
      toggle.checked = ext.enabled;
      toggle.title = ext.enabled ? "Disable" : "Enable";
      toggle.addEventListener("change", async () => {
        await invoke("set_extension_enabled", {
          id: ext.id,
          enabled: toggle.checked,
        });
        await refreshToolbarExtensions();
        window.setTimeout(() => void refreshExtensionsList(), 600);
      });
      row.appendChild(toggle);
      const remove = document.createElement("button");
      remove.className = "row-btn";
      remove.textContent = "Remove";
      remove.addEventListener("click", async () => {
        await invoke("remove_extension", { id: ext.id });
        if (snap && ext.name.toLowerCase().includes("ublock origin lite")) {
          render(await invoke<Snapshot>("set_settings", {
            settings: { ...snap.settings, uboOfferDismissed: true },
          }));
        }
        void refreshExtensionsList();
      });
      row.appendChild(remove);
      list.appendChild(row);
    }
    for (const err of report.errors.slice(-5)) {
      const div = document.createElement("div");
      div.className = "ext-error ext-error-line";
      div.textContent = err;
      list.appendChild(div);
    }
  }
  await refreshExtensionsList();
}

async function renderReaderPanel() {
  if (!snap) return;
  panelTitle.textContent = "Reader";
  panelActions.innerHTML = "";
  const smaller = document.createElement("button");
  smaller.textContent = "A−";
  const bigger = document.createElement("button");
  bigger.textContent = "A+";
  panelActions.append(smaller, bigger);
  panelBody.innerHTML = `<div class="panel-empty">Extracting article text…</div>`;

  let doc: ReaderDoc;
  try {
    doc = await invoke<ReaderDoc>("reader_extract");
  } catch (e) {
    if (panelKind === "reader") {
      panelBody.innerHTML = `<div class="panel-empty">${escapeHtml(String(e))}</div>`;
    }
    return;
  }
  if (panelKind !== "reader") return;
  panelTitle.textContent = doc.title || "Reader";

  const renderDoc = () => {
    const size = snap?.settings.readerFontPx ?? 18;
    panelBody.innerHTML = "";
    const article = document.createElement("article");
    article.className = "reader-article";
    article.style.fontSize = `${size}px`;
    const h = document.createElement("h1");
    h.textContent = doc.title;
    article.appendChild(h);
    const src = document.createElement("div");
    src.className = "reader-src";
    src.textContent = doc.url;
    article.appendChild(src);
    for (const block of doc.blocks) {
      const el = document.createElement(
        block.t === "h"
          ? "h2"
          : block.t === "li"
            ? "li"
            : block.t === "q"
              ? "blockquote"
              : block.t === "pre"
                ? "pre"
                : "p",
      );
      el.textContent = block.text;
      article.appendChild(el);
    }
    panelBody.appendChild(article);
    panelBody.scrollTop = 0;
  };
  const adjust = (delta: number) => {
    if (!snap) return;
    const settings = {
      ...snap.settings,
      readerFontPx: Math.min(28, Math.max(13, snap.settings.readerFontPx + delta)),
    };
    void invoke<Snapshot>("set_settings", { settings }).then((next) => {
      snap = next;
      renderDoc();
    });
  };
  smaller.addEventListener("click", () => adjust(-1));
  bigger.addEventListener("click", () => adjust(1));
  renderDoc();
}

let historyQuery = "";
async function renderHistoryPanel() {
  panelTitle.textContent = "History";
  panelActions.innerHTML = "";
  const search = document.createElement("input");
  search.type = "search";
  search.placeholder = "Search history";
  search.className = "history-search";
  search.value = historyQuery;
  let searchTimer: number | undefined;
  search.addEventListener("input", () => {
    window.clearTimeout(searchTimer);
    searchTimer = window.setTimeout(() => {
      historyQuery = search.value;
      void renderHistoryPanel().then(() => {
        const el = document.querySelector<HTMLInputElement>(".history-search");
        el?.focus();
        el?.setSelectionRange(el.value.length, el.value.length);
      });
    }, 200);
  });
  panelActions.appendChild(search);
  const clear = document.createElement("button");
  clear.textContent = "Clear all";
  clear.addEventListener("click", async () => {
    await invoke("clear_history");
    void renderHistoryPanel();
  });
  panelActions.appendChild(clear);

  const entries = await invoke<HistoryEntry[]>("history_list", {
    limit: 300,
    query: historyQuery,
  });
  if (effectivePanelKind() !== "history") return;
  panelBody.innerHTML = "";
  // Export controls in the body: internal pages hide the panel header.
  const toolbar = document.createElement("div");
  toolbar.className = "panel-toolbar internal-list";
  for (const fmt of ["json", "csv"] as const) {
    const btn = document.createElement("button");
    btn.className = "row-btn";
    btn.textContent = `Export ${fmt.toUpperCase()}`;
    btn.title = `Save full history as ${fmt.toUpperCase()} in your downloads folder`;
    btn.addEventListener("click", async () => {
      try {
        const path = await invoke<string>("export_history", { format: fmt });
        showNotice(`History exported: ${path}`);
      } catch (e) {
        showNotice(String(e));
      }
    });
    toolbar.appendChild(btn);
  }
  panelBody.appendChild(toolbar);
  if (entries.length === 0) {
    const empty = document.createElement("div");
    empty.className = "panel-empty";
    empty.textContent = historyQuery
      ? "No history matches your search."
      : "No history yet.";
    panelBody.appendChild(empty);
    return;
  }
  for (const entry of entries) {
    const row = document.createElement("div");
    row.className = "list-row";
    const when = new Date(entry.visitedAt * 1000).toLocaleString();
    row.innerHTML = `<div class="row-main">
        <div class="row-title">${escapeHtml(entry.title || entry.url)}</div>
        <div class="row-sub">${escapeHtml(entry.url)} · ${escapeHtml(when)}</div>
      </div>`;
    const del = document.createElement("button");
    del.className = "row-btn";
    del.textContent = "Delete";
    del.addEventListener("click", async (e) => {
      e.stopPropagation();
      await invoke("delete_history_entry", { id: entry.id });
      void renderHistoryPanel();
    });
    row.appendChild(del);
    row.addEventListener("click", (e) => {
      closeOverlay();
      if (e.ctrlKey || e.metaKey) void invoke("new_tab", { url: entry.url });
      else void invoke("navigate", { input: entry.url });
    });
    panelBody.appendChild(row);
  }
}

function renderDownloadsPanel() {
  if (!snap) return;
  panelTitle.textContent = "Downloads";
  panelActions.innerHTML = "";
  const folder = document.createElement("button");
  folder.textContent = "Open folder";
  folder.addEventListener("click", () => void invoke("open_downloads_folder"));
  panelActions.appendChild(folder);

  panelBody.innerHTML = "";
  if (snap.downloads.length === 0) {
    panelBody.innerHTML = `<div class="panel-empty">No downloads yet. Files save to your Downloads folder.</div>`;
    return;
  }
  for (const dl of snap.downloads) {
    const row = document.createElement("div");
    row.className = "list-row";
    const when = new Date(dl.startedAt * 1000).toLocaleString();
    row.innerHTML = `<div class="row-main">
        <div class="row-title">${escapeHtml(dl.filename)}</div>
        <div class="row-sub">${escapeHtml(dl.state)} · ${escapeHtml(when)} · ${escapeHtml(dl.url)}</div>
        ${downloadProgressHtml(dl)}
      </div>`;
    if (dl.state === "downloading" || dl.state === "paused") {
      const mk = (label: string, action: string) => {
        const b = document.createElement("button");
        b.className = "row-btn";
        b.textContent = label;
        b.addEventListener("click", async (e) => {
          e.stopPropagation();
          try {
            await invoke("download_action", { url: dl.url, action });
          } catch (err) {
            showNotice(String(err));
          }
          render(await invoke<Snapshot>("get_state"));
          if (effectivePanelKind() === "downloads") renderDownloadsPanel();
        });
        row.appendChild(b);
      };
      if (dl.state === "downloading") mk("Pause", "pause");
      else mk("Resume", "resume");
      mk("Cancel", "cancel");
    }
    if (dl.state === "complete") {
      const open = document.createElement("button");
      open.className = "row-btn";
      open.textContent = "Open";
      open.addEventListener("click", (e) => {
        e.stopPropagation();
        void invoke("open_download", { path: dl.path });
      });
      row.appendChild(open);
    }
    panelBody.appendChild(row);
  }
}

function renderSettingsPanel() {
  if (!snap) return;
  const s = snap.settings;
  panelTitle.textContent = "Settings";
  panelActions.innerHTML = "";
  panelBody.innerHTML = `
    <div class="settings-layout">
      <nav class="settings-nav"><button type="button" class="set-nav-item active" data-target="set-sec-general"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M10 20v-6h4v6h5v-8h3L12 3 2 12h3v8z"/></svg><span>General</span></button>
<button type="button" class="set-nav-item" data-target="set-sec-appearance"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M12 3a9 9 0 1 0 0 18c1.1 0 2-.9 2-2 0-.55-.22-1.05-.59-1.41-.36-.37-.58-.87-.58-1.41 0-1.1.9-2 2-2h1.75A4.25 4.25 0 0 0 21 9.75C20.9 6.1 16.9 3 12 3zM6.5 12A1.5 1.5 0 1 1 8 10.5 1.5 1.5 0 0 1 6.5 12zm3-4A1.5 1.5 0 1 1 11 6.5 1.5 1.5 0 0 1 9.5 8zm5 0A1.5 1.5 0 1 1 16 6.5 1.5 1.5 0 0 1 14.5 8zm3 4A1.5 1.5 0 1 1 19 10.5 1.5 1.5 0 0 1 17.5 12z"/></svg><span>Appearance</span></button>
<button type="button" class="set-nav-item" data-target="set-sec-privacy"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M12 1 3 5v6c0 5.55 3.84 10.74 9 12 5.16-1.26 9-6.45 9-12V5z"/></svg><span>Privacy & security</span></button>
<button type="button" class="set-nav-item" data-target="set-sec-tabs"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M19 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V5a2 2 0 0 0-2-2zm0 16H5V8h14zM7 5h4v2H7z"/></svg><span>Tabs & memory</span></button>
<button type="button" class="set-nav-item" data-target="set-sec-downloads"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M19 9h-4V3H9v6H5l7 7zM5 18v2h14v-2z"/></svg><span>Downloads</span></button>
<button type="button" class="set-nav-item" data-target="set-sec-extensions"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M20.5 11H19V7a2 2 0 0 0-2-2h-4V3.5a2.5 2.5 0 0 0-5 0V5H4a2 2 0 0 0-2 2v3.5a2.5 2.5 0 0 0 0 5V19a2 2 0 0 0 2 2h3.5a2.5 2.5 0 0 0 5 0H17a2 2 0 0 0 2-2v-4h1.5a2.5 2.5 0 0 0 0-5z"/></svg><span>Extensions & import</span></button>
<button type="button" class="set-nav-item" data-target="set-sec-profiles"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M12 12a5 5 0 1 0-5-5 5 5 0 0 0 5 5zm0 2c-3.31 0-10 1.67-10 5v3h20v-3c0-3.33-6.69-5-10-5z"/></svg><span>Profiles & sync</span></button>
<button type="button" class="set-nav-item" data-target="set-sec-performance"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M12 3a9 9 0 1 0 9 9h-2a7 7 0 1 1-7-7v3l5-5-5-5v5zM11 11h2l4.5 4.5-1.4 1.4L12 12.8V17h-2v-6z"/></svg><span>Performance</span></button>
<button type="button" class="set-nav-item" data-target="set-sec-about"><svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true"><path d="M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20zm1 15h-2v-6h2zm0-8h-2V7h2z"/></svg><span>About</span></button></nav>
      <div class="settings-main">
      <section class="set-card" id="set-sec-general">
        <h2 class="set-sec-title">General</h2>
        <div class="set-row"><div class="set-text"><label for="set-engine">Search engine</label><div class="hint">Used for omnibox searches. !bangs (!yt !gh !w !g) work regardless.</div></div>
          <select id="set-engine"><option value="duckduckgo">DuckDuckGo</option><option value="google">Google</option><option value="bing">Bing</option><option value="brave">Brave</option><option value="custom">Custom…</option></select></div>
        <div class="set-row"><div class="set-text"><label for="set-custom-search">Custom search URL</label><div class="hint">Used when search engine is Custom. Put <code>%s</code> where the query goes, e.g. <code>https://search.example.com/?q=%s</code>.</div></div>
          <input id="set-custom-search" type="text" spellcheck="false" placeholder="https://…?q=%s" /></div>
        <div class="set-row"><div class="set-text"><label for="set-startup">On startup</label><div class="hint">Continue where you left off restores your tabs (lazy: only the active tab loads).</div></div>
          <select id="set-startup"><option value="session">Continue where you left off</option><option value="newtab">Open the new tab page</option><option value="homepage">Open homepage</option></select></div>
        <div class="set-row"><div class="set-text"><label for="set-homepage">Homepage</label><div class="hint">Home button and startup homepage. Empty = new tab page.</div></div>
          <input id="set-homepage" type="text" spellcheck="false" placeholder="https://example.com" /></div>
        <div class="set-row"><div class="set-text"><label for="set-translate">Translate pages to</label><div class="hint">Translate button opens Google Translate with the page URL — the URL is sent to Google.</div></div>
          <select id="set-translate"><option value="en">English</option><option value="hi">Hindi</option><option value="es">Spanish</option><option value="fr">French</option><option value="de">German</option><option value="ja">Japanese</option><option value="zh-CN">Chinese (Simplified)</option></select></div>
      </section>
      <section class="set-card" id="set-sec-appearance">
        <h2 class="set-sec-title">Appearance</h2>
        <div class="set-row"><div class="set-text"><label for="set-theme">Theme</label><div class="hint">Dark, light, or follow Windows. Applies to Vayuna's chrome, menus and internal pages — web pages keep their own colours. Incognito windows stay dark purple so they can never be confused with normal ones.</div></div>
          <select id="set-theme"><option value="dark">Dark</option><option value="light">Light</option><option value="system">System</option></select></div>
        <div class="set-row"><div class="set-text"><label>Accent colour</label><div class="hint">Neutral by default, like Helium. Applies to focus rings, toggles, active tab and links.</div></div>
          <div class="accent-swatches" id="accent-swatches">
            ${Object.entries(ACCENTS).map(([id, a]) => `<button type="button" class="accent-swatch${(s.accent ?? "neutral") === id ? " selected" : ""}" data-accent="${id}" title="${a.label}" style="--sw:${a[resolvedTheme()].accent}"></button>`).join("")}
          </div></div>
        <div class="set-row"><div class="set-text"><label for="set-home-btn">Show home button</label><div class="hint">Home button in the toolbar, next to reload.</div></div>
          <input id="set-home-btn" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-bookmarks-mode">Bookmarks bar</label><div class="hint">Only on the new tab page keeps websites clean (default). Always shows under the toolbar except on internal pages. Ctrl+Shift+B cycles. The bar only appears when you have bookmarks.</div></div>
          <select id="set-bookmarks-mode">${BOOKMARKS_BAR_MODES.map(([v, l]) => `<option value="${v}">${l}</option>`).join("")}</select></div>
        <div class="set-row"><div class="set-text"><label for="set-default-zoom">Page zoom default</label><div class="hint">Default zoom for pages (80%–125%), like a font-size setting — WebView2 exposes no default font size, so this is honestly zoom. Per-site zoom (Ctrl +/−) overrides it; Ctrl+0 returns to this default.</div></div>
          <select id="set-default-zoom"><option value="very-small">Very small (80%)</option><option value="small">Small (90%)</option><option value="medium">Medium (100%)</option><option value="large">Large (110%)</option><option value="very-large">Very large (125%)</option></select></div>
        <div class="set-row"><div class="set-text"><label for="set-native-chrome">Native chrome (low RAM)</label><div class="hint">Tab strip, toolbar and menus drawn natively in Rust — no ~60 MB UI renderer. On by default; turn off only if something looks wrong. Applies after restart. VAYUNA_NATIVE_CHROME=0/1 overrides. Vertical tabs currently use the web chrome.</div></div>
          <input id="set-native-chrome" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-vertical">Vertical tabs</label><div class="hint">Tab strip becomes a left column; content shifts right. Horizontal stays default.</div></div>
          <input id="set-vertical" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-sidepanel">Side panel</label><div class="hint">Bookmarks / history / downloads / reader in a right column (Ctrl+Shift+S).</div></div>
          <input id="set-sidepanel" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-splitratio">Split view ratio</label><div class="hint">Left pane share of split view. Ctrl+Shift+\ switches pane focus.</div></div>
          <input id="set-splitratio" type="range" min="20" max="80" step="5" /></div>
        <div class="set-row"><div class="set-text"><label for="set-readerfont">Reader font size</label><div class="hint">Base text size in reader mode, in px.</div></div>
          <input id="set-readerfont" type="number" min="12" max="28" /></div>
      </section>
      <section class="set-card" id="set-sec-privacy">
        <h2 class="set-sec-title">Privacy &amp; security</h2>
        <div class="set-row"><div class="set-text"><label for="set-adblock">Block ads &amp; trackers</label><div class="hint">Native filter-list blocking (${snap.filterRuleCount} domain rules), network-level. Blocked this session: ${snap.blockedCount}. Includes cosmetic ad-slot hiding and the YouTube ad-skip scriptlet.</div></div>
          <input id="set-adblock" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-clear-exit">Clear data on exit</label><div class="hint">Clears history, cookies and cache when you close Vayuna. You will be signed out of sites.</div></div>
          <input id="set-clear-exit" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-https">HTTPS-first</label><div class="hint">Upgrades http:// to https:// (local/LAN exempt). If a site bounces back to http, it is allowed.</div></div>
          <input id="set-https" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-doh-mode">Secure DNS (DNS-over-HTTPS)</label><div class="hint">Encrypts DNS lookups so your network/ISP cannot see which sites you resolve. <strong>Automatic</strong> uses DoH when available and falls back to plain DNS; <strong>Secure</strong> requires DoH (sites may fail if the provider is unreachable). Passed to the engine as browser switches — <strong>applies after restart</strong>, and Safe mode / env overrides bypass it.</div></div>
          <select id="set-doh-mode"><option value="off">Off</option><option value="automatic">Automatic</option><option value="secure">Secure</option></select></div>
        <div class="set-row"><div class="set-text"><label for="set-doh-provider">Secure DNS provider</label><div class="hint">Used by Automatic and Secure modes. Applies after restart.</div></div>
          <select id="set-doh-provider"><option value="cloudflare">Cloudflare (1.1.1.1)</option><option value="google">Google (8.8.8.8)</option><option value="quad9">Quad9 (9.9.9.9)</option><option value="custom">Custom…</option></select></div>
        <div class="set-row"><div class="set-text"><label for="set-doh-custom">Custom DoH template</label><div class="hint">For Custom provider, e.g. <code>https://dns.example.com/dns-query</code> (a <code>{dns}</code> placeholder is allowed). Empty/invalid falls back to Cloudflare. Applies after restart.</div></div>
          <input id="set-doh-custom" type="text" spellcheck="false" placeholder="https://…/dns-query" /></div>
        <div class="set-row"><div class="set-text"><label for="set-block-3p">Block third-party cookies</label><div class="hint">Stops embedded third parties (ads, trackers, widgets) setting cookies. Some embedded logins/comments may break. Browser-switch level — <strong>applies after restart</strong>.</div></div>
          <input id="set-block-3p" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-suggestions">Omnibox suggestions</label><div class="hint">Vayuna never sends your keystrokes to a search engine — suggestions come only from your local history and bookmarks. Turn off to hide even those.</div></div>
          <input id="set-suggestions" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label>Site settings</label><div class="hint">Per-site permissions, adblock exceptions, never-sleep sites and zoom — view and revoke them all in one place.</div></div>
          <button id="set-open-sitesettings" class="row-btn">Open vayuna://sitesettings</button></div>
        <div class="set-row"><div class="set-text"><label>Tracking protection</label><div class="hint">The ad/tracker blocking above <em>is</em> Vayuna's tracking protection: native, offline filter lists (bundled + EasyList/EasyPrivacy when you consent to updates), network-level domain blocking, cosmetic ad-slot hiding and the YouTube ad-skip scriptlet. Per-site exceptions live in Site settings.</div></div></div>
        <div class="set-row"><div class="set-text"><label>SmartScreen &amp; telemetry</label><div class="hint">Microsoft SmartScreen is disabled in Vayuna: it would report the URLs you visit to Microsoft, and costs speed. The trade-off is no cloud phishing/malware URL checks — HTTPS-first and the padlock still apply. Vayuna itself has no telemetry, no analytics and no account; optional services stay off unless you allow them.</div></div></div>
        <div class="set-row"><div class="set-text"><label for="set-vault-lock">Vault auto-lock</label><div class="hint">Locks the password vault after this much inactivity.</div></div>
          <select id="set-vault-lock"><option value="0">Never</option><option value="5">5 minutes</option><option value="15">15 minutes</option><option value="60">1 hour</option></select></div>
        <div class="set-row"><div class="set-text"><label for="set-consent-filter">Filter-list updates</label><div class="hint">Consent-gated. Nothing downloads until you allow it here.</div></div>
          <input id="set-consent-filter" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-consent-crash">Crash reports</label><div class="hint">Consent-gated, not implemented yet — records your choice so it can never turn on silently.</div></div>
          <input id="set-consent-crash" type="checkbox" class="set-switch" /></div>
        <div id="extra-privacy"></div>
      </section>
      <section class="set-card" id="set-sec-tabs">
        <h2 class="set-sec-title">Tabs &amp; memory</h2>
        <div class="set-row"><div class="set-text"><label for="set-suspend">Suspend idle tabs after</label><div class="hint">Freezes JS/timers/media; resumes instantly on click. Audio and downloads are exempt.</div></div>
          <select id="set-suspend"><option value="0">Never</option><option value="1">1 minute</option><option value="2">2 minutes</option><option value="5">5 minutes</option><option value="15">15 minutes</option><option value="30">30 minutes</option></select></div>
        <div class="set-row"><div class="set-text"><label for="set-discard">Discard idle tabs after</label><div class="hint">Closes the webview entirely (~0 RAM); page reloads with scroll restored on click. Pinned tabs are exempt.</div></div>
          <select id="set-discard"><option value="0">Never</option><option value="10">10 minutes</option><option value="15">15 minutes</option><option value="30">30 minutes</option><option value="60">1 hour</option><option value="120">2 hours</option></select></div>
        <div class="set-row"><div class="set-text"><label for="set-maxloaded">Max loaded tabs</label><div class="hint">Least-recently-used tabs beyond this are discarded. Default 5 keeps renderer count (and RAM) down; raise it if you keep many tabs live.</div></div>
          <input id="set-maxloaded" type="number" min="1" max="64" /></div>
        <div class="set-row"><div class="set-text"><label for="set-mru">MRU Ctrl+Tab</label><div class="hint">Ctrl+Tab jumps to the most recently used tab instead of the next in strip order.</div></div>
          <input id="set-mru" type="checkbox" class="set-switch" /></div>
        <div id="extra-tabs"></div>
      </section>
      <section class="set-card" id="set-sec-downloads">
        <h2 class="set-sec-title">Downloads</h2>
        <div class="set-row"><div class="set-text"><label>Download location</label>
          <div class="hint">Folder for saved files. Leave empty for your Windows Downloads folder. (No folder-picker plugin is bundled, so type/paste the path — it is created if missing.)</div></div>
          <button id="set-open-downloads" class="row-btn">View downloads</button></div>
        <div class="ext-install">
          <input id="set-download-dir" type="text" spellcheck="false" placeholder="e.g. D:\\Downloads (empty = Windows Downloads)" />
          <button id="set-download-dir-save" class="row-btn">Save folder</button>
          <button id="set-downloads-open-folder" class="row-btn">Open folder</button>
        </div>
        <div class="hint" id="set-download-dir-result"></div>
        <div class="set-row"><div class="set-text"><label>Ask where to save each file</label>
          <div class="hint">Show the Windows save dialog for every download, seeded with the download folder. Cancelling the dialog cancels the download.</div></div>
          <input type="checkbox" id="set-ask-download" class="set-switch" /></div>
      </section>
      <section class="set-card" id="set-sec-extensions">
        <h2 class="set-sec-title">Extensions &amp; import</h2>
        <div class="set-row"><div class="set-text"><label>Extensions</label><div class="hint">Install unpacked / .crx / .zip extensions. MV3 works best under WebView2; MV2 (e.g. uBlock Origin) may not load fully — native adblock covers YouTube.</div></div>
          <button id="set-open-extensions" class="row-btn">Manage</button></div>
        <div id="extra-import"></div>
      </section>
      <section class="set-card" id="set-sec-profiles">
        <h2 class="set-sec-title">Profiles &amp; sync</h2>
        <div id="extra-profiles"></div>
      </section>
      <section class="set-card" id="set-sec-performance">
        <h2 class="set-sec-title">Performance</h2>
        <div class="set-row"><div class="set-text"><label for="set-gpu-preset">GPU preset</label>
          <div class="hint"><strong>Fast (stable)</strong> — default for new profiles. ANGLE D3D11,
          canvas OOP rasterization, ignore GPU blocklist, native GPU memory buffers, raster MSAA off,
          4 raster threads, unused Edge services (Translate/MediaRouter/OptimizationHints) off for
          lower CPU on heavy WebGL/3D. All non-Safe presets disable the spare
          renderer and back/forward cache (idle RAM; back/forward reloads).
          Follows your display refresh rate like Thorium
          (vsync stays on — no tearing, no wasted GPU).
          <strong>Balanced</strong> — GPU rasterization + zero-copy only.
          <strong>Experimental GPU</strong> — ANGLE D3D11On12 + Skia Graphite, native GPU memory buffers,
          no software rasterizer, raster MSAA off, 4 raster threads, driver-bug workarounds off.
          <strong>Experimental Vulkan</strong> — ANGLE Vulkan + Vulkan compositor path.
          Experimental presets can artifact or regress; A/B them on FishGL and keep what wins.
          <strong>Safe</strong> — no GPU args, for troubleshooting.
          Applies after restart. VAYUNA_BROWSER_ARGS / VAYUNA_SAFE_MODE env overrides still win.</div></div>
          <select id="set-gpu-preset">
            <option value="balanced">Balanced</option>
            <option value="maxfps">Fast (stable)</option>
            <option value="experimental">Experimental GPU</option>
            <option value="experimental-vulkan">Experimental Vulkan</option>
            <option value="safe">Safe</option>
          </select></div>
        <div class="set-row"><div class="set-text"><label for="set-memory-level">Memory saver level</label>
          <div class="hint"><strong>Aggressive</strong> (default, recommended for low RAM) — caps renderer
          processes at 6, shares one renderer per site, and caps disk/media cache at 256/64 MB
          (more re-downloads on revisits), on top of spare renderer and back/forward
          cache off, background sync/default-apps off, tabs suspend after 2 min and discard after
          15 min, max 5 loaded tabs (Tabs &amp; memory). Noticeably fewer processes/RAM with many tabs
          or extensions; tradeoff: one renderer crash or jank can affect several tabs and isolation
          is weaker. The active tab always stays at normal memory priority.
          <strong>Balanced</strong> — same tab suspend/discard, but one renderer per site-instance
          (stronger isolation, more processes/RAM). Applies after restart.
          The Rust shell itself is only a few MB; almost all RAM is Chromium/WebView2 processes
          (browser, GPU, one renderer per site/extension) — see Shift+Esc task manager.
          For a leaner GPU process, A/B the Balanced GPU preset against Fast on heavy 3D sites.</div></div>
          <select id="set-memory-level">
            <option value="aggressive">Aggressive (default)</option>
            <option value="balanced">Balanced</option>
          </select></div>
        <div class="set-row"><div class="set-text"><label for="set-reduce-isolation">Reduce site isolation (unsafe)</label>
          <div class="hint"><strong>Warning:</strong> disables Chromium site isolation, the biggest
          renderer-count lever — and a real security downgrade: sites sharing a renderer lose
          Spectre-class cross-site protections. Off by default, never enabled silently.
          Only for low-RAM machines where you accept the risk. Applies after restart.</div></div>
          <input id="set-reduce-isolation" type="checkbox" class="set-switch" /></div>
        <div class="set-row"><div class="set-text"><label for="set-gpu-extra">Custom extra GPU args</label>
          <div class="hint">Appended to the selected preset after restart (ignored in Safe mode / env override).
          Single-token switches only; quotes and security switches are stripped, feature lists are merged,
          and a repeated switch overrides the preset (e.g. <code>--use-angle=gl</code>).
          Try one change at a time: <code>--disable-direct-composition</code>,
          <code>--disable-gpu-vsync --disable-frame-rate-limit</code> (benchmark-only uncapping),
          <code>--enable-features=SkiaGraphite</code>, <code>--num-raster-threads=2</code>.</div></div>
          <div class="gpu-extra-controls">
            <input id="set-gpu-extra" type="text" spellcheck="false" placeholder="--use-angle=d3d11 --num-raster-threads=4" />
            <button id="set-gpu-extra-save" class="row-btn">Save args</button>
            <button id="set-gpu-extra-clear" class="row-btn">Clear</button>
          </div></div>
        <div class="set-row"><div class="set-text"><label>Active this launch</label>
          <div class="hint">Preset actually in effect now; selected preset/custom args apply after restart.</div></div>
          <span class="set-value">${escapeHtml(gpuPresetLabel(snap.activeGpuPreset))}</span></div>
        <div class="set-row"><div class="set-text"><label>Active browser args</label>
          <div class="hint">Exact AdditionalBrowserArguments shared by every webview this launch.</div></div>
          <span class="set-value set-args">${escapeHtml(snap.args)}</span></div>
        <div class="set-row"><div class="set-text"><label>GPU status</label>
          <div class="hint">edge://gpu shows the real ANGLE backend, compositing/raster status and any blocklisted features.</div></div>
          <button id="set-gpu-status" class="row-btn">Open edge://gpu</button></div>
        <div class="set-row"><div class="set-text"><label>Benchmarks</label>
          <div class="hint">FishGL, MotionMark, Speedometer, JetStream with an honest A/B protocol vs Thorium. Use a release build for real numbers.</div></div>
          <button id="set-open-benchmark" class="row-btn">Open vayuna://benchmark</button></div>
      </section>
      <section class="set-card" id="set-sec-about">
        <h2 class="set-sec-title">About</h2>
        <div class="set-about-head">${vayunaLogo(44, "about")}<div><div class="set-about-name">VAYUNA</div><div class="hint">Version ${VAYUNA_VERSION} · profile: ${escapeHtml(snap.profileName)}</div></div></div>
        <div class="set-row"><div class="set-text"><label>Engine</label><div class="hint">Microsoft Edge WebView2 (Evergreen runtime), Tauri 2 + Rust shell.</div></div><span class="set-value">WebView2</span></div>
        <div class="set-row"><div class="set-text"><label>Widevine DRM</label><div class="hint">For Netflix / Prime Video / Spotify web playback. Checked live in this runtime.</div></div><span class="set-value" id="drm-widevine">checking…</span></div>
        <div class="set-row"><div class="set-text"><label>PlayReady DRM</label><div class="hint">Microsoft DRM, used by some Windows streaming services.</div></div><span class="set-value" id="drm-playready">checking…</span></div>
        <div class="set-row"><div class="set-text"><label>GPU browser args</label><div class="hint">Active this launch. Preset: Settings → Performance (restart to apply). Env overrides win.</div></div><span class="set-value set-args">${escapeHtml(snap.safeMode ? "(safe mode — no GPU args)" : snap.args)}</span></div>
        <div class="set-row"><div class="set-text"><label>Made by SRIYANK</label><div class="hint">${GITHUB_URL}</div></div>
          <button id="set-open-github" class="row-btn">GitHub</button></div>
      </section>
      </div>
    </div>`;

  const engine = $<HTMLSelectElement>("#set-engine");
  const suspend = $<HTMLSelectElement>("#set-suspend");
  const discard = $<HTMLSelectElement>("#set-discard");
  const maxLoaded = $<HTMLInputElement>("#set-maxloaded");
  const bookmarksMode = $<HTMLSelectElement>("#set-bookmarks-mode");
  const themeSel = $<HTMLSelectElement>("#set-theme");
  const defaultZoomSel = $<HTMLSelectElement>("#set-default-zoom");
  const dohMode = $<HTMLSelectElement>("#set-doh-mode");
  const dohProvider = $<HTMLSelectElement>("#set-doh-provider");
  const dohCustom = $<HTMLInputElement>("#set-doh-custom");
  const block3p = $<HTMLInputElement>("#set-block-3p");
  const suggestionsToggle = $<HTMLInputElement>("#set-suggestions");
  const adblock = $<HTMLInputElement>("#set-adblock");
  const httpsFirst = $<HTMLInputElement>("#set-https");
  const mru = $<HTMLInputElement>("#set-mru");
  const translate = $<HTMLSelectElement>("#set-translate");
  const consentFilter = $<HTMLInputElement>("#set-consent-filter");
  const consentCrash = $<HTMLInputElement>("#set-consent-crash");
  const vertical = $<HTMLInputElement>("#set-vertical");
  const nativeChrome = $<HTMLInputElement>("#set-native-chrome");
  const sidePanel = $<HTMLInputElement>("#set-sidepanel");
  const splitRatio = $<HTMLInputElement>("#set-splitratio");
  const vaultLock = $<HTMLSelectElement>("#set-vault-lock");
  const readerFont = $<HTMLInputElement>("#set-readerfont");
  const customSearch = $<HTMLInputElement>("#set-custom-search");
  const startup = $<HTMLSelectElement>("#set-startup");
  const homepage = $<HTMLInputElement>("#set-homepage");
  const homeBtn = $<HTMLInputElement>("#set-home-btn");
  const clearExit = $<HTMLInputElement>("#set-clear-exit");
  engine.value = s.searchEngine;
  suspend.value = String(s.suspendMins);
  discard.value = String(s.discardMins);
  maxLoaded.value = String(s.maxLoadedTabs);
  bookmarksMode.value = s.bookmarksBarMode ?? "newtab";
  themeSel.value = s.theme ?? "dark";
  defaultZoomSel.value = s.defaultZoom ?? "medium";
  dohMode.value = s.dohMode ?? "off";
  dohProvider.value = s.dohProvider ?? "cloudflare";
  dohCustom.value = s.dohCustomTemplate ?? "";
  block3p.checked = !!s.blockThirdPartyCookies;
  suggestionsToggle.checked = s.searchSuggestions !== false;
  adblock.checked = s.adblock;
  httpsFirst.checked = s.httpsFirst;
  mru.checked = s.mruTabSwitch;
  translate.value = s.translateLang;
  consentFilter.checked = s.consentFilterUpdates;
  consentCrash.checked = s.consentCrashReports;
  vertical.checked = s.verticalTabs;
  nativeChrome.checked = s.nativeChrome !== false;
  sidePanel.checked = s.sidePanelOpen;
  splitRatio.value = String(Math.round(s.splitRatio * 100));
  vaultLock.value = String(s.vaultAutolockMins);
  readerFont.value = String(s.readerFontPx);
  customSearch.value = s.customSearchUrl ?? "";
  startup.value = s.startupMode ?? "session";
  homepage.value = s.homepageUrl ?? "";
  homeBtn.checked = !!s.showHomeButton;
  clearExit.checked = !!s.clearOnExit;
  const gpuPreset = $<HTMLSelectElement>("#set-gpu-preset");
  gpuPreset.value = s.gpuPreset ?? "maxfps";
  gpuPreset.addEventListener("change", async () => {
    if (!snap) return;
    render(await invoke<Snapshot>("set_settings", {
      settings: { ...snap.settings, gpuPreset: gpuPreset.value },
    }));
    showNotice("GPU preset saved — restart Vayuna to apply.");
  });
  const memoryLevel = $<HTMLSelectElement>("#set-memory-level");
  memoryLevel.value = s.memorySaverLevel ?? "aggressive";
  memoryLevel.addEventListener("change", async () => {
    if (!snap) return;
    render(await invoke<Snapshot>("set_settings", {
      settings: { ...snap.settings, memorySaverLevel: memoryLevel.value },
    }));
    showNotice("Memory saver level saved — restart Vayuna to apply.");
  });
  const reduceIsolation = $<HTMLInputElement>("#set-reduce-isolation");
  reduceIsolation.checked = !!s.reduceSiteIsolation;
  reduceIsolation.addEventListener("change", async () => {
    if (!snap) return;
    render(await invoke<Snapshot>("set_settings", {
      settings: { ...snap.settings, reduceSiteIsolation: reduceIsolation.checked },
    }));
    showNotice(reduceIsolation.checked
      ? "Site isolation will be reduced after restart — security downgrade, see warning."
      : "Site isolation restored after restart.");
  });
  const gpuExtra = $<HTMLInputElement>("#set-gpu-extra");
  gpuExtra.value = s.gpuExtraArgs ?? "";
  const saveGpuExtra = async (value: string) => {
    if (!snap) return;
    render(await invoke<Snapshot>("set_settings", {
      settings: { ...snap.settings, gpuExtraArgs: value },
    }));
    showNotice("Custom GPU args saved — restart Vayuna to apply. Stripped tokens, if any, are gone from the field.");
  };
  $("#set-gpu-extra-save").addEventListener("click", () => void saveGpuExtra(gpuExtra.value));
  $("#set-gpu-extra-clear").addEventListener("click", () => void saveGpuExtra(""));
  gpuExtra.addEventListener("keydown", (e) => {
    if (e.key === "Enter") void saveGpuExtra(gpuExtra.value);
  });
  $("#set-gpu-status").addEventListener("click", openGpuStatus);
  $("#set-open-benchmark").addEventListener("click", () => openInternalTab("benchmark"));
  $("#set-open-github").addEventListener("click", () =>
    void invoke("new_tab", { url: GITHUB_URL }));

  const save = () => {
    if (!snap) return;
    // Optimistic theme: flip chrome colours immediately, persist after.
    applyTheme(themeSel.value);
    const settings: Settings = {
      ...snap.settings,
      searchEngine: engine.value,
      suspendMins: Number(suspend.value),
      discardMins: Number(discard.value),
      maxLoadedTabs: Math.max(1, Number(maxLoaded.value) || 5),
      bookmarksBarMode: bookmarksMode.value,
      theme: themeSel.value,
      defaultZoom: defaultZoomSel.value,
      dohMode: dohMode.value,
      dohProvider: dohProvider.value,
      dohCustomTemplate: dohCustom.value.trim(),
      blockThirdPartyCookies: block3p.checked,
      searchSuggestions: suggestionsToggle.checked,
      adblock: adblock.checked,
      httpsFirst: httpsFirst.checked,
      mruTabSwitch: mru.checked,
      translateLang: translate.value,
      consentFilterUpdates: consentFilter.checked,
      consentCrashReports: consentCrash.checked,
      verticalTabs: vertical.checked,
      nativeChrome: nativeChrome.checked,
      sidePanelOpen: sidePanel.checked,
      splitRatio: Number(splitRatio.value) / 100,
      vaultAutolockMins: Number(vaultLock.value),
      readerFontPx: Math.min(28, Math.max(12, Number(readerFont.value) || 17)),
      customSearchUrl: customSearch.value.trim(),
      startupMode: startup.value,
      homepageUrl: homepage.value.trim(),
      showHomeButton: homeBtn.checked,
      clearOnExit: clearExit.checked,
    };
    void invoke<Snapshot>("set_settings", { settings }).then(render);
  };
  for (const el of [
    engine, suspend, discard, maxLoaded, bookmarksMode, themeSel,
    defaultZoomSel, dohMode, dohProvider, dohCustom, block3p,
    suggestionsToggle, adblock,
    httpsFirst, mru, translate, consentFilter, consentCrash, nativeChrome,
    vertical, sidePanel, splitRatio, vaultLock, readerFont,
    customSearch, startup, homepage, homeBtn, clearExit,
  ]) {
    el.addEventListener("change", save);
  }
  panelBody.querySelectorAll<HTMLElement>(".set-nav-item").forEach((item) => {
    item.addEventListener("click", () => {
      panelBody.querySelectorAll(".set-nav-item").forEach((n) =>
        n.classList.toggle("active", n === item));
      document.getElementById(item.dataset.target!)?.scrollIntoView({
        behavior: "smooth", block: "start",
      });
    });
  });
  panelBody.querySelectorAll<HTMLElement>(".accent-swatch").forEach((sw) => {
    sw.addEventListener("click", async () => {
      if (!snap) return;
      const accent = sw.dataset.accent!;
      applyAccent(accent);
      panelBody.querySelectorAll(".accent-swatch").forEach((n) =>
        n.classList.toggle("selected", n === sw));
      render(await invoke<Snapshot>("set_settings", {
        settings: { ...snap.settings, accent },
      }));
    });
  });
  $("#set-open-downloads").addEventListener("click", () => openInternalTab("downloads"));
  $("#set-open-sitesettings").addEventListener("click", () => openInternalTab("sitesettings"));
  const dlDirInput = $<HTMLInputElement>("#set-download-dir");
  dlDirInput.value = snap.settings.downloadDir ?? "";
  $("#set-download-dir-save").addEventListener("click", async () => {
    if (!snap) return;
    const dir = dlDirInput.value.trim();
    await invoke("set_settings", { settings: { ...snap.settings, downloadDir: dir } });
    render(await invoke<Snapshot>("get_state"));
    $("#set-download-dir-result").textContent = dir
      ? `Downloads will save to ${dir}`
      : "Downloads will save to your Windows Downloads folder.";
  });
  $("#set-downloads-open-folder").addEventListener("click", () =>
    void invoke("open_downloads_folder").catch((e) => showNotice(String(e))));
  const askDl = $<HTMLInputElement>("#set-ask-download");
  askDl.checked = !!snap.settings.askDownloadLocation;
  askDl.addEventListener("change", async () => {
    if (!snap) return;
    await invoke("set_settings", { settings: { ...snap.settings, askDownloadLocation: askDl.checked } });
    render(await invoke<Snapshot>("get_state"));
  });
  $("#set-open-extensions").addEventListener("click", () => openPanel("extensions"));
  void checkDrmStatus();
  void renderSettingsExtra();
}

/// Live DRM capability check in the chrome webview (same WebView2
/// Evergreen runtime as content tabs, which ships the Widevine CDM).
async function checkDrmStatus() {
  const probe = async (keySystem: string): Promise<string> => {
    try {
      const nav = navigator as Navigator & {
        requestMediaKeySystemAccess?: (
          ks: string, configs: MediaKeySystemConfiguration[],
        ) => Promise<MediaKeySystemAccess>;
      };
      if (!nav.requestMediaKeySystemAccess) return "not available";
      await nav.requestMediaKeySystemAccess(keySystem, [{
        initDataTypes: ["cenc"],
        videoCapabilities: [{ contentType: 'video/mp4; codecs="avc1.42E01E"' }],
        audioCapabilities: [{ contentType: 'audio/mp4; codecs="mp4a.40.2"' }],
      }]);
      return "available";
    } catch {
      return "not available";
    }
  };
  const [widevine, playready] = await Promise.all([
    probe("com.widevine.alpha"),
    probe("com.microsoft.playready"),
  ]);
  const w = document.querySelector<HTMLElement>("#drm-widevine");
  if (w) w.textContent = widevine === "available" ? "available (software DRM, L3-class)" : widevine;
  const pr = document.querySelector<HTMLElement>("#drm-playready");
  if (pr) pr.textContent = playready;
}

/// Import / permissions / never-sleep sections under the settings grid.
async function renderSettingsExtra() {
  const privacy = document.querySelector<HTMLElement>("#extra-privacy");
  const tabsExtra = document.querySelector<HTMLElement>("#extra-tabs");
  const importExtra = document.querySelector<HTMLElement>("#extra-import");
  const profilesExtra = document.querySelector<HTMLElement>("#extra-profiles");
  if (!privacy || !tabsExtra || !importExtra || !profilesExtra || !snap) return;
  privacy.innerHTML = `
    <div id="addresses-box"></div>
    <h3 class="settings-h">Site permissions</h3>
    <div class="hint">All per-site rules (permissions, adblock exceptions,
    never-sleep, zoom) are also on <button id="extra-sitesettings-btn" class="row-btn">vayuna://sitesettings</button></div>
    <div id="permissions-list"></div>
    <h3 class="settings-h">uBlock Origin</h3>
    <div class="hint">Full uBlock Origin is Manifest V2 — its background page and
    scriptlets do not run under WebView2, so it cannot block normally here.
    <strong>uBlock Origin Lite</strong> is the MV3 edition built for this:
    its declarativeNetRequest rules run at network level in WebView2.
    Download the Lite release (.zip), then install it via
    Extensions → Install with the file path. Native blocking above already
    covers domain lists, cosmetic ad slots and YouTube ads; Lite adds
    its full maintained rulesets on top.</div>
    <div class="ext-install">
      <button id="ubol-download-btn" class="row-btn">Get uBlock Origin Lite</button>
      <button id="ubol-manage-btn" class="row-btn">Install an extension</button>
    </div>
    <h3 class="settings-h">Adblock filter lists</h3>
    <div class="hint" id="adblock-info"></div>
    <div class="ext-install">
      <button id="adblock-site-btn" class="row-btn"></button>
      <button id="filter-reload-btn" class="row-btn">Reload lists</button>
      <button id="filter-update-btn" class="row-btn">Update EasyList + EasyPrivacy (consent-gated)</button>
    </div>
    <div id="filter-result" class="hint"></div>
    <div id="clear-data-box">
    <h3 class="settings-h">Clear browsing data</h3>
    <div class="hint">Ctrl+Shift+Delete. Clearing cookies signs you out of sites.</div>
    <label class="consent-row"><input type="checkbox" id="clear-history" checked /> Browsing + download history</label>
    <label class="consent-row"><input type="checkbox" id="clear-cache" checked /> Cached images and files</label>
    <label class="consent-row"><input type="checkbox" id="clear-cookies" /> Cookies and site data</label>
    <div class="ext-install"><button id="clear-data-btn" class="row-btn">Clear data</button></div>
    <div id="clear-data-result" class="hint"></div>
    </div>
    <h3 class="settings-h">Default browser</h3>
    <div class="hint">Windows does not let apps set themselves as default. To make Vayuna your default: Windows Settings → Apps → Default apps → Vayuna (after installing a release build). Spellcheck uses WebView2's built-in checker; there is no per-browser toggle API exposed, so no switch is shown.</div>`;
  document.querySelector("#extra-sitesettings-btn")?.addEventListener(
    "click", () => openInternalTab("sitesettings"));
  tabsExtra.innerHTML = `
    <h3 class="settings-h">Never-sleep sites</h3>
    <div id="never-sleep-list"></div>`;
  profilesExtra.innerHTML = `
    <h3 class="settings-h">Profiles</h3>
    <div id="profiles-list"></div>
    <div class="ext-install">
      <input id="new-profile-name" type="text" placeholder="New profile name (e.g. Work)" />
      <button id="create-profile-btn" class="row-btn">Create profile</button>
    </div>
    <div class="hint">Each profile has its own cookies/logins, history, bookmarks, settings, extensions and vault. Opening a profile launches a new Vayuna window for it. Default keeps your existing data.</div>
    <h3 class="settings-h">Encrypted sync bundle (file-based, no server)</h3>
    <div class="ext-install">
      <input id="sync-path" type="text" spellcheck="false" placeholder="Bundle file path, e.g. D:\\vayuna-sync.vayuna" />
    </div>
    <div class="ext-install">
      <input id="sync-pass" type="password" placeholder="Bundle passphrase (8+ chars, independent of vault)" />
      <button id="sync-export-btn" class="row-btn">Export</button>
      <button id="sync-import-btn" class="row-btn">Import / merge</button>
    </div>
    <label class="consent-row"><input type="checkbox" id="sync-overwrite-vault" /> On import, overwrite existing vault with bundle vault</label>
    <label class="consent-row"><input type="checkbox" id="sync-apply-settings" /> On import, apply bundle settings</label>
    <div id="sync-result" class="hint">Move the bundle via USB or any cloud drive. It is passphrase-encrypted (Argon2id + XChaCha20-Poly1305); the vault inside stays separately encrypted.</div>
    <h3 class="settings-h">Account sync — restore on a fresh install</h3>
    <div class="hint">Reinstalled Windows? Sign in below, enter your sync passphrase, and your
    settings, bookmarks, history, workspaces, tab groups and session come back.
    The bundle is encrypted with your passphrase before upload — the provider only
    ever sees an encrypted blob. No telemetry, no Vayuna server. The password vault
    inside stays separately encrypted with its own master password.
    Chrome Sync itself is private to Google Chrome, so Vayuna syncs the encrypted
    bundle to <em>your</em> account instead.</div>
    <div class="ext-install">
      <select id="sync-provider">
        <option value="">Off</option>
        <option value="google">Google Drive (sign in with Google)</option>
        <option value="webdav">WebDAV / Nextcloud account</option>
        <option value="folder">Local folder (Syncthing / Dropbox / OneDrive folder)</option>
      </select>
      <input id="sync-provider-pass" type="password" placeholder="Sync passphrase (8+ chars)" />
    </div>
    <div id="sync-google-box">
      <div class="hint">Google sign-in needs your own free OAuth client ID (Vayuna ships none and
      sends nothing to us): console.cloud.google.com → APIs &amp; Services → enable
      <em>Google Drive API</em> → Credentials → Create OAuth client ID → Desktop app.
      Paste the client ID here. Only the <code>drive.appdata</code> scope is requested —
      Vayuna can only see its own hidden app-data folder, never your Drive files.</div>
      <div class="ext-install">
        <input id="sync-google-client" type="text" spellcheck="false" placeholder="Google OAuth client ID (…apps.googleusercontent.com)" />
        <button id="sync-google-connect" class="row-btn">Sign in with Google</button>
        <button id="sync-google-disconnect" class="row-btn">Disconnect</button>
      </div>
      <div id="sync-google-status" class="hint"></div>
    </div>
    <div id="sync-webdav-box">
      <div class="hint">Works with Nextcloud/ownCloud and most WebDAV hosts. Use an
      <strong>app password</strong>, never your main account password — it is stored in this
      profile's settings file.</div>
      <div class="ext-install">
        <input id="sync-webdav-url" type="text" spellcheck="false" placeholder="https://cloud.example.com/remote.php/dav/files/you" />
      </div>
      <div class="ext-install">
        <input id="sync-webdav-user" type="text" spellcheck="false" placeholder="Username" />
        <input id="sync-webdav-pass" type="password" placeholder="App password" />
      </div>
    </div>
    <div id="sync-folder-box">
      <div class="hint">Secondary option: a folder your own tools sync (Syncthing P2P, Dropbox,
      OneDrive). Zero account, but a wiped PC with no second device cannot restore from this alone.</div>
      <div class="ext-install">
        <input id="sync-folder-path" type="text" spellcheck="false" placeholder="e.g. D:\\Syncthing\\vayuna-sync" />
      </div>
    </div>
    <div class="ext-install">
      <button id="sync-push-btn" class="row-btn">Back up now (upload)</button>
      <button id="sync-pull-btn" class="row-btn">Restore from sync (download)</button>
    </div>
    <label class="consent-row"><input type="checkbox" id="sync-auto" /> Auto-backup periodically and on startup (newest wins, previous kept as backup)</label>
    <div class="hint">Auto-backup needs the passphrase saved on this device (stored in profile settings).
    Leave it off to type the passphrase each time. <span id="sync-last"></span></div>
    <div id="sync-provider-result" class="hint"></div>`;
  importExtra.innerHTML = `
    <h3 class="settings-h">Import from another browser</h3>
    <div id="import-sources"></div>
    <div class="ext-install">
      <input id="import-bookmarks-path" type="text" spellcheck="false"
        placeholder="Custom Bookmarks file path" />
      <button id="import-bookmarks-btn" class="row-btn">Import bookmarks</button>
    </div>
    <div class="ext-install">
      <input id="import-history-path" type="text" spellcheck="false"
        placeholder="Custom History file path" />
      <button id="import-history-btn" class="row-btn">Import history</button>
    </div>
    <div id="import-result" class="hint"></div>`;

  const result = $("#import-result");
  const doImport = async (kind: "bookmarks" | "history", path: string) => {
    result.textContent = "Importing…";
    try {
      const count = await invoke<number>(
        kind === "bookmarks" ? "import_bookmarks" : "import_history",
        { path },
      );
      result.textContent = `Imported ${count} ${kind} (duplicates skipped).`;
    } catch (e) {
      result.textContent = `Import failed: ${String(e)}`;
    }
  };
  $("#import-bookmarks-btn").addEventListener("click", () => {
    const path = $<HTMLInputElement>("#import-bookmarks-path").value.trim();
    if (path) void doImport("bookmarks", path);
  });
  $("#import-history-btn").addEventListener("click", () => {
    const path = $<HTMLInputElement>("#import-history-path").value.trim();
    if (path) void doImport("history", path);
  });

  $("#clear-data-btn").addEventListener("click", async () => {
    const el = $("#clear-data-result");
    el.textContent = "Clearing…";
    try {
      el.textContent = await invoke<string>("clear_browsing_data", {
        history: $<HTMLInputElement>("#clear-history").checked,
        cache: $<HTMLInputElement>("#clear-cache").checked,
        cookies: $<HTMLInputElement>("#clear-cookies").checked,
      });
      render(await invoke<Snapshot>("get_state"));
    } catch (e) {
      el.textContent = `Clear failed: ${String(e)}`;
    }
  });

  const sources = await invoke<ImportSource[]>("detect_import_sources");
  if (effectivePanelKind() !== "settings") return;
  const sourcesEl = $("#import-sources");
  for (const src of sources) {
    if (!src.bookmarksExists && !src.historyExists) continue;
    const row = document.createElement("div");
    row.className = "list-row";
    row.innerHTML = `<div class="row-main">
        <div class="row-title">${escapeHtml(src.browser)}</div>
        <div class="row-sub">${escapeHtml(src.bookmarksPath)}</div>
      </div>`;
    if (src.bookmarksExists) {
      const btn = document.createElement("button");
      btn.className = "row-btn";
      btn.textContent = "Bookmarks";
      btn.addEventListener("click", () =>
        void doImport("bookmarks", src.bookmarksPath),
      );
      row.appendChild(btn);
    }
    if (src.historyExists) {
      const btn = document.createElement("button");
      btn.className = "row-btn";
      btn.textContent = "History";
      btn.addEventListener("click", () =>
        void doImport("history", src.historyPath),
      );
      row.appendChild(btn);
    }
    sourcesEl.appendChild(row);
  }
  if (sourcesEl.children.length === 0) {
    sourcesEl.innerHTML = `<div class="hint">No Chrome/Thorium/Brave/Edge profile found in the usual places — use a custom path above.</div>`;
  }

  const permissions = await invoke<PermissionRule[]>("list_permissions");
  if (effectivePanelKind() !== "settings") return;
  const permEl = $("#permissions-list");
  if (permissions.length === 0) {
    permEl.innerHTML = `<div class="hint">No remembered site permissions. Sites that ask (camera, mic, location…) prompt in the toolbar; unknown requests are denied until you allow them.</div>`;
  }
  for (const rule of permissions) {
    const row = document.createElement("div");
    row.className = "list-row";
    row.innerHTML = `<div class="row-main">
        <div class="row-title">${escapeHtml(rule.host)}</div>
        <div class="row-sub">${escapeHtml(rule.kind)} — ${escapeHtml(rule.decision)}</div>
      </div>`;
    const del = document.createElement("button");
    del.className = "row-btn";
    del.textContent = "Forget";
    del.addEventListener("click", async () => {
      await invoke("delete_permission", { host: rule.host, kind: rule.kind });
      void renderSettingsExtra();
    });
    row.appendChild(del);
    permEl.appendChild(row);
  }

  const neverEl = $("#never-sleep-list");
  if (!snap || snap.neverSleep.length === 0) {
    neverEl.innerHTML = `<div class="hint">None. Right-click a tab → “Never sleep this site” to exempt it from suspend/discard.</div>`;
  } else {
    for (const host of snap.neverSleep) {
      const row = document.createElement("div");
      row.className = "list-row";
      row.innerHTML = `<div class="row-main"><div class="row-title">${escapeHtml(host)}</div></div>`;
      const del = document.createElement("button");
      del.className = "row-btn";
      del.textContent = "Remove";
      del.addEventListener("click", async () => {
        await invoke("toggle_never_sleep", { host });
        void renderSettingsExtra();
      });
      row.appendChild(del);
      neverEl.appendChild(row);
    }
  }
  void renderProfilesExtra();
  renderAdblockExtra();
  renderSyncExtra();
  void renderAddressesSettings();
}

async function renderProfilesExtra() {
  const el = document.querySelector<HTMLElement>("#profiles-list");
  if (!el || !snap) return;
  el.innerHTML = "";
  for (const name of snap.profiles) {
    const row = document.createElement("div");
    row.className = "list-row";
    row.innerHTML = `<div class="row-main"><div class="row-title">${escapeHtml(name)}${name === snap.profileName ? " (current)" : ""}</div></div>`;
    if (name !== snap.profileName) {
      const btn = document.createElement("button");
      btn.className = "row-btn";
      btn.textContent = "Open in new window";
      btn.addEventListener("click", () =>
        void invoke("open_profile", { name }).catch((e) => showNotice(String(e))),
      );
      row.appendChild(btn);
    }
    el.appendChild(row);
  }
  $("#create-profile-btn").addEventListener("click", async () => {
    const name = $<HTMLInputElement>("#new-profile-name").value.trim();
    if (!name) return;
    try {
      await invoke("create_profile", { name });
      render(await invoke<Snapshot>("get_state"));
      if (effectivePanelKind() === "settings") renderSettingsPanel();
    } catch (e) {
      showNotice(String(e));
    }
  });
}

function renderAdblockExtra() {
  if (!snap) return;
  const info = document.querySelector<HTMLElement>("#adblock-info");
  if (info)
    info.textContent = `${snap.filterRuleCount} domain rules loaded (bundled + profile filterlist.txt + downloaded EasyList). Blocked this session: ${snap.blockedCount}. Disabled on: ${snap.adblockDisabledSites.join(", ") || "no sites"}.`;
  const host = activeTab() ? hostOf(activeTab()!.url) : null;
  const btn = document.querySelector<HTMLButtonElement>("#adblock-site-btn");
  if (btn) {
    const disabled = host ? snap.adblockDisabledSites.includes(host) : false;
    btn.textContent = host
      ? disabled
        ? `Enable blocking on ${host}`
        : `Disable blocking on ${host}`
      : "No site";
    btn.disabled = !host;
    btn.onclick = async () => {
      if (!host) return;
      await invoke("toggle_adblock_site", { host });
      render(await invoke<Snapshot>("get_state"));
      if (effectivePanelKind() === "settings") renderSettingsPanel();
    };
  }
  const ubolDl = document.querySelector<HTMLButtonElement>("#ubol-download-btn");
  if (ubolDl)
    ubolDl.onclick = () =>
      void invoke("new_tab", {
        url: "https://github.com/uBlockOrigin/uBOL-home/releases",
      });
  const ubolManage = document.querySelector<HTMLButtonElement>("#ubol-manage-btn");
  if (ubolManage) ubolManage.onclick = () => openInternalTab("extensions");
  const result = document.querySelector<HTMLElement>("#filter-result");
  const reloadBtn = document.querySelector<HTMLButtonElement>("#filter-reload-btn");
  if (reloadBtn)
    reloadBtn.onclick = async () => {
      const n = await invoke<number>("reload_filter_lists");
      if (result) result.textContent = `Reloaded: ${n} rules.`;
      render(await invoke<Snapshot>("get_state"));
    };
  const updateBtn = document.querySelector<HTMLButtonElement>("#filter-update-btn");
  if (updateBtn)
    updateBtn.onclick = async () => {
      if (result) result.textContent = "Downloading EasyList…";
      try {
        const n = await invoke<number>("update_filter_lists");
        if (result) result.textContent = `Updated: ${n} domain rules loaded.`;
        render(await invoke<Snapshot>("get_state"));
      } catch (e) {
        if (result) result.textContent = String(e);
      }
    };
}

function renderSyncExtra() {
  const result = document.querySelector<HTMLElement>("#sync-result");
  const run = async (kind: "export" | "import") => {
    const path = $<HTMLInputElement>("#sync-path").value.trim();
    const passphrase = $<HTMLInputElement>("#sync-pass").value;
    if (!path || !passphrase) {
      if (result) result.textContent = "Enter a bundle path and passphrase first.";
      return;
    }
    try {
      const msg =
        kind === "export"
          ? await invoke<string>("export_sync_bundle", { path, passphrase })
          : await invoke<string>("import_sync_bundle", {
              path,
              passphrase,
              overwriteVault: $<HTMLInputElement>("#sync-overwrite-vault").checked,
              applySettings: $<HTMLInputElement>("#sync-apply-settings").checked,
            });
      if (result) result.textContent = msg;
      render(await invoke<Snapshot>("get_state"));
    } catch (e) {
      if (result) result.textContent = String(e);
    }
  };
  wireSyncProviders();
  const exp = document.querySelector<HTMLButtonElement>("#sync-export-btn");
  if (exp) exp.onclick = () => void run("export");
  const imp = document.querySelector<HTMLButtonElement>("#sync-import-btn");
  if (imp) imp.onclick = () => void run("import");
}


// --- account sync providers (Google Drive / WebDAV / local folder) ---

interface GoogleSyncStatus {
  connected: boolean;
  email: string;
  hasClientId: boolean;
}

function wireSyncProviders() {
  if (!snap) return;
  const st = snap.settings;
  const provider = $<HTMLSelectElement>("#sync-provider");
  const pass = $<HTMLInputElement>("#sync-provider-pass");
  const result = $("#sync-provider-result");
  provider.value = st.syncProvider ?? "";
  pass.value = st.syncPassphrase ?? "";
  $<HTMLInputElement>("#sync-google-client").value = st.googleClientId ?? "";
  $<HTMLInputElement>("#sync-webdav-url").value = st.webdavUrl ?? "";
  $<HTMLInputElement>("#sync-webdav-user").value = st.webdavUser ?? "";
  $<HTMLInputElement>("#sync-webdav-pass").value = st.webdavPass ?? "";
  $<HTMLInputElement>("#sync-folder-path").value = st.syncFolder ?? "";
  $<HTMLInputElement>("#sync-auto").checked = !!st.syncAuto;
  const last = $("#sync-last");
  last.textContent = st.syncLastAt
    ? `Last synced ${new Date(st.syncLastAt * 1000).toLocaleString()}.`
    : "Never synced yet.";
  const showBoxes = () => {
    $("#sync-google-box").hidden = provider.value !== "google";
    $("#sync-webdav-box").hidden = provider.value !== "webdav";
    $("#sync-folder-box").hidden = provider.value !== "folder";
  };
  showBoxes();
  const saveSyncSettings = async () => {
    if (!snap) return;
    const auto = $<HTMLInputElement>("#sync-auto").checked;
    await invoke("set_settings", {
      settings: {
        ...snap.settings,
        syncProvider: provider.value,
        googleClientId: $<HTMLInputElement>("#sync-google-client").value.trim(),
        webdavUrl: $<HTMLInputElement>("#sync-webdav-url").value.trim(),
        webdavUser: $<HTMLInputElement>("#sync-webdav-user").value.trim(),
        webdavPass: $<HTMLInputElement>("#sync-webdav-pass").value,
        syncFolder: $<HTMLInputElement>("#sync-folder-path").value.trim(),
        syncAuto: auto,
        // Passphrase is only persisted when auto-backup is on.
        syncPassphrase: auto ? pass.value : "",
      },
    });
    render(await invoke<Snapshot>("get_state"));
  };
  provider.addEventListener("change", () => { showBoxes(); void saveSyncSettings(); });
  $<HTMLInputElement>("#sync-auto").addEventListener("change", () => void saveSyncSettings());
  const refreshGoogle = async () => {
    const el = $("#sync-google-status");
    try {
      const status = await invoke<GoogleSyncStatus>("google_sync_status");
      el.textContent = status.connected
        ? `Signed in as ${status.email || "Google account"} — bundle lives in your Drive app-data folder.`
        : status.hasClientId
          ? "Not signed in yet."
          : "Add your OAuth client ID above, then sign in.";
    } catch (e) {
      el.textContent = String(e);
    }
  };
  void refreshGoogle();
  $("#sync-google-connect").addEventListener("click", async () => {
    await saveSyncSettings();
    result.textContent = "Opening Google sign-in in your default browser… finish there, then come back (up to 3 minutes).";
    try {
      result.textContent = await invoke<string>("google_sync_connect");
      await refreshGoogle();
    } catch (e) {
      result.textContent = `Google sign-in failed: ${String(e)}`;
    }
  });
  $("#sync-google-disconnect").addEventListener("click", async () => {
    result.textContent = await invoke<string>("google_sync_disconnect").catch((e) => String(e));
    await refreshGoogle();
  });
  const runSync = async (direction: "push" | "pull") => {
    await saveSyncSettings();
    const passphrase = pass.value;
    if (passphrase.length < 8) {
      result.textContent = "Enter a sync passphrase (8+ chars) first — it encrypts the bundle; without it nobody, including the provider, can read it. Lose it and the backup is unrecoverable.";
      return;
    }
    const overwriteVault = $<HTMLInputElement>("#sync-overwrite-vault").checked;
    const applySettings = direction === "pull"
      ? true
      : $<HTMLInputElement>("#sync-apply-settings").checked;
    result.textContent = direction === "push" ? "Encrypting and uploading…" : "Downloading and decrypting…";
    try {
      const cmd = {
        google: direction === "push" ? "google_sync_push" : "google_sync_pull",
        webdav: direction === "push" ? "webdav_sync_push" : "webdav_sync_pull",
        folder: direction === "push" ? "sync_folder_push" : "sync_folder_pull",
      }[provider.value];
      if (!cmd) {
        result.textContent = "Pick a sync provider first (Google, WebDAV, or local folder).";
        return;
      }
      result.textContent = await invoke<string>(cmd, {
        passphrase,
        overwriteVault,
        applySettings,
      });
      render(await invoke<Snapshot>("get_state"));
    } catch (e) {
      result.textContent = `Sync failed: ${String(e)}`;
    }
  };
  $("#sync-push-btn").addEventListener("click", () => void runSync("push"));
  $("#sync-pull-btn").addEventListener("click", () => void runSync("pull"));
}

// --- omnibox + suggestions ---

const SUGGESTION_ICONS: Record<string, string> = {
  bookmark:
    '<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor" aria-hidden="true"><path d="M12 17.27L18.18 21l-1.64-7.03L22 9.24l-7.19-.61L12 2 9.19 8.63 2 9.24l5.46 4.73L5.82 21z"/></svg>',
  history:
    '<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor" aria-hidden="true"><path d="M13 3a9 9 0 0 0-9 9H1l4 4 4-4H6a7 7 0 1 1 7 7 7 7 0 0 1-7-7H4a9 9 0 1 0 9-9zm-1 5v5l4.28 2.54.72-1.21-3.5-2.08V8H12z"/></svg>',
  search:
    '<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor" aria-hidden="true"><path d="M15.5 14h-.79l-.28-.27a6.5 6.5 0 1 0-.7.7l.27.28v.79l5 4.99L20.49 19l-4.99-5zm-6 0A4.5 4.5 0 1 1 14 9.5 4.5 4.5 0 0 1 9.5 14z"/></svg>',
};

function renderSuggestions() {
  if (IS_INTERNAL) {
    suggestions = [];
    suggestionsEl.hidden = true;
    suggestionsEl.innerHTML = "";
    return;
  }
  suggestionsEl.innerHTML = "";
  if (suggestions.length === 0) {
    suggestionsEl.hidden = true;
    updateOverlay();
    return;
  }
  suggestionsEl.hidden = false;
  suggestions.slice(0, 8).forEach((sug, i) => {
    const el = document.createElement("div");
    el.className = "suggestion" + (i === suggestionIndex ? " selected" : "");
    const fav = faviconUrl(sug.url);
    el.innerHTML = `<span class="s-icon">${SUGGESTION_ICONS[sug.kind] ?? SUGGESTION_ICONS.search}${
      fav
        ? `<img class="s-favicon" width="16" height="16" decoding="async" src="${escapeHtml(fav)}" alt="" onerror="this.remove()" />`
        : ""
    }</span>
      <span class="s-title">${escapeHtml(sug.title || sug.url)}</span>
      <span class="s-url">${escapeHtml(sug.url)}</span>`;
    el.addEventListener("mousedown", (e) => {
      e.preventDefault();
      hideSuggestions();
      void invoke("navigate", { input: sug.url });
      omnibox.blur();
    });
    el.addEventListener("mouseenter", () => setSuggestionIndex(i, false));
    suggestionsEl.appendChild(el);
  });
  // Position + reveal in the same frame the rows paint: no laggy
  // slide/fade, no resize flicker.
  updateOverlay();
}

/// Arrow-key / hover selection: class toggle only, no DOM rebuild.
function setSuggestionIndex(i: number, fillOmnibox: boolean) {
  suggestionIndex = i;
  [...suggestionsEl.children].forEach((el, j) =>
    el.classList.toggle("selected", j === i),
  );
  if (fillOmnibox) {
    omnibox.value =
      i >= 0 && suggestions[i] ? suggestions[i].url : suggestionQuery;
  }
}

/// Instant local matches from data already in the snapshot
/// (bookmarks + open tabs). History joins a beat later via IPC and
/// replaces the list in place — the dropdown never waits on it.
function localSuggestions(query: string): Suggestion[] {
  const q = query.toLowerCase();
  const out: Suggestion[] = [];
  const seen = new Set<string>();
  const push = (url: string, title: string, kind: string) => {
    if (seen.has(url) || out.length >= 8) return;
    if (!url.toLowerCase().includes(q) && !title.toLowerCase().includes(q))
      return;
    seen.add(url);
    out.push({ url, title, kind });
  };
  for (const b of snap?.bookmarks ?? []) push(b.url, b.title, "bookmark");
  for (const t of snap?.tabs ?? []) {
    if (t.url !== "about:blank") push(t.url, t.title, "history");
  }
  return out;
}

omnibox.addEventListener("input", () => {
  if (IS_INTERNAL) return;
  const query = omnibox.value.trim();
  suggestionQuery = omnibox.value;
  // Suggestions are local history/bookmarks only (never network);
  // the Privacy toggle hides even those.
  if (!query || snap?.settings.searchSuggestions === false) {
    hideSuggestions();
    return;
  }
  // Synchronous local render on the keystroke — no debounce.
  const local = localSuggestions(query);
  if (local.length > 0 || suggestions.length === 0) {
    suggestions = local;
    suggestionIndex = -1;
    renderSuggestions();
  }
  // History via IPC immediately (no timer); stale replies dropped.
  const seq = ++suggestionSeq;
  void invoke<Suggestion[]>("suggestions", { query }).then((rows) => {
    if (seq !== suggestionSeq || omnibox.value.trim() !== query) return;
    const merged = [...rows];
    for (const l of local) {
      if (!merged.some((r) => r.url === l.url) && merged.length < 8)
        merged.push(l);
    }
    suggestions = merged.slice(0, 8);
    suggestionIndex = -1;
    renderSuggestions();
  });
});

omnibox.addEventListener("keydown", (e) => {
  if (e.key === "ArrowDown" && suggestions.length > 0) {
    e.preventDefault();
    setSuggestionIndex(
      Math.min(suggestionIndex + 1, suggestions.length - 1),
      true,
    );
  } else if (e.key === "ArrowUp" && suggestions.length > 0) {
    e.preventDefault();
    setSuggestionIndex(Math.max(suggestionIndex - 1, -1), true);
  } else if (e.key === "Enter" && suggestionIndex >= 0) {
    e.preventDefault();
    const target = suggestions[suggestionIndex];
    hideSuggestions();
    void invoke("navigate", { input: target.url });
    omnibox.blur();
  } else if (e.key === "Escape") {
    hideSuggestions();
    omnibox.blur();
    void invoke("focus_content");
  }
});

// Outside click dismisses immediately (blur timeout is the backstop).
document.addEventListener("mousedown", (e) => {
  if (suggestions.length === 0) return;
  const t = e.target as Node;
  if (!suggestionsEl.contains(t) && !$("#omnibox-wrap").contains(t))
    hideSuggestions();
});

omnibox.addEventListener("focus", () => omnibox.select());
omnibox.addEventListener("blur", () => {
  if (IS_INTERNAL) return;
  // Native chrome Phase 1: omnibox editing temporarily reveals the
  // webview strip over the native strip; blur hides it again.
  if (snap?.nativeChrome) void invoke("native_chrome_omnibox_done");
  window.setTimeout(hideSuggestions, 120);
  const tab = activeTab();
  omnibox.value = tab && tab.url !== "about:blank" ? tab.url : "";
});

$("#toolbar").addEventListener("submit", (e) => {
  e.preventDefault();
  if (IS_INTERNAL) return;
  const input = omnibox.value.trim();
  if (!input) return;
  hideSuggestions();
  void invoke("navigate", { input });
  omnibox.blur();
  void invoke("focus_content");
});

// --- toolbar buttons ---

$("#back").addEventListener("click", () => void invoke("go_back"));
$("#forward").addEventListener("click", () => void invoke("go_forward"));
$("#reload").addEventListener("click", () => {
  if (activeTab()?.loading) void invoke("stop_loading");
  else void invoke("reload");
});
$("#bookmark-btn").addEventListener("click", () =>
  void invoke("toggle_bookmark"),
);
$("#fishgl").addEventListener("click", () =>
  void invoke("navigate", { input: FISHGL_URL }),
);
$("#zoom-badge").addEventListener("click", () =>
  void invoke("zoom", { direction: 0 }),
);
$("#home-btn").addEventListener("click", () => {
  const home = snap?.settings.homepageUrl?.trim();
  void invoke("navigate", { input: home || "vayuna://newtab" });
});
$("#extensions-btn").addEventListener("click", () => toggleDropdown("extensions"));
$("#bookmarks-btn").addEventListener("click", () => toggleDropdown("bookmarks"));
$("#downloads-btn").addEventListener("click", () => toggleDropdown("downloads"));
$("#menu-btn").addEventListener("click", () => toggleDropdown("main"));
$("#site-info-btn").addEventListener("click", () => toggleDropdown("siteinfo"));
$("#consent-banner-start").addEventListener("click", async () => {
  consentBanner.hidden = true;
  render(
    await invoke<Snapshot>("set_consent", {
      filterUpdates: false,
      crashReports: false,
    }),
  );
  updateOverlay(true);
  void invoke("focus_content");
});
$("#consent-banner-restore").addEventListener("click", () => {
  openInternalTab("settings");
  window.setTimeout(() => {
    document.getElementById("set-sec-profiles")?.scrollIntoView({ behavior: "smooth" });
  }, 350);
});
$("#consent-banner-review").addEventListener("click", () => {
  consentBanner.hidden = true;
  openPanel("consent");
});
$("#panel-close").addEventListener("click", () => {
  if (IS_INTERNAL) return;
  closeOverlay();
  void invoke("focus_content");
});
$("#new-tab").addEventListener("click", async () => {
  await invoke("new_tab", { url: null });
  await focusOmnibox();
});

async function focusOmnibox() {
  if (IS_INTERNAL) {
    if (internalRoute === "newtab") {
      const input = ntpEl.querySelector<HTMLInputElement>("#ntp-input");
      input?.focus();
      input?.select();
    } else {
      // Ask Rust to focus the native strip's omnibox; never focus the
      // hidden web omnibox in this tab.
      await invoke("focus_chrome").catch(() => undefined);
    }
    return;
  }
  await invoke("focus_chrome");
  omnibox.focus();
  omnibox.select();
}

// --- find bar ---

function openFind() {
  if (IS_INTERNAL) {
    closeMenu();
    findBar.hidden = false;
    updateOverlay();
    findInput.focus();
    findInput.select();
    return;
  }
  closeExtPopup();
  panelKind = null;
  panel.hidden = true;
  clearPanelDom();
  closeDropdown();
  hideSuggestions();
  findBar.hidden = false;
  updateOverlay();
  void invoke("focus_chrome").then(() => {
    findInput.focus();
    findInput.select();
  });
}

function closeFind() {
  findBar.hidden = true;
  if (IS_INTERNAL) {
    updateOverlay();
    void invoke("stop_find");
    return;
  }
  syncInternalPage(true);
  updateOverlay();
  void invoke("stop_find");
  void invoke("focus_content");
}

let findCountTimer = 0;
function updateFindCount() {
  const text = findInput.value;
  const el = document.querySelector<HTMLElement>("#find-count");
  if (!el) return;
  if (!text) { el.textContent = ""; return; }
  window.clearTimeout(findCountTimer);
  findCountTimer = window.setTimeout(async () => {
    const count = await invoke<number>("find_count", { text }).catch(() => 0);
    el.textContent = count > 0 ? `${count} match${count === 1 ? "" : "es"}` : "No matches";
  }, 250);
}

function doFind(forward: boolean) {
  const text = findInput.value;
  if (text) void invoke("find_in_page", { text, forward });
}

findInput.addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    e.preventDefault();
    doFind(!e.shiftKey);
  } else if (e.key === "Escape") {
    e.preventDefault();
    closeFind();
  }
});
findInput.addEventListener("input", () => { doFind(true); updateFindCount(); });
$("#find-next").addEventListener("click", () => doFind(true));
$("#find-prev").addEventListener("click", () => doFind(false));
$("#find-close").addEventListener("click", closeFind);

// --- shortcuts (chrome keydown + content accelerator events) ---

async function handleShortcut(action: string) {
  if (!snap) return;
  if (extPopup && action === "esc") {
    closeExtPopup();
    void invoke("focus_content");
    return;
  }
  // App mode: chromeless single page. Keep reload/find/fullscreen/
  // esc/print; tab/window/panel shortcuts have no UI to land in.
  if (
    !IS_INTERNAL &&
    snap.appMode &&
    !["ctrl+r", "f5", "ctrl+f", "f11", "esc", "ctrl+p", "alt+left", "alt+right"].includes(action)
  ) {
    return;
  }
  const tabs = snap.tabs;
  const index = tabs.findIndex((t) => t.id === snap?.activeId);
  switch (action) {
    case "ctrl+t":
      await invoke("new_tab", { url: null });
      await focusOmnibox();
      break;
    case "ctrl+shift+t":
      await invoke("reopen_closed_tab");
      break;
    case "ctrl+w":
      await invoke("close_tab", { id: snap.activeId });
      break;
    case "ctrl+tab": {
      if (snap.settings.mruTabSwitch && snap.mru.length > 1) {
        await invoke("activate_tab", { id: snap.mru[1] });
      } else {
        const next = tabs[(index + 1) % tabs.length];
        if (next) await invoke("activate_tab", { id: next.id });
      }
      break;
    }
    case "ctrl+shift+tab": {
      if (snap.settings.mruTabSwitch && snap.mru.length > 1) {
        await invoke("activate_tab", { id: snap.mru[snap.mru.length - 1] });
      } else {
        const prev = tabs[(index - 1 + tabs.length) % tabs.length];
        if (prev) await invoke("activate_tab", { id: prev.id });
      }
      break;
    }
    case "ctrl+p":
      await invoke("print_page");
      break;
    case "ctrl+shift+n":
      await invoke("open_incognito_window", { url: null });
      break;
    case "ctrl+n":
      await invoke("new_window").catch((e) => showNotice(String(e)));
      break;
    case "ctrl+shift+r":
      openPanel("reader");
      break;
    case "ctrl+shift+a":
      openPanel("tabsearch");
      break;
    case "f12":
    case "ctrl+shift+i":
      void invoke("open_devtools").catch((e) => showNotice(String(e)));
      break;
    case "f11":
      void toggleFullscreen();
      break;
    case "ctrl+s":
      void invoke("save_page").catch((e) => showNotice(String(e)));
      break;
    case "ctrl+shift+m": {
      const t = activeTab();
      if (t) void invoke("toggle_mute_tab", { id: t.id });
      break;
    }
    case "ctrl+shift+delete":
      openClearData();
      break;
    case "shift+esc":
      openInternalTab("taskmanager");
      break;
    case "ctrl+shift+s":
      await invoke("toggle_side_panel");
      break;
    case "ctrl+shift+\\":
      await invoke("split_focus_other");
      break;
    case "ctrl+l":
      if (!IS_INTERNAL) closeOverlay();
      await focusOmnibox();
      break;
    case "ctrl+f":
      openFind();
      break;
    case "ctrl+d":
      await invoke("toggle_bookmark");
      break;
    case "ctrl+r":
    case "f5":
      await invoke("reload");
      break;
    case "ctrl+h":
      openPanel("history");
      break;
    case "ctrl+j":
      openInternalTab("downloads");
      break;
    case "ctrl+shift+o":
      openInternalTab("bookmarks");
      break;
    case "ctrl+shift+b": {
      const order = ["always", "newtab", "never"];
      const cur = order.indexOf(snap.settings.bookmarksBarMode ?? "newtab");
      const next = order[(cur + 1) % order.length];
      render(await invoke<Snapshot>("set_settings", {
        settings: { ...snap.settings, bookmarksBarMode: next },
      }));
      // On the NTP the bar appearing/disappearing is the feedback;
      // a notice menu would hide the NTP itself. Elsewhere (where
      // newtab vs never look identical) name the mode.
      if (activeTab()?.url !== "about:blank") {
        showNotice(
          `Bookmarks bar: ${BOOKMARKS_BAR_MODES.find(([v]) => v === next)?.[1] ?? next}`,
        );
      }
      break;
    }
    case "ctrl+=":
      await invoke("zoom", { direction: 1 });
      break;
    case "ctrl+-":
      await invoke("zoom", { direction: -1 });
      break;
    case "ctrl+0":
      await invoke("zoom", { direction: 0 });
      break;
    case "alt+left":
      await invoke("go_back");
      break;
    case "alt+right":
      await invoke("go_forward");
      break;
    case "esc":
      if (IS_INTERNAL) {
        // Dismiss transient layers only; the internal page itself is
        // a tab and stays. Loading-stop still applies.
        if (!findBar.hidden) closeFind();
        else if (!contextMenu.hidden) closeMenu();
        else if (activeTab()?.loading) await invoke("stop_loading");
      } else if (dropdownKind) {
        closeDropdown();
      } else if (panelKind || !findBar.hidden || suggestions.length > 0 || !contextMenu.hidden || !consentBanner.hidden) {
        closeOverlay();
        void invoke("stop_find");
        void invoke("focus_content");
      } else if (activeTab()?.loading) {
        await invoke("stop_loading");
      }
      break;
    default: {
      const match = /^ctrl\+([1-9])$/.exec(action);
      if (match) {
        const n = Number(match[1]);
        const target = n === 9 ? tabs[tabs.length - 1] : tabs[n - 1];
        if (target) await invoke("activate_tab", { id: target.id });
      }
    }
  }
}

window.addEventListener("keydown", (e) => {
  const key = e.key.toLowerCase();
  let action: string | null = null;
  if ((e.ctrlKey || e.metaKey) && e.shiftKey) {
    if (key === "t") action = "ctrl+shift+t";
    else if (key === "a") action = "ctrl+shift+a";
    else if (key === "s") action = "ctrl+shift+s";
    else if (key === "\\") action = "ctrl+shift+\\";
    else if (key === "tab") action = "ctrl+shift+tab";
    else if (key === "b") action = "ctrl+shift+b";
    else if (key === "n") action = "ctrl+shift+n";
    else if (key === "r") action = "ctrl+shift+r";
    else if (key === "o") action = "ctrl+shift+o";
    else if (key === "i") action = "ctrl+shift+i";
    else if (key === "m") action = "ctrl+shift+m";
    else if (key === "delete") action = "ctrl+shift+delete";
  } else if (e.ctrlKey || e.metaKey) {
    if ("twfldrhjpsn".includes(key)) action = `ctrl+${key}`;
    else if (key === "tab") action = "ctrl+tab";
    else if (key === "=" || key === "+") action = "ctrl+=";
    else if (key === "-") action = "ctrl+-";
    else if (/^[0-9]$/.test(key)) action = `ctrl+${key}`;
  } else if (e.shiftKey && key === "escape" && !e.ctrlKey && !e.metaKey && !e.altKey)
    action = "shift+esc";
  else if (e.altKey && key === "arrowleft") action = "alt+left";
  else if (e.altKey && key === "arrowright") action = "alt+right";
  else if (key === "f5") action = "f5";
  else if (key === "f11") action = "f11";
  else if (key === "f12") action = "f12";
  else if (key === "escape" && document.activeElement !== omnibox && document.activeElement !== findInput)
    action = "esc";

  if (action) {
    e.preventDefault();
    void handleShortcut(action);
  }
});

// --- site permission prompts ---

const PERMISSION_LABELS: Record<string, string> = {
  microphone: "use your microphone",
  camera: "use your camera",
  geolocation: "know your location",
  notifications: "send notifications",
  "clipboard-read": "read your clipboard",
  "display-capture": "capture your screen",
  midi: "access MIDI devices",
  sensors: "access motion sensors",
  "media-key-system": "access DRM media keys",
  "local-fonts": "access local fonts",
  "window-management": "manage windows",
  "pointer-lock": "lock your pointer",
  "automatic-downloads": "download multiple files",
  "file-system-access": "access files",
  autoplay: "autoplay media",
  other: "use a device capability",
};

function renderPermissionBar() {
  const req = permissionQueue[0];
  if (!req) {
    permissionBar.hidden = true;
    permissionBar.innerHTML = "";
    updateOverlay();
    return;
  }
  permissionBar.hidden = false;
  permissionBar.innerHTML = "";
  const text = document.createElement("span");
  text.className = "permission-text";
  text.textContent = `${req.host} wants to ${PERMISSION_LABELS[req.kind] ?? req.kind}. It was denied for now.`;
  permissionBar.appendChild(text);
  const decide = (decision: string | null, reload: boolean) => {
    permissionQueue.shift();
    if (decision) {
      void invoke("set_permission", {
        host: req.host,
        kind: req.kind,
        decision,
        tabId: req.tabId,
        reload,
      });
    }
    renderPermissionBar();
  };
  const allow = document.createElement("button");
  allow.className = "primary-btn";
  allow.textContent = "Allow & reload";
  allow.title = "Remember allow for this site and reload so it can ask again";
  allow.addEventListener("click", () => decide("allow", true));
  const block = document.createElement("button");
  block.textContent = "Block";
  block.addEventListener("click", () => decide("block", false));
  const dismiss = document.createElement("button");
  dismiss.textContent = "Dismiss";
  dismiss.addEventListener("click", () => decide(null, false));
  permissionBar.append(allow, block, dismiss);
  updateOverlay();
}

void listen<PermissionRequest>("vayuna://permission-request", (event) => {
  if (IS_INTERNAL) return;
  const req = event.payload;
  if (
    !permissionQueue.some((q) => q.host === req.host && q.kind === req.kind)
  ) {
    permissionQueue.push(req);
    renderPermissionBar();
  }
});
void listen<string>("vayuna://extension-error", (event) => {
  if (IS_INTERNAL) {
    if (internalRoute === "extensions") void renderExtensionsPanel();
    return;
  }
  void refreshToolbarExtensions();
  if (effectivePanelKind() === "extensions") void renderExtensionsPanel();
  else showNotice(`Extension: ${event.payload}`);
});
void listen<Snapshot>("vayuna://state", (event) => render(event.payload));
// Clicking the page (content webview focus) closes menus/suggestions.
void listen("vayuna://content-focus", () => {
  if (IS_INTERNAL) return;
  if (!contextMenu.hidden) closeMenu();
  if (dropdownKind) closeDropdown();
  if (suggestions.length > 0) hideSuggestions();
  // Clicking the page closes the extension popup (Chrome behaviour).
  if (extPopup) closeExtPopup();
});
void listen<string>("vayuna://ext-popup-closed", (event) => {
  if (IS_INTERNAL) return;
  // Ignore stale close events for a previous popup (label mismatch).
  if (extPopup && extPopup.label === event.payload) closeExtPopup(false);
});
void listen<string>("vayuna://ext-popup-fallback", (event) => {
  if (IS_INTERNAL) return;
  showNotice(event.payload);
});
void listen<string>("vayuna://notice", (event) => {
  if (IS_INTERNAL) return;
  showNotice(event.payload);
});

// Clicking anywhere else in the chrome closes the context menu.
document.addEventListener("mousedown", (e) => {
  if (!contextMenu.hidden && !contextMenu.contains(e.target as Node)) {
    closeMenu();
  }
  if (
    extPopup &&
    !(e.target as HTMLElement).closest(".pinned-ext-btn,#ext-popup-frame,#context-menu")
  ) {
    closeExtPopup();
  }
  if (
    dropdownKind &&
    performance.now() - dropdownOpenedAt > 100 &&
    !dropdownEl.contains(e.target as Node) &&
    // The toggle buttons close via their click handler; closing here on
    // mousedown made the same click reopen the dropdown (re-click
    // never closed the hamburger/bookmarks/extensions/downloads menu).
    !(e.target as HTMLElement).closest(
      "#menu-btn,#bookmarks-btn,#extensions-btn,#downloads-btn,#site-info-btn,.bookmark-overflow,.bookmark-item",
    )
  ) {
    closeDropdown();
  }
});
document.addEventListener("contextmenu", (e) => {
  // The tab/group handler opens the menu earlier in this same event's
  // bubble path; don't let this handler instantly close it again.
  if (performance.now() - menuOpenedAt < 100) return;
  if (!contextMenu.hidden && !contextMenu.contains(e.target as Node)) {
    closeMenu();
  }
});

void listen<string>("vayuna://shortcut", (event) => {
  // Internal tabs: only the active one may act on a broadcast
  // shortcut, otherwise every open internal tab would e.g. open a
  // new tab. (Keydown while this page is focused is handled locally
  // by the window keydown listener regardless.)
  if (IS_INTERNAL && !internalRouteIsActiveTab()) return;
  void handleShortcut(event.payload);
});

// Native chrome strip (Phase 1) actions that live in the webview:
// menus/dropdowns, tab context menu, omnibox focus, bookmark clicks.
void listen<string>("vayuna://native-chrome", (event) => {
  // Strip actions (dropdowns, tab menu, omnibox, bookmark navigate):
  // in native mode Rust executes these itself / in the strip. An
  // internal tab must not replay them.
  if (IS_INTERNAL) return;
  const action = event.payload;
  if (action === "focus-omnibox") {
    void focusOmnibox();
  } else if (action.startsWith("dropdown:")) {
    const kind = action.slice("dropdown:".length);
    if (kind === "main" || kind === "bookmarks" || kind === "extensions" || kind === "downloads" || kind === "siteinfo") {
      toggleDropdown(kind);
    }
  } else if (action.startsWith("tab-menu:")) {
    const [, id, x] = action.split(":");
    const tab = snap?.tabs.find((t) => t.id === Number(id));
    if (tab) tabMenu(tab, Number(x) || 8);
  } else if (action.startsWith("navigate:")) {
    void invoke("navigate", { input: action.slice("navigate:".length) });
  } else if (action === "home") {
    const home = snap?.settings.homepageUrl?.trim();
    void invoke("navigate", { input: home || "vayuna://newtab" });
  }
});

let resizeRaf = 0;
window.addEventListener("resize", () => {
  cancelAnimationFrame(resizeRaf);
  resizeRaf = requestAnimationFrame(() => {
    if (IS_INTERNAL) {
      updateOverlay(true);
      return;
    }
    if (!snap) return;
    bookmarksSignature = -1;
    renderBookmarks();
    if (extPopup) {
      extPopupFrame.style.height = `${Math.min(488, Math.max(128, maxOverlayHeight() - 4))}px`;
      updateOverlay(true);
    } else if (dropdownKind || !contextMenu.hidden || suggestions.length > 0) {
      updateOverlay(true);
    }
  });
});

void invoke<Snapshot>("get_state").then(async (initial) => {
  render(initial);
  if (IS_INTERNAL) {
    if (
      internalRoute === "newtab" &&
      !initial.settings.consentDone &&
      !initial.appMode
    ) {
      consentBanner.hidden = false;
      updateOverlay(true);
    } else if (internalRoute === "newtab") {
      ntpEl.querySelector<HTMLInputElement>("#ntp-input")?.focus();
    }
    return;
  }
  if (IS_SIDEPANEL) return;
  void refreshToolbarExtensions();
  if (!initial.settings.consentDone && !initial.appMode) {
    // Slim banner, not a full overlay panel: auto-opening the 440px
    // consent panel at launch rendered as a stuck empty block over the
    // page on Windows (Esc cleared it). Banner is 64px and dismissible.
    consentBanner.hidden = false;
    updateOverlay(true);
  } else if (activeTab()?.url === "about:blank" && !initial.appMode) {
    await focusOmnibox();
  }
});

// --- Phase 2B/3 panels: vault, workspaces, tab search, side panel ---

// --- address autofill + shortcuts (Chunk C) ---

async function createShortcutAction(appMode: boolean) {
  try {
    const path = await invoke<string>("create_shortcut", { appMode });
    showNotice(
      appMode
        ? `App shortcut created: ${path} (opens chromeless in Vayuna)`
        : `Desktop shortcut created: ${path}`,
    );
  } catch (e) {
    showNotice(String(e));
  }
}

async function fillAddressAction() {
  const addresses = await invoke<Address[]>("list_addresses").catch(() => []);
  if (addresses.length === 1) {
    try {
      showNotice(await invoke<string>("fill_address", { id: addresses[0].id }));
    } catch (e) {
      showNotice(String(e));
    }
    return;
  }
  openPanel("addresses");
}

async function renderAddressesPanel() {
  panelTitle.textContent = "Fill address";
  panelActions.innerHTML = "";
  const addresses = await invoke<Address[]>("list_addresses").catch(() => []);
  if (panelKind !== "addresses") return;
  panelBody.innerHTML = `
    <p class="hint">Filling only happens when you click Fill — Vayuna never
    reads or fills forms in the background. Saved addresses live in this
    profile's database (not the encrypted vault). Payment cards are never
    stored.</p>
    <div id="addr-picker"></div>
    <div class="ext-install">
      <button id="addr-manage" class="row-btn">Manage addresses in Settings</button>
    </div>
    <div id="addr-msg" class="hint"></div>`;
  const list = $("#addr-picker");
  if (addresses.length === 0) {
    list.innerHTML = `<div class="panel-empty">No saved addresses yet.</div>`;
  }
  for (const addr of addresses) {
    const row = document.createElement("div");
    row.className = "list-row";
    row.innerHTML = `<div class="row-main">
        <div class="row-title">${escapeHtml(addr.name || addr.email || "Address")}</div>
        <div class="row-sub">${escapeHtml([addr.street, addr.city, addr.state, addr.zip, addr.country].filter(Boolean).join(", "))}</div>
      </div>`;
    const fill = document.createElement("button");
    fill.className = "primary-btn";
    fill.textContent = "Fill";
    fill.addEventListener("click", async () => {
      try {
        const msg = await invoke<string>("fill_address", { id: addr.id });
        closeOverlay();
        showNotice(msg);
        void invoke("focus_content");
      } catch (e) {
        $("#addr-msg").textContent = String(e);
      }
    });
    row.appendChild(fill);
    list.appendChild(row);
  }
  $("#addr-manage").addEventListener("click", () => {
    openInternalTab("settings");
    window.setTimeout(() => {
      document.getElementById("addresses-box")?.scrollIntoView({ behavior: "smooth", block: "center" });
    }, 350);
  });
  updateOverlay(true);
}

/// Settings > Privacy: saved-address manager (add/edit/delete).
async function renderAddressesSettings() {
  const host = document.querySelector<HTMLElement>("#addresses-box");
  if (!host) return;
  const addresses = await invoke<Address[]>("list_addresses").catch(() => []);
  if (!document.querySelector("#addresses-box")) return;
  host.innerHTML = `
    <h3 class="settings-h">Saved addresses</h3>
    <div class="hint">Used by Menu → Fill address (explicit click only, never
    background). Stored in this profile's database — <strong>not</strong> in the
    encrypted password vault, so anyone with access to this Windows account
    could read them. <strong>Payment cards are not stored at all.</strong></div>
    <div id="addr-list"></div>
    <form class="address-form" id="addr-form">
      <input id="addr-name" type="text" placeholder="Full name" autocomplete="off" />
      <input id="addr-email" type="text" placeholder="Email" autocomplete="off" />
      <input id="addr-street" class="addr-wide" type="text" placeholder="Street address" autocomplete="off" />
      <input id="addr-city" type="text" placeholder="City" autocomplete="off" />
      <input id="addr-state" type="text" placeholder="State / province" autocomplete="off" />
      <input id="addr-zip" type="text" placeholder="ZIP / postal code" autocomplete="off" />
      <input id="addr-country" type="text" placeholder="Country" autocomplete="off" />
      <input id="addr-phone" type="text" placeholder="Phone" autocomplete="off" />
    </form>
    <div class="ext-install">
      <button id="addr-save" class="primary-btn" type="button">Add address</button>
      <button id="addr-clear" class="row-btn" type="button" hidden>Cancel edit</button>
    </div>
    <div id="addr-settings-msg" class="hint"></div>`;
  let editingId = 0;
  const field = (id: string) => $<HTMLInputElement>(`#addr-${id}`);
  const list = host.querySelector<HTMLElement>("#addr-list")!;
  if (addresses.length === 0) {
    list.innerHTML = `<div class="hint">No saved addresses.</div>`;
  }
  for (const addr of addresses) {
    const row = document.createElement("div");
    row.className = "list-row";
    row.innerHTML = `<div class="row-main">
        <div class="row-title">${escapeHtml(addr.name || addr.email || "Address")}</div>
        <div class="row-sub">${escapeHtml([addr.street, addr.city, addr.state, addr.zip, addr.country, addr.phone, addr.email].filter(Boolean).join(" · "))}</div>
      </div>`;
    const edit = document.createElement("button");
    edit.className = "row-btn";
    edit.textContent = "Edit";
    edit.addEventListener("click", () => {
      editingId = addr.id;
      field("name").value = addr.name;
      field("street").value = addr.street;
      field("city").value = addr.city;
      field("state").value = addr.state;
      field("zip").value = addr.zip;
      field("country").value = addr.country;
      field("phone").value = addr.phone;
      field("email").value = addr.email;
      host.querySelector<HTMLElement>("#addr-save")!.textContent = "Save address";
      host.querySelector<HTMLElement>("#addr-clear")!.hidden = false;
      field("name").focus();
    });
    const del = document.createElement("button");
    del.className = "row-btn";
    del.textContent = "Delete";
    del.addEventListener("click", async () => {
      await invoke("delete_address", { id: addr.id }).catch(() => {});
      void renderAddressesSettings();
    });
    row.append(edit, del);
    list.appendChild(row);
  }
  host.querySelector<HTMLElement>("#addr-clear")!.addEventListener("click", () => {
    void renderAddressesSettings();
  });
  host.querySelector<HTMLElement>("#addr-save")!.addEventListener("click", async () => {
    const address: Address = {
      id: editingId,
      name: field("name").value,
      street: field("street").value,
      city: field("city").value,
      state: field("state").value,
      zip: field("zip").value,
      country: field("country").value,
      phone: field("phone").value,
      email: field("email").value,
    };
    try {
      await invoke("upsert_address", { address });
      void renderAddressesSettings();
    } catch (e) {
      host.querySelector<HTMLElement>("#addr-settings-msg")!.textContent = String(e);
    }
  });
}

async function renderVaultPanel() {
  panelTitle.textContent = "Password vault";
  panelActions.innerHTML = "";
  let status: VaultStatus;
  try {
    status = await invoke<VaultStatus>("vault_status");
  } catch (e) {
    panelBody.innerHTML = `<div class="hint">${escapeHtml(String(e))}</div>`;
    return;
  }
  if (!status.exists) {
    panelBody.innerHTML = `
      <div class="consent">
        <p>Local-only encrypted vault. Your master password derives the key
        (Argon2id) that seals the vault file (XChaCha20-Poly1305). It is
        never stored. If you forget it, the vault cannot be recovered —
        export an encrypted backup after creating entries.</p>
        <div class="ext-install">
          <input id="vault-master" type="password" placeholder="Master password (8+ chars, longer = stronger)" />
          <button id="vault-create" class="primary-btn">Create vault</button>
        </div>
        <div id="vault-msg" class="hint"></div>
      </div>`;
    $("#vault-create").addEventListener("click", async () => {
      const pw = $<HTMLInputElement>("#vault-master").value;
      try {
        await invoke("vault_create", { masterPassword: pw });
        void renderVaultPanel();
      } catch (e) {
        $("#vault-msg").textContent = String(e);
      }
    });
    return;
  }
  if (!status.unlocked) {
    panelBody.innerHTML = `
      <div class="consent">
        <p>Vault is locked. Auto-locks after ${status.autolockMins === 0 ? "never" : `${status.autolockMins} minutes`} (Settings).</p>
        <div class="ext-install">
          <input id="vault-master" type="password" placeholder="Master password" />
          <button id="vault-unlock" class="primary-btn">Unlock</button>
        </div>
        <div id="vault-msg" class="hint"></div>
      </div>`;
    const unlock = async () => {
      const pw = $<HTMLInputElement>("#vault-master").value;
      try {
        await invoke("vault_unlock", { masterPassword: pw });
        void renderVaultPanel();
      } catch (e) {
        $("#vault-msg").textContent = String(e);
      }
    };
    $("#vault-unlock").addEventListener("click", () => void unlock());
    $<HTMLInputElement>("#vault-master").addEventListener("keydown", (e) => {
      if (e.key === "Enter") void unlock();
    });
    $<HTMLInputElement>("#vault-master").focus();
    return;
  }

  const entries = await invoke<VaultEntry[]>("vault_list").catch(() => []);
  const host = activeTab() ? hostOf(activeTab()!.url) : null;
  panelBody.innerHTML = `
    <div class="ext-install">
      <input id="vault-search" type="text" placeholder="Search entries…" />
      <button id="vault-autofill" class="row-btn" title="Fill this page's login form with the matching entry (explicit action only)">Autofill this page${host ? ` (${escapeHtml(host)})` : ""}</button>
      <button id="vault-save-current" class="row-btn" title="Read this page's filled login form and save it (explicit action only)">Save login for this site</button>
      <button id="vault-lock" class="row-btn">Lock</button>
    </div>
    <div id="vault-msg" class="hint"></div>
    <div id="vault-entries"></div>
    <h3 class="settings-h">Add / edit entry</h3>
    <div class="settings-grid">
      <label>Site</label><input id="ve-site" type="text" placeholder="https://example.com" />
      <label>Username</label><input id="ve-user" type="text" autocomplete="off" />
      <label>Password</label>
      <span class="ext-install"><input id="ve-pass" type="text" autocomplete="off" />
      <button id="ve-gen" class="row-btn">Generate</button></span>
      <label>Notes</label><input id="ve-notes" type="text" />
    </div>
    <div class="ext-install">
      <button id="ve-save" class="primary-btn">Save entry</button>
      <button id="ve-clear" class="row-btn">Clear form</button>
    </div>
    <h3 class="settings-h">Import / backup / master password</h3>
    <div class="ext-install">
      <input id="vault-csv-path" type="text" placeholder="Chrome passwords CSV path" />
      <button id="vault-import" class="row-btn">Import CSV</button>
    </div>
    <div class="ext-install">
      <input id="vault-backup-path" type="text" placeholder="Encrypted backup path, e.g. D:\\vault-backup.vayuna" />
      <button id="vault-backup" class="row-btn">Export backup</button>
    </div>
    <div class="ext-install">
      <input id="vault-cur-pass" type="password" placeholder="Current master password" />
      <input id="vault-new-pass" type="password" placeholder="New master password" />
      <button id="vault-change" class="row-btn">Change</button>
    </div>`;
  const msg = $("#vault-msg");
  const editingId = { value: "" };
  const renderEntries = (filter: string) => {
    const list = $("#vault-entries");
    list.innerHTML = "";
    const shown = entries.filter(
      (e) =>
        !filter ||
        `${e.site} ${e.username} ${e.notes}`
          .toLowerCase()
          .includes(filter.toLowerCase()),
    );
    if (shown.length === 0) {
      list.innerHTML = `<div class="hint">${entries.length === 0 ? "No entries yet. Add one below, import a Chrome CSV, or save the current site's login." : "No entries match."}</div>`;
      return;
    }
    for (const entry of shown) {
      const row = document.createElement("div");
      row.className = "list-row";
      row.innerHTML = `<div class="row-main">
          <div class="row-title">${escapeHtml(entry.site)}</div>
          <div class="row-sub">${escapeHtml(entry.username)}${entry.notes ? ` — ${escapeHtml(entry.notes)}` : ""}</div>
        </div>`;
      const fill = document.createElement("button");
      fill.className = "row-btn";
      fill.textContent = "Autofill";
      fill.addEventListener("click", async () => {
        try {
          msg.textContent = await invoke<string>("vault_autofill", {
            entryId: entry.id,
            force: false,
          });
          closeOverlay();
          void invoke("focus_content");
        } catch (e) {
          msg.textContent = String(e);
          if (String(e).includes("host mismatch")) {
            const force = document.createElement("button");
            force.className = "row-btn";
            force.textContent = "Force fill anyway";
            force.addEventListener("click", async () => {
              try {
                msg.textContent = await invoke<string>("vault_autofill", {
                  entryId: entry.id,
                  force: true,
                });
                closeOverlay();
                void invoke("focus_content");
              } catch (e2) {
                msg.textContent = String(e2);
              }
            });
            msg.appendChild(document.createElement("br"));
            msg.appendChild(force);
          }
        }
      });
      const copy = document.createElement("button");
      copy.className = "row-btn";
      copy.textContent = "Copy pw";
      copy.addEventListener("click", () => {
        void navigator.clipboard.writeText(entry.password).then(
          () => (msg.textContent = "Password copied (clear your clipboard after use)."),
          () => (msg.textContent = "Clipboard copy failed."),
        );
      });
      const edit = document.createElement("button");
      edit.className = "row-btn";
      edit.textContent = "Edit";
      edit.addEventListener("click", () => {
        editingId.value = entry.id;
        $<HTMLInputElement>("#ve-site").value = entry.site;
        $<HTMLInputElement>("#ve-user").value = entry.username;
        $<HTMLInputElement>("#ve-pass").value = entry.password;
        $<HTMLInputElement>("#ve-notes").value = entry.notes;
      });
      const del = document.createElement("button");
      del.className = "row-btn";
      del.textContent = "Delete";
      del.addEventListener("click", async () => {
        await invoke("vault_delete", { id: entry.id });
        void renderVaultPanel();
      });
      row.append(fill, copy, edit, del);
      list.appendChild(row);
    }
  };
  renderEntries("");
  $<HTMLInputElement>("#vault-search").addEventListener("input", (e) =>
    renderEntries((e.target as HTMLInputElement).value),
  );
  $("#vault-lock").addEventListener("click", async () => {
    await invoke("vault_lock");
    void renderVaultPanel();
  });
  $("#vault-autofill").addEventListener("click", async () => {
    try {
      msg.textContent = await invoke<string>("vault_autofill", {
        entryId: null,
        force: false,
      });
      closeOverlay();
      void invoke("focus_content");
    } catch (e) {
      msg.textContent = String(e);
    }
  });
  $("#vault-save-current").addEventListener("click", async () => {
    try {
      msg.textContent = await invoke<string>("vault_save_current");
      void renderVaultPanel();
    } catch (e) {
      msg.textContent = String(e);
    }
  });
  $("#ve-gen").addEventListener("click", async () => {
    $<HTMLInputElement>("#ve-pass").value = await invoke<string>(
      "vault_generate",
      { length: 20, symbols: true },
    );
  });
  $("#ve-clear").addEventListener("click", () => {
    editingId.value = "";
    for (const id of ["#ve-site", "#ve-user", "#ve-pass", "#ve-notes"])
      $<HTMLInputElement>(id).value = "";
  });
  $("#ve-save").addEventListener("click", async () => {
    const entry: VaultEntry = {
      id: editingId.value,
      site: $<HTMLInputElement>("#ve-site").value.trim(),
      username: $<HTMLInputElement>("#ve-user").value,
      password: $<HTMLInputElement>("#ve-pass").value,
      notes: $<HTMLInputElement>("#ve-notes").value,
      updatedAt: 0,
    };
    if (!entry.site || !entry.password) {
      msg.textContent = "Site and password are required.";
      return;
    }
    await invoke("vault_upsert", { entry });
    void renderVaultPanel();
  });
  $("#vault-import").addEventListener("click", async () => {
    const path = $<HTMLInputElement>("#vault-csv-path").value.trim();
    if (!path) return;
    try {
      const n = await invoke<number>("vault_import_csv", { path });
      msg.textContent = `Imported ${n} entries (duplicates skipped). Delete the plaintext CSV now.`;
      void renderVaultPanel();
    } catch (e) {
      msg.textContent = String(e);
    }
  });
  $("#vault-backup").addEventListener("click", async () => {
    const path = $<HTMLInputElement>("#vault-backup-path").value.trim();
    if (!path) return;
    try {
      msg.textContent = `Encrypted backup written to ${await invoke<string>("vault_export_backup", { path })}`;
    } catch (e) {
      msg.textContent = String(e);
    }
  });
  $("#vault-change").addEventListener("click", async () => {
    try {
      await invoke("vault_change_password", {
        currentPassword: $<HTMLInputElement>("#vault-cur-pass").value,
        newPassword: $<HTMLInputElement>("#vault-new-pass").value,
      });
      msg.textContent = "Master password changed.";
    } catch (e) {
      msg.textContent = String(e);
    }
  });
}

function renderWorkspacesPanel() {
  if (!snap) return;
  panelTitle.textContent = "Workspaces";
  panelActions.innerHTML = "";
  panelBody.innerHTML = `
    <div class="hint">A workspace is a named tab-set snapshot. Switching replaces the
    whole tab set (current workspace is saved first). Tab groups, by contrast,
    organise tabs inside the current window.</div>
    <div class="ext-install">
      <input id="ws-name" type="text" placeholder="Workspace name (e.g. Research)" />
      <button id="ws-save" class="primary-btn">Save current tabs</button>
    </div>
    <div id="ws-msg" class="hint">${snap.activeWorkspace ? `Active: ${escapeHtml(snap.activeWorkspace)}` : "No active workspace (unsaved tab set)."}</div>
    <div id="ws-list"></div>`;
  const list = $("#ws-list");
  if (snap.workspaces.length === 0) {
    list.innerHTML = `<div class="hint">No workspaces yet.</div>`;
  }
  for (const ws of snap.workspaces) {
    const row = document.createElement("div");
    row.className = "list-row";
    row.innerHTML = `<div class="row-main">
        <div class="row-title">${escapeHtml(ws.name)}${ws.name === snap.activeWorkspace ? " (active)" : ""}</div>
        <div class="row-sub">${ws.tabCount} tabs</div>
      </div>`;
    const open = document.createElement("button");
    open.className = "row-btn";
    open.textContent = "Switch";
    open.addEventListener("click", async () => {
      try {
        await invoke("switch_workspace", { name: ws.name });
        closeOverlay();
        void invoke("focus_content");
      } catch (e) {
        $("#ws-msg").textContent = String(e);
      }
    });
    const del = document.createElement("button");
    del.className = "row-btn";
    del.textContent = "Delete";
    del.addEventListener("click", async () => {
      await invoke("delete_workspace", { name: ws.name });
      render(await invoke<Snapshot>("get_state"));
      if (panelKind === "workspaces") renderWorkspacesPanel();
    });
    row.append(open, del);
    list.appendChild(row);
  }
  $("#ws-save").addEventListener("click", async () => {
    const name = $<HTMLInputElement>("#ws-name").value.trim();
    if (!name) return;
    try {
      await invoke("save_workspace", { name });
      render(await invoke<Snapshot>("get_state"));
      if (panelKind === "workspaces") renderWorkspacesPanel();
    } catch (e) {
      $("#ws-msg").textContent = String(e);
    }
  });
}

function renderTabSearchPanel() {
  panelTitle.textContent = "Search tabs & history";
  panelActions.innerHTML = "";
  panelBody.innerHTML = `
    <div class="ext-install">
      <input id="ts-input" type="text" placeholder="Type to fuzzy-search open tabs and history…" />
    </div>
    <div id="ts-results"></div>`;
  const input = $<HTMLInputElement>("#ts-input");
  const resultsEl = $("#ts-results");
  let results: TabSearchResult[] = [];
  let index = 0;
  const draw = () => {
    resultsEl.innerHTML = "";
    results.forEach((r, i) => {
      const row = document.createElement("div");
      row.className = "list-row" + (i === index ? " selected" : "");
      row.innerHTML = `<div class="row-main">
          <div class="row-title">${r.kind === "tab" ? "▣" : "↺"} ${escapeHtml(r.title || r.url)}</div>
          <div class="row-sub">${escapeHtml(r.url)}</div>
        </div>`;
      row.addEventListener("click", () => void choose(r));
      resultsEl.appendChild(row);
    });
    if (results.length === 0)
      resultsEl.innerHTML = `<div class="hint">No matches.</div>`;
  };
  const choose = async (r: TabSearchResult) => {
    if (r.kind === "tab" && r.tabId !== null)
      await invoke("activate_tab", { id: r.tabId });
    else await invoke("new_tab", { url: r.url });
    closeOverlay();
    void invoke("focus_content");
  };
  const query = async () => {
    results = await invoke<TabSearchResult[]>("tab_search", {
      query: input.value,
    });
    index = 0;
    draw();
  };
  input.addEventListener("input", () => void query());
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      index = Math.min(index + 1, results.length - 1);
      draw();
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      index = Math.max(index - 1, 0);
      draw();
    } else if (e.key === "Enter" && results[index]) {
      e.preventDefault();
      void choose(results[index]);
    }
  });
  void query();
  if (IS_INTERNAL) input.focus();
  else void invoke("focus_chrome").then(() => input.focus());
}

// Side panel webview (?sidepanel=1): bookmarks / history / downloads /
// reader in the reserved right column. Same snapshot stream as chrome.
let sideTab: "bookmarks" | "history" | "downloads" | "reader" = "bookmarks";
let sideReaderDoc: ReaderDoc | null = null;

function renderSidePanel() {
  if (!snap) return;
  const root = $("#sidepanel-root");
  root.hidden = false;
  const tabsHtml = (["bookmarks", "history", "downloads", "reader"] as const)
    .map(
      (t) =>
        `<button class="side-tab${t === sideTab ? " on" : ""}" data-side="${t}">${t}</button>`,
    )
    .join("");
  let body = "";
  if (sideTab === "bookmarks") {
    body =
      snap.bookmarks
        .map(
          (b) =>
            `<div class="list-row side-row" data-url="${escapeHtml(b.url)}"><div class="row-main"><div class="row-title">${escapeHtml(b.title || b.url)}</div><div class="row-sub">${escapeHtml(b.url)}</div></div></div>`,
        )
        .join("") || `<div class="hint">No bookmarks yet (Ctrl+D).</div>`;
  } else if (sideTab === "downloads") {
    body =
      snap.downloads
        .map(
          (d) =>
            `<div class="list-row"><div class="row-main"><div class="row-title">${escapeHtml(d.filename)}</div><div class="row-sub">${escapeHtml(d.state)}</div></div></div>`,
        )
        .join("") || `<div class="hint">No downloads yet.</div>`;
  } else if (sideTab === "reader") {
    body = `<button id="side-reader-load" class="row-btn">Extract article from active tab</button>
      <div id="side-reader-body">${
        sideReaderDoc
          ? sideReaderDoc.blocks
              .map((b) =>
                b.t === "h"
                  ? `<h3>${escapeHtml(b.text)}</h3>`
                  : `<p>${escapeHtml(b.text)}</p>`,
              )
              .join("")
          : `<div class="hint">Reader extracts on demand only — nothing is injected by default.</div>`
      }</div>`;
  } else {
    body = `<div id="side-history"><div class="hint">Loading…</div></div>`;
  }
  root.innerHTML = `<div class="side-tabs">${tabsHtml}</div><div class="side-body">${body}</div>`;
  root.querySelectorAll<HTMLButtonElement>(".side-tab").forEach((btn) => {
    btn.addEventListener("click", () => {
      sideTab = btn.dataset.side as typeof sideTab;
      renderSidePanel();
    });
  });
  root.querySelectorAll<HTMLElement>(".side-row").forEach((row) => {
    row.addEventListener("click", () =>
      void invoke("navigate", { input: row.dataset.url }),
    );
  });
  if (sideTab === "history") {
    void invoke<HistoryEntry[]>("history_list", { limit: 100 }).then(
      (entries) => {
        const el = document.querySelector<HTMLElement>("#side-history");
        if (!el || sideTab !== "history") return;
        el.innerHTML =
          entries
            .map(
              (h) =>
                `<div class="list-row side-row" data-url="${escapeHtml(h.url)}"><div class="row-main"><div class="row-title">${escapeHtml(h.title || h.url)}</div><div class="row-sub">${escapeHtml(h.url)}</div></div></div>`,
            )
            .join("") || `<div class="hint">No history yet.</div>`;
        el.querySelectorAll<HTMLElement>(".side-row").forEach((row) => {
          row.addEventListener("click", () =>
            void invoke("navigate", { input: row.dataset.url }),
          );
        });
      },
    );
  }
  const readerBtn = document.querySelector<HTMLButtonElement>("#side-reader-load");
  if (readerBtn) {
    readerBtn.addEventListener("click", async () => {
      try {
        sideReaderDoc = await invoke<ReaderDoc>("reader_extract");
      } catch (e) {
        sideReaderDoc = {
          title: "",
          url: "",
          blocks: [{ t: "p", text: String(e) }],
        };
      }
      renderSidePanel();
    });
  }
}


// Full-page panels track window height.
window.addEventListener("resize", () => {
  // (Bookmarks bar reflow happens in the earlier resize handler via
  // renderBookmarks; calling layoutBookmarksBar again here would run
  // on the already-pruned overflow DOM.)
  // Re-clamp open menu/dropdown to the new window height and force the
  // shaped region to be recomputed (stale region after resize/scale
  // change is a ghost/sliver source).
  if (dropdownKind) {
    dropdownEl.style.maxHeight = `${Math.max(80, maxOverlayHeight() - 8)}px`;
    dropdownHeight = clampOverlay(dropdownEl.offsetHeight + 4);
  }
  if (!contextMenu.hidden) {
    contextMenu.style.maxHeight = `${Math.max(80, maxOverlayHeight() - 8)}px`;
    menuHeight = clampOverlay(contextMenu.offsetHeight + 4);
    menuX = Math.max(4, Math.min(menuX, window.innerWidth - 288));
    contextMenu.style.left = `${menuX}px`;
  }
  updateOverlay(true);
});

// Dev hot-reload: force a full reload instead of HMR module swap, which
// would double-register every toolbar listener (click = open+close).
const hot = (import.meta as unknown as { hot?: { accept: (cb: () => void) => void } }).hot;
if (hot) {
  hot.accept(() => window.location.reload());
}


// Internal tab boot: open the hash route immediately (shell + any
// self-fetching page), the first snapshot render completes pages
// that need settings/bookmarks. Hash changes re-route in place if
// Rust reuses this webview for another internal page.
if (IS_INTERNAL && internalRoute) {
  openInternalRoute(internalRoute);
  window.addEventListener("hashchange", () => {
    const next = parseInternalRoute();
    if (next !== internalRoute) openInternalRoute(next);
  });
  // Task manager sampling only while visible: a background internal
  // tab must not keep invoking task_manager_data every second.
  document.addEventListener("visibilitychange", () => {
    if (internalRoute !== "taskmanager") return;
    if (document.hidden) stopTaskManagerRefresh();
    else openInternalRoute("taskmanager");
  });
}

// Auto-backup: startup + periodic (Rust no-ops unless sync is enabled
// with a saved passphrase). Newest bundle wins; previous kept as backup.
window.setTimeout(() => void invoke("auto_sync").catch(() => undefined), 8000);
window.setInterval(() => void invoke("auto_sync").catch(() => undefined), 5 * 60 * 1000);
