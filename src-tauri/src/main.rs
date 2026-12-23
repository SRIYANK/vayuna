// Prevents an additional console window on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Vayuna — Phase 2 batch B + Phase 3 (on Phase 2A / Phase 1 MVP).
//!
//! One opaque window. A chrome strip webview (label "chrome") sits at the
//! top; one child webview per loaded tab fills the area below it. Chrome
//! and content never overlap in normal browsing: layout math lives in
//! `layout()` and the only exception is the temporary chrome overlay
//! (suggestions / panels / find bar), which expands the chrome webview
//! downward over the page and is raised above it, then shrinks back.
//!
//! Tab states (memory saver):
//!   Live      — active tab, visible, NORMAL memory target. Invariant:
//!               the active tab is always Live; nothing may strand it at
//!               LOW or suspended (see `activate_tab_internal`).
//!   Hidden    — loaded but not active, hidden, LOW memory target.
//!   Suspended — TrySuspend froze it after idle; Resume on activate.
//!   Cold      — webview closed (discarded); only url/title/scroll remain,
//!               restored on click. Cold tabs cost ~0 RAM.
//!
//! Browser args are byte-identical on every webview (WebView2 requires
//! this for webviews sharing a user-data folder). Overrides:
//!   VAYUNA_BROWSER_ARGS="..."  VAYUNA_SAFE_MODE=1  VAYUNA_START_URL=...

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::webview::{DownloadEvent, PageLoadEvent, PermissionKind, PermissionResponse, WebviewBuilder};
use tauri::window::WindowBuilder;
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, State, WebviewUrl, WindowEvent,
};

const CHROME_LABEL: &str = "chrome";
const SIDEPANEL_LABEL: &str = "sidepanel";
/// Extension toolbar popup child webview (one at a time).
const EXT_POPUP_LABEL: &str = "ext-popup";
const EXT_POPUP_W: f64 = 380.0;
const EXT_POPUP_H: f64 = 480.0;
/// App mode (--app=<url>) chrome: one 40px title/drag/controls strip.
const APP_CHROME_HEIGHT: f64 = 40.0;
const VERTICAL_CHROME_WIDTH: f64 = 240.0;
const SIDEPANEL_WIDTH: f64 = 320.0;
/// Tab strip (40, incl. frameless window controls) + toolbar (52).
/// Bookmarks bar adds 24 when enabled.
const CHROME_BASE: f64 = 92.0;
const BOOKMARKS_BAR_HEIGHT: f64 = 24.0;
const DEFAULT_START_URL: &str = "https://example.com/";
const NEW_TAB_URL: &str = "about:blank";

/// Chrome-style internal pages, rendered by the chrome webview in the
/// overlay when the tab is active. Internal tabs never get a content
/// webview (zero RAM), like about:blank/NTP tabs.
const INTERNAL_PAGES: &[(&str, &str)] = &[
    ("settings", "Settings"),
    ("downloads", "Downloads"),
    ("history", "History"),
    ("extensions", "Extensions"),
    ("bookmarks", "Bookmarks"),
    ("benchmark", "Benchmark"),
    ("reading", "Reading list"),
    ("sitesettings", "Site settings"),
];

fn internal_page(url: &str) -> Option<&'static str> {
    let rest = url.strip_prefix("vayuna://")?;
    let page = rest.trim_end_matches('/');
    INTERNAL_PAGES.iter().find(|(p, _)| *p == page).map(|(p, _)| *p)
}

fn is_internal_url(url: &str) -> bool {
    internal_page(url).is_some()
}

fn internal_title(url: &str) -> Option<&'static str> {
    let page = internal_page(url)?;
    INTERNAL_PAGES.iter().find(|(p, _)| *p == page).map(|(_, t)| *t)
}

/// Canonicalize vayuna:// input (also accepts vayuna:settings).
fn normalize_internal(input: &str) -> Option<String> {
    let rest = input
        .strip_prefix("vayuna://")
        .or_else(|| input.strip_prefix("vayuna:"))?;
    let page = rest.trim().trim_end_matches('/').to_ascii_lowercase();
    if page == "newtab" || page.is_empty() {
        return Some(NEW_TAB_URL.to_string());
    }
    INTERNAL_PAGES
        .iter()
        .find(|(p, _)| *p == page)
        .map(|(p, _)| format!("vayuna://{p}"))
}

/// YouTube serves ads first-party, so domain blocking cannot remove
/// them and uBlock Origin's MV2 scriptlets do not run under WebView2.
/// This small scriptlet (only when adblock is on) hides promoted slots
/// and skips/mutes/fast-forwards in-stream ads, uBO-style.
const YOUTUBE_AD_SKIP_JS: &str = r#"
(() => {
  if (window.__vayunaYtAdSkip) return;
  window.__vayunaYtAdSkip = true;
  const style = document.createElement('style');
  style.textContent = `
    ytd-ad-slot-renderer, ytd-promoted-video-renderer,
    ytd-promoted-sparkles-web-renderer, ytd-display-ad-renderer,
    ytd-companion-slot-renderer, #masthead-ad,
    ytd-in-feed-ad-layout-renderer, ytd-banner-promo-renderer {
      display: none !important;
    }`;
  (document.head || document.documentElement).appendChild(style);
  setInterval(() => {
    const player = document.querySelector('.html5-video-player');
    if (!player) return;
    const video = player.querySelector('video');
    if (player.classList.contains('ad-showing')) {
      if (video) {
        video.muted = true;
        video.playbackRate = 16;
        if (isFinite(video.duration) && video.duration > 0) {
          video.currentTime = video.duration;
        }
      }
      const skip = document.querySelector(
        '.ytp-skip-ad-button, .ytp-ad-skip-button, .ytp-ad-skip-button-modern');
      if (skip) skip.click();
    } else if (video && video.playbackRate === 16) {
      video.playbackRate = 1;
      video.muted = false;
    }
  }, 400);
})();
"#;

/// Generic cosmetic hiding (only when adblock is on and the site is not
/// excepted): hides well-known ad containers that domain blocking cannot
/// remove because the slot itself is first-party markup. Deliberately
/// conservative selectors only — no text-based or broad [class*=ad]
/// matching that could hide real content. CSS applies to later DOM
/// insertions too, so no MutationObserver cost.
const COSMETIC_AD_HIDE_JS: &str = r#"
(() => {
  if (window.__vayunaCosmetic) return;
  window.__vayunaCosmetic = true;
  const style = document.createElement('style');
  style.textContent = `
    ins.adsbygoogle, .adsbygoogle,
    [id^="google_ads_"], [id^="div-gpt-ad"], [id^="gpt-ad"],
    iframe[src*="doubleclick.net"], iframe[src*="googlesyndication.com"],
    iframe[src*="amazon-adsystem.com"], iframe[id^="google_ads_"],
    .ad-banner, .ad-container, .ad-slot, .adslot, .ad-wrapper,
    #ad-banner, #ad-container, #ad-slot, .advertisement,
    [class*="ad-slot"], [id*="ad-slot"],
    .taboola, [id^="taboola-"], .trc_related_container,
    .outbrain, [id^="outbrain"], .OUTBRAIN,
    .mgid, [id^="mgid"], .revcontent, [id^="rc-widget"],
    .zergnet, [id^="zergnet"], .content-ad, .sponsored-content,
    [data-ad-slot], [data-ad-client], [data-google-query-id] {
      display: none !important;
    }`;
  (document.head || document.documentElement).appendChild(style);
})();
"#;

// CalculateNativeWinOcclusion off: Chromium's occlusion calc uses HWND
// bounds and ignores our SetWindowRgn clipping, so the raised full-height
// chrome window made it mark the content webview occluded and stop
// painting (black page under the tall hamburger menu). All presets
// inherit BASE_ARGS; merge_browser_args keeps one --disable-features.
const BASE_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,CalculateNativeWinOcclusion";
const GPU_ARGS: &str = "--enable-gpu-rasterization --enable-zero-copy";
/// Fast preset (Settings > Performance, value "maxfps" for compatibility).
/// Stable + fast: follows display refresh rate like Thorium (vsync and
/// frame-rate limit stay ON — uncapping only inflates benchmarks, tears,
/// and burns GPU). Single --enable-features and single --disable-features
/// (in BASE_ARGS) so Chromium flag merging is unambiguous.
const MAX_FPS_ARGS: &str = "--use-angle=d3d11 --enable-features=CanvasOopRasterization --ignore-gpu-blocklist --enable-gpu-rasterization --enable-zero-copy --enable-native-gpu-memory-buffers --gpu-rasterization-msaa-sample-count=0";
/// Experimental GPU preset: D3D11On12 ANGLE + Skia Graphite (Dawn/D3D12)
/// plus raster/compositing switches that remove known fallback/copy paths.
/// This is an A/B preset, not a claim: driver-bug workarounds are off and
/// Graphite/D3D11On12 can artifact or regress on some drivers. FishGL and
/// edge://gpu on the target PC decide whether it survives.
const EXPERIMENTAL_GPU_ARGS: &str = "--use-angle=d3d11on12 --enable-features=CanvasOopRasterization,SkiaGraphite --ignore-gpu-blocklist --enable-gpu-rasterization --enable-zero-copy --enable-native-gpu-memory-buffers --disable-software-rasterizer --gpu-rasterization-msaa-sample-count=0 --num-raster-threads=4 --disable-gpu-driver-bug-workarounds";
/// Experimental Vulkan preset: ANGLE Vulkan for WebGL and Chromium's
/// Vulkan compositor/raster path. Kept separate from Experimental GPU so
/// a FishGL delta can be attributed to the backend change. NVIDIA's
/// Vulkan driver is mature, but WebView2 presentation interop may copy.
const EXPERIMENTAL_VULKAN_ARGS: &str = "--use-angle=vulkan --use-vulkan=native --enable-features=CanvasOopRasterization,Vulkan,DefaultANGLEVulkan,VulkanFromANGLE,UseVulkanForWebGL --ignore-gpu-blocklist --enable-gpu-rasterization --enable-zero-copy --enable-native-gpu-memory-buffers --disable-software-rasterizer --gpu-rasterization-msaa-sample-count=0 --num-raster-threads=4 --disable-gpu-driver-bug-workarounds";

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum TabState {
    Live,
    Hidden,
    Suspended,
    Cold,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Tab {
    id: u64,
    #[serde(skip)]
    label: Option<String>,
    url: String,
    title: String,
    pinned: bool,
    group_id: Option<u64>,
    state: TabState,
    loading: bool,
    audio: bool,
    #[serde(default)]
    muted: bool,
    scroll_y: f64,
    #[serde(skip)]
    last_active: Instant,
    #[serde(skip)]
    pending_scroll: bool,
}

fn default_true() -> bool { true }
fn default_translate_lang() -> String { "en".into() }
fn default_reader_font() -> u32 { 18 }
fn default_split_ratio() -> f64 { 0.5 }
fn default_vault_autolock() -> u64 { 15 }
fn default_accent() -> String { "neutral".into() }
fn default_bookmarks_bar_mode() -> String { "newtab".into() }
fn default_theme() -> String { "dark".into() }
fn default_doh_mode() -> String { "off".into() }
fn default_doh_provider() -> String { "cloudflare".into() }
fn default_zoom_setting() -> String { "medium".into() }
fn default_gpu_preset() -> String { "balanced".into() }
fn default_startup_mode() -> String { "session".into() }

/// Current UI schema version. Bump when a one-time design migration is
/// added to migrate_settings.
const CURRENT_UI_VERSION: u32 = 2;

/// One-time design migrations, keyed by ui_version so they never fight a
/// later user choice. v1: the default accent changed from Terminal Green
/// to Neutral (Helium-like); profiles still on the old default ("terminal",
/// which was never an explicit choice for most users) move to neutral
/// once. Anyone who re-picks Terminal Green afterwards keeps it, because
/// ui_version is already current. Returns true if anything changed.
/// v2: bookmarks bar became a 3-mode setting (always/newtab/never).
/// Existing profiles move to "newtab" (show only on the new tab page,
/// hide on websites) regardless of the old boolean, per user request;
/// anyone who then picks Always/Never keeps it (ui_version is current).
fn migrate_settings(settings: &mut Settings) -> bool {
    if settings.ui_version >= CURRENT_UI_VERSION {
        return false;
    }
    if settings.ui_version < 1 && settings.accent == "terminal" {
        settings.accent = "neutral".into();
    }
    settings.bookmarks_bar_mode = "newtab".into();
    settings.bookmarks_bar = true; // legacy mirror: mode != "never"
    settings.ui_version = CURRENT_UI_VERSION;
    true
}

/// Clamp enum-like settings to known values and sanitize the custom
/// DoH template. Runs on load, set_settings and sync-bundle import so
/// a hand-edited / imported settings JSON can never inject browser
/// switches through the privacy fields. Returns true if changed.
fn normalize_settings(settings: &mut Settings) -> bool {
    let before = serde_json::to_string(settings).unwrap_or_default();
    if !matches!(settings.bookmarks_bar_mode.as_str(), "always" | "newtab" | "never") {
        settings.bookmarks_bar_mode = default_bookmarks_bar_mode();
    }
    settings.bookmarks_bar = settings.bookmarks_bar_mode != "never";
    if !matches!(settings.theme.as_str(), "dark" | "light" | "system") {
        settings.theme = default_theme();
    }
    if !matches!(settings.doh_mode.as_str(), "off" | "automatic" | "secure") {
        settings.doh_mode = default_doh_mode();
    }
    if !matches!(
        settings.doh_provider.as_str(),
        "cloudflare" | "google" | "quad9" | "custom"
    ) {
        settings.doh_provider = default_doh_provider();
    }
    let tpl = settings.doh_custom_template.trim().to_string();
    let tpl_ok = tpl.len() <= 512
        && tpl.starts_with("https://")
        && tpl.chars().all(|c| {
            c.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%{}".contains(c)
        });
    settings.doh_custom_template = if tpl_ok { tpl } else { String::new() };
    if !matches!(
        settings.default_zoom.as_str(),
        "very-small" | "small" | "medium" | "large" | "very-large"
    ) {
        settings.default_zoom = default_zoom_setting();
    }
    serde_json::to_string(settings).unwrap_or_default() != before
}

/// Page-zoom default factor for the Appearance setting. WebView2's
/// ICoreWebView2Settings (webview2-com 0.39) exposes no default font
/// size, so this is honestly a zoom default, not a font-size fake:
/// per-site Ctrl +/- zoom still overrides it per host.
fn default_zoom_factor(settings: &Settings) -> f64 {
    match settings.default_zoom.as_str() {
        "very-small" => 0.8,
        "small" => 0.9,
        "large" => 1.1,
        "very-large" => 1.25,
        _ => 1.0,
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    search_engine: String, // "duckduckgo" | "google" | "bing" | "brave"
    suspend_mins: u64,     // 0 = never
    discard_mins: u64,     // 0 = never
    max_loaded_tabs: usize,
    /// Legacy boolean (pre-v2). Kept for backward-compatible
    /// deserialization and mirrored from bookmarks_bar_mode
    /// (mode != "never"); new code reads the mode only.
    #[serde(default)]
    bookmarks_bar: bool,
    adblock: bool,
    // Phase 2 batch A. serde defaults so Phase 1 settings JSON still loads.
    #[serde(default = "default_true")]
    https_first: bool,
    #[serde(default)]
    mru_tab_switch: bool,
    #[serde(default = "default_translate_lang")]
    translate_lang: String,
    #[serde(default = "default_reader_font")]
    reader_font_px: u32,
    /// Helium-style consent gate: no Vayuna service (filter-list updates,
    /// crash reports, online suggestions) may run before this is true, and
    /// each service additionally needs its own toggle. No such services
    /// exist yet; the gate is recorded now so they cannot ship ungated.
    #[serde(default)]
    consent_done: bool,
    #[serde(default)]
    consent_filter_updates: bool,
    #[serde(default)]
    consent_crash_reports: bool,
    // Phase 2B/3. serde defaults so older settings JSON still loads.
    #[serde(default)]
    vertical_tabs: bool,
    #[serde(default = "default_split_ratio")]
    split_ratio: f64,
    #[serde(default)]
    side_panel_open: bool,
    #[serde(default = "default_vault_autolock")]
    vault_autolock_mins: u64,
    /// Accent colour preset id (neutral/terminal/cyan/blue/violet/amber/rose).
    #[serde(default = "default_accent")]
    accent: String,
    /// UI schema version for one-time design migrations. Absent (0) in
    /// settings written before the neutral-accent redesign; see
    /// migrate_settings. New profiles start at the current version.
    #[serde(default)]
    ui_version: u32,
    /// Custom download folder; empty = Windows Downloads folder.
    #[serde(default)]
    download_dir: String,
    #[serde(default)]
    ask_download_location: bool,
    /// User's own Google OAuth client ID for Drive appdata sync.
    #[serde(default)]
    google_client_id: String,
    /// Sync provider: "" | "folder" | "webdav" | "google".
    #[serde(default)]
    sync_provider: String,
    #[serde(default)]
    sync_folder: String,
    #[serde(default)]
    webdav_url: String,
    #[serde(default)]
    webdav_user: String,
    /// WebDAV password. Stored in profile settings (warned in UI);
    /// use an app-password, never your main account password.
    #[serde(default)]
    webdav_pass: String,
    #[serde(default)]
    sync_auto: bool,
    /// Bundle passphrase for auto-sync (warned in UI; empty = manual).
    #[serde(default)]
    sync_passphrase: String,
    #[serde(default)]
    sync_last_at: i64,
    /// GPU preset: "balanced" | "maxfps" | "experimental" |
    /// "experimental-vulkan" | "safe". Applies next launch (args must be
    /// identical across webviews sharing a data folder).
    #[serde(default = "default_gpu_preset")]
    gpu_preset: String,
    /// Extra Chromium switches appended to the selected GPU preset.
    /// Sanitized in set_settings/browser_args; ignored in Safe mode and
    /// when an env override is present. Applies next launch.
    #[serde(default)]
    gpu_extra_args: String,
    /// Show home button in toolbar (Chrome-style, off by default).
    #[serde(default)]
    show_home_button: bool,
    /// Homepage URL for home button / startup mode; empty = new tab page.
    #[serde(default)]
    homepage_url: String,
    /// "session" (continue where you left off) | "newtab" | "homepage".
    #[serde(default = "default_startup_mode")]
    startup_mode: String,
    /// Custom search URL template with %s; used when search_engine="custom".
    #[serde(default)]
    custom_search_url: String,
    /// Clear history + cookies + cache when the main window closes.
    #[serde(default)]
    clear_on_exit: bool,
    /// Bookmarks bar: "always" | "newtab" (only on about:blank NTP) |
    /// "never". Internal pages always hide it (Chrome-like).
    #[serde(default = "default_bookmarks_bar_mode")]
    bookmarks_bar_mode: String,
    /// Chrome theme: "dark" | "light" | "system". Content pages are
    /// unaffected (no forced prefers-color-scheme).
    #[serde(default = "default_theme")]
    theme: String,
    /// DNS-over-HTTPS: "off" | "automatic" | "secure". Browser-arg
    /// level, applies after restart. See privacy_browser_args.
    #[serde(default = "default_doh_mode")]
    doh_mode: String,
    /// DoH provider: "cloudflare" | "google" | "quad9" | "custom".
    #[serde(default = "default_doh_provider")]
    doh_provider: String,
    /// Custom DoH template URL (https://...{dns} optional).
    #[serde(default)]
    doh_custom_template: String,
    /// Block third-party cookies (browser-arg level, restart).
    #[serde(default)]
    block_third_party_cookies: bool,
    /// Omnibox suggestions. Vayuna never sends keystrokes anywhere:
    /// suggestions are local history/bookmarks only; off hides even
    /// those. Default on (previous behaviour).
    #[serde(default = "default_true")]
    search_suggestions: bool,
    /// Page zoom default: "very-small"|"small"|"medium"|"large"|
    /// "very-large" (0.8/0.9/1.0/1.1/1.25). Per-site zoom overrides.
    #[serde(default = "default_zoom_setting")]
    default_zoom: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            search_engine: "duckduckgo".into(),
            suspend_mins: 5,
            discard_mins: 30,
            max_loaded_tabs: 8, // 16 GB RAM tier (master plan §2.2)
            bookmarks_bar: true,
            bookmarks_bar_mode: default_bookmarks_bar_mode(),
            theme: default_theme(),
            doh_mode: default_doh_mode(),
            doh_provider: default_doh_provider(),
            doh_custom_template: String::new(),
            block_third_party_cookies: false,
            search_suggestions: true,
            default_zoom: default_zoom_setting(),
            adblock: true,
            https_first: true,
            mru_tab_switch: false,
            translate_lang: default_translate_lang(),
            reader_font_px: default_reader_font(),
            consent_done: false,
            consent_filter_updates: false,
            consent_crash_reports: false,
            vertical_tabs: false,
            split_ratio: default_split_ratio(),
            side_panel_open: false,
            vault_autolock_mins: default_vault_autolock(),
            accent: default_accent(),
            ui_version: CURRENT_UI_VERSION,
            download_dir: String::new(),
            ask_download_location: false,
            google_client_id: String::new(),
            sync_provider: String::new(),
            sync_folder: String::new(),
            webdav_url: String::new(),
            webdav_user: String::new(),
            webdav_pass: String::new(),
            sync_auto: false,
            sync_passphrase: String::new(),
            sync_last_at: 0,
            gpu_preset: default_gpu_preset(),
            gpu_extra_args: String::new(),
            show_home_button: false,
            homepage_url: String::new(),
            startup_mode: default_startup_mode(),
            custom_search_url: String::new(),
            clear_on_exit: false,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Bookmark {
    id: i64,
    url: String,
    title: String,
    #[serde(default)]
    folder: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Download {
    id: i64,
    url: String,
    path: String,
    filename: String,
    state: String, // "downloading" | "complete" | "failed"
    started_at: i64,
    #[serde(default)]
    received_bytes: i64,
    #[serde(default)]
    total_bytes: i64, // -1/0 = unknown
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TabGroup {
    id: u64,
    name: String,
    color: String,
    collapsed: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionInfo {
    id: String,
    name: String,
    version: String,
    manifest_version: u32,
    path: String,
    enabled: bool,
    last_error: String,
    /// Pinned to the toolbar (extensions.pinned, default off).
    pinned: bool,
    /// Manifest declares action/browser_action/page_action popup.
    has_popup: bool,
    /// Manifest declares an options page.
    has_options: bool,
    /// Manifest icon as a data URL (capped size), None = letter tile.
    #[serde(skip_serializing_if = "Option::is_none")]
    icon_data_url: Option<String>,
}

/// Saved address for explicit-click autofill. Stored in the profile
/// SQLite DB (NOT the encrypted vault) - the Settings UI says so.
/// Payment cards are deliberately never stored.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Address {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    street: String,
    #[serde(default)]
    city: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    zip: String,
    #[serde(default)]
    country: String,
    #[serde(default)]
    phone: String,
    #[serde(default)]
    email: String,
}

/// Open extension popup geometry (logical px, window-relative).
struct ExtPopup {
    ext_id: String,
    x: f64,
    /// Unique per open (webview close is async; label reuse can race).
    label: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PermissionRule {
    host: String,
    kind: String,
    decision: String, // "allow" | "block"
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceTab {
    url: String,
    title: String,
    pinned: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceInfo {
    name: String,
    tab_count: usize,
    updated_at: i64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SplitInfo {
    left_id: u64,
    right_id: u64,
    focused_id: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    tabs: Vec<Tab>,
    active_id: u64,
    settings: Settings,
    bookmarks: Vec<Bookmark>,
    downloads: Vec<Download>,
    args: String,
    safe_mode: bool,
    active_gpu_preset: String,
    blocked_count: u64,
    active_zoom: f64,
    active_bookmarked: bool,
    groups: Vec<TabGroup>,
    never_sleep: Vec<String>,
    mru: Vec<u64>,
    profile_name: String,
    profiles: Vec<String>,
    split: Option<SplitInfo>,
    workspaces: Vec<WorkspaceInfo>,
    active_workspace: Option<String>,
    adblock_disabled_sites: Vec<String>,
    filter_rule_count: usize,
    /// Single source of truth for bookmarks-bar visibility, computed
    /// in Rust from mode + has-bookmarks + active tab URL. The
    /// frontend renders exactly this; layout() uses the same fn.
    bookmarks_bar_visible: bool,
    /// Resolved page-zoom default factor (see default_zoom_factor).
    default_zoom_factor: f64,
    /// --app=<url> chromeless window (no tab strip / toolbar).
    app_mode: bool,
}

struct Inner {
    tabs: Vec<Tab>,
    active_id: u64,
    settings: Settings,
    bookmarks: Vec<Bookmark>,
    downloads: Vec<Download>,
    closed: Vec<(String, String, bool)>, // url, title, pinned
    downloading_tabs: HashSet<u64>,
    overlay_height: f64,
    overlay_seq: u64,
    /// Shaped overlay reveal: x/width of the overlay rect below the
    /// strip (None = full width). Menus/suggestions reveal only their
    /// own rect, so no full-width dark block paints over the page.
    overlay_x: Option<f64>,
    overlay_w: Option<f64>,
    /// Last applied chrome region; reapplying an identical region
    /// forces a repaint and flickers on tab close/switch.
    last_region: Option<Option<(i32, i32, i32, i32, i32, i32, i32)>>,
    chrome_hwnd: isize,
    next_tab_id: u64,
    serial: u64,
    groups: Vec<TabGroup>,
    next_group_id: u64,
    never_sleep: HashSet<String>,
    /// Most-recently-activated tab ids, newest first (MRU Ctrl+Tab).
    mru: Vec<u64>,
    /// host -> when we last HTTPS-upgraded it (redirect-back fallback).
    https_upgrades: HashMap<String, Instant>,
    extension_errors: Vec<String>,
    /// Split view pair (left, right); focused pane is active_id.
    split: Option<(u64, u64)>,
    active_workspace: Option<String>,
    adblock_disabled_sites: HashSet<String>,
    /// Open extension toolbar popup, if any.
    ext_popup: Option<ExtPopup>,
    ext_popup_hwnd: isize,
    /// Perf caches: snapshot() runs on every state emit, so it must not
    /// hit the filesystem/DB/JSON parser. Refreshed at the mutation
    /// points (create_profile, workspace save/delete/import, zoom set).
    profiles_cache: Vec<String>,
    workspaces_cache: Vec<WorkspaceInfo>,
    zoom_cache: HashMap<String, f64>,
    /// Last layout() inputs; identical layout is a no-op (avoids
    /// set_bounds dispatches + region repaints on repeat calls).
    last_layout_key: Option<String>,
}

/// Live COM download operation, keyed by URL. Apartment-threaded:
/// only ever called back on the main thread (run_on_main_thread).
#[cfg(windows)]
struct DownloadOp(
    webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2DownloadOperation,
);
#[cfg(windows)]
unsafe impl Send for DownloadOp {}
#[cfg(not(windows))]
struct DownloadOp;

struct AppState {
    download_ops: Mutex<HashMap<String, DownloadOp>>,
    inner: Mutex<Inner>,
    db: Mutex<Connection>,
    args: String,
    safe_mode: bool,
    active_gpu_preset: String,
    downloads_dir: PathBuf,
    blocked_count: AtomicU64,
    adblock_on: AtomicBool,
    main_thread: Mutex<Option<std::thread::ThreadId>>,
    data_dir: PathBuf,
    root_data_dir: PathBuf,
    profile_name: String,
    /// Named profiles get their own WebView2 user-data folder; the Default
    /// profile keeps the legacy implicit folder so existing cookies /
    /// extensions / logins are untouched (no migration break).
    webview_data_dir: Option<PathBuf>,
    filter_domains: Mutex<HashSet<String>>,
    filter_exceptions: Mutex<HashSet<String>>,
    vault: Mutex<VaultState>,
    incognito: Mutex<HashMap<u64, IncognitoWindow>>,
    next_incognito_id: AtomicU64,
    /// --app=<url> chromeless window.
    app_mode: bool,
    /// Spawned single-purpose window (--url/--app/positional URL):
    /// shares the profile (cookies/history/extensions) but never
    /// writes the session or re-syncs extensions, so it cannot
    /// clobber the main window's restored tabs or cancel its
    /// navigations via AddBrowserExtension.
    ephemeral_session: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BrowserInfo {
    args: String,
    safe_mode: bool,
    start_url: String,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Light validation for user-entered extra Chromium switches. This is a
/// local power-user field, but it is persisted and later passed to the
/// browser process, so keep it to single-token switches: no quotes,
/// newlines, shell metacharacters, or security/debugging switches that
/// would turn a GPU tweak field into a persistent browser weakening.
fn sanitize_extra_args(input: &str) -> String {
    const BLOCKED: &[&str] = &[
        "--remote-debugging-address",
        "--remote-debugging-pipe",
        "--remote-debugging-port",
        "--user-data-dir",
        "--disable-web-security",
        "--no-sandbox",
        "--allow-running-insecure-content",
        "--ignore-certificate-errors",
        "--disable-site-isolation-trials",
        "--disable-features=siteperprocess", // handled below by name too
    ];
    let mut out: Vec<&str> = Vec::new();
    let mut total = 0usize;
    for token in input.split_whitespace() {
        if token.len() < 3 || token.len() > 256 || !token.starts_with("--") {
            continue;
        }
        if !token.chars().all(|c| {
            c.is_ascii_alphanumeric() || "-_=,.:/+".contains(c)
        }) {
            continue;
        }
        let name = token.split('=').next().unwrap_or(token);
        if BLOCKED.contains(&name)
            || token.to_ascii_lowercase().contains("siteperprocess")
        {
            continue;
        }
        // Feature lists get merged later; an empty list is just noise.
        if (name == "--enable-features" || name == "--disable-features")
            && token.split('=').nth(1).map_or(true, |v| v.is_empty())
        {
            continue;
        }
        if total + token.len() + 1 > 1200 {
            break;
        }
        total += token.len() + 1;
        out.push(token);
    }
    out.join(" ")
}

/// Merge switch strings into one canonical AdditionalBrowserArguments
/// value: exactly one --enable-features and one --disable-features
/// (disabled wins, matching WebView2's documented feature merge), and
/// for repeated valued switches the last occurrence wins so a custom
/// --use-angle=... can override the preset's backend.
fn merge_browser_args(parts: &[&str]) -> String {
    let mut enable: Vec<String> = Vec::new();
    let mut disable: Vec<String> = Vec::new();
    let mut others: Vec<(String, String)> = Vec::new();
    for part in parts {
        for token in part.split_whitespace() {
            if let Some(list) = token.strip_prefix("--enable-features=") {
                for f in list.split(',').filter(|f| !f.is_empty()) {
                    if !enable.iter().any(|x| x == f) {
                        enable.push(f.to_string());
                    }
                }
            } else if let Some(list) = token.strip_prefix("--disable-features=") {
                for f in list.split(',').filter(|f| !f.is_empty()) {
                    if !disable.iter().any(|x| x == f) {
                        disable.push(f.to_string());
                    }
                }
            } else {
                let name = token.split('=').next().unwrap_or(token).to_string();
                others.retain(|(n, _)| n != &name);
                others.push((name, token.to_string()));
            }
        }
    }
    enable.retain(|f| !disable.contains(f));
    let mut out: Vec<String> = Vec::new();
    if !disable.is_empty() {
        out.push(format!("--disable-features={}", disable.join(",")));
    }
    if !enable.is_empty() {
        out.push(format!("--enable-features={}", enable.join(",")));
    }
    out.extend(others.into_iter().map(|(_, token)| token));
    out.join(" ")
}

/// Env overrides win over the Settings preset. Computed once in setup
/// (after settings load, before any webview exists) and reused verbatim
/// for every webview, as WebView2 requires for a shared data folder.
/// Returns (args, safe_mode, active_preset_label).
/// Privacy browser switches (DoH + third-party cookies). Chromium
/// honours --dns-over-https-mode (off|automatic|secure) and
/// --dns-over-https-templates=<url> at the network-service level, and
/// --block-third-party-cookies for cookie blocking; the
/// ThirdPartyCookieBlocking feature is added as a belt-and-braces
/// enable (unknown features are ignored by Chromium). These merge
/// through merge_browser_args, so exactly one --enable-features /
/// --disable-features survives. Applies after restart: args must be
/// identical across webviews sharing a data folder.
fn privacy_browser_args(settings: &Settings) -> String {
    let mut parts: Vec<String> = Vec::new();
    let template = match settings.doh_provider.as_str() {
        "google" => "https://dns.google/dns-query".to_string(),
        "quad9" => "https://dns.quad9.net/dns-query".to_string(),
        "custom" if !settings.doh_custom_template.trim().is_empty() => {
            settings.doh_custom_template.trim().to_string()
        }
        // cloudflare, or custom with an empty/invalid template:
        // secure mode needs a template, so fall back honestly.
        _ => "https://cloudflare-dns.com/dns-query".to_string(),
    };
    match settings.doh_mode.as_str() {
        "secure" => {
            parts.push("--dns-over-https-mode=secure".into());
            parts.push(format!("--dns-over-https-templates={template}"));
        }
        "automatic" => {
            parts.push("--dns-over-https-mode=automatic".into());
            parts.push(format!("--dns-over-https-templates={template}"));
        }
        _ => parts.push("--dns-over-https-mode=off".into()),
    }
    if settings.block_third_party_cookies {
        parts.push("--block-third-party-cookies".into());
        parts.push("--enable-features=ThirdPartyCookieBlocking".into());
    }
    parts.join(" ")
}

fn browser_args(settings: &Settings) -> (String, bool, String) {
    let preset = settings.gpu_preset.as_str();
    let extra_args = settings.gpu_extra_args.as_str();
    if let Ok(custom) = std::env::var("VAYUNA_BROWSER_ARGS") {
        return (custom, false, "env-override".into());
    }
    let safe_mode = std::env::var_os("VAYUNA_SAFE_MODE").is_some();
    if safe_mode || preset == "safe" {
        // Safe means safe: custom extra args do not re-enable GPU
        // paths, and privacy switches (e.g. a broken DoH template)
        // are bypassed too so Safe mode can always recover networking.
        return (
            BASE_ARGS.to_string(),
            safe_mode,
            if safe_mode { "safe-env".into() } else { "safe".into() },
        );
    }
    let (preset_args, label) = match preset {
        "maxfps" => (MAX_FPS_ARGS, "maxfps"),
        "experimental" => (EXPERIMENTAL_GPU_ARGS, "experimental"),
        "experimental-vulkan" => {
            (EXPERIMENTAL_VULKAN_ARGS, "experimental-vulkan")
        }
        _ => (GPU_ARGS, "balanced"),
    };
    let extra = sanitize_extra_args(extra_args);
    let privacy = privacy_browser_args(settings);
    let args = merge_browser_args(&[BASE_ARGS, preset_args, &privacy, &extra]);
    (args, false, label.into())
}

/// Bookmarks-bar visibility, the one rule both layout() and the
/// frontend snapshot use: never without bookmarks; internal pages
/// always hide it (Chrome-like, bookmarks page included); "always"
/// shows on websites + NTP; "newtab" only on about:blank (NTP);
/// "never" never shows.
fn bookmarks_bar_visible(
    settings: &Settings,
    has_bookmarks: bool,
    active_url: Option<&str>,
) -> bool {
    if !has_bookmarks {
        return false;
    }
    let url = active_url.unwrap_or("");
    if is_internal_url(url) {
        return false;
    }
    match settings.bookmarks_bar_mode.as_str() {
        "always" => true,
        "never" => false,
        _ => url == NEW_TAB_URL, // "newtab"
    }
}

fn chrome_base_height(
    settings: &Settings,
    has_bookmarks: bool,
    active_url: Option<&str>,
    app_mode: bool,
) -> f64 {
    if app_mode {
        return APP_CHROME_HEIGHT;
    }
    if bookmarks_bar_visible(settings, has_bookmarks, active_url) {
        CHROME_BASE + BOOKMARKS_BAR_HEIGHT
    } else {
        CHROME_BASE
    }
}

/// Active tab URL for layout decisions (bookmarks-bar mode).
fn active_url_of(inner: &Inner) -> Option<String> {
    inner
        .tabs
        .iter()
        .find(|t| t.id == inner.active_id)
        .map(|t| t.url.clone())
}

// ---------------------------------------------------------------------------
// Omnibox input: URL, !bang, or search
// ---------------------------------------------------------------------------

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            ' ' => out.push('+'),
            c if c.is_ascii_alphanumeric() || "-_.~".contains(c) => out.push(c),
            c => {
                for b in c.to_string().bytes() {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        }
    }
    out
}

fn search_url(engine: &str, custom_template: &str, query: &str) -> String {
    let q = percent_encode(query);
    match engine {
        "google" => format!("https://www.google.com/search?q={q}"),
        "bing" => format!("https://www.bing.com/search?q={q}"),
        "brave" => format!("https://search.brave.com/search?q={q}"),
        "custom" if custom_template.contains("%s") => {
            custom_template.replacen("%s", &q, 1)
        }
        _ => format!("https://duckduckgo.com/?q={q}"),
    }
}

/// Helium-inspired offline !bangs (small built-in set for Phase 1).
fn bang_url(input: &str) -> Option<String> {
    let (bang, rest) = input.split_once(char::is_whitespace)?;
    let q = percent_encode(rest.trim());
    if q.is_empty() {
        return None;
    }
    let url = match bang {
        "!g" => format!("https://www.google.com/search?q={q}"),
        "!yt" => format!("https://www.youtube.com/results?search_query={q}"),
        "!gh" => format!("https://github.com/search?q={q}"),
        "!w" => format!("https://en.wikipedia.org/w/index.php?search={q}"),
        "!ddg" => format!("https://duckduckgo.com/?q={q}"),
        "!so" => format!("https://stackoverflow.com/search?q={q}"),
        "!r" => format!("https://www.reddit.com/search/?q={q}"),
        _ => return None,
    };
    Some(url)
}

fn normalize_input(input: &str, engine: &str, custom_search: &str) -> String {
    let input = input.trim();
    if let Some(url) = normalize_internal(input) {
        return url;
    }
    if let Some(url) = bang_url(input) {
        return url;
    }
    if input.starts_with("view-source:") {
        let rest = input.trim_start_matches("view-source:");
        return format!("view-source:{}", normalize_input(rest, engine, custom_search));
    }
    if input.contains("://") || input.starts_with("about:") {
        return input.to_string();
    }
    let looks_like_host = !input.contains(char::is_whitespace)
        && (input.contains('.') || input.starts_with("localhost"));
    if looks_like_host {
        format!("https://{input}")
    } else {
        search_url(engine, custom_search, input)
    }
}

fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

// ---------------------------------------------------------------------------
// Built-in ad/tracker domain blocklist (Phase 1 basic adblock).
// Network-level via WebView2 WebResourceRequested (see hook_com). This is
// deliberately a small, conservative list — full filter-list support via
// Brave's adblock crate is the marked next step, not faked here.
// ---------------------------------------------------------------------------

const BLOCKED_DOMAINS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "google-analytics.com",
    "googletagmanager.com",
    "amazon-adsystem.com",
    "adnxs.com",
    "adsrvr.org",
    "criteo.com",
    "criteo.net",
    "taboola.com",
    "outbrain.com",
    "scorecardresearch.com",
    "quantserve.com",
    "moatads.com",
    "pubmatic.com",
    "rubiconproject.com",
    "openx.net",
    "casalemedia.com",
    "smartadserver.com",
    "adform.net",
    "yieldmo.com",
    "sharethrough.com",
    "teads.tv",
    "3lift.com",
    "bidswitch.net",
    "contextweb.com",
    "lijit.com",
    "sovrn.com",
    "districtm.io",
    "spotxchange.com",
    "springserve.com",
    "innovid.com",
    "flashtalking.com",
    "serving-sys.com",
    "exelator.com",
    "bluekai.com",
    "demdex.net",
    "krxd.net",
    "adsafeprotected.com",
    "doubleverify.com",
    "facebook.net", // connect.facebook.net tracker pixel host family
    "hotjar.com",
    "fullstory.com",
    "mixpanel.com",
    "segment.io",
    "amplitude.com",
    "clarity.ms",
    "mouseflow.com",
    "luckyorange.com",
    "crazyegg.com",
    "newrelic.com",
    "nr-data.net",
    "sentry.io", // error telemetry; remove if it breaks a site you use
    "bugsnag.com",
    "loggly.com",
];

fn is_blocked_host(host: &str) -> bool {
    // Suffix walk, zero allocation (the old version formatted a
    // ".domain" string for every entry on every resource request).
    let mut h = host;
    loop {
        if BLOCKED_DOMAINS.contains(&h) {
            return true;
        }
        match h.find('.') {
            Some(i) => h = &h[i + 1..],
            None => return false,
        }
    }
}

/// Fast host extraction for the per-request adblock handler: avoids a
/// full Url::parse for the common http/https/ws/wss shapes. Returns
/// None for anything unusual; caller falls back to host_of.
fn host_of_uri_fast(uri: &str) -> Option<String> {
    let rest = uri
        .strip_prefix("https://")
        .or_else(|| uri.strip_prefix("http://"))
        .or_else(|| uri.strip_prefix("wss://"))
        .or_else(|| uri.strip_prefix("ws://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b':')
    {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Suffix match against a domain set without allocating per rule:
/// check host, then each parent domain.
fn host_in_domain_set(host: &str, set: &HashSet<String>) -> bool {
    let mut h = host;
    loop {
        if set.contains(h) {
            return true;
        }
        match h.find('.') {
            Some(i) => h = &h[i + 1..],
            None => return false,
        }
    }
}

// ---------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------

fn init_db(path: &PathBuf) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA cache_size=-8000;
         PRAGMA temp_store=MEMORY;
         CREATE TABLE IF NOT EXISTS history(
           id INTEGER PRIMARY KEY, url TEXT NOT NULL, title TEXT NOT NULL DEFAULT '',
           visited_at INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS idx_history_url ON history(url);
         CREATE INDEX IF NOT EXISTS idx_history_time ON history(visited_at);
         CREATE TABLE IF NOT EXISTS bookmarks(
           id INTEGER PRIMARY KEY, url TEXT NOT NULL UNIQUE, title TEXT NOT NULL DEFAULT '',
           created_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS session_tabs(
           position INTEGER NOT NULL, url TEXT NOT NULL, title TEXT NOT NULL DEFAULT '',
           pinned INTEGER NOT NULL DEFAULT 0, active INTEGER NOT NULL DEFAULT 0,
           scroll_y REAL NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS downloads(
           id INTEGER PRIMARY KEY, url TEXT NOT NULL, path TEXT NOT NULL,
           filename TEXT NOT NULL, state TEXT NOT NULL, started_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS zoom(host TEXT PRIMARY KEY, factor REAL NOT NULL);
         CREATE TABLE IF NOT EXISTS tab_groups(
           id INTEGER PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL,
           collapsed INTEGER NOT NULL DEFAULT 0, position INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS never_sleep(host TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS permissions(
           host TEXT NOT NULL, kind TEXT NOT NULL, decision TEXT NOT NULL,
           updated_at INTEGER NOT NULL, PRIMARY KEY(host, kind));
         CREATE TABLE IF NOT EXISTS workspaces(
           name TEXT PRIMARY KEY, tabs_json TEXT NOT NULL,
           active_url TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS adblock_exceptions(host TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS extensions(
           id TEXT PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL DEFAULT '',
           manifest_version INTEGER NOT NULL DEFAULT 3, path TEXT NOT NULL,
           enabled INTEGER NOT NULL DEFAULT 1, installed_at INTEGER NOT NULL,
           last_error TEXT NOT NULL DEFAULT '');
         CREATE TABLE IF NOT EXISTS addresses(
           id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
           street TEXT NOT NULL DEFAULT '', city TEXT NOT NULL DEFAULT '',
           state TEXT NOT NULL DEFAULT '', zip TEXT NOT NULL DEFAULT '',
           country TEXT NOT NULL DEFAULT '', phone TEXT NOT NULL DEFAULT '',
           email TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX IF NOT EXISTS idx_bookmarks_folder ON bookmarks(folder, created_at);
         CREATE INDEX IF NOT EXISTS idx_downloads_started ON downloads(started_at DESC);
         CREATE INDEX IF NOT EXISTS idx_extensions_installed ON extensions(installed_at);",
    )?;
    // Toolbar pinning (Chunk C). Ignore error when column exists.
    let _ = conn.execute(
        "ALTER TABLE extensions ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
        [],
    );
    // Phase 2 migration: session tabs remember their group. Ignore the
    // error when the column already exists.
    let _ = conn.execute("ALTER TABLE session_tabs ADD COLUMN group_id INTEGER", []);
    // Bookmark folders (round 2): flat folder name, "" = top level.
    let _ = conn.execute(
        "ALTER TABLE bookmarks ADD COLUMN folder TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS reading_list(
           id INTEGER PRIMARY KEY, url TEXT NOT NULL UNIQUE,
           title TEXT NOT NULL DEFAULT '', added_at INTEGER NOT NULL,
           read INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX IF NOT EXISTS idx_reading_added ON reading_list(added_at DESC);",
    );
    Ok(conn)
}

fn load_groups(conn: &Connection) -> Vec<TabGroup> {
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT id,name,color,collapsed FROM tab_groups ORDER BY position, id")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(TabGroup {
                id: r.get::<_, i64>(0)? as u64,
                name: r.get(1)?,
                color: r.get(2)?,
                collapsed: r.get::<_, i64>(3)? != 0,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn load_never_sleep(conn: &Connection) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("SELECT host FROM never_sleep") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn persist_groups(state: &AppState) {
    let inner = state.inner.lock().unwrap();
    let mut conn = state.db.lock().unwrap();
    let Ok(tx) = conn.transaction() else { return };
    let _ = tx.execute("DELETE FROM tab_groups", []);
    for (i, g) in inner.groups.iter().enumerate() {
        let _ = tx.execute(
            "INSERT INTO tab_groups(id,name,color,collapsed,position) VALUES(?1,?2,?3,?4,?5)",
            params![g.id as i64, g.name, g.color, g.collapsed as i64, i as i64],
        );
    }
    let _ = tx.commit();
}

fn load_settings(conn: &Connection) -> Settings {
    let mut settings = Settings::default();
    if let Ok(json) = conn.query_row(
        "SELECT value FROM settings WHERE key='settings'",
        [],
        |r| r.get::<_, String>(0),
    ) {
        if let Ok(parsed) = serde_json::from_str::<Settings>(&json) {
            settings = parsed;
        }
    }
    let migrated = migrate_settings(&mut settings);
    let normalized = normalize_settings(&mut settings);
    if migrated || normalized {
        save_settings(conn, &settings);
    }
    settings
}

fn save_settings(conn: &Connection, settings: &Settings) {
    if let Ok(json) = serde_json::to_string(settings) {
        let _ = conn.execute(
            "INSERT INTO settings(key,value) VALUES('settings',?1)
             ON CONFLICT(key) DO UPDATE SET value=?1",
            params![json],
        );
    }
}

fn load_bookmarks(conn: &Connection) -> Vec<Bookmark> {
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT id,url,title,folder FROM bookmarks ORDER BY folder, created_at")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(Bookmark {
                id: r.get(0)?,
                url: r.get(1)?,
                title: r.get(2)?,
                folder: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn load_downloads(conn: &Connection) -> Vec<Download> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,url,path,filename,state,started_at FROM downloads ORDER BY started_at DESC LIMIT 100",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(Download {
                id: r.get(0)?,
                url: r.get(1)?,
                path: r.get(2)?,
                filename: r.get(3)?,
                state: r.get(4)?,
                started_at: r.get(5)?,
                received_bytes: 0,
                total_bytes: 0,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    // Anything still marked downloading at startup was interrupted.
    for d in &mut out {
        if d.state == "downloading" {
            d.state = "failed".into();
        }
    }
    out
}

// ---------------------------------------------------------------------------
// State helpers
// ---------------------------------------------------------------------------

fn snapshot(state: &AppState) -> Snapshot {
    let inner = state.inner.lock().unwrap();
    let active = inner.tabs.iter().find(|t| t.id == inner.active_id);
    let default_zoom = default_zoom_factor(&inner.settings);
    // Perf: snapshot() is on every state emit. Zoom/profiles/workspaces
    // come from Inner caches - no DB query, no read_dir, no JSON parse
    // of workspace tab lists per emit.
    let active_zoom = active
        .and_then(|t| host_of(&t.url))
        .and_then(|host| inner.zoom_cache.get(&host).copied())
        .unwrap_or(default_zoom);
    let active_bookmarked = active
        .map(|t| inner.bookmarks.iter().any(|b| b.url == t.url))
        .unwrap_or(false);
    Snapshot {
        tabs: inner.tabs.clone(),
        active_id: inner.active_id,
        settings: inner.settings.clone(),
        bookmarks: inner.bookmarks.clone(),
        downloads: inner.downloads.clone(),
        args: state.args.clone(),
        safe_mode: state.safe_mode,
        active_gpu_preset: state.active_gpu_preset.clone(),
        blocked_count: state.blocked_count.load(Ordering::Relaxed),
        active_zoom,
        active_bookmarked,
        groups: inner.groups.clone(),
        never_sleep: inner.never_sleep.iter().cloned().collect(),
        mru: inner.mru.clone(),
        profile_name: state.profile_name.clone(),
        profiles: inner.profiles_cache.clone(),
        split: inner.split.map(|(l, r)| SplitInfo {
            left_id: l,
            right_id: r,
            focused_id: inner.active_id,
        }),
        workspaces: inner.workspaces_cache.clone(),
        active_workspace: inner.active_workspace.clone(),
        adblock_disabled_sites: inner.adblock_disabled_sites.iter().cloned().collect(),
        filter_rule_count: state.filter_domains.lock().unwrap().len(),
        bookmarks_bar_visible: !state.app_mode
            && bookmarks_bar_visible(
                &inner.settings,
                !inner.bookmarks.is_empty(),
                active.map(|t| t.url.as_str()),
            ),
        default_zoom_factor: default_zoom,
        app_mode: state.app_mode,
    }
}

/// Refresh the snapshot caches after a mutation that changes them.
/// Loads first, then assigns, so lock order never inverts.
fn refresh_snapshot_caches(state: &AppState) {
    let profiles = list_profiles(&state.root_data_dir);
    let workspaces = load_workspaces(&state.db.lock().unwrap());
    let mut inner = state.inner.lock().unwrap();
    inner.profiles_cache = profiles;
    inner.workspaces_cache = workspaces;
}

fn load_zoom_cache(conn: &Connection) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT host,factor FROM zoom") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn emit_state(app: &AppHandle, state: &AppState) {
    let _ = app.emit("vayuna://state", snapshot(state));
}

fn persist_session(state: &AppState) {
    if state.ephemeral_session {
        return; // spawned --url/--app window: never clobber main session
    }
    let inner = state.inner.lock().unwrap();
    let mut conn = state.db.lock().unwrap();
    // One transaction: this runs on navigation/title/activate, and
    // DELETE + N INSERTs as separate autocommits meant N+1 WAL commits.
    let Ok(tx) = conn.transaction() else { return };
    let _ = tx.execute("DELETE FROM session_tabs", []);
    for (i, tab) in inner.tabs.iter().enumerate() {
        let _ = tx.execute(
            "INSERT INTO session_tabs(position,url,title,pinned,active,scroll_y,group_id)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                i as i64,
                tab.url,
                tab.title,
                tab.pinned as i64,
                (tab.id == inner.active_id) as i64,
                tab.scroll_y,
                tab.group_id.map(|g| g as i64)
            ],
        );
    }
    let _ = tx.commit();
}

fn tab_label(inner: &Inner, id: u64) -> Option<String> {
    inner
        .tabs
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.label.clone())
}

fn active_label(state: &AppState) -> Option<String> {
    let inner = state.inner.lock().unwrap();
    tab_label(&inner, inner.active_id)
}

fn record_history(state: &AppState, url: &str, title: &str) {
    if url == NEW_TAB_URL || url.is_empty() || url.starts_with("about:") || is_internal_url(url) {
        return;
    }
    let conn = state.db.lock().unwrap();
    // Collapse repeat visits to the same URL within the history list by
    // bumping the existing row instead of growing unboundedly per reload.
    let updated = conn
        .execute(
            "UPDATE history SET visited_at=?1, title=CASE WHEN ?2='' THEN title ELSE ?2 END
             WHERE id=(SELECT id FROM history WHERE url=?3 ORDER BY visited_at DESC LIMIT 1)",
            params![now_secs(), title, url],
        )
        .unwrap_or(0);
    if updated == 0 {
        let _ = conn.execute(
            "INSERT INTO history(url,title,visited_at) VALUES(?1,?2,?3)",
            params![url, title, now_secs()],
        );
    }
    // Prune: keep newest 50k rows. Throttled to every 128th write:
    // the NOT IN scan over up to 50k rows on EVERY navigation was the
    // single most expensive query in the hot path.
    static HISTORY_WRITES: AtomicU64 = AtomicU64::new(0);
    if HISTORY_WRITES.fetch_add(1, Ordering::Relaxed) % 128 == 127 {
        let _ = conn.execute(
            "DELETE FROM history WHERE id NOT IN (SELECT id FROM history ORDER BY visited_at DESC LIMIT 50000)",
            [],
        );
    }
}

// ---------------------------------------------------------------------------
// Layout: chrome strip on top, active content below, zero overlap.
// The overlay (suggestions/panels/find) temporarily expands the chrome
// webview downward over the page; content rect does not move.
// ---------------------------------------------------------------------------

/// Atomic bounds update. Separate set_position+set_size calls dispatch as
/// two async main-thread messages and can interleave with other layout
/// passes; set_bounds is one message with the full rect.
fn set_rect(webview: &tauri::Webview, x: f64, y: f64, w: f64, h: f64) {
    let _ = webview.set_bounds(tauri::Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(w.max(0.0), h.max(0.0)).into(),
    });
}

fn layout(app: &AppHandle, state: &AppState) {
    let Some(window) = app.get_window("main") else {
        return;
    };
    if window.is_minimized().unwrap_or(false) {
        return;
    }
    let (Ok(size), Ok(scale)) = (window.inner_size(), window.scale_factor()) else {
        return;
    };
    let width = size.width as f64 / scale;
    let height = size.height as f64 / scale;

    let (base, overlay, overlay_x, overlay_w, active, split, vertical, ratio, side_open, popup) = {
        let inner = state.inner.lock().unwrap();
        (
            chrome_base_height(
                &inner.settings,
                !inner.bookmarks.is_empty(),
                active_url_of(&inner).as_deref(),
                state.app_mode,
            ),
            inner.overlay_height,
            inner.overlay_x,
            inner.overlay_w,
            tab_label(&inner, inner.active_id),
            inner.split.map(|(l, r)| (tab_label(&inner, l), tab_label(&inner, r))),
            inner.settings.vertical_tabs && !state.app_mode,
            inner.settings.split_ratio.clamp(0.2, 0.8),
            inner.settings.side_panel_open && !state.app_mode,
            inner
                .ext_popup
                .as_ref()
                .map(|p| (p.ext_id.clone(), p.x, p.label.clone())),
        )
    };
    // Perf: layout() is called on navigation, overlay changes, tab
    // switches and resizes, often with identical inputs. Skip the
    // set_bounds dispatches + region work when nothing changed. The
    // key covers every input that moves a rect, including webview
    // existence (side panel / popup created after a previous layout)
    // and the chrome HWND (region clip needs it once known).
    let layout_key = format!(
        "{}x{}@{:.3}|b{base:.1}|o{overlay:.1},{overlay_x:?},{overlay_w:?}|a{active:?}|s{split:?}|v{vertical}|r{ratio:.3}|side{side_open},{}|pop{popup:?},{}|hw{}",
        size.width,
        size.height,
        scale,
        app.get_webview(SIDEPANEL_LABEL).is_some(),
        popup
            .as_ref()
            .map(|(_, _, label)| app.get_webview(label).is_some())
            .unwrap_or(false),
        state.inner.lock().unwrap().chrome_hwnd,
    );
    {
        let mut inner = state.inner.lock().unwrap();
        if inner.last_layout_key.as_deref() == Some(layout_key.as_str()) {
            return;
        }
        inner.last_layout_key = Some(layout_key);
    }

    // Chrome: FULL window height always, clipped by a window region to
    // strip+overlay. Resizing the chrome webview to expand for panels
    // left the expanded area blank (panel-bg only, content never
    // painted) on Windows; with a constant full-height viewport the
    // panel is already laid out and the region simply reveals it.
    // Outside the region the chrome window does not exist for painting
    // or clicks, so content below is untouched (Jello-style clipping,
    // but opaque chrome and no acrylic compositing over the page).
    if let Some(chrome) = app.get_webview(CHROME_LABEL) {
        if vertical {
            set_rect(&chrome, 0.0, 0.0, VERTICAL_CHROME_WIDTH, height);
            apply_chrome_region(state, None);
        } else {
            set_rect(&chrome, 0.0, 0.0, width, height);
            let px = |v: f64| (v * scale).round() as i32;
            apply_chrome_region(
                state,
                Some((
                    size.width as i32,
                    size.height as i32,
                    px(base),
                    px(overlay_x.unwrap_or(0.0)),
                    px(base),
                    px(overlay_w.unwrap_or(width)),
                    px(overlay),
                )),
            );
        }
        if overlay > 0.0 {
            raise_chrome(state);
        }
    }

    let content_x = if vertical { VERTICAL_CHROME_WIDTH } else { 0.0 };
    let content_y = if vertical { 0.0 } else { base };
    let side_w = if side_open { SIDEPANEL_WIDTH } else { 0.0 };
    let content_w = (width - content_x - side_w).max(0.0);
    let content_h = (height - content_y).max(0.0);

    // Side panel: its own chrome webview in the reserved right column.
    if let Some(panel) = app.get_webview(SIDEPANEL_LABEL) {
        if side_open {
            set_rect(&panel, width - SIDEPANEL_WIDTH, content_y, SIDEPANEL_WIDTH, content_h);
            let _ = panel.show();
        } else {
            let _ = panel.hide();
        }
    }

    match split {
        Some((Some(left), Some(right))) => {
            let left_w = (content_w * ratio).floor();
            if let Some(wv) = app.get_webview(&left) {
                set_rect(&wv, content_x, content_y, left_w, content_h);
            }
            if let Some(wv) = app.get_webview(&right) {
                set_rect(&wv, content_x + left_w, content_y, content_w - left_w, content_h);
            }
        }
        _ => {
            if let Some(label) = active {
                if let Some(content) = app.get_webview(&label) {
                    set_rect(&content, content_x, content_y, content_w, content_h);
                }
            }
        }
    }

    // Extension popup: child webview inset 4px inside the shaped
    // chrome-overlay frame the frontend reveals (frame = popup rect
    // + 4px border/shadow on each side, height EXT_POPUP_H + 8).
    // Raised above the chrome overlay after every layout.
    if let Some((_, popup_x, popup_label)) = &popup {
        if let Some(wv) = app.get_webview(popup_label) {
            let x = popup_x.clamp(4.0, (width - EXT_POPUP_W - 4.0).max(4.0));
            let h = EXT_POPUP_H.min((height - base - 12.0).max(120.0));
            set_rect(&wv, x, base + 4.0, EXT_POPUP_W, h);
            let _ = wv.show();
            raise_ext_popup(state);
        }
    }
}

/// Close the extension popup webview (if open) and clear state.
/// Does not layout/emit state; callers do. Notifies the frontend so
/// its frame/overlay shape clears when Rust closes it spontaneously
/// (tab switch, navigation).
fn close_ext_popup(app: &AppHandle, state: &AppState) {
    let label = {
        let mut inner = state.inner.lock().unwrap();
        inner.ext_popup_hwnd = 0;
        inner.last_layout_key = None;
        inner.ext_popup.take().map(|p| p.label)
    };
    if let Some(label) = label {
        if let Some(wv) = app.get_webview(&label) {
            let _ = wv.close();
        }
        // Payload is the popup label so the frontend can ignore a
        // stale close event for a previous popup when a new one has
        // already opened (frame must not clear under the new popup).
        let _ = app.emit_to(CHROME_LABEL, "vayuna://ext-popup-closed", label);
    }
}

#[cfg(windows)]
fn raise_ext_popup(state: &AppState) {
    let hwnd_val = state.inner.lock().unwrap().ext_popup_hwnd;
    if hwnd_val != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };
        unsafe {
            let _ = SetWindowPos(
                HWND(hwnd_val as *mut _),
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}
#[cfg(not(windows))]
fn raise_ext_popup(_state: &AppState) {}

#[cfg(windows)]
fn raise_chrome(state: &AppState) {
    let hwnd_val = state.inner.lock().unwrap().chrome_hwnd;
    if hwnd_val != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };
        unsafe {
            let _ = SetWindowPos(
                HWND(hwnd_val as *mut _),
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}
#[cfg(not(windows))]
fn raise_chrome(_state: &AppState) {}

/// Clip the chrome host window to strip rect UNION overlay rect
/// (physical px: window width, strip height, overlay x/y/w/h), or
/// remove clipping when None (vertical-tabs column). Shaped reveal is
/// what lets a context menu float over the page without a full-width
/// dark block: outside both rects the chrome window does not paint
/// or receive clicks.
#[cfg(windows)]
fn apply_chrome_region(
    state: &AppState,
    reveal: Option<(i32, i32, i32, i32, i32, i32, i32)>,
) {
    let hwnd_val = {
        let mut inner = state.inner.lock().unwrap();
        if inner.chrome_hwnd == 0 {
            return;
        }
        if inner.last_region == Some(reveal) {
            return; // unchanged: skip repaint (tab-close flicker)
        }
        inner.last_region = Some(reveal);
        inner.chrome_hwnd
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, SetWindowRgn, RGN_OR,
    };
    unsafe {
        let hwnd = HWND(hwnd_val as *mut _);
        match reveal {
            Some((win_w, win_h, strip_h, ox, oy, ow, oh)) => {
                // Clamp reveal to the window: a menu taller/wider than
                // the window must never reveal past its edge.
                let ox = ox.clamp(0, win_w.max(0));
                let oy = oy.clamp(0, win_h.max(0));
                let ow = ow.min((win_w - ox).max(0));
                let oh = oh.min((win_h - oy).max(0));
                let rgn = CreateRectRgn(0, 0, win_w.max(0), strip_h.max(0));
                if oh > 0 && ow > 0 {
                    // Small overlays (menus) get rounded corners matching
                    // the menu's border-radius, so no sharp body-bg
                    // corners peek out around it.
                    let over = if ow < 600 {
                        CreateRoundRectRgn(ox, oy, ox + ow, oy + oh, 16, 16)
                    } else {
                        CreateRectRgn(ox, oy, ox + ow, oy + oh)
                    };
                    let _ = CombineRgn(Some(rgn), Some(rgn), Some(over), RGN_OR);
                    let _ = DeleteObject(over.into());
                }
                // System takes ownership of the region on success.
                let _ = SetWindowRgn(hwnd, Some(rgn), true);
            }
            None => {
                let _ = SetWindowRgn(hwnd, None, true);
            }
        }
    }
}
#[cfg(not(windows))]
fn apply_chrome_region(
    _state: &AppState,
    _reveal: Option<(i32, i32, i32, i32, i32, i32, i32)>,
) {
}

// ---------------------------------------------------------------------------
// WebView2 COM helpers (Windows). All go through with_webview, which
// marshals onto the main thread. Every call is best-effort: an old runtime
// that lacks an interface degrades to hide/discard tiers, never a crash.
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn com_set_memory_target(webview: &tauri::Webview, low: bool) {
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        };
        use windows::core::Interface;
        if let Ok(core) = w.controller().CoreWebView2() {
            if let Ok(c19) = core.cast::<ICoreWebView2_19>() {
                let level = if low {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                };
                let _ = c19.SetMemoryUsageTargetLevel(level);
            }
        }
    });
}

#[cfg(windows)]
fn com_set_visible(webview: &tauri::Webview, visible: bool) {
    let _ = webview.with_webview(move |w| unsafe {
        let _ = w.controller().SetIsVisible(visible);
    });
}

/// Re-assert a content webview as visible and repainting. Defense in
/// depth against occlusion state stranding a page black after an
/// overlay (hamburger menu) raises the chrome window over it.
#[cfg(windows)]
fn com_refresh_visible(webview: &tauri::Webview) {
    let _ = webview.with_webview(move |w| unsafe {
        let _ = w.controller().SetIsVisible(true);
        let _ = w.controller().NotifyParentWindowPositionChanged();
    });
}
#[cfg(not(windows))]
fn com_refresh_visible(_webview: &tauri::Webview) {}

#[cfg(windows)]
fn com_try_suspend(webview: &tauri::Webview) {
    // WebView2 refuses to suspend a visible controller; caller hides first.
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_7;
        use webview2_com::TrySuspendCompletedHandler;
        use windows::core::Interface;
        if let Ok(core) = w.controller().CoreWebView2() {
            if let Ok(core7) = core.cast::<ICoreWebView2_7>() {
                let handler =
                    TrySuspendCompletedHandler::create(Box::new(|_hr, _ok| Ok(())));
                let _ = core7.TrySuspend(&handler);
            }
        }
    });
}

#[cfg(windows)]
fn com_resume(webview: &tauri::Webview) {
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_7;
        use windows::core::Interface;
        if let Ok(core) = w.controller().CoreWebView2() {
            if let Ok(core7) = core.cast::<ICoreWebView2_7>() {
                let _ = core7.Resume();
            }
        }
    });
}

#[cfg(not(windows))]
fn com_set_memory_target(_webview: &tauri::Webview, _low: bool) {}
#[cfg(not(windows))]
fn com_set_visible(_webview: &tauri::Webview, _visible: bool) {}
#[cfg(not(windows))]
fn com_try_suspend(_webview: &tauri::Webview) {}
#[cfg(not(windows))]
fn com_resume(_webview: &tauri::Webview) {}

/// Decode a WebView2 accelerator key into a shortcut action string the
/// chrome frontend understands. Only listed combos are intercepted.
#[cfg(windows)]
fn shortcut_action(vk: u32, ctrl: bool, shift: bool, alt: bool) -> Option<String> {
    if alt && !ctrl {
        return match vk {
            0x25 => Some("alt+left".into()),
            0x27 => Some("alt+right".into()),
            _ => None,
        };
    }
    if !ctrl {
        return match vk {
            0x74 => Some("f5".into()),
            0x7B => Some("f12".into()),
            0x7A => Some("f11".into()),
            0x1B => Some("esc".into()),
            _ => None,
        };
    }
    let action = match (vk, shift) {
        (0x50, false) => "ctrl+p",
        (0x4E, true) => "ctrl+shift+n",
        (0x4E, false) => "ctrl+n",
        (0x52, true) => "ctrl+shift+r",
        (0x41, true) => "ctrl+shift+a",
        (0x53, true) => "ctrl+shift+s",
        (0xDC, true) => "ctrl+shift+\\",
        (0x54, false) => "ctrl+t",
        (0x54, true) => "ctrl+shift+t",
        (0x57, false) => "ctrl+w",
        (0x09, false) => "ctrl+tab",
        (0x09, true) => "ctrl+shift+tab",
        (0x46, false) => "ctrl+f",
        (0x44, false) => "ctrl+d",
        (0x4C, false) => "ctrl+l",
        (0x52, false) => "ctrl+r",
        (0x48, false) => "ctrl+h",
        (0x4A, false) => "ctrl+j",
        (0x53, false) => "ctrl+s",
        (0x4D, true) => "ctrl+shift+m",
        (0x49, true) => "ctrl+shift+i",
        (0x2E, true) => "ctrl+shift+delete",
        (0x42, true) => "ctrl+shift+b",
        (0xBB, _) => "ctrl+=",
        (0xBD, _) => "ctrl+-",
        (0x30, false) => "ctrl+0",
        (0x31..=0x39, false) => return Some(format!("ctrl+{}", vk - 0x30)),
        _ => return None,
    };
    Some(action.into())
}


/// Update one downloading entry's progress, emit state, and drive the
/// Windows taskbar progress bar (aggregate across active downloads).
fn update_download_progress(
    app: &AppHandle,
    state: &Arc<AppState>,
    uri: &str,
    received: i64,
    total: i64,
) {
    let (agg_received, agg_total, active) = {
        let mut inner = state.inner.lock().unwrap();
        if let Some(d) = inner
            .downloads
            .iter_mut()
            .find(|d| d.url == uri && d.state == "downloading")
        {
            d.received_bytes = received.max(0);
            if total > 0 {
                d.total_bytes = total;
            }
        }
        let active: Vec<&Download> = inner
            .downloads
            .iter()
            .filter(|d| d.state == "downloading")
            .collect();
        (
            active.iter().map(|d| d.received_bytes.max(0) as u64).sum::<u64>(),
            active.iter().map(|d| d.total_bytes.max(0) as u64).sum::<u64>(),
            active.len(),
        )
    };
    set_taskbar_progress(state, agg_received, agg_total, active > 0);
    // BytesReceivedChanged can fire per network chunk; a full snapshot
    // emit + chrome re-render per chunk is a perf footgun on fast
    // downloads. Throttle UI emits to ~4/s (final state always emits
    // via the download-finished path).
    static LAST_EMIT_MS: AtomicI64 = AtomicI64::new(0);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let last = LAST_EMIT_MS.load(Ordering::Relaxed);
    if now_ms - last >= 250
        && LAST_EMIT_MS
            .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        emit_state(app, state);
    }
}

#[cfg(windows)]
fn set_taskbar_progress(state: &AppState, received: u64, total: u64, active: bool) {
    // Main window HWND: reuse chrome host's parent chain via stored hwnd
    // is the chrome child; taskbar needs the top-level window. We stored
    // only chrome_hwnd, so walk to the root ancestor.
    let chrome_hwnd = state.inner.lock().unwrap().chrome_hwnd;
    if chrome_hwnd == 0 {
        return;
    }
    unsafe {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Shell::{ITaskbarList3, TaskbarList, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_INDETERMINATE};
        use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
        let root = GetAncestor(HWND(chrome_hwnd as *mut _), GA_ROOT);
        if root.0.is_null() {
            return;
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(taskbar) =
            CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
        {
            if !active {
                let _ = taskbar.SetProgressState(root, TBPF_NOPROGRESS);
            } else if total > 0 {
                let _ = taskbar.SetProgressState(root, TBPF_NORMAL);
                let _ = taskbar.SetProgressValue(root, received.min(total), total);
            } else {
                let _ = taskbar.SetProgressState(root, TBPF_INDETERMINATE);
            }
        }
    }
}
#[cfg(not(windows))]
fn set_taskbar_progress(_state: &AppState, _received: u64, _total: u64, _active: bool) {}

/// Hook COM events on a freshly created content webview: accelerator keys
/// (shortcuts while the page has focus), audio state (suspend exemption),
/// and network-level ad/tracker domain blocking.
#[cfg(windows)]
fn hook_com(app: &AppHandle, state: &Arc<AppState>, webview: &tauri::Webview, tab_id: u64) {
    let app = app.clone();
    let state = state.clone();
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::*;
        use webview2_com::{
            AcceleratorKeyPressedEventHandler, FocusChangedEventHandler,
            IsDocumentPlayingAudioChangedEventHandler, WebResourceRequestedEventHandler,
        };
        use windows::core::{Interface, HSTRING, PWSTR};

        let controller = w.controller();

        // --- accelerator keys ---
        {
            let app = app.clone();
            let handler = AcceleratorKeyPressedEventHandler::create(Box::new(
                move |_sender, args| {
                    if let Some(args) = args {
                        let mut kind = COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN;
                        let _ = args.KeyEventKind(&mut kind);
                        if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                            || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                        {
                            let mut vk = 0u32;
                            let _ = args.VirtualKey(&mut vk);
                            use windows::Win32::UI::Input::KeyboardAndMouse::{
                                GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT,
                            };
                            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
                            let alt = GetKeyState(VK_MENU.0 as i32) < 0;
                            if let Some(action) = shortcut_action(vk, ctrl, shift, alt) {
                                let _ = args.SetHandled(true);
                                let _ = app.emit_to(CHROME_LABEL, "vayuna://shortcut", action);
                            }
                        }
                    }
                    Ok(())
                },
            ));
            let mut token: i64 = 0;
            let _ = controller.add_AcceleratorKeyPressed(&handler, &mut token);
        }

        // --- content focus: clicking the page closes chrome menus ---
        {
            let app = app.clone();
            let handler = FocusChangedEventHandler::create(Box::new(move |_sender, _args| {
                let _ = app.emit_to(CHROME_LABEL, "vayuna://content-focus", ());
                Ok(())
            }));
            let mut token: i64 = 0;
            let _ = controller.add_GotFocus(&handler, &mut token);
        }

        let Ok(core) = controller.CoreWebView2() else {
            return;
        };

        // --- audio playing state ---
        if let Ok(core8) = core.cast::<ICoreWebView2_8>() {
            let app = app.clone();
            let state = state.clone();
            let handler = IsDocumentPlayingAudioChangedEventHandler::create(Box::new(
                move |sender, _args| {
                    if let Some(core) = sender {
                        if let Ok(c8) = core.cast::<ICoreWebView2_8>() {
                            let mut playing = windows::core::BOOL::default();
                            if c8.IsDocumentPlayingAudio(&mut playing).is_ok() {
                                let changed = {
                                    let mut inner = state.inner.lock().unwrap();
                                    if let Some(tab) =
                                        inner.tabs.iter_mut().find(|t| t.id == tab_id)
                                    {
                                        let changed = tab.audio != playing.as_bool();
                                        tab.audio = playing.as_bool();
                                        changed
                                    } else {
                                        false
                                    }
                                };
                                if changed {
                                    emit_state(&app, &state);
                                }
                            }
                        }
                    }
                    Ok(())
                },
            ));
            let mut token: i64 = 0;
            let _ = core8.add_IsDocumentPlayingAudioChanged(&handler, &mut token);
        }


        // --- download progress (COM DownloadOperation) + taskbar ---
        if let Ok(core4) = core.cast::<ICoreWebView2_4>() {
            let app = app.clone();
            let state = state.clone();
            let handler = webview2_com::DownloadStartingEventHandler::create(Box::new(
                move |_sender, args| {
                    let Some(args) = args else { return Ok(()) };
                    let Ok(op) = args.DownloadOperation() else {
                        return Ok(());
                    };
                    let mut raw = PWSTR::null();
                    let uri = if op.Uri(&mut raw).is_ok() && !raw.is_null() {
                        let u = raw.to_string().unwrap_or_default();
                        windows::Win32::System::Com::CoTaskMemFree(Some(raw.0 as *const _));
                        u
                    } else {
                        String::new()
                    };
                    state
                        .download_ops
                        .lock()
                        .unwrap()
                        .insert(uri.clone(), DownloadOp(op.clone()));
                    let app2 = app.clone();
                    let state2 = state.clone();
                    let uri2 = uri.clone();
                    let progress =
                        webview2_com::BytesReceivedChangedEventHandler::create(Box::new(
                            move |sender, _args| {
                                if let Some(op) = sender {
                                    let mut received: i64 = 0;
                                    let mut total: i64 = 0;
                                    let _ = op.BytesReceived(&mut received);
                                    let _ = op.TotalBytesToReceive(&mut total);
                                    update_download_progress(
                                        &app2, &state2, &uri2, received, total,
                                    );
                                }
                                Ok(())
                            },
                        ));
                    let mut token: i64 = 0;
                    let _ = op.add_BytesReceivedChanged(&progress, &mut token);
                    // Seed total immediately so the bar can render.
                    let mut total: i64 = 0;
                    let _ = op.TotalBytesToReceive(&mut total);
                    update_download_progress(&app, &state, &uri, 0, total);
                    Ok(())
                },
            ));
            let mut token: i64 = 0;
            let _ = core4.add_DownloadStarting(&handler, &mut token);
        }

        // --- ad/tracker domain blocking (network level) ---
        let env = core
            .cast::<ICoreWebView2_2>()
            .ok()
            .and_then(|c| c.Environment().ok());
        if let Some(env) = env {
            // Filter covering document + iframes + workers where supported.
            let kinds = COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_DOCUMENT
                | COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SHARED_WORKER
                | COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SERVICE_WORKER;
            let filtered = core
                .cast::<ICoreWebView2_22>()
                .map(|c22| {
                    c22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                        &HSTRING::from("*"),
                        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                        kinds,
                    )
                    .is_ok()
                })
                .unwrap_or(false);
            if !filtered {
                let _ = core.AddWebResourceRequestedFilter(
                    &HSTRING::from("*"),
                    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                );
            }

            let state = state.clone();
            let handler = WebResourceRequestedEventHandler::create(Box::new(
                move |_sender, args| {
                    if !state.adblock_on.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Some(args) = args else { return Ok(()) };
                    // Never block the main document itself: if the user
                    // navigated there deliberately, let it load.
                    let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                    if args.ResourceContext(&mut ctx).is_ok()
                        && ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT
                    {
                        return Ok(());
                    }
                    let Ok(req) = args.Request() else { return Ok(()) };
                    let mut raw = PWSTR::null();
                    if req.Uri(&mut raw).is_err() || raw.is_null() {
                        return Ok(());
                    }
                    let uri = raw.to_string().unwrap_or_default();
                    windows::Win32::System::Com::CoTaskMemFree(Some(raw.0 as *const _));
                    if let Some(host) = host_of_uri_fast(&uri).or_else(|| host_of(&uri)) {
                        // Per-site adblock exception: page host opted
                        // out. One inner lock (was two + a Url::parse
                        // of the page URL per request: host_of_uri_fast
                        // covers normal page URLs too).
                        let site_disabled = {
                            let inner = state.inner.lock().unwrap();
                            if inner.adblock_disabled_sites.is_empty() {
                                false
                            } else {
                                inner
                                    .tabs
                                    .iter()
                                    .find(|t| t.id == tab_id)
                                    .and_then(|t| {
                                        host_of_uri_fast(&t.url).or_else(|| host_of(&t.url))
                                    })
                                    .map(|h| inner.adblock_disabled_sites.contains(&h))
                                    .unwrap_or(false)
                            }
                        };
                        let listed = !site_disabled && {
                            let domains = state.filter_domains.lock().unwrap();
                            let exceptions = state.filter_exceptions.lock().unwrap();
                            !host_in_domain_set(&host, &exceptions)
                                && (is_blocked_host(&host)
                                    || host_in_domain_set(&host, &domains))
                        };
                        if !site_disabled && listed {
                            state.blocked_count.fetch_add(1, Ordering::Relaxed);
                            if let Ok(response) = env.CreateWebResourceResponse(
                                None,
                                403,
                                &HSTRING::from("Blocked by Vayuna"),
                                &HSTRING::from(""),
                            ) {
                                let _ = args.SetResponse(&response);
                            }
                        }
                    }
                    Ok(())
                },
            ));
            let mut token: i64 = 0;
            let _ = core.add_WebResourceRequested(&handler, &mut token);
        }
    });
}

#[cfg(not(windows))]
fn hook_com(_app: &AppHandle, _state: &Arc<AppState>, _webview: &tauri::Webview, _tab_id: u64) {}

// ---------------------------------------------------------------------------
// Tab webview creation / lifecycle
// ---------------------------------------------------------------------------

fn unique_download_path(dir: &PathBuf, filename: &str) -> PathBuf {
    let clean: String = filename
        .chars()
        .map(|c| {
            if "<>:\"/\\|?*".contains(c) || (c as u32) < 32 {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = if clean.trim().is_empty() {
        "download".to_string()
    } else {
        clean
    };
    let mut candidate = dir.join(&clean);
    if !candidate.exists() {
        return candidate;
    }
    let stem = candidate
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".into());
    let ext = candidate
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    for n in 1..1000 {
        candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            break;
        }
    }
    candidate
}

fn is_local_host(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".local")
        || host == "::1"
        || host.starts_with("127.")
        || host.starts_with("10.")
        || host.starts_with("192.168.")
        || (host.starts_with("172.")
            && host
                .split('.')
                .nth(1)
                .and_then(|o| o.parse::<u32>().ok())
                .map(|o| (16..=31).contains(&o))
                .unwrap_or(false))
}

/// HTTPS-first (Helium steal): upgrade http:// navigations to https://,
/// except local/LAN hosts. Fallback: if the site redirects straight back
/// to http within 15s, the http navigation is allowed (no loop).
fn https_upgrade_target(state: &AppState, url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if is_local_host(&host) {
        return None;
    }
    let mut inner = state.inner.lock().unwrap();
    if !inner.settings.https_first {
        return None;
    }
    if let Some(when) = inner.https_upgrades.get(&host) {
        if when.elapsed() < Duration::from_secs(15) {
            return None; // site bounced back to http; allow it
        }
    }
    inner.https_upgrades.insert(host, Instant::now());
    let mut upgraded = parsed.clone();
    upgraded.set_scheme("https").ok()?;
    Some(upgraded.to_string())
}

fn permission_kind_str(kind: &PermissionKind) -> &'static str {
    match kind {
        PermissionKind::Microphone => "microphone",
        PermissionKind::Camera => "camera",
        PermissionKind::Geolocation => "geolocation",
        PermissionKind::Notifications => "notifications",
        PermissionKind::ClipboardRead => "clipboard-read",
        PermissionKind::DisplayCapture => "display-capture",
        PermissionKind::Midi => "midi",
        PermissionKind::Sensors => "sensors",
        PermissionKind::MediaKeySystemAccess => "media-key-system",
        PermissionKind::LocalFonts => "local-fonts",
        PermissionKind::WindowManagement => "window-management",
        PermissionKind::PointerLock => "pointer-lock",
        PermissionKind::AutomaticDownloads => "automatic-downloads",
        PermissionKind::FileSystemAccess => "file-system-access",
        PermissionKind::Autoplay => "autoplay",
        PermissionKind::Other => "other",
        _ => "other",
    }
}

fn build_tab_webview(
    app: &AppHandle,
    state: &Arc<AppState>,
    tab_id: u64,
    label: &str,
    url: &str,
) -> Result<tauri::Webview, String> {
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let (base, width, height) = {
        let inner = state.inner.lock().unwrap();
        let base = chrome_base_height(
            &inner.settings,
            !inner.bookmarks.is_empty(),
            active_url_of(&inner).as_deref(),
            state.app_mode,
        );
        let size = window.inner_size().map_err(|e| e.to_string())?;
        let scale = window.scale_factor().unwrap_or(1.0);
        (
            base,
            size.width as f64 / scale,
            size.height as f64 / scale,
        )
    };
    let parsed: url::Url = url
        .parse()
        .unwrap_or_else(|_| NEW_TAB_URL.parse().expect("static URL"));

    // Handlers capture clones; each updates state then emits a snapshot.
    let nav_state = state.clone();
    let nav_app = app.clone();
    let title_state = state.clone();
    let title_app = app.clone();
    let load_state = state.clone();
    let load_app = app.clone();
    let dl_state = state.clone();
    let dl_app = app.clone();
    let win_state = state.clone();
    let win_app = app.clone();
    let perm_state = state.clone();
    let perm_app = app.clone();

    let mut builder = WebviewBuilder::new(label, WebviewUrl::External(parsed))
        .additional_browser_args(&state.args)
        .browser_extensions_enabled(true)
        .focused(false);
    if let Some(dir) = &state.webview_data_dir {
        builder = builder.data_directory(dir.clone());
    }
    let builder = builder
        .on_navigation(move |url| {
            let url = url.to_string();
            if let Some(target) = https_upgrade_target(&nav_state, &url) {
                // Cancel the http navigation and load the https version.
                let app = nav_app.clone();
                let state = nav_state.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(80));
                    let label = {
                        let inner = state.inner.lock().unwrap();
                        tab_label(&inner, tab_id)
                    };
                    if let Some(label) = label {
                        if let Some(webview) = app.get_webview(&label) {
                            if let Ok(parsed) = target.parse::<url::Url>() {
                                let _ = webview.navigate(parsed);
                            }
                        }
                    }
                });
                return false;
            }
            let is_active = {
                let mut inner = nav_state.inner.lock().unwrap();
                if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                    if url != NEW_TAB_URL {
                        tab.url = url;
                    }
                    tab.loading = true;
                }
                inner.active_id == tab_id
            };
            // Bookmarks-bar mode depends on the active URL; region
            // cache in layout() makes repeat calls flicker-free.
            if is_active {
                layout(&nav_app, &nav_state);
            }
            emit_state(&nav_app, &nav_state);
            true
        })
        .on_permission_request(move |_webview, kind| {
            // Synchronous handler: remembered rules answer immediately.
            // Unknown requests are denied for now and prompt in the chrome
            // strip; "Allow" remembers the rule and reloads so the site
            // re-asks and gets the grant. Never silently allow.
            let kind_str = permission_kind_str(&kind);
            let host = {
                let inner = perm_state.inner.lock().unwrap();
                inner
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)
                    .and_then(|t| host_of(&t.url))
            };
            let Some(host) = host else {
                return PermissionResponse::Deny;
            };
            let decision = perm_state
                .db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT decision FROM permissions WHERE host=?1 AND kind=?2",
                    params![host, kind_str],
                    |r| r.get::<_, String>(0),
                )
                .ok();
            match decision.as_deref() {
                Some("allow") => PermissionResponse::Allow,
                Some("block") => PermissionResponse::Deny,
                _ => {
                    let _ = perm_app.emit(
                        "vayuna://permission-request",
                        serde_json::json!({
                            "host": host,
                            "kind": kind_str,
                            "tabId": tab_id,
                        }),
                    );
                    PermissionResponse::Deny
                }
            }
        })
        .on_document_title_changed(move |_webview, title| {
            {
                let mut inner = title_state.inner.lock().unwrap();
                if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                    if !title.is_empty() {
                        tab.title = title.clone();
                    }
                }
            }
            if title_state.app_mode && !title.is_empty() {
                if let Some(window) = title_app.get_window("main") {
                    let _ = window.set_title(&title);
                }
            }
            persist_session(&title_state);
            emit_state(&title_app, &title_state);
        })
        .on_page_load(move |webview, payload| {
            let url = payload.url().to_string();
            match payload.event() {
                PageLoadEvent::Started => {
                    let mut inner = load_state.inner.lock().unwrap();
                    if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tab.loading = true;
                    }
                }
                PageLoadEvent::Finished => {
                    let (title, scroll) = {
                        let mut inner = load_state.inner.lock().unwrap();
                        if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                            tab.loading = false;
                            if url != NEW_TAB_URL {
                                tab.url = url.clone();
                            }
                            let scroll = if tab.pending_scroll {
                                tab.pending_scroll = false;
                                Some(tab.scroll_y)
                            } else {
                                None
                            };
                            (tab.title.clone(), scroll)
                        } else {
                            (String::new(), None)
                        }
                    };
                    record_history(&load_state, &url, &title);
                    // Per-host zoom wins; otherwise the page-zoom
                    // default. Always set (not only != 1.0) so
                    // lowering the default resets already-open pages.
                    if let Some(host) = host_of(&url) {
                        let factor = {
                            let inner = load_state.inner.lock().unwrap();
                            inner
                                .zoom_cache
                                .get(&host)
                                .copied()
                                .unwrap_or_else(|| default_zoom_factor(&inner.settings))
                        };
                        let _ = webview.set_zoom(factor);
                    }
                    if let Some(y) = scroll {
                        if y > 0.0 {
                            let _ = webview.eval(format!("window.scrollTo(0, {y})"));
                        }
                    }
                    if load_state.adblock_on.load(Ordering::Relaxed) {
                        if let Some(host) = host_of(&url) {
                            let site_disabled = load_state
                                .inner
                                .lock()
                                .unwrap()
                                .adblock_disabled_sites
                                .contains(&host);
                            if !site_disabled {
                                let _ = webview.eval(COSMETIC_AD_HIDE_JS);
                                if host == "youtube.com"
                                    || host.ends_with(".youtube.com")
                                {
                                    let _ = webview.eval(YOUTUBE_AD_SKIP_JS);
                                }
                            }
                        }
                    }
                    persist_session(&load_state);
                    // Final URL may differ from the navigation URL
                    // (redirects): re-evaluate bookmarks-bar mode.
                    if load_state.inner.lock().unwrap().active_id == tab_id {
                        layout(&load_app, &load_state);
                    }
                }
            }
            emit_state(&load_app, &load_state);
        })
        .on_download(move |webview, event| {
            match event {
                DownloadEvent::Requested { url, destination } => {
                    let suggested = destination
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| {
                            url.path_segments()
                                .and_then(|mut s| s.next_back())
                                .filter(|s| !s.is_empty())
                                .unwrap_or("download")
                                .to_string()
                        });
                    let dl_dir = resolved_downloads_dir(&dl_state);
                    let _ = std::fs::create_dir_all(&dl_dir);
                    let path = unique_download_path(&dl_dir, &suggested);
                    let filename = path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or(suggested);
                    *destination = path.clone();
                    let id = {
                        let conn = dl_state.db.lock().unwrap();
                        let _ = conn.execute(
                            "INSERT INTO downloads(url,path,filename,state,started_at)
                             VALUES(?1,?2,?3,'downloading',?4)",
                            params![url.to_string(), path.to_string_lossy(), filename, now_secs()],
                        );
                        conn.last_insert_rowid()
                    };
                    {
                        let mut inner = dl_state.inner.lock().unwrap();
                        inner.downloading_tabs.insert(tab_id);
                        inner.downloads.insert(
                            0,
                            Download {
                                id,
                                url: url.to_string(),
                                path: path.to_string_lossy().to_string(),
                                filename,
                                state: "downloading".into(),
                                started_at: now_secs(),
                                received_bytes: 0,
                                total_bytes: 0,
                            },
                        );
                    }
                    let _ = webview;
                    emit_state(&dl_app, &dl_state);
                    true
                }
                DownloadEvent::Finished { url, path, success } => {
                    dl_state.download_ops.lock().unwrap().remove(&url.to_string());
                    let was_cancelled = {
                        let inner = dl_state.inner.lock().unwrap();
                        inner.downloads.iter().any(|d| {
                            d.url == url.to_string() && d.state == "cancelled"
                        })
                    };
                    let state_str = if was_cancelled {
                        "cancelled"
                    } else if success {
                        "complete"
                    } else {
                        "failed"
                    };
                    {
                        let conn = dl_state.db.lock().unwrap();
                        if let Some(p) = &path {
                            let _ = conn.execute(
                                "UPDATE downloads SET state=?1, path=?2
                                 WHERE id=(SELECT id FROM downloads WHERE url=?3 AND state IN ('downloading','paused','cancelled')
                                           ORDER BY started_at DESC LIMIT 1)",
                                params![state_str, p.to_string_lossy(), url.to_string()],
                            );
                        } else {
                            let _ = conn.execute(
                                "UPDATE downloads SET state=?1
                                 WHERE id=(SELECT id FROM downloads WHERE url=?2 AND state IN ('downloading','paused','cancelled')
                                           ORDER BY started_at DESC LIMIT 1)",
                                params![state_str, url.to_string()],
                            );
                        }
                    }
                    {
                        let mut inner = dl_state.inner.lock().unwrap();
                        inner.downloading_tabs.remove(&tab_id);
                        if let Some(d) = inner.downloads.iter_mut().find(|d| {
                            d.url == url.to_string()
                                && matches!(d.state.as_str(), "downloading" | "paused" | "cancelled")
                        }) {
                            d.state = state_str.into();
                            if let Some(p) = &path {
                                d.path = p.to_string_lossy().to_string();
                            }
                        }
                    }
                    {
                        let inner = dl_state.inner.lock().unwrap();
                        let active = inner.downloads.iter().any(|d| d.state == "downloading");
                        drop(inner);
                        if !active {
                            set_taskbar_progress(&dl_state, 0, 0, false);
                        }
                    }
                    emit_state(&dl_app, &dl_state);
                    true
                }
                _ => true,
            }
        })
        .on_new_window(move |url, _features| {
            // target=_blank / window.open become real Vayuna tabs.
            // App mode has no tab strip: navigate the app window itself.
            let app = win_app.clone();
            let state = win_state.clone();
            let url = url.to_string();
            if state.app_mode {
                std::thread::spawn(move || {
                    if let Some(label) = active_label(&state) {
                        if let Some(webview) = app.get_webview(&label) {
                            if let Ok(parsed) = url.parse::<url::Url>() {
                                let _ = webview.navigate(parsed);
                            }
                        }
                    }
                });
                return tauri::webview::NewWindowResponse::Deny;
            }
            std::thread::spawn(move || {
                let group_id = {
                    let inner = state.inner.lock().unwrap();
                    inner
                        .tabs
                        .iter()
                        .find(|t| t.id == tab_id)
                        .and_then(|t| t.group_id)
                };
                let _ = new_tab_grouped(&app, &state, Some(url), true, group_id);
            });
            tauri::webview::NewWindowResponse::Deny
        });

    // Webview creation must happen on the main thread (WebView2 controller
    // creation is tied to the parent HWND's thread). Commands run on the
    // async runtime, so dispatch and wait with a bound. During setup we are
    // already on the main thread and the event loop is not running yet, so
    // dispatching would deadlock — create directly there.
    let on_main = state
        .main_thread
        .lock()
        .unwrap()
        .map(|id| id == std::thread::current().id())
        .unwrap_or(false);
    if on_main {
        let webview = window
            .add_child(
                builder,
                LogicalPosition::new(0.0, base),
                LogicalSize::new(width, (height - base).max(0.0)),
            )
            .map_err(|e| e.to_string())?;
        hook_com(app, state, &webview, tab_id);
        return Ok(webview);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let window_for_create = window.clone();
    app.run_on_main_thread(move || {
        let result = window_for_create
            .add_child(
                builder,
                LogicalPosition::new(0.0, base),
                LogicalSize::new(width, (height - base).max(0.0)),
            )
            .map_err(|e| e.to_string());
        let _ = tx.send(result);
    })
    .map_err(|e| e.to_string())?;
    let webview = rx
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "webview creation timed out".to_string())??;

    hook_com(app, state, &webview, tab_id);
    Ok(webview)
}

/// Capture scroll position before a tab is hidden/discarded (best effort).
fn capture_scroll(app: &AppHandle, state: &Arc<AppState>, tab_id: u64) {
    let label = {
        let inner = state.inner.lock().unwrap();
        tab_label(&inner, tab_id)
    };
    if let Some(label) = label {
        if let Some(webview) = app.get_webview(&label) {
            let state = state.clone();
            let _ = webview.eval_with_callback("window.scrollY", move |result| {
                if let Ok(y) = result.trim().trim_matches('"').parse::<f64>() {
                    let mut inner = state.inner.lock().unwrap();
                    if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tab.scroll_y = y;
                    }
                }
            });
        }
    }
}

/// Discard a loaded tab: close its webview, keep url/title/scroll.
/// Caller must ensure the tab is not active/pinned/audio/downloading.
fn discard_tab(app: &AppHandle, state: &Arc<AppState>, tab_id: u64) {
    capture_scroll(app, state, tab_id);
    let label = {
        let mut inner = state.inner.lock().unwrap();
        if inner
            .split
            .map(|(l, r)| l == tab_id || r == tab_id)
            .unwrap_or(false)
        {
            inner.split = None;
        }
        if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.state = TabState::Cold;
            tab.loading = false;
            tab.audio = false;
            tab.pending_scroll = true;
            tab.label.take()
        } else {
            None
        }
    };
    if let Some(label) = label {
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.close();
        }
    }
}

/// Enforce the loaded-tab cap by discarding least-recently-active
/// discardable tabs. Pinned/audio/downloading/active are exempt; if every
/// loaded tab is exempt the cap is exceeded rather than breaking a tab.
fn enforce_lru(app: &AppHandle, state: &Arc<AppState>) {
    loop {
        let victim = {
            let inner = state.inner.lock().unwrap();
            let loaded: Vec<&Tab> = inner
                .tabs
                .iter()
                .filter(|t| t.label.is_some())
                .collect();
            if loaded.len() <= inner.settings.max_loaded_tabs.max(1) {
                None
            } else {
                loaded
                    .iter()
                    .filter(|t| {
                        t.id != inner.active_id
                            && !inner
                                .split
                                .map(|(l, r)| l == t.id || r == t.id)
                                .unwrap_or(false)
                            && !t.pinned
                            && !t.audio
                            && !inner.downloading_tabs.contains(&t.id)
                            && !host_of(&t.url)
                                .map(|h| inner.never_sleep.contains(&h))
                                .unwrap_or(false)
                    })
                    .min_by_key(|t| t.last_active)
                    .map(|t| t.id)
            }
        };
        match victim {
            Some(id) => discard_tab(app, state, id),
            None => break,
        }
    }
}

/// Activate a tab, creating/resuming its webview as needed. This is the
/// single owner of visibility/memory transitions: the previously active
/// tab goes Hidden+LOW, the new active tab is always shown, resumed and
/// NORMAL before this returns.
fn activate_tab_internal(
    app: &AppHandle,
    state: &Arc<AppState>,
    tab_id: u64,
) -> Result<(), String> {
    // Extension popups close on tab switch (Chrome behaviour). The
    // frontend frame clears via the ext-popup-closed event.
    if state.inner.lock().unwrap().ext_popup.is_some()
        && state.inner.lock().unwrap().active_id != tab_id
    {
        close_ext_popup(app, state);
    }
    let (previous_id, needs_create, url, label, replaced_pane) = {
        let mut inner = state.inner.lock().unwrap();
        if !inner.tabs.iter().any(|t| t.id == tab_id) {
            return Err("tab not found".into());
        }
        let previous_id = inner.active_id;
        // Split view: activating a tab outside the pair replaces the
        // focused pane; the replaced tab is hidden+trimmed below.
        let mut replaced_pane = None;
        let activating_internal = inner
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| is_internal_url(&t.url))
            .unwrap_or(false);
        if activating_internal {
            inner.split = None;
        }
        if let Some((l, r)) = inner.split {
            if tab_id != l && tab_id != r {
                if previous_id == l {
                    inner.split = Some((tab_id, r));
                    replaced_pane = Some(l);
                } else {
                    inner.split = Some((l, tab_id));
                    replaced_pane = Some(r);
                }
            }
        }
        inner.active_id = tab_id;
        inner.mru.retain(|id| *id != tab_id);
        inner.mru.insert(0, tab_id);
        inner.serial += 1;
        let serial = inner.serial;
        let tab = inner.tabs.iter_mut().find(|t| t.id == tab_id).unwrap();
        tab.last_active = Instant::now();
        // Internal pages (vayuna://settings etc.) render in the chrome
        // overlay and never get a content webview.
        let internal = is_internal_url(&tab.url);
        let needs_create = tab.label.is_none() && !internal;
        if needs_create {
            tab.label = Some(format!("tab-{}-{}", tab_id, serial));
            tab.pending_scroll = true;
        }
        let label = tab.label.clone().unwrap_or_default();
        let url = tab.url.clone();
        tab.state = TabState::Live;
        (previous_id, needs_create, url, label, replaced_pane)
    };
    if let Some(replaced) = replaced_pane {
        if replaced != tab_id {
            capture_scroll(app, state, replaced);
            let replaced_label = {
                let mut inner = state.inner.lock().unwrap();
                if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == replaced) {
                    if tab.label.is_some() {
                        tab.state = TabState::Hidden;
                    }
                }
                tab_label(&inner, replaced)
            };
            if let Some(replaced_label) = replaced_label {
                if let Some(wv) = app.get_webview(&replaced_label) {
                    com_set_memory_target(&wv, true);
                    com_set_visible(&wv, false);
                    let _ = wv.hide();
                }
            }
        }
    }

    if previous_id != tab_id {
        capture_scroll(app, state, previous_id);
        let prev_label = {
            let mut inner = state.inner.lock().unwrap();
            let in_split = inner
                .split
                .map(|(l, r)| l == previous_id || r == previous_id)
                .unwrap_or(false);
            if in_split {
                None // split partner stays visible + NORMAL
            } else if let Some(prev) = inner.tabs.iter_mut().find(|t| t.id == previous_id) {
                if prev.label.is_some() {
                    prev.state = TabState::Hidden;
                }
                prev.label.clone()
            } else {
                None
            }
        };
        if let Some(prev_label) = prev_label {
            if let Some(webview) = app.get_webview(&prev_label) {
                com_set_memory_target(&webview, true);
                com_set_visible(&webview, false);
                let _ = webview.hide();
            }
        }
    }

    if needs_create {
        match build_tab_webview(app, state, tab_id, &label, &url) {
            Ok(_) => {}
            Err(e) => {
                let mut inner = state.inner.lock().unwrap();
                if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.label = None;
                    tab.state = TabState::Cold;
                }
                return Err(e);
            }
        }
    }

    // Invariant: active tab visible + resumed + NORMAL memory.
    if let Some(webview) = app.get_webview(&label) {
        com_resume(&webview);
        com_set_memory_target(&webview, false);
        com_set_visible(&webview, true);
        let _ = webview.show();
    }
    layout(app, state);
    raise_chrome(state);
    enforce_lru(app, state);
    persist_session(state);
    emit_state(app, state);
    Ok(())
}

fn new_tab_internal(
    app: &AppHandle,
    state: &Arc<AppState>,
    url: Option<String>,
    activate: bool,
) -> Result<u64, String> {
    new_tab_grouped(app, state, url, activate, None)
}

fn new_tab_grouped(
    app: &AppHandle,
    state: &Arc<AppState>,
    url: Option<String>,
    activate: bool,
    group_id: Option<u64>,
) -> Result<u64, String> {
    let url = url.unwrap_or_else(|| NEW_TAB_URL.to_string());
    // One tab per internal page (chrome://settings behaviour): focus it.
    if is_internal_url(&url) {
        let existing = {
            let inner = state.inner.lock().unwrap();
            inner.tabs.iter().find(|t| t.url == url).map(|t| t.id)
        };
        if let Some(id) = existing {
            if activate {
                activate_tab_internal(app, state, id)?;
            }
            return Ok(id);
        }
    }
    let tab_id = {
        let mut inner = state.inner.lock().unwrap();
        let id = inner.next_tab_id;
        inner.next_tab_id += 1;
        let title = if url == NEW_TAB_URL {
            "New tab".to_string()
        } else if let Some(t) = internal_title(&url) {
            t.to_string()
        } else {
            host_of(&url).unwrap_or_else(|| url.clone())
        };
        inner.tabs.push(Tab {
            id,
            label: None,
            url,
            title,
            pinned: false,
            group_id,
            state: TabState::Cold,
            loading: false,
            audio: false,
            muted: false,
            scroll_y: 0.0,
            last_active: Instant::now(),
            pending_scroll: false,
        });
        id
    };
    if activate {
        activate_tab_internal(app, state, tab_id)?;
    } else {
        persist_session(state);
        emit_state(app, state);
    }
    Ok(tab_id)
}

fn close_tab_internal(app: &AppHandle, state: &Arc<AppState>, tab_id: u64) -> Result<(), String> {
    close_tab_internal_inner(app, state, tab_id, true)
}

fn close_tab_internal_inner(
    app: &AppHandle,
    state: &Arc<AppState>,
    tab_id: u64,
    record_closed: bool,
) -> Result<(), String> {
    let (label, was_active, next_active) = {
        let mut inner = state.inner.lock().unwrap();
        let Some(index) = inner.tabs.iter().position(|t| t.id == tab_id) else {
            return Err("tab not found".into());
        };
        let tab = inner.tabs.remove(index);
        if inner
            .split
            .map(|(l, r)| l == tab_id || r == tab_id)
            .unwrap_or(false)
        {
            inner.split = None;
        }
        inner.mru.retain(|id| *id != tab_id);
        if record_closed {
            inner
                .closed
                .push((tab.url.clone(), tab.title.clone(), tab.pinned));
            if inner.closed.len() > 25 {
                inner.closed.remove(0);
            }
        }
        let was_active = inner.active_id == tab_id;
        let next_active = if was_active {
            // Prefer the tab that slid into this slot, else the previous.
            inner
                .tabs
                .get(index)
                .or_else(|| inner.tabs.last())
                .map(|t| t.id)
        } else {
            None
        };
        (tab.label, was_active, next_active)
    };
    if let Some(label) = label {
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.close();
        }
    }
    if was_active {
        match next_active {
            Some(id) => activate_tab_internal(app, state, id)?,
            None => {
                // Closing the last tab opens a fresh new-tab page.
                new_tab_internal(app, state, None, true)?;
            }
        }
    } else {
        persist_session(state);
        emit_state(app, state);
    }
    Ok(())
}

/// Background memory-saver sweep: suspend idle hidden tabs, discard
/// long-idle ones. Exemptions: active, pinned (discard only), audio,
/// downloading. Runs every 20s; timings come from settings (0 = never).
fn spawn_sweeper(app: AppHandle, state: Arc<AppState>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(20));
        vault_check_autolock(&state);
        let (to_suspend, to_discard) = {
            let inner = state.inner.lock().unwrap();
            let mut suspend = Vec::new();
            let mut discard = Vec::new();
            if inner.settings.suspend_mins == 0 && inner.settings.discard_mins == 0 {
                (suspend, discard) // memory saver off: skip the scan
            } else {
            for tab in &inner.tabs {
                if tab.id == inner.active_id || tab.label.is_none() {
                    continue;
                }
                if inner
                    .split
                    .map(|(l, r)| l == tab.id || r == tab.id)
                    .unwrap_or(false)
                {
                    continue; // both split panes stay Live
                }
                if tab.audio || inner.downloading_tabs.contains(&tab.id) {
                    continue;
                }
                // Skip the URL parse entirely when no never-sleep
                // sites are configured (the common case).
                if !inner.never_sleep.is_empty()
                    && host_of(&tab.url)
                        .map(|h| inner.never_sleep.contains(&h))
                        .unwrap_or(false)
                {
                    continue;
                }
                let idle_mins = tab.last_active.elapsed().as_secs() / 60;
                if inner.settings.discard_mins > 0
                    && idle_mins >= inner.settings.discard_mins
                    && !tab.pinned
                {
                    discard.push(tab.id);
                } else if inner.settings.suspend_mins > 0
                    && idle_mins >= inner.settings.suspend_mins
                    && tab.state == TabState::Hidden
                {
                    suspend.push(tab.id);
                }
            }
            (suspend, discard)
            }
        };
        let mut changed = false;
        for id in to_suspend {
            let label = {
                let mut inner = state.inner.lock().unwrap();
                if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == id) {
                    if tab.state == TabState::Hidden {
                        tab.state = TabState::Suspended;
                        changed = true;
                    }
                    tab.label.clone()
                } else {
                    None
                }
            };
            if let Some(label) = label {
                if let Some(webview) = app.get_webview(&label) {
                    com_set_visible(&webview, false);
                    let _ = webview.hide();
                    com_try_suspend(&webview);
                }
            }
        }
        for id in to_discard {
            discard_tab(&app, &state, id);
            changed = true;
        }
        if changed {
            persist_session(&state);
            emit_state(&app, &state);
        }
    });
}

// ---------------------------------------------------------------------------
// Extensions (Phase 2 batch A)
//
// Model: Vayuna's SQLite list is what the user installed; the WebView2
// PROFILE is what actually runs (AddBrowserExtension persists there across
// sessions). `sync_extensions` mirrors the list onto the profile: enabled
// extensions missing from the profile are added, known extensions get
// Enable(enabled) to match, unknown non-built-in profile extensions are
// removed (stale leftovers). Sync runs at startup via the chrome webview
// BEFORE the first content tab is created, and after every
// install/enable/disable/remove — never during tab creation, because
// AddBrowserExtension cancels in-flight navigations profile-wide.
//
// Honest limits: WebView2 supports a Microsoft-controlled MV3 subset.
// MV2 extensions (full uBlock Origin etc.) generally will NOT load, and
// there is no Chrome Web Store install yet. Toolbar pinning + popups
// (Chunk C) are Vayuna-side: pinned icons in the chrome toolbar open
// the manifest popup page (chrome-extension://<runtime-id>/<popup>) in
// a child webview sharing the profile, so extension APIs should work
// exactly as far as WebView2's MV3 subset allows. If that scheme does
// not load, the popup falls back to the popup file on disk and says so
// (chrome.* APIs will not work in that fallback). Failures are
// recorded in last_error and shown in the Extensions panel.
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionsReport {
    extensions: Vec<ExtensionInfo>,
    errors: Vec<String>,
}

fn extensions_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("extensions")
}

fn record_extension_error(app: &AppHandle, state: &Arc<AppState>, ext_id: Option<&str>, msg: String) {
    if let Some(id) = ext_id {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute(
            "UPDATE extensions SET last_error=?1 WHERE id=?2",
            params![msg, id],
        );
    }
    {
        let mut inner = state.inner.lock().unwrap();
        inner.extension_errors.push(msg.clone());
        if inner.extension_errors.len() > 20 {
            inner.extension_errors.remove(0);
        }
    }
    let _ = app.emit("vayuna://extension-error", msg);
}

fn load_extensions(conn: &Connection) -> Vec<ExtensionInfo> {
    load_extensions_inner(conn, true)
}

/// enrich=false skips manifest/icon reads (profile sync only needs
/// id/path/enabled; it runs at startup and on every toggle).
fn load_extensions_inner(conn: &Connection, enrich: bool) -> Vec<ExtensionInfo> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,name,version,manifest_version,path,enabled,last_error,pinned
         FROM extensions ORDER BY installed_at",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(ExtensionInfo {
                id: r.get(0)?,
                name: r.get(1)?,
                version: r.get(2)?,
                manifest_version: r.get::<_, i64>(3)? as u32,
                path: r.get(4)?,
                enabled: r.get::<_, i64>(5)? != 0,
                last_error: r.get(6)?,
                pinned: r.get::<_, i64>(7).unwrap_or(0) != 0,
                has_popup: false,
                has_options: false,
                icon_data_url: None,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    if enrich {
        for ext in &mut out {
            let dir = PathBuf::from(&ext.path);
            if let Some(manifest) = read_manifest_json(&dir) {
                ext.has_popup = manifest_popup_path(&manifest).is_some();
                ext.has_options = manifest_options_path(&manifest).is_some();
                ext.icon_data_url = manifest_icon_data_url(&dir, &manifest);
            }
        }
    }
    out
}

fn read_manifest_json(dir: &std::path::Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(dir.join("manifest.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// action.default_popup (MV3) / browser_action / page_action (MV2).
fn manifest_popup_path(manifest: &serde_json::Value) -> Option<String> {
    for key in ["action", "browser_action", "page_action"] {
        if let Some(p) = manifest
            .get(key)
            .and_then(|a| a.get("default_popup"))
            .and_then(|v| v.as_str())
        {
            let p = p.trim().trim_start_matches('/');
            if !p.is_empty() {
                return Some(p.to_string());
            }
        }
    }
    None
}

fn manifest_options_path(manifest: &serde_json::Value) -> Option<String> {
    let p = manifest
        .get("options_page")
        .and_then(|v| v.as_str())
        .or_else(|| {
            manifest
                .get("options_ui")
                .and_then(|o| o.get("page"))
                .and_then(|v| v.as_str())
        })?;
    let p = p.trim().trim_start_matches('/');
    if p.is_empty() {
        None
    } else {
        Some(p.to_string())
    }
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Manifest icon as a data URL for the toolbar/dropdown. Prefers
/// action.default_icon, then icons; picks the size closest to 32px.
/// Capped at 64 KiB so list_extensions stays light; None = letter tile.
fn manifest_icon_data_url(
    dir: &std::path::Path,
    manifest: &serde_json::Value,
) -> Option<String> {
    fn pick(value: &serde_json::Value) -> Option<String> {
        if let Some(p) = value.as_str() {
            return Some(p.to_string());
        }
        let obj = value.as_object()?;
        let mut sizes: Vec<(u32, String)> = obj
            .iter()
            .filter_map(|(k, v)| Some((k.parse::<u32>().ok()?, v.as_str()?.to_string())))
            .collect();
        sizes.sort_by_key(|(size, _)| (*size as i64 - 32).abs());
        sizes.into_iter().next().map(|(_, p)| p)
    }
    let rel = manifest
        .get("action")
        .and_then(|a| a.get("default_icon"))
        .and_then(pick)
        .or_else(|| {
            manifest
                .get("browser_action")
                .and_then(|a| a.get("default_icon"))
                .and_then(pick)
        })
        .or_else(|| manifest.get("icons").and_then(pick))?;
    // No traversal outside the extension folder.
    if rel.split(['/', '\\']).any(|part| part == "..") {
        return None;
    }
    let path = dir.join(rel.trim_start_matches('/'));
    let bytes = std::fs::read(&path).ok()?;
    if bytes.is_empty() || bytes.len() > 64 * 1024 {
        return None;
    }
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        _ => return None,
    };
    Some(format!("data:{mime};base64,{}", base64_encode(&bytes)))
}

/// Chromium derives an unpacked extension's runtime id from its absolute
/// path: SHA-256 of the UTF-16LE path, first 16 bytes, hex digits mapped
/// 0-f -> a-p. Needed to match profile extensions to our list.
/// Minimal base64 decoder (manifest "key" is standard base64 DER).
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::new();
    for c in input.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out = Vec::new();
    for chunk in vals.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let n = chunk.iter().fold(0u32, |acc, &v| (acc << 6) | v as u32)
            << (6 * (4 - chunk.len()));
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// Runtime id Chromium will assign an extension folder. If the manifest
/// carries a "key" (all Web Store / .crx-derived extensions, including
/// uBlock Origin Lite), the id derives from that public key, NOT the
/// path. Matching by path alone made sync treat such extensions as
/// unknown leftovers and remove them. Fall back to the path hash for
/// plain unpacked folders without a key.
fn chromium_extension_id(dir: &std::path::Path) -> String {
    if let Ok(raw) = std::fs::read_to_string(dir.join("manifest.json")) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(key) = json.get("key").and_then(|v| v.as_str()) {
                if let Some(der) = base64_decode(key) {
                    use sha2::{Digest, Sha256};
                    let hash = Sha256::digest(&der);
                    return hash[..16]
                        .iter()
                        .flat_map(|b| [(b'a' + (b >> 4)) as char, (b'a' + (b & 0x0f)) as char])
                        .collect();
                }
            }
        }
    }
    chromium_unpacked_id(dir)
}

fn chromium_unpacked_id(abs_path: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    let mut bytes = Vec::new();
    for u in abs_path.to_string_lossy().encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let hash = Sha256::digest(&bytes);
    hash[..16]
        .iter()
        .flat_map(|b| [(b'a' + (b >> 4)) as char, (b'a' + (b & 0x0f)) as char])
        .collect()
}

fn slugify(name: &str) -> String {
    let slug: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "extension".into()
    } else {
        slug.chars().take(40).collect()
    }
}

/// Parse manifest.json in `dir`; returns (name, version, manifest_version).
fn parse_manifest(dir: &std::path::Path) -> Result<(String, String, u32), String> {
    let raw = std::fs::read_to_string(dir.join("manifest.json"))
        .map_err(|e| format!("no readable manifest.json in {}: {e}", dir.display()))?;
    let json: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("manifest.json is not valid JSON: {e}"))?;
    let mv = json
        .get("manifest_version")
        .and_then(|v| v.as_u64())
        .unwrap_or(2) as u32;
    let version = json
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("0")
        .to_string();
    let mut name = json
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Unnamed extension")
        .to_string();
    // Resolve __MSG_key__ names from _locales/<default_locale>/messages.json.
    if name.starts_with("__MSG_") && name.ends_with("__") {
        let key = name.trim_start_matches("__MSG_").trim_end_matches("__");
        let locale = json
            .get("default_locale")
            .and_then(|v| v.as_str())
            .unwrap_or("en");
        for loc in [locale, "en"] {
            let path = dir.join("_locales").join(loc).join("messages.json");
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(msgs) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(msg) = msgs
                        .get(key)
                        .and_then(|m| m.get("message"))
                        .and_then(|m| m.as_str())
                    {
                        name = msg.to_string();
                        break;
                    }
                }
            }
        }
    }
    Ok((name, version, mv))
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ft.is_file() {
            std::fs::copy(&from, &to).map_err(|e| e.to_string())?;
        }
        // Symlinks are skipped deliberately: WebView2 rejects reparse
        // points in extension folders anyway.
    }
    Ok(())
}

/// Extract a .zip or .crx (zip payload after the Cr24 header) into `dst`,
/// with path-traversal and size guards.
fn extract_archive(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    let bytes = std::fs::read(src).map_err(|e| format!("cannot read {}: {e}", src.display()))?;
    let zip_bytes: &[u8] = if bytes.starts_with(b"Cr24") {
        if bytes.len() < 16 {
            return Err("truncated .crx header".into());
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let offset = match version {
            3 => {
                let header_len =
                    u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
                12 + header_len
            }
            2 => {
                let pubkey_len =
                    u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
                let sig_len =
                    u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
                16 + pubkey_len + sig_len
            }
            _ => return Err(format!("unsupported .crx version {version}")),
        };
        bytes
            .get(offset..)
            .ok_or_else(|| "truncated .crx payload".to_string())?
    } else {
        &bytes
    };
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes.to_vec()))
        .map_err(|e| format!("not a readable zip/crx archive: {e}"))?;
    if archive.len() > 10000 {
        return Err("archive has too many files".into());
    }
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    let mut total: u64 = 0;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = file.enclosed_name() else {
            continue; // traversal / absolute path entry: skip
        };
        total += file.size();
        if total > 200 * 1024 * 1024 {
            return Err("archive expands beyond 200 MB".into());
        }
        let out = dst.join(rel);
        if file.is_dir() {
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        } else {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut writer = std::fs::File::create(&out).map_err(|e| e.to_string())?;
            std::io::copy(&mut file, &mut writer).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Find the folder containing manifest.json: `dir` itself, or a single
/// nested folder (common in zipped extensions).
fn find_manifest_dir(dir: &std::path::Path) -> Option<PathBuf> {
    if dir.join("manifest.json").exists() {
        return Some(dir.to_path_buf());
    }
    let mut found = None;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join("manifest.json").exists() {
                if found.is_some() {
                    return None; // ambiguous
                }
                found = Some(path);
            }
        }
    }
    found
}

#[tauri::command]
async fn install_extension(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<ExtensionInfo, String> {
    let src = PathBuf::from(path.trim().trim_matches('"'));
    if !src.exists() {
        return Err(format!("path does not exist: {}", src.display()));
    }
    // Stage into a temp folder first so a bad archive never half-installs.
    let staging = extensions_dir(&state).join(".staging");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;

    let staged_root = if src.is_dir() {
        let inner = staging.join("unpacked");
        copy_dir_recursive(&src, &inner)?;
        inner
    } else {
        let inner = staging.join("archive");
        extract_archive(&src, &inner)?;
        inner
    };
    let manifest_dir = find_manifest_dir(&staged_root).ok_or_else(|| {
        "no manifest.json found (folder or archive must contain an unpacked extension)"
            .to_string()
    })?;
    let (name, version, mv) = parse_manifest(&manifest_dir)?;

    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(src.to_string_lossy().as_bytes());
    let id = format!(
        "{}-{}",
        slugify(&name),
        hash[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let dest = extensions_dir(&state).join(&id);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(extensions_dir(&state)).map_err(|e| e.to_string())?;
    // Move staged manifest dir into place (copy+delete: staging may be on
    // the same volume, but copy is safe either way).
    copy_dir_recursive(&manifest_dir, &dest)?;
    let _ = std::fs::remove_dir_all(&staging);

    let note = if mv == 2 {
        "Manifest V2: WebView2 only supports an MV3 subset, this extension may not load. For ad blocking use uBlock Origin Lite (MV3) instead."
            .to_string()
    } else if name.to_ascii_lowercase().contains("ublock") {
        "MV3 declarativeNetRequest extension: rules apply at network level once profile sync completes; reload open pages."
            .to_string()
    } else {
        String::new()
    };
    {
        let conn = state.db.lock().unwrap();
        conn.execute(
            "INSERT INTO extensions(id,name,version,manifest_version,path,enabled,installed_at,last_error)
             VALUES(?1,?2,?3,?4,?5,1,?6,?7)
             ON CONFLICT(id) DO UPDATE SET name=?2, version=?3, manifest_version=?4,
               path=?5, enabled=1, last_error=?7",
            params![
                id,
                name,
                version,
                mv as i64,
                dest.to_string_lossy(),
                now_secs(),
                note
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    sync_extensions(&app, &state);
    emit_state(&app, &state);
    let manifest = read_manifest_json(&dest);
    Ok(ExtensionInfo {
        id,
        name,
        version,
        manifest_version: mv,
        path: dest.to_string_lossy().to_string(),
        enabled: true,
        last_error: note,
        pinned: false,
        has_popup: manifest
            .as_ref()
            .map(|m| manifest_popup_path(m).is_some())
            .unwrap_or(false),
        has_options: manifest
            .as_ref()
            .map(|m| manifest_options_path(m).is_some())
            .unwrap_or(false),
        icon_data_url: manifest
            .as_ref()
            .and_then(|m| manifest_icon_data_url(&dest, m)),
    })
}

#[tauri::command]
fn list_extensions(state: State<'_, Arc<AppState>>) -> ExtensionsReport {
    let extensions = {
        let conn = state.db.lock().unwrap();
        load_extensions(&conn)
    };
    let errors = state.inner.lock().unwrap().extension_errors.clone();
    ExtensionsReport { extensions, errors }
}

#[tauri::command]
fn set_extension_enabled(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    {
        let conn = state.db.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE extensions SET enabled=?1 WHERE id=?2",
                params![enabled as i64, id],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("extension not found".into());
        }
    }
    if !enabled
        && state
            .inner
            .lock()
            .unwrap()
            .ext_popup
            .as_ref()
            .map(|p| p.ext_id == id)
            .unwrap_or(false)
    {
        close_ext_popup(&app, &state);
        layout(&app, &state);
    }
    sync_extensions(&app, &state);
    Ok(())
}

#[tauri::command]
fn remove_extension(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<(), String> {
    let path = {
        let conn = state.db.lock().unwrap();
        let path = conn
            .query_row("SELECT path FROM extensions WHERE id=?1", params![id], |r| {
                r.get::<_, String>(0)
            })
            .map_err(|_| "extension not found".to_string())?;
        conn.execute("DELETE FROM extensions WHERE id=?1", params![id])
            .map_err(|e| e.to_string())?;
        path
    };
    if state
        .inner
        .lock()
        .unwrap()
        .ext_popup
        .as_ref()
        .map(|p| p.ext_id == id)
        .unwrap_or(false)
    {
        close_ext_popup(&app, &state);
        layout(&app, &state);
    }
    // Profile removal happens in sync (now-unknown extension). Delete the
    // folder after a delay so the async profile remove isn't racing it.
    sync_extensions(&app, &state);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&path);
    });
    Ok(())
}

#[tauri::command]
fn set_extension_pinned(
    state: State<'_, Arc<AppState>>,
    id: String,
    pinned: bool,
) -> Result<(), String> {
    let conn = state.db.lock().unwrap();
    let changed = conn
        .execute(
            "UPDATE extensions SET pinned=?1 WHERE id=?2",
            params![pinned as i64, id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("extension not found".into());
    }
    Ok(())
}

fn find_extension(state: &AppState, id: &str) -> Result<ExtensionInfo, String> {
    let conn = state.db.lock().unwrap();
    load_extensions_inner(&conn, false)
        .into_iter()
        .find(|e| e.id == id)
        .ok_or_else(|| "extension not found".to_string())
}

/// Esc inside the popup closes it (via the chrome shortcut handler,
/// which closes the popup before anything else). Windows COM hook,
/// same pattern as content webviews.
#[cfg(windows)]
fn hook_ext_popup_com(app: &AppHandle, webview: &tauri::Webview) {
    let app = app.clone();
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::*;
        use webview2_com::AcceleratorKeyPressedEventHandler;
        let handler = AcceleratorKeyPressedEventHandler::create(Box::new(
            move |_sender, args| {
                if let Some(args) = args {
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN;
                    let _ = args.KeyEventKind(&mut kind);
                    if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN {
                        let mut vk = 0u32;
                        let _ = args.VirtualKey(&mut vk);
                        if vk == 0x1B {
                            let _ = args.SetHandled(true);
                            let _ = app.emit_to(CHROME_LABEL, "vayuna://shortcut", "esc");
                        }
                    }
                }
                Ok(())
            },
        ));
        let mut token: i64 = 0;
        let _ = w
            .controller()
            .add_AcceleratorKeyPressed(&handler, &mut token);
    });
}
#[cfg(not(windows))]
fn hook_ext_popup_com(_app: &AppHandle, _webview: &tauri::Webview) {}

/// Open (or toggle-close) an extension's toolbar popup.
///
/// Mechanism: a child webview of the main window, sharing the profile
/// user-data folder + identical browser args + browser extensions
/// enabled, navigated to chrome-extension://<runtime-id>/<popup>.
/// The runtime id is the manifest-key-derived id when a key exists
/// (uBlock Origin Lite etc.), else the path-derived unpacked id —
/// the same chromium_extension_id() profile sync matches on. The
/// frontend reveals a shaped chrome-overlay frame of exactly the
/// popup rect (+4px border); layout() positions this webview inside
/// it and raises it above the chrome. Close paths: re-click, Esc,
/// page click (content-focus), chrome click outside, tab switch /
/// navigation (Rust closes + notifies the frontend frame).
///
/// Returns "popup" | "closed" | "options" | "extensions" so the
/// frontend can frame the popup, or open the extensions page for
/// extensions with neither popup nor options page.
#[tauri::command]
async fn open_extension_popup(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
    x: f64,
) -> Result<String, String> {
    // Re-click on the open popup's icon closes it (Chrome behaviour).
    let already_open = state
        .inner
        .lock()
        .unwrap()
        .ext_popup
        .as_ref()
        .map(|p| p.ext_id == id)
        .unwrap_or(false);
    if already_open {
        close_ext_popup(&app, &state);
        layout(&app, &state);
        return Ok("closed".into());
    }
    let ext = find_extension(&state, &id)?;
    if !ext.enabled {
        return Err(format!("{} is disabled — enable it first", ext.name));
    }
    let dir = PathBuf::from(&ext.path);
    let manifest = read_manifest_json(&dir)
        .ok_or_else(|| format!("{}: manifest.json unreadable", ext.name))?;
    let runtime_id = chromium_extension_id(&dir);
    let Some(popup_rel) = manifest_popup_path(&manifest) else {
        // No popup: options page in a tab, else the extensions page.
        if let Some(options_rel) = manifest_options_path(&manifest) {
            close_ext_popup(&app, &state);
            new_tab_internal(
                &app,
                &state,
                Some(format!("chrome-extension://{runtime_id}/{options_rel}")),
                true,
            )?;
            return Ok("options".into());
        }
        return Ok("extensions".into());
    };

    close_ext_popup(&app, &state);
    let popup_url = format!("chrome-extension://{runtime_id}/{popup_rel}");
    let parsed: url::Url = popup_url
        .parse()
        .map_err(|e| format!("bad popup URL {popup_url}: {e}"))?;
    let label = {
        let mut inner = state.inner.lock().unwrap();
        inner.serial += 1;
        format!("{EXT_POPUP_LABEL}-{}", inner.serial)
    };
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let (base, win_w, win_h) = {
        let inner = state.inner.lock().unwrap();
        let size = window.inner_size().map_err(|e| e.to_string())?;
        let scale = window.scale_factor().unwrap_or(1.0);
        (
            chrome_base_height(
                &inner.settings,
                !inner.bookmarks.is_empty(),
                active_url_of(&inner).as_deref(),
                state.app_mode,
            ),
            size.width as f64 / scale,
            size.height as f64 / scale,
        )
    };
    let x = x.clamp(4.0, (win_w - EXT_POPUP_W - 4.0).max(4.0));
    let h = EXT_POPUP_H.min((win_h - base - 12.0).max(120.0));

    let nav_app = app.clone();
    let nav_state = (*state).clone();
    let nav_runtime = runtime_id.clone();
    let win_app = app.clone();
    let win_state = (*state).clone();
    let mut builder = WebviewBuilder::new(&label, WebviewUrl::External(parsed))
        .additional_browser_args(&state.args)
        .browser_extensions_enabled(true)
        .focused(true);
    if let Some(data_dir) = &state.webview_data_dir {
        builder = builder.data_directory(data_dir.clone());
    }
    let builder = builder
        .on_navigation(move |url| {
            let url = url.to_string();
            // The extension's own pages stay in the popup; web links
            // open as tabs and close the popup (Chrome behaviour).
            if url.starts_with(&format!("chrome-extension://{nav_runtime}/"))
                || url == "about:blank"
                || url.starts_with("file://")
            {
                return true;
            }
            if url.starts_with("https://") || url.starts_with("http://") {
                let app = nav_app.clone();
                let state = nav_state.clone();
                std::thread::spawn(move || {
                    close_ext_popup(&app, &state);
                    let _ = new_tab_internal(&app, &state, Some(url), true);
                    layout(&app, &state);
                });
            }
            false
        })
        .on_new_window(move |url, _features| {
            let app = win_app.clone();
            let state = win_state.clone();
            let url = url.to_string();
            std::thread::spawn(move || {
                close_ext_popup(&app, &state);
                let _ = new_tab_internal(&app, &state, Some(url), true);
                layout(&app, &state);
            });
            tauri::webview::NewWindowResponse::Deny
        });

    let on_main = state
        .main_thread
        .lock()
        .unwrap()
        .map(|tid| tid == std::thread::current().id())
        .unwrap_or(false);
    let webview = if on_main {
        window
            .add_child(
                builder,
                LogicalPosition::new(x, base + 4.0),
                LogicalSize::new(EXT_POPUP_W, h),
            )
            .map_err(|e| e.to_string())?
    } else {
        let (tx, rx) = std::sync::mpsc::channel();
        let window_for_create = window.clone();
        app.run_on_main_thread(move || {
            let result = window_for_create
                .add_child(
                    builder,
                    LogicalPosition::new(x, base + 4.0),
                    LogicalSize::new(EXT_POPUP_W, h),
                )
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        })
        .map_err(|e| e.to_string())?;
        rx.recv_timeout(Duration::from_secs(15))
            .map_err(|_| "popup creation timed out".to_string())??
    };
    hook_ext_popup_com(&app, &webview);
    // Remember the popup HWND so layout() can raise it above chrome.
    #[cfg(windows)]
    {
        let state_hwnd = (*state).clone();
        let _ = webview.with_webview(move |w| unsafe {
            let mut hwnd = windows::Win32::Foundation::HWND::default();
            if w.controller()
                .ParentWindow(&mut hwnd as *mut _ as *mut _)
                .is_ok()
            {
                state_hwnd.inner.lock().unwrap().ext_popup_hwnd = hwnd.0 as isize;
            }
            // Raise now: layout() may already have run (and raised
            // chrome over the popup) before this callback landed.
            raise_ext_popup(&state_hwnd);
        });
    }
    {
        let mut inner = state.inner.lock().unwrap();
        inner.ext_popup = Some(ExtPopup {
            ext_id: id.clone(),
            x,
            label: label.clone(),
        });
        inner.last_layout_key = None;
    }
    layout(&app, &state);
    raise_ext_popup(&state);
    let _ = webview.set_focus();

    // Fallback detection: if WebView2 refuses the chrome-extension://
    // navigation (error page / stranded about:blank after 2.5s), load
    // the popup file from disk instead and tell the user honestly
    // that extension APIs will not work in that mode. Only a clearly
    // failed navigation triggers this — a slow-but-loading popup
    // keeps its real extension context.
    {
        let app = app.clone();
        let state = (*state).clone();
        let label = label.clone();
        let fallback_path = dir.join(&popup_rel);
        let ext_name = ext.name.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2500));
            let still_open = state
                .inner
                .lock()
                .unwrap()
                .ext_popup
                .as_ref()
                .map(|p| p.label == label)
                .unwrap_or(false);
            if !still_open {
                return;
            }
            let Some(wv) = app.get_webview(&label) else {
                return;
            };
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            if wv
                .eval_with_callback("location.href", move |result| {
                    let _ = tx.send(result);
                })
                .is_err()
            {
                return;
            }
            let Ok(raw) = rx.recv_timeout(Duration::from_secs(2)) else {
                return;
            };
            let href = serde_json::from_str::<String>(&raw).unwrap_or(raw);
            if href.starts_with("chrome-error://") || href == "about:blank" {
                if let Ok(file_url) = url::Url::from_file_path(&fallback_path) {
                    let _ = wv.navigate(file_url);
                    let _ = app.emit_to(
                        CHROME_LABEL,
                        "vayuna://ext-popup-fallback",
                        format!(
                            "{ext_name}: popup opened from its file on disk — WebView2 would not load the extension page, so extension APIs (chrome.*) will not work in this popup."
                        ),
                    );
                }
            }
        });
    }
    Ok(format!("popup:{label}"))
}

#[tauri::command]
fn close_extension_popup(app: AppHandle, state: State<'_, Arc<AppState>>) {
    close_ext_popup(&app, &state);
    layout(&app, &state);
}

/// Open an extension page in a tab: "options", "popup"
/// (chrome-extension://), or "popup-file" (file on disk, APIs off).
#[tauri::command]
async fn open_extension_page(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: String,
    page: String,
) -> Result<(), String> {
    let ext = find_extension(&state, &id)?;
    let dir = PathBuf::from(&ext.path);
    let manifest = read_manifest_json(&dir)
        .ok_or_else(|| format!("{}: manifest.json unreadable", ext.name))?;
    let runtime_id = chromium_extension_id(&dir);
    let url = match page.as_str() {
        "options" => {
            let rel = manifest_options_path(&manifest)
                .ok_or_else(|| format!("{} has no options page", ext.name))?;
            format!("chrome-extension://{runtime_id}/{rel}")
        }
        "popup" => {
            let rel = manifest_popup_path(&manifest)
                .ok_or_else(|| format!("{} has no popup", ext.name))?;
            format!("chrome-extension://{runtime_id}/{rel}")
        }
        "popup-file" => {
            let rel = manifest_popup_path(&manifest)
                .ok_or_else(|| format!("{} has no popup", ext.name))?;
            url::Url::from_file_path(dir.join(&rel))
                .map(|u| u.to_string())
                .map_err(|_| "cannot build file URL for popup".to_string())?
        }
        _ => return Err(format!("unknown extension page: {page}")),
    };
    close_ext_popup(&app, &state);
    new_tab_internal(&app, &state, Some(url), true)?;
    Ok(())
}

/// Mirror the SQLite extension list onto the WebView2 profile, via the
/// chrome webview (always alive, shares the default profile).
fn sync_extensions(app: &AppHandle, state: &Arc<AppState>) {
    let Some(chrome) = app.get_webview(CHROME_LABEL) else {
        return;
    };
    com_sync_extensions(app, state, &chrome);
}

#[cfg(windows)]
fn com_sync_extensions(app: &AppHandle, state: &Arc<AppState>, webview: &tauri::Webview) {
    // (runtime id, our id, folder, enabled)
    let known: Vec<(String, String, PathBuf, bool)> = {
        let conn = state.db.lock().unwrap();
        load_extensions_inner(&conn, false)
            .into_iter()
            .map(|e| {
                let dir = PathBuf::from(&e.path);
                (chromium_extension_id(&dir), e.id, dir, e.enabled)
            })
            .collect()
    };
    let app = app.clone();
    let state = state.clone();
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2BrowserExtensionList, ICoreWebView2Profile7, ICoreWebView2_13,
        };
        use webview2_com::{
            BrowserExtensionEnableCompletedHandler, BrowserExtensionRemoveCompletedHandler,
            ProfileAddBrowserExtensionCompletedHandler, ProfileGetBrowserExtensionsCompletedHandler,
        };
        use windows::core::{Interface, HSTRING, PCWSTR, PWSTR};

        let profile7 = match w
            .controller()
            .CoreWebView2()
            .and_then(|c| c.cast::<ICoreWebView2_13>())
            .and_then(|c| c.Profile())
            .and_then(|p| p.cast::<ICoreWebView2Profile7>())
        {
            Ok(p) => p,
            Err(e) => {
                record_extension_error(
                    &app,
                    &state,
                    None,
                    format!("extension profile unavailable (old WebView2 runtime?): {e:?}"),
                );
                return;
            }
        };
        let profile7_add = profile7.clone();
        let app_cb = app.clone();
        let state_cb = state.clone();
        let handler = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(
            move |result: windows::core::Result<()>,
                  list: Option<ICoreWebView2BrowserExtensionList>| {
                let list = match (result, list) {
                    (Ok(()), Some(l)) => l,
                    (r, _) => {
                        record_extension_error(
                            &app_cb,
                            &state_cb,
                            None,
                            format!("GetBrowserExtensions failed: {:?}", r.err()),
                        );
                        return Ok(());
                    }
                };
                // Edge/WebView2 built-ins: never touch (PDF viewer is
                // load-bearing).
                const EDGE_BUILTINS: [&str; 3] = [
                    "mhjfbmdgcfjbbpaeojofohoefgiehjai",
                    "dgiklkfkllikcanfonkcabmbdfmgleag",
                    "jmjflgjpcpepeafmmgdpfkogkghcpiha",
                ];
                let mut found: Vec<String> = Vec::new();
                let mut count = 0u32;
                let _ = list.Count(&mut count);
                for i in 0..count {
                    let Ok(ext) = list.GetValueAtIndex(i) else {
                        continue;
                    };
                    let mut idp = PWSTR::null();
                    if ext.Id(&mut idp).is_err() || idp.is_null() {
                        continue;
                    }
                    let rid = idp.to_string().unwrap_or_default();
                    windows::Win32::System::Com::CoTaskMemFree(Some(idp.0 as *const _));
                    if rid.is_empty() {
                        continue;
                    }
                    found.push(rid.clone());
                    match known.iter().find(|(r, _, _, _)| *r == rid) {
                        Some((_, our_id, _, enabled)) => {
                            // Match Enable() to our enabled flag.
                            let mut is_enabled = windows::core::BOOL::default();
                            if ext.IsEnabled(&mut is_enabled).is_ok()
                                && is_enabled.as_bool() != *enabled
                            {
                                let app_e = app_cb.clone();
                                let state_e = state_cb.clone();
                                let id_e = our_id.clone();
                                let eh = BrowserExtensionEnableCompletedHandler::create(
                                    Box::new(move |r: windows::core::Result<()>| {
                                        if let Err(e) = r {
                                            record_extension_error(
                                                &app_e,
                                                &state_e,
                                                Some(&id_e),
                                                format!("Enable toggle failed: {e:?}"),
                                            );
                                        }
                                        Ok(())
                                    }),
                                );
                                if let Err(e) = ext.Enable(*enabled, &eh) {
                                    record_extension_error(
                                        &app_cb,
                                        &state_cb,
                                        Some(our_id),
                                        format!("Enable call failed: {e:?}"),
                                    );
                                }
                            }
                        }
                        None => {
                            if EDGE_BUILTINS.contains(&rid.as_str()) {
                                continue;
                            }
                            // Unknown to our list: stale leftover, remove.
                            let app_r = app_cb.clone();
                            let state_r = state_cb.clone();
                            let rid_r = rid.clone();
                            let rh = BrowserExtensionRemoveCompletedHandler::create(Box::new(
                                move |r: windows::core::Result<()>| {
                                    if let Err(e) = r {
                                        record_extension_error(
                                            &app_r,
                                            &state_r,
                                            None,
                                            format!(
                                                "removing stale extension {rid_r} failed: {e:?}"
                                            ),
                                        );
                                    }
                                    Ok(())
                                },
                            ));
                            let _ = ext.Remove(&rh);
                        }
                    }
                }
                // Add enabled extensions missing from the profile.
                for (rid, our_id, dir, enabled) in &known {
                    if !enabled || found.iter().any(|f| f == rid) {
                        continue;
                    }
                    if !dir.join("manifest.json").exists() {
                        record_extension_error(
                            &app_cb,
                            &state_cb,
                            Some(our_id),
                            format!("extension folder missing manifest.json: {}", dir.display()),
                        );
                        continue;
                    }
                    let app_a = app_cb.clone();
                    let state_a = state_cb.clone();
                    let id_a = our_id.clone();
                    let ah = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(
                        move |result: windows::core::Result<()>, _ext| {
                            match result {
                                Ok(()) => {
                                    let conn = state_a.db.lock().unwrap();
                                    let _ = conn.execute(
                                        "UPDATE extensions SET last_error=''
                                         WHERE id=?1 AND last_error NOT LIKE 'Manifest V2%' AND last_error NOT LIKE 'MV3 declarative%'",
                                        params![id_a],
                                    );
                                }
                                Err(e) => record_extension_error(
                                    &app_a,
                                    &state_a,
                                    Some(&id_a),
                                    format!(
                                        "AddBrowserExtension failed (MV3-subset limit?): {e:?}"
                                    ),
                                ),
                            }
                            Ok(())
                        },
                    ));
                    let folder = HSTRING::from(dir.to_string_lossy().to_string());
                    if let Err(e) =
                        profile7_add.AddBrowserExtension(PCWSTR(folder.as_ptr()), &ah)
                    {
                        record_extension_error(
                            &app_cb,
                            &state_cb,
                            Some(our_id),
                            format!("AddBrowserExtension call failed: {e:?}"),
                        );
                    }
                }
                Ok(())
            },
        ));
        let _ = profile7.GetBrowserExtensions(&handler);
    });
}

#[cfg(not(windows))]
fn com_sync_extensions(_app: &AppHandle, _state: &Arc<AppState>, _webview: &tauri::Webview) {}

// ---------------------------------------------------------------------------
// Commands (chrome webview only — content webviews have no capability)
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_state(state: State<'_, Arc<AppState>>) -> Snapshot {
    snapshot(&state)
}

#[tauri::command]
fn browser_info(state: State<'_, Arc<AppState>>) -> BrowserInfo {
    BrowserInfo {
        args: state.args.clone(),
        safe_mode: state.safe_mode,
        start_url: std::env::var("VAYUNA_START_URL")
            .unwrap_or_else(|_| DEFAULT_START_URL.to_string()),
    }
}

#[tauri::command]
async fn new_tab(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    url: Option<String>,
) -> Result<u64, String> {
    let input = url.map(|u| {
        let inner = state.inner.lock().unwrap();
        normalize_input(&u, &inner.settings.search_engine, &inner.settings.custom_search_url)
    });
    new_tab_internal(&app, &state, input, true)
}

#[tauri::command]
async fn close_tab(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: u64,
) -> Result<(), String> {
    close_tab_internal(&app, &state, id)
}

#[tauri::command]
async fn activate_tab(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: u64,
) -> Result<(), String> {
    activate_tab_internal(&app, &state, id)
}

#[tauri::command]
async fn reopen_closed_tab(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let closed = {
        let mut inner = state.inner.lock().unwrap();
        inner.closed.pop()
    };
    if let Some((url, _title, _pinned)) = closed {
        new_tab_internal(&app, &state, Some(url), true)?;
    }
    Ok(())
}

#[tauri::command]
fn toggle_pin(app: AppHandle, state: State<'_, Arc<AppState>>, id: u64) {
    {
        let mut inner = state.inner.lock().unwrap();
        if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == id) {
            tab.pinned = !tab.pinned;
        }
    }
    persist_session(&state);
    emit_state(&app, &state);
}

#[tauri::command]
async fn navigate(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    input: String,
) -> Result<String, String> {
    let (engine, custom_search, active_id, label) = {
        let inner = state.inner.lock().unwrap();
        (
            inner.settings.search_engine.clone(),
            inner.settings.custom_search_url.clone(),
            inner.active_id,
            tab_label(&inner, inner.active_id),
        )
    };
    let url = normalize_input(&input, &engine, &custom_search);
    let to_internal = is_internal_url(&url);
    close_ext_popup(&app, &state);
    {
        let mut inner = state.inner.lock().unwrap();
        // Navigating always collapses any chrome overlay panel/suggestions
        // so a stuck overlay can never cover the new page. (Frontend
        // re-expands for internal pages/NTP on the state render.)
        inner.overlay_height = 0.0;
        inner.overlay_x = None;
        inner.overlay_w = None;
        if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == active_id) {
            let was_internal = is_internal_url(&tab.url);
            tab.url = url.clone();
            tab.scroll_y = 0.0;
            tab.pending_scroll = false;
            tab.loading = false;
            if to_internal {
                // Drop the content webview: internal pages are chrome-only.
                tab.label = None;
                tab.state = TabState::Live;
                tab.title = internal_title(&url).unwrap_or("Vayuna").to_string();
            } else if was_internal || tab.title == "New tab" {
                tab.title = host_of(&url).unwrap_or_else(|| url.clone());
            }
        }
    }
    if to_internal {
        if let Some(label) = &label {
            if let Some(webview) = app.get_webview(label) {
                let _ = webview.close();
            }
        }
        layout(&app, &state);
    } else if label.is_none() {
        activate_tab_internal(&app, &state, active_id)?;
    } else if let Some(label) = label {
        if let Some(webview) = app.get_webview(&label) {
            let parsed: url::Url = url.parse().map_err(|e| format!("bad URL: {e}"))?;
            webview.navigate(parsed).map_err(|e| e.to_string())?;
        }
    }
    // Bookmarks-bar visibility depends on the destination URL
    // (NTP vs website vs internal): relayout before emitting so the
    // strip height and the snapshot agree in the same frame.
    layout(&app, &state);
    persist_session(&state);
    emit_state(&app, &state);
    Ok(url)
}

fn eval_active(app: &AppHandle, state: &AppState, js: &str) -> Result<(), String> {
    let label = active_label(state).ok_or("no active tab webview")?;
    let webview = app.get_webview(&label).ok_or("active webview missing")?;
    webview.eval(js).map_err(|e| e.to_string())
}

#[tauri::command]
fn go_back(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    eval_active(&app, &state, "window.history.back()")
}

#[tauri::command]
fn go_forward(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    eval_active(&app, &state, "window.history.forward()")
}

#[tauri::command]
fn reload(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    eval_active(&app, &state, "window.location.reload()")
}

#[tauri::command]
fn stop_loading(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    eval_active(&app, &state, "window.stop()")
}

#[tauri::command]
fn focus_content(app: AppHandle, state: State<'_, Arc<AppState>>) {
    if let Some(label) = active_label(&state) {
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.set_focus();
        }
    }
}

#[tauri::command]
fn focus_chrome(app: AppHandle) {
    if let Some(chrome) = app.get_webview(CHROME_LABEL) {
        let _ = chrome.set_focus();
    }
}

#[tauri::command]
fn set_overlay(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    height: f64,
    seq: Option<u64>,
    x: Option<f64>,
    width: Option<f64>,
) {
    {
        let mut inner = state.inner.lock().unwrap();
        // Ignore stale commands that landed out of order (see frontend).
        if let Some(seq) = seq {
            if seq <= inner.overlay_seq {
                return;
            }
            inner.overlay_seq = seq;
        }
        inner.overlay_height = height.max(0.0);
        inner.overlay_x = x;
        inner.overlay_w = width;
        eprintln!(
            "[vayuna] set_overlay h={} x={:?} w={:?} seq={:?}",
            inner.overlay_height, inner.overlay_x, inner.overlay_w, seq
        );
    }
    layout(&app, &state);
    // Whatever the overlay did (open or close), the active content
    // (and split partner) must keep painting under/after it.
    {
        let labels: Vec<String> = {
            let inner = state.inner.lock().unwrap();
            let mut ids = vec![inner.active_id];
            if let Some((l, r)) = inner.split {
                ids.push(l);
                ids.push(r);
            }
            ids.iter().filter_map(|id| tab_label(&inner, *id)).collect()
        };
        for label in labels {
            if let Some(wv) = app.get_webview(&label) {
                com_refresh_visible(&wv);
            }
        }
    }
    if height > 0.0 {
        raise_chrome(&state);
        // Popup sits above the chrome overlay frame.
        raise_ext_popup(&state);
        // Force the chrome renderer to paint the newly expanded area:
        // without this the panel region can stay blank panel-bg colour
        // (WebView2 occlusion/visibility not refreshed after resize).
        #[cfg(windows)]
        if let Some(chrome) = app.get_webview(CHROME_LABEL) {
            let _ = chrome.with_webview(|w| unsafe {
                let _ = w.controller().SetIsVisible(true);
                let _ = w.controller().NotifyParentWindowPositionChanged();
            });
        }
    }
}

// --- bookmarks ---

#[tauri::command]
fn toggle_bookmark(app: AppHandle, state: State<'_, Arc<AppState>>) -> bool {
    let (url, title) = {
        let inner = state.inner.lock().unwrap();
        match inner.tabs.iter().find(|t| t.id == inner.active_id) {
            Some(tab) => (tab.url.clone(), tab.title.clone()),
            None => return false,
        }
    };
    if url == NEW_TAB_URL || url.starts_with("about:") || is_internal_url(&url) {
        return false;
    }
    let exists = {
        let inner = state.inner.lock().unwrap();
        inner.bookmarks.iter().any(|b| b.url == url)
    };
    if exists {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute("DELETE FROM bookmarks WHERE url=?1", params![url]);
        drop(conn);
        let mut inner = state.inner.lock().unwrap();
        inner.bookmarks.retain(|b| b.url != url);
        drop(inner);
        layout(&app, &state);
        emit_state(&app, &state);
        false
    } else {
        let id = {
            let conn = state.db.lock().unwrap();
            let _ = conn.execute(
                "INSERT OR IGNORE INTO bookmarks(url,title,created_at) VALUES(?1,?2,?3)",
                params![url, title, now_secs()],
            );
            conn.last_insert_rowid()
        };
        let mut inner = state.inner.lock().unwrap();
        inner.bookmarks.push(Bookmark { id, url, title, folder: String::new() });
        drop(inner);
        layout(&app, &state);
        emit_state(&app, &state);
        true
    }
}

#[tauri::command]
fn remove_bookmark(app: AppHandle, state: State<'_, Arc<AppState>>, id: i64) {
    {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute("DELETE FROM bookmarks WHERE id=?1", params![id]);
    }
    {
        let mut inner = state.inner.lock().unwrap();
        inner.bookmarks.retain(|b| b.id != id);
    }
    layout(&app, &state);
    emit_state(&app, &state);
}

// --- omnibox suggestions / history ---

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Suggestion {
    url: String,
    title: String,
    kind: String, // "bookmark" | "history"
}

#[tauri::command]
fn suggestions(state: State<'_, Arc<AppState>>, query: String) -> Vec<Suggestion> {
    // Local history/bookmarks only — never a network request. The
    // toggle hides even local suggestions.
    if !state.inner.lock().unwrap().settings.search_suggestions {
        return Vec::new();
    }
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let like = format!("%{}%", query.replace('%', ""));
    let conn = state.db.lock().unwrap();
    let mut out: Vec<Suggestion> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT url,title FROM bookmarks
         WHERE lower(url) LIKE ?1 OR lower(title) LIKE ?1 LIMIT 4",
    ) {
        if let Ok(rows) = stmt.query_map(params![like], |r| {
            Ok(Suggestion {
                url: r.get(0)?,
                title: r.get(1)?,
                kind: "bookmark".into(),
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT url,title FROM history
         WHERE lower(url) LIKE ?1 OR lower(title) LIKE ?1
         ORDER BY visited_at DESC LIMIT 8",
    ) {
        if let Ok(rows) = stmt.query_map(params![like], |r| {
            Ok(Suggestion {
                url: r.get(0)?,
                title: r.get(1)?,
                kind: "history".into(),
            })
        }) {
            for row in rows.flatten() {
                if !out.iter().any(|s| s.url == row.url) {
                    out.push(row);
                }
            }
        }
    }
    out.truncate(8);
    out
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryEntry {
    id: i64,
    url: String,
    title: String,
    visited_at: i64,
}

#[tauri::command]
fn history_list(
    state: State<'_, Arc<AppState>>,
    limit: i64,
    query: Option<String>,
) -> Vec<HistoryEntry> {
    let conn = state.db.lock().unwrap();
    let mut out = Vec::new();
    let q = query.unwrap_or_default();
    let q = q.trim();
    let like = format!("%{}%", q.replace('%', "").replace('_', ""));
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,url,title,visited_at FROM history
         WHERE (?2 = '' OR url LIKE ?3 OR title LIKE ?3)
         ORDER BY visited_at DESC LIMIT ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![limit.clamp(1, 1000), q, like], |r| {
            Ok(HistoryEntry {
                id: r.get(0)?,
                url: r.get(1)?,
                title: r.get(2)?,
                visited_at: r.get(3)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

#[tauri::command]
fn clear_history(state: State<'_, Arc<AppState>>) {
    let conn = state.db.lock().unwrap();
    let _ = conn.execute("DELETE FROM history", []);
}

#[tauri::command]
fn delete_history_entry(state: State<'_, Arc<AppState>>, id: i64) {
    let conn = state.db.lock().unwrap();
    let _ = conn.execute("DELETE FROM history WHERE id=?1", params![id]);
}

// --- downloads ---

#[tauri::command]
fn open_download(state: State<'_, Arc<AppState>>, path: String) -> Result<(), String> {
    // Only open files we recorded as downloads.
    let known = {
        let inner = state.inner.lock().unwrap();
        inner.downloads.iter().any(|d| d.path == path)
    };
    if !known {
        return Err("not a recorded download".into());
    }
    open_path(&path)
}

#[tauri::command]
fn open_downloads_folder(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let dir = resolved_downloads_dir(&state);
    let _ = std::fs::create_dir_all(&dir);
    open_path(&dir.to_string_lossy())
}

fn resolved_downloads_dir(state: &AppState) -> PathBuf {
    let custom = state.inner.lock().unwrap().settings.download_dir.clone();
    let custom = custom.trim().trim_matches('"');
    if !custom.is_empty() {
        return PathBuf::from(custom);
    }
    state.downloads_dir.clone()
}

fn open_path(path: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
    Ok(())
}

// --- find / zoom ---

#[tauri::command]
fn find_in_page(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    text: String,
    forward: bool,
) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    let needle = serde_json::to_string(&text).unwrap_or_default();
    // window.find(string, caseSensitive, backwards, wrapAround, ...)
    let js = format!(
        "window.find({needle}, false, {}, true, false, false, false)",
        !forward
    );
    eval_active(&app, &state, &js)
}

#[tauri::command]
fn stop_find(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    eval_active(
        &app,
        &state,
        "window.getSelection() && window.getSelection().removeAllRanges()",
    )
}

const ZOOM_STEPS: &[f64] = &[
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];

#[tauri::command]
fn zoom(app: AppHandle, state: State<'_, Arc<AppState>>, direction: i32) -> f64 {
    let (host, label) = {
        let inner = state.inner.lock().unwrap();
        let active = inner.tabs.iter().find(|t| t.id == inner.active_id);
        (
            active.and_then(|t| host_of(&t.url)),
            tab_label(&inner, inner.active_id),
        )
    };
    let default_zoom =
        default_zoom_factor(&state.inner.lock().unwrap().settings);
    let current = host
        .as_ref()
        .and_then(|h| state.inner.lock().unwrap().zoom_cache.get(h).copied())
        .unwrap_or(default_zoom);
    // Reset (direction 0) returns to the page-zoom default, which
    // deletes the per-host override below.
    let next = if direction == 0 {
        default_zoom
    } else {
        let idx = ZOOM_STEPS
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                (*a - current)
                    .abs()
                    .partial_cmp(&(*b - current).abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i)
            .unwrap_or(7);
        let idx = (idx as i32 + direction).clamp(0, ZOOM_STEPS.len() as i32 - 1);
        ZOOM_STEPS[idx as usize]
    };
    if let Some(host) = host {
        {
            let conn = state.db.lock().unwrap();
            if (next - default_zoom).abs() < f64::EPSILON {
                let _ = conn.execute("DELETE FROM zoom WHERE host=?1", params![host]);
            } else {
                let _ = conn.execute(
                    "INSERT INTO zoom(host,factor) VALUES(?1,?2)
                     ON CONFLICT(host) DO UPDATE SET factor=?2",
                    params![host, next],
                );
            }
        }
        let mut inner = state.inner.lock().unwrap();
        if (next - default_zoom).abs() < f64::EPSILON {
            inner.zoom_cache.remove(&host);
        } else {
            inner.zoom_cache.insert(host, next);
        }
    }
    if let Some(label) = label {
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.set_zoom(next);
        }
    }
    emit_state(&app, &state);
    next
}

// --- settings ---

#[tauri::command]
fn set_settings(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    settings: Settings,
) -> Snapshot {
    let mut settings = settings;
    settings.max_loaded_tabs = settings.max_loaded_tabs.clamp(1, 64);
    settings.gpu_extra_args = sanitize_extra_args(&settings.gpu_extra_args);
    normalize_settings(&mut settings);
    let new_default_zoom = default_zoom_factor(&settings);
    {
        let conn = state.db.lock().unwrap();
        save_settings(&conn, &settings);
    }
    state
        .adblock_on
        .store(settings.adblock, Ordering::Relaxed);
    let loaded: Vec<(String, Option<String>)> = {
        let mut inner = state.inner.lock().unwrap();
        let zoom_changed =
            (default_zoom_factor(&inner.settings) - new_default_zoom).abs()
                > f64::EPSILON;
        inner.settings = settings;
        if !zoom_changed {
            Vec::new()
        } else {
        inner
            .tabs
            .iter()
            .filter_map(|t| t.label.clone().map(|l| (l, host_of(&t.url))))
            .collect()
        }
    };
    // Page-zoom default change applies live to loaded tabs that have
    // no per-host zoom override.
    for (label, host) in loaded {
        let has_override = host
            .as_ref()
            .map(|h| state.inner.lock().unwrap().zoom_cache.contains_key(h))
            .unwrap_or(false);
        if !has_override {
            if let Some(webview) = app.get_webview(&label) {
                let _ = webview.set_zoom(new_default_zoom);
            }
        }
    }
    layout(&app, &state);
    enforce_lru(&app, &state);
    emit_state(&app, &state);
    snapshot(&state)
}

// --- tab groups ---

const GROUP_COLORS: &[&str] = &[
    "#5ec8d8", "#7ee08a", "#f2c14e", "#f28c5a", "#e86a92", "#b48ce8", "#6a8ce8", "#9aa0ae",
];

#[tauri::command]
fn create_group(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    name: String,
    color: String,
    tab_id: Option<u64>,
) -> u64 {
    let group_id = {
        let mut inner = state.inner.lock().unwrap();
        let id = inner.next_group_id;
        inner.next_group_id += 1;
        let color = if GROUP_COLORS.contains(&color.as_str()) {
            color
        } else {
            GROUP_COLORS[(id as usize) % GROUP_COLORS.len()].to_string()
        };
        inner.groups.push(TabGroup {
            id,
            name: if name.trim().is_empty() {
                "Group".into()
            } else {
                name.trim().to_string()
            },
            color,
            collapsed: false,
        });
        if let Some(tab_id) = tab_id {
            if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                tab.group_id = Some(id);
            }
        }
        id
    };
    persist_groups(&state);
    persist_session(&state);
    emit_state(&app, &state);
    group_id
}

#[tauri::command]
fn rename_group(app: AppHandle, state: State<'_, Arc<AppState>>, id: u64, name: String) {
    {
        let mut inner = state.inner.lock().unwrap();
        if let Some(g) = inner.groups.iter_mut().find(|g| g.id == id) {
            if !name.trim().is_empty() {
                g.name = name.trim().to_string();
            }
        }
    }
    persist_groups(&state);
    emit_state(&app, &state);
}

#[tauri::command]
fn set_group_color(app: AppHandle, state: State<'_, Arc<AppState>>, id: u64, color: String) {
    if !GROUP_COLORS.contains(&color.as_str()) {
        return;
    }
    {
        let mut inner = state.inner.lock().unwrap();
        if let Some(g) = inner.groups.iter_mut().find(|g| g.id == id) {
            g.color = color;
        }
    }
    persist_groups(&state);
    emit_state(&app, &state);
}

#[tauri::command]
fn toggle_group_collapsed(app: AppHandle, state: State<'_, Arc<AppState>>, id: u64) {
    {
        let mut inner = state.inner.lock().unwrap();
        if let Some(g) = inner.groups.iter_mut().find(|g| g.id == id) {
            g.collapsed = !g.collapsed;
        }
    }
    persist_groups(&state);
    emit_state(&app, &state);
}

#[tauri::command]
fn assign_tab_group(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    tab_id: u64,
    group_id: Option<u64>,
) {
    {
        let mut inner = state.inner.lock().unwrap();
        let valid = group_id.filter(|gid| inner.groups.iter().any(|g| g.id == *gid));
        if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.group_id = valid;
        }
    }
    persist_session(&state);
    emit_state(&app, &state);
}

#[tauri::command]
fn delete_group(app: AppHandle, state: State<'_, Arc<AppState>>, id: u64) {
    {
        let mut inner = state.inner.lock().unwrap();
        inner.groups.retain(|g| g.id != id);
        for tab in inner.tabs.iter_mut() {
            if tab.group_id == Some(id) {
                tab.group_id = None;
            }
        }
    }
    persist_groups(&state);
    persist_session(&state);
    emit_state(&app, &state);
}

// --- manual hibernate + never-sleep (Helium memory-saver UX) ---

#[tauri::command]
async fn hibernate_tab(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: u64,
) -> Result<(), String> {
    let (is_active, loaded, audio, downloading) = {
        let inner = state.inner.lock().unwrap();
        let tab = inner
            .tabs
            .iter()
            .find(|t| t.id == id)
            .ok_or("tab not found")?;
        (
            inner.active_id == id,
            tab.label.is_some(),
            tab.audio,
            inner.downloading_tabs.contains(&id),
        )
    };
    if audio {
        return Err("tab is playing audio; not hibernating".into());
    }
    if downloading {
        return Err("tab has an active download; not hibernating".into());
    }
    if !loaded {
        return Ok(()); // already cold
    }
    if is_active {
        // Switch to a neighbour first so the active-tab invariant holds.
        let neighbour = {
            let inner = state.inner.lock().unwrap();
            inner
                .mru
                .iter()
                .find(|mid| **mid != id && inner.tabs.iter().any(|t| t.id == **mid))
                .copied()
                .or_else(|| inner.tabs.iter().find(|t| t.id != id).map(|t| t.id))
        };
        match neighbour {
            Some(next) => activate_tab_internal(&app, &state, next)?,
            None => return Err("only tab open; nothing to switch to".into()),
        }
    }
    discard_tab(&app, &state, id);
    persist_session(&state);
    emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
fn toggle_never_sleep(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    host: String,
) -> bool {
    let host = host.to_ascii_lowercase();
    let now_on = {
        let mut inner = state.inner.lock().unwrap();
        if inner.never_sleep.contains(&host) {
            inner.never_sleep.remove(&host);
            false
        } else {
            inner.never_sleep.insert(host.clone());
            true
        }
    };
    {
        let conn = state.db.lock().unwrap();
        if now_on {
            let _ = conn.execute(
                "INSERT OR IGNORE INTO never_sleep(host) VALUES(?1)",
                params![host],
            );
        } else {
            let _ = conn.execute("DELETE FROM never_sleep WHERE host=?1", params![host]);
        }
    }
    emit_state(&app, &state);
    now_on
}

// --- reader mode (user-action extraction; no default injection) ---

#[derive(Clone, Serialize, Deserialize)]
struct ReaderBlock {
    t: String, // "h" | "p" | "li" | "q" | "pre"
    text: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct ReaderDoc {
    title: String,
    url: String,
    blocks: Vec<ReaderBlock>,
}

const READER_JS: &str = r#"
(() => {
  const root = document.querySelector('article') || document.querySelector('main')
    || document.querySelector('[role="main"]') || document.body;
  const clone = root.cloneNode(true);
  clone.querySelectorAll('script,style,nav,header,footer,aside,form,iframe,noscript,svg,button,input,select,textarea')
    .forEach(el => el.remove());
  const blocks = [];
  const seen = new Set();
  clone.querySelectorAll('h1,h2,h3,h4,p,li,blockquote,pre').forEach(el => {
    const text = (el.innerText || '').replace(/\s+/g, ' ').trim();
    if (!text || seen.has(text)) return;
    const tag = el.tagName.toLowerCase();
    const kind = tag.startsWith('h') ? 'h' : tag === 'li' ? 'li'
      : tag === 'blockquote' ? 'q' : tag === 'pre' ? 'pre' : 'p';
    if (kind === 'p' && text.length < 40) return;
    seen.add(text);
    blocks.push({ t: kind, text: text.slice(0, 4000) });
  });
  return JSON.stringify({
    title: document.title || '',
    url: location.href,
    blocks: blocks.slice(0, 400),
  });
})()
"#;

#[tauri::command]
async fn reader_extract(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<ReaderDoc, String> {
    let label = active_label(&state).ok_or("no active tab webview")?;
    let webview = app.get_webview(&label).ok_or("active webview missing")?;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    webview
        .eval_with_callback(READER_JS, move |result| {
            let _ = tx.send(result);
        })
        .map_err(|e| e.to_string())?;
    let raw = rx
        .recv_timeout(Duration::from_secs(8))
        .map_err(|_| "reader extraction timed out".to_string())?;
    // Callback payload is the JSON encoding of the JS return value (a
    // string containing JSON), so unwrap one layer when present.
    let inner = serde_json::from_str::<String>(&raw).unwrap_or(raw);
    let doc: ReaderDoc =
        serde_json::from_str(&inner).map_err(|e| format!("reader parse failed: {e}"))?;
    if doc.blocks.is_empty() {
        return Err("no readable article text found on this page".into());
    }
    Ok(doc)
}

// --- translate (user action; page URL is sent to Google Translate) ---

#[tauri::command]
async fn translate_active(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let (url, lang) = {
        let inner = state.inner.lock().unwrap();
        let tab = inner
            .tabs
            .iter()
            .find(|t| t.id == inner.active_id)
            .ok_or("no active tab")?;
        (tab.url.clone(), inner.settings.translate_lang.clone())
    };
    if is_internal_url(&url) || url == NEW_TAB_URL {
        return Err("nothing to translate on this page".into());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("nothing to translate on this page".into());
    }
    if url.contains("translate.google.") {
        return Err("already a translated page".into());
    }
    let target = format!(
        "https://translate.google.com/translate?sl=auto&tl={}&u={}",
        percent_encode(&lang),
        percent_encode(&url)
    );
    new_tab_internal(&app, &state, Some(target), true)?;
    Ok(())
}

// --- print ---

/// Show the WebView2 print dialog; fall back to window.print() inside the
/// same main-thread closure if the runtime lacks ICoreWebView2_16, so the
/// two can never both fire.
#[cfg(windows)]
fn com_show_print_ui(webview: &tauri::Webview) {
    let fallback = webview.clone();
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_16, COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER,
        };
        use windows::core::Interface;
        let shown = w
            .controller()
            .CoreWebView2()
            .and_then(|core| core.cast::<ICoreWebView2_16>())
            .map(|core16| {
                core16
                    .ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER)
                    .is_ok()
            })
            .unwrap_or(false);
        if !shown {
            let _ = fallback.eval("window.print()");
        }
    });
}
#[cfg(not(windows))]
fn com_show_print_ui(webview: &tauri::Webview) {
    let _ = webview.eval("window.print()");
}

#[tauri::command]
fn print_page(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let label = active_label(&state).ok_or("no active tab webview")?;
    let webview = app.get_webview(&label).ok_or("active webview missing")?;
    com_show_print_ui(&webview);
    Ok(())
}

// --- site permissions ---

#[tauri::command]
fn list_permissions(state: State<'_, Arc<AppState>>) -> Vec<PermissionRule> {
    let conn = state.db.lock().unwrap();
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT host,kind,decision FROM permissions ORDER BY host, kind")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(PermissionRule {
                host: r.get(0)?,
                kind: r.get(1)?,
                decision: r.get(2)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

#[tauri::command]
fn set_permission(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    host: String,
    kind: String,
    decision: String,
    tab_id: Option<u64>,
    reload: bool,
) -> Result<(), String> {
    if decision != "allow" && decision != "block" {
        return Err("decision must be allow or block".into());
    }
    {
        let conn = state.db.lock().unwrap();
        conn.execute(
            "INSERT INTO permissions(host,kind,decision,updated_at) VALUES(?1,?2,?3,?4)
             ON CONFLICT(host,kind) DO UPDATE SET decision=?3, updated_at=?4",
            params![host, kind, decision, now_secs()],
        )
        .map_err(|e| e.to_string())?;
    }
    if reload {
        if let Some(tab_id) = tab_id {
            let label = {
                let inner = state.inner.lock().unwrap();
                tab_label(&inner, tab_id)
            };
            if let Some(label) = label {
                if let Some(webview) = app.get_webview(&label) {
                    let _ = webview.eval("window.location.reload()");
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn delete_permission(state: State<'_, Arc<AppState>>, host: String, kind: String) {
    let conn = state.db.lock().unwrap();
    let _ = conn.execute(
        "DELETE FROM permissions WHERE host=?1 AND kind=?2",
        params![host, kind],
    );
}

// --- import from Chromium-family browsers ---

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportSource {
    browser: String,
    bookmarks_path: String,
    history_path: String,
    bookmarks_exists: bool,
    history_exists: bool,
}

#[tauri::command]
fn detect_import_sources() -> Vec<ImportSource> {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let candidates = [
        ("Chrome", "Google\\Chrome\\User Data\\Default"),
        ("Thorium", "Thorium\\User Data\\Default"),
        ("Brave", "BraveSoftware\\Brave-Browser\\User Data\\Default"),
        ("Edge", "Microsoft\\Edge\\User Data\\Default"),
    ];
    candidates
        .iter()
        .map(|(browser, rel)| {
            let base = PathBuf::from(&local).join(rel);
            let bookmarks = base.join("Bookmarks");
            let history = base.join("History");
            ImportSource {
                browser: browser.to_string(),
                bookmarks_exists: bookmarks.exists(),
                history_exists: history.exists(),
                bookmarks_path: bookmarks.to_string_lossy().to_string(),
                history_path: history.to_string_lossy().to_string(),
            }
        })
        .collect()
}

fn collect_chromium_bookmarks(
    node: &serde_json::Value,
    folder: &str,
    out: &mut Vec<(String, String, String)>,
) {
    match node.get("type").and_then(|t| t.as_str()) {
        Some("url") => {
            if let Some(url) = node.get("url").and_then(|u| u.as_str()) {
                if url.starts_with("http://") || url.starts_with("https://") {
                    let title = node
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or(url)
                        .to_string();
                    out.push((url.to_string(), title, folder.to_string()));
                }
            }
        }
        _ => {
            // Folder node: its name becomes the folder for children
            // (root containers bookmark_bar/other keep top level).
            let name = node.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let child_folder = if node.get("type").and_then(|t| t.as_str()) == Some("folder")
                && !name.is_empty()
            {
                name
            } else {
                folder
            };
            if let Some(children) = node.get("children").and_then(|c| c.as_array()) {
                for child in children {
                    collect_chromium_bookmarks(child, child_folder, out);
                }
            }
        }
    }
}

#[tauri::command]
fn import_bookmarks(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<usize, String> {
    let raw = std::fs::read_to_string(path.trim().trim_matches('"'))
        .map_err(|e| format!("cannot read bookmarks file: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("bookmarks file is not valid JSON: {e}"))?;
    let mut found = Vec::new();
    if let Some(roots) = json.get("roots") {
        for key in ["bookmark_bar", "other", "synced"] {
            if let Some(root) = roots.get(key) {
                collect_chromium_bookmarks(root, "", &mut found);
            }
        }
    }
    if found.is_empty() {
        return Err("no bookmarks found in that file".into());
    }
    let mut imported = 0usize;
    {
        let conn = state.db.lock().unwrap();
        for (url, title, folder) in &found {
            let changed = conn
                .execute(
                    "INSERT OR IGNORE INTO bookmarks(url,title,created_at,folder) VALUES(?1,?2,?3,?4)",
                    params![url, title, now_secs(), folder],
                )
                .unwrap_or(0);
            imported += changed;
        }
        let bookmarks = load_bookmarks(&conn);
        drop(conn);
        state.inner.lock().unwrap().bookmarks = bookmarks;
    }
    layout(&app, &state);
    emit_state(&app, &state);
    Ok(imported)
}

#[tauri::command]
fn import_history(state: State<'_, Arc<AppState>>, path: String) -> Result<usize, String> {
    let src = PathBuf::from(path.trim().trim_matches('"'));
    if !src.exists() {
        return Err(format!("history file does not exist: {}", src.display()));
    }
    // Copy first: the source browser may hold the DB locked (WAL included).
    let copy = state.data_dir.join("import-history-copy.db");
    std::fs::copy(&src, &copy).map_err(|e| format!("cannot copy history file: {e}"))?;
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{}", src.to_string_lossy(), suffix));
        if side.exists() {
            let _ = std::fs::copy(
                &side,
                PathBuf::from(format!("{}{}", copy.to_string_lossy(), suffix)),
            );
        }
    }
    let result = (|| -> Result<usize, String> {
        let src_conn = Connection::open(&copy)
            .map_err(|e| format!("cannot open copied history database: {e}"))?;
        let mut stmt = src_conn
            .prepare(
                "SELECT url,title,last_visit_time FROM urls
                 WHERE url LIKE 'http%' ORDER BY last_visit_time DESC LIMIT 20000",
            )
            .map_err(|e| format!("not a Chromium history database: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let entries: Vec<(String, String, i64)> = rows
            .flatten()
            .map(|(url, title, chrome_time)| {
                // Chrome epoch: microseconds since 1601-01-01.
                let unix = chrome_time / 1_000_000 - 11_644_473_600;
                (url, title.unwrap_or_default(), unix.max(0))
            })
            .collect();
        let conn = state.db.lock().unwrap();
        let mut imported = 0usize;
        for (url, title, visited_at) in &entries {
            let exists: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM history WHERE url=?1",
                    params![url],
                    |r| r.get::<_, i64>(0),
                )
                .map(|c| c > 0)
                .unwrap_or(false);
            if !exists {
                imported += conn
                    .execute(
                        "INSERT INTO history(url,title,visited_at) VALUES(?1,?2,?3)",
                        params![url, title, visited_at],
                    )
                    .unwrap_or(0);
            }
        }
        Ok(imported)
    })();
    let _ = std::fs::remove_file(&copy);
    let _ = std::fs::remove_file(PathBuf::from(format!("{}-wal", copy.to_string_lossy())));
    let _ = std::fs::remove_file(PathBuf::from(format!("{}-shm", copy.to_string_lossy())));
    result
}

// --- consent gate (Helium steal) ---

/// Single gate every future Vayuna service must pass. No services exist
/// yet (no filter-list updates, crash reports, or online suggestions are
/// fetched), so today this only records consent; wiring a service without
/// checking here would be a bug by construction.
#[allow(dead_code)]
fn services_allowed(settings: &Settings, service: &str) -> bool {
    if !settings.consent_done {
        return false;
    }
    match service {
        "filter-updates" => settings.consent_filter_updates,
        "crash-reports" => settings.consent_crash_reports,
        _ => false,
    }
}

#[tauri::command]
fn set_consent(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    filter_updates: bool,
    crash_reports: bool,
) -> Snapshot {
    {
        let mut inner = state.inner.lock().unwrap();
        inner.settings.consent_done = true;
        inner.settings.consent_filter_updates = filter_updates;
        inner.settings.consent_crash_reports = crash_reports;
        let settings = inner.settings.clone();
        drop(inner);
        let conn = state.db.lock().unwrap();
        save_settings(&conn, &settings);
    }
    emit_state(&app, &state);
    snapshot(&state)
}



// ---------------------------------------------------------------------------
// Phase 2 batch B + Phase 3
//
// Password vault threat model (honest): the vault file at rest is
// encrypted with a key derived from the master password via Argon2id and
// sealed with XChaCha20-Poly1305. The master password and plaintext are
// never written to disk. This protects the file if copied/stolen while
// locked. It does NOT protect against malware/keyloggers on an unlocked
// session, a weak master password (offline guessing), or the user being
// tricked into autofilling a lookalike site (host match + mismatch warning
// mitigates, not eliminates). Autofill and save-login run ONLY on explicit
// user action; there is no background credential scraping and no injected
// script by default.
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VaultEntry {
    id: String,
    site: String,
    username: String,
    password: String,
    notes: String,
    updated_at: i64,
}

#[derive(Default)]
struct VaultState {
    /// Derived key while unlocked; zeroized on lock/drop.
    key: Option<zeroize::Zeroizing<[u8; 32]>>,
    salt: Option<[u8; 16]>,
    entries: Vec<VaultEntry>,
    unlocked_at: Option<Instant>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VaultStatus {
    exists: bool,
    unlocked: bool,
    entry_count: usize,
    autolock_mins: u64,
}

fn vault_path(state: &AppState) -> PathBuf {
    state.data_dir.join("vault.vayuna")
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("corrupt hex data".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| "corrupt hex data".to_string()))
        .collect()
}

fn derive_key(password: &str, salt: &[u8; 16]) -> Result<zeroize::Zeroizing<[u8; 32]>, String> {
    let mut key = zeroize::Zeroizing::new([0u8; 32]);
    argon2::Argon2::default()
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(|e| format!("key derivation failed: {e}"))?;
    Ok(key)
}

/// Encrypt plaintext into the on-disk JSON envelope shared by the vault
/// file and the sync bundle: {magic, version, salt, nonce, ciphertext}
/// (hex-encoded). Fresh random salt+nonce per write.
fn encrypt_envelope(
    magic: &str,
    password: &str,
    plaintext: &[u8],
) -> Result<(String, zeroize::Zeroizing<[u8; 32]>, [u8; 16]), String> {
    use chacha20poly1305::aead::{Aead, KeyInit};
    use rand::RngCore;
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let key = derive_key(password, &salt)?;
    let cipher = chacha20poly1305::XChaCha20Poly1305::new_from_slice(&*key)
        .map_err(|e| e.to_string())?;
    let ciphertext = cipher
        .encrypt(chacha20poly1305::XNonce::from_slice(&nonce), plaintext)
        .map_err(|_| "encryption failed".to_string())?;
    let envelope = serde_json::json!({
        "magic": magic,
        "version": 1,
        "kdf": "argon2id",
        "cipher": "xchacha20-poly1305",
        "salt": hex_encode(&salt),
        "nonce": hex_encode(&nonce),
        "ciphertext": hex_encode(&ciphertext),
    });
    Ok((envelope.to_string(), key, salt))
}

fn decrypt_envelope(
    magic: &str,
    password: &str,
    raw: &str,
) -> Result<(Vec<u8>, zeroize::Zeroizing<[u8; 32]>, [u8; 16]), String> {
    use chacha20poly1305::aead::{Aead, KeyInit};
    let v: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| "not a Vayuna encrypted file".to_string())?;
    if v.get("magic").and_then(|m| m.as_str()) != Some(magic) {
        return Err("not a Vayuna encrypted file (wrong type)".into());
    }
    let salt_vec = hex_decode(v.get("salt").and_then(|x| x.as_str()).unwrap_or(""))?;
    let nonce = hex_decode(v.get("nonce").and_then(|x| x.as_str()).unwrap_or(""))?;
    let ciphertext = hex_decode(v.get("ciphertext").and_then(|x| x.as_str()).unwrap_or(""))?;
    if salt_vec.len() != 16 || nonce.len() != 24 {
        return Err("corrupt encrypted file".into());
    }
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&salt_vec);
    let key = derive_key(password, &salt)?;
    let cipher = chacha20poly1305::XChaCha20Poly1305::new_from_slice(&*key)
        .map_err(|e| e.to_string())?;
    let plaintext = cipher
        .decrypt(chacha20poly1305::XNonce::from_slice(&nonce), ciphertext.as_ref())
        .map_err(|_| "wrong password or corrupted file".to_string())?;
    Ok((plaintext, key, salt))
}

/// Re-encrypt the unlocked vault to disk with a fresh salt+nonce, deriving
/// from the in-memory key's password equivalent: we cannot recover the
/// password, so envelope writes after unlock re-use the derived key
/// directly with a fresh nonce and the stored salt.
fn vault_persist(state: &AppState) -> Result<(), String> {
    use chacha20poly1305::aead::{Aead, KeyInit};
    use rand::RngCore;
    let vault = state.vault.lock().unwrap();
    let key = vault.key.as_ref().ok_or("vault is locked")?;
    let salt = vault.salt.ok_or("vault is locked")?;
    let plaintext = serde_json::to_vec(&vault.entries).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let cipher = chacha20poly1305::XChaCha20Poly1305::new_from_slice(&**key)
        .map_err(|e| e.to_string())?;
    let ciphertext = cipher
        .encrypt(chacha20poly1305::XNonce::from_slice(&nonce), plaintext.as_ref())
        .map_err(|_| "encryption failed".to_string())?;
    let envelope = serde_json::json!({
        "magic": "vayuna-vault",
        "version": 1,
        "kdf": "argon2id",
        "cipher": "xchacha20-poly1305",
        "salt": hex_encode(&salt),
        "nonce": hex_encode(&nonce),
        "ciphertext": hex_encode(&ciphertext),
    });
    // Atomic-ish write: temp file then rename over the vault.
    let path = vault_path(state);
    let tmp = state.data_dir.join("vault.vayuna.tmp");
    std::fs::write(&tmp, envelope.to_string())
        .map_err(|e| format!("cannot write vault: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot replace vault: {e}"))?;
    Ok(())
}

fn vault_check_autolock(state: &AppState) {
    let timeout = state.inner.lock().unwrap().settings.vault_autolock_mins;
    if timeout == 0 {
        return;
    }
    let mut vault = state.vault.lock().unwrap();
    if let Some(at) = vault.unlocked_at {
        if at.elapsed() > Duration::from_secs(timeout * 60) {
            vault.key = None;
            vault.salt = None;
            vault.entries.clear();
            vault.unlocked_at = None;
        }
    }
}

fn vault_status_of(state: &AppState) -> VaultStatus {
    vault_check_autolock(state);
    let vault = state.vault.lock().unwrap();
    VaultStatus {
        exists: vault_path(state).exists(),
        unlocked: vault.key.is_some(),
        entry_count: if vault.key.is_some() {
            vault.entries.len()
        } else {
            0
        },
        autolock_mins: state.inner.lock().unwrap().settings.vault_autolock_mins,
    }
}

#[tauri::command]
fn vault_status(state: State<'_, Arc<AppState>>) -> VaultStatus {
    vault_status_of(&state)
}

#[tauri::command]
fn vault_create(
    state: State<'_, Arc<AppState>>,
    master_password: String,
) -> Result<VaultStatus, String> {
    if vault_path(&state).exists() {
        return Err("a vault already exists for this profile".into());
    }
    if master_password.len() < 8 {
        return Err("master password must be at least 8 characters (longer is much better)".into());
    }
    let plaintext = serde_json::to_vec(&Vec::<VaultEntry>::new()).unwrap();
    let (envelope, key, salt) = encrypt_envelope("vayuna-vault", &master_password, &plaintext)?;
    std::fs::write(vault_path(&state), envelope)
        .map_err(|e| format!("cannot write vault: {e}"))?;
    {
        let mut vault = state.vault.lock().unwrap();
        vault.key = Some(key);
        vault.salt = Some(salt);
        vault.entries = Vec::new();
        vault.unlocked_at = Some(Instant::now());
    }
    Ok(vault_status_of(&state))
}

#[tauri::command]
fn vault_unlock(
    state: State<'_, Arc<AppState>>,
    master_password: String,
) -> Result<VaultStatus, String> {
    let raw = std::fs::read_to_string(vault_path(&state))
        .map_err(|_| "no vault exists for this profile yet".to_string())?;
    let (plaintext, key, salt) = decrypt_envelope("vayuna-vault", &master_password, &raw)?;
    let entries: Vec<VaultEntry> = serde_json::from_slice(&plaintext)
        .map_err(|_| "vault contents are corrupt".to_string())?;
    {
        let mut vault = state.vault.lock().unwrap();
        vault.key = Some(key);
        vault.salt = Some(salt);
        vault.entries = entries;
        vault.unlocked_at = Some(Instant::now());
    }
    Ok(vault_status_of(&state))
}

#[tauri::command]
fn vault_lock(state: State<'_, Arc<AppState>>) -> VaultStatus {
    {
        let mut vault = state.vault.lock().unwrap();
        vault.key = None;
        vault.salt = None;
        vault.entries.clear();
        vault.unlocked_at = None;
    }
    vault_status_of(&state)
}

#[tauri::command]
fn vault_change_password(
    state: State<'_, Arc<AppState>>,
    current_password: String,
    new_password: String,
) -> Result<VaultStatus, String> {
    if new_password.len() < 8 {
        return Err("new master password must be at least 8 characters".into());
    }
    // Verify current password against the file, then re-encrypt entries.
    let raw = std::fs::read_to_string(vault_path(&state))
        .map_err(|_| "no vault exists".to_string())?;
    let (plaintext, _k, _s) = decrypt_envelope("vayuna-vault", &current_password, &raw)?;
    let (envelope, key, salt) = encrypt_envelope("vayuna-vault", &new_password, &plaintext)?;
    std::fs::write(vault_path(&state), envelope)
        .map_err(|e| format!("cannot write vault: {e}"))?;
    let entries: Vec<VaultEntry> = serde_json::from_slice(&plaintext).unwrap_or_default();
    {
        let mut vault = state.vault.lock().unwrap();
        vault.key = Some(key);
        vault.salt = Some(salt);
        vault.entries = entries;
        vault.unlocked_at = Some(Instant::now());
    }
    Ok(vault_status_of(&state))
}

#[tauri::command]
fn vault_list(state: State<'_, Arc<AppState>>) -> Result<Vec<VaultEntry>, String> {
    vault_check_autolock(&state);
    let vault = state.vault.lock().unwrap();
    if vault.key.is_none() {
        return Err("vault is locked".into());
    }
    Ok(vault.entries.clone())
}

#[tauri::command]
fn vault_upsert(
    state: State<'_, Arc<AppState>>,
    entry: VaultEntry,
) -> Result<Vec<VaultEntry>, String> {
    vault_check_autolock(&state);
    {
        let mut vault = state.vault.lock().unwrap();
        if vault.key.is_none() {
            return Err("vault is locked".into());
        }
        let mut entry = entry;
        entry.updated_at = now_secs();
        if entry.id.is_empty() {
            use rand::RngCore;
            let mut b = [0u8; 8];
            rand::rngs::OsRng.fill_bytes(&mut b);
            entry.id = hex_encode(&b);
        }
        if let Some(existing) = vault.entries.iter_mut().find(|e| e.id == entry.id) {
            *existing = entry;
        } else {
            vault.entries.push(entry);
        }
        vault.unlocked_at = Some(Instant::now());
    }
    vault_persist(&state)?;
    vault_list(state)
}

#[tauri::command]
fn vault_delete(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<Vec<VaultEntry>, String> {
    vault_check_autolock(&state);
    {
        let mut vault = state.vault.lock().unwrap();
        if vault.key.is_none() {
            return Err("vault is locked".into());
        }
        vault.entries.retain(|e| e.id != id);
    }
    vault_persist(&state)?;
    vault_list(state)
}

#[tauri::command]
fn vault_generate(length: Option<usize>, symbols: Option<bool>) -> String {
    use rand::Rng;
    let len = length.unwrap_or(20).clamp(8, 64);
    let mut charset: Vec<char> =
        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".chars().collect();
    if symbols.unwrap_or(true) {
        charset.extend("!@#$%^&*()-_=+[]{}<>?".chars());
    }
    let mut rng = rand::rngs::OsRng;
    (0..len)
        .map(|_| charset[rng.gen_range(0..charset.len())])
        .collect()
}

/// Minimal CSV parser (quoted fields, embedded commas/newlines) for
/// Chrome's password export: name,url,username,password,note.
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else {
            match c {
                '"' => in_quotes = true,
                ',' => row.push(std::mem::take(&mut field)),
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                '\r' => {}
                _ => field.push(c),
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

#[tauri::command]
fn vault_import_csv(
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<usize, String> {
    vault_check_autolock(&state);
    let raw = std::fs::read_to_string(path.trim().trim_matches('"'))
        .map_err(|e| format!("cannot read CSV: {e}"))?;
    let rows = parse_csv(&raw);
    if rows.is_empty() {
        return Err("CSV is empty".into());
    }
    let header: Vec<String> = rows[0].iter().map(|h| h.trim().to_ascii_lowercase()).collect();
    let col = |name: &str| header.iter().position(|h| h == name);
    let (url_i, user_i, pass_i) = (
        col("url").ok_or("CSV has no url column (expected Chrome export format)")?,
        col("username").ok_or("CSV has no username column")?,
        col("password").ok_or("CSV has no password column")?,
    );
    let name_i = col("name");
    let note_i = col("note");
    let mut imported = 0usize;
    {
        let mut vault = state.vault.lock().unwrap();
        if vault.key.is_none() {
            return Err("vault is locked".into());
        }
        for row in rows.iter().skip(1) {
            let get = |i: Option<usize>| {
                i.and_then(|i| row.get(i)).cloned().unwrap_or_default()
            };
            let site = get(Some(url_i));
            let username = get(Some(user_i));
            let password = get(Some(pass_i));
            if site.is_empty() || password.is_empty() {
                continue;
            }
            if vault
                .entries
                .iter()
                .any(|e| e.site == site && e.username == username)
            {
                continue; // duplicate
            }
            use rand::RngCore;
            let mut b = [0u8; 8];
            rand::rngs::OsRng.fill_bytes(&mut b);
            let name = get(name_i);
            vault.entries.push(VaultEntry {
                id: hex_encode(&b),
                site,
                username,
                password,
                notes: [name, get(note_i)]
                    .into_iter()
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
                    .join(" — "),
                updated_at: now_secs(),
            });
            imported += 1;
        }
    }
    if imported > 0 {
        vault_persist(&state)?;
    }
    Ok(imported)
}

#[tauri::command]
fn vault_export_backup(
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<String, String> {
    let src = vault_path(&state);
    if !src.exists() {
        return Err("no vault to back up".into());
    }
    let dest = PathBuf::from(path.trim().trim_matches('"'));
    std::fs::copy(&src, &dest).map_err(|e| format!("cannot write backup: {e}"))?;
    Ok(dest.to_string_lossy().to_string())
}

fn entry_host(entry: &VaultEntry) -> Option<String> {
    host_of(&entry.site).or_else(|| {
        let s = entry.site.trim().to_ascii_lowercase();
        if s.contains('.') && !s.contains(char::is_whitespace) {
            Some(s.trim_start_matches("www.").to_string())
        } else {
            None
        }
    })
}

/// Explicit-action autofill: fills the focused page's login form with the
/// chosen entry (or the single host-matching entry). Host mismatch is an
/// error unless the user explicitly forces it from the UI warning.
#[tauri::command]
async fn vault_autofill(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    entry_id: Option<String>,
    force: Option<bool>,
) -> Result<String, String> {
    vault_check_autolock(&state);
    let (page_url, label) = {
        let inner = state.inner.lock().unwrap();
        let tab = inner
            .tabs
            .iter()
            .find(|t| t.id == inner.active_id)
            .ok_or("no active tab")?;
        (tab.url.clone(), tab_label(&inner, inner.active_id))
    };
    let page_host = host_of(&page_url).ok_or("not a web page")?;
    let entry = {
        let vault = state.vault.lock().unwrap();
        if vault.key.is_none() {
            return Err("vault is locked".into());
        }
        match &entry_id {
            Some(id) => vault
                .entries
                .iter()
                .find(|e| &e.id == id)
                .cloned()
                .ok_or("entry not found")?,
            None => {
                let matches: Vec<&VaultEntry> = vault
                    .entries
                    .iter()
                    .filter(|e| {
                        entry_host(e)
                            .map(|h| h == page_host || page_host.ends_with(&format!(".{h}")))
                            .unwrap_or(false)
                    })
                    .collect();
                match matches.len() {
                    0 => return Err(format!("no saved login for {page_host}")),
                    1 => matches[0].clone(),
                    _ => {
                        return Err(format!(
                            "{} saved logins for {page_host} — pick one in the vault panel",
                            matches.len()
                        ))
                    }
                }
            }
        }
    };
    let entry_host = entry_host(&entry).unwrap_or_default();
    let host_ok = entry_host == page_host || page_host.ends_with(&format!(".{entry_host}"));
    if !host_ok && !force.unwrap_or(false) {
        return Err(format!(
            "host mismatch: entry is for {entry_host}, page is {page_host}. \
             Autofill refused — use Force in the vault panel only if you are sure."
        ));
    }
    let label = label.ok_or("active tab webview missing")?;
    let webview = app.get_webview(&label).ok_or("active webview missing")?;
    let user_js = serde_json::to_string(&entry.username).unwrap();
    let pass_js = serde_json::to_string(&entry.password).unwrap();
    let js = format!(
        r#"(() => {{
          const setVal = (el, v) => {{
            if (!el) return false;
            const proto = Object.getPrototypeOf(el);
            const desc = Object.getOwnPropertyDescriptor(proto, 'value')
              || Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
            if (desc && desc.set) desc.set.call(el, v); else el.value = v;
            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return true;
          }};
          const pw = document.querySelector('input[type="password"]:not([disabled])');
          if (!pw) return 'no-password-field';
          let user = document.querySelector(
            'input[autocomplete="username"], input[type="email"], input[name*="user" i], input[name*="email" i], input[id*="user" i], input[id*="email" i]');
          if (!user && pw.form) {{
            const inputs = [...pw.form.querySelectorAll('input')];
            const before = inputs.slice(0, inputs.indexOf(pw))
              .filter(i => ['text','email','tel',''].includes(i.type) && !i.disabled);
            user = before[before.length - 1] || null;
          }}
          setVal(user, {user_js});
          setVal(pw, {pass_js});
          pw.focus();
          return 'filled';
        }})()"#
    );
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    webview
        .eval_with_callback(&js, move |result| {
            let _ = tx.send(result);
        })
        .map_err(|e| e.to_string())?;
    let raw = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "autofill timed out".to_string())?;
    let result = serde_json::from_str::<String>(&raw).unwrap_or(raw);
    if result == "filled" {
        Ok(format!("filled login for {page_host}"))
    } else {
        Err("no password field found on this page".into())
    }
}

/// Explicit-action save: reads the current page's login form fields ONLY
/// because the user clicked "Save login for this site".
#[tauri::command]
async fn vault_save_current(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<String, String> {
    vault_check_autolock(&state);
    {
        let vault = state.vault.lock().unwrap();
        if vault.key.is_none() {
            return Err("vault is locked".into());
        }
    }
    let (page_url, label) = {
        let inner = state.inner.lock().unwrap();
        let tab = inner
            .tabs
            .iter()
            .find(|t| t.id == inner.active_id)
            .ok_or("no active tab")?;
        (tab.url.clone(), tab_label(&inner, inner.active_id))
    };
    let label = label.ok_or("active tab webview missing")?;
    let webview = app.get_webview(&label).ok_or("active webview missing")?;
    let js = r#"(() => {
      const pw = document.querySelector('input[type="password"]:not([disabled])');
      if (!pw || !pw.value) return JSON.stringify({ error: 'no filled password field on this page' });
      let user = document.querySelector(
        'input[autocomplete="username"], input[type="email"], input[name*="user" i], input[name*="email" i], input[id*="user" i], input[id*="email" i]');
      if (!user && pw.form) {
        const inputs = [...pw.form.querySelectorAll('input')];
        const before = inputs.slice(0, inputs.indexOf(pw))
          .filter(i => ['text','email','tel',''].includes(i.type) && !i.disabled);
        user = before[before.length - 1] || null;
      }
      return JSON.stringify({
        url: location.href,
        username: user ? user.value : '',
        password: pw.value,
      });
    })()"#;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    webview
        .eval_with_callback(js, move |result| {
            let _ = tx.send(result);
        })
        .map_err(|e| e.to_string())?;
    let raw = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "reading login form timed out".to_string())?;
    let inner_json = serde_json::from_str::<String>(&raw).unwrap_or(raw);
    let v: serde_json::Value =
        serde_json::from_str(&inner_json).map_err(|_| "could not read login form".to_string())?;
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return Err(err.to_string());
    }
    let username = v.get("username").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let password = v.get("password").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if password.is_empty() {
        return Err("password field is empty".into());
    }
    let origin = url::Url::parse(&page_url)
        .map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or("")))
        .unwrap_or(page_url.clone());
    let host = host_of(&page_url).unwrap_or_default();
    {
        let mut vault = state.vault.lock().unwrap();
        if let Some(existing) = vault.entries.iter_mut().find(|e| {
            entry_host(e).map(|h| h == host).unwrap_or(false) && e.username == username
        }) {
            existing.password = password;
            existing.site = origin;
            existing.updated_at = now_secs();
        } else {
            use rand::RngCore;
            let mut b = [0u8; 8];
            rand::rngs::OsRng.fill_bytes(&mut b);
            vault.entries.push(VaultEntry {
                id: hex_encode(&b),
                site: origin,
                username,
                password,
                notes: String::new(),
                updated_at: now_secs(),
            });
        }
    }
    vault_persist(&state)?;
    Ok(format!("saved login for {host}"))
}

// ---------------------------------------------------------------------------
// Profiles (Phase 2B). One window per profile; switching opens a new
// Vayuna process with --profile=<name>. Default profile keeps the legacy
// app-data layout + implicit WebView2 folder (no migration). Named
// profiles live in <root>/profiles/<slug>/ with their own SQLite,
// settings, session, vault, extensions and WebView2 user-data folder.
// Incognito remains ephemeral and separate.
// ---------------------------------------------------------------------------

fn profile_slug(name: &str) -> String {
    let slug: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    slug.trim_matches('-').to_string()
}

fn list_profiles(root: &PathBuf) -> Vec<String> {
    let mut out = vec!["Default".to_string()];
    if let Ok(entries) = std::fs::read_dir(root.join("profiles")) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| {
                let marker = e.path().join("profile-name.txt");
                std::fs::read_to_string(marker)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .collect();
        names.sort();
        out.extend(names);
    }
    out
}

fn cli_value(prefix: &str) -> Option<String> {
    std::env::args()
        .skip(1)
        .find_map(|arg| arg.strip_prefix(prefix).map(|v| v.to_string()))
        .filter(|v| !v.trim().is_empty())
}

/// Startup URL from CLI: --app=<url> (chromeless app window),
/// --url=<url> (new window / moved tab), or a bare positional URL
/// (default-browser invocation). Returns (url, app_mode). Such
/// windows are ephemeral_session (see AppState).
fn cli_start_url() -> Option<(String, bool)> {
    let normalize = |raw: String| {
        let raw = raw.trim().trim_matches('"').to_string();
        if raw.contains("://") || raw.starts_with("about:") || raw.starts_with("view-source:") {
            raw
        } else {
            format!("https://{raw}")
        }
    };
    if let Some(url) = cli_value("--app=") {
        return Some((normalize(url), true));
    }
    if let Some(url) = cli_value("--url=") {
        return Some((normalize(url), false));
    }
    for arg in std::env::args().skip(1) {
        if arg.starts_with('-') {
            continue;
        }
        if arg.contains("://") || arg.starts_with("about:") {
            return Some((normalize(arg), false));
        }
    }
    None
}

/// Resolve (profile_name, data_dir, webview_data_dir) at startup from
/// --profile=<name> CLI arg or VAYUNA_PROFILE env var.
fn resolve_profile(root: &PathBuf) -> (String, PathBuf, Option<PathBuf>) {
    let mut requested: Option<String> = std::env::var("VAYUNA_PROFILE").ok();
    for arg in std::env::args().skip(1) {
        if let Some(v) = arg.strip_prefix("--profile=") {
            requested = Some(v.trim().trim_matches('"').to_string());
        }
    }
    let name = requested.unwrap_or_else(|| "Default".to_string());
    if name.eq_ignore_ascii_case("default") || profile_slug(&name).is_empty() {
        return ("Default".to_string(), root.clone(), None);
    }
    let dir = root.join("profiles").join(profile_slug(&name));
    let _ = std::fs::create_dir_all(&dir);
    let marker = dir.join("profile-name.txt");
    if !marker.exists() {
        let _ = std::fs::write(&marker, &name);
    }
    let webview_dir = dir.join("webview2");
    (name, dir, Some(webview_dir))
}

#[tauri::command]
fn list_profiles_cmd(state: State<'_, Arc<AppState>>) -> Vec<String> {
    list_profiles(&state.root_data_dir)
}

#[tauri::command]
fn create_profile(
    state: State<'_, Arc<AppState>>,
    name: String,
) -> Result<Vec<String>, String> {
    let slug = profile_slug(&name);
    if slug.is_empty() || name.eq_ignore_ascii_case("default") {
        return Err("invalid profile name".into());
    }
    let dir = state.root_data_dir.join("profiles").join(&slug);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create profile: {e}"))?;
    std::fs::write(dir.join("profile-name.txt"), name.trim())
        .map_err(|e| format!("cannot create profile: {e}"))?;
    refresh_snapshot_caches(&state);
    Ok(list_profiles(&state.root_data_dir))
}

/// Open another profile in a new Vayuna process/window. In dev this
/// relaunches the debug exe against the same Vite dev server.
#[tauri::command]
fn open_profile(name: String) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .arg(format!("--profile={name}"))
        .spawn()
        .map_err(|e| format!("cannot launch profile window: {e}"))?;
    Ok(())
}


// ---------------------------------------------------------------------------
// New window / move tab / shortcuts / app mode (Chunk C)
//
// Architecture note: AppState/Inner/layout are keyed to ONE main window
// (window label "main", one chrome strip, one tab set, one overlay).
// A second in-process main window would need that state split per
// window. Instead, like profile windows, a new window is a new Vayuna
// process for the same profile with --url=<url>: it shares cookies /
// history / bookmarks / extensions (same WebView2 user-data folder,
// identical browser args) but is ephemeral_session — it never writes
// session_tabs or re-syncs extensions, so it cannot clobber this
// window's session or cancel its navigations. Recently-closed
// *windows* are therefore not tracked (no window registry across
// processes); closed tabs still reopen with Ctrl+Shift+T.
// ---------------------------------------------------------------------------

fn spawn_vayuna_window(state: &AppState, extra_args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(exe);
    if state.profile_name != "Default" {
        cmd.arg(format!("--profile={}", state.profile_name));
    }
    cmd.args(extra_args);
    cmd.spawn()
        .map_err(|e| format!("cannot launch new Vayuna window: {e}"))?;
    Ok(())
}

#[tauri::command]
fn new_window(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    spawn_vayuna_window(&state, &["--url=about:blank".to_string()])
}

/// Move a tab to a new window: spawn a same-profile Vayuna process
/// with --url=<tab url>, then close the tab here. Spawn failure
/// leaves the tab untouched.
#[tauri::command]
async fn move_tab_to_new_window(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: u64,
) -> Result<(), String> {
    let url = {
        let inner = state.inner.lock().unwrap();
        inner
            .tabs
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.url.clone())
            .ok_or("tab not found")?
    };
    if is_internal_url(&url) || url == NEW_TAB_URL {
        return Err("internal / new-tab pages cannot move to a new window".into());
    }
    spawn_vayuna_window(&state, &[format!("--url={url}")])?;
    // Not recorded as a closed tab: it lives on in the new window.
    close_tab_internal_inner(&app, &state, id, false)
}

fn desktop_dir() -> Result<PathBuf, String> {
    // USERPROFILE-based (task spec): prefer OneDrive-redirected
    // Desktop when it exists, else %USERPROFILE%\Desktop.
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .ok_or("USERPROFILE is not set; cannot find Desktop")?;
    let onedrive = home.join("OneDrive").join("Desktop");
    if onedrive.is_dir() {
        return Ok(onedrive);
    }
    let desktop = home.join("Desktop");
    std::fs::create_dir_all(&desktop)
        .map_err(|e| format!("cannot create {}: {e}", desktop.display()))?;
    Ok(desktop)
}

fn shortcut_file_name(title: &str, host: &str) -> String {
    let base = if title.trim().is_empty() { host } else { title.trim() };
    let mut name: String = base
        .chars()
        .map(|c| {
            if "<>:\"/\\|?*".contains(c) || (c as u32) < 32 {
                ' '
            } else {
                c
            }
        })
        .collect();
    name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(80).collect();
    let name = name.trim().trim_end_matches('.').to_string();
    if name.is_empty() || name.eq_ignore_ascii_case("con") || name.eq_ignore_ascii_case("nul") {
        host.to_string()
    } else {
        name
    }
}

fn unique_shortcut_path(dir: &std::path::Path, stem: &str, ext: &str) -> PathBuf {
    let mut candidate = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    candidate
}

/// Write a Windows .lnk via IShellLinkW/IPersistFile (windows crate,
/// Win32_UI_Shell already in the tree). Target = this exe, arguments
/// carry --app=<url> (+ --profile when needed), icon = exe icon.
#[cfg(windows)]
fn write_app_shortcut(
    path: &std::path::Path,
    exe: &std::path::Path,
    arguments: &str,
    description: &str,
) -> Result<(), String> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("cannot create shell link: {e:?}"))?;
        link.SetPath(&HSTRING::from(exe.to_string_lossy().to_string()))
            .map_err(|e| format!("shortcut target failed: {e:?}"))?;
        link.SetArguments(&HSTRING::from(arguments))
            .map_err(|e| format!("shortcut arguments failed: {e:?}"))?;
        if let Some(parent) = exe.parent() {
            let _ = link.SetWorkingDirectory(&HSTRING::from(
                parent.to_string_lossy().to_string(),
            ));
        }
        let _ = link.SetDescription(&HSTRING::from(description));
        let _ = link.SetIconLocation(&HSTRING::from(exe.to_string_lossy().to_string()), 0);
        let persist: IPersistFile = link
            .cast()
            .map_err(|e| format!("shortcut save unavailable: {e:?}"))?;
        persist
            .Save(&HSTRING::from(path.to_string_lossy().to_string()), true)
            .map_err(|e| format!("cannot write shortcut {}: {e:?}", path.display()))?;
    }
    Ok(())
}
#[cfg(not(windows))]
fn write_app_shortcut(
    _path: &std::path::Path,
    _exe: &std::path::Path,
    _arguments: &str,
    _description: &str,
) -> Result<(), String> {
    Err("app shortcuts are Windows-only".into())
}

/// Create a Desktop shortcut for the active page.
/// app_mode=false: a .url Internet Shortcut (opens in the default
/// browser). app_mode=true: a .lnk to this exe with --app=<url>,
/// opening a chromeless Vayuna app window for the site.
#[tauri::command]
fn create_shortcut(
    state: State<'_, Arc<AppState>>,
    app_mode: bool,
) -> Result<String, String> {
    let (url, title) = {
        let inner = state.inner.lock().unwrap();
        let tab = inner
            .tabs
            .iter()
            .find(|t| t.id == inner.active_id)
            .ok_or("no active tab")?;
        (tab.url.clone(), tab.title.clone())
    };
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("open a web page first — shortcuts need an http(s) URL".into());
    }
    let host = host_of(&url).unwrap_or_else(|| "site".into());
    let stem = shortcut_file_name(&title, &host);
    let desktop = desktop_dir()?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if app_mode {
        let path = unique_shortcut_path(&desktop, &stem, "lnk");
        let mut arguments = format!("--app=\"{url}\"");
        if state.profile_name != "Default" {
            arguments = format!("--profile=\"{}\" {arguments}", state.profile_name);
        }
        write_app_shortcut(&path, &exe, &arguments, &format!("{title} (Vayuna app)"))?;
        Ok(path.to_string_lossy().to_string())
    } else {
        let path = unique_shortcut_path(&desktop, &stem, "url");
        let content = format!(
            "[InternetShortcut]\r\nURL={url}\r\nIconFile={}\r\nIconIndex=0\r\n",
            exe.to_string_lossy()
        );
        std::fs::write(&path, content)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(path.to_string_lossy().to_string())
    }
}

// ---------------------------------------------------------------------------
// Address autofill (Chunk C). Saved addresses live in the profile DB
// (not the encrypted vault; UI says so). Fill is explicit-click only,
// host-agnostic, and never touches password or payment-card fields.
// Payment cards are not stored at all.
// ---------------------------------------------------------------------------

#[tauri::command]
fn list_addresses(state: State<'_, Arc<AppState>>) -> Vec<Address> {
    list_addresses_inner(&state)
}

fn list_addresses_inner(state: &AppState) -> Vec<Address> {
    let conn = state.db.lock().unwrap();
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,name,street,city,state,zip,country,phone,email
         FROM addresses ORDER BY created_at, id",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(Address {
                id: r.get(0)?,
                name: r.get(1)?,
                street: r.get(2)?,
                city: r.get(3)?,
                state: r.get(4)?,
                zip: r.get(5)?,
                country: r.get(6)?,
                phone: r.get(7)?,
                email: r.get(8)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

#[tauri::command]
fn upsert_address(
    state: State<'_, Arc<AppState>>,
    address: Address,
) -> Result<Address, String> {
    let clean = |s: &str| s.trim().chars().take(300).collect::<String>();
    let address = Address {
        id: address.id,
        name: clean(&address.name),
        street: clean(&address.street),
        city: clean(&address.city),
        state: clean(&address.state),
        zip: clean(&address.zip),
        country: clean(&address.country),
        phone: clean(&address.phone),
        email: clean(&address.email),
    };
    if address.name.is_empty() && address.street.is_empty() && address.email.is_empty() {
        return Err("address needs at least a name, street, or email".into());
    }
    let conn = state.db.lock().unwrap();
    if address.id > 0 {
        let changed = conn
            .execute(
                "UPDATE addresses SET name=?1,street=?2,city=?3,state=?4,zip=?5,
                 country=?6,phone=?7,email=?8 WHERE id=?9",
                params![
                    address.name, address.street, address.city, address.state,
                    address.zip, address.country, address.phone, address.email,
                    address.id
                ],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("address not found".into());
        }
        Ok(address)
    } else {
        conn.execute(
            "INSERT INTO addresses(name,street,city,state,zip,country,phone,email,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                address.name, address.street, address.city, address.state,
                address.zip, address.country, address.phone, address.email,
                now_secs()
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(Address {
            id: conn.last_insert_rowid(),
            ..address
        })
    }
}

#[tauri::command]
fn delete_address(state: State<'_, Arc<AppState>>, id: i64) -> Result<(), String> {
    let conn = state.db.lock().unwrap();
    conn.execute("DELETE FROM addresses WHERE id=?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Fill the active page's address form from a saved address. Only
/// runs on the user's explicit click (menu / picker / Settings test).
/// Heuristics: autocomplete attributes first (name, street-address,
/// address-level2, postal-code, country, tel, email, ...), then
/// name/id/label text. Password and cc-* fields are never touched.
#[tauri::command]
async fn fill_address(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: Option<i64>,
) -> Result<String, String> {
    let addresses = list_addresses_inner(&state);
    let address = match id {
        Some(id) => addresses
            .into_iter()
            .find(|a| a.id == id)
            .ok_or("address not found")?,
        None => match addresses.len() {
            0 => return Err("no saved addresses — add one in Settings".into()),
            1 => addresses.into_iter().next().unwrap(),
            n => {
                return Err(format!(
                    "{n} saved addresses — pick one from the Fill address menu"
                ))
            }
        },
    };
    let label = active_label(&state).ok_or("no active tab webview")?;
    let webview = app.get_webview(&label).ok_or("active webview missing")?;
    let data = serde_json::to_string(&address).unwrap_or_else(|_| "{}".into());
    let js = format!(
        r#"(() => {{
          const a = {data};
          const parts = (a.name || '').trim().split(/\s+/).filter(Boolean);
          const values = {{
            name: a.name, 'given-name': parts[0] || '',
            'family-name': parts.slice(1).join(' '),
            'street-address': a.street, 'address-line1': a.street,
            'address-line2': '', 'address-level2': a.city,
            'address-level1': a.state, 'postal-code': a.zip,
            country: a.country, 'country-name': a.country,
            tel: a.phone, 'tel-national': a.phone, email: a.email,
          }};
          const hints = [
            [/^(full[_-]?name|name|fullname)$/i, a.name],
            [/first[_-]?name|given/i, values['given-name']],
            [/last[_-]?name|family|surname/i, values['family-name']],
            [/street|address[_-]?line[_-]?1|addr1|address1/i, a.street],
            [/city|town/i, a.city],
            [/state|province|region/i, a.state],
            [/zip|postal|pin[_-]?code/i, a.zip],
            [/country/i, a.country],
            [/phone|mobile|tel/i, a.phone],
            [/e[_-]?mail/i, a.email],
          ];
          const setVal = (el, v) => {{
            if (!el || v === undefined || v === null || v === '') return false;
            if (el.tagName === 'SELECT') {{
              const want = String(v).toLowerCase();
              const opt = [...el.options].find(o =>
                o.value.toLowerCase() === want ||
                o.text.trim().toLowerCase() === want ||
                o.text.trim().toLowerCase().startsWith(want));
              if (!opt) return false;
              el.value = opt.value;
            }} else {{
              const proto = Object.getPrototypeOf(el);
              const desc = Object.getOwnPropertyDescriptor(proto, 'value')
                || Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
              if (desc && desc.set) desc.set.call(el, v); else el.value = v;
            }}
            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return true;
          }};
          let filled = 0;
          const fields = document.querySelectorAll('input, select, textarea');
          for (const el of fields) {{
            if (el.disabled || el.readOnly) continue;
            const type = (el.type || '').toLowerCase();
            if (['hidden','password','submit','button','checkbox','radio','file'].includes(type)) continue;
            const ac = (el.getAttribute('autocomplete') || '').toLowerCase();
            if (ac.includes('cc-') || ac.includes('password')) continue;
            let value;
            for (const token of ac.split(/\s+/)) {{
              if (token in values) {{ value = values[token]; break; }}
            }}
            if (value === undefined) {{
              const label = el.labels && el.labels[0] ? el.labels[0].textContent : '';
              const key = [el.name, el.id, el.placeholder, label].join(' ');
              if (/card|cc[_-]|cvv|cvc|expir/i.test(key)) continue;
              for (const [re, v] of hints) {{
                if (re.test(key)) {{ value = v; break; }}
              }}
            }}
            if (value !== undefined && setVal(el, value)) filled++;
          }}
          return String(filled);
        }})()"#
    );
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    webview
        .eval_with_callback(&js, move |result| {
            let _ = tx.send(result);
        })
        .map_err(|e| e.to_string())?;
    let raw = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "address fill timed out".to_string())?;
    let result = serde_json::from_str::<String>(&raw).unwrap_or(raw);
    let filled: i64 = result.trim().parse().unwrap_or(0);
    if filled > 0 {
        Ok(format!(
            "filled {filled} address field{}",
            if filled == 1 { "" } else { "s" }
        ))
    } else {
        Err("no address fields found on this page".into())
    }
}

// ---------------------------------------------------------------------------
// Filter lists (Phase 2B): native domain-rule parser for EasyList syntax.
// Supported: ||domain^, ||domain/path, plain domain lines, @@||domain^
// exceptions, comments (!, #). Cosmetic/scriptlet rules are ignored —
// honestly weaker than uBlock Origin, but zero JS cost and RAM-cheap.
// Bundled list is embedded at compile time; user list
// (<profile>/filterlist.txt) and downloaded list
// (<profile>/filterlist-downloaded.txt) extend it. Updates are
// consent-gated (filter-updates service) and fetched with the system
// curl.exe on Windows; nothing is fetched without consent + click.
// ---------------------------------------------------------------------------

const BUNDLED_FILTERLIST: &str = include_str!("../resources/filterlist.txt");

fn parse_filter_list(
    text: &str,
    domains: &mut HashSet<String>,
    exceptions: &mut HashSet<String>,
) -> usize {
    let mut added = 0usize;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('!')
            || line.starts_with('#')
            || line.starts_with('[')
            || line.contains("##")
            || line.contains("#@#")
            || line.contains("#?#")
        {
            continue; // comments, cosmetic, scriptlet rules: unsupported
        }
        // Most EasyList network rules carry $options (||domain^$third-party).
        // The domain part is still a valid domain rule for us; strip the
        // options instead of discarding the rule (previously this threw
        // away most of a downloaded EasyList).
        let line = match line.split_once('$') {
            Some((before, _options)) => before,
            None => line,
        };
        let (target, rest) = if let Some(r) = line.strip_prefix("@@") {
            (true, r)
        } else {
            (false, line)
        };
        let domain_part = if let Some(r) = rest.strip_prefix("||") {
            r
        } else if rest.starts_with('|') || rest.starts_with('/') {
            continue; // anchored/regex rules unsupported
        } else {
            rest
        };
        // Slice first, allocate once (downloaded EasyList is ~100k
        // lines; the old collect()+to_ascii_lowercase() allocated
        // twice per line at startup).
        let end = domain_part
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
            .unwrap_or(domain_part.len());
        let domain = domain_part[..end].trim_matches('.');
        if domain.contains('.') {
            let domain = if domain.bytes().any(|b| b.is_ascii_uppercase()) {
                domain.to_ascii_lowercase()
            } else {
                domain.to_string()
            };
            let set = if target { &mut *exceptions } else { &mut *domains };
            if set.insert(domain) {
                added += 1;
            }
        }
    }
    added
}

fn load_filter_lists(state: &AppState) -> usize {
    load_filter_lists_inner(state, true)
}

/// Bundled list only (small, synchronous at startup). The user /
/// downloaded lists can be ~100k EasyList lines; parsing them is
/// deferred to a background thread at startup (see setup) so first
/// paint is not blocked, then swapped in atomically. Explicit
/// reload/update commands still load everything synchronously.
fn load_filter_lists_inner(state: &AppState, include_files: bool) -> usize {
    let mut domains = HashSet::new();
    let mut exceptions = HashSet::new();
    parse_filter_list(BUNDLED_FILTERLIST, &mut domains, &mut exceptions);
    if include_files {
        for file in ["filterlist.txt", "filterlist-downloaded.txt"] {
            if let Ok(text) = std::fs::read_to_string(state.data_dir.join(file)) {
                parse_filter_list(&text, &mut domains, &mut exceptions);
            }
        }
    }
    let count = domains.len();
    *state.filter_domains.lock().unwrap() = domains;
    *state.filter_exceptions.lock().unwrap() = exceptions;
    count
}

#[tauri::command]
fn reload_filter_lists(app: AppHandle, state: State<'_, Arc<AppState>>) -> usize {
    let count = load_filter_lists(&state);
    emit_state(&app, &state);
    count
}

/// Consent-gated EasyList download via system curl. Fails honestly when
/// consent is off, curl is missing, or the fetch fails.
#[tauri::command]
async fn update_filter_lists(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<usize, String> {
    {
        let inner = state.inner.lock().unwrap();
        if !services_allowed(&inner.settings, "filter-updates") {
            return Err(
                "filter-list updates are off — enable them in Settings (consent) first".into(),
            );
        }
    }
    let dest = state.data_dir.join("filterlist-downloaded.txt");
    // EasyList (ads) + EasyPrivacy (trackers), concatenated. Consent +
    // explicit click only (checked above); system curl, no other fetch.
    let mut combined = String::new();
    for url in [
        "https://easylist.to/easylist/easylist.txt",
        "https://easylist.to/easylist/easyprivacy.txt",
    ] {
        let output = std::process::Command::new("curl")
            .args(["-fsSL", "--max-time", "60", url])
            .output()
            .map_err(|e| format!("cannot run curl: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "filter list download failed for {url}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        combined.push_str(&String::from_utf8_lossy(&output.stdout));
        combined.push('\n');
    }
    std::fs::write(&dest, combined).map_err(|e| format!("cannot save filter list: {e}"))?;
    let count = load_filter_lists(&state);
    emit_state(&app, &state);
    Ok(count)
}

#[tauri::command]
fn toggle_adblock_site(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    host: String,
) -> bool {
    let host = host.to_ascii_lowercase();
    let now_disabled = {
        let mut inner = state.inner.lock().unwrap();
        if inner.adblock_disabled_sites.contains(&host) {
            inner.adblock_disabled_sites.remove(&host);
            false
        } else {
            inner.adblock_disabled_sites.insert(host.clone());
            true
        }
    };
    {
        let conn = state.db.lock().unwrap();
        if now_disabled {
            let _ = conn.execute(
                "INSERT OR IGNORE INTO adblock_exceptions(host) VALUES(?1)",
                params![host],
            );
        } else {
            let _ = conn.execute("DELETE FROM adblock_exceptions WHERE host=?1", params![host]);
        }
    }
    emit_state(&app, &state);
    now_disabled
}

// ---------------------------------------------------------------------------
// Split view + side panel (Phase 3). Split = a pair of tabs, both Live
// (visible, resumed, NORMAL), side by side; focused pane is active_id and
// drives the omnibox. Activating a third tab replaces the focused pane.
// ---------------------------------------------------------------------------

#[tauri::command]
async fn toggle_split(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    other_id: Option<u64>,
) -> Result<(), String> {
    let already = state.inner.lock().unwrap().split.is_some();
    if already {
        // Split off: non-focused pane goes Hidden+LOW via normal activate.
        let active = state.inner.lock().unwrap().active_id;
        state.inner.lock().unwrap().split = None;
        // Force re-activation bookkeeping by activating the other pane
        // then back, so the partner is hidden/trimmed properly.
        activate_tab_internal(&app, &state, active)?;
        let others: Vec<u64> = {
            let inner = state.inner.lock().unwrap();
            inner
                .tabs
                .iter()
                .filter(|t| t.id != active && t.label.is_some())
                .map(|t| t.id)
                .collect()
        };
        for id in others {
            let label = {
                let mut inner = state.inner.lock().unwrap();
                if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == id) {
                    tab.state = TabState::Hidden;
                }
                tab_label(&inner, id)
            };
            if let Some(label) = label {
                if let Some(wv) = app.get_webview(&label) {
                    com_set_memory_target(&wv, true);
                    com_set_visible(&wv, false);
                    let _ = wv.hide();
                }
            }
        }
        layout(&app, &state);
        emit_state(&app, &state);
        return Ok(());
    }
    let (active, other) = {
        let inner = state.inner.lock().unwrap();
        let other = other_id
            .filter(|id| *id != inner.active_id && inner.tabs.iter().any(|t| t.id == *id))
            .or_else(|| {
                inner
                    .mru
                    .iter()
                    .find(|id| **id != inner.active_id)
                    .copied()
            })
            .or_else(|| inner.tabs.iter().find(|t| t.id != inner.active_id).map(|t| t.id));
        (inner.active_id, other)
    };
    let other = match other {
        Some(id) => id,
        None => new_tab_internal(&app, &state, None, false)?,
    };
    {
        let inner = state.inner.lock().unwrap();
        let internal_pane = [active, other].iter().any(|id| {
            inner
                .tabs
                .iter()
                .find(|t| t.id == *id)
                .map(|t| is_internal_url(&t.url))
                .unwrap_or(false)
        });
        if internal_pane {
            return Err("internal pages cannot be split".into());
        }
    }
    {
        let mut inner = state.inner.lock().unwrap();
        inner.split = Some((active, other));
    }
    // Create/resume the right pane, then refocus the left. Activate is
    // split-aware: it will not hide the partner.
    activate_tab_internal(&app, &state, other)?;
    activate_tab_internal(&app, &state, active)?;
    // Both panes Live + NORMAL.
    for id in [active, other] {
        let label = {
            let mut inner = state.inner.lock().unwrap();
            if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == id) {
                tab.state = TabState::Live;
            }
            tab_label(&inner, id)
        };
        if let Some(label) = label {
            if let Some(wv) = app.get_webview(&label) {
                com_resume(&wv);
                com_set_memory_target(&wv, false);
                com_set_visible(&wv, true);
                let _ = wv.show();
            }
        }
    }
    layout(&app, &state);
    emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
async fn split_focus_other(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let target = {
        let inner = state.inner.lock().unwrap();
        inner.split.and_then(|(l, r)| {
            if inner.active_id == l {
                Some(r)
            } else if inner.active_id == r {
                Some(l)
            } else {
                None
            }
        })
    };
    if let Some(id) = target {
        activate_tab_internal(&app, &state, id)?;
        if let Some(label) = active_label(&state) {
            if let Some(wv) = app.get_webview(&label) {
                let _ = wv.set_focus();
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn set_split_ratio(app: AppHandle, state: State<'_, Arc<AppState>>, ratio: f64) {
    {
        let mut inner = state.inner.lock().unwrap();
        inner.settings.split_ratio = ratio.clamp(0.2, 0.8);
        let settings = inner.settings.clone();
        drop(inner);
        let conn = state.db.lock().unwrap();
        save_settings(&conn, &settings);
    }
    layout(&app, &state);
    emit_state(&app, &state);
}

fn ensure_side_panel(app: &AppHandle, state: &Arc<AppState>) -> Result<(), String> {
    if app.get_webview(SIDEPANEL_LABEL).is_some() {
        return Ok(());
    }
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let mut builder = WebviewBuilder::new(
        SIDEPANEL_LABEL,
        WebviewUrl::App("index.html?sidepanel=1".into()),
    )
    .additional_browser_args(&state.args)
    .browser_extensions_enabled(true)
    .focused(false);
    if let Some(dir) = &state.webview_data_dir {
        builder = builder.data_directory(dir.clone());
    }
    let on_main = state
        .main_thread
        .lock()
        .unwrap()
        .map(|id| id == std::thread::current().id())
        .unwrap_or(false);
    if on_main {
        window
            .add_child(
                builder,
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(SIDEPANEL_WIDTH, 600.0),
            )
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    app.run_on_main_thread(move || {
        let result = window
            .add_child(
                builder,
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(SIDEPANEL_WIDTH, 600.0),
            )
            .map_err(|e| e.to_string());
        let _ = tx.send(result);
    })
    .map_err(|e| e.to_string())?;
    rx.recv_timeout(Duration::from_secs(15))
        .map_err(|_| "side panel creation timed out".to_string())??;
    Ok(())
}

#[tauri::command]
async fn toggle_side_panel(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<bool, String> {
    let open = {
        let mut inner = state.inner.lock().unwrap();
        inner.settings.side_panel_open = !inner.settings.side_panel_open;
        let settings = inner.settings.clone();
        let open = settings.side_panel_open;
        drop(inner);
        let conn = state.db.lock().unwrap();
        save_settings(&conn, &settings);
        open
    };
    if open {
        ensure_side_panel(&app, &state)?;
    }
    if !open {
        if let Some(panel) = app.get_webview(SIDEPANEL_LABEL) {
            let _ = panel.close(); // 0 RAM while closed
        }
    }
    layout(&app, &state);
    raise_chrome(&state);
    emit_state(&app, &state);
    Ok(open)
}

// ---------------------------------------------------------------------------
// Workspaces (Phase 3): named tab-set snapshots. Distinct from tab
// groups (groups organise tabs within the current window; a workspace
// replaces the whole tab set). Switching saves the current workspace
// first if one is active, closes all webviews, and lazy-loads the
// target workspace's active tab only.
// ---------------------------------------------------------------------------

fn load_workspaces(conn: &Connection) -> Vec<WorkspaceInfo> {
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT name,tabs_json,updated_at FROM workspaces ORDER BY name")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            let tabs_json: String = r.get(1)?;
            let count = serde_json::from_str::<Vec<WorkspaceTab>>(&tabs_json)
                .map(|t| t.len())
                .unwrap_or(0);
            Ok(WorkspaceInfo {
                name: r.get(0)?,
                tab_count: count,
                updated_at: r.get(2)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn save_workspace_snapshot(state: &AppState, name: &str) {
    let (tabs, active_url) = {
        let inner = state.inner.lock().unwrap();
        let tabs: Vec<WorkspaceTab> = inner
            .tabs
            .iter()
            .map(|t| WorkspaceTab {
                url: t.url.clone(),
                title: t.title.clone(),
                pinned: t.pinned,
            })
            .collect();
        let active_url = inner
            .tabs
            .iter()
            .find(|t| t.id == inner.active_id)
            .map(|t| t.url.clone())
            .unwrap_or_default();
        (tabs, active_url)
    };
    if let Ok(json) = serde_json::to_string(&tabs) {
        {
            let conn = state.db.lock().unwrap();
            let _ = conn.execute(
                "INSERT INTO workspaces(name,tabs_json,active_url,updated_at) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(name) DO UPDATE SET tabs_json=?2, active_url=?3, updated_at=?4",
                params![name, json, active_url, now_secs()],
            );
        }
        refresh_snapshot_caches(state);
    }
}

#[tauri::command]
fn save_workspace(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    name: String,
) -> Result<(), String> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("workspace name is empty".into());
    }
    save_workspace_snapshot(&state, &name);
    state.inner.lock().unwrap().active_workspace = Some(name);
    emit_state(&app, &state);
    Ok(())
}

#[tauri::command]
async fn switch_workspace(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    name: String,
) -> Result<(), String> {
    // Save current workspace first so switching never loses tabs.
    let current = state.inner.lock().unwrap().active_workspace.clone();
    if let Some(current) = &current {
        if *current != name {
            save_workspace_snapshot(&state, current);
        }
    }
    let (tabs_json, active_url) = {
        let conn = state.db.lock().unwrap();
        conn.query_row(
            "SELECT tabs_json,active_url FROM workspaces WHERE name=?1",
            params![name],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .map_err(|_| format!("workspace not found: {name}"))?
    };
    let saved: Vec<WorkspaceTab> =
        serde_json::from_str(&tabs_json).map_err(|e| format!("workspace corrupt: {e}"))?;
    // Close every current webview, replace the tab set (all Cold).
    let labels: Vec<String> = {
        let mut inner = state.inner.lock().unwrap();
        let labels = inner.tabs.iter().filter_map(|t| t.label.clone()).collect();
        inner.split = None;
        inner.tabs.clear();
        inner.mru.clear();
        let mut active_id = None;
        for wt in &saved {
            let id = inner.next_tab_id;
            inner.next_tab_id += 1;
            if wt.url == active_url && active_id.is_none() {
                active_id = Some(id);
            }
            inner.tabs.push(Tab {
                id,
                label: None,
                url: wt.url.clone(),
                title: if wt.title.is_empty() {
                    host_of(&wt.url).unwrap_or_else(|| "New tab".into())
                } else {
                    wt.title.clone()
                },
                pinned: wt.pinned,
                group_id: None,
                state: TabState::Cold,
                loading: false,
                audio: false,
                muted: false,
                scroll_y: 0.0,
                last_active: Instant::now(),
                pending_scroll: false,
            });
        }
        if inner.tabs.is_empty() {
            let id = inner.next_tab_id;
            inner.next_tab_id += 1;
            inner.tabs.push(Tab {
                id,
                label: None,
                url: NEW_TAB_URL.to_string(),
                title: "New tab".into(),
                pinned: false,
                group_id: None,
                state: TabState::Cold,
                loading: false,
                audio: false,
                muted: false,
                scroll_y: 0.0,
                last_active: Instant::now(),
                pending_scroll: false,
            });
            active_id = Some(id);
        }
        inner.active_id = active_id.unwrap_or_else(|| inner.tabs[0].id);
        inner.active_workspace = Some(name.clone());
        labels
    };
    for label in labels {
        if let Some(wv) = app.get_webview(&label) {
            let _ = wv.close();
        }
    }
    let active_id = state.inner.lock().unwrap().active_id;
    activate_tab_internal(&app, &state, active_id)?;
    Ok(())
}

#[tauri::command]
fn delete_workspace(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    name: String,
) {
    {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute("DELETE FROM workspaces WHERE name=?1", params![name]);
    }
    {
        let mut inner = state.inner.lock().unwrap();
        if inner.active_workspace.as_deref() == Some(name.as_str()) {
            inner.active_workspace = None;
        }
    }
    refresh_snapshot_caches(&state);
    emit_state(&app, &state);
}

// ---------------------------------------------------------------------------
// Tab search (Phase 3): fuzzy subsequence match over open tabs + history.
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TabSearchResult {
    kind: String, // "tab" | "history"
    tab_id: Option<u64>,
    title: String,
    url: String,
    score: i64,
}

fn fuzzy_score(query: &str, text: &str) -> Option<i64> {
    let q: Vec<char> = query.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    if q.is_empty() {
        return Some(0);
    }
    let mut qi = 0usize;
    let mut score: i64 = 0;
    let mut prev_match = false;
    for (i, c) in t.iter().enumerate() {
        if qi < q.len() && *c == q[qi] {
            score += if prev_match { 3 } else { 1 };
            if i == 0 || matches!(t[i - 1], ' ' | '/' | '.' | '-' | '_') {
                score += 2;
            }
            qi += 1;
            prev_match = true;
        } else {
            prev_match = false;
        }
    }
    if qi == q.len() {
        Some(score)
    } else {
        None
    }
}

#[tauri::command]
fn tab_search(state: State<'_, Arc<AppState>>, query: String) -> Vec<TabSearchResult> {
    let mut out: Vec<TabSearchResult> = Vec::new();
    {
        let inner = state.inner.lock().unwrap();
        for tab in &inner.tabs {
            let score = fuzzy_score(&query, &tab.title)
                .into_iter()
                .chain(fuzzy_score(&query, &tab.url))
                .max();
            if let Some(score) = score {
                out.push(TabSearchResult {
                    kind: "tab".into(),
                    tab_id: Some(tab.id),
                    title: tab.title.clone(),
                    url: tab.url.clone(),
                    score: score + 100, // open tabs rank above history
                });
            }
        }
    }
    {
        let conn = state.db.lock().unwrap();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT url,title FROM history ORDER BY visited_at DESC LIMIT 2000",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (url, title) in rows.flatten() {
                    if out.iter().any(|r| r.url == url) {
                        continue;
                    }
                    let score = fuzzy_score(&query, &title)
                        .into_iter()
                        .chain(fuzzy_score(&query, &url))
                        .max();
                    if let Some(score) = score {
                        out.push(TabSearchResult {
                            kind: "history".into(),
                            tab_id: None,
                            title,
                            url,
                            score,
                        });
                    }
                }
            }
        };
    }
    out.sort_by(|a, b| b.score.cmp(&a.score));
    out.truncate(30);
    out
}

// ---------------------------------------------------------------------------
// Encrypted sync bundle (Phase 3, file-based; no server). Exports
// bookmarks/history/settings/workspaces + the already-encrypted vault
// file into one passphrase-encrypted file the user can move via USB or
// any cloud drive. Import merges (duplicates skipped). Server sync is a
// future design — see README. The bundle passphrase is independent of
// the vault master password.
// ---------------------------------------------------------------------------


/// Tab groups + open session for the sync bundle, so a fresh install
/// restores settings/history/bookmarks AND the tab layout.
fn sync_groups_session(state: &AppState) -> (serde_json::Value, serde_json::Value) {
    let inner = state.inner.lock().unwrap();
    let groups = serde_json::json!(inner.groups.iter().map(|g| serde_json::json!({
        "id": g.id, "name": g.name, "color": g.color, "collapsed": g.collapsed,
    })).collect::<Vec<_>>());
    let session = serde_json::json!(inner.tabs.iter()
        .filter(|t| t.url != "about:blank")
        .map(|t| serde_json::json!({
            "url": t.url, "title": t.title, "pinned": t.pinned,
            "groupId": t.group_id, "active": t.id == inner.active_id,
        })).collect::<Vec<_>>());
    (groups, session)
}

#[tauri::command]
fn export_sync_bundle(
    state: State<'_, Arc<AppState>>,
    path: String,
    passphrase: String,
) -> Result<String, String> {
    if passphrase.len() < 8 {
        return Err("bundle passphrase must be at least 8 characters".into());
    }
    let (bookmarks, settings, workspaces) = {
        let inner = state.inner.lock().unwrap();
        (
            inner.bookmarks.clone(),
            inner.settings.clone(),
            load_workspaces(&state.db.lock().unwrap()),
        )
    };
    let history: Vec<serde_json::Value> = {
        let conn = state.db.lock().unwrap();
        let mut v = Vec::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT url,title,visited_at FROM history ORDER BY visited_at DESC LIMIT 50000")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(serde_json::json!({
                    "url": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "visitedAt": r.get::<_, i64>(2)?,
                }))
            }) {
                v.extend(rows.flatten());
            }
        }
        v
    };
    let workspace_rows: Vec<serde_json::Value> = {
        let conn = state.db.lock().unwrap();
        let mut v = Vec::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT name,tabs_json,active_url,updated_at FROM workspaces")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(serde_json::json!({
                    "name": r.get::<_, String>(0)?,
                    "tabsJson": r.get::<_, String>(1)?,
                    "activeUrl": r.get::<_, String>(2)?,
                    "updatedAt": r.get::<_, i64>(3)?,
                }))
            }) {
                v.extend(rows.flatten());
            }
        }
        v
    };
    let _ = workspaces;
    let vault_file = std::fs::read_to_string(vault_path(&state)).ok();
    let payload = serde_json::json!({
        "exportedAt": now_secs(),
        "profile": state.profile_name,
        "bookmarks": bookmarks.iter().map(|b| serde_json::json!({
            "url": b.url, "title": b.title, "folder": b.folder })).collect::<Vec<_>>(),
        "history": history,
        "settings": settings,
        "workspaces": workspace_rows,
        "vaultFile": vault_file,
        "groups": sync_groups_session(&state).0,
        "session": sync_groups_session(&state).1,
    });
    let plaintext = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let (envelope, _k, _s) = encrypt_envelope("vayuna-sync", &passphrase, &plaintext)?;
    let dest = PathBuf::from(path.trim().trim_matches('"'));
    std::fs::write(&dest, envelope).map_err(|e| format!("cannot write bundle: {e}"))?;
    Ok(format!(
        "exported {} bookmarks, {} history entries, {} workspaces{}",
        bookmarks.len(),
        history.len(),
        workspace_rows.len(),
        if vault_file.is_some() { ", vault (still encrypted)" } else { "" }
    ))
}

#[tauri::command]
fn import_sync_bundle(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    path: String,
    passphrase: String,
    overwrite_vault: Option<bool>,
    apply_settings: Option<bool>,
) -> Result<String, String> {
    let raw = std::fs::read_to_string(path.trim().trim_matches('"'))
        .map_err(|e| format!("cannot read bundle: {e}"))?;
    let (plaintext, _k, _s) = decrypt_envelope("vayuna-sync", &passphrase, &raw)?;
    let payload: serde_json::Value = serde_json::from_slice(&plaintext)
        .map_err(|_| "bundle contents are corrupt".to_string())?;
    let mut bm_added = 0usize;
    let mut hist_added = 0usize;
    let mut ws_added = 0usize;
    {
        let conn = state.db.lock().unwrap();
        if let Some(list) = payload.get("bookmarks").and_then(|v| v.as_array()) {
            for b in list {
                if let (Some(url), title) = (
                    b.get("url").and_then(|x| x.as_str()),
                    b.get("title").and_then(|x| x.as_str()).unwrap_or(""),
                ) {
                    bm_added += conn
                        .execute(
                            "INSERT OR IGNORE INTO bookmarks(url,title,created_at,folder) VALUES(?1,?2,?3,?4)",
                            params![
                                url,
                                title,
                                now_secs(),
                                b.get("folder").and_then(|x| x.as_str()).unwrap_or("")
                            ],
                        )
                        .unwrap_or(0);
                }
            }
        }
        if let Some(list) = payload.get("history").and_then(|v| v.as_array()) {
            for h in list {
                if let Some(url) = h.get("url").and_then(|x| x.as_str()) {
                    let exists: bool = conn
                        .query_row(
                            "SELECT COUNT(*) FROM history WHERE url=?1",
                            params![url],
                            |r| r.get::<_, i64>(0),
                        )
                        .map(|c| c > 0)
                        .unwrap_or(false);
                    if !exists {
                        hist_added += conn
                            .execute(
                                "INSERT INTO history(url,title,visited_at) VALUES(?1,?2,?3)",
                                params![
                                    url,
                                    h.get("title").and_then(|x| x.as_str()).unwrap_or(""),
                                    h.get("visitedAt").and_then(|x| x.as_i64()).unwrap_or(0)
                                ],
                            )
                            .unwrap_or(0);
                    }
                }
            }
        }
        if let Some(list) = payload.get("workspaces").and_then(|v| v.as_array()) {
            for w in list {
                if let (Some(name), Some(tabs_json)) = (
                    w.get("name").and_then(|x| x.as_str()),
                    w.get("tabsJson").and_then(|x| x.as_str()),
                ) {
                    ws_added += conn
                        .execute(
                            "INSERT OR IGNORE INTO workspaces(name,tabs_json,active_url,updated_at)
                             VALUES(?1,?2,?3,?4)",
                            params![
                                name,
                                tabs_json,
                                w.get("activeUrl").and_then(|x| x.as_str()).unwrap_or(""),
                                w.get("updatedAt").and_then(|x| x.as_i64()).unwrap_or(0)
                            ],
                        )
                        .unwrap_or(0);
                }
            }
        }
        let bookmarks = load_bookmarks(&conn);
        drop(conn);
        state.inner.lock().unwrap().bookmarks = bookmarks;
    }
    if apply_settings.unwrap_or(false) {
        if let Some(sv) = payload.get("settings") {
            if let Ok(mut settings) = serde_json::from_value::<Settings>(sv.clone()) {
                migrate_settings(&mut settings);
                normalize_settings(&mut settings);
                let conn = state.db.lock().unwrap();
                save_settings(&conn, &settings);
                drop(conn);
                state.adblock_on.store(settings.adblock, Ordering::Relaxed);
                state.inner.lock().unwrap().settings = settings;
                layout(&app, &state);
            }
        }
    }
    let mut vault_note = String::new();
    if let Some(vault_file) = payload.get("vaultFile").and_then(|v| v.as_str()) {
        if !vault_path(&state).exists() || overwrite_vault.unwrap_or(false) {
            // Lock first: the in-memory key belongs to the old vault file.
            {
                let mut vault = state.vault.lock().unwrap();
                vault.key = None;
                vault.salt = None;
                vault.entries.clear();
                vault.unlocked_at = None;
            }
            std::fs::write(vault_path(&state), vault_file)
                .map_err(|e| format!("cannot restore vault: {e}"))?;
            vault_note = ", vault restored (locked; unlock with its master password)".into();
        } else {
            vault_note = ", vault NOT overwritten (existing vault kept)".into();
        }
    }
    // Fresh-install restore: tab groups + session, only when this
    // profile is essentially empty (never clobbers an active session).
    let mut session_note = String::new();
    {
        let fresh = {
            let inner = state.inner.lock().unwrap();
            inner.tabs.iter().all(|t| {
                t.url == "about:blank" || internal_page(&t.url).is_some()
            })
        };
        if fresh {
            if let Some(list) = payload.get("groups").and_then(|v| v.as_array()) {
                let mut inner = state.inner.lock().unwrap();
                for g in list {
                    let name = g.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    if !name.is_empty() && !inner.groups.iter().any(|x| x.name == name) {
                        let id = inner.next_group_id;
                        inner.next_group_id += 1;
                        inner.groups.push(TabGroup {
                            id,
                            name: name.to_string(),
                            color: g.get("color").and_then(|x| x.as_str()).unwrap_or("#9aa0a6").to_string(),
                            collapsed: g.get("collapsed").and_then(|x| x.as_bool()).unwrap_or(false),
                        });
                    }
                }
                drop(inner);
            }
            if let Some(list) = payload.get("session").and_then(|v| v.as_array()) {
                let mut restored = 0usize;
                for t in list.iter().take(30) {
                    if let Some(url) = t.get("url").and_then(|x| x.as_str()) {
                        new_tab_grouped(&app, &state, Some(url.to_string()), false, None);
                        restored += 1;
                    }
                }
                if restored > 0 {
                    session_note = format!(", restored {restored} session tabs");
                }
            }
        }
    }
    refresh_snapshot_caches(&state);
    emit_state(&app, &state);
    Ok(format!(
        "merged {bm_added} bookmarks, {hist_added} history entries, {ws_added} workspaces{vault_note}{session_note}. Restart Vayuna to apply everything cleanly."
    ))
}


// ---------------------------------------------------------------------------
// Feature batch: tab mute/duplicate/reorder, devtools, fullscreen, PiP,
// save page, clear browsing data, find count, extension catalog install,
// Google Drive appdata sync (OAuth PKCE, user-supplied client ID).
// ---------------------------------------------------------------------------

fn active_label_of(state: &AppState) -> Option<String> {
    let inner = state.inner.lock().unwrap();
    tab_label(&inner, inner.active_id)
}

#[tauri::command]
fn toggle_mute_tab(app: AppHandle, state: State<'_, Arc<AppState>>, id: u64) -> bool {
    let (muted, label) = {
        let mut inner = state.inner.lock().unwrap();
        let label = tab_label(&inner, id);
        match inner.tabs.iter_mut().find(|t| t.id == id) {
            Some(tab) => {
                tab.muted = !tab.muted;
                (tab.muted, label)
            }
            None => return false,
        }
    };
    #[cfg(windows)]
    if let Some(label) = label {
        if let Some(wv) = app.get_webview(&label) {
            let _ = wv.with_webview(move |w| unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
                use windows::core::Interface;
                if let Ok(core) = w.controller().CoreWebView2() {
                    if let Ok(c8) = core.cast::<ICoreWebView2_8>() {
                        let _ = c8.SetIsMuted(muted);
                    }
                }
            });
        }
    }
    #[cfg(not(windows))]
    let _ = &app;
    emit_state(&app, &state);
    muted
}

#[tauri::command]
fn duplicate_tab(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: u64,
) -> Result<(), String> {
    let (url, group_id) = {
        let inner = state.inner.lock().unwrap();
        let tab = inner.tabs.iter().find(|t| t.id == id).ok_or("tab not found")?;
        (tab.url.clone(), tab.group_id)
    };
    // Internal pages are singletons; duplicating focuses the existing tab.
    new_tab_grouped(&app, &state, Some(url), true, group_id)?;
    Ok(())
}

#[tauri::command]
fn reorder_tab(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: u64,
    to_index: usize,
) {
    {
        let mut inner = state.inner.lock().unwrap();
        if let Some(from) = inner.tabs.iter().position(|t| t.id == id) {
            let tab = inner.tabs.remove(from);
            let to = to_index.min(inner.tabs.len());
            inner.tabs.insert(to, tab);
        }
    }
    persist_session(&state);
    emit_state(&app, &state);
}

#[tauri::command]
fn open_devtools(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let label = active_label_of(&state).ok_or("no page tab active")?;
    let wv = app.get_webview(&label).ok_or("active webview missing")?;
    #[cfg(windows)]
    {
        let _ = wv.with_webview(|w| unsafe {
            if let Ok(core) = w.controller().CoreWebView2() {
                let _ = core.OpenDevToolsWindow();
            }
        });
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = wv;
        Err("DevTools is Windows/WebView2 only".into())
    }
}

/// Frameless window controls from the chrome UI (minimize / maximize /
/// close / drag). Acts on the window owning the calling chrome webview,
/// so main and incognito share it. Returns maximized state so the UI
/// can swap the maximize/restore glyph.
#[tauri::command]
fn window_control(webview: tauri::Webview, action: String) -> Result<bool, String> {
    let window = webview.window();
    match action.as_str() {
        "minimize" => window.minimize().map_err(|e| e.to_string())?,
        "toggle_maximize" => {
            if window.is_maximized().unwrap_or(false) {
                window.unmaximize().map_err(|e| e.to_string())?;
            } else {
                window.maximize().map_err(|e| e.to_string())?;
            }
        }
        "close" => window.close().map_err(|e| e.to_string())?,
        "start_dragging" => window.start_dragging().map_err(|e| e.to_string())?,
        "is_fullscreen" => return Ok(window.is_fullscreen().unwrap_or(false)),
        "state" => {}
        other => return Err(format!("unknown window action: {other}")),
    }
    Ok(window.is_maximized().unwrap_or(false))
}

#[tauri::command]
fn toggle_fullscreen(app: AppHandle) -> Result<bool, String> {
    let window = app.get_window("main").ok_or("main window missing")?;
    let now = window.is_fullscreen().map_err(|e| e.to_string())?;
    window.set_fullscreen(!now).map_err(|e| e.to_string())?;
    Ok(!now)
}

#[tauri::command]
fn picture_in_picture(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    eval_active(&app, &state, r#"(async()=>{const v=[...document.querySelectorAll('video')].sort((a,b)=>b.clientWidth*b.clientHeight-a.clientWidth*a.clientHeight)[0];if(!v)throw new Error('no video');if(document.pictureInPictureElement)await document.exitPictureInPicture();else await v.requestPictureInPicture();})().catch(()=>{})"#)
}

#[tauri::command]
fn save_page(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    // Serialize the live DOM and download it as a single HTML file via a
    // blob anchor, which flows through the normal download pipeline
    // (folder setting + progress + downloads list).
    eval_active(&app, &state, r#"(()=>{const html='<!doctype html>\n'+document.documentElement.outerHTML;const blob=new Blob([html],{type:'text/html'});const a=document.createElement('a');a.href=URL.createObjectURL(blob);a.download=(document.title||'page').replace(/[\\/:*?"<>|]/g,'_').slice(0,80)+'.html';document.body.appendChild(a);a.click();a.remove();setTimeout(()=>URL.revokeObjectURL(a.href),4000);})()"#)
}

#[tauri::command]
fn clear_browsing_data(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    history: bool,
    cache: bool,
    cookies: bool,
) -> Result<String, String> {
    if history {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute("DELETE FROM history", []);
    }
    #[cfg(windows)]
    {
        if let Some(chrome) = app.get_webview(CHROME_LABEL) {
            let _ = chrome.with_webview(move |w| unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::*;
                use windows::core::Interface;
                if let Ok(core) = w.controller().CoreWebView2() {
                    if let Ok(c2) = core.cast::<ICoreWebView2_13>() {
                        if let Ok(profile) = c2.Profile() {
                            if let Ok(p2) = profile.cast::<ICoreWebView2Profile2>() {
                                let mut kinds = COREWEBVIEW2_BROWSING_DATA_KINDS(0);
                                if history {
                                    kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY;
                                    kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY;
                                }
                                if cache {
                                    kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE;
                                    kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE;
                                }
                                if cookies {
                                    kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES;
                                    kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_DOM_STORAGE;
                                }
                                if kinds.0 != 0 {
                                    let handler =
                                        webview2_com::ClearBrowsingDataCompletedHandler::create(
                                            Box::new(|_| Ok(())),
                                        );
                                    let _ = p2.ClearBrowsingData(kinds, &handler);
                                }
                            }
                        }
                    }
                }
            });
        }
    }
    #[cfg(not(windows))]
    let _ = &app;
    emit_state(&app, &state);
    Ok("Browsing data cleared for the selected categories.".into())
}

/// Count find matches in the page (JS text scan; the COM Find API needs
/// ICoreWebView2_28+ and async match events — this is instant and honest
/// as an approximation: counts text-node occurrences, case-insensitive).
#[tauri::command]
async fn find_count(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    text: String,
) -> Result<i64, String> {
    let label = active_label_of(&state).ok_or("no page tab active")?;
    let wv = app.get_webview(&label).ok_or("active webview missing")?;
    let needle = serde_json::to_string(&text.to_lowercase()).unwrap_or_default();
    let js = format!(
        r#"(()=>{{const n={needle};if(!n)return 0;let c=0;const walk=document.createTreeWalker(document.body,NodeFilter.SHOW_TEXT);let node;while(node=walk.nextNode()){{const t=node.nodeValue.toLowerCase();let i=0;while((i=t.indexOf(n,i))>=0){{c++;i+=n.length;}}}}return c;}})()"#
    );
    let (tx, rx) = std::sync::mpsc::channel::<i64>();
    wv.eval_with_callback(&js, move |result| {
        let n = result.trim().parse::<i64>().unwrap_or(0);
        let _ = tx.send(n);
    })
    .map_err(|e| e.to_string())?;
    // eval callback runs on the main thread; this command is async so
    // blocking briefly on a worker thread is fine.
    Ok(rx.recv_timeout(Duration::from_secs(3)).unwrap_or(0))
}

// --- round 2: bookmark folders / reading list / download control /
// screenshot / per-site data / browser extension import scan ---

#[tauri::command]
fn set_bookmark_folder(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    id: i64,
    folder: String,
) {
    let folder = folder.trim().chars().take(60).collect::<String>();
    {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute(
            "UPDATE bookmarks SET folder=?1 WHERE id=?2",
            params![folder, id],
        );
    }
    {
        let mut inner = state.inner.lock().unwrap();
        if let Some(b) = inner.bookmarks.iter_mut().find(|b| b.id == id) {
            b.folder = folder;
        }
    }
    emit_state(&app, &state);
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadingItem {
    id: i64,
    url: String,
    title: String,
    added_at: i64,
    read: bool,
}

#[tauri::command]
fn reading_list(state: State<'_, Arc<AppState>>) -> Vec<ReadingItem> {
    let conn = state.db.lock().unwrap();
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id,url,title,added_at,read FROM reading_list ORDER BY read, added_at DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(ReadingItem {
                id: r.get(0)?,
                url: r.get(1)?,
                title: r.get(2)?,
                added_at: r.get(3)?,
                read: r.get::<_, i64>(4)? != 0,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

/// Add the active page to the reading list. Returns false for internal
/// pages / new tab (nothing to read later).
#[tauri::command]
fn reading_add_current(state: State<'_, Arc<AppState>>) -> bool {
    let (url, title) = {
        let inner = state.inner.lock().unwrap();
        match inner.tabs.iter().find(|t| t.id == inner.active_id) {
            Some(t) => (t.url.clone(), t.title.clone()),
            None => return false,
        }
    };
    if url == NEW_TAB_URL || url.starts_with("about:") || is_internal_url(&url) {
        return false;
    }
    let conn = state.db.lock().unwrap();
    conn.execute(
        "INSERT INTO reading_list(url,title,added_at,read) VALUES(?1,?2,?3,0)
         ON CONFLICT(url) DO UPDATE SET title=?2, added_at=?3, read=0",
        params![url, title, now_secs()],
    )
    .is_ok()
}

#[tauri::command]
fn reading_remove(state: State<'_, Arc<AppState>>, id: i64) {
    let conn = state.db.lock().unwrap();
    let _ = conn.execute("DELETE FROM reading_list WHERE id=?1", params![id]);
}

#[tauri::command]
fn reading_set_read(state: State<'_, Arc<AppState>>, id: i64, read: bool) {
    let conn = state.db.lock().unwrap();
    let _ = conn.execute(
        "UPDATE reading_list SET read=?1 WHERE id=?2",
        params![read as i64, id],
    );
}

/// Pause / resume / cancel a live download via its COM
/// DownloadOperation. Called back on the main thread (apartment).
#[tauri::command]
fn download_action(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    url: String,
    action: String,
) -> Result<String, String> {
    let new_state = match action.as_str() {
        "pause" => "paused",
        "resume" => "downloading",
        "cancel" => "cancelled",
        _ => return Err("unknown download action".into()),
    };
    #[cfg(windows)]
    {
        let op = {
            let ops = state.download_ops.lock().unwrap();
            ops.get(&url).map(|o| o.0.clone())
        };
        let Some(op) = op else {
            return Err("download is no longer active".into());
        };
        let action2 = action.clone();
        let op = DownloadOp(op);
        app.run_on_main_thread(move || {
            // Bind whole wrapper (Send) not the COM field (disjoint
            // closure capture would grab the non-Send interface).
            let op = op;
            unsafe {
                let _ = match action2.as_str() {
                    "pause" => op.0.Pause(),
                    "resume" => op.0.Resume(),
                    _ => op.0.Cancel(),
                };
            }
        })
        .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let _ = &app;
        return Err("download control needs Windows/WebView2".into());
    }
    {
        let mut inner = state.inner.lock().unwrap();
        if let Some(d) = inner
            .downloads
            .iter_mut()
            .find(|d| d.url == url && matches!(d.state.as_str(), "downloading" | "paused"))
        {
            d.state = new_state.into();
        }
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute(
            "UPDATE downloads SET state=?1 WHERE url=?2 AND state IN ('downloading','paused')",
            params![new_state, url],
        );
    }
    emit_state(&app, &state);
    Ok(new_state.into())
}

/// Screenshot the active page (visible viewport) as PNG into the
/// downloads folder, recorded in the downloads list like a download.
#[tauri::command]
fn screenshot_page(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<String, String> {
    let label = active_label_of(&state).ok_or("no page tab active")?;
    let (title, url) = {
        let inner = state.inner.lock().unwrap();
        inner
            .tabs
            .iter()
            .find(|t| t.id == inner.active_id)
            .map(|t| (t.title.clone(), t.url.clone()))
            .unwrap_or_default()
    };
    if is_internal_url(&url) || url == NEW_TAB_URL {
        return Err("nothing to screenshot on an internal page".into());
    }
    let dir = resolved_downloads_dir(&state);
    let _ = std::fs::create_dir_all(&dir);
    let stem: String = title
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(60)
        .collect();
    let filename = format!(
        "{}-{}.png",
        if stem.is_empty() { "screenshot".into() } else { stem },
        now_secs()
    );
    let path = unique_download_path(&dir, &filename);
    let filename = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or(filename);
    #[cfg(windows)]
    {
        let webview = app.get_webview(&label).ok_or("active webview missing")?;
        let app2 = app.clone();
        let state2 = state.inner().clone();
        let path2 = path.clone();
        let filename2 = filename.clone();
        let url2 = url.clone();
        let _ = webview.with_webview(move |w| unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::*;
            use windows::core::{Interface, HSTRING};
            use windows::Win32::UI::Shell::SHCreateStreamOnFileEx;
            // STGM_WRITE | STGM_SHARE_EXCLUSIVE | STGM_CREATE
            let stream = SHCreateStreamOnFileEx(
                &HSTRING::from(path2.to_string_lossy().as_ref()),
                0x0000_1011,
                0,
                true,
                None::<&windows::Win32::System::Com::IStream>,
            );
            if let (Ok(core), Ok(stream)) = (w.controller().CoreWebView2(), stream) {
                let app3 = app2.clone();
                let state3 = state2.clone();
                let path3 = path2.clone();
                let filename3 = filename2.clone();
                let url3 = url2.clone();
                // Keep the stream alive until capture completes.
                let stream_keep = stream.clone();
                let handler =
                    webview2_com::CapturePreviewCompletedHandler::create(Box::new(
                        move |hr| {
                            let _stream_keep = &stream_keep;
                            let ok = hr.is_ok();
                            let id = {
                                let conn = state3.db.lock().unwrap();
                                let _ = conn.execute(
                                    "INSERT INTO downloads(url,path,filename,state,started_at)
                                     VALUES(?1,?2,?3,?4,?5)",
                                    params![
                                        url3,
                                        path3.to_string_lossy(),
                                        filename3,
                                        if ok { "complete" } else { "failed" },
                                        now_secs()
                                    ],
                                );
                                conn.last_insert_rowid()
                            };
                            {
                                let mut inner = state3.inner.lock().unwrap();
                                inner.downloads.insert(
                                    0,
                                    Download {
                                        id,
                                        url: url3.clone(),
                                        path: path3.to_string_lossy().to_string(),
                                        filename: filename3.clone(),
                                        state: if ok { "complete" } else { "failed" }.into(),
                                        started_at: now_secs(),
                                        received_bytes: 0,
                                        total_bytes: 0,
                                    },
                                );
                            }
                            emit_state(&app3, &state3);
                            Ok(())
                        },
                    ));
                let _ = core.CapturePreview(
                    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                    &stream,
                    &handler,
                );
                let _ = core.cast::<ICoreWebView2>(); // keep Interface import used
            }
        });
        Ok(path.to_string_lossy().to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = (app, label, path);
        Err("screenshot needs Windows/WebView2".into())
    }
}


// --- site settings page (vayuna://sitesettings) + exports ---

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ZoomRule {
    host: String,
    factor: f64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SiteSettingsData {
    permissions: Vec<PermissionRule>,
    adblock_exceptions: Vec<String>,
    never_sleep: Vec<String>,
    zoom: Vec<ZoomRule>,
}

/// Everything vayuna://sitesettings lists, from the existing stores:
/// permissions table, adblock_exceptions, never_sleep, per-host zoom.
#[tauri::command]
fn site_settings_data(state: State<'_, Arc<AppState>>) -> SiteSettingsData {
    let (permissions, zoom) = {
        let conn = state.db.lock().unwrap();
        let mut permissions = Vec::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT host,kind,decision FROM permissions ORDER BY host, kind")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(PermissionRule {
                    host: r.get(0)?,
                    kind: r.get(1)?,
                    decision: r.get(2)?,
                })
            }) {
                permissions.extend(rows.flatten());
            }
        }
        let mut zoom = Vec::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT host,factor FROM zoom ORDER BY host")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(ZoomRule {
                    host: r.get(0)?,
                    factor: r.get(1)?,
                })
            }) {
                zoom.extend(rows.flatten());
            }
        }
        (permissions, zoom)
    };
    let inner = state.inner.lock().unwrap();
    let mut adblock_exceptions: Vec<String> =
        inner.adblock_disabled_sites.iter().cloned().collect();
    adblock_exceptions.sort();
    let mut never_sleep: Vec<String> = inner.never_sleep.iter().cloned().collect();
    never_sleep.sort();
    SiteSettingsData {
        permissions,
        adblock_exceptions,
        never_sleep,
        zoom,
    }
}

/// Explicit set (not toggle) so the site-settings add form can never
/// accidentally remove an existing rule.
#[tauri::command]
fn set_never_sleep(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    host: String,
    enabled: bool,
) {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return;
    }
    {
        let mut inner = state.inner.lock().unwrap();
        if enabled {
            inner.never_sleep.insert(host.clone());
        } else {
            inner.never_sleep.remove(&host);
        }
    }
    let conn = state.db.lock().unwrap();
    if enabled {
        let _ = conn.execute(
            "INSERT OR IGNORE INTO never_sleep(host) VALUES(?1)",
            params![host],
        );
    } else {
        let _ = conn.execute("DELETE FROM never_sleep WHERE host=?1", params![host]);
    }
    drop(conn);
    emit_state(&app, &state);
}

#[tauri::command]
fn set_adblock_exception(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    host: String,
    enabled: bool,
) {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return;
    }
    {
        let mut inner = state.inner.lock().unwrap();
        if enabled {
            inner.adblock_disabled_sites.insert(host.clone());
        } else {
            inner.adblock_disabled_sites.remove(&host);
        }
    }
    let conn = state.db.lock().unwrap();
    if enabled {
        let _ = conn.execute(
            "INSERT OR IGNORE INTO adblock_exceptions(host) VALUES(?1)",
            params![host],
        );
    } else {
        let _ = conn.execute(
            "DELETE FROM adblock_exceptions WHERE host=?1",
            params![host],
        );
    }
    drop(conn);
    emit_state(&app, &state);
}

/// Forget a per-host zoom override; the page-zoom default applies.
#[tauri::command]
fn remove_zoom(app: AppHandle, state: State<'_, Arc<AppState>>, host: String) {
    let host = host.trim().to_ascii_lowercase();
    {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute("DELETE FROM zoom WHERE host=?1", params![host]);
    }
    state.inner.lock().unwrap().zoom_cache.remove(&host);
    let (label, default_zoom) = {
        let inner = state.inner.lock().unwrap();
        let active = inner.tabs.iter().find(|t| t.id == inner.active_id);
        let label = active
            .filter(|t| host_of(&t.url).as_deref() == Some(host.as_str()))
            .and_then(|t| t.label.clone());
        (label, default_zoom_factor(&inner.settings))
    };
    if let Some(label) = label {
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.set_zoom(default_zoom);
        }
    }
    emit_state(&app, &state);
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Netscape bookmark file (the format Chrome/Firefox import):
/// top-level bookmarks plus one <H3> folder per Vayuna folder,
/// all under a "Bookmarks bar" root folder.
fn netscape_bookmarks_html(rows: &[(String, String, String, i64)]) -> String {
    let mut out = String::from(
        "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\
         <!-- This is an automatically generated file.\n\
              It will be read and overwritten.\n\
              DO NOT EDIT! -->\n\
         <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
         <TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n\
         <DT><H3>Bookmarks bar</H3>\n<DL><p>\n",
    );
    let item = |out: &mut String, url: &str, title: &str, created: i64| {
        out.push_str(&format!(
            "<DT><A HREF=\"{}\" ADD_DATE=\"{}\">{}</A>\n",
            escape_html(url),
            created,
            escape_html(if title.is_empty() { url } else { title })
        ));
    };
    for (url, title, _folder, created) in rows.iter().filter(|r| r.2.is_empty()) {
        item(&mut out, url, title, *created);
    }
    let mut folders: Vec<&str> = rows
        .iter()
        .map(|r| r.2.as_str())
        .filter(|f| !f.is_empty())
        .collect();
    folders.sort_unstable();
    folders.dedup();
    for folder in folders {
        out.push_str(&format!(
            "<DT><H3>{}</H3>\n<DL><p>\n",
            escape_html(folder)
        ));
        for (url, title, _, created) in rows.iter().filter(|r| r.2 == folder) {
            item(&mut out, url, title, *created);
        }
        out.push_str("</DL><p>\n");
    }
    out.push_str("</DL><p>\n</DL><p>\n");
    out
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn history_csv(rows: &[(String, String, i64)]) -> String {
    let mut out = String::from("url,title,visited_at\n");
    for (url, title, visited_at) in rows {
        out.push_str(&format!(
            "{},{},{}\n",
            csv_field(url),
            csv_field(title),
            visited_at
        ));
    }
    out
}

/// Write an export file into the downloads folder and record it in
/// the downloads list (like screenshot_page), so it is findable.
fn record_export(
    app: &AppHandle,
    state: &AppState,
    filename: &str,
    contents: &str,
    source: &str,
) -> Result<String, String> {
    let dir = resolved_downloads_dir(state);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = unique_download_path(&dir, filename);
    std::fs::write(&path, contents).map_err(|e| e.to_string())?;
    let filename = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| filename.to_string());
    let id = {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO downloads(url,path,filename,state,started_at)
             VALUES(?1,?2,?3,'complete',?4)",
            params![source, path.to_string_lossy(), filename, now_secs()],
        );
        conn.last_insert_rowid()
    };
    {
        let mut inner = state.inner.lock().unwrap();
        inner.downloads.insert(
            0,
            Download {
                id,
                url: source.to_string(),
                path: path.to_string_lossy().to_string(),
                filename,
                state: "complete".into(),
                started_at: now_secs(),
                received_bytes: contents.len() as i64,
                total_bytes: contents.len() as i64,
            },
        );
    }
    emit_state(app, state);
    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
fn export_bookmarks(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<String, String> {
    let rows: Vec<(String, String, String, i64)> = {
        let conn = state.db.lock().unwrap();
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT url,title,folder,created_at FROM bookmarks ORDER BY folder, created_at",
        ) {
            if let Ok(mapped) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, i64>(3)?,
                ))
            }) {
                out.extend(mapped.flatten());
            }
        }
        out
    };
    if rows.is_empty() {
        return Err("no bookmarks to export".into());
    }
    let html = netscape_bookmarks_html(&rows);
    record_export(
        &app,
        &state,
        &format!("vayuna-bookmarks-{}.html", now_secs()),
        &html,
        "vayuna://bookmarks",
    )
}

#[tauri::command]
fn export_history(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    format: String,
) -> Result<String, String> {
    let rows: Vec<(String, String, i64)> = {
        let conn = state.db.lock().unwrap();
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT url,title,visited_at FROM history ORDER BY visited_at DESC",
        ) {
            if let Ok(mapped) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            }) {
                out.extend(mapped.flatten());
            }
        }
        out
    };
    if rows.is_empty() {
        return Err("no history to export".into());
    }
    let (filename, contents) = if format == "csv" {
        (
            format!("vayuna-history-{}.csv", now_secs()),
            history_csv(&rows),
        )
    } else {
        let json = serde_json::to_string_pretty(
            &rows
                .iter()
                .map(|(url, title, visited_at)| {
                    serde_json::json!({
                        "url": url,
                        "title": title,
                        "visitedAt": visited_at,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .map_err(|e| e.to_string())?;
        (format!("vayuna-history-{}.json", now_secs()), json)
    };
    record_export(&app, &state, &filename, &contents, "vayuna://history")
}

/// Clear cookies for one host (site-info "clear site data"). Also drops
/// remembered permissions + adblock exception for the host so the site
/// starts truly fresh.
#[tauri::command]
fn clear_site_data(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    host: String,
) -> Result<String, String> {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return Err("no host".into());
    }
    {
        let conn = state.db.lock().unwrap();
        let _ = conn.execute("DELETE FROM permissions WHERE host=?1", params![host]);
        let _ = conn.execute(
            "DELETE FROM adblock_exceptions WHERE host=?1",
            params![host],
        );
    }
    state
        .inner
        .lock()
        .unwrap()
        .adblock_disabled_sites
        .remove(&host);
    #[cfg(windows)]
    {
        if let Some(chrome) = app.get_webview(CHROME_LABEL) {
            let host2 = host.clone();
            let _ = chrome.with_webview(move |w| unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::*;
                use windows::core::{Interface, HSTRING};
                if let Ok(core) = w.controller().CoreWebView2() {
                    if let Ok(c2) = core.cast::<ICoreWebView2_2>() {
                        if let Ok(cm) = c2.CookieManager() {
                            // DeleteCookiesWithDomainAndPath needs a cookie
                            // name; enumerate the host's cookies and delete
                            // each one instead (both schemes).
                            for scheme in ["https", "http"] {
                                let cm2 = cm.clone();
                                let handler =
                                    webview2_com::GetCookiesCompletedHandler::create(
                                        Box::new(move |result, list| {
                                            if result.is_ok() {
                                                if let Some(list) = list {
                                                    let mut count = 0u32;
                                                    let _ = list.Count(&mut count);
                                                    for i in 0..count {
                                                        if let Ok(cookie) =
                                                            list.GetValueAtIndex(i)
                                                        {
                                                            let _ = cm2.DeleteCookie(&cookie);
                                                        }
                                                    }
                                                }
                                            }
                                            Ok(())
                                        }),
                                    );
                                let uri = format!("{scheme}://{host2}/");
                                let _ = cm.GetCookies(&HSTRING::from(uri.as_str()), &handler);
                            }
                        }
                    }
                }
            });
        }
    }
    #[cfg(not(windows))]
    let _ = &app;
    emit_state(&app, &state);
    Ok(format!(
        "Cookies, permissions and adblock exception cleared for {host}. Reload the page to see the effect."
    ))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FoundExtension {
    browser: String,
    profile: String,
    ext_id: String,
    name: String,
    version: String,
    manifest_version: u32,
    path: String,
    already_installed: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionScan {
    browser: String,
    user_data_dir: String,
    found: Vec<FoundExtension>,
    error: String,
}

/// Scan another Chromium browser's profile(s) for installed extensions
/// (Thorium first — benchmark parity with the same extension set).
/// Install happens through the existing install_extension path, which
/// copies the folder into Vayuna's profile; the source browser's files
/// are only read.
#[tauri::command]
fn scan_browser_extensions(
    state: State<'_, Arc<AppState>>,
    browser: String,
) -> ExtensionScan {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let (label, rel) = match browser.as_str() {
        "chrome" => ("Chrome", "Google\\Chrome\\User Data"),
        "edge" => ("Edge", "Microsoft\\Edge\\User Data"),
        "brave" => ("Brave", "BraveSoftware\\Brave-Browser\\User Data"),
        _ => ("Thorium", "Thorium\\User Data"),
    };
    let root = PathBuf::from(&local).join(rel);
    let mut scan = ExtensionScan {
        browser: label.into(),
        user_data_dir: root.to_string_lossy().to_string(),
        found: Vec::new(),
        error: String::new(),
    };
    if local.is_empty() || !root.is_dir() {
        scan.error = format!(
            "{label} user data not found at {} — is {label} installed for this Windows user?",
            root.display()
        );
        return scan;
    }
    let installed_names: HashSet<String> = {
        let conn = state.db.lock().unwrap();
        load_extensions(&conn)
            .into_iter()
            .map(|e| e.name.to_ascii_lowercase())
            .collect()
    };
    // Profiles: Default + "Profile *"
    let mut profiles: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if (name == "Default" || name.starts_with("Profile ")) && e.path().is_dir() {
                profiles.push(e.path());
            }
        }
    }
    profiles.sort();
    for profile in profiles {
        let profile_name = profile
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext_root = profile.join("Extensions");
        let Ok(ids) = std::fs::read_dir(&ext_root) else {
            continue;
        };
        for id_entry in ids.flatten() {
            let ext_id = id_entry.file_name().to_string_lossy().to_string();
            if ext_id == "Temp" || !id_entry.path().is_dir() {
                continue;
            }
            // Version subfolders; pick the newest by folder name sort
            // (Chromium version dirs sort acceptably for this purpose,
            // and manifest version is what we display).
            let mut versions: Vec<PathBuf> = std::fs::read_dir(id_entry.path())
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.path())
                        .filter(|p| p.join("manifest.json").exists())
                        .collect()
                })
                .unwrap_or_default();
            versions.sort();
            let Some(dir) = versions.pop() else { continue };
            let Ok((name, version, mv)) = parse_manifest(&dir) else {
                continue;
            };
            scan.found.push(FoundExtension {
                browser: label.into(),
                profile: profile_name.clone(),
                ext_id,
                already_installed: installed_names
                    .contains(&name.to_ascii_lowercase()),
                name,
                version,
                manifest_version: mv,
                path: dir.to_string_lossy().to_string(),
            });
        }
    }
    scan.found
        .sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    scan
}

// --- extension catalog (curated MV3, official release downloads) ---

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CatalogEntry {
    id: String,
    name: String,
    description: String,
    mv: u32,
    /// Direct official download URL, or empty = link-only entry.
    download_url: String,
    page_url: String,
    note: String,
}

fn extension_catalog() -> Vec<CatalogEntry> {
    vec![
        CatalogEntry {
            id: "ublock-origin-lite".into(),
            name: "uBlock Origin Lite".into(),
            description: "MV3 ad/tracker blocker using declarativeNetRequest — the uBO edition that works in WebView2.".into(),
            mv: 3,
            download_url: String::new(),
            page_url: "https://github.com/uBlockOrigin/uBOL-home/releases".into(),
            note: "Download the latest .zip from Releases, then Install from file below (or paste its path).".into(),
        },
        CatalogEntry {
            id: "dark-reader".into(),
            name: "Dark Reader".into(),
            description: "Dark mode for every website. MV3 builds available from the project releases.".into(),
            mv: 3,
            download_url: String::new(),
            page_url: "https://github.com/darkreader/darkreader/releases".into(),
            note: "Grab the chrome-mv3 build zip from Releases, then install from file.".into(),
        },
        CatalogEntry {
            id: "sponsorblock".into(),
            name: "SponsorBlock".into(),
            description: "Skip sponsor segments on YouTube. Check the release assets for an MV3 build.".into(),
            mv: 3,
            download_url: String::new(),
            page_url: "https://github.com/ajayyy/SponsorBlock/releases".into(),
            note: "MV3 availability varies by release; if only MV2 is offered it will not load in WebView2.".into(),
        },
        CatalogEntry {
            id: "return-youtube-dislike".into(),
            name: "Return YouTube Dislike".into(),
            description: "Restore dislike counts on YouTube.".into(),
            mv: 3,
            download_url: String::new(),
            page_url: "https://github.com/Anarios/return-youtube-dislike/releases".into(),
            note: "Use the Chrome/MV3 zip from Releases if present.".into(),
        },
        CatalogEntry {
            id: "violentmonkey".into(),
            name: "Violentmonkey".into(),
            description: "Userscript manager. MV3 support is experimental upstream.".into(),
            mv: 3,
            download_url: String::new(),
            page_url: "https://github.com/violentmonkey/violentmonkey/releases".into(),
            note: "Userscript injection may be limited by WebView2's MV3 subset — test after install.".into(),
        },
        CatalogEntry {
            id: "ublock-origin".into(),
            name: "uBlock Origin (full)".into(),
            description: "The classic MV2 blocker. Listed for honesty: it does NOT run normally in WebView2.".into(),
            mv: 2,
            download_url: String::new(),
            page_url: "https://github.com/gorhill/uBlock/releases".into(),
            note: "Incompatible — use uBlock Origin Lite + Vayuna native blocking instead.".into(),
        },
    ]
}

#[tauri::command]
fn list_extension_catalog() -> Vec<CatalogEntry> {
    extension_catalog()
}

/// Download an extension archive from a URL (explicit user click only)
/// and install it through the normal install path.
#[tauri::command]
async fn install_extension_from_url(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    url: String,
) -> Result<ExtensionInfo, String> {
    let url = url.trim().to_string();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("URL must start with https://".into());
    }
    let staging = extensions_dir(&state).join(".download");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let file = staging.join("extension.zip");
    let output = std::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "120", "-o"])
        .arg(&file)
        .arg(&url)
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "download failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    install_extension(app, state, file.to_string_lossy().to_string()).await
}

// --- Google Drive appdata sync (OAuth 2.0 PKCE, no Vayuna server) ---
//
// Chrome Sync is private to Google Chrome; no third-party browser can
// use it. This syncs the existing passphrase-encrypted bundle to the
// user's OWN Google Drive app-data folder with the single
// drive.appdata scope. The user supplies their own OAuth client ID
// (free, Google Cloud Console > Desktop app). Refresh token is stored
// in the profile data dir; the bundle itself stays passphrase-encrypted
// and the vault inside it stays separately encrypted.

fn google_sync_file(state: &AppState) -> PathBuf {
    state.data_dir.join("google-sync.json")
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct GoogleSyncStatus {
    connected: bool,
    email: String,
    has_client_id: bool,
}

fn read_google_sync(state: &AppState) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(google_sync_file(state)).ok()?;
    serde_json::from_str(&raw).ok()
}

#[tauri::command]
fn google_sync_status(state: State<'_, Arc<AppState>>) -> GoogleSyncStatus {
    let saved = read_google_sync(&state);
    let has_client_id = {
        let inner = state.inner.lock().unwrap();
        !inner.settings.google_client_id.trim().is_empty()
    };
    GoogleSyncStatus {
        connected: saved
            .as_ref()
            .and_then(|v| v.get("refreshToken"))
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false),
        email: saved
            .as_ref()
            .and_then(|v| v.get("email"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        has_client_id,
    }
}

fn percent_encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn base64_url(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(CHARS[(n >> 18) as usize & 63] as char);
        out.push(CHARS[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(CHARS[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(CHARS[n as usize & 63] as char);
        }
    }
    out
}

/// curl with secrets passed via stdin config (-K -) so tokens do not
/// appear in the process list. Returns stdout bytes.
fn curl_request(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    content_type: Option<&str>,
    body: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-fsSL", "--max-time", "60", "-X", method, "-K", "-"]);
    if body.is_some() {
        cmd.args(["--data-binary", "@-"]);
    }
    cmd.arg(url);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cannot run curl: {e}"))?;
    {
        let mut stdin = child.stdin.take().ok_or("curl stdin unavailable")?;
        let mut config = String::new();
        if let Some(token) = bearer {
            config.push_str(&format!("header = \"Authorization: Bearer {token}\"\n"));
        }
        if let Some(ct) = content_type {
            config.push_str(&format!("header = \"Content-Type: {ct}\"\n"));
        }
        // -K config is read first; body follows on the same stdin only
        // when curl reads config from a file, so instead pass body via a
        // temp approach: config via stdin conflicts with --data-binary @-.
        // Workaround: write config, and if body exists it was already
        // appended after config — curl would misparse. So for body
        // requests we use a header file approach below.
        let _ = stdin.write_all(config.as_bytes());
        if let Some(bytes) = body {
            // NOTE: unreachable in practice — see curl_request_body.
            let _ = stdin.write_all(bytes);
        }
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "request failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

/// POST/PUT/PATCH with a body: body goes to a temp file (0600-ish in the
/// profile dir), bearer token via -K stdin config.
fn curl_request_body(
    state: &AppState,
    method: &str,
    url: &str,
    bearer: Option<&str>,
    content_type: &str,
    body: &[u8],
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let tmp = state.data_dir.join(".curl-body.tmp");
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-fsSL", "--max-time", "120", "-X", method, "-K", "-"]);
    cmd.arg("--data-binary").arg(format!("@{}", tmp.display()));
    cmd.arg(url);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cannot run curl: {e}"))?;
    {
        let mut stdin = child.stdin.take().ok_or("curl stdin unavailable")?;
        let mut config = format!("header = \"Content-Type: {content_type}\"\n");
        if let Some(token) = bearer {
            config.push_str(&format!("header = \"Authorization: Bearer {token}\"\n"));
        }
        let _ = stdin.write_all(config.as_bytes());
    }
    let output = child.wait_with_output().map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&tmp);
    let output = output?;
    if !output.status.success() {
        return Err(format!(
            "request failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn google_access_token(state: &AppState) -> Result<String, String> {
    let saved = read_google_sync(state).ok_or("Google sync is not connected")?;
    let refresh = saved
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("Google sync is not connected")?
        .to_string();
    let client_id = {
        let inner = state.inner.lock().unwrap();
        inner.settings.google_client_id.trim().to_string()
    };
    if client_id.is_empty() {
        return Err("set your Google OAuth client ID in Settings first".into());
    }
    let form = format!(
        "client_id={}&refresh_token={}&grant_type=refresh_token",
        percent_encode_component(&client_id),
        percent_encode_component(&refresh)
    );
    let raw = curl_request_body(
        state,
        "POST",
        "https://oauth2.googleapis.com/token",
        None,
        "application/x-www-form-urlencoded",
        form.as_bytes(),
    )?;
    let json: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|_| "Google token response was not JSON".to_string())?;
    json.get("access_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            format!(
                "Google token refresh failed: {}",
                json.get("error_description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error")
            )
        })
}

#[tauri::command]
async fn google_sync_connect(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<String, String> {
    let client_id = {
        let inner = state.inner.lock().unwrap();
        inner.settings.google_client_id.trim().to_string()
    };
    if client_id.is_empty() {
        return Err("paste your Google OAuth client ID first (free: Google Cloud Console → APIs & Services → Credentials → OAuth client ID → Desktop app; enable the Drive API)".into());
    }
    // PKCE verifier/challenge.
    let verifier = {
        use rand::RngCore;
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        base64_url(&bytes)
    };
    let challenge = {
        use sha2::{Digest, Sha256};
        base64_url(&Sha256::digest(verifier.as_bytes()))
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("cannot open loopback listener: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}");
    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256&access_type=offline&prompt=consent",
        percent_encode_component(&client_id),
        percent_encode_component(&redirect),
        percent_encode_component("https://www.googleapis.com/auth/drive.appdata openid email"),
        challenge
    );
    // Open in the system browser so the user signs in outside Vayuna.
    open_path(&auth_url)?;
    listener
        .set_nonblocking(false)
        .map_err(|e| e.to_string())?;
    // Wait up to 3 minutes for the redirect.
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut code: Option<String> = None;
    listener
        .set_nonblocking(true)
        .map_err(|e| e.to_string())?;
    while Instant::now() < deadline && code.is_none() {
        match listener.accept() {
            Ok((mut stream, _)) => {
                use std::io::{Read, Write};
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some(start) = req.find("code=") {
                    let rest = &req[start + 5..];
                    let end = rest
                        .find(|c: char| c == '&' || c.is_whitespace())
                        .unwrap_or(rest.len());
                    code = Some(rest[..end].replace("%2F", "/"));
                }
                let body = "<html><body style=\"font-family:sans-serif;background:#111;color:#e8eaed\"><h2>Vayuna connected.</h2><p>You can close this tab and return to Vayuna.</p></body></html>";
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                );
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(format!("loopback listener failed: {e}")),
        }
    }
    let code = code.ok_or("timed out waiting for Google sign-in (3 minutes)")?;
    let form = format!(
        "client_id={}&code={}&code_verifier={}&grant_type=authorization_code&redirect_uri={}",
        percent_encode_component(&client_id),
        percent_encode_component(&code),
        percent_encode_component(&verifier),
        percent_encode_component(&redirect)
    );
    let raw = curl_request_body(
        &state,
        "POST",
        "https://oauth2.googleapis.com/token",
        None,
        "application/x-www-form-urlencoded",
        form.as_bytes(),
    )?;
    let json: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|_| "Google token response was not JSON".to_string())?;
    let access = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or("Google did not return an access token")?
        .to_string();
    let refresh = json
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .ok_or("Google did not return a refresh token (revoke prior access and retry)")?
        .to_string();
    let email = curl_request(
        "GET",
        "https://openidconnect.googleapis.com/v1/userinfo",
        Some(&access),
        None,
        None,
    )
    .ok()
    .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
    .and_then(|v| v.get("email").and_then(|e| e.as_str()).map(|s| s.to_string()))
    .unwrap_or_default();
    let saved = serde_json::json!({ "refreshToken": refresh, "email": email });
    std::fs::write(
        google_sync_file(&state),
        serde_json::to_string(&saved).unwrap_or_default(),
    )
    .map_err(|e| e.to_string())?;
    emit_state(&app, &state);
    Ok(format!(
        "Connected{} — sync uploads only the passphrase-encrypted bundle to your Drive app-data folder.",
        if email.is_empty() { String::new() } else { format!(" as {email}") }
    ))
}

#[tauri::command]
fn google_sync_disconnect(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    let _ = std::fs::remove_file(google_sync_file(&state));
    Ok("Disconnected. The bundle in your Drive app-data folder was left untouched; delete it in Drive if you want it gone.".into())
}

fn drive_find_bundle(_state: &AppState, token: &str) -> Result<Option<String>, String> {
    let q = percent_encode_component("name='vayuna-sync.vayuna'");
    let url = format!(
        "https://www.googleapis.com/drive/v3/files?spaces=appDataFolder&q={q}&fields=files(id,name,modifiedTime)"
    );
    let raw = curl_request("GET", &url, Some(token), None, None)?;
    let json: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|_| "Drive response was not JSON".to_string())?;
    Ok(json
        .get("files")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|f| f.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string()))
}

/// Build the encrypted bundle bytes (shared by file export + Drive sync).
fn build_sync_bundle(state: &AppState, passphrase: &str) -> Result<(String, usize, usize, usize, bool), String> {
    if passphrase.len() < 8 {
        return Err("bundle passphrase must be at least 8 characters".into());
    }
    let (bookmarks, settings) = {
        let inner = state.inner.lock().unwrap();
        (inner.bookmarks.clone(), inner.settings.clone())
    };
    let history: Vec<serde_json::Value> = {
        let conn = state.db.lock().unwrap();
        let mut v = Vec::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT url,title,visited_at FROM history ORDER BY visited_at DESC LIMIT 50000")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(serde_json::json!({
                    "url": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "visitedAt": r.get::<_, i64>(2)?,
                }))
            }) {
                v.extend(rows.flatten());
            }
        }
        v
    };
    let workspace_rows: Vec<serde_json::Value> = {
        let conn = state.db.lock().unwrap();
        let mut v = Vec::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT name,tabs_json,active_url,updated_at FROM workspaces")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(serde_json::json!({
                    "name": r.get::<_, String>(0)?,
                    "tabsJson": r.get::<_, String>(1)?,
                    "activeUrl": r.get::<_, String>(2)?,
                    "updatedAt": r.get::<_, i64>(3)?,
                }))
            }) {
                v.extend(rows.flatten());
            }
        }
        v
    };
    let vault_file = std::fs::read_to_string(vault_path(state)).ok();
    let payload = serde_json::json!({
        "exportedAt": now_secs(),
        "profile": state.profile_name,
        "bookmarks": bookmarks.iter().map(|b| serde_json::json!({
            "url": b.url, "title": b.title, "folder": b.folder })).collect::<Vec<_>>(),
        "history": history,
        "settings": settings,
        "workspaces": workspace_rows,
        "vaultFile": vault_file,
        "groups": sync_groups_session(&state).0,
        "session": sync_groups_session(&state).1,
    });
    let counts = (bookmarks.len(), history.len(), workspace_rows.len(), vault_file.is_some());
    let plaintext = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let (envelope, _k, _s) = encrypt_envelope("vayuna-sync", passphrase, &plaintext)?;
    Ok((envelope, counts.0, counts.1, counts.2, counts.3))
}

#[tauri::command]
async fn google_sync_push(
    state: State<'_, Arc<AppState>>,
    passphrase: String,
) -> Result<String, String> {
    let token = google_access_token(&state)?;
    let (envelope, bm, hist, ws, vault) = build_sync_bundle(&state, &passphrase)?;
    match drive_find_bundle(&state, &token)? {
        Some(id) => {
            curl_request_body(
                &state,
                "PATCH",
                &format!("https://www.googleapis.com/upload/drive/v3/files/{id}?uploadType=media"),
                Some(&token),
                "application/octet-stream",
                envelope.as_bytes(),
            )?;
        }
        None => {
            let boundary = "vayuna-sync-boundary";
            let metadata = r#"{"name":"vayuna-sync.vayuna","parents":["appDataFolder"]}"#;
            let mut body = Vec::new();
            body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
            body.extend_from_slice(envelope.as_bytes());
            body.extend_from_slice(format!("\r\n--{boundary}--").as_bytes());
            curl_request_body(
                &state,
                "POST",
                "https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart",
                Some(&token),
                &format!("multipart/related; boundary={boundary}"),
                &body,
            )?;
        }
    }
    Ok(format!(
        "Uploaded encrypted bundle to your Drive app-data folder ({bm} bookmarks, {hist} history, {ws} workspaces{}).",
        if vault { ", vault still encrypted" } else { "" }
    ))
}

#[tauri::command]
async fn google_sync_pull(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    passphrase: String,
    overwrite_vault: Option<bool>,
    apply_settings: Option<bool>,
) -> Result<String, String> {
    let token = google_access_token(&state)?;
    let id = drive_find_bundle(&state, &token)?
        .ok_or("no vayuna-sync.vayuna bundle in your Drive app-data folder yet — push from the other device first")?;
    let raw = curl_request(
        "GET",
        &format!("https://www.googleapis.com/drive/v3/files/{id}?alt=media"),
        Some(&token),
        None,
        None,
    )?;
    let tmp = state.data_dir.join(".google-sync-pull.tmp");
    std::fs::write(&tmp, &raw).map_err(|e| e.to_string())?;
    let result = import_sync_bundle(
        app,
        state,
        tmp.to_string_lossy().to_string(),
        passphrase,
        overwrite_vault,
        apply_settings,
    );
    let _ = std::fs::remove_file(&tmp);
    result
}



// --- sync providers over the same encrypted bundle ---
// (a) local folder (Syncthing/Dropbox/OneDrive folder — zero server,
//     zero account), (b) WebDAV (Nextcloud/ownCloud), (c) Google Drive
//     appdata above. All optional, off by default, no telemetry. The
//     bundle is passphrase-encrypted before it leaves this machine.

fn device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "device".into())
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

fn sync_folder_path(state: &AppState) -> Result<PathBuf, String> {
    let folder = {
        let inner = state.inner.lock().unwrap();
        inner.settings.sync_folder.trim().trim_matches('"').to_string()
    };
    if folder.is_empty() {
        return Err("choose a sync folder in Settings first (e.g. your Syncthing folder)".into());
    }
    let dir = PathBuf::from(folder);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create sync folder: {e}"))?;
    Ok(dir)
}

fn newest_bundle_in(dir: &std::path::Path) -> Option<(PathBuf, std::time::SystemTime)> {
    let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if name.starts_with("vayuna-sync") && name.ends_with(".vayuna") && !name.contains(".bak") {
                if let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) {
                    if best.as_ref().map(|(_, t)| mtime > *t).unwrap_or(true) {
                        best = Some((path, mtime));
                    }
                }
            }
        }
    }
    best
}

#[tauri::command]
fn sync_folder_push(state: State<'_, Arc<AppState>>, passphrase: String) -> Result<String, String> {
    let dir = sync_folder_path(&state)?;
    let (envelope, bm, hist, ws, vault) = build_sync_bundle(&state, &passphrase)?;
    let dest = dir.join(format!("vayuna-sync-{}.vayuna", device_name()));
    // Conflict guard: if a newer bundle from another device exists,
    // back it up before overwriting the shared name space.
    if let Some((newest, _)) = newest_bundle_in(&dir) {
        if newest != dest {
            let backup = dir.join(format!(
                "vayuna-sync-backup-{}.vayuna.bak",
                now_secs()
            ));
            let _ = std::fs::copy(&newest, &backup);
        }
    }
    std::fs::write(&dest, envelope).map_err(|e| format!("cannot write bundle: {e}"))?;
    Ok(format!(
        "Wrote encrypted bundle to {} ({bm} bookmarks, {hist} history, {ws} workspaces{}). Your folder sync (Syncthing/Dropbox/…) carries it to other devices.",
        dest.display(),
        if vault { ", vault still encrypted" } else { "" }
    ))
}

#[tauri::command]
fn sync_folder_pull(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    passphrase: String,
    overwrite_vault: Option<bool>,
    apply_settings: Option<bool>,
) -> Result<String, String> {
    let dir = sync_folder_path(&state)?;
    let (newest, _) = newest_bundle_in(&dir)
        .ok_or("no vayuna-sync bundle found in the sync folder yet — push from another device first")?;
    import_sync_bundle(
        app,
        state,
        newest.to_string_lossy().to_string(),
        passphrase,
        overwrite_vault,
        apply_settings,
    )
    .map(|msg| format!("From {}: {msg}", newest.display()))
}

fn webdav_config(state: &AppState) -> Result<(String, String, String), String> {
    let inner = state.inner.lock().unwrap();
    let url = inner.settings.webdav_url.trim().trim_end_matches('/').to_string();
    let user = inner.settings.webdav_user.trim().to_string();
    let pass = inner.settings.webdav_pass.clone();
    if url.is_empty() || user.is_empty() {
        return Err("set WebDAV server URL and username in Settings first".into());
    }
    Ok((url, user, pass))
}

fn curl_webdav(
    state: &AppState,
    method: &str,
    url: &str,
    user: &str,
    pass: &str,
    body: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let tmp = state.data_dir.join(".curl-body.tmp");
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-fsSL", "--max-time", "120", "-X", method, "-K", "-"]);
    if let Some(bytes) = body {
        std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        cmd.arg("--data-binary").arg(format!("@{}", tmp.display()));
    }
    cmd.arg(url);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("cannot run curl: {e}"))?;
    {
        let mut stdin = child.stdin.take().ok_or("curl stdin unavailable")?;
        // Credentials via stdin config, not argv (process list).
        let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = stdin.write_all(
            format!("user = \"{}:{}\"\n", esc(user), esc(pass)).as_bytes(),
        );
    }
    let output = child.wait_with_output().map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&tmp);
    let output = output?;
    if !output.status.success() {
        return Err(format!(
            "WebDAV request failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

#[tauri::command]
async fn webdav_sync_push(
    state: State<'_, Arc<AppState>>,
    passphrase: String,
) -> Result<String, String> {
    let (url, user, pass) = webdav_config(&state)?;
    let (envelope, bm, hist, ws, vault) = build_sync_bundle(&state, &passphrase)?;
    curl_webdav(
        &state,
        "PUT",
        &format!("{url}/vayuna-sync.vayuna"),
        &user,
        &pass,
        Some(envelope.as_bytes()),
    )?;
    Ok(format!(
        "Uploaded encrypted bundle via WebDAV ({bm} bookmarks, {hist} history, {ws} workspaces{}).",
        if vault { ", vault still encrypted" } else { "" }
    ))
}

#[tauri::command]
async fn webdav_sync_pull(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    passphrase: String,
    overwrite_vault: Option<bool>,
    apply_settings: Option<bool>,
) -> Result<String, String> {
    let (url, user, pass) = webdav_config(&state)?;
    let raw = curl_webdav(
        &state,
        "GET",
        &format!("{url}/vayuna-sync.vayuna"),
        &user,
        &pass,
        None,
    )?;
    let tmp = state.data_dir.join(".webdav-sync-pull.tmp");
    std::fs::write(&tmp, &raw).map_err(|e| e.to_string())?;
    let result = import_sync_bundle(
        app,
        state,
        tmp.to_string_lossy().to_string(),
        passphrase,
        overwrite_vault,
        apply_settings,
    );
    let _ = std::fs::remove_file(&tmp);
    result
}

/// Auto-sync (opt-in): pull if the folder bundle is newer than our last
/// sync, else push. Needs the bundle passphrase saved in settings
/// (warned in UI) — otherwise it is a no-op.
#[tauri::command]
async fn auto_sync(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<String, String> {
    let (enabled, provider, passphrase, last) = {
        let inner = state.inner.lock().unwrap();
        (
            inner.settings.sync_auto,
            inner.settings.sync_provider.clone(),
            inner.settings.sync_passphrase.clone(),
            inner.settings.sync_last_at,
        )
    };
    if !enabled || passphrase.len() < 8 {
        return Ok("auto-sync off".into());
    }
    let result = match provider.as_str() {
        "folder" => {
            let dir = sync_folder_path(&state)?;
            let newest_mtime = newest_bundle_in(&dir)
                .and_then(|(_, t)| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if newest_mtime > last + 5 {
                sync_folder_pull(app.clone(), state.clone(), passphrase, Some(false), Some(false))
            } else {
                sync_folder_push(state.clone(), passphrase)
            }
        }
        "webdav" => webdav_sync_push(state.clone(), passphrase).await,
        "google" => google_sync_push(state.clone(), passphrase).await,
        _ => return Ok("no sync provider chosen".into()),
    };
    if result.is_ok() {
        let mut inner = state.inner.lock().unwrap();
        inner.settings.sync_last_at = now_secs();
        let settings = inner.settings.clone();
        drop(inner);
        let conn = state.db.lock().unwrap();
        save_settings(&conn, &settings);
    }
    result
}


// ---------------------------------------------------------------------------
// Incognito windows (Phase 2 batch A)
//
// Each incognito window is a separate OS window with its own chrome strip
// (incognito.html, visually distinct) and content webviews created with
// incognito(true): an ephemeral InPrivate WebView2 profile, separate from
// the main profile. Nothing is recorded: no history, session, bookmarks,
// downloads list, zoom, or permission rules touch SQLite. Closing the
// window destroys the profile session. Extensions do not run here.
//
// State is deliberately separate from the main window's Inner so the
// Phase 1 invariants (active tab NORMAL/visible, layout, args) cannot be
// disturbed by incognito code paths. All incognito webview creation is
// dispatched to the main thread.
// ---------------------------------------------------------------------------

struct IncTab {
    id: u64,
    label: Option<String>,
    url: String,
    title: String,
    loading: bool,
}

struct IncognitoWindow {
    tabs: Vec<IncTab>,
    active_id: u64,
    next_tab_id: u64,
    serial: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IncTabSnapshot {
    id: u64,
    url: String,
    title: String,
    loading: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IncognitoSnapshot {
    window_id: u64,
    tabs: Vec<IncTabSnapshot>,
    active_id: u64,
}

fn incognito_window_label(id: u64) -> String {
    format!("incognito-{id}")
}
fn incognito_chrome_label(id: u64) -> String {
    format!("chrome-incognito-{id}")
}

fn incognito_snapshot(state: &AppState, window_id: u64) -> Option<IncognitoSnapshot> {
    let map = state.incognito.lock().unwrap();
    map.get(&window_id).map(|w| IncognitoSnapshot {
        window_id,
        tabs: w
            .tabs
            .iter()
            .map(|t| IncTabSnapshot {
                id: t.id,
                url: t.url.clone(),
                title: t.title.clone(),
                loading: t.loading,
            })
            .collect(),
        active_id: w.active_id,
    })
}

fn emit_incognito(app: &AppHandle, state: &AppState, window_id: u64) {
    if let Some(snap) = incognito_snapshot(state, window_id) {
        let _ = app.emit_to(
            incognito_chrome_label(window_id),
            "vayuna://incognito-state",
            snap,
        );
    }
}

/// Run `f` on the main thread and wait (bounded). WebView2 window/webview
/// creation must happen there.
fn dispatch_main<F>(app: &AppHandle, state: &AppState, f: F) -> Result<(), String>
where
    F: FnOnce() + Send + 'static,
{
    let on_main = state
        .main_thread
        .lock()
        .unwrap()
        .map(|id| id == std::thread::current().id())
        .unwrap_or(false);
    if on_main {
        f();
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    app.run_on_main_thread(move || {
        f();
        let _ = tx.send(());
    })
    .map_err(|e| e.to_string())?;
    rx.recv_timeout(Duration::from_secs(15))
        .map_err(|_| "main-thread dispatch timed out".to_string())
}

fn layout_incognito(app: &AppHandle, state: &AppState, window_id: u64) {
    let Some(window) = app.get_window(&incognito_window_label(window_id)) else {
        return;
    };
    if window.is_minimized().unwrap_or(false) {
        return;
    }
    let (Ok(size), Ok(scale)) = (window.inner_size(), window.scale_factor()) else {
        return;
    };
    let width = size.width as f64 / scale;
    let height = size.height as f64 / scale;
    if let Some(chrome) = app.get_webview(&incognito_chrome_label(window_id)) {
        let _ = chrome.set_position(LogicalPosition::new(0.0, 0.0));
        let _ = chrome.set_size(LogicalSize::new(width, CHROME_BASE));
    }
    let active_label = {
        let map = state.incognito.lock().unwrap();
        map.get(&window_id).and_then(|w| {
            w.tabs
                .iter()
                .find(|t| t.id == w.active_id)
                .and_then(|t| t.label.clone())
        })
    };
    if let Some(label) = active_label {
        if let Some(content) = app.get_webview(&label) {
            let _ = content.set_position(LogicalPosition::new(0.0, CHROME_BASE));
            let _ = content.set_size(LogicalSize::new(width, (height - CHROME_BASE).max(0.0)));
        }
    }
}

/// Accelerator keys + adblock for incognito content. No audio/history/
/// permission persistence: permissions are denied outright here.
#[cfg(windows)]
fn hook_incognito_com(
    app: &AppHandle,
    state: &Arc<AppState>,
    webview: &tauri::Webview,
    window_id: u64,
) {
    let app = app.clone();
    let state = state.clone();
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::*;
        use webview2_com::{AcceleratorKeyPressedEventHandler, WebResourceRequestedEventHandler};
        use windows::core::{Interface, HSTRING, PWSTR};

        let controller = w.controller();
        {
            let app = app.clone();
            let handler = AcceleratorKeyPressedEventHandler::create(Box::new(
                move |_sender, args| {
                    if let Some(args) = args {
                        let mut kind = COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN;
                        let _ = args.KeyEventKind(&mut kind);
                        if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                            || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                        {
                            let mut vk = 0u32;
                            let _ = args.VirtualKey(&mut vk);
                            use windows::Win32::UI::Input::KeyboardAndMouse::{
                                GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT,
                            };
                            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
                            let alt = GetKeyState(VK_MENU.0 as i32) < 0;
                            if let Some(action) = shortcut_action(vk, ctrl, shift, alt) {
                                let _ = args.SetHandled(true);
                                let _ = app.emit_to(
                                    incognito_chrome_label(window_id),
                                    "vayuna://shortcut",
                                    action,
                                );
                            }
                        }
                    }
                    Ok(())
                },
            ));
            let mut token: i64 = 0;
            let _ = controller.add_AcceleratorKeyPressed(&handler, &mut token);
        }

        let Ok(core) = controller.CoreWebView2() else {
            return;
        };
        let env = core
            .cast::<ICoreWebView2_2>()
            .ok()
            .and_then(|c| c.Environment().ok());
        if let Some(env) = env {
            let _ = core.AddWebResourceRequestedFilter(
                &HSTRING::from("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            );
            let state = state.clone();
            let handler = WebResourceRequestedEventHandler::create(Box::new(
                move |_sender, args| {
                    if !state.adblock_on.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Some(args) = args else { return Ok(()) };
                    let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                    if args.ResourceContext(&mut ctx).is_ok()
                        && ctx == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT
                    {
                        return Ok(());
                    }
                    let Ok(req) = args.Request() else { return Ok(()) };
                    let mut raw = PWSTR::null();
                    if req.Uri(&mut raw).is_err() || raw.is_null() {
                        return Ok(());
                    }
                    let uri = raw.to_string().unwrap_or_default();
                    windows::Win32::System::Com::CoTaskMemFree(Some(raw.0 as *const _));
                    if let Some(host) = host_of(&uri) {
                        if is_blocked_host(&host) {
                            state.blocked_count.fetch_add(1, Ordering::Relaxed);
                            if let Ok(response) = env.CreateWebResourceResponse(
                                None,
                                403,
                                &HSTRING::from("Blocked by Vayuna"),
                                &HSTRING::from(""),
                            ) {
                                let _ = args.SetResponse(&response);
                            }
                        }
                    }
                    Ok(())
                },
            ));
            let mut token: i64 = 0;
            let _ = core.add_WebResourceRequested(&handler, &mut token);
        }
    });
}
#[cfg(not(windows))]
fn hook_incognito_com(
    _app: &AppHandle,
    _state: &Arc<AppState>,
    _webview: &tauri::Webview,
    _window_id: u64,
) {
}

/// Create a content webview for an incognito tab. Main thread only.
fn build_incognito_tab_webview(
    app: &AppHandle,
    state: &Arc<AppState>,
    window_id: u64,
    tab_id: u64,
    label: &str,
    url: &str,
) -> Result<(), String> {
    let window = app
        .get_window(&incognito_window_label(window_id))
        .ok_or("incognito window not found")?;
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().unwrap_or(1.0);
    let width = size.width as f64 / scale;
    let height = size.height as f64 / scale;
    let parsed: url::Url = url
        .parse()
        .unwrap_or_else(|_| NEW_TAB_URL.parse().expect("static URL"));

    let nav_state = state.clone();
    let nav_app = app.clone();
    let title_state = state.clone();
    let title_app = app.clone();
    let load_state = state.clone();
    let load_app = app.clone();
    let dl_state = state.clone();
    let win_state = state.clone();
    let win_app = app.clone();
    let label_owned = label.to_string();

    let builder = WebviewBuilder::new(label, WebviewUrl::External(parsed))
        .additional_browser_args(&state.args)
        .browser_extensions_enabled(true)
        .incognito(true)
        .focused(false)
        .on_navigation(move |url| {
            let url = url.to_string();
            if let Some(target) = https_upgrade_target(&nav_state, &url) {
                let app = nav_app.clone();
                let label = label_owned.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(80));
                    if let Some(webview) = app.get_webview(&label) {
                        if let Ok(parsed) = target.parse::<url::Url>() {
                            let _ = webview.navigate(parsed);
                        }
                    }
                });
                return false;
            }
            {
                let mut map = nav_state.incognito.lock().unwrap();
                if let Some(w) = map.get_mut(&window_id) {
                    if let Some(tab) = w.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if url != NEW_TAB_URL {
                            tab.url = url;
                        }
                        tab.loading = true;
                    }
                }
            }
            emit_incognito(&nav_app, &nav_state, window_id);
            true
        })
        .on_permission_request(move |_webview, _kind| PermissionResponse::Deny)
        .on_document_title_changed(move |_webview, title| {
            {
                let mut map = title_state.incognito.lock().unwrap();
                if let Some(w) = map.get_mut(&window_id) {
                    if let Some(tab) = w.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !title.is_empty() {
                            tab.title = title;
                        }
                    }
                }
            }
            emit_incognito(&title_app, &title_state, window_id);
        })
        .on_page_load(move |_webview, payload| {
            let url = payload.url().to_string();
            {
                let mut map = load_state.incognito.lock().unwrap();
                if let Some(w) = map.get_mut(&window_id) {
                    if let Some(tab) = w.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tab.loading = payload.event() == PageLoadEvent::Started;
                        if payload.event() == PageLoadEvent::Finished && url != NEW_TAB_URL {
                            tab.url = url;
                        }
                    }
                }
            }
            emit_incognito(&load_app, &load_state, window_id);
        })
        .on_download(move |_webview, event| {
            // Downloads still save to the Downloads folder (the file is
            // real), but nothing is recorded in Vayuna's downloads list.
            if let DownloadEvent::Requested { url, destination } = event {
                let suggested = destination
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        url.path_segments()
                            .and_then(|mut s| s.next_back())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("download")
                            .to_string()
                    });
                let _ = std::fs::create_dir_all(&dl_state.downloads_dir);
                *destination = unique_download_path(&dl_state.downloads_dir, &suggested);
            }
            true
        })
        .on_new_window(move |url, _features| {
            let app = win_app.clone();
            let state = win_state.clone();
            let url = url.to_string();
            std::thread::spawn(move || {
                let state2 = state.clone();
                let _ = dispatch_main(&app.clone(), &state2, move || {
                    let _ = incognito_new_tab_internal(&app, &state, window_id, Some(url));
                });
            });
            tauri::webview::NewWindowResponse::Deny
        });

    let webview = window
        .add_child(
            builder,
            LogicalPosition::new(0.0, CHROME_BASE),
            LogicalSize::new(width, (height - CHROME_BASE).max(0.0)),
        )
        .map_err(|e| e.to_string())?;
    hook_incognito_com(app, state, &webview, window_id);
    Ok(())
}

/// Activate an incognito tab (creating its webview if needed). Main thread.
fn activate_incognito_tab_internal(
    app: &AppHandle,
    state: &Arc<AppState>,
    window_id: u64,
    tab_id: u64,
) -> Result<(), String> {
    let (previous_label, needs_create, url, label) = {
        let mut map = state.incognito.lock().unwrap();
        let w = map.get_mut(&window_id).ok_or("incognito window not found")?;
        if !w.tabs.iter().any(|t| t.id == tab_id) {
            return Err("tab not found".into());
        }
        let previous_label = w
            .tabs
            .iter()
            .find(|t| t.id == w.active_id)
            .and_then(|t| t.label.clone());
        w.active_id = tab_id;
        w.serial += 1;
        let serial = w.serial;
        let tab = w.tabs.iter_mut().find(|t| t.id == tab_id).unwrap();
        let needs_create = tab.label.is_none();
        if needs_create {
            tab.label = Some(format!("incognito-{window_id}-tab-{tab_id}-{serial}"));
        }
        (
            previous_label,
            needs_create,
            tab.url.clone(),
            tab.label.clone().unwrap(),
        )
    };
    if let Some(prev) = previous_label {
        if prev != label {
            if let Some(webview) = app.get_webview(&prev) {
                com_set_memory_target(&webview, true);
                com_set_visible(&webview, false);
                let _ = webview.hide();
            }
        }
    }
    if needs_create {
        build_incognito_tab_webview(app, state, window_id, tab_id, &label, &url)?;
    }
    if let Some(webview) = app.get_webview(&label) {
        com_resume(&webview);
        com_set_memory_target(&webview, false);
        com_set_visible(&webview, true);
        let _ = webview.show();
    }
    layout_incognito(app, state, window_id);
    emit_incognito(app, state, window_id);
    Ok(())
}

fn incognito_new_tab_internal(
    app: &AppHandle,
    state: &Arc<AppState>,
    window_id: u64,
    url: Option<String>,
) -> Result<u64, String> {
    let url = url.unwrap_or_else(|| NEW_TAB_URL.to_string());
    let tab_id = {
        let mut map = state.incognito.lock().unwrap();
        let w = map.get_mut(&window_id).ok_or("incognito window not found")?;
        let id = w.next_tab_id;
        w.next_tab_id += 1;
        w.tabs.push(IncTab {
            id,
            label: None,
            title: if url == NEW_TAB_URL {
                "New incognito tab".into()
            } else {
                host_of(&url).unwrap_or_else(|| url.clone())
            },
            url,
            loading: false,
        });
        id
    };
    activate_incognito_tab_internal(app, state, window_id, tab_id)?;
    Ok(tab_id)
}

/// Create an incognito window. Main thread only.
fn create_incognito_window_internal(
    app: &AppHandle,
    state: &Arc<AppState>,
    url: Option<String>,
) -> Result<u64, String> {
    let window_id = state.next_incognito_id.fetch_add(1, Ordering::Relaxed);
    // Register state before the chrome webview loads and asks for it.
    {
        let mut map = state.incognito.lock().unwrap();
        map.insert(
            window_id,
            IncognitoWindow {
                tabs: Vec::new(),
                active_id: 0,
                next_tab_id: 1,
                serial: 0,
            },
        );
    }
    let window = WindowBuilder::new(app, incognito_window_label(window_id))
        .title("Vayuna — Incognito")
        .inner_size(1280.0, 800.0)
        .min_inner_size(800.0, 500.0)
        .transparent(false)
        // Frameless like Chrome: tabs sit at the top, chrome UI draws
        // its own minimize/maximize/close. shadow(true) keeps the DWM
        // shadow, Win11 rounded corners and the native resize ring
        // (tao WM_NCHITTEST) on the undecorated window.
        .decorations(false)
        .shadow(true)
        .build()
        .map_err(|e| e.to_string())?;
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().unwrap_or(1.0);
    let width = size.width as f64 / scale;
    window
        .add_child(
            WebviewBuilder::new(
                incognito_chrome_label(window_id),
                WebviewUrl::App("incognito.html".into()),
            )
            .additional_browser_args(&state.args)
            .browser_extensions_enabled(true)
            .incognito(true)
            .focused(false),
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(width, CHROME_BASE),
        )
        .map_err(|e| e.to_string())?;

    let resize_app = app.clone();
    let resize_state = state.clone();
    let cleanup_state = state.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
            layout_incognito(&resize_app, &resize_state, window_id);
        }
        WindowEvent::Destroyed => {
            cleanup_state.incognito.lock().unwrap().remove(&window_id);
        }
        _ => {}
    });

    incognito_new_tab_internal(app, state, window_id, url)?;
    layout_incognito(app, state, window_id);
    let _ = window.set_focus();
    Ok(window_id)
}

fn incognito_window_id_from_label(label: &str) -> Result<u64, String> {
    label
        .strip_prefix("chrome-incognito-")
        .and_then(|n| n.parse::<u64>().ok())
        .ok_or_else(|| "not an incognito chrome webview".to_string())
}

#[tauri::command]
async fn open_incognito_window(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    url: Option<String>,
) -> Result<(), String> {
    let input = url.map(|u| {
        let inner = state.inner.lock().unwrap();
        normalize_input(&u, &inner.settings.search_engine, &inner.settings.custom_search_url)
    });
    let state = state.inner().clone();
    dispatch_main(&app.clone(), &state.clone(), move || {
        let _ = create_incognito_window_internal(&app, &state, input);
    })
}

#[tauri::command]
fn incognito_get_state(
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
) -> Result<IncognitoSnapshot, String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    incognito_snapshot(&state, window_id).ok_or_else(|| "incognito window not found".into())
}

#[tauri::command]
async fn incognito_new_tab(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
    url: Option<String>,
) -> Result<(), String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    let input = url.map(|u| {
        let inner = state.inner.lock().unwrap();
        normalize_input(&u, &inner.settings.search_engine, &inner.settings.custom_search_url)
    });
    let state = state.inner().clone();
    dispatch_main(&app.clone(), &state.clone(), move || {
        let _ = incognito_new_tab_internal(&app, &state, window_id, input);
    })
}

#[tauri::command]
async fn incognito_activate_tab(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
    id: u64,
) -> Result<(), String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    let state = state.inner().clone();
    dispatch_main(&app.clone(), &state.clone(), move || {
        let _ = activate_incognito_tab_internal(&app, &state, window_id, id);
    })
}

#[tauri::command]
async fn incognito_close_tab(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
    id: u64,
) -> Result<(), String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    let state = state.inner().clone();
    dispatch_main(&app.clone(), &state.clone(), move || {
        let (label, was_active, next_active, empty) = {
            let mut map = state.incognito.lock().unwrap();
            let Some(w) = map.get_mut(&window_id) else {
                return;
            };
            let Some(index) = w.tabs.iter().position(|t| t.id == id) else {
                return;
            };
            let tab = w.tabs.remove(index);
            let was_active = w.active_id == id;
            let next_active = if was_active {
                w.tabs.get(index).or_else(|| w.tabs.last()).map(|t| t.id)
            } else {
                None
            };
            (tab.label, was_active, next_active, w.tabs.is_empty())
        };
        if let Some(label) = label {
            if let Some(webview) = app.get_webview(&label) {
                let _ = webview.close();
            }
        }
        if empty {
            if let Some(window) = app.get_window(&incognito_window_label(window_id)) {
                let _ = window.close();
            }
            state.incognito.lock().unwrap().remove(&window_id);
        } else if was_active {
            if let Some(next) = next_active {
                let _ = activate_incognito_tab_internal(&app, &state, window_id, next);
            }
        } else {
            emit_incognito(&app, &state, window_id);
        }
    })
}

#[tauri::command]
fn incognito_navigate(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
    input: String,
) -> Result<String, String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    let (engine, custom_search) = {
        let inner = state.inner.lock().unwrap();
        (
            inner.settings.search_engine.clone(),
            inner.settings.custom_search_url.clone(),
        )
    };
    let url = normalize_input(&input, &engine, &custom_search);
    // Internal pages live in the main chrome only.
    let url = if is_internal_url(&url) {
        NEW_TAB_URL.to_string()
    } else {
        url
    };
    let label = {
        let mut map = state.incognito.lock().unwrap();
        let w = map.get_mut(&window_id).ok_or("incognito window not found")?;
        let active = w.active_id;
        let tab = w
            .tabs
            .iter_mut()
            .find(|t| t.id == active)
            .ok_or("no active incognito tab")?;
        tab.url = url.clone();
        tab.label.clone()
    };
    if let Some(label) = label {
        if let Some(content) = app.get_webview(&label) {
            let parsed: url::Url = url.parse().map_err(|e| format!("bad URL: {e}"))?;
            content.navigate(parsed).map_err(|e| e.to_string())?;
        }
    }
    emit_incognito(&app, &state, window_id);
    Ok(url)
}

fn incognito_eval_active(
    app: &AppHandle,
    state: &AppState,
    window_id: u64,
    js: &str,
) -> Result<(), String> {
    let label = {
        let map = state.incognito.lock().unwrap();
        map.get(&window_id)
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_id))
            .and_then(|t| t.label.clone())
            .ok_or("no active incognito tab webview")?
    };
    let webview = app.get_webview(&label).ok_or("incognito webview missing")?;
    webview.eval(js).map_err(|e| e.to_string())
}

#[tauri::command]
fn incognito_go_back(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    incognito_eval_active(&app, &state, window_id, "window.history.back()")
}

#[tauri::command]
fn incognito_go_forward(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    incognito_eval_active(&app, &state, window_id, "window.history.forward()")
}

#[tauri::command]
fn incognito_reload(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    incognito_eval_active(&app, &state, window_id, "window.location.reload()")
}

#[tauri::command]
fn incognito_print(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    let label = {
        let map = state.incognito.lock().unwrap();
        map.get(&window_id)
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_id))
            .and_then(|t| t.label.clone())
            .ok_or("no active incognito tab webview")?
    };
    let content = app.get_webview(&label).ok_or("incognito webview missing")?;
    com_show_print_ui(&content);
    Ok(())
}

#[tauri::command]
fn incognito_focus_content(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let window_id = incognito_window_id_from_label(webview.label())?;
    let label = {
        let map = state.incognito.lock().unwrap();
        map.get(&window_id)
            .and_then(|w| w.tabs.iter().find(|t| t.id == w.active_id))
            .and_then(|t| t.label.clone())
    };
    if let Some(label) = label {
        if let Some(content) = app.get_webview(&label) {
            let _ = content.set_focus();
        }
    }
    Ok(())
}


// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn main() {

    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            get_state,
            browser_info,
            new_tab,
            close_tab,
            activate_tab,
            reopen_closed_tab,
            toggle_pin,
            navigate,
            go_back,
            go_forward,
            reload,
            stop_loading,
            focus_content,
            focus_chrome,
            set_overlay,
            toggle_bookmark,
            remove_bookmark,
            suggestions,
            history_list,
            clear_history,
            delete_history_entry,
            open_download,
            open_downloads_folder,
            find_in_page,
            stop_find,
            zoom,
            set_settings,
            install_extension,
            list_extensions,
            set_extension_enabled,
            remove_extension,
            set_extension_pinned,
            open_extension_popup,
            close_extension_popup,
            open_extension_page,
            new_window,
            move_tab_to_new_window,
            create_shortcut,
            list_addresses,
            upsert_address,
            delete_address,
            fill_address,
            create_group,
            rename_group,
            set_group_color,
            toggle_group_collapsed,
            assign_tab_group,
            delete_group,
            hibernate_tab,
            toggle_never_sleep,
            reader_extract,
            translate_active,
            print_page,
            list_permissions,
            set_permission,
            delete_permission,
            detect_import_sources,
            import_bookmarks,
            import_history,
            set_consent,
            vault_status,
            vault_create,
            vault_unlock,
            vault_lock,
            vault_change_password,
            vault_list,
            vault_upsert,
            vault_delete,
            vault_generate,
            vault_import_csv,
            vault_export_backup,
            vault_autofill,
            vault_save_current,
            list_profiles_cmd,
            create_profile,
            open_profile,
            reload_filter_lists,
            update_filter_lists,
            toggle_adblock_site,
            toggle_split,
            split_focus_other,
            set_split_ratio,
            toggle_side_panel,
            save_workspace,
            switch_workspace,
            delete_workspace,
            tab_search,
            export_sync_bundle,
            import_sync_bundle,
            toggle_mute_tab,
            duplicate_tab,
            reorder_tab,
            open_devtools,
            toggle_fullscreen,
            window_control,
            picture_in_picture,
            save_page,
            clear_browsing_data,
            find_count,
            set_bookmark_folder,
            reading_list,
            reading_add_current,
            reading_remove,
            reading_set_read,
            download_action,
            screenshot_page,
            clear_site_data,
            site_settings_data,
            set_never_sleep,
            set_adblock_exception,
            remove_zoom,
            export_bookmarks,
            export_history,
            scan_browser_extensions,
            list_extension_catalog,
            install_extension_from_url,
            google_sync_status,
            google_sync_connect,
            google_sync_disconnect,
            google_sync_push,
            google_sync_pull,
            sync_folder_push,
            sync_folder_pull,
            webdav_sync_push,
            webdav_sync_pull,
            auto_sync,
            open_incognito_window,
            incognito_get_state,
            incognito_new_tab,
            incognito_activate_tab,
            incognito_close_tab,
            incognito_navigate,
            incognito_go_back,
            incognito_go_forward,
            incognito_reload,
            incognito_print,
            incognito_focus_content
        ])
        .setup(move |app| {
            let handle = app.handle().clone();

            // --- storage (per profile; Default = legacy layout) ---
            let root_data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| PathBuf::from("."));
            let _ = std::fs::create_dir_all(&root_data_dir);
            let (profile_name, data_dir, webview_data_dir) =
                resolve_profile(&root_data_dir);
            let _ = std::fs::create_dir_all(&data_dir);
            println!("[vayuna] profile: {profile_name}");
            let downloads_dir = app
                .path()
                .download_dir()
                .unwrap_or_else(|_| data_dir.join("downloads"));
            let conn = init_db(&data_dir.join("vayuna.db"))
                .unwrap_or_else(|_| Connection::open_in_memory().expect("in-memory db"));
            let settings = load_settings(&conn);
            let (args, safe_mode, active_gpu_preset) =
                browser_args(&settings);
            println!("[vayuna] browser args: {args}");
            let bookmarks = load_bookmarks(&conn);
            let downloads = load_downloads(&conn);
            let groups = load_groups(&conn);
            let next_group_id = groups.iter().map(|g| g.id).max().unwrap_or(0) + 1;
            let never_sleep = load_never_sleep(&conn);
            let adblock_disabled_sites: HashSet<String> = {
                let mut set = HashSet::new();
                if let Ok(mut stmt) = conn.prepare("SELECT host FROM adblock_exceptions") {
                    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                        set.extend(rows.flatten());
                    }
                }
                set
            };

            // --- session restore (lazy: strip only, active tab loads) ---
            let mut tabs: Vec<Tab> = Vec::new();
            let mut active_id = 1u64;
            let mut next_tab_id = 1u64;
            if let Ok(mut stmt) = conn.prepare(
                "SELECT url,title,pinned,active,scroll_y,group_id FROM session_tabs ORDER BY position",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, f64>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        let (url, title, pinned, active, scroll_y, group_id) = row;
                        // One tab per internal page, even across restore.
                        if is_internal_url(&url)
                            && tabs.iter().any(|t: &Tab| t.url == url)
                        {
                            continue;
                        }
                        let id = next_tab_id;
                        next_tab_id += 1;
                        if active != 0 {
                            active_id = id;
                        }
                        tabs.push(Tab {
                            id,
                            label: None,
                            title: if let Some(t) = internal_title(&url) {
                                t.to_string()
                            } else if title.is_empty() {
                                host_of(&url).unwrap_or_else(|| "New tab".into())
                            } else {
                                title
                            },
                            url,
                            pinned: pinned != 0,
                            group_id: group_id.map(|g| g as u64),
                            state: TabState::Cold,
                            loading: false,
                            audio: false,
                            muted: false,
                            scroll_y,
                            last_active: Instant::now(),
                            pending_scroll: true,
                        });
                    }
                }
            }
            // Startup mode: "session" restores above; "newtab"/"homepage"
            // start fresh (session rows stay in DB for next session-mode
            // launch until persist overwrites them). Env override wins.
            if settings.startup_mode != "session"
                && std::env::var_os("VAYUNA_START_URL").is_none()
            {
                tabs.clear();
                let start = if settings.startup_mode == "homepage"
                    && !settings.homepage_url.trim().is_empty()
                {
                    normalize_input(
                        settings.homepage_url.trim(),
                        &settings.search_engine,
                        &settings.custom_search_url,
                    )
                } else {
                    NEW_TAB_URL.to_string()
                };
                tabs.push(Tab {
                    id: 1,
                    label: None,
                    title: internal_title(&start)
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| {
                            host_of(&start).unwrap_or_else(|| "New tab".into())
                        }),
                    url: start,
                    pinned: false,
                    group_id: None,
                    state: TabState::Cold,
                    loading: false,
                    audio: false,
                    muted: false,
                    scroll_y: 0.0,
                    last_active: Instant::now(),
                    pending_scroll: false,
                });
                active_id = 1;
                next_tab_id = 2;
            }
            if tabs.is_empty() {
                let start = std::env::var("VAYUNA_START_URL")
                    .unwrap_or_else(|_| DEFAULT_START_URL.to_string());
                tabs.push(Tab {
                    id: 1,
                    label: None,
                    title: host_of(&start).unwrap_or_else(|| "New tab".into()),
                    url: start,
                    pinned: false,
                    group_id: None,
                    state: TabState::Cold,
                    loading: false,
                    audio: false,
                    muted: false,
                    scroll_y: 0.0,
                    last_active: Instant::now(),
                    pending_scroll: false,
                });
                active_id = 1;
                next_tab_id = 2;
            }

            // --app/--url/positional URL: single-tab ephemeral window,
            // ignoring session restore + startup mode.
            let cli_start = cli_start_url();
            let (app_mode, ephemeral_session) = match &cli_start {
                Some((url, app)) => {
                    tabs.clear();
                    tabs.push(Tab {
                        id: 1,
                        label: None,
                        title: host_of(url).unwrap_or_else(|| "New tab".into()),
                        url: url.clone(),
                        pinned: false,
                        group_id: None,
                        state: TabState::Cold,
                        loading: false,
                        audio: false,
                        muted: false,
                        scroll_y: 0.0,
                        last_active: Instant::now(),
                        pending_scroll: false,
                    });
                    active_id = 1;
                    next_tab_id = 2;
                    println!(
                        "[vayuna] {} window: {url}",
                        if *app { "app" } else { "new" }
                    );
                    (*app, true)
                }
                None => (false, false),
            };
            let profiles_cache = list_profiles(&root_data_dir);
            let workspaces_cache = load_workspaces(&conn);
            let zoom_cache = load_zoom_cache(&conn);

            let state = Arc::new(AppState {
                download_ops: Mutex::new(HashMap::new()),
                adblock_on: AtomicBool::new(settings.adblock),
                inner: Mutex::new(Inner {
                    tabs,
                    active_id,
                    settings,
                    bookmarks,
                    downloads,
                    closed: Vec::new(),
                    downloading_tabs: HashSet::new(),
                    overlay_height: 0.0,
                    overlay_seq: 0,
                    overlay_x: None,
                    overlay_w: None,
                    last_region: None,
                    chrome_hwnd: 0,
                    next_tab_id,
                    serial: 0,
                    groups,
                    next_group_id,
                    never_sleep,
                    mru: vec![active_id],
                    https_upgrades: HashMap::new(),
                    extension_errors: Vec::new(),
                    split: None,
                    active_workspace: None,
                    adblock_disabled_sites,
                    ext_popup: None,
                    ext_popup_hwnd: 0,
                    profiles_cache,
                    workspaces_cache,
                    zoom_cache,
                    last_layout_key: None,
                }),
                db: Mutex::new(conn),
                args: args.clone(),
                safe_mode,
                active_gpu_preset,
                downloads_dir,
                blocked_count: AtomicU64::new(0),
                main_thread: Mutex::new(Some(std::thread::current().id())),
                data_dir: data_dir.clone(),
                root_data_dir: root_data_dir.clone(),
                profile_name: profile_name.clone(),
                webview_data_dir: webview_data_dir.clone(),
                filter_domains: Mutex::new(HashSet::new()),
                filter_exceptions: Mutex::new(HashSet::new()),
                vault: Mutex::new(VaultState::default()),
                incognito: Mutex::new(HashMap::new()),
                next_incognito_id: AtomicU64::new(1),
                app_mode,
                ephemeral_session,
            });
            app.manage(state.clone());
            // Bundled rules synchronously; user/downloaded lists (can
            // be ~100k lines) parse on a background thread and swap
            // in, so first paint is not blocked on EasyList.
            let filter_count = load_filter_lists_inner(&state, false);
            println!("[vayuna] bundled filter rules loaded: {filter_count}");
            {
                let state = state.clone();
                let app = handle.clone();
                std::thread::spawn(move || {
                    let count = load_filter_lists_inner(&state, true);
                    println!("[vayuna] filter list rules loaded: {count}");
                    emit_state(&app, &state);
                });
            }

            // --- window: opaque, frameless (tabs at top like Chrome) ---
            let window = WindowBuilder::new(app, "main")
                .title(if app_mode {
                    cli_start
                        .as_ref()
                        .and_then(|(url, _)| host_of(url))
                        .unwrap_or_else(|| "Vayuna".to_string())
                } else if profile_name == "Default" {
                    "Vayuna".to_string()
                } else {
                    format!("Vayuna — {profile_name}")
                })
                .inner_size(1280.0, 800.0)
                .min_inner_size(
                    if app_mode { 480.0 } else { 800.0 },
                    if app_mode { 360.0 } else { 500.0 },
                )
                .transparent(false)
                // Frameless + shadow: see incognito window builder.
                .decorations(false)
                .shadow(true)
                .build()?;

            let size = window.inner_size()?;
            let scale = window.scale_factor()?;
            let width = size.width as f64 / scale;
            let base = {
                let inner = state.inner.lock().unwrap();
                chrome_base_height(
                    &inner.settings,
                    !inner.bookmarks.is_empty(),
                    active_url_of(&inner).as_deref(),
                    state.app_mode,
                )
            };

            // --- chrome strip ---
            let mut chrome_builder =
                WebviewBuilder::new(CHROME_LABEL, WebviewUrl::App("index.html".into()))
                    .additional_browser_args(&args)
                    .browser_extensions_enabled(true)
                    .focused(false);
            if let Some(dir) = &webview_data_dir {
                chrome_builder = chrome_builder.data_directory(dir.clone());
            }
            let chrome = window.add_child(
                chrome_builder,
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(width, base),
            )?;

            // Side panel webview is created lazily on first toggle and
            // closed when toggled off, so it costs 0 RAM while unused.

            // Remember the chrome host HWND so the overlay can be raised
            // above content webviews created later.
            #[cfg(windows)]
            {
                let state = state.clone();
                let app_for_layout = handle.clone();
                let state_for_layout = state.clone();
                let _ = chrome.with_webview(move |w| unsafe {
                    let mut hwnd = windows::Win32::Foundation::HWND::default();
                    if w.controller()
                        .ParentWindow(&mut hwnd as *mut _ as *mut _)
                        .is_ok()
                    {
                        state.inner.lock().unwrap().chrome_hwnd = hwnd.0 as isize;
                        // Region clip needs the HWND; apply it now.
                        layout(&app_for_layout, &state_for_layout);
                    }
                });
            }

            // --- resize / DPI: keep rects exact ---
            let resize_app = handle.clone();
            let resize_state = state.clone();
            let close_app = handle.clone();
            let close_state = state.clone();
            window.on_window_event(move |event| match event {
                WindowEvent::CloseRequested { .. } => {
                    // Clear-on-exit (opt-in): history rows now; cookies/
                    // cache via profile browsing-data clear. Best effort
                    // before the window goes away.
                    if close_state.inner.lock().unwrap().settings.clear_on_exit {
                        {
                            let conn = close_state.db.lock().unwrap();
                            let _ = conn.execute("DELETE FROM history", []);
                        }
                        #[cfg(windows)]
                        if let Some(chrome) = close_app.get_webview(CHROME_LABEL) {
                            let _ = chrome.with_webview(move |w| unsafe {
                                use webview2_com::Microsoft::Web::WebView2::Win32::*;
                                use windows::core::Interface;
                                if let Ok(core) = w.controller().CoreWebView2() {
                                    if let Ok(c13) = core.cast::<ICoreWebView2_13>() {
                                        if let Ok(profile) = c13.Profile() {
                                            if let Ok(p2) =
                                                profile.cast::<ICoreWebView2Profile2>()
                                            {
                                                let kinds =
                                                    COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES
                                                        | COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_DOM_STORAGE
                                                        | COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE
                                                        | COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE
                                                        | COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY;
                                                let handler = webview2_com::ClearBrowsingDataCompletedHandler::create(
                                                    Box::new(|_| Ok(())),
                                                );
                                                let _ = p2.ClearBrowsingData(kinds, &handler);
                                            }
                                        }
                                    }
                                }
                            });
                        }
                    }
                }
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                    // Force region reapply: cached tuple can match while
                    // the HWND size/scale changed under it (ghost rect).
                    {
                        let mut inner = resize_state.inner.lock().unwrap();
                        inner.last_region = None;
                        inner.last_layout_key = None;
                    }
                    layout(&resize_app, &resize_state);
                }
                _ => {}
            });

            // --- extensions: sync profile BEFORE first content tab, so
            // AddBrowserExtension cannot cancel a content navigation.
            // Ephemeral (--url/--app) windows skip sync: the main
            // window already synced this profile, and re-adding could
            // cancel ITS navigations profile-wide. ---
            if !ephemeral_session {
                sync_extensions(&handle, &state);
            }

            // --- load only the active tab; the rest stay Cold ---
            activate_tab_internal(&handle, &state, active_id)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            if !app_mode && state.inner.lock().unwrap().settings.side_panel_open {
                let _ = ensure_side_panel(&handle, &state);
            }
            layout(&handle, &state);
            let _ = window.set_focus();

            spawn_sweeper(handle.clone(), state.clone());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Vayuna");
}


#[cfg(test)]
mod gpu_args_tests {
    use super::{
        base64_encode, bookmarks_bar_visible, history_csv, host_of_uri_fast,
        is_blocked_host, manifest_options_path, manifest_popup_path,
        merge_browser_args, migrate_settings, netscape_bookmarks_html,
        normalize_settings, parse_filter_list, privacy_browser_args,
        sanitize_extra_args, shortcut_file_name, Settings,
    };
    use std::collections::HashSet;

    #[test]
    fn feature_lists_merge_and_disable_wins() {
        let merged = merge_browser_args(&[
            "--disable-features=msWebOOUI,CanvasOopRasterization",
            "--enable-features=CanvasOopRasterization,SkiaGraphite",
            "--enable-features=Vulkan",
        ]);
        assert_eq!(
            merged,
            "--disable-features=msWebOOUI,CanvasOopRasterization              --enable-features=SkiaGraphite,Vulkan"
        );
    }

    #[test]
    fn repeated_switch_last_wins() {
        let merged = merge_browser_args(&[
            "--use-angle=d3d11 --enable-zero-copy",
            "--use-angle=vulkan",
        ]);
        assert_eq!(merged, "--enable-zero-copy --use-angle=vulkan");
    }

    #[test]
    fn bookmarks_bar_modes() {
        let mut s = Settings::default();
        // Default/new profiles: newtab mode.
        assert_eq!(s.bookmarks_bar_mode, "newtab");
        assert!(bookmarks_bar_visible(&s, true, Some("about:blank")));
        assert!(!bookmarks_bar_visible(&s, true, Some("https://example.com/")));
        assert!(!bookmarks_bar_visible(&s, false, Some("about:blank")));
        s.bookmarks_bar_mode = "always".into();
        assert!(bookmarks_bar_visible(&s, true, Some("https://example.com/")));
        assert!(bookmarks_bar_visible(&s, true, Some("about:blank")));
        // Internal pages hide it in every mode, bookmarks page too.
        assert!(!bookmarks_bar_visible(&s, true, Some("vayuna://bookmarks")));
        assert!(!bookmarks_bar_visible(&s, true, Some("vayuna://settings")));
        s.bookmarks_bar_mode = "never".into();
        assert!(!bookmarks_bar_visible(&s, true, Some("about:blank")));
    }

    #[test]
    fn old_settings_json_migrates_to_newtab_mode() {
        // Pre-v2 profile: boolean on, uiVersion 1, no new fields.
        let json = r#"{"searchEngine":"duckduckgo","suspendMins":5,
            "discardMins":30,"maxLoadedTabs":8,"bookmarksBar":true,
            "adblock":true,"uiVersion":1,"accent":"neutral"}"#;
        let mut s: Settings = serde_json::from_str(json).unwrap();
        assert!(migrate_settings(&mut s));
        assert_eq!(s.bookmarks_bar_mode, "newtab");
        assert_eq!(s.theme, "dark");
        assert_eq!(s.doh_mode, "off");
        assert!(s.search_suggestions);
        // Boolean off migrates to newtab too (explicit user request).
        let json2 = json.replace("true", "false");
        let mut s2: Settings = serde_json::from_str(&json2).unwrap();
        assert!(migrate_settings(&mut s2));
        assert_eq!(s2.bookmarks_bar_mode, "newtab");
        // A later explicit choice is never fought.
        s.bookmarks_bar_mode = "always".into();
        assert!(!migrate_settings(&mut s));
        assert_eq!(s.bookmarks_bar_mode, "always");
    }

    #[test]
    fn privacy_args_merge_cleanly() {
        let mut s = Settings::default();
        assert_eq!(privacy_browser_args(&s), "--dns-over-https-mode=off");
        s.doh_mode = "secure".into();
        s.doh_provider = "quad9".into();
        s.block_third_party_cookies = true;
        let merged = merge_browser_args(&[
            super::BASE_ARGS,
            super::MAX_FPS_ARGS,
            &privacy_browser_args(&s),
        ]);
        assert!(merged.contains("--dns-over-https-mode=secure"));
        assert!(merged.contains(
            "--dns-over-https-templates=https://dns.quad9.net/dns-query"
        ));
        assert!(merged.contains("--block-third-party-cookies"));
        assert_eq!(merged.matches("--enable-features=").count(), 1);
        assert_eq!(merged.matches("--disable-features=").count(), 1);
        assert!(merged.contains("CalculateNativeWinOcclusion"));
        // Bad custom template is stripped by normalize, falls back.
        s.doh_provider = "custom".into();
        s.doh_custom_template = "https://x.example/dns-query --no-sandbox".into();
        normalize_settings(&mut s);
        assert_eq!(s.doh_custom_template, "");
        assert!(privacy_browser_args(&s)
            .contains("cloudflare-dns.com/dns-query"));
    }

    #[test]
    fn exports_escape_and_group_folders() {
        let rows = vec![
            ("https://a.example/?x=1&y=2".into(), "A <b>".into(), "".into(), 10),
            ("https://b.example/".into(), "B".into(), "Dev".into(), 11),
        ];
        let html = netscape_bookmarks_html(&rows);
        assert!(html.starts_with("<!DOCTYPE NETSCAPE-Bookmark-file-1>"));
        assert!(html.contains("HREF=\"https://a.example/?x=1&amp;y=2\""));
        assert!(html.contains("<H3>Dev</H3>"));
        assert!(html.contains("A &lt;b&gt;"));
        let csv = history_csv(&[(
            "https://a.example/".into(),
            "Hello, \"world\"".into(),
            42,
        )]);
        assert_eq!(
            csv,
            "url,title,visited_at\nhttps://a.example/,\"Hello, \"\"world\"\"\",42\n"
        );
    }

    #[test]
    fn adblock_host_matching_alloc_free_paths() {
        assert!(is_blocked_host("doubleclick.net"));
        assert!(is_blocked_host("ads.doubleclick.net"));
        assert!(!is_blocked_host("notdoubleclick.net"));
        assert!(!is_blocked_host("doubleclick.net.evil.example"));
        assert_eq!(
            host_of_uri_fast("https://User@Ads.Example.COM:8443/x?y=1").as_deref(),
            Some("ads.example.com")
        );
        assert_eq!(
            host_of_uri_fast("http://127.0.0.1:8080/").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(host_of_uri_fast("data:text/plain,hi"), None);
        assert_eq!(host_of_uri_fast("chrome-extension://abc/popup.html"), None);
    }

    #[test]
    fn filter_parse_and_manifest_helpers() {
        let mut domains = HashSet::new();
        let mut exceptions = HashSet::new();
        parse_filter_list(
            "||Ads.Example.com^$third-party\n@@||ok.example.com^\n! comment\nexample.org/path",
            &mut domains,
            &mut exceptions,
        );
        assert!(domains.contains("ads.example.com"));
        assert!(domains.contains("example.org"));
        assert!(exceptions.contains("ok.example.com"));
        let manifest = serde_json::json!({
            "action": {"default_popup": "/popup.html"},
            "options_ui": {"page": "options.html"}
        });
        assert_eq!(manifest_popup_path(&manifest).as_deref(), Some("popup.html"));
        assert_eq!(manifest_options_path(&manifest).as_deref(), Some("options.html"));
        assert_eq!(base64_encode(b"hi!"), "aGkh");
        assert_eq!(shortcut_file_name("A/B: Test?", "x.example"), "A B Test");
        assert_eq!(shortcut_file_name("", "x.example"), "x.example");
    }

    #[test]
    fn sanitize_strips_quotes_and_security_switches() {
        let cleaned = sanitize_extra_args(
            "--use-angle=gl \"--num-raster-threads=4\" --no-sandbox              --remote-debugging-port=9222 plain --enable-features=SkiaGraphite",
        );
        assert_eq!(cleaned, "--use-angle=gl --enable-features=SkiaGraphite");
    }
}
