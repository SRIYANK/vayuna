// Prevents an additional console window on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Vayuna — Phase 2 batch B + Phase 3 (on Phase 2A / Phase 1 MVP).
//!
//! One opaque window. Native chrome (default, Phases 2-4): the tab
//! strip / toolbar / bookmarks bar / menus / omnibox EDIT are drawn and
//! owned by this shell process and NO chrome ("index.html") webview is
//! created, so there is no always-on UI renderer. Internal pages, the
//! NTP and the former overlay panels are real local-page tab webviews
//! (label "internal-*", internal.html#<page>) that cost a renderer only
//! while open. Fallbacks keep the old chrome strip webview (label
//! "chrome") exactly as before: native_chrome setting off,
//! VAYUNA_NATIVE_CHROME=0, vertical tabs, app mode, incognito windows,
//! non-Windows, or native strip creation failure. In fallback, layout
//! math lives in `layout()` and the only overlap is the temporary
//! chrome overlay (suggestions / panels / find bar), region-clipped and
//! raised above the page, then shrunk back.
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
use std::borrow::Cow;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::webview::{DownloadEvent, PageLoadEvent, PermissionKind, PermissionResponse, WebviewBuilder};
use tauri::window::WindowBuilder;
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, State, WebviewUrl, WindowEvent,
};

/// Native Rust chrome (Phases 2-4, default on): strip, popup menus,
/// omnibox/find EDIT control and internal-page tabs, all without a
/// chrome webview. Webview chrome is the fallback (see header).
/// See browser-research/NATIVE-CHROME.md.
mod native_chrome;

const CHROME_LABEL: &str = "chrome";

// ---------------------------------------------------------------------------
// Startup diagnostics: release builds have no console
// (windows_subsystem = "windows") and panic = "abort", so a setup
// failure or panic used to close the browser with zero evidence.
// Everything below appends timestamped lines to
// %APPDATA%\com.vayuna.browser\vayuna-startup.log (fallback: temp dir).
// Overhead: a handful of small appends at startup/exit only.
// ---------------------------------------------------------------------------

static STARTUP_LOG_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn startup_log_path() -> &'static PathBuf {
    STARTUP_LOG_PATH.get_or_init(|| {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join("com.vayuna.browser");
        let _ = std::fs::create_dir_all(&dir);
        dir.join("vayuna-startup.log")
    })
}

fn startup_log(msg: &str) {
    use std::io::Write;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(startup_log_path())
    {
        let _ = writeln!(f, "[{ts}] {msg}");
    }
    println!("[vayuna] {msg}");
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        startup_log(&format!(
            "PANIC in thread {:?}: {payload} at {location}",
            std::thread::current().name().unwrap_or("<unnamed>")
        ));
        default_hook(info);
    }));
}

/// Run a COM/event callback body under catch_unwind: a panic inside a
/// WebView2 callback must log and return, never unwind across the COM
/// boundary or (previously, panic=abort) kill the whole browser.
/// Requires panic="unwind" in Cargo.toml — with abort this is a no-op.
fn guarded<F: FnOnce()>(what: &str, f: F) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
        startup_log(&format!(
            "PANIC caught in {what} callback; browser kept alive"
        ));
    }
}

/// Wrap a WebView2 event-handler closure so a panic inside it logs
/// and returns Ok instead of unwinding across COM / aborting the app.
#[cfg(windows)]
fn guarded_cb<A, B, F>(
    what: &'static str,
    mut f: F,
) -> impl FnMut(A, B) -> windows::core::Result<()>
where
    F: FnMut(A, B) -> windows::core::Result<()>,
{
    move |a, b| {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(a, b))) {
            Ok(r) => r,
            Err(_) => {
                startup_log(&format!(
                    "PANIC caught in {what} callback; browser kept alive"
                ));
                Ok(())
            }
        }
    }
}

const SIDEPANEL_LABEL: &str = "sidepanel";
/// Extension toolbar popup child webview (one at a time).
const EXT_POPUP_LABEL: &str = "ext-popup";
const EXT_POPUP_W: f64 = 380.0;
const EXT_POPUP_H: f64 = 480.0;
/// App mode (--app=<url>) chrome: one 36px title/drag/controls strip
/// (same height as the tab strip).
const APP_CHROME_HEIGHT: f64 = 36.0;
const VERTICAL_CHROME_WIDTH: f64 = 240.0;
const SIDEPANEL_WIDTH: f64 = 320.0;
/// Compact chrome (Thorium/Helium density): tab strip (36, incl.
/// frameless window controls) + toolbar (44). Bookmarks bar adds 22
/// when visible. Must match src/style.css strip heights.
const CHROME_BASE: f64 = 80.0;
const BOOKMARKS_BAR_HEIGHT: f64 = 30.0;
const DEFAULT_START_URL: &str = "https://example.com/";
const NEW_TAB_URL: &str = "about:blank";

/// Chrome-style internal pages. In web-chrome fallback they render in
/// the chrome overlay and never get a content webview (zero RAM). In
/// native mode each is a real local-page tab (internal.html#<page>).
const INTERNAL_PAGES: &[(&str, &str)] = &[
    ("settings", "Settings"),
    ("downloads", "Downloads"),
    ("history", "History"),
    ("extensions", "Extensions"),
    ("bookmarks", "Bookmarks"),
    ("benchmark", "Benchmark"),
    ("reading", "Reading list"),
    ("sitesettings", "Site settings"),
    ("taskmanager", "Task manager"),
];

/// Former overlay panels. In native mode these are internal-page tabs
/// too (vayuna://vault etc. -> internal.html#vault, one tab per route);
/// in fallback they stay overlay panels and are never tab URLs created
/// by the UI (a hand-typed vayuna://vault in fallback still becomes a
/// local tab with no webview, like the pages above, rather than a
/// network navigation).
const INTERNAL_PANEL_PAGES: &[(&str, &str)] = &[
    ("vault", "Password vault"),
    ("workspaces", "Workspaces"),
    ("tabsearch", "Search tabs"),
    ("reader", "Reader"),
    ("addresses", "Fill address"),
    ("consent", "Welcome to Vayuna"),
];

fn internal_page(url: &str) -> Option<&'static str> {
    let rest = url.strip_prefix("vayuna://")?;
    let page = rest.trim_end_matches('/');
    INTERNAL_PAGES.iter().find(|(p, _)| *p == page).map(|(p, _)| *p)
}

/// Any vayuna:// route that maps to an internal.html hash route
/// (internal pages + panel pages; "newtab" is about:blank logically).
fn internal_route(url: &str) -> Option<&'static str> {
    let rest = url.strip_prefix("vayuna://")?;
    let page = rest.trim_end_matches('/');
    INTERNAL_PAGES
        .iter()
        .chain(INTERNAL_PANEL_PAGES.iter())
        .find(|(p, _)| *p == page)
        .map(|(p, _)| *p)
}

/// Logical tab URL is local (never a network page): internal/panel
/// route or the NTP. Native mode gives these an internal-* webview;
/// fallback gives internal/panel routes no webview and about:blank the
/// historical tab webview under the chrome NTP overlay.
fn is_local_tab_url(url: &str) -> bool {
    url == NEW_TAB_URL || internal_route(url).is_some()
}

/// internal.html hash route for a local tab URL.
fn local_page_for_url(url: &str) -> Option<&'static str> {
    if url == NEW_TAB_URL {
        Some("newtab")
    } else {
        internal_route(url)
    }
}

fn internal_title(url: &str) -> Option<&'static str> {
    if url == NEW_TAB_URL {
        return Some("New tab");
    }
    let page = internal_route(url)?;
    INTERNAL_PAGES
        .iter()
        .chain(INTERNAL_PANEL_PAGES.iter())
        .find(|(p, _)| *p == page)
        .map(|(_, t)| *t)
}

/// Is this an actual local app-page URL a webview navigated to
/// (release: http://tauri.localhost/internal.html#settings, dev:
/// http://localhost:1420/internal.html#settings)? Only internal.html
/// counts: index.html in a content/internal webview is not a local
/// tab page. Returns the hash route when present and known.
fn local_app_route(url: &str) -> Option<Option<&'static str>> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let local_host = host == "tauri.localhost"
        || host == "localhost"
        || host == "127.0.0.1";
    if !local_host || !parsed.path().ends_with("/internal.html") {
        return None;
    }
    let route = parsed.fragment().and_then(|frag| {
        let page = frag.trim_start_matches('/').to_ascii_lowercase();
        if page == "newtab" {
            return Some("newtab");
        }
        INTERNAL_PAGES
            .iter()
            .chain(INTERNAL_PANEL_PAGES.iter())
            .find(|(p, _)| *p == page)
            .map(|(p, _)| *p)
    });
    Some(route)
}

fn is_local_app_url(url: &str) -> bool {
    local_app_route(url).is_some()
}

/// Exact Tauri app origin (any path). Content/incognito/popup
/// webviews must NEVER load it: Tauri custom commands are not
/// capability-gated for local origins, so the real chrome/internal
/// UI inside a content tab would carry full IPC (vault, install,
/// sync). Dev server origin counts only in debug builds.
fn is_app_origin(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    match parsed.host_str() {
        Some("tauri.localhost") => parsed.port().is_none(),
        Some("localhost") | Some("127.0.0.1") => {
            cfg!(debug_assertions) && parsed.port() == Some(1420)
        }
        _ => false,
    }
}

/// Navigation scheme allowlist for content/incognito tabs.
/// Everything else (file:, data:, edge:/chrome:/devtools:, external
/// protocol handlers like ms-settings:) is blocked — no prompt
/// surface exists for external schemes yet, so deny is the safe
/// beta default. view-source only wraps http/https.
/// Trusted UI webviews (chrome/sidepanel/incognito/bootstrap) may
/// only ever load their own app page — never remote content that
/// could spoof the strip.
fn app_page_allowed(url: &str, page: &'static str) -> bool {
    if url == NEW_TAB_URL {
        return true;
    }
    is_app_origin(url)
        && url::Url::parse(url)
            .map(|u| u.path().ends_with(page))
            .unwrap_or(false)
}

fn nav_scheme_allowed(url: &str) -> bool {
    if url == NEW_TAB_URL {
        return true;
    }
    if let Some(rest) = url.strip_prefix("view-source:") {
        return rest.starts_with("https://") || rest.starts_with("http://");
    }
    match url::Url::parse(url) {
        Ok(u) => matches!(
            u.scheme(),
            "https" | "http" | "about" | "chrome-extension" | "blob"
        ) && !is_app_origin(url),
        Err(_) => false,
    }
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
        .chain(INTERNAL_PANEL_PAGES.iter())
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
const BASE_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,CalculateNativeWinOcclusion";
const GPU_ARGS: &str = "--enable-gpu-rasterization --enable-zero-copy";
/// RAM trim (2026-12-24, task-manager screenshot: 12 renderers / 1.1GB
/// private bytes with one visible tab): Chromium keeps a spare renderer
/// warm for the next site and keeps back/forward-cache pages alive in
/// renderer memory after navigation/close. Both are pure idle RAM for
/// Vayuna's RAM targets; cost is slightly slower first navigation to a
/// new site and back/forward reloads instead of instant restore.
/// Applied to every non-Safe preset. --renderer-process-limit is
/// deliberately NOT set: it forces cross-site renderer sharing (one
/// crash/jank hits many tabs, site isolation weakened); users can add
/// it via custom extra args if they accept that trade.
const MEMORY_ARGS: &str = "--disable-features=SpareRendererForSitePerProcess,BackForwardCache,Prerender2,SpeculationRules,InterestFeedContentSuggestions --disable-back-forward-cache --disable-sync --no-first-run --disable-default-apps --metrics-recording-only";
/// Aggressive memory saver (Settings > Performance, DEFAULT since
/// ui_version 4 per user request "memory saving should be default",
/// restart to change): cap renderer processes and share one renderer
/// per site (not per site-instance). Real tradeoffs: cross-site
/// renderer sharing means one renderer crash/jank can hit several
/// tabs and site isolation is weaker than process-per-site-instance.
/// Balanced remains available in Settings; picking it after the v4
/// migration sticks. Disk/media cache caps (256/64 MiB) bound cache
/// index/service memory and disk growth; cost is more re-downloads on
/// revisit-heavy browsing, which is why they are Aggressive-only.
/// Reduced site isolation stays a separate,
/// explicitly warned opt-in.
const AGGRESSIVE_MEMORY_ARGS: &str =
    "--renderer-process-limit=6 --process-per-site --disk-cache-size=268435456 --media-cache-size=67108864";
/// Explicit unsafe opt-in only (separate checkbox + warning):
/// disabling site isolation is the single biggest renderer-count
/// lever and a real security downgrade (Spectre-class cross-site
/// data exposure in shared renderers). Custom extra args still block
/// this switch; only this recorded setting can add it.
const REDUCED_ISOLATION_ARGS: &str =
    "--disable-site-isolation-trials --disable-features=IsolateOrigins,SitePerProcess";
/// Fast preset (Settings > Performance, value "maxfps" for compatibility).
/// Stable + fast: follows display refresh rate like Thorium (vsync and
/// frame-rate limit stay ON — uncapping only inflates benchmarks, tears,
/// and burns GPU). Single --enable-features and single --disable-features
/// (in BASE_ARGS) so Chromium flag merging is unambiguous.
// CPU trim (2026-12-24): 4 raster threads matches the target 4C/8T
// class without oversubscribing the renderer main thread on heavy
// WebGL; Translate/MediaRouter/OptimizationHints/
// AutofillServerCommunication are Edge services Vayuna never surfaces
// (translate is a Google Translate tab), so their background work is
// pure cost. Unknown/disabled features are ignored by WebView2 if a
// runtime drops them. Vsync/frame limit stay ON (refresh-following).
const MAX_FPS_ARGS: &str = "--use-angle=d3d11 --enable-features=CanvasOopRasterization --disable-features=Translate,MediaRouter,OptimizationHints,AutofillServerCommunication --ignore-gpu-blocklist --enable-gpu-rasterization --enable-zero-copy --enable-native-gpu-memory-buffers --gpu-rasterization-msaa-sample-count=0 --num-raster-threads=4";
/// Experimental GPU preset: D3D11On12 ANGLE + Skia Graphite (Dawn/D3D12)
/// plus raster/compositing switches that remove known fallback/copy paths.
/// This is an A/B preset, not a claim: driver-bug workarounds are off and
/// Graphite/D3D11On12 can artifact or regress on some drivers. FishGL and
/// edge://gpu on the target PC decide whether it survives.
const EXPERIMENTAL_GPU_ARGS: &str = "--use-angle=d3d11on12 --enable-features=CanvasOopRasterization,SkiaGraphite --disable-features=Translate,MediaRouter,OptimizationHints,AutofillServerCommunication --ignore-gpu-blocklist --enable-gpu-rasterization --enable-zero-copy --enable-native-gpu-memory-buffers --disable-software-rasterizer --gpu-rasterization-msaa-sample-count=0 --num-raster-threads=4 --disable-gpu-driver-bug-workarounds";
/// Experimental Vulkan preset: ANGLE Vulkan for WebGL and Chromium's
/// Vulkan compositor/raster path. Kept separate from Experimental GPU so
/// a FishGL delta can be attributed to the backend change. NVIDIA's
/// Vulkan driver is mature, but WebView2 presentation interop may copy.
const EXPERIMENTAL_VULKAN_ARGS: &str = "--use-angle=vulkan --use-vulkan=native --enable-features=CanvasOopRasterization,Vulkan,DefaultANGLEVulkan,VulkanFromANGLE,UseVulkanForWebGL --disable-features=Translate,MediaRouter,OptimizationHints,AutofillServerCommunication --ignore-gpu-blocklist --enable-gpu-rasterization --enable-zero-copy --enable-native-gpu-memory-buffers --disable-software-rasterizer --gpu-rasterization-msaa-sample-count=0 --num-raster-threads=4 --disable-gpu-driver-bug-workarounds";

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
    /// Renderer/GPU process crashed; frontend shows
    /// "Crashed — reloading…" until a load finishes cleanly.
    #[serde(default)]
    crashed: bool,
    #[serde(skip)]
    crash_reloads: u32,
    #[serde(skip)]
    last_crash_reload: Option<Instant>,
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
/// Fast (stable) is the default for NEW profiles (user-approved
/// smooth on Twitch/heavy 3D, refresh-following). Existing profiles
/// keep their stored choice: load_settings only falls back to this
/// when no settings row / no gpuPreset field exists.
fn default_gpu_preset() -> String { "maxfps".into() }
fn default_startup_mode() -> String { "session".into() }
/// Aggressive is the default memory saver level (user request:
/// fast + low RAM by default). Existing profiles on the old
/// Balanced default migrate once via ui_version 4.
fn default_memory_saver_level() -> String { "aggressive".into() }

/// Current UI schema version. Bump when a one-time design migration is
/// added to migrate_settings.
const CURRENT_UI_VERSION: u32 = 4;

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
    if settings.ui_version < 2 {
        settings.bookmarks_bar_mode = "newtab".into();
        settings.bookmarks_bar = true; // legacy mirror: mode != "never"
    }
    if settings.ui_version < 3
        && settings.suspend_mins == 5
        && settings.discard_mins == 30
        && settings.max_loaded_tabs == 8
    {
        // v3: leaner memory-saver defaults. Only profiles still on
        // the exact old defaults move; any customized value is kept.
        settings.suspend_mins = 2;
        settings.discard_mins = 15;
        settings.max_loaded_tabs = 5;
    }
    if settings.ui_version < 4 && settings.memory_saver_level == "balanced" {
        // v4: Aggressive memory saver is the default (user request).
        // Balanced was the previous default and Aggressive had only
        // just shipped as an opt-in, so a stored "balanced" is the
        // old default, not a deliberate choice. Anyone who picks
        // Balanced in Settings after this keeps it (ui_version is
        // current, migration never re-runs).
        settings.memory_saver_level = "aggressive".into();
    }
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
    if !matches!(settings.memory_saver_level.as_str(), "balanced" | "aggressive") {
        settings.memory_saver_level = default_memory_saver_level();
    }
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
    /// First-run uBlock Origin Lite offer dismissed/removed: never
    /// nag again. uBO Lite is the only recommended preinstall; it is
    /// NOT bundled (no offline copy in the repo), so a fresh profile
    /// gets a one-click offer on the extensions page instead of a
    /// silent download (zero-requests consent rule). Removing uBO
    /// Lite also sets this via the removal tombstone check.
    #[serde(default)]
    ubo_offer_dismissed: bool,
    /// Memory saver level: "aggressive" (default) | "balanced"
    /// (aggressive = renderer-process-limit + process-per-site;
    /// restart to change).
    #[serde(default = "default_memory_saver_level")]
    memory_saver_level: String,
    /// Explicit unsafe opt-in: disable site isolation for RAM.
    /// Default off, warning in UI, restart to apply.
    #[serde(default)]
    reduce_site_isolation: bool,
    /// Native Rust chrome (strip/menus/omnibox in the shell process,
    /// no chrome UI renderer). Default ON (Phases 2-4); turn off only
    /// if something looks wrong. Applies after restart.
    /// VAYUNA_NATIVE_CHROME=0/false or 1/true overrides either way.
    /// Vertical tabs, app mode and incognito still use web chrome.
    #[serde(default = "default_true")]
    native_chrome: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            search_engine: "duckduckgo".into(),
            suspend_mins: 2,
            discard_mins: 15,
            max_loaded_tabs: 5,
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
            ubo_offer_dismissed: false,
            memory_saver_level: default_memory_saver_level(),
            reduce_site_isolation: false,
            native_chrome: true,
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
    /// Native chrome active this session (setting/env on, strip
    /// created, not app-mode/vertical). Internal-page frontend uses
    /// it to know shortcuts/menus are Rust-owned.
    native_chrome: bool,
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
    /// Native chrome strip HWND (0 = not created / fallback).
    native_hwnd: isize,
    /// Legacy Phase-1 omnibox reveal. Native mode no longer reveals a
    /// webview strip (there is none; the EDIT control edits in place).
    /// Kept so layout()/fallback code paths stay one shape; always
    /// false in native mode.
    native_omnibox_reveal: bool,
    /// Native omnibox/find EDIT control HWND (child of the strip,
    /// 0 = not created). Hidden unless editing.
    native_edit_hwnd: isize,
    /// 0 = not editing, 1 = omnibox, 2 = find-in-page.
    native_edit_mode: u8,
    /// Text to restore on Esc (omnibox URL / previous find query).
    native_edit_original: String,
    /// Last find query (Ctrl+F reopens with it selected).
    native_find_text: String,
    /// Suppress EN_CHANGE handling while we set EDIT text ourselves.
    native_edit_suppress_change: bool,
    /// Suppress EDIT blur-hide while a native menu/suggestion pick is
    /// being dispatched (focus is moving on purpose).
    native_edit_suppress_blur: bool,
    /// Suggestions popup HWND (no-activate popup owned by the strip;
    /// 0 = closed) + its rows (url, title, kind) and keyboard index.
    native_suggest_hwnd: isize,
    native_suggestions: Vec<(String, String, String)>,
    native_suggest_selected: Option<usize>,
    /// A native menu callback should not steal focus back (tab close /
    /// navigation already decided where focus goes).
    native_menu_suppress_focus: bool,
    /// Consent menu already shown this session (Later = ask next launch).
    native_consent_prompted: bool,
    /// Hidden bootstrap webview label used for extension sync when no
    /// chrome webview exists (closed shortly after sync dispatch).
    bootstrap_label: Option<String>,
    /// One-time permission grants from the native permission menu
    /// ("Allow once"): (host, kind), consumed by the next request.
    native_permission_once: std::collections::HashSet<(String, String)>,
    /// Signature of what the native strip last painted via the
    /// emit_state path; identical signature = skip invalidate.
    /// emit_state fires on title changes, page loads, download
    /// ticks etc. — repainting the whole strip for each made the
    /// address bar flicker even when nothing visible changed.
    native_paint_sig: u64,
    /// Cached EDIT background brush (COLORREF it was made for).
    native_edit_brush: isize,
    native_edit_brush_color: u32,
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
    /// Browser fullscreen (F11/menu): window is fullscreen AND the
    /// strip is hidden, content edge-to-edge. Previously layout()
    /// always reserved the strip, so "fullscreen" kept an 80px
    /// chrome bar and content never filled the display.
    browser_fullscreen: bool,
    /// HTML5 element fullscreen (video): tab id whose webview
    /// reported ContainsFullScreenElement. Same treatment: window
    /// fullscreen + strip hidden; cleared on element exit / tab
    /// close / navigation away.
    html_fullscreen_tab: Option<u64>,
    /// Window was already browser-fullscreen when HTML5 fullscreen
    /// started, so element exit must not leave window fullscreen.
    fullscreen_before_html: bool,
    /// Popup burst guard: opener tab -> recent window.open times.
    /// Tauri exposes no user-gesture flag, so a burst (>3 in 5s
    /// from one tab) opens in background instead of tab-spamming
    /// the foreground; normal _blank clicks stay foreground.
    popup_burst: HashMap<u64, Vec<Instant>>,
    /// Native find match count (mode 2 EDIT), None until counted.
    native_find_count: Option<i64>,
    /// Group being renamed via EDIT mode 3.
    native_rename_group: Option<u64>,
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
    /// Behind a Mutex so the startup safe-mode fallback can swap in
    /// safe args + an alternate user-data folder if the first chrome
    /// webview creation fails; every later webview reads the same
    /// values, keeping args byte-identical within the folder.
    args: Mutex<String>,
    safe_mode: bool,
    active_gpu_preset: String,
    downloads_dir: PathBuf,
    blocked_count: AtomicU64,
    adblock_on: AtomicBool,
    main_thread: Mutex<Option<std::thread::ThreadId>>,
    data_dir: PathBuf,
    root_data_dir: PathBuf,
    profile_name: String,
    /// Explicit WebView2 user-data folder for EVERY profile, Default
    /// included (<data_dir>\EBWebView). The Default profile used to
    /// pass no data_directory, so WebView2 used an exe-adjacent folder
    /// — dev (target\debug), release (target\release) and installed
    /// (AppData\Local\Vayuna) each got a DIFFERENT folder, and
    /// args/folder mismatches failed chrome creation with
    /// ERROR_INVALID_STATE (0x8007139F), dropping the session into
    /// safe fallback without the Fast preset or extensions. One
    /// explicit appdata folder is shared by all three. Behind a Mutex
    /// so the startup fallback ladder can swap it (see setup).
    webview_data_dir: Mutex<PathBuf>,
    /// RwLock: read on EVERY resource request (parallel workers),
    /// written only on filter-list reload. A Mutex serialized all
    /// subresource checks across tabs/workers.
    filter_domains: RwLock<HashSet<String>>,
    filter_exceptions: RwLock<HashSet<String>>,
    /// Fast path: when no per-site adblock exceptions exist (the
    /// common case), the per-request handler skips the inner lock
    /// and page-host parse entirely.
    adblock_site_exceptions_nonempty: AtomicBool,
    vault: Mutex<VaultState>,
    incognito: Mutex<HashMap<u64, IncognitoWindow>>,
    next_incognito_id: AtomicU64,
    /// --app=<url> chromeless window.
    app_mode: bool,
    /// Task manager CPU sampling: pid -> (creation time, kernel+user
    /// CPU time in 100ns units, sample instant). Only touched while
    /// vayuna://taskmanager is open (1s frontend refresh); zero cost
    /// otherwise. Creation time guards against pid reuse.
    task_samples: Mutex<HashMap<u32, (u64, u64, Instant)>>,
    /// One task-manager sample at a time (Rust-side, in addition to
    /// the frontend guard): overlapping invokes return the cached
    /// sample instead of stacking COM process-info requests.
    task_sample_in_flight: AtomicBool,
    task_sample_cache: Mutex<Option<TaskManagerData>>,
    /// Native-strip favicon cache: host -> decoded pixels (None =
    /// negative cache, don't refetch). Capped; see favicon_for_url.
    favicon_cache: Mutex<HashMap<String, Option<std::sync::Arc<native_chrome::FaviconPixels>>>>,
    favicon_pending: Mutex<HashSet<String>>,
    /// Extension manifest icons decoded for native menus/strip:
    /// extension id -> pixels (None = no usable icon, puzzle glyph).
    ext_icon_cache: Mutex<HashMap<String, Option<std::sync::Arc<native_chrome::FaviconPixels>>>>,
    /// Pinned extensions for the native strip, refreshed at mutation
    /// points (install/enable/pin/remove/startup) so paint never
    /// hits the DB or manifest files.
    pinned_ext_cache: Mutex<Vec<native_chrome::PinnedExtension>>,
    /// Weak self-reference so paint code (which only has &AppState)
    /// can spawn favicon fetch threads holding an Arc.
    self_weak: Mutex<Option<std::sync::Weak<AppState>>>,
    /// Spawned single-purpose window (--url/--app/positional URL):
    /// shares the profile (cookies/history/extensions) but never
    /// writes the session or re-syncs extensions, so it cannot
    /// clobber the main window's restored tabs or cancel its
    /// navigations via AddBrowserExtension.
    ephemeral_session: bool,
    /// Native chrome desired this session: settings.native_chrome
    /// (default true) with VAYUNA_NATIVE_CHROME env override, minus
    /// app-mode and vertical-tabs-at-startup (documented web-chrome
    /// fallbacks). Strip creation failure also falls back (chrome
    /// webview is then created with the retry ladder); check
    /// native_chrome_active() for "actually painting natively".
    native_chrome: bool,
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
    // ALLOWLIST, not blocklist: extra args persist in settings and
    // merge last, so anything not a known GPU/perf switch is
    // dropped (proxy, load-extension, cert, sandbox, isolation,
    // logging, cache-dir overrides all die here by construction).
    const BOOL_OK: &[&str] = &[
        "--enable-gpu-rasterization",
        "--disable-gpu-rasterization",
        "--enable-zero-copy",
        "--disable-zero-copy",
        "--ignore-gpu-blocklist",
        "--disable-software-rasterizer",
        "--disable-gpu-driver-bug-workarounds",
        "--enable-native-gpu-memory-buffers",
        "--disable-native-gpu-memory-buffers",
        "--enable-gpu-memory-buffer-compositor-resources",
        "--disable-frame-rate-limit",
        "--disable-gpu-vsync",
        "--enable-accelerated-2d-canvas",
        "--disable-accelerated-2d-canvas",
        "--enable-accelerated-video-decode",
        "--disable-accelerated-video-decode",
        "--process-per-site",
        "--process-per-tab",
        "--disable-partial-raster",
        "--enable-oop-rasterization",
        "--disable-oop-rasterization",
        "--enable-raw-draw",
        "--disable-raw-draw",
        "--enable-skia-graphite",
        "--disable-skia-graphite",
        "--use-vulkan",
        "--disable-vulkan-surface",
        "--enable-unsafe-webgpu",
        "--disable-dawn-features",
    ];
    const FEATURE_OK: &[&str] = &[
        "CanvasOopRasterization", "SkiaGraphite", "Vulkan", "VulkanFromANGLE",
        "DefaultANGLEVulkan", "WebGPU", "WebGPUService", "RawDraw",
        "UseSkiaRenderer", "GpuRasterization", "ZeroCopyRasterization",
        "Accelerated2dCanvas", "Canvas2dLayerPromotion", "OverlayPrioritization",
        "DirectCompositionVideoOverlays", "UsePassthroughCommandDecoder",
        "EnableDrDc", "CheckerImaging", "CompositeAfterPaint",
    ];
    let mut out: Vec<String> = Vec::new();
    let mut total = 0usize;
    for token in input.split_whitespace() {
        if token.len() < 3 || token.len() > 256 || !token.starts_with("--") {
            continue;
        }
        if !token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_=,.:/+".contains(c))
        {
            continue;
        }
        let (name, value) = match token.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (token, None),
        };
        let kept: Option<String> = if BOOL_OK.contains(&name) && value.is_none() {
            Some(token.to_string())
        } else if name == "--use-angle" {
            match value {
                Some(v @ ("d3d11" | "d3d11on12" | "vulkan" | "gl" | "swiftshader")) => {
                    Some(format!("--use-angle={v}"))
                }
                _ => None,
            }
        } else if name == "--num-raster-threads" {
            value
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|n| (1..=16).contains(n))
                .map(|n| format!("--num-raster-threads={n}"))
        } else if name == "--gpu-rasterization-msaa-sample-count" {
            value
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|n| matches!(n, 0 | 2 | 4))
                .map(|n| format!("--gpu-rasterization-msaa-sample-count={n}"))
        } else if name == "--renderer-process-limit" {
            value
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|n| (2..=32).contains(n))
                .map(|n| format!("--renderer-process-limit={n}"))
        } else if name == "--enable-features" || name == "--disable-features" {
            let feats: Vec<&str> = value
                .unwrap_or("")
                .split(',')
                .filter(|f| FEATURE_OK.contains(f))
                .collect();
            if feats.is_empty() {
                None
            } else {
                Some(format!("{name}={}", feats.join(",")))
            }
        } else {
            None
        };
        if let Some(k) = kept {
            if total + k.len() + 1 > 1200 {
                break;
            }
            total += k.len() + 1;
            out.push(k);
        }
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
    let aggressive = if settings.memory_saver_level == "aggressive" {
        AGGRESSIVE_MEMORY_ARGS
    } else {
        ""
    };
    let isolation = if settings.reduce_site_isolation {
        REDUCED_ISOLATION_ARGS
    } else {
        ""
    };
    let args = merge_browser_args(&[
        BASE_ARGS,
        MEMORY_ARGS,
        aggressive,
        isolation,
        preset_args,
        &privacy,
        &extra,
    ]);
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
    if internal_route(url).is_some() {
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
        // Only allowlisted schemes navigate; anything else typed
        // (file://, ms-settings://, data:) becomes a search.
        if nav_scheme_allowed(input) || normalize_internal(input).is_some() {
            return input.to_string();
        }
        return search_url(engine, custom_search, input);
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

/// Loopback/private/link-local/reserved host (IP literal or local
/// name). Used to gate favicon prefetch; DNS names resolving to
/// private addresses are not caught (documented residual).
fn is_private_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".local") || h.ends_with(".localhost") {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_unspecified()
                || ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1])
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback() || ip.is_unspecified() || (ip.segments()[0] & 0xffc0) == 0xfe80
                || (ip.segments()[0] & 0xfe00) == 0xfc00
        }
        Err(_) => false,
    }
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
    // Suffix walk, zero allocation. HashSet lookup per suffix level
    // (was a linear scan of BLOCKED_DOMAINS per level per request).
    static SET: std::sync::OnceLock<HashSet<&'static str>> =
        std::sync::OnceLock::new();
    let set = SET.get_or_init(|| BLOCKED_DOMAINS.iter().copied().collect());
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

/// Fast host extraction for the per-request adblock handler: avoids a
/// full Url::parse for the common http/https/ws/wss shapes. Returns
/// None for anything unusual; caller falls back to host_of.
fn host_of_uri_fast<'a>(uri: &'a str) -> Option<Cow<'a, str>> {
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
    // Hosts are almost always already lowercase: borrow instead of
    // allocating a String for every subresource request.
    if host.bytes().any(|b| b.is_ascii_uppercase()) {
        Some(Cow::Owned(host.to_ascii_lowercase()))
    } else {
        Some(Cow::Borrowed(host))
    }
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
         CREATE INDEX IF NOT EXISTS idx_downloads_started ON downloads(started_at DESC);
         CREATE INDEX IF NOT EXISTS idx_extensions_installed ON extensions(installed_at);
         CREATE TABLE IF NOT EXISTS removed_extensions(
           our_id TEXT PRIMARY KEY, runtime_id TEXT NOT NULL DEFAULT '',
           name TEXT NOT NULL DEFAULT '', removed_at INTEGER NOT NULL DEFAULT 0);",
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
    // Folder index only AFTER the column exists: creating it in the
    // initial batch failed the whole init_db on pre-folder databases,
    // silently falling back to an in-memory DB.
    let _ = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_bookmarks_folder ON bookmarks(folder, created_at)",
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
        // Cap snapshot payload: UI only needs recent downloads;
        // full history stays in SQLite. Keeps chrome renderer lean.
        downloads: inner.downloads.iter().take(50).cloned().collect(),
        args: state.args.lock().unwrap().clone(),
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
        filter_rule_count: state.filter_domains.read().unwrap().len(),
        bookmarks_bar_visible: !state.app_mode
            && bookmarks_bar_visible(
                &inner.settings,
                !inner.bookmarks.is_empty(),
                active.map(|t| t.url.as_str()),
            ),
        default_zoom_factor: default_zoom,
        app_mode: state.app_mode,
        native_chrome: native_chrome_active(state, &inner),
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

/// Keep the per-request fast-path flag in sync after any mutation
/// of inner.adblock_disabled_sites.
fn refresh_adblock_exception_flag(state: &AppState) {
    let nonempty = !state.inner.lock().unwrap().adblock_disabled_sites.is_empty();
    state
        .adblock_site_exceptions_nonempty
        .store(nonempty, Ordering::Relaxed);
}

/// IsWindow guard for stored HWNDs. A stored handle outlives its
/// window whenever teardown races us (strip/chrome/popup/suggestions
/// destroyed, handle value later reused by an unrelated window):
/// painting/moving/posting to it is the "PostMessage failed ...
/// Invalid window handle (0x80070578)" class of bug, and at worst
/// touches a stranger's window. Every stored-HWND use goes through
/// here; callers clear the stored value when this returns None.
#[cfg(windows)]
fn live_hwnd(val: isize) -> Option<windows::Win32::Foundation::HWND> {
    if val == 0 {
        return None;
    }
    let hwnd = windows::Win32::Foundation::HWND(val as *mut _);
    if unsafe {
        windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)).as_bool()
    } {
        Some(hwnd)
    } else {
        None
    }
}

/// Labels that actually listen for vayuna://state: the fallback
/// chrome webview, the side panel, and internal-* local-page tabs.
/// Content tab-* webviews never load our bundle, so broadcasting
/// with app.emit() posted an eval into every open website tab on
/// every title/navigation emit — and into tabs mid-close, which is
/// where wry/tao print "PostMessage failed; invalid window
/// handle". Target only real listeners that still exist.
fn state_listener_labels(app: &AppHandle, state: &AppState) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for label in [CHROME_LABEL, SIDEPANEL_LABEL] {
        if app.get_webview(label).is_some() {
            labels.push(label.to_string());
        }
    }
    let internal: Vec<String> = {
        let inner = state.inner.lock().unwrap();
        inner
            .tabs
            .iter()
            .filter_map(|t| t.label.clone())
            .filter(|l| l.starts_with("internal-"))
            .collect()
    };
    for label in internal {
        if app.get_webview(&label).is_some() && !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
}

fn emit_state(app: &AppHandle, state: &AppState) {
    let snap = snapshot(state);
    for label in state_listener_labels(app, state) {
        let _ = app.emit_to(label.as_str(), "vayuna://state", snap.clone());
    }
    native_chrome_repaint_if_changed(state);
}

/// Targeted emit for chrome/internal-only events (ext popup closed,
/// extension error/fallback): same reasoning as emit_state — never
/// broadcast into content tabs or closing webviews.
fn emit_to_ui<T: Clone + Serialize>(app: &AppHandle, state: &AppState, event: &str, payload: T) {
    for label in state_listener_labels(app, state) {
        let _ = app.emit_to(label.as_str(), event, payload.clone());
    }
}

/// FNV-1a over everything the native strip paints that emit_state
/// can change (hover/maximized repaint directly at their call
/// sites, favicon arrival invalidates directly). Pure-ish: reads
/// inner once, no allocations beyond the lock.
fn native_paint_signature(state: &AppState) -> u64 {
    let inner = state.inner.lock().unwrap();
    let mut h: u64 = 0xcbf29ce484222325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
    };
    mix(&inner.active_id.to_le_bytes());
    mix(&[inner.native_edit_mode]);
    mix(&inner.native_find_count.unwrap_or(-1).to_le_bytes());
    for g in &inner.groups {
        mix(&g.id.to_le_bytes());
        mix(g.name.as_bytes());
        mix(g.color.as_bytes());
        mix(&[g.collapsed as u8]);
    }
    for t in &inner.tabs {
        mix(&t.id.to_le_bytes());
        mix(t.title.as_bytes());
        mix(t.url.as_bytes());
        mix(&[t.pinned as u8, t.audio as u8, t.muted as u8, t.crashed as u8, t.loading as u8]);
        // Favicon-ready state: letter disc -> bitmap (or negative
        // cache) is a visible change; without this the emit path
        // could skip the repaint that swaps it in, or repaint
        // spuriously. Lookup only — never triggers a fetch.
        mix(&favicon_cache_state(state, &t.url).to_le_bytes());
    }
    for b in &inner.bookmarks {
        mix(b.title.as_bytes());
        mix(b.url.as_bytes());
        mix(b.folder.as_bytes());
        mix(&favicon_cache_state(state, &b.url).to_le_bytes());
    }
    mix(inner.settings.theme.as_bytes());
    mix(inner.settings.accent.as_bytes());
    mix(inner.settings.bookmarks_bar_mode.as_bytes());
    mix(&[inner.settings.show_home_button as u8]);
    // Download progress bar: whole-percent buckets are plenty.
    let pct = inner
        .downloads
        .iter()
        .find(|d| d.state == "downloading" && d.total_bytes > 0)
        .map(|d| (d.received_bytes * 100 / d.total_bytes) as u8)
        .unwrap_or(255);
    mix(&[pct]);
    drop(inner);
    // Pinned extension icons: pin/unpin/enable/icon arrival repaint.
    for ext in state.pinned_ext_cache.lock().unwrap().iter() {
        mix(ext.id.as_bytes());
        mix(&[ext.enabled as u8]);
        mix(&ext.icon.as_ref().map(|i| i.id).unwrap_or(0).to_le_bytes());
    }
    h
}

/// emit_state-path repaint: skip the invalidate entirely when
/// nothing the strip paints changed (task-manager 1s refresh,
/// SPA title churn, loading ticks on background tabs). Direct
/// callers (hover, menus, EDIT show/hide, tab close) still use
/// native_chrome_repaint / _sync unconditionally.
fn native_chrome_repaint_if_changed(state: &AppState) {
    let sig = native_paint_signature(state);
    {
        let mut inner = state.inner.lock().unwrap();
        if inner.native_hwnd == 0 || inner.native_paint_sig == sig {
            return;
        }
        inner.native_paint_sig = sig;
    }
    native_chrome_repaint(state);
}

/// Throttled variant for hot paths (title changes can fire many
/// times/sec on SPA/3D sites; each persist is DELETE + N INSERTs).
/// At most one write per 2s; tab ops and window close call
/// persist_session directly, so the final state is never lost.
fn persist_session_throttled(state: &AppState) {
    static LAST_MS: AtomicI64 = AtomicI64::new(0);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let last = LAST_MS.load(Ordering::Relaxed);
    if now_ms - last >= 2000
        && LAST_MS
            .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        persist_session(state);
    }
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
    if !(url.starts_with("https://") || url.starts_with("http://"))
        || is_app_origin(url)
    {
        return; // history: web URLs only, no file/data/extension/app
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
// Native chrome (Phases 2-4, default on)
// ---------------------------------------------------------------------------
// The native strip paints tabs/toolbar/bookmarks in the shell process;
// menus/dropdowns are native popup windows (native_chrome::win::
// show_menu); the omnibox and find bar are a native EDIT control over
// the omnibox pill; internal pages/NTP/panels are internal-* tab
// webviews. When strip creation succeeds NO chrome webview is created
// at all — that is the ~60 MB UI-renderer saving. Fallbacks (setting
// off, env off, vertical tabs, app mode, incognito, strip failure)
// keep the web chrome exactly as before.
//
// Accessibility: keyboard operation is complete (Ctrl+L/T/W/Tab,
// F11/F12, Shift+Esc, menu arrows/type-ahead/Enter/Esc, EDIT is a
// real Win32 control so IME/clipboard/screen-reader text access work,
// strip window carries a title). A UIA provider for the custom-drawn
// strip elements is deferred (Phase 4 in NATIVE-CHROME.md); screen
// readers see the strip as one titled window plus the EDIT control.

/// Native chrome desired? Env override wins over the setting:
/// VAYUNA_NATIVE_CHROME=0/false -> off, 1/true -> on, anything else
/// (or unset) -> settings.native_chrome (default true).
fn native_chrome_flag(settings: &Settings) -> bool {
    match std::env::var("VAYUNA_NATIVE_CHROME") {
        Ok(v) if v == "0" || v.eq_ignore_ascii_case("false") => false,
        Ok(v) if v == "1" || v.eq_ignore_ascii_case("true") => true,
        _ => settings.native_chrome,
    }
}

/// Native strip is painting the chrome right now: desired, strip
/// window created, not app-mode, horizontal tabs. Vertical-tabs mode
/// is a documented web-chrome fallback: at startup it disables native
/// entirely (chrome webview created); toggled live, set_settings
/// creates the chrome webview and this returns false until toggled
/// back (the strip window stays, hidden).
fn native_chrome_active(state: &AppState, inner: &Inner) -> bool {
    state.native_chrome
        && !state.app_mode
        && inner.native_hwnd != 0
        && !inner.settings.vertical_tabs
}

fn native_accent(accent: &str, light: bool) -> native_chrome::Color {
    use native_chrome::Color;
    match (accent, light) {
        ("terminal", false) => Color(0x2f, 0xe6, 0x73),
        ("terminal", true) => Color(0x13, 0x73, 0x33),
        ("cyan", false) => Color(0x22, 0xd3, 0xee),
        ("cyan", true) => Color(0x0b, 0x72, 0x85),
        ("blue", false) => Color(0x8a, 0xb4, 0xf8),
        ("blue", true) => Color(0x0b, 0x57, 0xd0),
        ("violet", false) => Color(0xb4, 0x8c, 0xe8),
        ("violet", true) => Color(0x84, 0x30, 0xce),
        ("amber", false) => Color(0xf2, 0xc1, 0x4e),
        ("amber", true) => Color(0x93, 0x5f, 0x00),
        ("rose", false) => Color(0xf2, 0x8b, 0xa8),
        ("rose", true) => Color(0xc2, 0x18, 0x5b),
        (_, false) => Color(0xb8, 0xc0, 0xcc),
        (_, true) => Color(0x5f, 0x63, 0x68),
    }
}

#[cfg(windows)]
fn system_prefers_light() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD,
    };
    let sub: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let val: Vec<u16> = "AppsUseLightTheme"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut data: u32 = 0;
    let mut len: u32 = 4;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut u32 as *mut core::ffi::c_void),
            Some(&mut len),
        )
    };
    err.is_ok() && data != 0
}
#[cfg(not(windows))]
fn system_prefers_light() -> bool {
    false
}

fn native_theme(settings: &Settings) -> native_chrome::ChromeTheme {
    let light = match settings.theme.as_str() {
        "light" => true,
        "system" => system_prefers_light(),
        _ => false,
    };
    let mut theme = if light {
        native_chrome::ChromeTheme::light_neutral()
    } else {
        native_chrome::ChromeTheme::dark_neutral()
    };
    theme.accent = native_accent(&settings.accent, light);
    theme
}

// ---------------------------------------------------------------------------
// Native-strip favicons. The strip used to draw only a letter disc
// ("site icons not appearing"). Real icons: per-host cache of
// decoded pixels; on a miss, one background fetch of
// <origin>/favicon.ico (the same URL the web chrome <img> uses —
// only hosts already open in a tab or bookmarked, so no new
// tracking surface), decoded with WIC (PNG/ICO/JPEG/BMP) to
// premultiplied BGRA, then a strip repaint. Failures are
// negative-cached; the cache is capped; the letter disc remains
// the fallback while loading / on failure.
// ---------------------------------------------------------------------------

const FAVICON_CACHE_CAP: usize = 512;

/// Paint-signature state for a URL's favicon, lookup only (no
/// fetch): 0 = no icon expected (non-http), 1 = not cached yet
/// (letter disc showing), 2 = negative-cached (disc is final),
/// otherwise the decoded icon's unique id + 3.
/// The Vayuna mark for new-tab / internal tabs (the letter disc
/// "N" read as a placeholder). Neutral mono bitmap generated by
/// scripts/generate-logo-bitmap.py from the same geometry as
/// vayunaLogo() in main.ts; one shared Arc so the paint signature
/// and HBITMAP cache stay stable (no flicker).
fn vayuna_logo_favicon() -> std::sync::Arc<native_chrome::FaviconPixels> {
    static LOGO: std::sync::OnceLock<std::sync::Arc<native_chrome::FaviconPixels>> =
        std::sync::OnceLock::new();
    LOGO.get_or_init(|| {
        std::sync::Arc::new(native_chrome::FaviconPixels::new(
            48,
            48,
            include_bytes!("../resources/logo-neutral-48.bgra").to_vec(),
        ))
    })
    .clone()
}

/// URLs that are Vayuna's own surfaces: NTP + internal pages.
fn is_vayuna_surface_url(url: &str) -> bool {
    url == NEW_TAB_URL || internal_route(url).is_some() || url.starts_with("vayuna:")
}

fn favicon_cache_state(state: &AppState, url: &str) -> u64 {
    if is_vayuna_surface_url(url) {
        return vayuna_logo_favicon().id.wrapping_add(3);
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return 0;
    }
    let Some(host) = host_of(url) else { return 0 };
    let cache = state.favicon_cache.lock().unwrap();
    match cache.get(&host) {
        None => 1,
        Some(None) => 2,
        Some(Some(px)) => px.id.wrapping_add(3),
    }
}

fn favicon_for_url(
    state: &AppState,
    url: &str,
) -> Option<std::sync::Arc<native_chrome::FaviconPixels>> {
    if is_vayuna_surface_url(url) {
        return Some(vayuna_logo_favicon());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let host = host_of(url)?;
    // SSRF/prefetch guard: never curl private/loopback/link-local
    // hosts for an icon (bookmarks/history would probe the LAN).
    if is_private_host(&host) {
        return None;
    }
    {
        let cache = state.favicon_cache.lock().unwrap();
        if let Some(entry) = cache.get(&host) {
            return entry.clone();
        }
    }
    // Miss: kick off one async fetch per host (never blocks paint).
    {
        let mut pending = state.favicon_pending.lock().unwrap();
        if pending.contains(&host) || pending.len() >= 16 {
            return None;
        }
        pending.insert(host.clone());
    }
    let Some(state) = state
        .self_weak
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|w| w.upgrade())
    else {
        state.favicon_pending.lock().unwrap().remove(&host);
        return None;
    };
    let origin = url::Url::parse(url)
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
    std::thread::spawn(move || {
        let pixels = if origin.is_empty() {
            None
        } else {
            fetch_and_decode_favicon(&format!("{origin}/favicon.ico"))
        };
        {
            let mut cache = state.favicon_cache.lock().unwrap();
            if cache.len() >= FAVICON_CACHE_CAP {
                // Evict half, never clear-all: clearing made every
                // visible favicon flash back to its letter disc and
                // refetch (the reported favicon flicker).
                let evict: Vec<String> =
                    cache.keys().take(FAVICON_CACHE_CAP / 2).cloned().collect();
                for k in evict {
                    cache.remove(&k);
                }
            }
            cache.insert(host.clone(), pixels);
        }
        state.favicon_pending.lock().unwrap().remove(&host);
        // Signature now includes this icon; record it so the next
        // emit_state does not full-repaint the strip for a change
        // the targeted invalidate below already shows.
        let sig = native_paint_signature(&state);
        state.inner.lock().unwrap().native_paint_sig = sig;
        // Invalidate ONLY the tab/bookmark rects showing this host,
        // not the whole strip: full-strip invalidates on every
        // favicon arrival repainted text/icons under the user's
        // eyes. Falls back to a full invalidate if geometry is
        // unavailable but the host is visible somewhere.
        #[cfg(windows)]
        native_invalidate_favicon_host(&state, &host);
    });
    None
}

/// Invalidate just the strip rects that display `host`'s favicon
/// (its tabs + visible bookmarks-bar items).
#[cfg(windows)]
fn native_invalidate_favicon_host(state: &AppState, host: &str) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::InvalidateRect;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let (hwnd_val, tabs, bookmark_urls, bar_visible, show_home) = {
        let inner = state.inner.lock().unwrap();
        let active = inner.tabs.iter().find(|t| t.id == inner.active_id);
        (
            inner.native_hwnd,
            inner
                .tabs
                .iter()
                .map(|t| (t.id, t.title.clone(), t.pinned, t.id == inner.active_id, t.url.clone()))
                .collect::<Vec<_>>(),
            inner.bookmarks.iter().map(|b| b.url.clone()).collect::<Vec<_>>(),
            bookmarks_bar_visible(
                &inner.settings,
                !inner.bookmarks.is_empty(),
                active.map(|t| t.url.as_str()),
            ),
            inner.settings.show_home_button,
        )
    };
    let Some(hwnd) = live_hwnd(hwnd_val) else {
        return;
    };
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
    }
    if client.right <= 0 || client.bottom <= 0 {
        return;
    }
    let (titles, folders): (Vec<String>, Vec<bool>) = {
        let inner = state.inner.lock().unwrap();
        let entries = native_bookmark_bar_entries(&inner);
        (
            entries.iter().map(|e| e.title.clone()).collect(),
            entries.iter().map(|e| e.folder.is_some()).collect(),
        )
    };
    let tab_infos: Vec<native_chrome::TabInfo> = tabs
        .iter()
        .map(|(id, title, pinned, active, _)| native_chrome::TabInfo {
            id: *id,
            title: title.clone(),
            pinned: *pinned,
            active: *active,
            audible: false,
            crashed: false,
            favicon: None,
        })
        .collect();
    // Derive DPI scale from strip height vs layout height (this
    // thread has no AppHandle for scale_factor()).
    let pinned_count = state.pinned_ext_cache.lock().unwrap().len();
    let probe = native_chrome::compute_layout_ex(
        1280.0,
        &tab_infos,
        bar_visible,
        show_home,
        pinned_count,
        &titles,
        &folders,
    );
    let scale = client.bottom as f32 / probe.total_height.max(1.0);
    if !(0.5..=4.0).contains(&scale) {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        return;
    }
    let layout = native_chrome::compute_layout_ex(
        client.right as f32 / scale,
        &tab_infos,
        bar_visible,
        show_home,
        pinned_count,
        &titles,
        &folders,
    );
    let mut invalidated = false;
    let mut invalidate = |r: native_chrome::Rect| {
        // Expand 2 DIP for disc/hover edges.
        let rc = RECT {
            left: ((r.x - 2.0) * scale).floor() as i32,
            top: ((r.y - 2.0) * scale).floor() as i32,
            right: ((r.right() + 2.0) * scale).ceil() as i32,
            bottom: ((r.bottom() + 2.0) * scale).ceil() as i32,
        };
        unsafe {
            let _ = InvalidateRect(Some(hwnd), Some(&rc), false);
        }
        invalidated = true;
    };
    for ((_, _, pinned, _, url), (_, rect)) in tabs.iter().zip(layout.tab_rects.iter()) {
        if host_of(url).as_deref() == Some(host) {
            invalidate(native_chrome::tab_favicon_rect(*rect, *pinned));
        }
    }
    if bar_visible {
        for (i, rect) in &layout.bookmark_rects {
            if bookmark_urls
                .get(*i)
                .and_then(|u| host_of(u))
                .as_deref()
                == Some(host)
            {
                invalidate(*rect);
            }
        }
    }
    let _ = invalidated; // not visible: nothing to repaint
}

fn fetch_and_decode_favicon(
    favicon_url: &str,
) -> Option<std::sync::Arc<native_chrome::FaviconPixels>> {
    // System curl (same pattern as filter-list update): 3s timeout,
    // 256 KB cap, redirects followed (many sites 301 /favicon.ico).
    let output = std::process::Command::new("curl")
        .args([
            "-sL",
            // Never let a redirect bounce the fetch to file:// or
            // another scheme (SSRF-ish local-file read via icon).
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-redirs",
            "5",
            "--max-time",
            "3",
            "--max-filesize",
            "262144",
            "-A",
            "Mozilla/5.0",
            favicon_url,
        ])
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.len() < 16 {
        return None;
    }
    decode_favicon_bytes(&output.stdout)
}

#[cfg(windows)]
fn decode_favicon_bytes(
    bytes: &[u8],
) -> Option<std::sync::Arc<native_chrome::FaviconPixels>> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = factory.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        // ICO files hold several sizes; pick the frame closest to
        // 32px (drawn at 16 DIP, so 32 covers 200% DPI).
        let count = decoder.GetFrameCount().unwrap_or(1);
        let mut best: Option<(i32, windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode)> =
            None;
        for i in 0..count {
            if let Ok(frame) = decoder.GetFrame(i) {
                let (mut w, mut h) = (0u32, 0u32);
                let _ = frame.GetSize(&mut w, &mut h);
                let score = (w as i32 - 32).abs();
                if best.as_ref().map(|(s, _)| score < *s).unwrap_or(true) {
                    best = Some((score, frame));
                }
            }
        }
        let frame = best?.1;
        let scaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, 32, 32, WICBitmapInterpolationModeFant)
            .ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let mut bgra = vec![0u8; 32 * 32 * 4];
        converter
            .CopyPixels(std::ptr::null(), 32 * 4, &mut bgra)
            .ok()?;
        // Fully transparent = broken icon; keep the letter disc.
        if bgra.chunks_exact(4).all(|px| px[3] == 0) {
            return None;
        }
        let _ = Interface::as_raw(&factory);
        Some(std::sync::Arc::new(native_chrome::FaviconPixels::new(
            32, 32, bgra,
        )))
    }
}
#[cfg(not(windows))]
fn decode_favicon_bytes(
    _bytes: &[u8],
) -> Option<std::sync::Arc<native_chrome::FaviconPixels>> {
    None
}

/// One bookmarks-bar entry in display order: a top-level bookmark
/// or a folder button grouping its bookmarks (Chrome model, same
/// as the web fallback). The native bar used to flatten every
/// bookmark inline — crowded truncated row, no folders, no
/// overflow (user screenshot).
struct NativeBarEntry {
    title: String,
    url: String, // empty for folders
    bookmark_index: Option<usize>,
    folder: Option<String>,
}

fn native_bookmark_bar_entries(inner: &Inner) -> Vec<NativeBarEntry> {
    let mut entries: Vec<NativeBarEntry> = Vec::new();
    let mut folder_names: Vec<String> = Vec::new();
    for (i, b) in inner.bookmarks.iter().enumerate() {
        if b.folder.is_empty() {
            entries.push(NativeBarEntry {
                title: if b.title.is_empty() { b.url.clone() } else { b.title.clone() },
                url: b.url.clone(),
                bookmark_index: Some(i),
                folder: None,
            });
        } else if !folder_names.contains(&b.folder) {
            folder_names.push(b.folder.clone());
        }
    }
    folder_names.sort();
    for name in folder_names {
        entries.push(NativeBarEntry {
            title: name.clone(),
            url: String::new(),
            bookmark_index: None,
            folder: Some(name),
        });
    }
    entries
}

/// Build paint data from AppState. Locks inner briefly; never call
/// while holding the inner lock.
fn native_paint_data(
    state: &AppState,
    hover: Option<native_chrome::HitTarget>,
    maximized: bool,
) -> native_chrome::PaintData {
    // Snapshot everything needed under the inner lock, then DROP it
    // before favicon lookups: favicon_for_url locks other mutexes
    // and spawns fetch threads, and paint must never hold `inner`
    // across that (lock contention showed as strip jank/flicker).
    let (
        mut tabs,
        tab_urls,
        editing,
        omnibox_text,
        theme,
        bar_visible,
        bookmark_titles,
        bookmark_urls,
        bookmark_folders,
        site_icon_kind,
        show_home,
        bookmarked,
        loading,
        download_progress,
    ) = {
        let inner = state.inner.lock().unwrap();
        let active = inner.tabs.iter().find(|t| t.id == inner.active_id);
        let download_progress = inner
            .downloads
            .iter()
            .find(|d| d.state == "downloading" && d.total_bytes > 0)
            .map(|d| d.received_bytes as f32 / d.total_bytes as f32);
        (
            inner
                .tabs
                .iter()
                .map(|t| native_chrome::TabInfo {
                    id: t.id,
                    title: t.title.clone(),
                    pinned: t.pinned,
                    active: t.id == inner.active_id,
                    audible: t.audio && !t.muted,
                    crashed: t.crashed,
                    favicon: None,
                })
                .collect::<Vec<_>>(),
            inner.tabs.iter().map(|t| t.url.clone()).collect::<Vec<_>>(),
            inner.native_edit_mode != 0,
            // While the EDIT control is up it owns the pill text;
            // paint the pill empty behind it so no stale URL peeks.
            if inner.native_edit_mode != 0 {
                String::new()
            } else {
                active
                    .map(|t| {
                        if t.url == NEW_TAB_URL {
                            String::new()
                        } else {
                            t.url.clone()
                        }
                    })
                    .unwrap_or_default()
            },
            native_theme(&inner.settings),
            bookmarks_bar_visible(
                &inner.settings,
                !inner.bookmarks.is_empty(),
                active.map(|t| t.url.as_str()),
            ),
            {
                let entries = native_bookmark_bar_entries(&inner);
                entries.iter().map(|e| e.title.clone()).collect::<Vec<_>>()
            },
            {
                let entries = native_bookmark_bar_entries(&inner);
                entries.iter().map(|e| e.url.clone()).collect::<Vec<_>>()
            },
            {
                let entries = native_bookmark_bar_entries(&inner);
                entries.iter().map(|e| e.folder.is_some()).collect::<Vec<_>>()
            },
            if active.map(|t| t.url.starts_with("https://")).unwrap_or(false) {
                1
            } else if active.map(|t| t.url.starts_with("http://")).unwrap_or(false) {
                2
            } else {
                0
            },
            inner.settings.show_home_button,
            active
                .map(|t| inner.bookmarks.iter().any(|b| b.url == t.url))
                .unwrap_or(false),
            active.map(|t| t.loading).unwrap_or(false),
            download_progress,
        )
    };
    for (tab, url) in tabs.iter_mut().zip(tab_urls.iter()) {
        tab.favicon = favicon_for_url(state, url);
    }
    // Bookmark favicons only when the bar is actually visible:
    // fetching for every bookmark on every paint (bar hidden,
    // overflow items included) churned the cache and network.
    let bookmark_favicons = if bar_visible {
        bookmark_urls
            .iter()
            .map(|u| favicon_for_url(state, u))
            .collect()
    } else {
        vec![None; bookmark_urls.len()]
    };
    let pinned_extensions = state.pinned_ext_cache.lock().unwrap().clone();
    let find_count = {
        let inner = state.inner.lock().unwrap();
        if inner.native_edit_mode == 2 {
            inner.native_find_count
        } else {
            None
        }
    };
    native_chrome::PaintData {
        find_count,
        pinned_extensions,
        tabs,
        omnibox_editing: editing,
        omnibox_text,
        theme,
        bookmarks_bar_visible: bar_visible,
        bookmark_titles,
        bookmark_favicons,
        bookmark_folders,
        site_icon_kind,
        show_home,
        maximized,
        bookmarked,
        loading,
        download_progress,
        hover,
        pressed: None,
    }
}

#[cfg(windows)]
fn native_chrome_repaint(state: &AppState) {
    // Keep the emit-path signature truthful: this repaint shows
    // current state, so a following emit with no visible change
    // can skip.
    let sig = native_paint_signature(state);
    let hwnd_val = {
        let mut inner = state.inner.lock().unwrap();
        inner.native_paint_sig = sig;
        inner.native_hwnd
    };
    if let Some(hwnd) = live_hwnd(hwnd_val) {
        use windows::Win32::Graphics::Gdi::InvalidateRect;
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    } else if hwnd_val != 0 {
        // Strip window is gone but the handle lingered: clear it so
        // native_chrome_active() stops claiming native mode and no
        // later paint/move touches a reused handle value.
        let mut inner = state.inner.lock().unwrap();
        if inner.native_hwnd == hwnd_val {
            inner.native_hwnd = 0;
            startup_log("native strip HWND stale (window gone); cleared");
        }
    }
}
#[cfg(not(windows))]
fn native_chrome_repaint(state: &AppState) {
    let sig = native_paint_signature(state);
    state.inner.lock().unwrap().native_paint_sig = sig;
}

/// Synchronous repaint (Invalidate + UpdateWindow): tab close/switch
/// must not leave a stale strip frame for the compositor to show.
#[cfg(windows)]
fn native_chrome_repaint_sync(state: &AppState) {
    let hwnd_val = state.inner.lock().unwrap().native_hwnd;
    if let Some(hwnd) = live_hwnd(hwnd_val) {
        use windows::Win32::Graphics::Gdi::{InvalidateRect, UpdateWindow};
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
            let _ = UpdateWindow(hwnd);
        }
    }
}
#[cfg(not(windows))]
fn native_chrome_repaint_sync(_state: &AppState) {}

#[cfg(windows)]
fn raise_native(state: &AppState) {
    let hwnd_val = state.inner.lock().unwrap().native_hwnd;
    if let Some(hwnd) = live_hwnd(hwnd_val) {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };
        unsafe {
            let _ = SetWindowPos(
                hwnd,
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
fn raise_native(_state: &AppState) {}

fn focus_content_internal(app: &AppHandle, state: &AppState) {
    if let Some(label) = active_label(state) {
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.set_focus();
        }
    }
}

/// WM_APP message carrying a boxed FnOnce to the strip window:
/// run this on the main thread AFTER the current handler returns.
#[cfg(windows)]
const WM_VAYUNA_DEFER: u32 = 0x8000 + 41; // WM_APP + 41

/// Defer work to the next main-thread message-loop turn.
///
/// Why: shortcut/menu/strip handlers run INSIDE WebView2 COM
/// accelerator callbacks and Win32 wnd-procs on the main thread.
/// Creating/activating a webview synchronously in there
/// (Shift+Esc -> task-manager tab) re-enters WebView2/Tauri
/// creation while the callback is still on the stack; the
/// creation completion is posted to the same thread, which is
/// blocked inside the handler — browser "not responding", then
/// wry/tao print "PostMessage failed; invalid window handle"
/// for posts to windows torn down in the meantime. Posting a
/// private message to the strip window queues the work ordered,
/// after the handler returns and the loop pumps again. Fallback
/// (no live strip): a short-lived thread posts via
/// run_on_main_thread, which likewise lands after the handler.
fn defer_to_main<F>(app: &AppHandle, state: &Arc<AppState>, work: F)
where
    F: FnOnce() + Send + 'static,
{
    #[cfg(windows)]
    {
        let strip = state.inner.lock().unwrap().native_hwnd;
        if let Some(hwnd) = live_hwnd(strip) {
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
            let boxed: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(work));
            let raw = Box::into_raw(boxed);
            let posted = unsafe {
                PostMessageW(Some(hwnd), WM_VAYUNA_DEFER, WPARAM(0), LPARAM(raw as isize))
            };
            if posted.is_ok() {
                return;
            }
            // Post failed (window dying): reclaim and fall through.
            let work = unsafe { *Box::from_raw(raw) };
            startup_log("defer_to_main: PostMessage to strip failed; using thread fallback");
            defer_via_thread(app, work);
            return;
        }
    }
    defer_via_thread(app, work);
}

fn defer_via_thread<F>(app: &AppHandle, work: F)
where
    F: FnOnce() + Send + 'static,
{
    let app = app.clone();
    std::thread::spawn(move || {
        // run_on_main_thread from a non-main thread POSTS to the
        // event loop (from main it would execute inline, defeating
        // the deferral), so the work lands after the originating
        // handler has returned.
        let _ = app.run_on_main_thread(work);
    });
}

/// Open (or focus) an internal/panel route as a tab. Deferred:
/// callers are menu/shortcut/strip handlers on the main thread
/// (see defer_to_main) — never create the tab webview reentrantly
/// inside those callbacks.
fn open_internal_route_tab(app: &AppHandle, state: &Arc<AppState>, route: &str) {
    if route == "taskmanager" {
        startup_log("Shift+Esc / menu: open task manager (deferred to main loop)");
    }
    let app = app.clone();
    let state = state.clone();
    let route = route.to_string();
    defer_to_main(&app.clone(), &state.clone(), move || {
        open_internal_route_tab_now(&app, &state, &route);
    });
}

fn open_internal_route_tab_now(app: &AppHandle, state: &Arc<AppState>, route: &str) {
    // Guarded + logged: downloads/extensions/taskmanager "not
    // opening / crashing" must leave evidence in the startup log
    // instead of taking the browser down from a menu callback.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        new_tab_internal(app, state, Some(format!("vayuna://{route}")), true)
    }));
    match result {
        Ok(Ok(id)) => startup_log(&format!("internal tab opened: vayuna://{route} (tab {id})")),
        Ok(Err(e)) => startup_log(&format!("internal tab FAILED: vayuna://{route}: {e}")),
        Err(_) => startup_log(&format!(
            "PANIC caught opening internal tab vayuna://{route}; browser kept alive"
        )),
    }
    focus_content_internal(app, state);
}

// --- native menu plumbing -------------------------------------------------

use native_chrome::icons;

fn mi(id: &str, label: impl Into<String>, icon: &str, shortcut: &str) -> native_chrome::MenuItemDef {
    let mut item = native_chrome::MenuItemDef::new(id, label);
    item.icon = icon.to_string();
    item.shortcut = shortcut.to_string();
    item
}

fn mi_sub(
    id: &str,
    label: impl Into<String>,
    sub: impl Into<String>,
    icon: &str,
) -> native_chrome::MenuItemDef {
    let mut item = mi(id, label, icon, "");
    item.sub = sub.into();
    item
}

fn mi_disabled(label: impl Into<String>, sub: impl Into<String>) -> native_chrome::MenuItemDef {
    let mut item = mi_sub("", label, sub, "");
    item.enabled = false;
    item
}

fn mi_checked(
    id: &str,
    label: impl Into<String>,
    checked: bool,
) -> native_chrome::MenuItemDef {
    let mut item = mi(id, label, "", "");
    item.checked = checked;
    item
}

/// Current strip layout + DPI scale + strip screen origin, for menu
/// anchors and EDIT placement. None when no main window / strip.
#[cfg(windows)]
fn native_layout_info(
    app: &AppHandle,
    state: &AppState,
) -> Option<(native_chrome::ChromeLayout, f32, (i32, i32))> {
    let window = app.get_window("main")?;
    let size = window.inner_size().ok()?;
    let scale = window.scale_factor().unwrap_or(1.0) as f32;
    let width = size.width as f32 / scale;
    let data = native_paint_data(state, None, false);
    let layout = native_chrome::compute_layout_ex(
        width,
        &data.tabs,
        data.bookmarks_bar_visible,
        data.show_home,
        data.pinned_extensions.len(),
        &data.bookmark_titles,
        &data.bookmark_folders,
    );
    let native_hwnd = state.inner.lock().unwrap().native_hwnd;
    let mut origin = (0i32, 0i32);
    if let Some(strip) = live_hwnd(native_hwnd) {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
        let mut rect = RECT::default();
        unsafe {
            if GetWindowRect(strip, &mut rect).is_ok() {
                origin = (rect.left, rect.top);
            }
        }
    }
    Some((layout, scale, origin))
}

/// Screen anchor under a strip rect: (x, y) in physical px. With
/// align_right, x is the rect's right edge (popup's top-right).
#[cfg(windows)]
fn native_anchor(
    rect: &native_chrome::Rect,
    scale: f32,
    origin: (i32, i32),
    align_right: bool,
) -> (i32, i32) {
    let x = origin.0
        + ((if align_right { rect.right() } else { rect.x }) * scale).round() as i32;
    let y = origin.1 + (rect.bottom() * scale).round() as i32 + 4;
    (x, y)
}

/// Show a native popup menu. Must end up on the UI thread (show_menu
/// requirement); off-thread callers are dispatched. The pick handler
/// runs on the UI thread after the menu window is destroyed, so it
/// may immediately show another menu. Dismissal (None) restores focus
/// to the EDIT control if editing, else the active tab — unless the
/// closer suppressed it (tab close / navigation).
fn show_native_menu<F>(
    app: &AppHandle,
    state: &Arc<AppState>,
    items: Vec<native_chrome::MenuItemDef>,
    anchor: (i32, i32),
    align_right: bool,
    width: f32,
    on_pick: F,
) where
    F: FnOnce(&AppHandle, &Arc<AppState>, Option<String>) + Send + 'static,
{
    show_native_menu_ex(app, state, items, anchor, align_right, width, on_pick, None)
}

/// show_native_menu + stay-open accessory clicks (toggle/pin rows):
/// `on_accessory` fires with the accessory id, menu stays open.
fn show_native_menu_ex<F>(
    app: &AppHandle,
    state: &Arc<AppState>,
    items: Vec<native_chrome::MenuItemDef>,
    anchor: (i32, i32),
    align_right: bool,
    width: f32,
    on_pick: F,
    on_accessory: Option<Box<dyn FnMut(&AppHandle, &Arc<AppState>, String) + Send>>,
) where
    F: FnOnce(&AppHandle, &Arc<AppState>, Option<String>) + Send + 'static,
{
    #[cfg(windows)]
    {
        let on_main = state
            .main_thread
            .lock()
            .unwrap()
            .map(|id| id == std::thread::current().id())
            .unwrap_or(false);
        if !on_main {
            let app2 = app.clone();
            let state2 = state.clone();
            let _ = app.run_on_main_thread(move || {
                show_native_menu_ex(
                    &app2, &state2, items, anchor, align_right, width, on_pick, on_accessory,
                );
            });
            return;
        }
        let (native_hwnd, theme, scale) = {
            let inner = state.inner.lock().unwrap();
            (
                inner.native_hwnd,
                native_theme(&inner.settings),
                native_scale(app),
            )
        };
        if live_hwnd(native_hwnd).is_none() {
            startup_log("native menu: no live strip window; menu dropped");
            return;
        }
        use windows::Win32::Foundation::{HINSTANCE, HWND};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        let instance = match unsafe { GetModuleHandleW(None) } {
            Ok(h) => HINSTANCE(h.0),
            Err(e) => {
                startup_log(&format!("native menu: GetModuleHandle failed {e:?}"));
                return;
            }
        };
        let config = native_chrome::MenuConfig {
            items,
            width,
            theme,
            scale,
            anchor_x: anchor.0,
            anchor_y: anchor.1,
            align_right,
            max_height: 0.0,
        };
        let app_cb = app.clone();
        let state_cb = state.clone();
        let callback: Box<dyn FnOnce(Option<String>) + Send> = Box::new(move |pick| {
            let suppress = {
                let mut inner = state_cb.inner.lock().unwrap();
                let suppress = inner.native_menu_suppress_focus;
                inner.native_menu_suppress_focus = false;
                suppress
            };
            let dismissed = pick.is_none();
            on_pick(&app_cb, &state_cb, pick);
            if dismissed && !suppress {
                let editing = state_cb.inner.lock().unwrap().native_edit_mode != 0;
                if editing {
                    native_edit_focus(&state_cb);
                } else {
                    focus_content_internal(&app_cb, &state_cb);
                }
            }
        });
        let accessory_cb: Option<Box<dyn FnMut(String) + Send>> = on_accessory.map(|mut f| {
            let app_a = app.clone();
            let state_a = state.clone();
            Box::new(move |id: String| f(&app_a, &state_a, id))
                as Box<dyn FnMut(String) + Send>
        });
        unsafe {
            native_chrome::win::show_menu(
                HWND(native_hwnd as *mut _),
                instance,
                config,
                callback,
                accessory_cb,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (app, state, items, anchor, align_right, width, on_pick, on_accessory);
        startup_log("native menu: Windows only; menu dropped");
    }
}

/// Close the open native menu synchronously (callback gets None and
/// must not steal focus back).
#[cfg(windows)]
fn native_close_menu(state: &AppState) {
    if native_chrome::win::menu_open() {
        state.inner.lock().unwrap().native_menu_suppress_focus = true;
        unsafe {
            native_chrome::win::close_menu();
        }
    }
}
#[cfg(not(windows))]
fn native_close_menu(_state: &AppState) {}

/// User-visible notice in native mode (beta: silent failures are
/// the worst bug reports). One disabled row + Dismiss, anchored
/// under the hamburger button like the consent prompt. Fallback
/// web chrome keeps its own notice surface via emit.
fn show_notice(app: &AppHandle, state: &Arc<AppState>, title: &str, body: &str) {
    startup_log(&format!("notice: {title} — {body}"));
    let native = {
        let inner = state.inner.lock().unwrap();
        native_chrome_active(state, &inner)
    };
    if !native {
        emit_to_ui(
            app,
            state,
            "vayuna://notice",
            format!("{title}: {body}"),
        );
        return;
    }
    // Never stack over fullscreen video.
    {
        let inner = state.inner.lock().unwrap();
        if inner.browser_fullscreen || inner.html_fullscreen_tab.is_some() {
            return;
        }
    }
    let items = vec![
        mi_disabled(title.to_string(), body.to_string()),
        mi("dismiss", "Dismiss", icons::CHECK, ""),
    ];
    #[cfg(windows)]
    let anchor = native_layout_info(app, state)
        .map(|(layout, scale, origin)| native_anchor(&layout.menu_btn, scale, origin, true))
        .unwrap_or((600, 90));
    #[cfg(not(windows))]
    let anchor = (600, 90);
    show_native_menu(app, state, items, anchor, true, 380.0, |app, state, _pick| {
        focus_content_internal(app, state);
    });
}

// --- native menus: builders ----------------------------------------------
// Item ids are dispatched by native_menu_action. Icons are Segoe
// Fluent/MDL2 glyphs (native_chrome::icons) in the menu's icon
// column (36px rows, 14px labels).

fn native_hamburger_items(state: &AppState) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let zoom_pct = {
        let inner = state.inner.lock().unwrap();
        let active = inner.tabs.iter().find(|t| t.id == inner.active_id);
        let factor = active
            .and_then(|t| host_of(&t.url))
            .and_then(|host| inner.zoom_cache.get(&host).copied())
            .unwrap_or_else(|| default_zoom_factor(&inner.settings));
        (factor * 100.0).round() as i64
    };
    vec![
        mi("new-tab", "New tab", icons::ADD, "Ctrl+T"),
        mi("new-window", "New window", icons::NEW_WINDOW, "Ctrl+N"),
        mi("incognito", "New incognito window", icons::INPRIVATE, "Ctrl+Shift+N"),
        M::separator(),
        mi("history", "History", icons::HISTORY, "Ctrl+H"),
        mi("downloads", "Downloads", icons::DOWNLOAD, "Ctrl+J"),
        mi("bookmarks", "Bookmarks", icons::BOOKMARKS, "Ctrl+Shift+O"),
        mi("reading", "Reading list", icons::READING_LIST, ""),
        mi("reading-add", "Add to reading list", icons::ADD, ""),
        mi("extensions", "Extensions", icons::PUZZLE, ""),
        mi("sitesettings", "Site settings", icons::SETTINGS, ""),
        mi("taskmanager", "Task manager", icons::TASK_MANAGER, "Shift+Esc"),
        M::separator(),
        mi("reader", "Reader mode", icons::READING_MODE, "Ctrl+Shift+R"),
        mi("translate", "Translate page", icons::LANGUAGE, ""),
        mi("vault", "Password vault", icons::LOCK, ""),
        mi("addresses", "Fill address", icons::CONTACT, ""),
        mi("shortcut", "Create desktop shortcut", icons::LINK, ""),
        mi("install-app", "Install as app (desktop shortcut)", icons::OPEN_NEW_WINDOW, ""),
        mi("split", "Split view", icons::SPLIT, ""),
        mi("sidepanel", "Side panel", icons::SIDE_PANEL, "Ctrl+Shift+S"),
        mi("workspaces", "Workspaces", icons::GROUP, ""),
        mi("tabsearch", "Search tabs", icons::SEARCH, "Ctrl+Shift+A"),
        M::separator(),
        // Zoom row as items (native menus have no embedded controls).
        mi("zoom-in", format!("Zoom in ({zoom_pct}%)"), icons::ZOOM_IN, "Ctrl +"),
        mi("zoom-out", "Zoom out", icons::ZOOM_OUT, "Ctrl −"),
        mi("zoom-reset", "Reset zoom", icons::ZOOM, "Ctrl+0"),
        mi("find", "Find in page", icons::SEARCH, "Ctrl+F"),
        mi("print", "Print", icons::PRINT, "Ctrl+P"),
        mi("save", "Save page", icons::SAVE, "Ctrl+S"),
        mi("screenshot", "Screenshot page", icons::CAMERA, ""),
        mi("pip", "Picture in picture", icons::VIDEO, ""),
        mi("view-source", "View source", icons::CODE, ""),
        mi("devtools", "Developer tools", icons::CODE, "F12"),
        mi("fullscreen", "Fullscreen", icons::FULLSCREEN, "F11"),
        M::separator(),
        mi("clear-data", "Clear browsing data", icons::DELETE, "Ctrl+Shift+Del"),
        mi("settings", "Settings", icons::SETTINGS, ""),
    ]
}

fn native_tab_menu_items(state: &AppState, tab_id: u64) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let inner = state.inner.lock().unwrap();
    let Some(tab) = inner.tabs.iter().find(|t| t.id == tab_id) else {
        return Vec::new();
    };
    let host = host_of(&tab.url);
    let never = host
        .as_ref()
        .map(|h| inner.never_sleep.contains(h))
        .unwrap_or(false);
    let cold = tab.label.is_none();
    let mut items = vec![
        mi(&format!("tab:{tab_id}:activate"), "Activate tab", icons::SWITCH_APPS, ""),
        mi(&format!("tab:{tab_id}:duplicate"), "Duplicate tab", icons::COPY, ""),
        {
            let mut item = mi(
                &format!("tab:{tab_id}:move-window"),
                "Move tab to new window",
                icons::OPEN_NEW_WINDOW,
                "",
            );
            item.enabled = !is_local_tab_url(&tab.url);
            item
        },
        mi(
            &format!("tab:{tab_id}:mute"),
            if tab.muted { "Unmute tab" } else { "Mute tab" },
            if tab.muted { icons::VOLUME } else { icons::MUTE },
            "",
        ),
        mi(
            &format!("tab:{tab_id}:pin"),
            if tab.pinned { "Unpin tab" } else { "Pin tab" },
            if tab.pinned { icons::UNPIN } else { icons::PIN },
            "",
        ),
        {
            let mut item = mi(
                &format!("tab:{tab_id}:hibernate"),
                if cold {
                    "Tab is hibernated (discarded)"
                } else {
                    "Hibernate tab now"
                },
                icons::HIBERNATE,
                "",
            );
            item.enabled = !cold;
            item
        },
        {
            let mut item = mi(
                &format!("tab:{tab_id}:never-sleep"),
                match &host {
                    Some(h) if never => format!("Allow {h} to sleep"),
                    Some(h) => format!("Never sleep {h}"),
                    None => "Never sleep this site".to_string(),
                },
                icons::NEVER_SLEEP,
                "",
            );
            item.enabled = host.is_some();
            item
        },
        M::separator(),
        mi(&format!("tab:{tab_id}:group-new"), "New group with this tab", icons::GROUP, ""),
    ];
    for group in &inner.groups {
        if tab.group_id != Some(group.id) {
            items.push(mi_checked(
                &format!("tab:{tab_id}:group:{}", group.id),
                format!("Add to group “{}”", group.name),
                false,
            ));
        }
    }
    if let Some(gid) = tab.group_id {
        if let Some(group) = inner.groups.iter().find(|g| g.id == gid) {
            items.push(mi(
                &format!("tab:{tab_id}:group-collapse"),
                if group.collapsed {
                    "Expand group"
                } else {
                    "Collapse group"
                },
                icons::GROUP,
                "",
            ));
            items.push(mi(
                &format!("tab:{tab_id}:group-rename"),
                format!("Rename group \u{201c}{}\u{201d}…", group.name),
                icons::EDIT,
                "",
            ));
            const NAMES: [&str; 8] = [
                "Cyan", "Green", "Yellow", "Orange", "Pink", "Purple", "Blue", "Grey",
            ];
            for (i, color) in GROUP_COLORS.iter().enumerate() {
                items.push(mi_checked(
                    &format!("tab:{tab_id}:group-color:{color}"),
                    format!("Group colour: {}", NAMES[i]),
                    group.color == *color,
                ));
            }
        }
        items.push(mi(
            &format!("tab:{tab_id}:group-none"),
            "Remove from group",
            icons::GROUP,
            "",
        ));
    }
    items.push(mi(
        &format!("tab:{tab_id}:split"),
        if inner.split.is_some() {
            "Exit split view"
        } else {
            "Open in split view"
        },
        icons::SPLIT,
        "",
    ));
    items.push(M::separator());
    items.push(mi(&format!("tab:{tab_id}:close-others"), "Close other tabs", icons::CANCEL, ""));
    items.push(mi(
        &format!("tab:{tab_id}:close-right"),
        "Close tabs to the right",
        icons::CANCEL,
        "",
    ));
    items.push(mi(&format!("tab:{tab_id}:close"), "Close tab", icons::CANCEL, "Ctrl+W"));
    items
}

fn native_bookmarks_items(state: &AppState) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    // All bookmarks, scrollable: this is also the overflow/folder
    // surface in native mode (the strip layout exposes no overflow
    // button rect; folder is shown in each row's sub line).
    let inner = state.inner.lock().unwrap();
    let mut items = vec![mi_disabled("Bookmarks", "Open bookmarks page from the last row")];
    if inner.bookmarks.is_empty() {
        items.push(mi_disabled(
            "No bookmarks yet",
            "Ctrl+D bookmarks this page",
        ));
    }
    for bm in &inner.bookmarks {
        let sub = if bm.folder.is_empty() {
            bm.url.clone()
        } else {
            format!("{} · {}", bm.folder, bm.url)
        };
        let mut item = mi_sub(
            &format!("bookmark:{}:open", bm.id),
            if bm.title.is_empty() { bm.url.clone() } else { bm.title.clone() },
            sub,
            icons::STAR_FILL,
        );
        item.favicon = favicon_for_url(state, &bm.url);
        item.context_id = format!("bookmark:{}:context", bm.id);
        items.push(item);
    }
    items.push(M::separator());
    items.push(mi("bookmarks", "Open bookmarks page", icons::BOOKMARKS, "Ctrl+Shift+O"));
    items
}

fn native_extensions_items(state: &AppState) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let extensions = {
        let conn = state.db.lock().unwrap();
        load_extensions(&conn)
    };
    let mut items = vec![mi_disabled(
        "Extensions",
        "Click: popup · switch: on/off · pin: toolbar · right-click: more",
    )];
    if extensions.is_empty() {
        items.push(mi_disabled(
            "No extensions installed",
            "Install from Manage extensions",
        ));
    }
    for ext in &extensions {
        let sub = format!(
            "{} · MV{}{}{}",
            ext.version,
            ext.manifest_version,
            if ext.has_popup {
                " · popup"
            } else if ext.has_options {
                " · options"
            } else {
                ""
            },
            if ext.enabled { "" } else { " · disabled" }
        );
        let mut item = mi_sub(
            &format!("ext:{}:open", ext.id),
            ext.name.clone(),
            sub,
            icons::PUZZLE,
        );
        item.favicon = extension_icon_pixels(state, ext);
        item.dimmed = !ext.enabled;
        item.toggle = Some(ext.enabled);
        item.toggle_id = format!("ext:{}:toggle", ext.id);
        item.pin = Some(ext.pinned);
        item.pin_id = format!("ext:{}:pin", ext.id);
        item.context_id = format!("ext:{}:menu", ext.id);
        items.push(item);
    }
    items.push(M::separator());
    items.push(mi("extensions", "Manage extensions", icons::SETTINGS, ""));
    items
}

fn native_extension_submenu_items(
    state: &AppState,
    ext_id: &str,
) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let Ok(ext) = find_extension(state, ext_id) else {
        return vec![mi_disabled("Extension not found", "")];
    };
    let mut header = mi_disabled(
        ext.name.clone(),
        format!(
            "{} · MV{}{}",
            ext.version,
            ext.manifest_version,
            if ext.enabled { "" } else { " · disabled" }
        ),
    );
    header.favicon = extension_icon_pixels(state, &ext);
    header.dimmed = !ext.enabled;
    let mut items = vec![header];
    if ext.has_popup {
        let mut item = mi(&format!("ext:{ext_id}:popup"), "Open popup", icons::PUZZLE, "");
        item.enabled = ext.enabled;
        items.push(item);
    }
    if ext.has_options {
        items.push(mi(&format!("ext:{ext_id}:options"), "Open options", icons::SETTINGS, ""));
    }
    items.push(M::separator());
    items.push(mi_checked(
        &format!("ext:{ext_id}:toggle"),
        "Enabled",
        ext.enabled,
    ));
    items.push(mi_checked(
        &format!("ext:{ext_id}:pin"),
        "Pinned to toolbar",
        ext.pinned,
    ));
    items.push(M::separator());
    items.push(mi(
        &format!("ext:{ext_id}:copy-id"),
        "Copy extension ID",
        icons::COPY,
        "",
    ));
    items.push(mi(
        &format!("ext:{ext_id}:remove"),
        "Remove from Vayuna…",
        icons::DELETE,
        "",
    ));
    items.push(mi("extensions", "Manage extensions", icons::SETTINGS, ""));
    items
}

fn native_downloads_items(state: &AppState) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let inner = state.inner.lock().unwrap();
    let mut items = vec![mi_disabled("Downloads", "")];
    if inner.downloads.is_empty() {
        items.push(mi_disabled("No downloads yet", ""));
    }
    for dl in inner.downloads.iter().take(50) {
        let pct = if dl.total_bytes > 0 {
            format!(" · {}%", (dl.received_bytes * 100 / dl.total_bytes).clamp(0, 100))
        } else {
            String::new()
        };
        if dl.state == "complete" {
            let mut item = mi_sub(
                &format!("download:{}:open", dl.id),
                dl.filename.clone(),
                format!("complete{pct} · click to open"),
                icons::DOWNLOAD,
            );
            item.context_id = format!("download:{}:context", dl.id);
            items.push(item);
        } else {
            let mut item = mi_sub(
                &format!("download:{}:noop", dl.id),
                dl.filename.clone(),
                format!("{}{pct}", dl.state),
                icons::DOWNLOAD,
            );
            item.context_id = format!("download:{}:context", dl.id);
            items.push(item);
            if dl.state == "downloading" {
                items.push(mi(&format!("download:{}:pause", dl.id), "Pause", icons::PAUSE, ""));
            }
            if dl.state == "paused" {
                items.push(mi(&format!("download:{}:resume", dl.id), "Resume", icons::PLAY, ""));
            }
            if dl.state == "downloading" || dl.state == "paused" {
                items.push(mi(&format!("download:{}:cancel", dl.id), "Cancel", icons::CANCEL, ""));
            }
        }
    }
    items.push(M::separator());
    items.push(mi("downloads-folder", "Open downloads folder", icons::FOLDER, ""));
    items.push(mi("downloads", "View all downloads", icons::DOWNLOAD, "Ctrl+J"));
    items
}

fn native_download_submenu_items(
    state: &AppState,
    dl_id: i64,
) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let inner = state.inner.lock().unwrap();
    let Some(dl) = inner.downloads.iter().find(|d| d.id == dl_id) else {
        return vec![mi_disabled("Download not found", "")];
    };
    let mut items = vec![mi_disabled(dl.filename.clone(), dl.state.clone())];
    if dl.state == "complete" {
        items.push(mi(&format!("download:{dl_id}:open"), "Open file", icons::DOWNLOAD, ""));
        items.push(mi(
            &format!("download:{dl_id}:folder"),
            "Show in folder",
            icons::FOLDER,
            "",
        ));
    }
    if dl.state == "downloading" {
        items.push(mi(&format!("download:{dl_id}:pause"), "Pause", icons::PAUSE, ""));
    }
    if dl.state == "paused" {
        items.push(mi(&format!("download:{dl_id}:resume"), "Resume", icons::PLAY, ""));
    }
    if dl.state == "downloading" || dl.state == "paused" {
        items.push(mi(&format!("download:{dl_id}:cancel"), "Cancel", icons::CANCEL, ""));
    }
    items.push(M::separator());
    items.push(mi("downloads-folder", "Open downloads folder", icons::FOLDER, ""));
    items.push(mi("downloads", "View all downloads", icons::DOWNLOAD, "Ctrl+J"));
    items
}

fn native_site_info_items(state: &AppState) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let inner = state.inner.lock().unwrap();
    let active = inner.tabs.iter().find(|t| t.id == inner.active_id);
    let url = active.map(|t| t.url.clone()).unwrap_or_default();
    let host = host_of(&url);
    let connection = if url.starts_with("https://") {
        "Connection is secure"
    } else if url.starts_with("http://") {
        "Connection is not secure"
    } else {
        "Internal page"
    };
    let mut items = vec![
        mi_disabled(host.clone().unwrap_or_else(|| "Site information".into()), url.clone()),
        mi_disabled(connection, ""),
    ];
    if let Some(host) = &host {
        let adblock_off = inner.adblock_disabled_sites.contains(host);
        items.push(mi_checked(
            "site:adblock",
            format!("Ad/tracker blocking on {host}"),
            !adblock_off,
        ));
        items.push(mi_disabled(
            format!("{} blocked this session", state.blocked_count.load(Ordering::Relaxed)),
            "",
        ));
        items.push(mi(
            "site:clear-data",
            format!("Clear cookies & site data for {host}"),
            icons::DELETE,
            "",
        ));
        // Remembered permissions for this host.
        let perms: Vec<PermissionRule> = {
            let conn = state.db.lock().unwrap();
            let mut out = Vec::new();
            if let Ok(mut stmt) = conn.prepare(
                "SELECT host,kind,decision FROM permissions WHERE host=?1 ORDER BY kind",
            ) {
                if let Ok(rows) = stmt.query_map(params![host], |r| {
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
        };
        items.push(M::separator());
        if perms.is_empty() {
            items.push(mi_disabled(
                "No remembered permissions",
                "Unknown requests are denied until you allow them",
            ));
        } else {
            for perm in perms {
                items.push(mi_disabled(
                    format!("{}: {}", perm.kind, perm.decision),
                    "",
                ));
            }
        }
    }
    items.push(M::separator());
    items.push(mi("sitesettings", "Site settings", icons::SETTINGS, ""));
    items
}

fn native_bookmark_item_items(state: &AppState, index: usize) -> Vec<native_chrome::MenuItemDef> {
    let inner = state.inner.lock().unwrap();
    let Some(bm) = inner.bookmarks.get(index) else {
        return Vec::new();
    };
    vec![
        mi_sub(
            &format!("bookmark:{}:open", bm.id),
            if bm.title.is_empty() { bm.url.clone() } else { bm.title.clone() },
            bm.url.clone(),
            icons::STAR_FILL,
        ),
        mi(&format!("bookmark:{}:newtab", bm.id), "Open in new tab", icons::ADD, ""),
        mi(&format!("bookmark:{}:remove", bm.id), "Remove bookmark", icons::DELETE, ""),
    ]
}

/// Folder button menu: the folder's bookmarks (open / right-click
/// context), anchored under the bar item or the >> button.
fn native_bookmark_folder_items(
    state: &AppState,
    folder: &str,
) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let inner = state.inner.lock().unwrap();
    let mut items = vec![mi_disabled(folder.to_string(), "Bookmarks folder")];
    for bm in inner.bookmarks.iter().filter(|b| b.folder == folder) {
        let mut item = mi_sub(
            &format!("bookmark:{}:open", bm.id),
            if bm.title.is_empty() { bm.url.clone() } else { bm.title.clone() },
            bm.url.clone(),
            icons::STAR_FILL,
        );
        item.favicon = favicon_for_url(state, &bm.url);
        item.context_id = format!("bookmark:{}:context", bm.id);
        items.push(item);
    }
    items.push(M::separator());
    items.push(mi("bookmarks", "Open bookmarks page", icons::BOOKMARKS, "Ctrl+Shift+O"));
    items
}

/// >> overflow menu: bar entries that did not fit whole.
fn native_bookmark_overflow_items(
    state: &AppState,
    start: usize,
) -> Vec<native_chrome::MenuItemDef> {
    use native_chrome::MenuItemDef as M;
    let inner = state.inner.lock().unwrap();
    let entries = native_bookmark_bar_entries(&inner);
    let mut items = vec![mi_disabled("More bookmarks", "Did not fit on the bar")];
    for entry in entries.iter().skip(start) {
        if let Some(folder) = &entry.folder {
            items.push(mi(
                &format!("bookmark-folder:{folder}"),
                entry.title.clone(),
                icons::FOLDER,
                "",
            ));
        } else if let Some(idx) = entry.bookmark_index {
            if let Some(bm) = inner.bookmarks.get(idx) {
                let mut item = mi_sub(
                    &format!("bookmark:{}:open", bm.id),
                    entry.title.clone(),
                    bm.url.clone(),
                    icons::STAR_FILL,
                );
                item.favicon = favicon_for_url(state, &bm.url);
                item.context_id = format!("bookmark:{}:context", bm.id);
                items.push(item);
            }
        }
    }
    items.push(M::separator());
    items.push(mi("bookmarks", "Open bookmarks page", icons::BOOKMARKS, "Ctrl+Shift+O"));
    items
}

// --- native menus: dispatch ----------------------------------------------


/// Extension context menu (right-click row / pinned strip icon),
/// anchored at the extensions button.
#[cfg(windows)]
fn native_show_extension_menu(app: &AppHandle, state: &Arc<AppState>, ext_id: &str) {
    if let Some((layout, scale, origin)) = native_layout_info(app, state) {
        let anchor = native_anchor(&layout.extensions_btn, scale, origin, true);
        let items = native_extension_submenu_items(state, ext_id);
        show_native_menu(app, state, items, anchor, true, 340.0, native_menu_pick);
    }
}
#[cfg(not(windows))]
fn native_show_extension_menu(_app: &AppHandle, _state: &Arc<AppState>, _ext_id: &str) {}

/// Stay-open accessory click from the extensions menu (toggle/pin).
/// The menu already flipped its switch painting; persist here and
/// refresh the strip (pinned icons / dimming) behind the menu.
fn native_extension_accessory(app: &AppHandle, state: &Arc<AppState>, id: String) {
    let Some(rest) = id.strip_prefix("ext:") else { return };
    let Some((ext_id, action)) = rest.rsplit_once(':') else { return };
    match action {
        "toggle" => {
            if let Ok(ext) = find_extension(state, ext_id) {
                if let Err(e) = set_extension_enabled_internal(
                    app.clone(),
                    state.clone(),
                    ext_id.to_string(),
                    !ext.enabled,
                ) {
                    startup_log(&format!("extension toggle failed: {e}"));
                }
            }
        }
        "pin" => {
            if let Ok(ext) = find_extension(state, ext_id) {
                if let Err(e) =
                    set_extension_pinned_internal(state, ext_id.to_string(), !ext.pinned)
                {
                    startup_log(&format!("extension pin failed: {e}"));
                }
            }
        }
        _ => return,
    }
    emit_state(app, state);
    layout(app, state);
    native_chrome_repaint(state);
}

/// Copy text to the Windows clipboard (extension ID). CF_UNICODETEXT
/// via GlobalAlloc; ownership passes to the system on success.
#[cfg(windows)]
fn copy_to_clipboard(text: &str) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(None).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let ptr = GlobalLock(hmem) as *mut u16;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                let _ = GlobalUnlock(hmem);
                if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_err() {
                    // System did not take ownership; leak is one small
                    // allocation on an error path (freeing needs
                    // GlobalFree feature; documented, not silent).
                    startup_log("copy extension ID: SetClipboardData failed");
                }
            }
        }
        let _ = CloseClipboard();
    }
}
#[cfg(not(windows))]
fn copy_to_clipboard(_text: &str) {}

/// Execute one native menu pick. Returns true when focus should go
/// back to the active tab afterwards (most actions); omnibox/find/
/// new-tab actions manage focus themselves.
fn native_menu_action(app: &AppHandle, state: &Arc<AppState>, id: &str) -> bool {
    // Tab context menu: tab:{id}:{action}[:{arg}]
    if let Some(rest) = id.strip_prefix("tab:") {
        let mut parts = rest.splitn(3, ':');
        let tab_id: u64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let action = parts.next().unwrap_or("");
        let arg = parts.next().unwrap_or("");
        match action {
            "activate" => {
                let _ = activate_tab_internal(app, state, tab_id);
            }
            "close" => {
                let _ = close_tab_internal(app, state, tab_id);
            }
            "pin" => toggle_pin_internal(app.clone(), state.clone(), tab_id),
            "mute" => {
                toggle_mute_tab_internal(app.clone(), state.clone(), tab_id);
            }
            "duplicate" => {
                let _ = duplicate_tab_internal(app.clone(), state.clone(), tab_id);
            }
            "hibernate" => {
                if let Err(e) = hibernate_tab_internal(app.clone(), state.clone(), tab_id) {
                    startup_log(&format!("native menu hibernate failed: {e}"));
                }
            }
            "never-sleep" => {
                let host = {
                    let inner = state.inner.lock().unwrap();
                    inner
                        .tabs
                        .iter()
                        .find(|t| t.id == tab_id)
                        .and_then(|t| host_of(&t.url))
                };
                if let Some(host) = host {
                    toggle_never_sleep_internal(app.clone(), state.clone(), host);
                }
            }
            "move-window" => {
                if let Err(e) = move_tab_to_new_window_internal(app.clone(), state.clone(), tab_id) {
                    startup_log(&format!("native menu move-to-window failed: {e}"));
                }
            }
            "group-new" => {
                let (name, color) = {
                    let inner = state.inner.lock().unwrap();
                    (
                        format!("Group {}", inner.groups.len() + 1),
                        GROUP_COLORS[inner.groups.len() % GROUP_COLORS.len()].to_string(),
                    )
                };
                create_group_internal(app.clone(), state.clone(), name, color, Some(tab_id));
            }
            "group" => {
                if let Ok(gid) = arg.parse::<u64>() {
                    assign_tab_group_internal(app.clone(), state.clone(), tab_id, Some(gid));
                }
            }
            "group-none" => {
                assign_tab_group_internal(app.clone(), state.clone(), tab_id, None);
            }
            "group-collapse" => {
                let gid = {
                    let inner = state.inner.lock().unwrap();
                    inner.tabs.iter().find(|t| t.id == tab_id).and_then(|t| t.group_id)
                };
                if let Some(gid) = gid {
                    toggle_group_collapsed_internal(app.clone(), state.clone(), gid);
                }
            }
            "group-color" => {
                let gid = {
                    let inner = state.inner.lock().unwrap();
                    inner.tabs.iter().find(|t| t.id == tab_id).and_then(|t| t.group_id)
                };
                if let Some(gid) = gid {
                    set_group_color_internal(
                        app.clone(),
                        state.clone(),
                        gid,
                        arg.to_string(),
                    );
                }
            }
            "group-rename" => {
                let group = {
                    let inner = state.inner.lock().unwrap();
                    inner
                        .tabs
                        .iter()
                        .find(|t| t.id == tab_id)
                        .and_then(|t| t.group_id)
                        .and_then(|gid| {
                            inner
                                .groups
                                .iter()
                                .find(|g| g.id == gid)
                                .map(|g| (g.id, g.name.clone()))
                        })
                };
                if let Some((gid, name)) = group {
                    state.inner.lock().unwrap().native_rename_group = Some(gid);
                    #[cfg(windows)]
                    native_edit_show(app, state, 3, &name, "Group name");
                    return false;
                }
            }
            "split" => {
                let other = {
                    let inner = state.inner.lock().unwrap();
                    if inner.split.is_some() || inner.active_id == tab_id {
                        None
                    } else {
                        Some(tab_id)
                    }
                };
                if let Err(e) = toggle_split_internal(app.clone(), state.clone(), other) {
                    show_notice(app, state, "Split view failed", &e);
                }
            }
            "close-others" | "close-right" => {
                let victims: Vec<u64> = {
                    let inner = state.inner.lock().unwrap();
                    let index = inner.tabs.iter().position(|t| t.id == tab_id);
                    inner
                        .tabs
                        .iter()
                        .enumerate()
                        .filter(|(i, t)| {
                            t.id != tab_id
                                && !t.pinned
                                && (action == "close-others"
                                    || index.map(|idx| *i > idx).unwrap_or(false))
                        })
                        .map(|(_, t)| t.id)
                        .collect()
                };
                for victim in victims {
                    let _ = close_tab_internal(app, state, victim);
                }
                let _ = activate_tab_internal(app, state, tab_id);
            }
            _ => {}
        }
        return true;
    }
    // Folder row (overflow menu): open that folder's menu.
    if let Some(folder) = id.strip_prefix("bookmark-folder:") {
        #[cfg(windows)]
        if let Some((layout, scale, origin)) = native_layout_info(app, state) {
            let rect = layout
                .bookmark_overflow_btn
                .unwrap_or(layout.bookmarks_btn);
            let anchor = native_anchor(&rect, scale, origin, true);
            let items = native_bookmark_folder_items(state, folder);
            show_native_menu(app, state, items, anchor, true, 360.0, native_menu_pick);
        }
        return false;
    }
    // Bookmark rows: bookmark:{db-id}:{open|newtab|remove}
    if let Some(rest) = id.strip_prefix("bookmark:") {
        let mut parts = rest.splitn(2, ':');
        let bm_id: i64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let action = parts.next().unwrap_or("");
        let url = {
            let inner = state.inner.lock().unwrap();
            inner
                .bookmarks
                .iter()
                .find(|b| b.id == bm_id)
                .map(|b| b.url.clone())
        };
        match (action, url) {
            ("open", Some(url)) => {
                let _ = navigate_active_internal(app, state, &url);
            }
            ("newtab", Some(url)) => {
                let _ = new_tab_internal(app, state, Some(url), true);
            }
            ("remove", _) => remove_bookmark_internal(app.clone(), state.clone(), bm_id),
            ("context", _) => {
                // Right-click in bookmarks dropdown: same actions as
                // bookmarks-bar right-click, anchored at the button.
                #[cfg(windows)]
                if let Some((layout, scale, origin)) = native_layout_info(app, state) {
                    let index = {
                        let inner = state.inner.lock().unwrap();
                        inner.bookmarks.iter().position(|b| b.id == bm_id)
                    };
                    if let Some(index) = index {
                        let anchor =
                            native_anchor(&layout.bookmarks_btn, scale, origin, true);
                        let items = native_bookmark_item_items(state, index);
                        show_native_menu(app, state, items, anchor, true, 340.0, native_menu_pick);
                    }
                }
                return false;
            }
            _ => {}
        }
        return true;
    }
    // Extension rows: ext:{id}:{menu|popup|options|toggle|pin}
    if let Some(rest) = id.strip_prefix("ext:") {
        // Extension ids are slug-hash (no ':'), split on last ':'.
        if let Some((ext_id, action)) = rest.rsplit_once(':') {
            match action {
                "menu" => {
                    native_show_extension_menu(app, state, ext_id);
                    return false;
                }
                "open" => {
                    // Row click (Chrome): popup if enabled+popup,
                    // else options, else context menu (disabled
                    // extensions land here so toggle is reachable).
                    let Ok(ext) = find_extension(state, ext_id) else {
                        return true;
                    };
                    if ext.enabled && ext.has_popup {
                        return native_menu_action(app, state, &format!("ext:{ext_id}:popup"));
                    }
                    if ext.has_options {
                        return native_menu_action(app, state, &format!("ext:{ext_id}:options"));
                    }
                    native_show_extension_menu(app, state, ext_id);
                    return false;
                }
                "copy-id" => {
                    let runtime_id = find_extension(state, ext_id)
                        .map(|e| chromium_extension_id(std::path::Path::new(&e.path)))
                        .unwrap_or_else(|_| ext_id.to_string());
                    copy_to_clipboard(&runtime_id);
                }
                "remove" => {
                    // Confirm first (tombstone removal is sticky).
                    let name = find_extension(state, ext_id)
                        .map(|e| e.name)
                        .unwrap_or_else(|_| ext_id.to_string());
                    let items = vec![
                        mi_disabled(
                            format!("Remove {name}?"),
                            "It will be uninstalled and stay removed across restarts.",
                        ),
                        mi(
                            &format!("ext:{ext_id}:remove-confirm"),
                            "Remove extension",
                            icons::DELETE,
                            "",
                        ),
                        mi("dismiss", "Cancel", "", ""),
                    ];
                    #[cfg(windows)]
                    if let Some((layout, scale, origin)) = native_layout_info(app, state) {
                        let anchor =
                            native_anchor(&layout.extensions_btn, scale, origin, true);
                        show_native_menu(app, state, items, anchor, true, 360.0, native_menu_pick);
                    }
                    return false;
                }
                "remove-confirm" => {
                    if let Err(e) =
                        remove_extension_internal(app.clone(), state.clone(), ext_id.to_string())
                    {
                        startup_log(&format!("extension remove failed: {e}"));
                    }
                    emit_state(app, state);
                    layout(app, state);
                    native_chrome_repaint(state);
                }
                "popup" => {
                    let x = {
                        #[cfg(windows)]
                        {
                            native_layout_info(app, state)
                                .map(|(layout, _, _)| layout.extensions_btn.x as f64)
                                .unwrap_or(600.0)
                        }
                        #[cfg(not(windows))]
                        {
                            600.0
                        }
                    };
                    if let Err(e) =
                        open_extension_popup_internal(app.clone(), state.clone(), ext_id.to_string(), x)
                    {
                        startup_log(&format!("native menu extension popup failed: {e}"));
                    }
                    return false; // popup takes focus
                }
                "options" => {
                    if let Err(e) = open_extension_page_internal(
                        app.clone(),
                        state.clone(),
                        ext_id.to_string(),
                        "options".to_string(),
                    ) {
                        startup_log(&format!("native menu extension options failed: {e}"));
                    }
                }
                "toggle" => {
                    if let Ok(ext) = find_extension(state, ext_id) {
                        let _ = set_extension_enabled_internal(
                            app.clone(),
                            state.clone(),
                            ext_id.to_string(),
                            !ext.enabled,
                        );
                    }
                }
                "pin" => {
                    if let Ok(ext) = find_extension(state, ext_id) {
                        let _ = set_extension_pinned_internal(
                            state,
                            ext_id.to_string(),
                            !ext.pinned,
                        );
                        emit_state(app, state);
                        layout(app, state);
                        native_chrome_repaint(state);
                    }
                }
                _ => {}
            }
        }
        return true;
    }
    // Download rows: download:{db-id}:{open|pause|resume|cancel|noop}
    if let Some(rest) = id.strip_prefix("download:") {
        let mut parts = rest.splitn(2, ':');
        let dl_id: i64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let action = parts.next().unwrap_or("");
        let found = {
            let inner = state.inner.lock().unwrap();
            inner
                .downloads
                .iter()
                .find(|d| d.id == dl_id)
                .map(|d| (d.path.clone(), d.url.clone()))
        };
        if let Some((path, url)) = found {
            match action {
                "context" => {
                    #[cfg(windows)]
                    if let Some((layout, scale, origin)) = native_layout_info(app, state) {
                        let anchor =
                            native_anchor(&layout.downloads_btn, scale, origin, true);
                        let items = native_download_submenu_items(state, dl_id);
                        show_native_menu(app, state, items, anchor, true, 340.0, native_menu_pick);
                    }
                    return false;
                }
                "open" => {
                    let _ = open_path(&path);
                }
                "folder" => {
                    #[cfg(windows)]
                    {
                        let _ = std::process::Command::new("explorer")
                            .arg(format!("/select,{path}"))
                            .spawn();
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = open_path(&path);
                    }
                }
                "pause" | "resume" | "cancel" => {
                    let _ = download_action_internal(
                        app.clone(),
                        state.clone(),
                        url,
                        action.to_string(),
                    );
                }
                _ => {}
            }
        }
        return true;
    }
    match id {
        "new-tab" => {
            if new_tab_internal(app, state, None, true).is_ok() {
                native_omnibox_focus(app, state);
            }
            false
        }
        "new-window" => {
            let _ = spawn_vayuna_window(state, &["--url=about:blank".to_string()]);
            true
        }
        "incognito" => {
            let _ = open_incognito_window_internal(app.clone(), state.clone(), None);
            true
        }
        "history" | "downloads" | "bookmarks" | "reading" | "extensions" | "sitesettings"
        | "taskmanager" | "reader" | "vault" | "workspaces" | "tabsearch" | "addresses"
        | "settings" => {
            open_internal_route_tab(app, state, id);
            true
        }
        "reading-add" => {
            reading_add_current_internal(state);
            true
        }
        "translate" => {
            if let Err(e) = translate_active_internal(app.clone(), state.clone()) {
                show_notice(app, state, "Translate failed", &e);
            }
            true
        }
        "shortcut" => {
            if let Err(e) = create_shortcut_internal(state, false) {
                show_notice(app, state, "Create shortcut failed", &e);
            }
            true
        }
        "install-app" => {
            if let Err(e) = create_shortcut_internal(state, true) {
                show_notice(app, state, "Install as app failed", &e);
            }
            true
        }
        "split" => {
            if let Err(e) = toggle_split_internal(app.clone(), state.clone(), None) {
                show_notice(app, state, "Split view failed", &e);
            }
            true
        }
        "sidepanel" => {
            if let Err(e) = toggle_side_panel_internal(app.clone(), state.clone()) {
                show_notice(app, state, "Side panel failed", &e);
            }
            true
        }
        "zoom-in" => {
            zoom_internal(app.clone(), state.clone(), 1);
            true
        }
        "zoom-out" => {
            zoom_internal(app.clone(), state.clone(), -1);
            true
        }
        "zoom-reset" => {
            zoom_internal(app.clone(), state.clone(), 0);
            true
        }
        "find" => {
            native_find_focus(app, state);
            false
        }
        "print" => {
            let _ = print_page_internal(app.clone(), state.clone());
            true
        }
        "save" => {
            let _ = save_page_internal(app.clone(), state.clone());
            true
        }
        "screenshot" => {
            if let Err(e) = screenshot_page_internal(app.clone(), state.clone()) {
                startup_log(&format!("native menu screenshot failed: {e}"));
            }
            true
        }
        "pip" => {
            let _ = picture_in_picture_internal(app.clone(), state.clone());
            true
        }
        "view-source" => {
            let url = {
                let inner = state.inner.lock().unwrap();
                inner
                    .tabs
                    .iter()
                    .find(|t| t.id == inner.active_id)
                    .map(|t| t.url.clone())
            };
            if let Some(url) = url {
                if !is_local_tab_url(&url) {
                    let _ = navigate_active_internal(app, state, &format!("view-source:{url}"));
                }
            }
            true
        }
        "devtools" => {
            let _ = open_devtools_internal(app.clone(), state.clone());
            true
        }
        "fullscreen" => {
            let _ = toggle_fullscreen_internal(app.clone());
            layout(app, state);
            true
        }
        "clear-data" => {
            // Settings tab carries the clear-data controls (same
            // destination as the web menu's openClearData).
            open_internal_route_tab(app, state, "settings");
            true
        }
        "downloads-folder" => {
            let dir = resolved_downloads_dir(state);
            let _ = std::fs::create_dir_all(&dir);
            let _ = open_path(&dir.to_string_lossy());
            true
        }
        "site:adblock" => {
            let host = {
                let inner = state.inner.lock().unwrap();
                inner
                    .tabs
                    .iter()
                    .find(|t| t.id == inner.active_id)
                    .and_then(|t| host_of(&t.url))
            };
            if let Some(host) = host {
                toggle_adblock_site_internal(app.clone(), state.clone(), host);
            }
            true
        }
        "site:clear-data" => {
            let host = {
                let inner = state.inner.lock().unwrap();
                inner
                    .tabs
                    .iter()
                    .find(|t| t.id == inner.active_id)
                    .and_then(|t| host_of(&t.url))
            };
            if let Some(host) = host {
                let _ = clear_site_data_internal(app.clone(), state.clone(), host);
            }
            true
        }
        _ => true,
    }
}

fn native_menu_pick(app: &AppHandle, state: &Arc<AppState>, pick: Option<String>) {
    if let Some(id) = pick {
        if native_menu_action(app, state, &id) {
            focus_content_internal(app, state);
        }
    }
}

/// Show one of the toolbar dropdowns / hamburger, anchored under its
/// button (right-aligned for right-side buttons, like Chrome).
#[cfg(windows)]
fn native_show_toolbar_menu(app: &AppHandle, state: &Arc<AppState>, kind: &str) {
    let Some((layout, scale, origin)) = native_layout_info(app, state) else {
        return;
    };
    let (items, rect, align_right, width) = match kind {
        "main" => (
            native_hamburger_items(state),
            layout.menu_btn,
            true,
            320.0,
        ),
        "bookmarks" => (
            native_bookmarks_items(state),
            layout.bookmarks_btn,
            true,
            360.0,
        ),
        "extensions" => (
            native_extensions_items(state),
            layout.extensions_btn,
            true,
            400.0,
        ),
        "downloads" => (
            native_downloads_items(state),
            layout.downloads_btn,
            true,
            360.0,
        ),
        "siteinfo" => (
            native_site_info_items(state),
            layout.site_info,
            false,
            360.0,
        ),
        _ => return,
    };
    let anchor = native_anchor(&rect, scale, origin, align_right);
    if kind == "extensions" {
        show_native_menu_ex(
            app,
            state,
            items,
            anchor,
            align_right,
            width,
            native_menu_pick,
            Some(Box::new(|app, state, id| {
                native_extension_accessory(app, state, id)
            })),
        );
    } else {
        show_native_menu(app, state, items, anchor, align_right, width, native_menu_pick);
    }
}
#[cfg(not(windows))]
fn native_show_toolbar_menu(_app: &AppHandle, _state: &Arc<AppState>, _kind: &str) {}

/// Tab context menu at the click point (logical strip coords).
#[cfg(windows)]
fn native_show_tab_menu(app: &AppHandle, state: &Arc<AppState>, tab_id: u64, x: f32, y: f32) {
    let Some((_, scale, origin)) = native_layout_info(app, state) else {
        return;
    };
    let anchor = (
        origin.0 + (x * scale).round() as i32,
        origin.1 + (y.max(36.0) * scale).round() as i32 + 4,
    );
    let items = native_tab_menu_items(state, tab_id);
    if items.is_empty() {
        return;
    }
    show_native_menu(app, state, items, anchor, false, 300.0, native_menu_pick);
}
#[cfg(not(windows))]
fn native_show_tab_menu(_app: &AppHandle, _state: &Arc<AppState>, _tab_id: u64, _x: f32, _y: f32) {}

/// Bookmarks-bar entry menu (folder click / right-click), anchored
/// under the item. `index` is the bar-entry index.
#[cfg(windows)]
fn native_show_bookmark_menu(app: &AppHandle, state: &Arc<AppState>, index: usize) {
    let Some((layout, scale, origin)) = native_layout_info(app, state) else {
        return;
    };
    let Some((_, rect)) = layout.bookmark_rects.iter().find(|(i, _)| *i == index) else {
        return;
    };
    let anchor = native_anchor(rect, scale, origin, false);
    let entry = {
        let inner = state.inner.lock().unwrap();
        native_bookmark_bar_entries(&inner).into_iter().nth(index)
    };
    let Some(entry) = entry else { return };
    let items = if let Some(folder) = &entry.folder {
        native_bookmark_folder_items(state, folder)
    } else if let Some(bm_index) = entry.bookmark_index {
        native_bookmark_item_items(state, bm_index)
    } else {
        Vec::new()
    };
    if items.is_empty() {
        return;
    }
    show_native_menu(app, state, items, anchor, false, 360.0, native_menu_pick);
}
#[cfg(not(windows))]
fn native_show_bookmark_menu(_app: &AppHandle, _state: &Arc<AppState>, _index: usize) {}

/// >> overflow menu, anchored under the overflow button.
#[cfg(windows)]
fn native_show_bookmark_overflow_menu(app: &AppHandle, state: &Arc<AppState>) {
    let Some((layout, scale, origin)) = native_layout_info(app, state) else {
        return;
    };
    let (Some(rect), Some(start)) = (layout.bookmark_overflow_btn, layout.bookmark_overflow_start)
    else {
        return;
    };
    let anchor = native_anchor(&rect, scale, origin, true);
    let items = native_bookmark_overflow_items(state, start);
    show_native_menu(app, state, items, anchor, true, 360.0, native_menu_pick);
}
#[cfg(not(windows))]
fn native_show_bookmark_overflow_menu(_app: &AppHandle, _state: &Arc<AppState>) {}

/// Permission prompt as a native menu (Allow once / Allow always /
/// Block). The request was already denied synchronously; Allow
/// reloads so the site re-asks and gets the grant (once-grant is
/// consumed by that re-ask).
fn native_permission_prompt(
    app: &AppHandle,
    state: &Arc<AppState>,
    host: String,
    kind: String,
    tab_id: u64,
) {
    let label = match kind.as_str() {
        "microphone" => "use your microphone",
        "camera" => "use your camera",
        "geolocation" => "know your location",
        "notifications" => "send notifications",
        "clipboard-read" => "read your clipboard",
        "display-capture" => "capture your screen",
        "midi" => "access MIDI devices",
        "sensors" => "access motion sensors",
        "media-key-system" => "access DRM media keys",
        "local-fonts" => "access local fonts",
        "window-management" => "manage windows",
        "pointer-lock" => "lock your pointer",
        "automatic-downloads" => "download multiple files",
        "file-system-access" => "access files",
        "autoplay" => "autoplay media",
        _ => "use a device capability",
    };
    let items = vec![
        mi_disabled(
            format!("{host} wants to {label}"),
            "Denied for now — choose:",
        ),
        mi("allow-once", "Allow once", icons::CHECK, ""),
        mi("allow-always", "Allow always", icons::CHECK, ""),
        mi("block", "Block", icons::CANCEL, ""),
        mi("dismiss", "Dismiss", "", ""),
    ];
    #[cfg(windows)]
    let anchor = native_layout_info(app, state)
        .map(|(layout, scale, origin)| native_anchor(&layout.site_info, scale, origin, false))
        .unwrap_or((80, 90));
    #[cfg(not(windows))]
    let anchor = (80, 90);
    show_native_menu(app, state, items, anchor, false, 360.0, move |app, state, pick| {
        match pick.as_deref() {
            Some("allow-once") => {
                state
                    .inner
                    .lock()
                    .unwrap()
                    .native_permission_once
                    .insert((host.clone(), kind.clone()));
                reload_tab_by_id(app, state, tab_id);
            }
            Some("allow-always") => {
                let _ = set_permission_internal(
                    app.clone(),
                    state.clone(),
                    host.clone(),
                    kind.clone(),
                    "allow".to_string(),
                    Some(tab_id),
                    true,
                );
            }
            Some("block") => {
                let _ = set_permission_internal(
                    app.clone(),
                    state.clone(),
                    host.clone(),
                    kind.clone(),
                    "block".to_string(),
                    Some(tab_id),
                    false,
                );
            }
            _ => {}
        }
        focus_content_internal(app, state);
    });
}

fn reload_tab_by_id(app: &AppHandle, state: &AppState, tab_id: u64) {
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

/// First-launch consent as a native menu (no chrome banner exists in
/// native mode). Accept = consent recorded with optional services
/// OFF (same as the banner's Start browsing); Restore opens Settings
/// (sync restore lives there); Later/dismiss asks again next launch.
/// The NTP internal page also shows the web consent banner when it is
/// the active tab; whichever the user answers first wins because
/// both write consent_done.
fn native_consent_prompt(app: &AppHandle, state: &Arc<AppState>) {
    {
        let mut inner = state.inner.lock().unwrap();
        if inner.settings.consent_done
            || inner.native_consent_prompted
            || !native_chrome_active(state, &inner)
        {
            return;
        }
        inner.native_consent_prompted = true;
    }
    let items = vec![
        mi_disabled(
            "Welcome to Vayuna",
            "No analytics, no account. Optional services stay off unless you allow them.",
        ),
        mi("accept", "Start browsing", icons::CHECK, ""),
        mi("restore", "Restore from sync…", icons::SYNC, ""),
        mi("later", "Later", "", ""),
    ];
    #[cfg(windows)]
    let anchor = native_layout_info(app, state)
        .map(|(layout, scale, origin)| native_anchor(&layout.menu_btn, scale, origin, true))
        .unwrap_or((600, 90));
    #[cfg(not(windows))]
    let anchor = (600, 90);
    show_native_menu(app, state, items, anchor, true, 380.0, |app, state, pick| {
        match pick.as_deref() {
            Some("accept") => {
                set_consent_internal(app.clone(), state.clone(), false, false);
                focus_content_internal(app, state);
            }
            Some("restore") => {
                open_internal_route_tab(app, state, "settings");
            }
            _ => focus_content_internal(app, state),
        }
    });
}

// --- native shortcuts (Rust-owned in native mode) -------------------------
// Mirrors the chrome frontend's handleShortcut. Accelerator keys from
// content/internal webviews and keydowns on the strip/EDIT all land
// here, so no shortcut depends on a chrome webview existing.

/// Shortcut entry point from COM accelerator callbacks / strip /
/// EDIT wnd-procs (all main thread, all reentrancy-sensitive):
/// defer the actual work one message-loop turn (see
/// defer_to_main). Ordered by the strip message queue, so rapid
/// Ctrl+Tab presses still land in order.
fn native_shortcut_action(app: &AppHandle, state: &Arc<AppState>, action: &str) {
    if action == "shift+esc" {
        startup_log("shortcut: shift+esc received");
    }
    let app = app.clone();
    let state = state.clone();
    let action = action.to_string();
    defer_to_main(&app.clone(), &state.clone(), move || {
        native_shortcut_action_now(&app, &state, &action);
    });
}

fn native_shortcut_action_now(app: &AppHandle, state: &Arc<AppState>, action: &str) {
    let (active_id, tab_ids, mru, mru_switch, split_open, ext_popup_open, loading) = {
        let inner = state.inner.lock().unwrap();
        (
            inner.active_id,
            inner.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            inner.mru.clone(),
            inner.settings.mru_tab_switch,
            inner.split.is_some(),
            inner.ext_popup.is_some(),
            inner
                .tabs
                .iter()
                .find(|t| t.id == inner.active_id)
                .map(|t| t.loading)
                .unwrap_or(false),
        )
    };
    let index = tab_ids.iter().position(|id| *id == active_id).unwrap_or(0);
    match action {
        "esc" => {
            // Fullscreen first: Esc exits HTML5 element fullscreen,
            // then browser fullscreen (accelerator handling swallows
            // the key, so WebView2 never sees it to do this itself).
            {
                let (html, browser) = {
                    let inner = state.inner.lock().unwrap();
                    (inner.html_fullscreen_tab.is_some(), inner.browser_fullscreen)
                };
                if html {
                    let _ = eval_active(
                        app,
                        state,
                        "document.exitFullscreen&&document.exitFullscreen().catch(()=>{})",
                    );
                    return;
                }
                if browser {
                    let _ = toggle_fullscreen_with_state(app, state);
                    return;
                }
            }
            #[cfg(windows)]
            if native_chrome::win::menu_open() {
                native_close_menu(state);
                focus_content_internal(app, state);
                return;
            }
            if state.inner.lock().unwrap().native_edit_mode != 0 {
                native_close_edit(app, state);
                focus_content_internal(app, state);
            } else if ext_popup_open {
                close_ext_popup(app, state);
                layout(app, state);
                focus_content_internal(app, state);
            } else if loading {
                let _ = eval_active(app, state, "window.stop()");
            }
        }
        "ctrl+t" => {
            if new_tab_internal(app, state, None, true).is_ok() {
                native_omnibox_focus(app, state);
            }
        }
        "ctrl+shift+t" => {
            let _ = reopen_closed_tab_internal(app.clone(), state.clone());
        }
        "ctrl+w" => {
            let _ = close_tab_internal(app, state, active_id);
        }
        "ctrl+tab" => {
            let target = if mru_switch && mru.len() > 1 {
                Some(mru[1])
            } else if !tab_ids.is_empty() {
                Some(tab_ids[(index + 1) % tab_ids.len()])
            } else {
                None
            };
            if let Some(id) = target {
                let _ = activate_tab_internal(app, state, id);
            }
        }
        "ctrl+shift+tab" => {
            let target = if mru_switch && mru.len() > 1 {
                mru.last().copied()
            } else if !tab_ids.is_empty() {
                Some(tab_ids[(index + tab_ids.len() - 1) % tab_ids.len()])
            } else {
                None
            };
            if let Some(id) = target {
                let _ = activate_tab_internal(app, state, id);
            }
        }
        "ctrl+l" => native_omnibox_focus(app, state),
        "ctrl+f" => native_find_focus(app, state),
        "ctrl+d" => {
            toggle_bookmark_internal(app.clone(), state.clone());
        }
        "ctrl+h" => open_internal_route_tab(app, state, "history"),
        "ctrl+j" => open_internal_route_tab(app, state, "downloads"),
        "ctrl+shift+o" => open_internal_route_tab(app, state, "bookmarks"),
        "ctrl+shift+a" => open_internal_route_tab(app, state, "tabsearch"),
        "ctrl+shift+r" => open_internal_route_tab(app, state, "reader"),
        "shift+esc" => open_internal_route_tab(app, state, "taskmanager"),
        "ctrl+r" | "f5" => {
            let _ = eval_active(app, state, "window.location.reload()");
        }
        "ctrl+p" => {
            let _ = print_page_internal(app.clone(), state.clone());
        }
        "ctrl+s" => {
            let _ = save_page_internal(app.clone(), state.clone());
        }
        "ctrl+n" => {
            let _ = spawn_vayuna_window(state, &["--url=about:blank".to_string()]);
        }
        "ctrl+shift+n" => {
            let _ = open_incognito_window_internal(app.clone(), state.clone(), None);
        }
        "f11" => {
            let _ = toggle_fullscreen_internal(app.clone());
            layout(app, state);
        }
        "f12" | "ctrl+shift+i" => {
            let _ = open_devtools_internal(app.clone(), state.clone());
        }
        "ctrl+shift+s" => {
            let _ = toggle_side_panel_internal(app.clone(), state.clone());
        }
        "ctrl+shift+\\" => {
            if split_open {
                let _ = split_focus_other_internal(app.clone(), state.clone());
            }
        }
        "ctrl+shift+m" => {
            toggle_mute_tab_internal(app.clone(), state.clone(), active_id);
        }
        "ctrl+shift+delete" => open_internal_route_tab(app, state, "settings"),
        "ctrl+shift+b" => {
            // Cycle bookmarks-bar mode always -> newtab -> never.
            let mut settings = state.inner.lock().unwrap().settings.clone();
            settings.bookmarks_bar_mode = match settings.bookmarks_bar_mode.as_str() {
                "always" => "newtab".to_string(),
                "newtab" => "never".to_string(),
                _ => "always".to_string(),
            };
            set_settings_internal(app.clone(), state.clone(), settings);
        }
        "ctrl+=" => {
            zoom_internal(app.clone(), state.clone(), 1);
        }
        "ctrl+-" => {
            zoom_internal(app.clone(), state.clone(), -1);
        }
        "ctrl+0" => {
            zoom_internal(app.clone(), state.clone(), 0);
        }
        "alt+left" => {
            let _ = eval_active(app, state, "window.history.back()");
        }
        "alt+right" => {
            let _ = eval_active(app, state, "window.history.forward()");
        }
        other => {
            if let Some(n) = other
                .strip_prefix("ctrl+")
                .and_then(|s| s.parse::<usize>().ok())
            {
                if (1..=9).contains(&n) && !tab_ids.is_empty() {
                    let target = if n == 9 {
                        tab_ids[tab_ids.len() - 1]
                    } else {
                        tab_ids[(n - 1).min(tab_ids.len() - 1)]
                    };
                    let _ = activate_tab_internal(app, state, target);
                }
            }
        }
    }
}

/// Content webview gained focus in native mode: clicking the page
/// dismisses menus/suggestions/EDIT (guarded so our own programmatic
/// focus after opening the omnibox cannot immediately close it) and
/// closes the extension popup, like the web chrome did.
fn native_content_focus(app: &AppHandle, state: &Arc<AppState>) {
    #[cfg(windows)]
    {
        // If the EDIT control currently has keyboard focus, this
        // GotFocus is stale (queued before Ctrl+L): keep editing.
        let edit_hwnd = state.inner.lock().unwrap().native_edit_hwnd;
        if edit_hwnd != 0 {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
            if unsafe { GetFocus() } == HWND(edit_hwnd as *mut _) {
                return;
            }
        }
        if native_chrome::win::menu_open() {
            native_close_menu(state);
        }
    }
    native_close_suggestions(state);
    if state.inner.lock().unwrap().native_edit_mode != 0 {
        native_close_edit(app, state);
    }
    if state.inner.lock().unwrap().ext_popup.is_some() {
        close_ext_popup(app, state);
        layout(app, state);
    }
}

fn native_hit_action(
    app: &AppHandle,
    state: &Arc<AppState>,
    target: native_chrome::HitTarget,
    _x_logical: f32,
) {
    use native_chrome::HitTarget;
    match target {
        HitTarget::Tab(id) => {
            let _ = activate_tab_internal(app, state, id);
        }
        HitTarget::TabClose(id) => {
            let _ = close_tab_internal(app, state, id);
        }
        HitTarget::NewTabButton => {
            if new_tab_internal(app, state, None, true).is_ok() {
                native_omnibox_focus(app, state);
            }
        }
        HitTarget::Minimize => {
            if let Some(w) = app.get_window("main") {
                let _ = w.minimize();
            }
        }
        HitTarget::MaximizeRestore => {
            if let Some(w) = app.get_window("main") {
                if w.is_maximized().unwrap_or(false) {
                    let _ = w.unmaximize();
                } else {
                    let _ = w.maximize();
                }
            }
            native_chrome_repaint(state);
        }
        HitTarget::CloseWindow => {
            if let Some(w) = app.get_window("main") {
                let _ = w.close();
            }
        }
        HitTarget::Back => {
            let _ = eval_active(app, state, "window.history.back()");
        }
        HitTarget::Forward => {
            let _ = eval_active(app, state, "window.history.forward()");
        }
        HitTarget::Reload => {
            let loading = {
                let inner = state.inner.lock().unwrap();
                inner
                    .tabs
                    .iter()
                    .find(|t| t.id == inner.active_id)
                    .map(|t| t.loading)
                    .unwrap_or(false)
            };
            let _ = eval_active(
                app,
                state,
                if loading {
                    "window.stop()"
                } else {
                    "window.location.reload()"
                },
            );
        }
        HitTarget::Home => {
            let home = state
                .inner
                .lock()
                .unwrap()
                .settings
                .homepage_url
                .trim()
                .to_string();
            let _ = navigate_active_internal(
                app,
                state,
                if home.is_empty() { "vayuna://newtab" } else { &home },
            );
        }
        HitTarget::Omnibox => native_omnibox_focus(app, state),
        HitTarget::SiteInfo => native_show_toolbar_menu(app, state, "siteinfo"),
        HitTarget::BookmarkStar => {
            toggle_bookmark_internal(app.clone(), state.clone());
        }
        HitTarget::BookmarksButton => native_show_toolbar_menu(app, state, "bookmarks"),
        HitTarget::ExtensionsButton => native_show_toolbar_menu(app, state, "extensions"),
        HitTarget::DownloadsButton => native_show_toolbar_menu(app, state, "downloads"),
        HitTarget::MenuButton => native_show_toolbar_menu(app, state, "main"),
        HitTarget::PinnedExtension(i) => {
            let ext_id = state
                .pinned_ext_cache
                .lock()
                .unwrap()
                .get(i)
                .map(|e| e.id.clone());
            if let Some(ext_id) = ext_id {
                // Popup anchored under the icon (click x is inside it).
                if let Err(e) = open_extension_popup_internal(
                    app.clone(),
                    state.clone(),
                    ext_id.clone(),
                    _x_logical as f64 - 16.0,
                ) {
                    startup_log(&format!("pinned extension popup failed: {e}"));
                    native_show_extension_menu(app, state, &ext_id);
                }
            }
        }
        HitTarget::Bookmark(i) => {
            let entry = {
                let inner = state.inner.lock().unwrap();
                native_bookmark_bar_entries(&inner).into_iter().nth(i)
            };
            if let Some(entry) = entry {
                if entry.folder.is_some() {
                    native_show_bookmark_menu(app, state, i);
                } else if !entry.url.is_empty() {
                    let _ = navigate_active_internal(app, state, &entry.url);
                }
            }
        }
        HitTarget::BookmarkOverflow => {
            native_show_bookmark_overflow_menu(app, state);
        }
        HitTarget::DragRegion | HitTarget::None => {}
    }
}

// --- native omnibox / find EDIT control -----------------------------------
// A real Win32 EDIT subclassed over the omnibox pill: IME, clipboard,
// selection and accessibility come from the control; we add Enter/Esc/
// arrows/shortcuts and EN_CHANGE suggestions. Hidden when not editing
// (the painted pill shows the URL). Find mode reuses the same EDIT
// over the pill with a "Find in page" cue banner: Enter = next,
// Shift+Enter = previous, Esc = close + clear selection. Match count
// is not shown in native mode (no find bar surface; documented).

const NATIVE_EDIT_ID: usize = 1001;
#[cfg(windows)]
static NATIVE_EDIT_ORIG_PROC: AtomicI64 = AtomicI64::new(0);

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
unsafe fn native_edit_text(hwnd: windows::Win32::Foundation::HWND) -> String {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowTextLengthW, GetWindowTextW};
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let copied = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..copied.max(0) as usize])
}

#[cfg(windows)]
fn native_edit_set_text(state: &AppState, text: &str) {
    let hwnd_val = {
        let mut inner = state.inner.lock().unwrap();
        inner.native_edit_suppress_change = true;
        inner.native_edit_hwnd
    };
    if hwnd_val != 0 {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::SetWindowTextW;
        let w = wide(text);
        unsafe {
            let _ = SetWindowTextW(HWND(hwnd_val as *mut _), PCWSTR(w.as_ptr()));
        }
    }
    state.inner.lock().unwrap().native_edit_suppress_change = false;
}

#[cfg(windows)]
fn native_edit_select_all(state: &AppState) {
    let hwnd_val = state.inner.lock().unwrap().native_edit_hwnd;
    if hwnd_val != 0 {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
        const EM_SETSEL: u32 = 0x00B1;
        unsafe {
            SendMessageW(
                HWND(hwnd_val as *mut _),
                EM_SETSEL,
                Some(WPARAM(0)),
                Some(LPARAM(-1)),
            );
        }
    }
}

#[cfg(windows)]
fn native_edit_focus(state: &AppState) {
    let hwnd_val = state.inner.lock().unwrap().native_edit_hwnd;
    if hwnd_val != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
        unsafe {
            let _ = SetFocus(Some(HWND(hwnd_val as *mut _)));
        }
    }
}
#[cfg(not(windows))]
fn native_edit_focus(_state: &AppState) {}

/// Position the EDIT over the omnibox pill (inset for site-info and
/// star). Called from layout() on resize/scale/bookmarks toggle and
/// when editing starts.
#[cfg(windows)]
fn native_edit_reposition(app: &AppHandle, state: &AppState) {
    let (edit_hwnd, mode) = {
        let inner = state.inner.lock().unwrap();
        (inner.native_edit_hwnd, inner.native_edit_mode)
    };
    if edit_hwnd == 0 || mode == 0 {
        return;
    }
    let Some((layout, scale, _origin)) = native_layout_info(app, state) else {
        return;
    };
    // Font follows DPI: recreate at the new scale if it changed.
    {
        let strip_hwnd = state.inner.lock().unwrap().native_hwnd;
        if strip_hwnd != 0 {
            if let Some(ctx) = unsafe {
                native_ctx(windows::Win32::Foundation::HWND(strip_hwnd as *mut _))
            } {
                let font_scale = *ctx.edit_font_scale.lock().unwrap();
                if (font_scale - scale).abs() > 0.01 {
                    use windows::core::PCWSTR;
                    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
                    use windows::Win32::Graphics::Gdi::{
                        CreateFontW, DeleteObject, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
                        DEFAULT_CHARSET, DEFAULT_PITCH, HGDIOBJ, OUT_DEFAULT_PRECIS,
                    };
                    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_SETFONT};
                    let name = wide("Segoe UI");
                    let font = unsafe {
                        CreateFontW(
                            -((13.5 * scale).round() as i32),
                            0, 0, 0, 400, 0, 0, 0,
                            DEFAULT_CHARSET,
                            OUT_DEFAULT_PRECIS,
                            CLIP_DEFAULT_PRECIS,
                            CLEARTYPE_QUALITY,
                            DEFAULT_PITCH.0 as u32,
                            PCWSTR(name.as_ptr()),
                        )
                    };
                    let mut stored = ctx.edit_font.lock().unwrap();
                    if *stored != 0 {
                        unsafe {
                            let _ = DeleteObject(HGDIOBJ(*stored as *mut _));
                        }
                    }
                    *stored = font.0 as isize;
                    *ctx.edit_font_scale.lock().unwrap() = scale;
                    unsafe {
                        SendMessageW(
                            HWND(edit_hwnd as *mut _),
                            WM_SETFONT,
                            Some(WPARAM(font.0 as usize)),
                            Some(LPARAM(1)),
                        );
                    }
                }
            }
        }
    }
    let omni = layout.omnibox;
    // Match painted text rect (x+36, w-72) exactly: a 6px inset
    // difference made the URL jump sideways on edit start/stop.
    let x = ((omni.x + 36.0) * scale).round() as i32;
    // Vertically centred in the 32 DIP pill to match painted text
    // (DT_VCENTER over the full pill height): 24 DIP box, 4 DIP
    // top inset, same 13.5 DIP font — no baseline jump on edit.
    let y = ((omni.y + 4.0) * scale).round() as i32;
    let w = ((omni.w - 72.0).max(40.0) * scale).round() as i32;
    let h = (24.0 * scale).round() as i32;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{MoveWindow, SetWindowPos, HWND_TOP, SWP_NOACTIVATE};
    unsafe {
        let hwnd = HWND(edit_hwnd as *mut _);
        let _ = MoveWindow(hwnd, x, y, w, h, true);
        let _ = SetWindowPos(hwnd, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOACTIVATE | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE);
    }
    native_suggestions_reposition(app, state);
}
#[cfg(not(windows))]
fn native_edit_reposition(_app: &AppHandle, _state: &AppState) {}

#[cfg(windows)]
fn native_edit_show(app: &AppHandle, state: &Arc<AppState>, mode: u8, text: &str, cue: &str) {
    let edit_hwnd = state.inner.lock().unwrap().native_edit_hwnd;
    if edit_hwnd == 0 {
        // EDIT creation failed at startup: no webview to reveal in
        // native mode. Log honestly; menus/shortcuts still work and
        // VAYUNA_NATIVE_CHROME=0 restores the web omnibox.
        startup_log("native omnibox: EDIT control unavailable; set VAYUNA_NATIVE_CHROME=0 for web chrome");
        return;
    }
    {
        let mut inner = state.inner.lock().unwrap();
        inner.native_edit_mode = mode;
        inner.native_edit_original = text.to_string();
        inner.native_suggest_selected = None;
    }
    native_close_suggestions(state);
    native_edit_set_text(state, text);
    // Cue banner (placeholder) for find mode / empty omnibox.
    {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
        const EM_SETCUEBANNER: u32 = 0x1501;
        let w = wide(cue);
        unsafe {
            SendMessageW(
                HWND(edit_hwnd as *mut _),
                EM_SETCUEBANNER,
                Some(WPARAM(1)),
                Some(LPARAM(w.as_ptr() as isize)),
            );
        }
    }
    native_edit_reposition(app, state);
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOW};
        unsafe {
            let _ = ShowWindow(HWND(edit_hwnd as *mut _), SW_SHOW);
        }
    }
    native_chrome_repaint(state);
    native_edit_focus(state);
    native_edit_select_all(state);
}

/// Ctrl+L / omnibox click: edit the active URL (empty on NTP).
fn native_omnibox_focus(app: &AppHandle, state: &Arc<AppState>) {
    #[cfg(windows)]
    {
        let text = {
            let inner = state.inner.lock().unwrap();
            inner
                .tabs
                .iter()
                .find(|t| t.id == inner.active_id)
                .map(|t| {
                    if t.url == NEW_TAB_URL {
                        String::new()
                    } else {
                        t.url.clone()
                    }
                })
                .unwrap_or_default()
        };
        native_edit_show(
            app,
            state,
            1,
            &text,
            "Search, type a URL, or !yt / !gh / !w / !g",
        );
    }
    #[cfg(not(windows))]
    {
        // Fallback reveal (non-Windows has no native strip anyway).
        let _ = (app, state);
    }
}

/// Ctrl+F: find mode in the same EDIT control.
fn native_find_focus(app: &AppHandle, state: &Arc<AppState>) {
    #[cfg(windows)]
    {
        let text = state.inner.lock().unwrap().native_find_text.clone();
        native_edit_show(app, state, 2, &text, "Find in page");
    }
    #[cfg(not(windows))]
    {
        let _ = (app, state);
    }
}

/// Hide the EDIT, close suggestions, repaint the pill. Does not move
/// focus (callers decide); blur-suppression prevents kill-focus
/// recursion.
fn native_close_edit(app: &AppHandle, state: &AppState) {
    let _ = app;
    let edit_hwnd = {
        let mut inner = state.inner.lock().unwrap();
        if inner.native_edit_mode == 0 && inner.native_suggest_hwnd == 0 {
            return;
        }
        inner.native_edit_mode = 0;
        inner.native_edit_suppress_blur = true;
        inner.native_edit_hwnd
    };
    native_close_suggestions(state);
    #[cfg(windows)]
    if edit_hwnd != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
        unsafe {
            let _ = ShowWindow(HWND(edit_hwnd as *mut _), SW_HIDE);
        }
    }
    #[cfg(not(windows))]
    let _ = edit_hwnd;
    state.inner.lock().unwrap().native_edit_suppress_blur = false;
    native_chrome_repaint(state);
}

/// Frontend omnibox blur command (web chrome). In native mode the
/// internal frontend may still call it; treat as close-edit.
#[tauri::command]
fn native_chrome_omnibox_done(app: AppHandle, state: State<'_, Arc<AppState>>) {
    {
        let mut inner = state.inner.lock().unwrap();
        inner.native_omnibox_reveal = false;
        inner.last_layout_key = None;
        inner.last_region = None;
    }
    native_close_edit(&app, &state);
    layout(&app, &state);
    native_chrome_repaint(&state);
}

/// EN_CHANGE from the EDIT: omnibox -> suggestions, find -> search.
#[cfg(windows)]
fn native_edit_changed(app: &AppHandle, state: &Arc<AppState>) {
    let (mode, suppress, edit_hwnd) = {
        let inner = state.inner.lock().unwrap();
        (
            inner.native_edit_mode,
            inner.native_edit_suppress_change,
            inner.native_edit_hwnd,
        )
    };
    if suppress || mode == 0 || edit_hwnd == 0 {
        return;
    }
    use windows::Win32::Foundation::HWND;
    let text = unsafe { native_edit_text(HWND(edit_hwnd as *mut _)) };
    if mode == 1 {
        native_update_suggestions(app, state, &text);
    } else if mode == 2 {
        state.inner.lock().unwrap().native_find_text = text.clone();
        if !text.is_empty() {
            let _ = find_in_page_internal(app.clone(), state.clone(), text.clone(), true);
            // Debounced match count painted in the pill.
            let app2 = app.clone();
            let state2 = state.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(250));
                {
                    let inner = state2.inner.lock().unwrap();
                    if inner.native_edit_mode != 2 || inner.native_find_text != text {
                        return;
                    }
                }
                if let Ok(n) = find_count_internal(&app2, &state2, &text) {
                    let mut inner = state2.inner.lock().unwrap();
                    if inner.native_edit_mode == 2 && inner.native_find_text == text {
                        inner.native_find_count = Some(n);
                        drop(inner);
                        native_chrome_repaint(&state2);
                    }
                }
            });
        } else {
            state.inner.lock().unwrap().native_find_count = None;
            native_chrome_repaint(state);
        }
    }
    // mode 3 (group rename): nothing until Enter.
}

/// Enter in the EDIT.
#[cfg(windows)]
fn native_edit_enter(app: &AppHandle, state: &Arc<AppState>, shift: bool) {
    let (mode, edit_hwnd, selected) = {
        let inner = state.inner.lock().unwrap();
        (
            inner.native_edit_mode,
            inner.native_edit_hwnd,
            inner
                .native_suggest_selected
                .and_then(|i| inner.native_suggestions.get(i).cloned()),
        )
    };
    if edit_hwnd == 0 {
        return;
    }
    use windows::Win32::Foundation::HWND;
    let text = unsafe { native_edit_text(HWND(edit_hwnd as *mut _)) };
    if mode == 3 {
        // Group rename commit.
        let gid = state.inner.lock().unwrap().native_rename_group.take();
        native_close_edit(app, state);
        if let Some(gid) = gid {
            rename_group_internal(app.clone(), state.clone(), gid, text);
        }
        focus_content_internal(app, state);
        return;
    }
    if mode == 2 {
        // Find: Enter next, Shift+Enter previous; EDIT stays open.
        if !text.is_empty() {
            state.inner.lock().unwrap().native_find_text = text.clone();
            let _ = find_in_page_internal(app.clone(), state.clone(), text, !shift);
        }
        return;
    }
    // Omnibox: selected suggestion wins over typed text.
    native_close_edit(app, state);
    if let Some((url, _title, kind)) = selected {
        if let Some(tab_id) = kind
            .strip_prefix("tab:")
            .and_then(|s| s.parse::<u64>().ok())
        {
            let _ = activate_tab_internal(app, state, tab_id);
            return;
        }
        let _ = navigate_active_internal(app, state, &url);
    } else if !text.trim().is_empty() {
        let _ = navigate_active_internal(app, state, &text);
    }
    focus_content_internal(app, state);
}

/// Esc in the EDIT: restore original text conceptually (pill repaints
/// from state), close, refocus content. Find Esc also clears the
/// find selection.
#[cfg(windows)]
fn native_edit_escape(app: &AppHandle, state: &Arc<AppState>) {
    let mode = state.inner.lock().unwrap().native_edit_mode;
    {
        let mut inner = state.inner.lock().unwrap();
        inner.native_find_count = None;
        inner.native_rename_group = None;
    }
    native_close_edit(app, state);
    if mode == 2 {
        let _ = stop_find_internal(app.clone(), state.clone());
    }
    focus_content_internal(app, state);
}

/// Up/Down in omnibox EDIT: move suggestion selection (visual only;
/// typed query stays in the EDIT, Enter uses the selection).
#[cfg(windows)]
fn native_suggest_move(app: &AppHandle, state: &Arc<AppState>, delta: i32) {
    let changed = {
        let mut inner = state.inner.lock().unwrap();
        if inner.native_suggestions.is_empty() {
            false
        } else {
            let len = inner.native_suggestions.len() as i32;
            let next = match inner.native_suggest_selected {
                None => {
                    if delta > 0 {
                        0
                    } else {
                        len - 1
                    }
                }
                Some(i) => (i as i32 + delta).rem_euclid(len),
            };
            inner.native_suggest_selected = Some(next as usize);
            true
        }
    };
    if changed {
        native_suggestions_repaint(state);
    }
    let _ = app;
}

// --- omnibox suggestions popup --------------------------------------------
// NOTE on mechanism: show_menu popups take focus + mouse capture,
// which would stop EDIT typing on the first keystroke. Suggestions
// therefore use a WS_EX_NOACTIVATE popup in main.rs with the same
// row model (title + sub URL, 44px rows): EDIT keeps keyboard focus,
// mouse hover/click still work, dismissal is Esc / blur / navigation
// / empty query. All other menus use show_menu.

fn native_update_suggestions(app: &AppHandle, state: &Arc<AppState>, query: &str) {
    let query_trim = query.trim();
    if query_trim.is_empty()
        || !state.inner.lock().unwrap().settings.search_suggestions
    {
        native_close_suggestions(state);
        return;
    }
    let q = query_trim.to_ascii_lowercase();
    let mut rows: Vec<(String, String, String)> = Vec::new();
    // Open tabs first (Chrome omnibox behaviour).
    {
        let inner = state.inner.lock().unwrap();
        for tab in &inner.tabs {
            if tab.id == inner.active_id || is_local_tab_url(&tab.url) {
                continue;
            }
            if tab.title.to_ascii_lowercase().contains(&q)
                || tab.url.to_ascii_lowercase().contains(&q)
            {
                rows.push((
                    tab.url.clone(),
                    tab.title.clone(),
                    format!("tab:{}", tab.id),
                ));
            }
            if rows.len() >= 3 {
                break;
            }
        }
    }
    // Then local bookmarks/history (existing suggestions logic).
    for suggestion in suggestions_internal(state, query_trim.to_string()) {
        if rows.iter().any(|(url, _, _)| url == &suggestion.url) {
            continue;
        }
        rows.push((suggestion.url, suggestion.title, suggestion.kind));
        if rows.len() >= 8 {
            break;
        }
    }
    if rows.is_empty() {
        native_close_suggestions(state);
        return;
    }
    {
        let mut inner = state.inner.lock().unwrap();
        inner.native_suggestions = rows;
        inner.native_suggest_selected = None;
    }
    native_suggestions_show(app, state);
}

#[cfg(windows)]
fn native_suggestions_show(app: &AppHandle, state: &Arc<AppState>) {
    let existing = state.inner.lock().unwrap().native_suggest_hwnd;
    if existing != 0 {
        native_suggestions_reposition(app, state);
        native_suggestions_repaint(state);
        return;
    }
    let native_hwnd = state.inner.lock().unwrap().native_hwnd;
    if native_hwnd == 0 {
        return;
    }
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, LoadCursorW, RegisterClassExW, SetWindowLongPtrW, ShowWindow,
        CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, IDC_ARROW, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE,
        WINDOW_STYLE, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    unsafe {
        let instance = match GetModuleHandleW(None) {
            Ok(h) => HINSTANCE(h.0),
            Err(_) => return,
        };
        let class_name = wide("VayunaNativeSuggestions");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(native_suggestions_wnd_proc),
            hInstance: instance,
            hCursor: match LoadCursorW(None, IDC_ARROW) {
                Ok(c) => c,
                Err(_) => return,
            },
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(WS_POPUP.0),
            0,
            0,
            10,
            10,
            Some(HWND(native_hwnd as *mut _)),
            None,
            Some(instance),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                startup_log(&format!("native suggestions popup FAILED: {e:?}"));
                return;
            }
        };
        // Context via the strip window's ctx (owner HWND in userdata).
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, native_hwnd);
        state.inner.lock().unwrap().native_suggest_hwnd = hwnd.0 as isize;
        native_suggestions_reposition(app, state);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        native_suggestions_repaint(state);
    }
}
#[cfg(not(windows))]
fn native_suggestions_show(_app: &AppHandle, _state: &Arc<AppState>) {}

#[cfg(windows)]
fn native_suggestions_reposition(app: &AppHandle, state: &AppState) {
    let (hwnd_val, rows) = {
        let inner = state.inner.lock().unwrap();
        (inner.native_suggest_hwnd, inner.native_suggestions.len())
    };
    if hwnd_val == 0 || rows == 0 {
        return;
    }
    let Some((layout, scale, origin)) = native_layout_info(app, state) else {
        return;
    };
    let omni = layout.omnibox;
    let x = origin.0 + (omni.x * scale).round() as i32;
    let y = origin.1 + ((layout.total_height + 2.0) * scale).round() as i32;
    let w = (omni.w * scale).round() as i32;
    let h = ((rows as f32 * 44.0 + 8.0) * scale).round() as i32;
    use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, SetWindowRgn};
    use windows::Win32::UI::WindowsAndMessaging::{
        MoveWindow, SetWindowPos, HWND_TOP, SWP_NOACTIVATE,
    };
    let Some(hwnd) = live_hwnd(hwnd_val) else { return };
    unsafe {
        let _ = MoveWindow(hwnd, x, y, w.max(1), h.max(1), true);
        let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, (16.0 * scale) as i32, (16.0 * scale) as i32);
        SetWindowRgn(hwnd, Some(rgn), true);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
        );
    }
}
#[cfg(not(windows))]
fn native_suggestions_reposition(_app: &AppHandle, _state: &AppState) {}

#[cfg(windows)]
fn native_suggestions_repaint(state: &AppState) {
    let hwnd_val = state.inner.lock().unwrap().native_suggest_hwnd;
    if let Some(hwnd) = live_hwnd(hwnd_val) {
        use windows::Win32::Graphics::Gdi::{InvalidateRect, UpdateWindow};
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
            let _ = UpdateWindow(hwnd);
        }
    }
}
#[cfg(not(windows))]
fn native_suggestions_repaint(_state: &AppState) {}

fn native_close_suggestions(state: &AppState) {
    let hwnd_val = {
        let mut inner = state.inner.lock().unwrap();
        inner.native_suggestions.clear();
        inner.native_suggest_selected = None;
        std::mem::take(&mut inner.native_suggest_hwnd)
    };
    #[cfg(windows)]
    if hwnd_val != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, IsWindow};
        unsafe {
            let hwnd = HWND(hwnd_val as *mut _);
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = hwnd_val;
}

#[cfg(windows)]
unsafe extern "system" fn native_suggestions_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetWindowLongPtrW, GWLP_USERDATA, WM_ERASEBKGND, WM_LBUTTONDOWN,
        WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR,
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let owner = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        let Some(ctx) = native_ctx(windows::Win32::Foundation::HWND(owner as *mut _)) else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        let scale = native_scale(&ctx.app);
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_SETCURSOR => LRESULT(1),
            WM_PAINT => {
                native_suggestions_paint(hwnd, ctx, scale);
                LRESULT(0)
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN => {
                let py = ((lparam.0 >> 16) & 0xffff) as i16 as f32 / scale;
                let index = ((py - 4.0) / 44.0).floor() as i32;
                let row = {
                    let mut inner = ctx.state.inner.lock().unwrap();
                    if index >= 0 && (index as usize) < inner.native_suggestions.len() {
                        if msg == WM_MOUSEMOVE {
                            if inner.native_suggest_selected != Some(index as usize) {
                                inner.native_suggest_selected = Some(index as usize);
                                drop(inner);
                                native_suggestions_repaint(&ctx.state);
                            }
                            None
                        } else {
                            inner.native_suggestions.get(index as usize).cloned()
                        }
                    } else {
                        None
                    }
                };
                if let Some((url, _title, kind)) = row {
                    native_close_edit(&ctx.app, &ctx.state);
                    if let Some(tab_id) = kind
                        .strip_prefix("tab:")
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        let _ = activate_tab_internal(&ctx.app, &ctx.state, tab_id);
                    } else {
                        let _ = navigate_active_internal(&ctx.app, &ctx.state, &url);
                    }
                    focus_content_internal(&ctx.app, &ctx.state);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }));
    match result {
        Ok(r) => r,
        Err(_) => {
            startup_log("PANIC caught in native suggestions wnd_proc; browser kept alive");
            LRESULT(0)
        }
    }
}

#[cfg(windows)]
unsafe fn native_suggestions_paint(
    hwnd: windows::Win32::Foundation::HWND,
    ctx: &NativeChromeCtx,
    scale: f32,
) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
        SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
        DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let (rows, selected, theme) = {
        let inner = ctx.state.inner.lock().unwrap();
        (
            inner.native_suggestions.clone(),
            inner.native_suggest_selected,
            native_theme(&inner.settings),
        )
    };
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut client = RECT::default();
    let _ = GetClientRect(hwnd, &mut client);
    let bg = CreateSolidBrush(COLORREF(theme.toolbar_bg.to_colorref()));
    FillRect(hdc, &client, bg);
    let _ = DeleteObject(bg.into());
    let make_font = |size: f32| {
        let name = wide("Segoe UI");
        CreateFontW(
            -((size * scale).round() as i32),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            PCWSTR(name.as_ptr()),
        )
    };
    let font_title = make_font(14.0);
    let font_sub = make_font(12.0);
    SetBkMode(hdc, TRANSPARENT);
    for (i, (url, title, kind)) in rows.iter().enumerate() {
        let top = (4.0 + i as f32 * 44.0) * scale;
        let row_rect = RECT {
            left: (4.0 * scale) as i32,
            top: top as i32,
            right: client.right - (4.0 * scale) as i32,
            bottom: (top + 44.0 * scale) as i32,
        };
        if selected == Some(i) {
            let hover = theme.toolbar_bg.blend(theme.text, 0.10);
            let brush = CreateSolidBrush(COLORREF(hover.to_colorref()));
            FillRect(hdc, &row_rect, brush);
            let _ = DeleteObject(brush.into());
        }
        let glyph = if kind.starts_with("tab:") {
            icons::SWITCH_APPS
        } else if kind == "bookmark" {
            icons::STAR_FILL
        } else {
            icons::HISTORY
        };
        let old = SelectObject(hdc, font_title.into());
        let drew_favicon = favicon_for_url(&ctx.state, url)
            .map(|fav| {
                native_chrome::win::draw_favicon(
                    hdc,
                    native_chrome::Rect::new(12.0, (row_rect.top as f32 / scale) + 14.0, 16.0, 16.0),
                    &fav,
                    scale,
                )
            })
            .unwrap_or(false);
        if !drew_favicon {
            native_chrome::win::draw_icon(
                hdc,
                native_chrome::Rect::new(
                    12.0,
                    row_rect.top as f32 / scale,
                    28.0,
                    44.0,
                ),
                glyph,
                theme.text_muted,
                scale,
                20.0,
            );
        }
        SetTextColor(hdc, COLORREF(theme.text.to_colorref()));
        let mut rc = RECT {
            left: (44.0 * scale) as i32,
            top: row_rect.top,
            right: row_rect.right - (8.0 * scale) as i32,
            bottom: row_rect.top + (24.0 * scale) as i32,
        };
        let mut t = wide(if title.is_empty() { url } else { title });
        DrawTextW(
            hdc,
            &mut t,
            &mut rc,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(hdc, font_sub.into());
        SetTextColor(hdc, COLORREF(theme.text_muted.to_colorref()));
        let mut rc = RECT {
            left: (44.0 * scale) as i32,
            top: row_rect.top + (22.0 * scale) as i32,
            right: row_rect.right - (8.0 * scale) as i32,
            bottom: row_rect.bottom,
        };
        let mut u = wide(url);
        DrawTextW(
            hdc,
            &mut u,
            &mut rc,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(hdc, old);
    }
    let _ = DeleteObject(font_title.into());
    let _ = DeleteObject(font_sub.into());
    let _ = EndPaint(hwnd, &ps);
}

// --- native strip window ---------------------------------------------------

#[cfg(windows)]
struct NativeChromeCtx {
    app: AppHandle,
    state: Arc<AppState>,
    hover: Mutex<Option<native_chrome::HitTarget>>,
    pressed: Mutex<Option<native_chrome::HitTarget>>,
    tracking_leave: Mutex<bool>,
    edit_font: Mutex<isize>,
    edit_font_scale: Mutex<f32>,
}

#[cfg(windows)]
unsafe fn native_ctx(hwnd: windows::Win32::Foundation::HWND) -> Option<&'static NativeChromeCtx> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWLP_USERDATA};
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ptr == 0 {
        None
    } else {
        Some(&*(ptr as *const NativeChromeCtx))
    }
}

#[cfg(windows)]
fn native_scale(app: &AppHandle) -> f32 {
    app.get_window("main")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0) as f32
}

#[cfg(windows)]
fn native_hit_at(
    ctx: &NativeChromeCtx,
    hwnd: windows::Win32::Foundation::HWND,
    lparam: windows::Win32::Foundation::LPARAM,
) -> (native_chrome::HitTarget, f32, f32) {
    let scale = native_scale(&ctx.app);
    let px = (lparam.0 & 0xffff) as i16 as f32 / scale;
    let py = ((lparam.0 >> 16) & 0xffff) as i16 as f32 / scale;
    let mut client = windows::Win32::Foundation::RECT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
    }
    let width = client.right as f32 / scale;
    let data = native_paint_data(&ctx.state, None, false);
    let layout = native_chrome::compute_layout_ex(
        width,
        &data.tabs,
        data.bookmarks_bar_visible,
        data.show_home,
        data.pinned_extensions.len(),
        &data.bookmark_titles,
        &data.bookmark_folders,
    );
    (native_chrome::hit_test(&layout, px, py), px, py)
}

/// Modifier state -> shortcut_action string, shared by strip and
/// EDIT key handlers.
#[cfg(windows)]
fn native_key_shortcut(vk: u32) -> Option<String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
    let alt = unsafe { GetKeyState(VK_MENU.0 as i32) } < 0;
    shortcut_action(vk, ctrl, shift, alt)
}

#[cfg(windows)]
unsafe extern "system" fn native_edit_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, GetParent, WNDPROC, WM_CHAR, WM_KEYDOWN, WM_KILLFOCUS,
        WM_SYSKEYDOWN,
    };
    let orig = NATIVE_EDIT_ORIG_PROC.load(Ordering::Relaxed);
    let orig_proc: WNDPROC = if orig != 0 {
        Some(std::mem::transmute::<isize, unsafe extern "system" fn(
            windows::Win32::Foundation::HWND,
            u32,
            windows::Win32::Foundation::WPARAM,
            windows::Win32::Foundation::LPARAM,
        ) -> LRESULT>(orig as isize))
    } else {
        None
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let parent = GetParent(hwnd).unwrap_or(hwnd);
        let Some(ctx) = native_ctx(parent) else {
            return match orig_proc {
                Some(proc) => CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam),
                None => DefWindowProcW(hwnd, msg, wparam, lparam),
            };
        };
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = (wparam.0 & 0xffff) as u32;
                use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
                match vk {
                    0x09 => {
                        // Tab: leave the omnibox for the page.
                        native_close_edit(&ctx.app, &ctx.state);
                        focus_content_internal(&ctx.app, &ctx.state);
                        LRESULT(0)
                    }
                    0x0D => {
                        // Enter
                        native_edit_enter(&ctx.app, &ctx.state, shift);
                        LRESULT(0)
                    }
                    0x1B => {
                        // Esc
                        native_edit_escape(&ctx.app, &ctx.state);
                        LRESULT(0)
                    }
                    0x26 => {
                        // Up
                        let mode = ctx.state.inner.lock().unwrap().native_edit_mode;
                        if mode == 2 {
                            native_edit_enter(&ctx.app, &ctx.state, true);
                        } else {
                            native_suggest_move(&ctx.app, &ctx.state, -1);
                        }
                        LRESULT(0)
                    }
                    0x28 => {
                        // Down
                        let mode = ctx.state.inner.lock().unwrap().native_edit_mode;
                        if mode == 2 {
                            native_edit_enter(&ctx.app, &ctx.state, false);
                        } else {
                            // No suggestions yet (e.g. query typed
                            // before popup): refresh first.
                            if ctx.state.inner.lock().unwrap().native_suggestions.is_empty() {
                                let text = native_edit_text(hwnd);
                                native_update_suggestions(&ctx.app, &ctx.state, &text);
                            }
                            native_suggest_move(&ctx.app, &ctx.state, 1);
                        }
                        LRESULT(0)
                    }
                    0x41 if ctrl => {
                        // Ctrl+A select all (EDIT does not always).
                        native_edit_select_all(&ctx.state);
                        LRESULT(0)
                    }
                    _ => {
                        if let Some(action) = native_key_shortcut(vk) {
                            // Browser shortcuts win over editing,
                            // except Ctrl+L (reselect) handled here.
                            if action == "ctrl+l" {
                                native_edit_select_all(&ctx.state);
                            } else if action == "ctrl+f"
                                && ctx.state.inner.lock().unwrap().native_edit_mode == 2
                            {
                                native_edit_select_all(&ctx.state);
                            } else {
                                native_shortcut_action(&ctx.app, &ctx.state, &action);
                            }
                            LRESULT(0)
                        } else {
                            match orig_proc {
                                Some(proc) => CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam),
                                None => DefWindowProcW(hwnd, msg, wparam, lparam),
                            }
                        }
                    }
                }
            }
            WM_CHAR => {
                // Swallow Enter/Esc chars (no beep); everything else
                // (typing, IME composition commits) goes to EDIT.
                if wparam.0 == 0x0D || wparam.0 == 0x1B {
                    LRESULT(0)
                } else {
                    match orig_proc {
                        Some(proc) => CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam),
                        None => DefWindowProcW(hwnd, msg, wparam, lparam),
                    }
                }
            }
            WM_KILLFOCUS => {
                let suppress = ctx.state.inner.lock().unwrap().native_edit_suppress_blur;
                let menu_open = native_chrome::win::menu_open();
                let result = match orig_proc {
                    Some(proc) => CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam),
                    None => DefWindowProcW(hwnd, msg, wparam, lparam),
                };
                if !suppress && !menu_open {
                    // Focus went to content/strip/another app:
                    // editing is over. (Suggestions popup is
                    // NOACTIVATE, so picking one does not blur.)
                    if ctx.state.inner.lock().unwrap().native_edit_mode != 0 {
                        native_close_edit(&ctx.app, &ctx.state);
                    }
                }
                result
            }
            _ => match orig_proc {
                Some(proc) => CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam),
                None => DefWindowProcW(hwnd, msg, wparam, lparam),
            },
        }
    }));
    match result {
        Ok(r) => r,
        Err(_) => {
            startup_log("PANIC caught in native EDIT wnd_proc; browser kept alive");
            LRESULT(0)
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn native_chrome_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use native_chrome::HitTarget;
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TRACKMOUSEEVENT, TME_LEAVE};
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetParent, PostMessageW, SendMessageW, SetWindowLongPtrW, EN_CHANGE,
        GWLP_USERDATA, HTCAPTION, WM_COMMAND, WM_CTLCOLOREDIT, WM_DESTROY, WM_ERASEBKGND,
        WM_GETOBJECT, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
        WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR,
        WM_SYSKEYDOWN,
    };
    // Panic guard: a paint/input bug must not take the browser down.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(ctx) = native_ctx(hwnd) else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        match msg {
            // Deferred main-thread work posted by defer_to_main:
            // lParam is a boxed FnOnce. Runs here, after the
            // originating COM/wnd-proc handler has returned.
            WM_VAYUNA_DEFER => {
                if lparam.0 != 0 {
                    let work = Box::from_raw(
                        lparam.0 as *mut Box<dyn FnOnce() + Send>,
                    );
                    let result = std::panic::catch_unwind(
                        std::panic::AssertUnwindSafe(move || (*work)()),
                    );
                    if result.is_err() {
                        startup_log(
                            "PANIC caught in deferred main-thread work; browser kept alive",
                        );
                    }
                }
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_SETCURSOR => LRESULT(1),
            // Accessibility: no UIA provider yet (deferred); default
            // handling exposes the titled strip window + EDIT child.
            WM_GETOBJECT => DefWindowProcW(hwnd, msg, wparam, lparam),
            WM_COMMAND => {
                // EDIT notifications: HIWORD(wParam) = EN_CHANGE,
                // LOWORD = control id.
                let code = ((wparam.0 >> 16) & 0xffff) as u32;
                let id = wparam.0 & 0xffff;
                if id == NATIVE_EDIT_ID && code == EN_CHANGE {
                    native_edit_changed(&ctx.app, &ctx.state);
                }
                LRESULT(0)
            }
            WM_CTLCOLOREDIT => {
                // Theme the EDIT to the omnibox pill.
                let theme = {
                    let inner = ctx.state.inner.lock().unwrap();
                    native_theme(&inner.settings)
                };
                use windows::Win32::Foundation::COLORREF;
                use windows::Win32::Graphics::Gdi::{
                    CreateSolidBrush, DeleteObject, SetBkColor, SetTextColor, HBRUSH,
                };
                let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut _);
                SetTextColor(hdc, COLORREF(theme.text.to_colorref()));
                SetBkColor(hdc, COLORREF(theme.omnibox_bg.to_colorref()));
                let color = theme.omnibox_bg.to_colorref();
                let brush = {
                    let mut inner = ctx.state.inner.lock().unwrap();
                    if inner.native_edit_brush == 0 || inner.native_edit_brush_color != color {
                        if inner.native_edit_brush != 0 {
                            let _ = DeleteObject(
                                windows::Win32::Graphics::Gdi::HGDIOBJ(
                                    inner.native_edit_brush as *mut _,
                                ),
                            );
                        }
                        inner.native_edit_brush =
                            CreateSolidBrush(COLORREF(color)).0 as isize;
                        inner.native_edit_brush_color = color;
                    }
                    inner.native_edit_brush
                };
                LRESULT(HBRUSH(brush as *mut _).0 as isize)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                // Strip keyboard operation: full shortcut set plus
                // Tab -> omnibox, Shift+Tab -> content.
                let vk = (wparam.0 & 0xffff) as u32;
                if vk == 0x09 {
                    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
                    if GetKeyState(VK_SHIFT.0 as i32) < 0 {
                        focus_content_internal(&ctx.app, &ctx.state);
                    } else {
                        native_omnibox_focus(&ctx.app, &ctx.state);
                    }
                    return LRESULT(0);
                }
                if let Some(action) = native_key_shortcut(vk) {
                    native_shortcut_action(&ctx.app, &ctx.state, &action);
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_NCHITTEST => {
                // Top 4px: pass through to the frameless parent so
                // tao resize/snap edges keep working.
                let y = ((lparam.0 >> 16) & 0xffff) as i16;
                let mut pt = windows::Win32::Foundation::POINT { x: 0, y: y as i32 };
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                if pt.y <= 4 {
                    LRESULT(-1) // HTTRANSPARENT
                } else {
                    LRESULT(1) // HTCLIENT
                }
            }
            WM_PAINT => {
                let maximized = ctx
                    .app
                    .get_window("main")
                    .map(|w| w.is_maximized().unwrap_or(false))
                    .unwrap_or(false);
                let hover = *ctx.hover.lock().unwrap();
                let mut data = native_paint_data(&ctx.state, hover, maximized);
                data.pressed = *ctx.pressed.lock().unwrap();
                native_chrome::win::paint_window(hwnd, &data, native_scale(&ctx.app));
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (target, _, _) = native_hit_at(ctx, hwnd, lparam);
                let hover = if target == HitTarget::None || target == HitTarget::DragRegion {
                    None
                } else {
                    Some(target)
                };
                let changed = {
                    let mut h = ctx.hover.lock().unwrap();
                    let changed = *h != hover;
                    *h = hover;
                    changed
                };
                if changed {
                    native_chrome_repaint(&ctx.state);
                }
                let mut tracking = ctx.tracking_leave.lock().unwrap();
                if !*tracking {
                    *tracking = true;
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                }
                LRESULT(0)
            }
            0x02A3 => { // WM_MOUSELEAVE (not exported by windows crate)
                *ctx.tracking_leave.lock().unwrap() = false;
                if ctx.hover.lock().unwrap().take().is_some() {
                    native_chrome_repaint(&ctx.state);
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                // Wheel over the tab strip cycles tabs.
                let scale = native_scale(&ctx.app);
                let py = ((lparam.0 >> 16) & 0xffff) as i16 as f32;
                let mut pt = windows::Win32::Foundation::POINT {
                    x: (lparam.0 & 0xffff) as i16 as i32,
                    y: py as i32,
                };
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                if (pt.y as f32 / scale) < native_chrome::TAB_STRIP_H {
                    let delta = ((wparam.0 >> 16) & 0xffff) as u16 as i16;
                    native_shortcut_action(
                        &ctx.app,
                        &ctx.state,
                        if delta > 0 { "ctrl+shift+tab" } else { "ctrl+tab" },
                    );
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (target, x, _) = native_hit_at(ctx, hwnd, lparam);
                // Clicking elsewhere on the strip ends editing.
                if target != HitTarget::Omnibox
                    && ctx.state.inner.lock().unwrap().native_edit_mode != 0
                {
                    native_close_edit(&ctx.app, &ctx.state);
                }
                match target {
                    HitTarget::DragRegion => {
                        let parent = GetParent(hwnd).unwrap_or(hwnd);
                        let _ = ReleaseCapture();
                        // WM_NCLBUTTONDOWN wants SCREEN coords in
                        // lParam; WM_LBUTTONDOWN gave client coords.
                        let mut pt = windows::Win32::Foundation::POINT {
                            x: (lparam.0 & 0xffff) as i16 as i32,
                            y: ((lparam.0 >> 16) & 0xffff) as i16 as i32,
                        };
                        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
                        let screen_lparam = windows::Win32::Foundation::LPARAM(
                            ((pt.y as isize) << 16) | (pt.x as isize & 0xffff),
                        );
                        SendMessageW(
                            parent,
                            windows::Win32::UI::WindowsAndMessaging::WM_NCLBUTTONDOWN,
                            Some(windows::Win32::Foundation::WPARAM(HTCAPTION as usize)),
                            Some(screen_lparam),
                        );
                    }
                    HitTarget::Tab(_) => {
                        native_hit_action(&ctx.app, &ctx.state, target, x);
                    }
                    _ => {
                        *ctx.pressed.lock().unwrap() = Some(target);
                        SetCapture(hwnd);
                        native_chrome_repaint(&ctx.state);
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let _ = ReleaseCapture();
                let pressed = ctx.pressed.lock().unwrap().take();
                if pressed.is_some() {
                    native_chrome_repaint(&ctx.state);
                }
                if let Some(target) = pressed {
                    let (now, x, _) = native_hit_at(ctx, hwnd, lparam);
                    if now == target {
                        native_hit_action(&ctx.app, &ctx.state, target, x);
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let (target, _, _) = native_hit_at(ctx, hwnd, lparam);
                if target == HitTarget::DragRegion {
                    native_hit_action(
                        &ctx.app,
                        &ctx.state,
                        HitTarget::MaximizeRestore,
                        0.0,
                    );
                }
                LRESULT(0)
            }
            WM_MBUTTONDOWN => {
                let (target, x, _) = native_hit_at(ctx, hwnd, lparam);
                match target {
                    HitTarget::Tab(id) => {
                        native_hit_action(&ctx.app, &ctx.state, HitTarget::TabClose(id), x);
                    }
                    HitTarget::Bookmark(i) => {
                        let url = {
                            let inner = ctx.state.inner.lock().unwrap();
                            native_bookmark_bar_entries(&inner)
                                .into_iter()
                                .nth(i)
                                .filter(|e| e.folder.is_none())
                                .map(|e| e.url)
                        };
                        if let Some(url) = url {
                            let _ = new_tab_internal(&ctx.app, &ctx.state, Some(url), false);
                        }
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                let (target, x, y) = native_hit_at(ctx, hwnd, lparam);
                match target {
                    HitTarget::Tab(id) | HitTarget::TabClose(id) => {
                        native_show_tab_menu(&ctx.app, &ctx.state, id, x, y);
                    }
                    HitTarget::Bookmark(i) => {
                        native_show_bookmark_menu(&ctx.app, &ctx.state, i);
                    }
                    HitTarget::PinnedExtension(i) => {
                        let ext_id = ctx
                            .state
                            .pinned_ext_cache
                            .lock()
                            .unwrap()
                            .get(i)
                            .map(|e| e.id.clone());
                        if let Some(ext_id) = ext_id {
                            native_show_extension_menu(&ctx.app, &ctx.state, &ext_id);
                        }
                    }
                    HitTarget::Omnibox => {
                        native_omnibox_focus(&ctx.app, &ctx.state);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                native_close_menu(&ctx.state);
                native_close_suggestions(&ctx.state);
                // Clear every stored handle into this window tree so
                // no later paint/layout/menu touches a destroyed (or
                // worse, reused) HWND value.
                {
                    let mut inner = ctx.state.inner.lock().unwrap();
                    inner.native_hwnd = 0;
                    inner.native_edit_hwnd = 0;
                    inner.native_edit_mode = 0;
                    inner.native_suggest_hwnd = 0;
                }
                let font = *ctx.edit_font.lock().unwrap();
                if font != 0 {
                    let _ = windows::Win32::Graphics::Gdi::DeleteObject(
                        windows::Win32::Graphics::Gdi::HGDIOBJ(font as *mut _),
                    );
                }
                let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if ptr != 0 {
                    drop(Box::from_raw(ptr as *mut NativeChromeCtx));
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }));
    match result {
        Ok(r) => r,
        Err(_) => {
            startup_log("PANIC caught in native chrome wnd_proc; browser kept alive");
            // Still validate the paint region so we don't spin.
            if msg == windows::Win32::UI::WindowsAndMessaging::WM_PAINT {
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::ValidateRect(Some(hwnd), None);
                }
            }
            let _ = PostMessageW;
            LRESULT(0)
        }
    }
}

/// Create the EDIT control as a child of the strip and subclass it.
/// Failure logs and leaves native_edit_hwnd=0 (omnibox editing
/// unavailable, everything else native; env off restores web chrome).
#[cfg(windows)]
unsafe fn native_edit_create(
    ctx: &NativeChromeCtx,
    strip: windows::Win32::Foundation::HWND,
    instance: windows::Win32::Foundation::HINSTANCE,
) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateFontW, DeleteObject, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
        DEFAULT_PITCH, HGDIOBJ, OUT_DEFAULT_PRECIS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, SendMessageW, SetWindowLongPtrW, ES_AUTOHSCROLL, GWLP_WNDPROC, HMENU,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_SETFONT, WS_CHILD, WS_CLIPSIBLINGS,
    };
    let class_name = wide("EDIT");
    let hwnd = match CreateWindowExW(
        WINDOW_EX_STYLE(0),
        PCWSTR(class_name.as_ptr()),
        PCWSTR::null(),
        WINDOW_STYLE(WS_CHILD.0 | WS_CLIPSIBLINGS.0 | ES_AUTOHSCROLL as u32),
        0,
        0,
        10,
        10,
        Some(strip),
        Some(HMENU(NATIVE_EDIT_ID as *mut _)),
        Some(instance),
        None,
    ) {
        Ok(h) => h,
        Err(e) => {
            startup_log(&format!(
                "native omnibox EDIT creation FAILED: {e:?}; omnibox editing unavailable (VAYUNA_NATIVE_CHROME=0 for web chrome)"
            ));
            return;
        }
    };
    // Subclass: keep the original EDIT proc for default handling.
    let orig = SetWindowLongPtrW(
        hwnd,
        GWLP_WNDPROC,
        native_edit_wnd_proc as *const () as isize,
    );
    NATIVE_EDIT_ORIG_PROC.store(orig as i64, Ordering::Relaxed);
    // Cap paste size (suggestions LIKE scans stay bounded).
    let _ = SendMessageW(hwnd, 0x00C5 /* EM_LIMITTEXT */, Some(WPARAM(8192)), Some(LPARAM(0)));
    // Font: Segoe UI 14 DIP at current scale.
    let scale = native_scale(&ctx.app);
    let name = wide("Segoe UI");
    let font = CreateFontW(
        -((13.5 * scale).round() as i32),
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        DEFAULT_PITCH.0 as u32,
        PCWSTR(name.as_ptr()),
    );
    {
        let mut stored = ctx.edit_font.lock().unwrap();
        if *stored != 0 {
            let _ = DeleteObject(HGDIOBJ(*stored as *mut _));
        }
        *stored = font.0 as isize;
        *ctx.edit_font_scale.lock().unwrap() = scale;
    }
    SendMessageW(
        hwnd,
        WM_SETFONT,
        Some(WPARAM(font.0 as usize)),
        Some(LPARAM(1)),
    );
    // Zero internal margins: the EDIT is positioned exactly on the
    // painted text rect (omnibox.x+36), so the default 4px margins
    // made the URL jump sideways when editing started/stopped.
    const EM_SETMARGINS: u32 = 0x00D3;
    SendMessageW(
        hwnd,
        EM_SETMARGINS,
        Some(WPARAM(0x0001 | 0x0002)), // EC_LEFTMARGIN | EC_RIGHTMARGIN
        Some(LPARAM(0)),
    );
    let _ = HWND::default();
    ctx.state.inner.lock().unwrap().native_edit_hwnd = hwnd.0 as isize;
    startup_log("native omnibox EDIT control created (hidden until Ctrl+L/click)");
}

/// Create the native strip child window + EDIT control. Returns true
/// on success; failure logs and leaves native_hwnd=0 so the caller
/// creates the chrome webview fallback (with its retry ladder).
#[cfg(windows)]
fn native_chrome_create(
    app: &AppHandle,
    state: &Arc<AppState>,
    parent_isize: isize,
    width_px: i32,
    height_px: i32,
) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowLongPtrW, SetWindowTextW, GWLP_USERDATA,
    };
    unsafe {
        let instance = match GetModuleHandleW(None) {
            Ok(h) => HINSTANCE(h.0),
            Err(e) => {
                startup_log(&format!("native chrome: GetModuleHandle failed {e:?}; webview chrome fallback"));
                return false;
            }
        };
        match native_chrome::win::create_strip_window(
            HWND(parent_isize as *mut _),
            instance,
            width_px,
            height_px,
            Some(native_chrome_wnd_proc),
        ) {
            Ok(hwnd) => {
                let ctx = Box::new(NativeChromeCtx {
                    app: app.clone(),
                    state: state.clone(),
                    hover: Mutex::new(None),
                    pressed: Mutex::new(None),
                    tracking_leave: Mutex::new(false),
                    edit_font: Mutex::new(0),
                    edit_font_scale: Mutex::new(0.0),
                });
                let ctx_ptr = Box::into_raw(ctx);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
                // Accessible name for the strip window.
                let title = wide("Vayuna tab strip and toolbar");
                let _ = SetWindowTextW(hwnd, PCWSTR(title.as_ptr()));
                state.inner.lock().unwrap().native_hwnd = hwnd.0 as isize;
                native_edit_create(&*ctx_ptr, hwnd, instance);
                startup_log("native chrome strip created (Phases 2-4, no chrome webview)");
                true
            }
            Err(e) => {
                startup_log(&format!(
                    "native chrome strip FAILED: {e:?}; webview chrome fallback"
                ));
                false
            }
        }
    }
}
#[cfg(not(windows))]
fn native_chrome_create(
    _app: &AppHandle,
    _state: &Arc<AppState>,
    _parent_isize: isize,
    _width_px: i32,
    _height_px: i32,
) -> bool {
    false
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

    let (base, overlay, overlay_x, overlay_w, active, split, vertical, ratio, side_open, popup, native_active, native_reveal, fullscreen) = {
        let inner = state.inner.lock().unwrap();
        // True fullscreen (F11 or HTML5 video): no strip reserved,
        // no vertical column, no side panel — content is the whole
        // window, edge to edge.
        let fullscreen =
            inner.browser_fullscreen || inner.html_fullscreen_tab.is_some();
        (
            if fullscreen {
                0.0
            } else {
                chrome_base_height(
                    &inner.settings,
                    !inner.bookmarks.is_empty(),
                    active_url_of(&inner).as_deref(),
                    state.app_mode,
                )
            },
            if fullscreen { 0.0 } else { inner.overlay_height },
            inner.overlay_x,
            inner.overlay_w,
            tab_label(&inner, inner.active_id),
            if fullscreen {
                None
            } else {
                inner.split.map(|(l, r)| (tab_label(&inner, l), tab_label(&inner, r)))
            },
            inner.settings.vertical_tabs && !state.app_mode && !fullscreen,
            inner.settings.split_ratio.clamp(0.2, 0.8),
            inner.settings.side_panel_open && !state.app_mode && !fullscreen,
            if fullscreen {
                None
            } else {
                inner
                    .ext_popup
                    .as_ref()
                    .map(|p| (p.ext_id.clone(), p.x, p.label.clone()))
            },
            native_chrome_active(state, &inner) && !fullscreen,
            inner.native_omnibox_reveal,
            fullscreen,
        )
    };
    // Perf: layout() is called on navigation, overlay changes, tab
    // switches and resizes, often with identical inputs. Skip the
    // set_bounds dispatches + region work when nothing changed. The
    // key covers every input that moves a rect, including webview
    // existence (side panel / popup created after a previous layout)
    // and the chrome HWND (region clip needs it once known).
    let layout_key = format!(
        "{}x{}@{:.3}|b{base:.1}|o{overlay:.1},{overlay_x:?},{overlay_w:?}|a{active:?}|s{split:?}|v{vertical}|r{ratio:.3}|side{side_open},{}|pop{popup:?},{}|hw{}|nat{native_active},{native_reveal}|fs{fullscreen}",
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
            // Native strip paints the top `base` px: clip the chrome
            // webview to the overlay rect below it only (strip_h=0),
            // except while omnibox editing reveals the webview strip.
            let strip_h = if native_active && !native_reveal {
                0
            } else {
                px(base)
            };
            apply_chrome_region(
                state,
                Some((
                    size.width as i32,
                    size.height as i32,
                    strip_h,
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

    // Native strip: top `base` px, full width, above content and
    // (unless omnibox editing) above the chrome webview.
    #[cfg(windows)]
    {
        let native_hwnd = state.inner.lock().unwrap().native_hwnd;
        if let Some(hwnd) = live_hwnd(native_hwnd) {
            use windows::Win32::UI::WindowsAndMessaging::{
                MoveWindow, ShowWindow, SW_HIDE, SW_SHOWNOACTIVATE,
            };
            unsafe {
                if native_active {
                    let _ = MoveWindow(
                        hwnd,
                        0,
                        0,
                        size.width as i32,
                        (base * scale).round() as i32,
                        true,
                    );
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    if !native_reveal {
                        raise_native(state);
                    }
                } else {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }

    // EDIT control + suggestions follow the omnibox pill on resize /
    // scale change / bookmarks-bar toggle (all change the layout key).
    if native_active {
        native_edit_reposition(app, state);
    }

    let content_x = if vertical { VERTICAL_CHROME_WIDTH } else { 0.0 };
    let content_y = if vertical { 0.0 } else { base };
    let side_w = if side_open { SIDEPANEL_WIDTH } else { 0.0 };
    let content_w = (width - content_x - side_w).max(0.0);
    let content_h = (height - content_y).max(0.0);

    // Side panel: its own webview in the reserved right column. It
    // loads the index.html side-panel UI only while open (0 RAM when
    // closed) in both native and fallback mode; layout is identical
    // with the native strip (content shrinks from the right).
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

    // Extension popup: child webview below the strip. Fallback:
    // inset 4px inside the shaped chrome-overlay frame the frontend
    // reveals. Native: no chrome frame exists, so the webview bounds
    // themselves are the frame (same rect, raised above content;
    // Esc / page click / tab switch close it). Split view and
    // fullscreen need no special case here: split panes are just
    // two content rects under the strip, fullscreen keeps the strip
    // (same as web chrome, which only hid window controls).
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
        emit_to_ui(app, state, "vayuna://ext-popup-closed", label);
    }
}

#[cfg(windows)]
fn raise_ext_popup(state: &AppState) {
    let hwnd_val = state.inner.lock().unwrap().ext_popup_hwnd;
    if let Some(hwnd) = live_hwnd(hwnd_val) {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };
        unsafe {
            let _ = SetWindowPos(
                hwnd,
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
    if let Some(hwnd) = live_hwnd(hwnd_val) {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };
        unsafe {
            let _ = SetWindowPos(
                hwnd,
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
    use windows::Win32::Graphics::Gdi::{
        CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, SetWindowRgn, RGN_OR,
    };
    let Some(hwnd) = live_hwnd(hwnd_val) else {
        let mut inner = state.inner.lock().unwrap();
        if inner.chrome_hwnd == hwnd_val {
            inner.chrome_hwnd = 0;
            inner.last_region = None;
        }
        return;
    };
    unsafe {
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
                    // Shaped overlays (menus, dropdowns, the wide
                    // omnibox suggestions card) get rounded corners
                    // matching their border-radius, so no sharp
                    // body-bg corners peek out around them. Only a
                    // full-width reveal stays square.
                    let over = if ow < win_w {
                        let ellipse = if ow < 600 { 16 } else { 28 };
                        CreateRoundRectRgn(
                            ox,
                            oy,
                            ox + ow,
                            oy + oh,
                            ellipse,
                            ellipse,
                        )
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
        // Shift+Esc opens the task manager (Chrome shortcut); plain Esc
        // dismisses overlays / stops loading.
        if shift && vk == 0x1B {
            return Some("shift+esc".into());
        }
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
        (0x4F, true) => "ctrl+shift+o",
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
    let chrome_hwnd = {
        let inner = state.inner.lock().unwrap();
        if inner.chrome_hwnd != 0 {
            inner.chrome_hwnd
        } else {
            inner.native_hwnd
        }
    };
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

// ---------------------------------------------------------------------------
// Crash recovery: WebView2 ProcessFailed
// ---------------------------------------------------------------------------

fn process_failed_kind_name(kind: i32) -> &'static str {
    match kind {
        0 => "browser-process-exited",
        1 => "render-process-exited",
        2 => "render-process-unresponsive",
        3 => "frame-render-process-exited",
        4 => "utility-process-exited",
        5 => "sandbox-helper-process-exited",
        6 => "gpu-process-exited",
        7 => "ppapi-plugin-process-exited",
        8 => "ppapi-broker-process-exited",
        _ => "unknown-process-exited",
    }
}

fn process_failed_reason_name(reason: i32) -> &'static str {
    match reason {
        0 => "unexpected",
        1 => "unresponsive",
        2 => "terminated",
        3 => "crashed",
        4 => "launch-failed",
        5 => "out-of-memory",
        6 => "profile-deleted",
        _ => "unknown",
    }
}

/// Auto-reload budget per tab: at most 2 crash reloads, and a crash
/// within 10s of the previous reload counts double-fast toward giving
/// up (a page that crash-loops, e.g. a heavy 3D scene on a weak GPU,
/// must not reload forever). Returns true if a reload may proceed and
/// records it. Budget resets after a clean load >60s after last crash
/// (see on_page_load Finished).
fn crash_reload_allowed(tab: &mut Tab) -> bool {
    let now = Instant::now();
    if let Some(last) = tab.last_crash_reload {
        if now.duration_since(last) > Duration::from_secs(60) {
            tab.crash_reloads = 0;
        }
    }
    if tab.crash_reloads >= 2 {
        return false;
    }
    tab.crash_reloads += 1;
    tab.last_crash_reload = Some(now);
    true
}

/// Hook ProcessFailed on a webview. tab_id=Some for content tabs
/// (crash state + auto-reload + browser-process recreation),
/// None for chrome/incognito (log + reload). A renderer/GPU crash
/// must never kill the whole app.
#[cfg(windows)]
fn hook_process_failed_com(
    app: &AppHandle,
    state: &Arc<AppState>,
    webview: &tauri::Webview,
    tab_id: Option<u64>,
) {
    let app = app.clone();
    let state = state.clone();
    let label = webview.label().to_string();
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::*;
        use webview2_com::ProcessFailedEventHandler;
        use windows::core::Interface;
        let Ok(core) = w.controller().CoreWebView2() else {
            return;
        };
        let handler = ProcessFailedEventHandler::create(Box::new(
            move |sender, args| {
                let app = app.clone();
                let state = state.clone();
                let label = label.clone();
                guarded("process-failed", move || {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND(9);
                    let mut reason = -1i32;
                    let mut exit_code = 0i32;
                    if let Some(args) = &args {
                        let _ = args.ProcessFailedKind(&mut kind);
                        if let Ok(args2) =
                            args.cast::<ICoreWebView2ProcessFailedEventArgs2>()
                        {
                            let mut r = COREWEBVIEW2_PROCESS_FAILED_REASON(0);
                            if args2.Reason(&mut r).is_ok() {
                                reason = r.0;
                            }
                            let _ = args2.ExitCode(&mut exit_code);
                        }
                    }
                    let kind_name = process_failed_kind_name(kind.0);
                    let url = tab_id.and_then(|id| {
                        state
                            .inner
                            .lock()
                            .unwrap()
                            .tabs
                            .iter()
                            .find(|t| t.id == id)
                            .map(|t| t.url.clone())
                    });
                    startup_log(&format!(
                        "PROCESS FAILED kind={kind_name}({}) reason={}({reason}) exit_code={exit_code} tab={tab_id:?} label={label} url={:?}",
                        kind.0,
                        process_failed_reason_name(reason),
                        url
                    ));
                    // Mark tab crashed (UI: "Crashed — reloading…").
                    let reload_ok = match tab_id {
                        Some(id) => {
                            let mut inner = state.inner.lock().unwrap();
                            match inner.tabs.iter_mut().find(|t| t.id == id) {
                                Some(tab) => {
                                    tab.crashed = true;
                                    tab.loading = false;
                                    crash_reload_allowed(tab)
                                }
                                None => false,
                            }
                        }
                        None => true,
                    };
                    emit_state(&app, &state);
                    match kind.0 {
                        // Renderer / frame renderer / GPU exited:
                        // Reload() restarts the process and reloads
                        // the page (documented recovery). GPU process
                        // restarts on its own but WebGL contexts are
                        // lost, so reload is still right.
                        1 | 3 | 6 => {
                            if reload_ok {
                                startup_log(&format!(
                                    "crash recovery: auto-reloading tab={tab_id:?} after {kind_name}"
                                ));
                                if let Some(core) = &sender {
                                    let _ = core.Reload();
                                }
                            } else {
                                startup_log(&format!(
                                    "crash recovery: auto-reload budget exhausted for tab={tab_id:?}; leaving crashed tab for manual reload"
                                ));
                            }
                        }
                        // Browser process exited: this webview is
                        // dead; Reload cannot help. Recreate the tab
                        // webview (close + clear label + re-activate
                        // if it was active; otherwise it stays Cold
                        // and reloads on click).
                        0 => {
                            if let Some(id) = tab_id {
                                let app2 = app.clone();
                                let state2 = state.clone();
                                std::thread::spawn(move || {
                                    std::thread::sleep(Duration::from_millis(300));
                                    let app3 = app2.clone();
                                    let state3 = state2.clone();
                                    let _ = dispatch_main(&app2, &state2, move || {
                                        let (label, was_active) = {
                                            let mut inner =
                                                state3.inner.lock().unwrap();
                                            let was_active =
                                                inner.active_id == id;
                                            let label = inner
                                                .tabs
                                                .iter_mut()
                                                .find(|t| t.id == id)
                                                .and_then(|t| {
                                                    t.state = TabState::Cold;
                                                    t.loading = false;
                                                    t.label.take()
                                                });
                                            (label, was_active)
                                        };
                                        if let Some(label) = label {
                                            if let Some(wv) =
                                                app3.get_webview(&label)
                                            {
                                                let _ = wv.close();
                                            }
                                        }
                                        startup_log(&format!(
                                            "crash recovery: recreated webview for tab={id} after browser-process exit (was_active={was_active})"
                                        ));
                                        if was_active {
                                            let _ = activate_tab_internal(
                                                &app3, &state3, id,
                                            );
                                        }
                                        emit_state(&app3, &state3);
                                    });
                                });
                            } else if let Some(core) = &sender {
                                let _ = core.Reload();
                            }
                        }
                        // Unresponsive / utility / sandbox / ppapi /
                        // unknown: log only. Unresponsive renderers
                        // often recover; reloading would lose state.
                        _ => {}
                    }
                });
                Ok(())
            },
        ));
        let mut token: i64 = 0;
        let _ = core.add_ProcessFailed(&handler, &mut token);
    });
}
#[cfg(not(windows))]
fn hook_process_failed_com(
    _app: &AppHandle,
    _state: &Arc<AppState>,
    _webview: &tauri::Webview,
    _tab_id: Option<u64>,
) {
}

/// Hook COM events on a freshly created content webview: accelerator keys
/// (shortcuts while the page has focus), audio state (suspend exemption),
/// and network-level ad/tracker domain blocking.
#[cfg(windows)]
fn hook_com(app: &AppHandle, state: &Arc<AppState>, webview: &tauri::Webview, tab_id: u64) {
    hook_process_failed_com(app, state, webview, Some(tab_id));
    let is_local = webview.label().starts_with("internal-");
    let app = app.clone();
    let state = state.clone();
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::*;
        use webview2_com::{
            AcceleratorKeyPressedEventHandler, FocusChangedEventHandler,
            ContainsFullScreenElementChangedEventHandler,
            IsDocumentPlayingAudioChangedEventHandler, WebResourceRequestedEventHandler,
        };
        use windows::core::{Interface, HSTRING, PWSTR};

        let controller = w.controller();

        // --- accelerator keys ---
        {
            let app = app.clone();
            let state = state.clone();
            let handler = AcceleratorKeyPressedEventHandler::create(Box::new(guarded_cb("accelerator-key", 
                move |_sender, args: Option<ICoreWebView2AcceleratorKeyPressedEventArgs>| {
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
                                // Native mode: Rust owns shortcuts (no
                                // chrome webview to receive the event).
                                // Fallback: chrome frontend handles it.
                                let native = {
                                    let inner = state.inner.lock().unwrap();
                                    native_chrome_active(&state, &inner)
                                };
                                if native {
                                    native_shortcut_action(&app, &state, &action);
                                } else {
                                    let _ = app.emit_to(CHROME_LABEL, "vayuna://shortcut", action);
                                }
                            }
                        }
                    }
                    Ok(())
                },
            )));
            let mut token: i64 = 0;
            let _ = controller.add_AcceleratorKeyPressed(&handler, &mut token);
        }

        // --- content focus: clicking the page closes menus ---
        {
            let app = app.clone();
            let state = state.clone();
            let handler = FocusChangedEventHandler::create(Box::new(guarded_cb("focus-changed", move |_sender: Option<ICoreWebView2Controller>, _args: Option<windows::core::IUnknown>| {
                let native = {
                    let inner = state.inner.lock().unwrap();
                    native_chrome_active(&state, &inner)
                };
                if native {
                    native_content_focus(&app, &state);
                } else {
                    let _ = app.emit_to(CHROME_LABEL, "vayuna://content-focus", ());
                }
                Ok(())
            })));
            let mut token: i64 = 0;
            let _ = controller.add_GotFocus(&handler, &mut token);
        }

        let Ok(core) = controller.CoreWebView2() else {
            return;
        };

        // --- HTML5 element fullscreen (video) ---
        // Without this, WebView2 fullscreens the element inside the
        // content rect only: strip still visible, video not filling
        // the display. Drive window fullscreen + strip hide here.
        if !is_local {
            let app = app.clone();
            let state = state.clone();
            let handler = ContainsFullScreenElementChangedEventHandler::create(Box::new(
                guarded_cb("html-fullscreen", move |sender: Option<ICoreWebView2>, _args| {
                    if let Some(core) = sender {
                        let mut on = windows::core::BOOL::default();
                        if core.ContainsFullScreenElement(&mut on).is_ok() {
                            set_html_fullscreen(&app, &state, tab_id, on.as_bool());
                        }
                    }
                    Ok(())
                }),
            ));
            let mut token: i64 = 0;
            let _ = core.add_ContainsFullScreenElementChanged(&handler, &mut token);
        }

        // --- audio playing state ---
        if let Ok(core8) = core.cast::<ICoreWebView2_8>() {
            let app = app.clone();
            let state = state.clone();
            let handler = IsDocumentPlayingAudioChangedEventHandler::create(Box::new(guarded_cb("audio-changed", 
                move |sender: Option<ICoreWebView2>, _args| {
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
            )));
            let mut token: i64 = 0;
            let _ = core8.add_IsDocumentPlayingAudioChanged(&handler, &mut token);
        }


        // --- download progress (COM DownloadOperation) + taskbar ---
        if let Ok(core4) = core.cast::<ICoreWebView2_4>() {
            let app = app.clone();
            let state = state.clone();
            let handler = webview2_com::DownloadStartingEventHandler::create(Box::new(guarded_cb("download-starting", 
                move |_sender, args: Option<ICoreWebView2DownloadStartingEventArgs>| {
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
                        webview2_com::BytesReceivedChangedEventHandler::create(Box::new(guarded_cb("download-progress", 
                            move |sender: Option<ICoreWebView2DownloadOperation>, _args| {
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
                        )));
                    let mut token: i64 = 0;
                    let _ = op.add_BytesReceivedChanged(&progress, &mut token);
                    // Seed total immediately so the bar can render.
                    let mut total: i64 = 0;
                    let _ = op.TotalBytesToReceive(&mut total);
                    update_download_progress(&app, &state, &uri, 0, total);
                    Ok(())
                },
            )));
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
            let handler = WebResourceRequestedEventHandler::create(Box::new(guarded_cb("web-resource-requested", 
                move |_sender, args: Option<ICoreWebView2WebResourceRequestedEventArgs>| {
                    // Internal/NTP tabs: local app pages are never
                    // adblock-filtered (no history/zoom either).
                    if is_local || !state.adblock_on.load(Ordering::Relaxed) {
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
                    if let Some(host) = host_of_uri_fast(&uri).or_else(|| host_of(&uri).map(Cow::Owned)) {
                        // Per-site adblock exception: page host opted
                        // out. One inner lock (was two + a Url::parse
                        // of the page URL per request: host_of_uri_fast
                        // covers normal page URLs too).
                        let site_disabled = if !state
                            .adblock_site_exceptions_nonempty
                            .load(Ordering::Relaxed)
                        {
                            false
                        } else {
                            let inner = state.inner.lock().unwrap();
                            {
                                inner
                                    .tabs
                                    .iter()
                                    .find(|t| t.id == tab_id)
                                    .and_then(|t| {
                                        host_of_uri_fast(&t.url).or_else(|| host_of(&t.url).map(Cow::Owned))
                                    })
                                    .map(|h| inner.adblock_disabled_sites.contains(h.as_ref()))
                                    .unwrap_or(false)
                            }
                        };
                        let listed = !site_disabled && {
                            let domains = state.filter_domains.read().unwrap();
                            let exceptions = state.filter_exceptions.read().unwrap();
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
            )));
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

/// Ask-where-to-save: native save dialog seeded with the suggested
/// name + download dir. None = user cancelled (download denied).
#[cfg(windows)]
fn ask_save_path(
    app: &AppHandle,
    dir: &std::path::Path,
    suggested: &str,
) -> Option<PathBuf> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_HIDEREADONLY, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };
    let owner = app
        .get_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| HWND(h.0 as *mut _))
        .unwrap_or_default();
    let mut buf: Vec<u16> = Vec::with_capacity(1024);
    let seed = dir.join(suggested).to_string_lossy().to_string();
    buf.extend(seed.encode_utf16());
    buf.resize(1024, 0);
    let filter: Vec<u16> = "All files\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "Save download as\0".encode_utf16().collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: windows::core::PCWSTR(filter.as_ptr()),
        lpstrFile: windows::core::PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: windows::core::PCWSTR(title.as_ptr()),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY,
        ..Default::default()
    };
    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if !ok.as_bool() {
        return None;
    }
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..end]));
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}
#[cfg(not(windows))]
fn ask_save_path(
    _app: &AppHandle,
    _dir: &std::path::Path,
    _suggested: &str,
) -> Option<PathBuf> {
    None
}

const DANGEROUS_EXTS: &[&str] = &[
    "exe","scr","bat","cmd","ps1","vbs","js","jse","wsf","wsh","hta","lnk","url",
    "msi","msp","cpl","jar","reg","iso","img","vhd","vhdx","com","pif","gadget",
    "msc","ins","isp","lib","mde","nsh","sct","shb","sys","vb","vbe","vxd","wsc",
];

fn is_dangerous_download(name: &str) -> bool {
    name.rsplit('.')
        .next()
        .map(|ext| DANGEROUS_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Mark-of-the-Web: WebView2 does not apply it for the host, so a
/// downloaded exe opened later would skip SmartScreen reputation.
fn write_motw(path: &std::path::Path, host_url: &str) {
    #[cfg(windows)]
    {
        let ads = format!("{}:Zone.Identifier", path.to_string_lossy());
        let _ = std::fs::write(
            ads,
            format!("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl={host_url}\r\n"),
        );
    }
    #[cfg(not(windows))]
    {
        let _ = (path, host_url);
    }
}

fn confirm_dangerous_download(filename: &str) -> bool {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, IDYES, MB_ICONWARNING, MB_YESNO,
        };
        let text: Vec<u16> = format!(
            "\u{201c}{filename}\u{201d} can harm your computer if opened. Download it anyway?"
        )
        .encode_utf16()
        .chain([0])
        .collect();
        let title: Vec<u16> = "Vayuna \u{2014} download warning"
            .encode_utf16()
            .chain([0])
            .collect();
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(text.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_YESNO | MB_ICONWARNING,
            ) == IDYES
        }
    }
    #[cfg(not(windows))]
    {
        let _ = filename;
        true
    }
}

fn unique_download_path(dir: &PathBuf, filename: &str) -> PathBuf {
    let clean: String = filename
        .chars()
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200b}'..='\u{200f}' | '\u{feff}'))
        .map(|c| {
            if "<>:\"/\\|?*".contains(c) || (c as u32) < 32 {
                '_'
            } else {
                c
            }
        })
        .collect();
    // ".." / "." / trailing dots+spaces / reserved device names
    // must never reach dir.join (path traversal / unwritable file).
    let clean = clean.trim().trim_end_matches(['.', ' ']).to_string();
    let stem_upper = clean
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    let reserved = matches!(
        stem_upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    );
    let clean = if clean.is_empty() || clean == "." || clean == ".." {
        "download".to_string()
    } else if reserved {
        format!("_{clean}")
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
    // Local tab (native mode): internal- label + internal.html#<page>
    // app URL. The label is what grants Tauri IPC capability
    // (capabilities/default.json: internal-* only), so a local page
    // must never load in a tab-* webview and vice versa — navigation
    // handlers below enforce the transition.
    let local_mode = label.starts_with("internal-");
    let webview_url = if local_mode {
        WebviewUrl::App(
            format!("internal.html#{}", local_page_for_url(url).unwrap_or("newtab")).into(),
        )
    } else {
        WebviewUrl::External(
            url.parse()
                .unwrap_or_else(|_| NEW_TAB_URL.parse().expect("static URL")),
        )
    };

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

    let mut builder = WebviewBuilder::new(label, webview_url)
        .additional_browser_args(&state.args.lock().unwrap().clone())
        .browser_extensions_enabled(true)
        .focused(false);
    builder = builder.data_directory(state.webview_data_dir.lock().unwrap().clone());
    let builder = builder
        .on_navigation(move |url| {
            let url = url.to_string();
            // Capability safety / local<->external transitions. An
            // internal webview may only load internal.html; anything
            // else (web link, vayuna:// route, about:blank) cancels
            // and the tab transitions to that logical URL with the
            // correct webview type. An external webview navigating
            // to vayuna:// or the local app page cancels likewise,
            // so websites can never reach the IPC-capable label.
            if local_mode {
                if is_local_app_url(&url) {
                    return true;
                }
                transition_tab_async(&nav_app, &nav_state, tab_id, url);
                return false;
            }
            if internal_route(&url).is_some() || is_local_app_url(&url) {
                let target = match local_app_route(&url) {
                    Some(Some("newtab")) => NEW_TAB_URL.to_string(),
                    Some(Some(route)) => format!("vayuna://{route}"),
                    Some(None) => return false, // local app page, no route: block
                    None => url.clone(),
                };
                transition_tab_async(&nav_app, &nav_state, tab_id, target);
                return false;
            }
            if !nav_scheme_allowed(&url) {
                startup_log(&format!("navigation blocked (scheme/app-origin): {url}"));
                return false;
            }
            if url == NEW_TAB_URL {
                let native = {
                    let inner = nav_state.inner.lock().unwrap();
                    native_chrome_active(&nav_state, &inner)
                };
                if native {
                    // about:blank is the NTP in native mode.
                    transition_tab_async(&nav_app, &nav_state, tab_id, url);
                    return false;
                }
            }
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
            let (is_active, changed) = {
                let mut inner = nav_state.inner.lock().unwrap();
                let mut changed = false;
                if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                    if url != NEW_TAB_URL && tab.url != url {
                        tab.url = url;
                        changed = true;
                    }
                    if !tab.loading {
                        tab.loading = true;
                        changed = true;
                    }
                }
                (inner.active_id == tab_id, changed)
            };
            // Bookmarks-bar mode depends on the active URL; region
            // cache in layout() makes repeat calls flicker-free.
            if is_active {
                layout(&nav_app, &nav_state);
            }
            if changed {
                emit_state(&nav_app, &nav_state);
            }
            true
        })
        .on_permission_request(move |_webview, kind| {
            // Synchronous handler: remembered rules answer immediately.
            // Unknown requests are denied for now and prompt (native
            // menu, or chrome strip in fallback); "Allow always"
            // remembers the rule and reloads so the site re-asks and
            // gets the grant. Never silently allow. Local pages get
            // no permissions at all.
            if local_mode {
                return PermissionResponse::Deny;
            }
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
            // "Allow once" from the native permission menu.
            {
                let mut inner = perm_state.inner.lock().unwrap();
                if inner
                    .native_permission_once
                    .remove(&(host.clone(), kind_str.to_string()))
                {
                    return PermissionResponse::Allow;
                }
            }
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
                    let native = {
                        let inner = perm_state.inner.lock().unwrap();
                        native_chrome_active(&perm_state, &inner)
                    };
                    if native {
                        native_permission_prompt(
                            &perm_app,
                            &perm_state,
                            host,
                            kind_str.to_string(),
                            tab_id,
                        );
                    } else {
                        let _ = perm_app.emit(
                            "vayuna://permission-request",
                            serde_json::json!({
                                "host": host,
                                "kind": kind_str,
                                "tabId": tab_id,
                            }),
                        );
                    }
                    PermissionResponse::Deny
                }
            }
        })
        .on_document_title_changed(move |_webview, title| {
            if local_mode {
                return; // tab title stays the route title
            }
            // Dedupe: SPA/3D sites can fire title changes rapidly
            // (even unchanged); each one used to cost a session DB
            // write + full snapshot emit + chrome re-render.
            let changed = {
                let mut inner = title_state.inner.lock().unwrap();
                match inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                    Some(tab) if !title.is_empty() && tab.title != title => {
                        tab.title = title.clone();
                        true
                    }
                    _ => false,
                }
            };
            if !changed {
                return;
            }
            if title_state.app_mode {
                if let Some(window) = title_app.get_window("main") {
                    let _ = window.set_title(&title);
                }
            }
            persist_session_throttled(&title_state);
            emit_state(&title_app, &title_state);
        })
        .on_page_load(move |webview, payload| {
            let url = payload.url().to_string();
            if local_mode {
                // No history / zoom / scroll-restore / adblock
                // cosmetic injection for local pages; logical tab
                // URL (vayuna://… / about:blank) never overwritten
                // by the internal.html app URL.
                {
                    let mut inner = load_state.inner.lock().unwrap();
                    if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                        match payload.event() {
                            PageLoadEvent::Started => tab.loading = true,
                            PageLoadEvent::Finished => {
                                tab.loading = false;
                                tab.crashed = false;
                            }
                        }
                    }
                }
                emit_state(&load_app, &load_state);
                return;
            }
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
                            tab.crashed = false;
                            if tab
                                .last_crash_reload
                                .map(|t| t.elapsed() > Duration::from_secs(60))
                                .unwrap_or(true)
                            {
                                tab.crash_reloads = 0;
                            }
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
                    persist_session_throttled(&load_state);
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
                    if is_dangerous_download(&suggested)
                        && !confirm_dangerous_download(&suggested)
                    {
                        return false;
                    }
                    let dl_dir = resolved_downloads_dir(&dl_state);
                    let _ = std::fs::create_dir_all(&dl_dir);
                    let ask = dl_state
                        .inner
                        .lock()
                        .unwrap()
                        .settings
                        .ask_download_location;
                    let path = if ask {
                        match ask_save_path(&dl_app, &dl_dir, &suggested) {
                            Some(p) => p,
                            None => return false, // user cancelled
                        }
                    } else {
                        unique_download_path(&dl_dir, &suggested)
                    };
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
                    if success && !was_cancelled {
                        if let Some(p) = &path {
                            write_motw(p, &url.to_string());
                        }
                    }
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
            let url = match local_app_route(&url.to_string()) {
                Some(Some("newtab")) => NEW_TAB_URL.to_string(),
                Some(Some(route)) => format!("vayuna://{route}"),
                Some(None) => return tauri::webview::NewWindowResponse::Deny,
                None => url.to_string(),
            };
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
                let (group_id, activate) = {
                    let mut inner = state.inner.lock().unwrap();
                    let group_id = inner
                        .tabs
                        .iter()
                        .find(|t| t.id == tab_id)
                        .and_then(|t| t.group_id);
                    let now = Instant::now();
                    let times = inner.popup_burst.entry(tab_id).or_default();
                    times.retain(|t| now.duration_since(*t) < Duration::from_secs(5));
                    times.push(now);
                    // Burst = likely script popup spam: background.
                    (group_id, times.len() <= 3)
                };
                if !activate {
                    show_notice(
                        &app,
                        &state,
                        "Popups opened in background",
                        "This page opened several windows quickly, so extra tabs were kept in the background.",
                    );
                }
                let _ = new_tab_grouped(&app, &state, Some(url), activate, group_id);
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
        // Local tabs have no scroll-restore (route pages manage
        // their own scroll; NTP has none).
        if inner
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| is_local_tab_url(&t.url))
            .unwrap_or(false)
        {
            None
        } else {
            tab_label(&inner, tab_id)
        }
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
    // Tab switch dismisses native editing surfaces synchronously so
    // no stale EDIT/suggestions paint over the incoming tab.
    {
        let inner = state.inner.lock().unwrap();
        if inner.active_id != tab_id && native_chrome_active(state, &inner) {
            drop(inner);
            native_close_edit(app, state);
            native_close_suggestions(state);
        }
    }
    let (previous_id, needs_create, url, label, replaced_pane, stale_label) = {
        let mut inner = state.inner.lock().unwrap();
        if !inner.tabs.iter().any(|t| t.id == tab_id) {
            return Err("tab not found".into());
        }
        let previous_id = inner.active_id;
        let native = native_chrome_active(state, &inner);
        // Split view: activating a tab outside the pair replaces the
        // focused pane; the replaced tab is hidden+trimmed below.
        // Internal pages cannot split in fallback (no webview); in
        // native mode they are real webviews and split normally.
        let mut replaced_pane = None;
        let activating_local = inner
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| is_local_tab_url(&t.url))
            .unwrap_or(false);
        if activating_local && !native {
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
        // Native mode: every tab gets a webview — internal/NTP tabs
        // an internal-* local-page webview, web tabs tab-*. Fallback:
        // internal/panel routes render in the chrome overlay with no
        // webview; about:blank keeps its historical tab webview.
        let local = is_local_tab_url(&tab.url);
        let want_internal_label = native && local;
        // Mode switch (e.g. vertical toggled) can strand a webview of
        // the wrong type; close it and recreate with the right label
        // (capability safety: local pages only in internal-*).
        let mut stale_label = None;
        if let Some(existing) = &tab.label {
            let is_internal_label = existing.starts_with("internal-");
            if is_internal_label != want_internal_label
                && (native || internal_route(&tab.url).is_some())
            {
                stale_label = tab.label.take();
            }
        }
        let needs_create = tab.label.is_none()
            && (native || internal_route(&tab.url).is_none());
        if needs_create {
            tab.label = Some(if want_internal_label {
                format!("internal-{}-{}", tab_id, serial)
            } else {
                format!("tab-{}-{}", tab_id, serial)
            });
            tab.pending_scroll = !local;
        }
        let label = tab.label.clone().unwrap_or_default();
        let url = tab.url.clone();
        tab.state = TabState::Live;
        (previous_id, needs_create, url, label, replaced_pane, stale_label)
    };
    if let Some(stale) = stale_label {
        if let Some(wv) = app.get_webview(&stale) {
            let _ = wv.close();
        }
    }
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
    // Raise the strip that actually paints: native strip in native
    // mode (synchronous repaint, no stale-region flash), chrome
    // webview in fallback. Emit after layout so strip + snapshot
    // agree in the same frame.
    {
        let inner = state.inner.lock().unwrap();
        if native_chrome_active(state, &inner) {
            drop(inner);
            raise_native(state);
            native_chrome_repaint_sync(state);
            if !label.is_empty() {
                if let Some(webview) = app.get_webview(&label) {
                    let _ = webview.set_focus();
                }
            }
        } else {
            drop(inner);
            raise_chrome(state);
        }
    }
    enforce_lru(app, state);
    // Tab switch is a hot path: session persist is DELETE + N
    // INSERTs, so throttle it (close/new-tab/close-window persist
    // immediately; worst case a crash restores the previous active
    // tab, never loses tabs).
    persist_session_throttled(state);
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
    // One tab per internal/panel route (chrome://settings behaviour,
    // session-restore dedupe preserved): focus the existing tab.
    if internal_route(&url).is_some() {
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
        let title = if let Some(t) = internal_title(&url) {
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
            crashed: false,
            crash_reloads: 0,
            last_crash_reload: None,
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
    // Flash fix, part 1: dismiss native menu + EDIT + suggestions
    // synchronously, before anything else paints. In fallback, clear
    // the region/layout caches so no stale shaped region survives.
    {
        let inner = state.inner.lock().unwrap();
        if native_chrome_active(state, &inner) {
            drop(inner);
            native_close_menu(state);
            native_close_edit(app, state);
            native_close_suggestions(state);
        } else {
            drop(inner);
            let mut inner = state.inner.lock().unwrap();
            inner.last_region = None;
            inner.last_layout_key = None;
        }
    }
    // Closing the HTML5-fullscreen tab: leave window fullscreen
    // (unless browser fullscreen was on before the video).
    {
        let restore = {
            let mut inner = state.inner.lock().unwrap();
            if inner.html_fullscreen_tab == Some(tab_id) {
                inner.html_fullscreen_tab = None;
                inner.last_layout_key = None;
                Some(inner.fullscreen_before_html)
            } else {
                None
            }
        };
        if let Some(restore) = restore {
            if let Some(window) = app.get_window("main") {
                let _ = window.set_fullscreen(restore);
            }
        }
    }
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
    // Flash fix, part 2: activate (create/show/layout/repaint) the
    // next tab BEFORE closing the old webview, so the content area
    // never shows a blank/stale frame between close and show. The
    // old webview is closed only once the next tab is on screen.
    let mut result = Ok(());
    if was_active {
        result = match next_active {
            Some(id) => activate_tab_internal(app, state, id),
            None => {
                // Closing the last tab opens a fresh new-tab page.
                new_tab_internal(app, state, None, true).map(|_| ())
            }
        };
    }
    if let Some(label) = label {
        if let Some(webview) = app.get_webview(&label) {
            let _ = webview.close();
        }
    }
    if was_active {
        // Layout + synchronous native repaint after the old webview
        // is gone, then emit (activate already emitted once with the
        // correct tab set; this final emit carries the settled state).
        layout(app, state);
        let inner = state.inner.lock().unwrap();
        if native_chrome_active(state, &inner) {
            drop(inner);
            raise_native(state);
            native_chrome_repaint_sync(state);
        } else {
            drop(inner);
            raise_chrome(state);
        }
        persist_session(state);
        emit_state(app, state);
    } else {
        layout(app, state);
        persist_session(state);
        emit_state(app, state);
    }
    result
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
        // LRU cap also enforced here: activate_tab_internal enforces on
        // tab switch, but a lowered max_loaded_tabs setting (or tabs
        // loaded before a settings change) would otherwise linger
        // until the next switch/discard timer.
        enforce_lru(&app, &state);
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
    startup_log(&format!("extension error ({ext_id:?}): {msg}"));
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
    emit_to_ui(app, state, "vayuna://extension-error", msg.clone());
    // Native mode has no chrome listener for the event above.
    let native = {
        let inner = state.inner.lock().unwrap();
        native_chrome_active(state, &inner)
    };
    if native {
        show_notice(app, state, "Extension error", &msg);
    }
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

/// Join a manifest-supplied relative path under `dir`, rejecting
/// absolute/UNC/drive/traversal paths (dir.join with an absolute
/// rel replaces the prefix — arbitrary local/UNC read).
fn safe_join(dir: &std::path::Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.trim().replace('\\', "/");
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains(':')
        || rel.split('/').any(|part| part == ".." || part.is_empty())
    {
        return None;
    }
    let mut out = dir.to_path_buf();
    for part in rel.split('/') {
        out.push(part);
    }
    Some(out)
}

/// Manifest-relative page path is safe to embed in a
/// chrome-extension:// URL / file fallback.
fn safe_manifest_rel(rel: &str) -> Option<String> {
    let rel = rel.trim().trim_start_matches('/').replace('\\', "/");
    if rel.is_empty()
        || rel.contains(':')
        || rel.split('/').any(|part| part == ".." || part.is_empty())
    {
        return None;
    }
    Some(rel)
}

/// action.default_popup (MV3) / browser_action / page_action (MV2).
fn manifest_popup_path(manifest: &serde_json::Value) -> Option<String> {
    for key in ["action", "browser_action", "page_action"] {
        if let Some(p) = manifest
            .get(key)
            .and_then(|a| a.get("default_popup"))
            .and_then(|v| v.as_str())
        {
            if let Some(p) = safe_manifest_rel(p) {
                return Some(p);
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
    safe_manifest_rel(p)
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

/// Manifest icon file path: action.default_icon, then
/// browser_action, then icons; size closest to 32px. No traversal
/// outside the extension folder.
fn manifest_icon_path(
    dir: &std::path::Path,
    manifest: &serde_json::Value,
) -> Option<PathBuf> {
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
    safe_join(dir, &rel)
}

/// Manifest icon as a data URL for the web toolbar/dropdown.
/// Capped at 64 KiB so list_extensions stays light; None = letter tile.
fn manifest_icon_data_url(
    dir: &std::path::Path,
    manifest: &serde_json::Value,
) -> Option<String> {
    let path = manifest_icon_path(dir, manifest)?;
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

/// Decoded manifest icon for native menus/strip (cached per
/// extension id; None negative-cached = puzzle glyph). Same WIC
/// decoder as favicons, so PNG/ICO/JPEG work; SVG icons fall back
/// to the puzzle glyph (WIC has no SVG codec).
fn extension_icon_pixels(
    state: &AppState,
    ext: &ExtensionInfo,
) -> Option<std::sync::Arc<native_chrome::FaviconPixels>> {
    if let Some(entry) = state.ext_icon_cache.lock().unwrap().get(&ext.id) {
        return entry.clone();
    }
    let pixels = (|| {
        let dir = PathBuf::from(&ext.path);
        let manifest = read_manifest_json(&dir)?;
        let path = manifest_icon_path(&dir, &manifest)?;
        let bytes = std::fs::read(&path).ok()?;
        if bytes.is_empty() || bytes.len() > 512 * 1024 {
            return None;
        }
        decode_favicon_bytes(&bytes)
    })();
    state
        .ext_icon_cache
        .lock()
        .unwrap()
        .insert(ext.id.clone(), pixels.clone());
    pixels
}

/// Refresh the native strip's pinned-extension cache from the DB.
/// Called at startup and every extension mutation (install /
/// enable / pin / remove); paint only clones the cache.
fn refresh_pinned_extensions(state: &AppState) {
    let extensions = {
        let conn = state.db.lock().unwrap();
        load_extensions(&conn)
    };
    let pinned: Vec<native_chrome::PinnedExtension> = extensions
        .iter()
        .filter(|e| e.pinned)
        .map(|e| native_chrome::PinnedExtension {
            id: e.id.clone(),
            name: e.name.clone(),
            enabled: e.enabled,
            icon: extension_icon_pixels(state, e),
        })
        .collect();
    *state.pinned_ext_cache.lock().unwrap() = pinned;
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
            if loc.contains(['/', '\\', ':']) || loc.contains("..") {
                continue;
            }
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
    if std::fs::metadata(src).map(|m| m.len()).unwrap_or(0) > 64 * 1024 * 1024 {
        return Err("archive larger than 64 MB".into());
    }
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
            // Header size can lie: bound the actual copy too.
            let remaining = 200 * 1024 * 1024u64 - total.min(200 * 1024 * 1024);
            let copied = std::io::copy(
                &mut std::io::Read::take(&mut file, remaining + 1),
                &mut writer,
            )
            .map_err(|e| e.to_string())?;
            if copied > remaining {
                return Err("archive expands beyond 200 MB".into());
            }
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
        // Explicit (re)install clears any removal tombstone for this
        // extension — the only way back from a removal.
        let runtime_id = chromium_extension_id(&dest);
        let _ = conn.execute(
            "DELETE FROM removed_extensions WHERE our_id=?1 OR runtime_id=?2",
            params![id, runtime_id],
        );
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
    set_extension_enabled_internal(app, state.inner().clone(), id, enabled)
}

fn set_extension_enabled_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    remove_extension_internal(app, state.inner().clone(), id)
}

fn remove_extension_internal(
    app: AppHandle,
    state: Arc<AppState>,
    id: String,
) -> Result<(), String> {
    let path = {
        let conn = state.db.lock().unwrap();
        let (path, name) = conn
            .query_row(
                "SELECT path, name FROM extensions WHERE id=?1",
                params![id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .map_err(|_| "extension not found".to_string())?;
        // Tombstone first: even if the app closes before profile
        // removal / folder deletion finish, the next sync in ANY
        // WebView2 user-data folder removes it and never re-adds it.
        let runtime_id = chromium_extension_id(std::path::Path::new(&path));
        conn.execute(
            "INSERT INTO removed_extensions(our_id,runtime_id,name,removed_at)
             VALUES(?1,?2,?3,?4)
             ON CONFLICT(our_id) DO UPDATE SET runtime_id=?2, name=?3, removed_at=?4",
            params![id, runtime_id, name, now_secs()],
        )
        .map_err(|e| e.to_string())?;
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
    // Profile removal happens in sync (tombstoned extension). Delete
    // the stored folder now, and retry shortly in case the profile
    // still holds files open; cleanup_removed_extension_folders on
    // the next sync covers an app close in between.
    state.ext_icon_cache.lock().unwrap().remove(&id);
    sync_extensions(&app, &state);
    let _ = std::fs::remove_dir_all(&path);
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
    set_extension_pinned_internal(&state, id, pinned)
}

fn set_extension_pinned_internal(
    state: &AppState,
    id: String,
    pinned: bool,
) -> Result<(), String> {
    {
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
    }
    refresh_pinned_extensions(state);
    Ok(())
}

fn find_extension(state: &AppState, id: &str) -> Result<ExtensionInfo, String> {
    let conn = state.db.lock().unwrap();
    load_extensions_inner(&conn, true)
        .into_iter()
        .find(|e| e.id == id)
        .ok_or_else(|| "extension not found".to_string())
}

/// Esc inside the popup closes it (via the chrome shortcut handler,
/// which closes the popup before anything else). Windows COM hook,
/// same pattern as content webviews.
#[cfg(windows)]
fn hook_ext_popup_com(app: &AppHandle, state: &Arc<AppState>, webview: &tauri::Webview) {
    let app = app.clone();
    let state = state.clone();
    let _ = webview.with_webview(move |w| unsafe {
        use webview2_com::Microsoft::Web::WebView2::Win32::*;
        use webview2_com::AcceleratorKeyPressedEventHandler;
        let handler = AcceleratorKeyPressedEventHandler::create(Box::new(guarded_cb("accelerator-key", 
            move |_sender, args: Option<ICoreWebView2AcceleratorKeyPressedEventArgs>| {
                if let Some(args) = args {
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN;
                    let _ = args.KeyEventKind(&mut kind);
                    if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN {
                        let mut vk = 0u32;
                        let _ = args.VirtualKey(&mut vk);
                        if vk == 0x1B {
                            let _ = args.SetHandled(true);
                            let native = {
                                let inner = state.inner.lock().unwrap();
                                native_chrome_active(&state, &inner)
                            };
                            if native {
                                native_shortcut_action(&app, &state, "esc");
                            } else {
                                let _ = app.emit_to(CHROME_LABEL, "vayuna://shortcut", "esc");
                            }
                        }
                    }
                }
                Ok(())
            },
        )));
        let mut token: i64 = 0;
        let _ = w
            .controller()
            .add_AcceleratorKeyPressed(&handler, &mut token);
    });
}
#[cfg(not(windows))]
fn hook_ext_popup_com(_app: &AppHandle, _state: &Arc<AppState>, _webview: &tauri::Webview) {}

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
    open_extension_popup_internal(app, state.inner().clone(), id, x)
}

fn open_extension_popup_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    let nav_state = state.clone();
    let nav_runtime = runtime_id.clone();
    let nav_file_prefix = url::Url::from_directory_path(&dir)
        .map(|u| u.to_string())
        .unwrap_or_default();
    let win_app = app.clone();
    let win_state = state.clone();
    let mut builder = WebviewBuilder::new(&label, WebviewUrl::External(parsed))
        .additional_browser_args(&state.args.lock().unwrap().clone())
        .browser_extensions_enabled(true)
        .focused(true);
    builder = builder.data_directory(state.webview_data_dir.lock().unwrap().clone());
    let builder = builder
        .on_navigation(move |url| {
            let url = url.to_string();
            // The extension's own pages stay in the popup; web links
            // open as tabs and close the popup (Chrome behaviour).
            if url.starts_with(&format!("chrome-extension://{nav_runtime}/"))
                || url == "about:blank"
                || (!nav_file_prefix.is_empty() && url.starts_with(&nav_file_prefix))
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
            if !nav_scheme_allowed(&url) {
                return tauri::webview::NewWindowResponse::Deny;
            }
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
    hook_ext_popup_com(&app, &state, &webview);
    // Remember the popup HWND so layout() can raise it above chrome.
    #[cfg(windows)]
    {
        let state_hwnd = state.clone();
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
        let state = state.clone();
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
                    show_notice(
                        &app,
                        &state,
                        &format!("{ext_name} popup"),
                        "Opened from its file on disk — WebView2 would not load the extension page, so extension APIs (chrome.*) will not work in this popup.",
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
    open_extension_page_internal(app, state.inner().clone(), id, page)
}

fn open_extension_page_internal(
    app: AppHandle,
    state: Arc<AppState>,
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

/// What profile sync should do with one extension. Pure decision fn
/// so the resurrection rules are unit-testable:
/// - Edge/WebView2 built-ins: never touch.
/// - Removed (tombstoned) or unknown to the registry: remove from
///   the WebView2 profile — this is what makes removals stick across
///   restart/rebuild/reinstall even when the profile folder is a
///   different one than the session that removed it (dev vs release
///   vs installed vs safe-fallback folders all converge here).
/// - Known: match Enable() to the registry flag (disabled stays
///   disabled; a disabled extension missing from the profile is
///   never re-added).
/// - Add: only enabled, registered, non-tombstoned, missing ones.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExtensionSyncAction {
    Leave,
    RemoveFromProfile,
    SetEnabled(bool),
    AddToProfile,
}

fn extension_sync_action(
    is_builtin: bool,
    tombstoned: bool,
    registry_enabled: Option<bool>,
    in_profile: bool,
) -> ExtensionSyncAction {
    if is_builtin {
        return ExtensionSyncAction::Leave;
    }
    if tombstoned {
        return if in_profile {
            ExtensionSyncAction::RemoveFromProfile
        } else {
            ExtensionSyncAction::Leave
        };
    }
    match registry_enabled {
        None => {
            if in_profile {
                ExtensionSyncAction::RemoveFromProfile
            } else {
                ExtensionSyncAction::Leave
            }
        }
        Some(enabled) => {
            if in_profile {
                ExtensionSyncAction::SetEnabled(enabled)
            } else if enabled {
                ExtensionSyncAction::AddToProfile
            } else {
                ExtensionSyncAction::Leave
            }
        }
    }
}

/// (our_id, runtime_id) pairs the user explicitly removed. The
/// tombstone outlives the registry row + stored folder so nothing —
/// profile leftovers, a restored registry, a different WebView2
/// user-data folder — can resurrect a removed extension. Installing
/// the same extension again clears its tombstone (explicit choice).
fn load_removed_extensions(conn: &Connection) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT our_id, runtime_id FROM removed_extensions")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

/// Delete stored folders of tombstoned extensions. Runs on every
/// sync (a stat per tombstone): covers the app-closed-before-the-
/// delayed-delete case that used to leave the folder behind.
fn cleanup_removed_extension_folders(state: &Arc<AppState>) {
    let removed = {
        let conn = state.db.lock().unwrap();
        load_removed_extensions(&conn)
    };
    for (our_id, _) in removed {
        // our_id is our own slug-hash; never let a tombstone row
        // point outside the extensions store.
        if our_id.contains('/') || our_id.contains('\\') || our_id.contains("..") {
            continue;
        }
        let dir = extensions_dir(state).join(&our_id);
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}


/// Any live webview sharing the profile user-data folder, for
/// profile-level COM work (extension sync, browsing-data clear,
/// cookie clear, process list) that used to go through the chrome
/// webview. Native mode has no chrome webview, so: chrome (fallback)
/// -> active tab -> any loaded tab -> side panel -> bootstrap.
fn profile_webview(app: &AppHandle, state: &AppState) -> Option<tauri::Webview> {
    if let Some(chrome) = app.get_webview(CHROME_LABEL) {
        return Some(chrome);
    }
    let labels: Vec<String> = {
        let inner = state.inner.lock().unwrap();
        let mut labels = Vec::new();
        if let Some(label) = tab_label(&inner, inner.active_id) {
            labels.push(label);
        }
        for tab in &inner.tabs {
            if let Some(label) = &tab.label {
                if !labels.contains(label) {
                    labels.push(label.clone());
                }
            }
        }
        labels.push(SIDEPANEL_LABEL.to_string());
        if let Some(label) = &inner.bootstrap_label {
            labels.push(label.clone());
        }
        labels
    };
    labels.iter().find_map(|label| app.get_webview(label))
}

/// Hidden 1x1 internal-page webview used to bootstrap the WebView2
/// profile (extension sync + args/folder retry ladder) when no
/// chrome webview exists. Label bootstrap-* deliberately has no IPC
/// capability; it only needs to exist in the profile. Closed shortly
/// after sync dispatch (see schedule_bootstrap_close), so it costs a
/// renderer only transiently at startup.
fn create_bootstrap_webview(
    app: &AppHandle,
    state: &Arc<AppState>,
    args: &str,
    dir: &PathBuf,
) -> Result<tauri::Webview, String> {
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let label = {
        let mut inner = state.inner.lock().unwrap();
        inner.serial += 1;
        format!("bootstrap-{}", inner.serial)
    };
    let builder = WebviewBuilder::new(
        &label,
        WebviewUrl::App("internal.html#newtab".into()),
    )
    .additional_browser_args(args)
    .data_directory(dir.clone())
    .browser_extensions_enabled(true)
    .on_navigation(|url| app_page_allowed(&url.to_string(), "/internal.html"))
    .focused(false);
    let on_main = state
        .main_thread
        .lock()
        .unwrap()
        .map(|id| id == std::thread::current().id())
        .unwrap_or(false);
    let webview = if on_main {
        window
            .add_child(
                builder,
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(1.0, 1.0),
            )
            .map_err(|e| e.to_string())?
    } else {
        let (tx, rx) = std::sync::mpsc::channel();
        app.run_on_main_thread(move || {
            let result = window
                .add_child(
                    builder,
                    LogicalPosition::new(0.0, 0.0),
                    LogicalSize::new(1.0, 1.0),
                )
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        })
        .map_err(|e| e.to_string())?;
        rx.recv_timeout(Duration::from_secs(15))
            .map_err(|_| "bootstrap webview creation timed out".to_string())??
    };
    let _ = webview.hide();
    com_set_visible(&webview, false);
    state.inner.lock().unwrap().bootstrap_label = Some(label.clone());
    startup_log(&format!(
        "bootstrap webview created ({label}, hidden internal.html#newtab, extension sync)"
    ));
    Ok(webview)
}

fn schedule_bootstrap_close(app: &AppHandle, state: &Arc<AppState>, delay: Duration) {
    let label = state.inner.lock().unwrap().bootstrap_label.clone();
    let Some(label) = label else { return };
    let app = app.clone();
    let state = state.clone();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let still = {
            let mut inner = state.inner.lock().unwrap();
            if inner.bootstrap_label.as_deref() == Some(label.as_str()) {
                inner.bootstrap_label = None;
                true
            } else {
                false
            }
        };
        if still {
            if let Some(webview) = app.get_webview(&label) {
                let _ = webview.close();
            }
            startup_log(&format!("bootstrap webview closed ({label})"));
        }
    });
}

/// Create the chrome webview on demand (vertical tabs toggled on
/// during a native session: documented web-chrome fallback). Startup
/// fallback creation keeps its retry ladder in setup(); this live
/// path uses the session's already-proven args + folder.
fn ensure_chrome_webview(app: &AppHandle, state: &Arc<AppState>) -> Result<(), String> {
    if app.get_webview(CHROME_LABEL).is_some() {
        return Ok(());
    }
    let window = app
        .get_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let (width, base) = {
        let inner = state.inner.lock().unwrap();
        let size = window.inner_size().map_err(|e| e.to_string())?;
        let scale = window.scale_factor().unwrap_or(1.0);
        (
            size.width as f64 / scale,
            chrome_base_height(
                &inner.settings,
                !inner.bookmarks.is_empty(),
                active_url_of(&inner).as_deref(),
                state.app_mode,
            ),
        )
    };
    let builder = WebviewBuilder::new(CHROME_LABEL, WebviewUrl::App("index.html".into()))
        .additional_browser_args(&state.args.lock().unwrap().clone())
        .data_directory(state.webview_data_dir.lock().unwrap().clone())
        .browser_extensions_enabled(true)
        .on_navigation(|url| app_page_allowed(&url.to_string(), "/index.html"))
        .focused(false);
    let on_main = state
        .main_thread
        .lock()
        .unwrap()
        .map(|id| id == std::thread::current().id())
        .unwrap_or(false);
    let chrome = if on_main {
        window
            .add_child(
                builder,
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(width, base),
            )
            .map_err(|e| e.to_string())?
    } else {
        let (tx, rx) = std::sync::mpsc::channel();
        app.run_on_main_thread(move || {
            let result = window
                .add_child(
                    builder,
                    LogicalPosition::new(0.0, 0.0),
                    LogicalSize::new(width, base),
                )
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        })
        .map_err(|e| e.to_string())?;
        rx.recv_timeout(Duration::from_secs(15))
            .map_err(|_| "chrome webview creation timed out".to_string())??
    };
    hook_process_failed_com(app, state, &chrome, None);
    #[cfg(windows)]
    {
        let state_hwnd = state.clone();
        let app_layout = app.clone();
        let state_layout = state.clone();
        let _ = chrome.with_webview(move |w| unsafe {
            let mut hwnd = windows::Win32::Foundation::HWND::default();
            if w.controller()
                .ParentWindow(&mut hwnd as *mut _ as *mut _)
                .is_ok()
            {
                state_hwnd.inner.lock().unwrap().chrome_hwnd = hwnd.0 as isize;
                layout(&app_layout, &state_layout);
            }
        });
    }
    {
        let mut inner = state.inner.lock().unwrap();
        inner.last_layout_key = None;
        inner.last_region = None;
    }
    startup_log("chrome webview created on demand (vertical-tabs fallback)");
    layout(app, state);
    Ok(())
}

/// Mirror the SQLite extension list onto the WebView2 profile, via
/// any profile webview (chrome in fallback; active/internal tab in
/// native mode). With no webview at all (native startup before the
/// first tab), bootstrap a hidden internal webview, sync through it,
/// then close it after a delay. Sync must still run BEFORE the first
/// content navigation at startup: AddBrowserExtension cancels
/// in-flight navigations profile-wide.
fn sync_extensions(app: &AppHandle, state: &Arc<AppState>) {
    // Every install/enable/remove funnels through here: keep the
    // native strip's pinned icons truthful.
    refresh_pinned_extensions(state);
    cleanup_removed_extension_folders(state);
    if let Some(webview) = profile_webview(app, state) {
        com_sync_extensions(app, state, &webview);
        return;
    }
    let args = state.args.lock().unwrap().clone();
    let dir = state.webview_data_dir.lock().unwrap().clone();
    match create_bootstrap_webview(app, state, &args, &dir) {
        Ok(webview) => {
            com_sync_extensions(app, state, &webview);
            startup_log("extension sync dispatched via bootstrap webview");
            schedule_bootstrap_close(app, state, Duration::from_secs(4));
        }
        Err(e) => {
            startup_log(&format!(
                "extension sync skipped: bootstrap webview failed: {e}"
            ));
        }
    }
}

#[cfg(windows)]
fn com_sync_extensions(app: &AppHandle, state: &Arc<AppState>, webview: &tauri::Webview) {
    // (runtime id, our id, folder, enabled). Tombstoned rows (a
    // registry restored from backup, say) are dropped from the
    // registry here and never reach the add path.
    let (known, tombstoned_runtime_ids): (
        Vec<(String, String, PathBuf, bool)>,
        HashSet<String>,
    ) = {
        let conn = state.db.lock().unwrap();
        let removed = load_removed_extensions(&conn);
        let removed_ours: HashSet<&str> =
            removed.iter().map(|(o, _)| o.as_str()).collect();
        let removed_runtimes: HashSet<String> = removed
            .iter()
            .map(|(_, r)| r.clone())
            .filter(|r| !r.is_empty())
            .collect();
        let mut known = Vec::new();
        for e in load_extensions_inner(&conn, false) {
            let dir = PathBuf::from(&e.path);
            let runtime_id = chromium_extension_id(&dir);
            if removed_ours.contains(e.id.as_str())
                || removed_runtimes.contains(&runtime_id)
            {
                let _ = conn.execute(
                    "DELETE FROM extensions WHERE id=?1",
                    params![e.id],
                );
                startup_log(&format!(
                    "extension {} is tombstoned (removed by user); dropping registry row, not re-adding",
                    e.id
                ));
                continue;
            }
            known.push((runtime_id, e.id, dir, e.enabled));
        }
        (known, removed_runtimes)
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
                    let known_entry = known.iter().find(|(r, _, _, _)| *r == rid);
                    let action = extension_sync_action(
                        EDGE_BUILTINS.contains(&rid.as_str()),
                        tombstoned_runtime_ids.contains(&rid),
                        known_entry.map(|(_, _, _, enabled)| *enabled),
                        true,
                    );
                    match (action, known_entry) {
                        (ExtensionSyncAction::SetEnabled(_), Some((_, our_id, _, enabled))) => {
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
                        (ExtensionSyncAction::RemoveFromProfile, _) => {
                            // Unknown to our list or tombstoned
                            // (removed by the user): remove from the
                            // profile so it cannot resurrect.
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
                        _ => {}
                    }
                }
                // Add enabled extensions missing from the profile.
                for (rid, our_id, dir, enabled) in &known {
                    if extension_sync_action(
                        false,
                        tombstoned_runtime_ids.contains(rid),
                        Some(*enabled),
                        found.iter().any(|f| f == rid),
                    ) != ExtensionSyncAction::AddToProfile
                    {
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
        args: state.args.lock().unwrap().clone(),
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
    reopen_closed_tab_internal(app, state.inner().clone())
}

fn reopen_closed_tab_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    toggle_pin_internal(app, state.inner().clone(), id)
}

fn toggle_pin_internal(app: AppHandle, state: Arc<AppState>, id: u64) {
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
    navigate_active_internal(&app, &state.inner().clone(), &input)
}

/// Omnibox navigation for the active tab (normalize_input incl.
/// !bangs and vayuna:// routes, then transition). Native omnibox
/// EDIT, bookmark clicks and menus call this directly.
fn navigate_active_internal(
    app: &AppHandle,
    state: &Arc<AppState>,
    input: &str,
) -> Result<String, String> {
    let (engine, custom_search, active_id) = {
        let inner = state.inner.lock().unwrap();
        (
            inner.settings.search_engine.clone(),
            inner.settings.custom_search_url.clone(),
            inner.active_id,
        )
    };
    let url = normalize_input(input, &engine, &custom_search);
    // One tab per internal page: omnibox vayuna://settings focuses
    // the existing Settings tab instead of duplicating it.
    if internal_route(&url).is_some() {
        let existing = {
            let inner = state.inner.lock().unwrap();
            inner
                .tabs
                .iter()
                .find(|t| t.url == url && t.id != active_id)
                .map(|t| t.id)
        };
        if let Some(id) = existing {
            activate_tab_internal(app, state, id)?;
            return Ok(url);
        }
    }
    transition_tab_to_url(app, state, active_id, url.clone())?;
    Ok(url)
}

/// Transition from a navigation callback: never close/recreate the
/// webview synchronously inside its own on_navigation handler.
fn transition_tab_async(app: &AppHandle, state: &Arc<AppState>, tab_id: u64, url: String) {
    let app = app.clone();
    let state = state.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        if let Err(e) = transition_tab_to_url(&app, &state, tab_id, url) {
            startup_log(&format!("tab transition failed tab={tab_id}: {e}"));
        }
    });
}

/// Move one tab to a new logical URL, recreating its webview when the
/// local/external type changes (or the internal page changes):
///   native:   local (internal/NTP/panel) <-> external, and
///             internal page A -> B, close the old webview, clear
///             the label, activate creates internal-*/tab-*.
///             External -> external reuses the webview (history).
///   fallback: internal/panel routes have no webview (chrome
///             overlay); about:blank keeps its tab webview, exactly
///             as before. External -> external reuses the webview.
/// Background tabs that were loaded get a replacement webview built
/// hidden (split panes shown + laid out); cold tabs stay cold.
fn transition_tab_to_url(
    app: &AppHandle,
    state: &Arc<AppState>,
    tab_id: u64,
    url: String,
) -> Result<(), String> {
    let (old_label, was_active, native, recreate, in_split) = {
        let mut inner = state.inner.lock().unwrap();
        let native = native_chrome_active(state, &inner);
        let was_active = inner.active_id == tab_id;
        let in_split = inner
            .split
            .map(|(l, r)| l == tab_id || r == tab_id)
            .unwrap_or(false);
        let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return Err("tab not found".into());
        };
        let old_url = tab.url.clone();
        let old_label = tab.label.clone();
        let recreate = if native {
            is_local_tab_url(&url)
                || is_local_tab_url(&old_url)
                || old_label
                    .as_deref()
                    .map(|l| l.starts_with("internal-") != is_local_tab_url(&url))
                    .unwrap_or(false)
        } else {
            internal_route(&url).is_some() || internal_route(&old_url).is_some()
        };
        if was_active {
            // Navigating collapses any chrome overlay panel/
            // suggestions so a stuck overlay can never cover the
            // new page (fallback; native overlay is always 0).
            inner.overlay_height = 0.0;
            inner.overlay_x = None;
            inner.overlay_w = None;
            inner.last_layout_key = None;
            inner.last_region = None;
        }
        if !native && internal_route(&url).is_some() && in_split {
            inner.split = None;
        }
        let tab = inner.tabs.iter_mut().find(|t| t.id == tab_id).unwrap();
        tab.url = url.clone();
        tab.scroll_y = 0.0;
        tab.pending_scroll = false;
        tab.loading = false;
        if let Some(title) = internal_title(&url) {
            tab.title = title.to_string();
        } else if is_local_tab_url(&old_url) || tab.title == "New tab" {
            tab.title = host_of(&url).unwrap_or_else(|| url.clone());
        }
        if recreate {
            tab.label = None;
            tab.state = if was_active {
                TabState::Live
            } else {
                TabState::Cold
            };
        }
        (old_label, was_active, native, recreate, in_split)
    };
    if was_active {
        close_ext_popup(app, state);
        if native {
            native_close_menu(state);
            native_close_edit(app, state);
            native_close_suggestions(state);
        }
    }
    if recreate {
        if let Some(label) = &old_label {
            if let Some(webview) = app.get_webview(label) {
                let _ = webview.close();
            }
        }
        if was_active {
            // Activate creates the correct webview type (or, in
            // fallback internal, none — chrome overlay renders it).
            activate_tab_internal(app, state, tab_id)?;
        } else if old_label.is_some() && (native || internal_route(&url).is_none()) {
            // Loaded background tab: build the replacement hidden so
            // the navigation actually happens (split pane: shown).
            let label = {
                let mut inner = state.inner.lock().unwrap();
                inner.serial += 1;
                let serial = inner.serial;
                let label = if native && is_local_tab_url(&url) {
                    format!("internal-{tab_id}-{serial}")
                } else {
                    format!("tab-{tab_id}-{serial}")
                };
                if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.label = Some(label.clone());
                    tab.state = if in_split {
                        TabState::Live
                    } else {
                        TabState::Hidden
                    };
                }
                label
            };
            match build_tab_webview(app, state, tab_id, &label, &url) {
                Ok(webview) => {
                    if in_split {
                        com_set_visible(&webview, true);
                        let _ = webview.show();
                    } else {
                        com_set_memory_target(&webview, true);
                        com_set_visible(&webview, false);
                        let _ = webview.hide();
                    }
                }
                Err(e) => {
                    let mut inner = state.inner.lock().unwrap();
                    if let Some(tab) = inner.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tab.label = None;
                        tab.state = TabState::Cold;
                    }
                    return Err(e);
                }
            }
            layout(app, state);
            emit_state(app, state);
        } else {
            layout(app, state);
            emit_state(app, state);
        }
    } else if let Some(label) = old_label {
        if let Some(webview) = app.get_webview(&label) {
            let parsed: url::Url = url.parse().map_err(|e| format!("bad URL: {e}"))?;
            webview.navigate(parsed).map_err(|e| e.to_string())?;
        } else if was_active {
            activate_tab_internal(app, state, tab_id)?;
        }
        layout(app, state);
        emit_state(app, state);
    } else if was_active {
        activate_tab_internal(app, state, tab_id)?;
    } else {
        layout(app, state);
        emit_state(app, state);
    }
    persist_session(state);
    Ok(())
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
fn focus_chrome(app: AppHandle, state: State<'_, Arc<AppState>>) {
    // Internal-page frontend calls this for Ctrl+L: in native mode
    // that means the EDIT omnibox, not a chrome webview.
    let native = {
        let inner = state.inner.lock().unwrap();
        native_chrome_active(&state, &inner)
    };
    if native {
        native_omnibox_focus(&app, &state.inner().clone());
    } else if let Some(chrome) = app.get_webview(CHROME_LABEL) {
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
        let inner = state.inner.lock().unwrap();
        if native_chrome_active(&state, &inner) {
            // Native mode has no chrome overlay to reveal; internal
            // pages are tabs and menus are native popups. Ignore so
            // a stray frontend call cannot strand overlay state.
            return;
        }
    }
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
    toggle_bookmark_internal(app, state.inner().clone())
}

fn toggle_bookmark_internal(app: AppHandle, state: Arc<AppState>) -> bool {
    let (url, title) = {
        let inner = state.inner.lock().unwrap();
        match inner.tabs.iter().find(|t| t.id == inner.active_id) {
            Some(tab) => (tab.url.clone(), tab.title.clone()),
            None => return false,
        }
    };
    if url.starts_with("about:") || is_local_tab_url(&url) {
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
    remove_bookmark_internal(app, state.inner().clone(), id)
}

fn remove_bookmark_internal(app: AppHandle, state: Arc<AppState>, id: i64) {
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
    suggestions_internal(&state, query)
}

fn suggestions_internal(state: &AppState, query: String) -> Vec<Suggestion> {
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
    find_in_page_internal(app, state.inner().clone(), text, forward)
}

fn find_in_page_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    stop_find_internal(app, state.inner().clone())
}

fn stop_find_internal(app: AppHandle, state: Arc<AppState>) -> Result<(), String> {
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
    zoom_internal(app, state.inner().clone(), direction)
}

fn zoom_internal(app: AppHandle, state: Arc<AppState>, direction: i32) -> f64 {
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
    set_settings_internal(app, state.inner().clone(), settings)
}

fn set_settings_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    let new_vertical = settings.vertical_tabs;
    let (loaded, vertical_changed): (Vec<(String, Option<String>)>, bool) = {
        let mut inner = state.inner.lock().unwrap();
        let zoom_changed =
            (default_zoom_factor(&inner.settings) - new_default_zoom).abs()
                > f64::EPSILON;
        let vertical_changed = inner.settings.vertical_tabs != new_vertical;
        inner.settings = settings;
        let loaded = if !zoom_changed {
            Vec::new()
        } else {
            inner
                .tabs
                .iter()
                // Internal-page tabs keep 100% (not page zoom).
                .filter(|t| !is_local_tab_url(&t.url))
                .filter_map(|t| t.label.clone().map(|l| (l, host_of(&t.url))))
                .collect()
        };
        (loaded, vertical_changed)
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
    // Vertical tabs <-> native strip live toggle (documented
    // fallback: vertical tabs use the web chrome). Turning vertical
    // ON in a native session creates the chrome webview and drops
    // internal-* webviews (fallback renders internal pages in the
    // chrome overlay). Turning it OFF with a live native strip
    // closes the chrome webview again, restoring the no-UI-renderer
    // state without a restart. (Vertical at startup = web chrome
    // for the session; native returns next launch.)
    if vertical_changed && state.native_chrome && !state.app_mode {
        native_close_menu(&state);
        native_close_edit(&app, &state);
        if new_vertical {
            match ensure_chrome_webview(&app, &state) {
                Ok(()) => {
                    let labels: Vec<String> = {
                        let mut inner = state.inner.lock().unwrap();
                        inner.overlay_height = 0.0;
                        inner.last_layout_key = None;
                        inner.last_region = None;
                        let mut labels = Vec::new();
                        for tab in inner.tabs.iter_mut() {
                            if is_local_tab_url(&tab.url) {
                                if let Some(label) = tab.label.take() {
                                    labels.push(label);
                                }
                                tab.state = TabState::Cold;
                            }
                        }
                        labels
                    };
                    for label in labels {
                        if let Some(webview) = app.get_webview(&label) {
                            let _ = webview.close();
                        }
                    }
                }
                Err(e) => {
                    // No chrome, no strip would strand the user:
                    // revert to horizontal + native strip.
                    startup_log(&format!(
                        "vertical-tabs chrome creation failed, staying native: {e}"
                    ));
                    let settings = {
                        let mut inner = state.inner.lock().unwrap();
                        inner.settings.vertical_tabs = false;
                        inner.settings.clone()
                    };
                    let conn = state.db.lock().unwrap();
                    save_settings(&conn, &settings);
                }
            }
        } else {
            let strip_live = state.inner.lock().unwrap().native_hwnd != 0;
            if strip_live {
                if let Some(chrome) = app.get_webview(CHROME_LABEL) {
                    let _ = chrome.close();
                    startup_log("chrome webview closed (back to native strip)");
                }
                let mut inner = state.inner.lock().unwrap();
                inner.chrome_hwnd = 0;
                inner.overlay_height = 0.0;
                inner.last_layout_key = None;
                inner.last_region = None;
            }
        }
        let active_id = state.inner.lock().unwrap().active_id;
        let _ = activate_tab_internal(&app, &state, active_id);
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
    create_group_internal(app, state.inner().clone(), name, color, tab_id)
}

fn create_group_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    rename_group_internal(app, state.inner().clone(), id, name)
}

fn rename_group_internal(app: AppHandle, state: Arc<AppState>, id: u64, name: String) {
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
    set_group_color_internal(app, state.inner().clone(), id, color)
}

fn set_group_color_internal(app: AppHandle, state: Arc<AppState>, id: u64, color: String) {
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
    toggle_group_collapsed_internal(app, state.inner().clone(), id)
}

fn toggle_group_collapsed_internal(app: AppHandle, state: Arc<AppState>, id: u64) {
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
    assign_tab_group_internal(app, state.inner().clone(), tab_id, group_id)
}

fn assign_tab_group_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    hibernate_tab_internal(app, state.inner().clone(), id)
}

fn hibernate_tab_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    toggle_never_sleep_internal(app, state.inner().clone(), host)
}

fn toggle_never_sleep_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    translate_active_internal(app, state.inner().clone())
}

fn translate_active_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    if is_local_tab_url(&url) {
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
    print_page_internal(app, state.inner().clone())
}

fn print_page_internal(app: AppHandle, state: Arc<AppState>) -> Result<(), String> {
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
    set_permission_internal(app, state.inner().clone(), host, kind, decision, tab_id, reload)
}

fn set_permission_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    set_consent_internal(app, state.inner().clone(), filter_updates, crash_reports)
}

fn set_consent_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
/// webview_data_dir is ALWAYS explicit (never None): passing no
/// data_directory makes WebView2 use an exe-adjacent user-data folder,
/// which differs between dev/release/installed builds and caused
/// ERROR_INVALID_STATE chrome-creation failures + safe-fallback
/// sessions. Default: <data_dir>\EBWebView (WebView2 creates its
/// profile tree in an EBWebView subfolder of the user-data folder, so
/// the on-disk profile lands at <data_dir>\EBWebView\EBWebView —
/// migrate_legacy_webview_dir copies the legacy exe-adjacent
/// EBWebView folder to exactly that spot). Named profiles keep their
/// existing <profile>\webview2 folder.
fn resolve_profile(root: &PathBuf) -> (String, PathBuf, PathBuf) {
    let mut requested: Option<String> = std::env::var("VAYUNA_PROFILE").ok();
    for arg in std::env::args().skip(1) {
        if let Some(v) = arg.strip_prefix("--profile=") {
            requested = Some(v.trim().trim_matches('"').to_string());
        }
    }
    let name = requested.unwrap_or_else(|| "Default".to_string());
    if name.eq_ignore_ascii_case("default") || profile_slug(&name).is_empty() {
        let webview_dir = root.join("EBWebView");
        return ("Default".to_string(), root.clone(), webview_dir);
    }
    let dir = root.join("profiles").join(profile_slug(&name));
    let _ = std::fs::create_dir_all(&dir);
    let marker = dir.join("profile-name.txt");
    if !marker.exists() {
        let _ = std::fs::write(&marker, &name);
    }
    let webview_dir = dir.join("webview2");
    (name, dir, webview_dir)
}

// ---------------------------------------------------------------------------
// Legacy WebView2 folder migration (Default profile, one-time)
// ---------------------------------------------------------------------------

/// Cache/component dirs inside a legacy EBWebView profile that are
/// regenerable and often locked/huge; skipping them makes migration
/// fast and avoids most locked-file failures. Cookies, Local Storage,
/// IndexedDB, extension settings/data, Preferences, WidevineCdm etc.
/// are copied.
const MIGRATION_SKIP_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "ShaderCache",
    "GrShaderCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "component_crx_cache",
    "extensions_crx_cache",
    "Safe Browsing",
    "CertificateRevocation",
    "OriginTrials",
    "ZxcvbnData",
    "FirstPartySetsPreloaded",
    "hyphen-data",
    "MEIPreload",
    "Subresource Filter",
    "segmentation_platform",
    "Crowd Deny",
    "FileTypePolicies",
    "TrustTokenKeyCommitments",
];

/// Singleton/lock files that must not be copied (stale locks in the new
/// folder would block WebView2 startup).
const MIGRATION_SKIP_FILES: &[&str] = &[
    "SingletonLock",
    "SingletonCookie",
    "SingletonSocket",
    "lockfile",
    "DevToolsActivePort",
    "BrowserMetrics-spare.pma",
];

#[derive(Default)]
struct CopyStats {
    files: u64,
    bytes: u64,
    skipped: u64,
    errors: u64,
}

/// Recursive best-effort copy: locked/unreadable files are counted and
/// skipped, never fatal. Symlinks are not followed.
fn copy_dir_best_effort(src: &PathBuf, dst: &PathBuf, stats: &mut CopyStats) {
    let entries = match std::fs::read_dir(src) {
        Ok(e) => e,
        Err(_) => {
            stats.errors += 1;
            return;
        }
    };
    let _ = std::fs::create_dir_all(dst);
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(ft) = entry.file_type() else {
            stats.errors += 1;
            continue;
        };
        if ft.is_symlink() {
            stats.skipped += 1;
            continue;
        }
        if ft.is_dir() {
            if MIGRATION_SKIP_DIRS.contains(&name.as_str()) {
                stats.skipped += 1;
                continue;
            }
            copy_dir_best_effort(&path, &dst.join(&name), stats);
        } else if ft.is_file() {
            if MIGRATION_SKIP_FILES.contains(&name.as_str()) {
                stats.skipped += 1;
                continue;
            }
            match std::fs::copy(&path, dst.join(&name)) {
                Ok(n) => {
                    stats.files += 1;
                    stats.bytes += n;
                }
                Err(_) => stats.errors += 1,
            }
        }
    }
}

/// (total_bytes, file_count, newest_mtime_secs) of a folder tree,
/// capped so a huge cache cannot stall startup scoring.
fn dir_score(dir: &PathBuf) -> (u64, u64, i64) {
    fn walk(dir: &PathBuf, acc: &mut (u64, u64, i64), budget: &mut u64) {
        if *budget == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if *budget == 0 {
                return;
            }
            *budget -= 1;
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if !MIGRATION_SKIP_DIRS
                    .contains(&entry.file_name().to_string_lossy().as_ref())
                {
                    walk(&entry.path(), acc, budget);
                }
            } else if ft.is_file() {
                if let Ok(md) = entry.metadata() {
                    acc.0 += md.len();
                    acc.1 += 1;
                    if let Ok(m) = md.modified() {
                        if let Ok(d) = m.duration_since(UNIX_EPOCH) {
                            acc.2 = acc.2.max(d.as_secs() as i64);
                        }
                    }
                }
            }
        }
    }
    let mut acc = (0u64, 0u64, 0i64);
    let mut budget = 20_000u64;
    walk(dir, &mut acc, &mut budget);
    acc
}

fn dir_non_empty(dir: &PathBuf) -> bool {
    std::fs::read_dir(dir)
        .map(|mut e| e.next().is_some())
        .unwrap_or(false)
}

/// One-time migration of the legacy exe-adjacent EBWebView profile
/// into the explicit appdata user-data folder. Best-effort + logged;
/// legacy folders are never deleted. Runs BEFORE any webview creation.
/// Marker file <data_dir>/.ebwebview-migrated guards re-runs; it is
/// only written on a clean copy (or when there is nothing to copy),
/// so a copy that hit locked files (another Vayuna instance still
/// running) retries on next launch instead of losing cookies.
fn migrate_legacy_webview_dir(data_dir: &PathBuf, webview_data_dir: &PathBuf) {
    let marker = data_dir.join(".ebwebview-migrated");
    if marker.exists() {
        return;
    }
    // WebView2 profile tree lives in <user-data-folder>/EBWebView.
    let target_profile = webview_data_dir.join("EBWebView");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            candidates.push(exe_dir.join("EBWebView"));
            // dev/release siblings: target/debug <-> target/release.
            if let Some(parent) = exe_dir.parent() {
                candidates.push(parent.join("debug").join("EBWebView"));
                candidates.push(parent.join("release").join("EBWebView"));
            }
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("Vayuna").join("EBWebView"));
    }
    // Dedupe, drop the target itself and empty/missing folders.
    let mut seen: Vec<PathBuf> = Vec::new();
    candidates.retain(|c| {
        if *c == target_profile || seen.contains(c) || !dir_non_empty(c) {
            false
        } else {
            seen.push(c.clone());
            true
        }
    });
    if candidates.is_empty() {
        startup_log(
            "webview folder migration: no legacy EBWebView folder found; starting fresh (extensions re-sync from profile store; sites may need re-login)",
        );
        let _ = std::fs::write(&marker, "no legacy folder
");
        return;
    }
    // Largest (then most recently modified) candidate wins: that is
    // the folder with the real cookies/extensions, not a fresh stub
    // created by a failed release launch.
    let mut best: Option<(PathBuf, (u64, u64, i64))> = None;
    for c in &candidates {
        let score = dir_score(c);
        startup_log(&format!(
            "webview folder migration candidate: {c:?} bytes={} files={} newest={}",
            score.0, score.1, score.2
        ));
        let better = match &best {
            None => true,
            Some((_, s)) => (score.0, score.2) > (s.0, s.2),
        };
        if better {
            best = Some((c.clone(), score));
        }
    }
    let Some((src, _)) = best else { return };
    startup_log(&format!(
        "webview folder migration: copying legacy profile {src:?} -> {target_profile:?} (legacy folder kept; close ALL Vayuna instances first if files are locked)"
    ));
    let _ = std::fs::create_dir_all(webview_data_dir);
    let mut stats = CopyStats::default();
    copy_dir_best_effort(&src, &target_profile, &mut stats);
    startup_log(&format!(
        "webview folder migration done: files={} bytes={} skipped={} errors={}",
        stats.files, stats.bytes, stats.skipped, stats.errors
    ));
    if stats.errors == 0 {
        let _ = std::fs::write(
            &marker,
            format!("copied from {src:?} files={} bytes={}
", stats.files, stats.bytes),
        );
    } else {
        startup_log(
            "webview folder migration INCOMPLETE (locked files?): marker not written, will retry next launch — close ALL Vayuna instances (dev, release, installed) and relaunch",
        );
    }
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
    move_tab_to_new_window_internal(app, state.inner().clone(), id)
}

fn move_tab_to_new_window_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    if is_local_tab_url(&url) {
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
    create_shortcut_internal(&state, app_mode)
}

fn create_shortcut_internal(
    state: &AppState,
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
    *state.filter_domains.write().unwrap() = domains;
    *state.filter_exceptions.write().unwrap() = exceptions;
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
    toggle_adblock_site_internal(app, state.inner().clone(), host)
}

fn toggle_adblock_site_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    refresh_adblock_exception_flag(&state);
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
    toggle_split_internal(app, state.inner().clone(), other_id)
}

fn toggle_split_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
        // Fallback internal pages have no webview to split; native
        // internal tabs are real webviews and split normally.
        let internal_pane = !native_chrome_active(&state, &inner)
            && [active, other].iter().any(|id| {
                inner
                    .tabs
                    .iter()
                    .find(|t| t.id == *id)
                    .map(|t| is_local_tab_url(&t.url))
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
    split_focus_other_internal(app, state.inner().clone())
}

fn split_focus_other_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    .additional_browser_args(&state.args.lock().unwrap().clone())
    .browser_extensions_enabled(true)
    .on_navigation(|url| app_page_allowed(&url.to_string(), "/index.html"))
    .focused(false);
    builder = builder.data_directory(state.webview_data_dir.lock().unwrap().clone());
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
    toggle_side_panel_internal(app, state.inner().clone())
}

fn toggle_side_panel_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    {
        let inner = state.inner.lock().unwrap();
        if native_chrome_active(&state, &inner) {
            drop(inner);
            raise_native(&state);
        } else {
            drop(inner);
            raise_chrome(&state);
        }
    }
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
            // One tab per internal page, even across workspaces.
            if internal_route(&wt.url).is_some()
                && inner.tabs.iter().any(|t| t.url == wt.url)
            {
                continue;
            }
            let id = inner.next_tab_id;
            inner.next_tab_id += 1;
            if wt.url == active_url && active_id.is_none() {
                active_id = Some(id);
            }
            inner.tabs.push(Tab {
                id,
                label: None,
                url: wt.url.clone(),
                title: if let Some(t) = internal_title(&wt.url) {
                    t.to_string()
                } else if wt.title.is_empty() {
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
                crashed: false,
                crash_reloads: 0,
                last_crash_reload: None,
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
                crashed: false,
                crash_reloads: 0,
                last_crash_reload: None,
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
                // A bundle must not silently weaken this machine:
                // keep local values for security-relevant fields.
                {
                    let local = state.inner.lock().unwrap().settings.clone();
                    settings.gpu_extra_args = local.gpu_extra_args;
                    settings.reduce_site_isolation = local.reduce_site_isolation;
                    settings.download_dir = local.download_dir;
                    settings.sync_folder = local.sync_folder;
                    settings.webdav_url = local.webdav_url;
                    settings.webdav_user = local.webdav_user;
                    settings.webdav_pass = local.webdav_pass;
                    settings.sync_passphrase = local.sync_passphrase;
                    settings.google_client_id = local.google_client_id;
                }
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
                        if nav_scheme_allowed(url) || internal_route(url).is_some() {
                            let _ = new_tab_grouped(&app, &state, Some(url.to_string()), false, None);
                            restored += 1;
                        }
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
    toggle_mute_tab_internal(app, state.inner().clone(), id)
}

fn toggle_mute_tab_internal(app: AppHandle, state: Arc<AppState>, id: u64) -> bool {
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
    duplicate_tab_internal(app, state.inner().clone(), id)
}

fn duplicate_tab_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    open_devtools_internal(app, state.inner().clone())
}

fn open_devtools_internal(app: AppHandle, state: Arc<AppState>) -> Result<(), String> {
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
    toggle_fullscreen_internal(app)
}

fn toggle_fullscreen_internal(app: AppHandle) -> Result<bool, String> {
    let state = app.state::<Arc<AppState>>().inner().clone();
    toggle_fullscreen_with_state(&app, &state)
}

/// F11/menu fullscreen: window fullscreen AND strip hidden (layout
/// reserves 0px), content edge-to-edge. If HTML5 element fullscreen
/// is active, F11 exits that first (Esc-equivalent) instead of
/// toggling the window under the video.
fn toggle_fullscreen_with_state(
    app: &AppHandle,
    state: &Arc<AppState>,
) -> Result<bool, String> {
    let window = app.get_window("main").ok_or("main window missing")?;
    let html_active = state.inner.lock().unwrap().html_fullscreen_tab.is_some();
    if html_active {
        // Ask the page to exit element fullscreen; the COM event
        // clears state and restores layout/window.
        eval_active(app, state, "document.exitFullscreen&&document.exitFullscreen().catch(()=>{})")?;
        return Ok(false);
    }
    let now = window.is_fullscreen().map_err(|e| e.to_string())?;
    {
        let mut inner = state.inner.lock().unwrap();
        inner.browser_fullscreen = !now;
        inner.last_layout_key = None;
        if !now {
            inner.overlay_height = 0.0;
        }
    }
    if !now {
        native_close_menus_and_edit(app, state);
    }
    window.set_fullscreen(!now).map_err(|e| e.to_string())?;
    layout(app, state);
    emit_state(app, state);
    Ok(!now)
}

/// HTML5 element fullscreen changed (YouTube/Twitch video button).
/// Entering: remember prior browser-fullscreen, go window
/// fullscreen, hide strip. Exiting: restore exactly the prior
/// state. Only the active tab may drive the window.
fn set_html_fullscreen(app: &AppHandle, state: &Arc<AppState>, tab_id: u64, on: bool) {
    let Some(window) = app.get_window("main") else {
        return;
    };
    if on {
        let mut inner = state.inner.lock().unwrap();
        if inner.active_id != tab_id || inner.html_fullscreen_tab == Some(tab_id) {
            return;
        }
        inner.fullscreen_before_html = inner.browser_fullscreen;
        inner.html_fullscreen_tab = Some(tab_id);
        inner.overlay_height = 0.0;
        inner.last_layout_key = None;
        drop(inner);
        native_close_menus_and_edit(app, state);
        let _ = window.set_fullscreen(true);
    } else {
        let restore_browser = {
            let mut inner = state.inner.lock().unwrap();
            if inner.html_fullscreen_tab != Some(tab_id) {
                return;
            }
            inner.html_fullscreen_tab = None;
            inner.last_layout_key = None;
            inner.fullscreen_before_html
        };
        let _ = window.set_fullscreen(restore_browser);
    }
    layout(app, state);
    emit_state(app, state);
}

/// Close native menus/suggestions/EDIT before the strip hides, so
/// no popup floats over fullscreen video.
fn native_close_menus_and_edit(app: &AppHandle, state: &Arc<AppState>) {
    native_close_menu(state);
    native_close_suggestions(state);
    native_close_edit(app, state);
}

#[tauri::command]
fn picture_in_picture(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    picture_in_picture_internal(app, state.inner().clone())
}

fn picture_in_picture_internal(app: AppHandle, state: Arc<AppState>) -> Result<(), String> {
    eval_active(&app, &state, r#"(async()=>{const v=[...document.querySelectorAll('video')].sort((a,b)=>b.clientWidth*b.clientHeight-a.clientWidth*a.clientHeight)[0];if(!v)throw new Error('no video');if(document.pictureInPictureElement)await document.exitPictureInPicture();else await v.requestPictureInPicture();})().catch(()=>{})"#)
}

#[tauri::command]
fn save_page(app: AppHandle, state: State<'_, Arc<AppState>>) -> Result<(), String> {
    save_page_internal(app, state.inner().clone())
}

fn save_page_internal(app: AppHandle, state: Arc<AppState>) -> Result<(), String> {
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
        if let Some(profile) = profile_webview(&app, &state) {
            let _ = profile.with_webview(move |w| unsafe {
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
    find_count_internal(&app, &state, &text)
}

/// Blocking count (eval callback on main thread; call off-main).
fn find_count_internal(app: &AppHandle, state: &Arc<AppState>, text: &str) -> Result<i64, String> {
    let label = active_label_of(state).ok_or("no page tab active")?;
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
    reading_add_current_internal(&state)
}

fn reading_add_current_internal(state: &AppState) -> bool {
    let (url, title) = {
        let inner = state.inner.lock().unwrap();
        match inner.tabs.iter().find(|t| t.id == inner.active_id) {
            Some(t) => (t.url.clone(), t.title.clone()),
            None => return false,
        }
    };
    if url.starts_with("about:") || is_local_tab_url(&url) {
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
    download_action_internal(app, state.inner().clone(), url, action)
}

fn download_action_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    screenshot_page_internal(app, state.inner().clone())
}

fn screenshot_page_internal(app: AppHandle, state: Arc<AppState>) -> Result<String, String> {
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
    if is_local_tab_url(&url) {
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
        let state2 = state.clone();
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

// --- task manager (vayuna://taskmanager) ---
//
// Evergreen WebView2 processes show as msedgewebview2.exe in Windows
// Task Manager's Details tab (accepted trade: auto-updates, ~8MB
// installer). This page is the honest in-browser view instead: every
// process Vayuna owns, CPU + memory per process, renderers mapped to
// their tab/site where WebView2 tells us.
//
// Data source, in order:
//   1. ICoreWebView2Environment13::GetProcessExtendedInfos (async):
//      kind + pid + associated frame infos per process. Frame sources
//      map renderers to tabs / Vayuna UI / extensions.
//   2. ICoreWebView2Environment8::GetProcessInfos (sync): kind + pid,
//      no frame mapping (old runtime fallback).
//   3. Toolhelp snapshot: msedgewebview2.exe descendants of this
//      process, kind unknown (last resort; labels say so).
// Memory = PROCESS_MEMORY_COUNTERS_EX2.PrivateWorkingSetSize
// (resident private pages — exactly Windows Task Manager's Memory
// column), with PrivateUsage (private commit, includes paged-out
// memory) shown alongside. Summing PrivateUsage alone overstates
// resident RAM badly (Low memory target pages memory out without
// dropping commit), which made idle look like 1.1GB. CPU% =
// GetProcessTimes delta / wall delta / logical CPUs
// * 100 (Windows Task Manager convention: % of total machine).
// Sampling happens only while the page is open (frontend 1s refresh,
// stopped when the tab is inactive/closed): zero background cost.

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskRow {
    /// Display name: "Tab: <title>", "Vayuna UI", "GPU process", ...
    name: String,
    /// browser | renderer | gpu | utility | sandbox | ppapi | unknown
    kind: String,
    /// Helium/Chrome task-manager grouping: "tabs" (tab renderers +
    /// extensions) | "browser" (shell, UI, browser/GPU/utility,
    /// idle/spare renderers). Frontend filters on this; totals in
    /// TaskManagerData always cover every row.
    group: String,
    pid: u32,
    /// None on the first sample (no delta yet) — UI shows "—".
    cpu_percent: Option<f64>,
    /// Private working set (resident, not shared): the metric Windows
    /// Task Manager's Memory column shows. Falls back to private
    /// bytes when the EX2 counters are unavailable.
    memory_bytes: u64,
    /// Private bytes (PrivateUsage, committed): includes paged-out
    /// memory, so it overstates resident RAM vs Task Manager.
    private_bytes: u64,
    tab_id: Option<u64>,
    tab_title: Option<String>,
    tab_url: Option<String>,
    /// End-process allowed: tab renderers only (closes the tab).
    can_end: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskManagerData {
    rows: Vec<TaskRow>,
    total_cpu_percent: Option<f64>,
    total_memory_bytes: u64,
    total_private_bytes: u64,
    process_count: usize,
    /// Which data source produced the process list (honest label).
    source: String,
    note: Option<String>,
}

/// One process as reported by WebView2 / Toolhelp, before labelling.
struct RawProcess {
    /// COREWEBVIEW2_PROCESS_KIND value; -1 = unknown (Toolhelp).
    kind: i32,
    pid: u32,
    /// (frame kind, frame name, frame source); main frame kind = 1.
    frames: Vec<(i32, String, String)>,
}

fn task_kind_name(kind: i32) -> &'static str {
    match kind {
        0 => "browser",
        1 => "renderer",
        2 => "utility",
        3 => "sandbox",
        4 => "gpu",
        5 | 6 => "ppapi",
        _ => "unknown",
    }
}

/// Helium/Chrome grouping for one labelled row. Tab renderers
/// (mapped tab, or host-labelled renderer that is serving a site)
/// and extensions are "tabs"; everything else — shell, Vayuna UI,
/// WebView2 browser/GPU/utility/sandbox/plugin, idle/spare
/// renderers, unknowns — is "browser". Pure fn for unit tests.
fn task_group(name: &str, kind: &str, tab_id: Option<u64>) -> &'static str {
    if tab_id.is_some()
        || name.starts_with("Tab: ")
        || name.starts_with("Tabs: ")
        || name.starts_with("Extension: ")
        || name.starts_with("Renderer: ")
    {
        "tabs"
    } else {
        let _ = kind;
        "browser"
    }
}

/// CPU% from two GetProcessTimes samples. Times are 100ns units.
/// Pure fn so the math is unit-testable off Windows.
fn cpu_percent_between(
    prev_cpu_100ns: u64,
    cpu_100ns: u64,
    wall: Duration,
    logical_cpus: usize,
) -> Option<f64> {
    let wall_100ns = wall.as_nanos() as f64 / 100.0;
    if wall_100ns <= 0.0 || cpu_100ns < prev_cpu_100ns {
        return None;
    }
    let pct = (cpu_100ns - prev_cpu_100ns) as f64 / wall_100ns
        / logical_cpus.max(1) as f64
        * 100.0;
    Some(pct.clamp(0.0, 100.0))
}

/// Is this frame source the Vayuna chrome UI itself? Release builds
/// serve it from tauri.localhost; dev from the Vite dev server.
fn is_chrome_ui_source(source: &str) -> bool {
    let s = source.to_ascii_lowercase();
    // Fallback chrome webview only. Native-mode internal-page tabs
    // (internal.html#…) are real tabs and are labelled as tabs by
    // internal_tab_label() before this is consulted; counting them
    // here produced the phantom "Vayuna UI 57.5MB" row in native
    // mode, where no chrome UI renderer exists.
    !s.contains("internal.html")
        && (s.contains("tauri.localhost")
        || s.contains("localhost:1420")
        || s.contains("127.0.0.1:1420")
            || (s.starts_with("file://")
                && (s.ends_with("/index.html") || s.ends_with("/incognito.html"))))
}

/// Label an internal-page renderer as the tab(s) it serves.
/// Frame sources usually strip the #route fragment
/// (http://localhost:1420/internal.html), and process-per-site
/// shares ONE renderer across same-origin internal tabs (New tab
/// + Task manager in one process), so: exact route match when the
/// fragment survives, else every open internal tab. Returns
/// (name, tab_id, title, url, can_end); can_end only for a single
/// matched tab (ending a shared renderer would close them all).
fn internal_tab_label(
    source: &str,
    tabs: &[(u64, String, String)],
) -> Option<(String, Option<u64>, Option<String>, Option<String>, bool)> {
    if !source.to_ascii_lowercase().contains("internal.html") {
        return None;
    }
    if let Some(page) = source
        .split("internal.html#")
        .nth(1)
        .map(|p| p.split(['?', '&']).next().unwrap_or(p))
        .filter(|p| !p.is_empty())
    {
        let route = format!("vayuna://{page}");
        if let Some((id, url, title)) = tabs.iter().find(|(_, url, _)| url == &route) {
            return Some((
                format!("Tab: {title}"),
                Some(*id),
                Some(title.clone()),
                Some(url.clone()),
                true,
            ));
        }
    }
    let internal: Vec<&(u64, String, String)> = tabs
        .iter()
        .filter(|(_, url, _)| internal_route(url).is_some() || url == NEW_TAB_URL)
        .collect();
    match internal.len() {
        0 => Some((
            "Tab: Vayuna internal page".to_string(),
            None,
            None,
            None,
            false,
        )),
        1 => {
            let (id, url, title) = internal[0];
            Some((
                format!("Tab: {title}"),
                Some(*id),
                Some(title.clone()),
                Some(url.clone()),
                true,
            ))
        }
        _ => Some((
            format!(
                "Tabs: {}",
                internal
                    .iter()
                    .map(|(_, _, title)| title.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            None,
            None,
            None,
            false,
        )),
    }
}

/// Match a renderer main-frame source to an open tab: exact URL
/// first, then a unique host match. None = no honest mapping (the
/// row is labelled by host instead of guessing a tab).
fn match_tab_for_source<'a>(
    source: &str,
    tabs: &'a [(u64, String, String)],
) -> Option<&'a (u64, String, String)> {
    if let Some(t) = tabs.iter().find(|(_, url, _)| url == source) {
        return Some(t);
    }
    let host = host_of(source)?;
    let mut matches = tabs
        .iter()
        .filter(|(_, url, _)| host_of(url).as_deref() == Some(host.as_str()));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None; // several tabs on this host: don't guess
    }
    Some(first)
}

/// Read (private working set, private bytes, creation 100ns,
/// cpu 100ns) for one pid. Zeros/None when exited or denied.
#[cfg(windows)]
fn process_usage(pid: u32) -> (u64, u64, u64, Option<u64>) {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
        else {
            return (0, 0, 0, None);
        };
        // EX2 adds PrivateWorkingSetSize (Task Manager's Memory
        // column). Older runtimes reject the larger cb; fall back
        // to EX (private bytes only, used for both columns).
        let mut counters2 = PROCESS_MEMORY_COUNTERS_EX2::default();
        counters2.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        let (memory, private_bytes) = if GetProcessMemoryInfo(
            handle,
            &mut counters2 as *mut PROCESS_MEMORY_COUNTERS_EX2
                as *mut PROCESS_MEMORY_COUNTERS,
            counters2.cb,
        )
        .is_ok()
            && counters2.PrivateWorkingSetSize > 0
        {
            (
                counters2.PrivateWorkingSetSize as u64,
                counters2.PrivateUsage as u64,
            )
        } else {
            let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
            counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            if GetProcessMemoryInfo(
                handle,
                &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX
                    as *mut PROCESS_MEMORY_COUNTERS,
                counters.cb,
            )
            .is_ok()
            {
                (counters.PrivateUsage as u64, counters.PrivateUsage as u64)
            } else {
                (0, 0)
            }
        };
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ft = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
        let (created, cpu) = if GetProcessTimes(
            handle,
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .is_ok()
        {
            (ft(creation), Some(ft(kernel) + ft(user)))
        } else {
            (0, None)
        };
        let _ = CloseHandle(handle);
        (memory, private_bytes, created, cpu)
    }
}
#[cfg(not(windows))]
fn process_usage(_pid: u32) -> (u64, u64, u64, Option<u64>) {
    (0, 0, 0, None)
}

/// Extract (kind, pid, frames) from an extended-infos collection.
/// Runs inside the COM completion handler on the main thread; only
/// plain data leaves it.
#[cfg(windows)]
fn extract_extended_infos(
    collection: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2ProcessExtendedInfoCollection,
) -> Vec<RawProcess> {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_FRAME_KIND, COREWEBVIEW2_PROCESS_KIND, ICoreWebView2FrameInfo2,
    };
    use windows::core::{Interface, PWSTR};
    let mut out = Vec::new();
    unsafe {
        let mut count = 0u32;
        if collection.Count(&mut count).is_err() {
            return out;
        }
        for i in 0..count {
            let Ok(info) = collection.GetValueAtIndex(i) else {
                continue;
            };
            let Ok(process) = info.ProcessInfo() else {
                continue;
            };
            let mut pid = 0i32;
            let mut kind = COREWEBVIEW2_PROCESS_KIND::default();
            if process.ProcessId(&mut pid).is_err() || pid <= 0 {
                continue;
            }
            let _ = process.Kind(&mut kind);
            let mut frames = Vec::new();
            if let Ok(frame_infos) = info.AssociatedFrameInfos() {
                if let Ok(iter) = frame_infos.GetIterator() {
                    loop {
                        let mut has = windows::core::BOOL::default();
                        if iter.HasCurrent(&mut has).is_err() || !has.as_bool() {
                            break;
                        }
                        if let Ok(frame) = iter.GetCurrent() {
                            let mut name_p = PWSTR::null();
                            let mut source_p = PWSTR::null();
                            let _ = frame.Name(&mut name_p);
                            let _ = frame.Source(&mut source_p);
                            let name = if name_p.is_null() {
                                String::new()
                            } else {
                                let s = name_p.to_string().unwrap_or_default();
                                windows::Win32::System::Com::CoTaskMemFree(Some(
                                    name_p.0 as *const _,
                                ));
                                s
                            };
                            let source = if source_p.is_null() {
                                String::new()
                            } else {
                                let s = source_p.to_string().unwrap_or_default();
                                windows::Win32::System::Com::CoTaskMemFree(Some(
                                    source_p.0 as *const _,
                                ));
                                s
                            };
                            // Frame kind needs FrameInfo2 (newer
                            // runtime); -1 = unknown, treated as
                            // possibly-main when matching.
                            let mut frame_kind = -1i32;
                            if let Ok(frame2) = frame.cast::<ICoreWebView2FrameInfo2>() {
                                let mut k = COREWEBVIEW2_FRAME_KIND::default();
                                if frame2.FrameKind(&mut k).is_ok() {
                                    frame_kind = k.0;
                                }
                            }
                            if !source.is_empty() {
                                frames.push((frame_kind, name, source));
                            }
                        }
                        let mut moved = windows::core::BOOL::default();
                        if iter.MoveNext(&mut moved).is_err() || !moved.as_bool() {
                            break;
                        }
                    }
                }
            }
            out.push(RawProcess {
                kind: kind.0,
                pid: pid as u32,
                frames,
            });
        }
    }
    out
}

/// Ask WebView2 for its process list via any profile webview
/// (chrome in fallback, internal/content tab in native mode).
/// Returns (processes, source label); None = COM path unavailable,
/// caller falls back to Toolhelp.
#[cfg(windows)]
fn fetch_webview2_processes(
    app: &AppHandle,
    state: &AppState,
) -> Option<(Vec<RawProcess>, &'static str)> {
    use std::sync::mpsc;
    let chrome = profile_webview(app, state)?;
    let (tx, rx) = mpsc::channel::<Option<(Vec<RawProcess>, &'static str)>>();
    let tx_handler = tx.clone();
    let dispatched = chrome.with_webview(move |w| unsafe {
        use webview2_com::GetProcessExtendedInfosCompletedHandler;
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2Environment13, ICoreWebView2Environment8, ICoreWebView2_2,
            COREWEBVIEW2_PROCESS_KIND,
        };
        use windows::core::Interface;
        let env = w
            .controller()
            .CoreWebView2()
            .and_then(|c| c.cast::<ICoreWebView2_2>())
            .and_then(|c| c.Environment());
        let Ok(env) = env else {
            let _ = tx.send(None);
            return;
        };
        // Preferred: extended infos (frame mapping). Async handler.
        if let Ok(env13) = env.cast::<ICoreWebView2Environment13>() {
            let tx_cb = tx_handler.clone();
            let handler = GetProcessExtendedInfosCompletedHandler::create(Box::new(
                guarded_cb(
                    "get-process-extended-infos",
                    move |result: windows::core::Result<()>,
                          collection: Option<
                        webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2ProcessExtendedInfoCollection,
                    >| {
                        let value = match (result, collection) {
                            (Ok(()), Some(c)) => {
                                let rows = extract_extended_infos(&c);
                                if rows.is_empty() {
                                    None
                                } else {
                                    Some((rows, "WebView2 process infos"))
                                }
                            }
                            _ => None,
                        };
                        let _ = tx_cb.send(value);
                        Ok(())
                    },
                ),
            ));
            if env13.GetProcessExtendedInfos(&handler).is_ok() {
                return; // handler sends the result
            }
        }
        // Fallback: sync process infos (kind + pid, no frames).
        if let Ok(env8) = env.cast::<ICoreWebView2Environment8>() {
            if let Ok(collection) = env8.GetProcessInfos() {
                let mut rows = Vec::new();
                let mut count = 0u32;
                if collection.Count(&mut count).is_ok() {
                    for i in 0..count {
                        let Ok(process) = collection.GetValueAtIndex(i) else {
                            continue;
                        };
                        let mut pid = 0i32;
                        let mut kind = COREWEBVIEW2_PROCESS_KIND::default();
                        if process.ProcessId(&mut pid).is_ok() && pid > 0 {
                            let _ = process.Kind(&mut kind);
                            rows.push(RawProcess {
                                kind: kind.0,
                                pid: pid as u32,
                                frames: Vec::new(),
                            });
                        }
                    }
                }
                if !rows.is_empty() {
                    let _ = tx.send(Some((rows, "WebView2 process infos (no frame mapping)")));
                    return;
                }
            }
        }
        let _ = tx.send(None);
    });
    if dispatched.is_err() {
        return None;
    }
    match rx.recv_timeout(Duration::from_millis(900)) {
        Ok(v) => v,
        Err(_) => {
            startup_log("task manager: GetProcessExtendedInfos timed out; using fallback");
            None
        }
    }
}
#[cfg(not(windows))]
fn fetch_webview2_processes(
    _app: &AppHandle,
    _state: &AppState,
) -> Option<(Vec<RawProcess>, &'static str)> {
    None
}

/// Last-resort process list: msedgewebview2.exe descendants of this
/// process via Toolhelp. Kinds unknown — labels must not pretend.
#[cfg(windows)]
fn toolhelp_webview2_processes() -> Vec<RawProcess> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut all: Vec<(u32, u32, String)> = Vec::new(); // pid, parent, exe
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return Vec::new();
        };
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let exe = String::from_utf16_lossy(
                    &entry.szExeFile[..entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len())],
                );
                all.push((entry.th32ProcessID, entry.th32ParentProcessID, exe));
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    // Descendants of our own pid (WebView2 browser process is a child
    // of vayuna.exe; renderers/GPU/utility hang below it).
    let root = std::process::id();
    let mut mine: HashSet<u32> = HashSet::from([root]);
    loop {
        let before = mine.len();
        for (pid, parent, _) in &all {
            if mine.contains(parent) {
                mine.insert(*pid);
            }
        }
        if mine.len() == before {
            break;
        }
    }
    all.into_iter()
        .filter(|(pid, _, exe)| {
            *pid != root
                && mine.contains(pid)
                && exe.eq_ignore_ascii_case("msedgewebview2.exe")
        })
        .map(|(pid, _, _)| RawProcess {
            kind: -1,
            pid,
            frames: Vec::new(),
        })
        .collect()
}
#[cfg(not(windows))]
fn toolhelp_webview2_processes() -> Vec<RawProcess> {
    Vec::new()
}

/// Task-manager sample. The work itself (COM process infos with a
/// bounded wait for a main-thread completion handler, per-process
/// usage reads, extension manifest reads) is blocking, so it runs
/// on spawn_blocking — never on an async worker, never on the main
/// thread. One sample at a time: an overlapping invoke (frontend
/// timer + manual refresh + a slow previous sample) returns the
/// cached sample immediately instead of stacking COM requests
/// against a possibly-busy main thread.
#[tauri::command]
async fn task_manager_data(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<TaskManagerData, String> {
    let state = state.inner().clone();
    if state
        .task_sample_in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        if let Some(cached) = state.task_sample_cache.lock().unwrap().clone() {
            return Ok(cached);
        }
        // First sample still running and nothing cached yet: fall
        // through and sample anyway rather than erroring the page.
    } else {
        // We hold the in-flight flag; released below on every path.
        let result = sample_task_manager(app, state.clone()).await;
        state.task_sample_in_flight.store(false, Ordering::SeqCst);
        if let Ok(data) = &result {
            *state.task_sample_cache.lock().unwrap() = Some(data.clone());
        }
        return result;
    }
    sample_task_manager(app, state).await
}

async fn sample_task_manager(
    app: AppHandle,
    state: Arc<AppState>,
) -> Result<TaskManagerData, String> {
    static FIRST_SAMPLE: AtomicBool = AtomicBool::new(true);
    let first = FIRST_SAMPLE.swap(false, Ordering::SeqCst);
    if first {
        startup_log("task manager: first sample starting (spawn_blocking)");
    }
    let started = Instant::now();
    let joined = tauri::async_runtime::spawn_blocking(move || {
        task_manager_data_blocking(&app, &state)
    })
    .await;
    if first {
        startup_log(&format!(
            "task manager: first sample finished in {:?} (ok={})",
            started.elapsed(),
            matches!(&joined, Ok(Ok(_)))
        ));
    }
    match joined {
        Ok(result) => result,
        Err(e) => Err(format!("task manager sampling failed: {e}")),
    }
}

fn task_manager_data_blocking(
    app: &AppHandle,
    state: &Arc<AppState>,
) -> Result<TaskManagerData, String> {
    // Open tabs (id, url, title) + extension id -> name, for mapping.
    let tabs: Vec<(u64, String, String)> = {
        let inner = state.inner.lock().unwrap();
        inner
            .tabs
            .iter()
            .map(|t| (t.id, t.url.clone(), t.title.clone()))
            .collect()
    };
    // chrome-extension:// URLs carry the Chromium RUNTIME id
    // (manifest-key or unpacked-path hash), not Vayuna's registry
    // id — keying by e.id never matched, so rows showed truncated
    // ids. Map runtime id (and registry id as fallback) -> name.
    let extension_names: HashMap<String, String> = {
        let conn = state.db.lock().unwrap();
        let mut map = HashMap::new();
        for e in load_extensions_inner(&conn, false) {
            map.insert(
                chromium_extension_id(std::path::Path::new(&e.path)),
                e.name.clone(),
            );
            map.insert(e.id, e.name);
        }
        map
    };

    let fetched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fetch_webview2_processes(app, state)
    }))
    .unwrap_or_else(|_| {
        startup_log("PANIC caught in fetch_webview2_processes; using fallback");
        None
    });
    let (raw, source, note) = match fetched {
        Some((rows, label)) => (rows, label.to_string(), None),
        None => {
            let rows = toolhelp_webview2_processes();
            let note = if rows.is_empty() {
                Some(
                    "WebView2 process infos unavailable and no child \
                     msedgewebview2.exe processes found."
                        .to_string(),
                )
            } else {
                Some(
                    "WebView2 process infos unavailable; showing child \
                     msedgewebview2.exe processes without tab mapping."
                        .to_string(),
                )
            };
            (rows, "Windows process list".to_string(), note)
        }
    };

    let logical_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let now = Instant::now();
    let mut samples = state.task_samples.lock().unwrap();
    let mut seen: HashSet<u32> = HashSet::new();

    // One row per pid: our own process first-class, then WebView2's.
    // (The WebView2 "browser" kind row is msedgewebview2.exe's browser
    // process, distinct from vayuna.exe.)
    let mut entries: Vec<(String, String, u32, Option<u64>, Option<String>, Option<String>, bool)> =
        Vec::new();
    entries.push((
        "Vayuna (browser shell)".to_string(),
        "browser".to_string(),
        std::process::id(),
        None,
        None,
        None,
        false,
    ));
    for proc in &raw {
        if proc.pid == std::process::id() {
            continue;
        }
        // Main frames first (kind 1, or unknown when FrameInfo2 is
        // unavailable); subframes only as a labelling hint.
        let mut sources: Vec<&str> = proc
            .frames
            .iter()
            .filter(|(k, _, _)| *k == 1 || *k == -1)
            .map(|(_, _, s)| s.as_str())
            .collect();
        if sources.is_empty() {
            sources = proc.frames.iter().map(|(_, _, s)| s.as_str()).collect();
        }
        let kind = task_kind_name(proc.kind).to_string();
        let (name, tab_id, tab_title, tab_url, can_end) = match proc.kind {
            0 => (
                "WebView2 browser process".to_string(),
                None,
                None,
                None,
                false,
            ),
            4 => ("GPU process".to_string(), None, None, None, false),
            2 => ("Utility process".to_string(), None, None, None, false),
            3 => (
                "Sandbox helper".to_string(),
                None,
                None,
                None,
                false,
            ),
            5 | 6 => ("Plugin process".to_string(), None, None, None, false),
            1 => {
                // Renderer: map via frame sources, honestly.
                let mut labelled: Option<(
                    String,
                    Option<u64>,
                    Option<String>,
                    Option<String>,
                    bool,
                )> = None;
                for source in &sources {
                    // Internal-page tab renderer: label it as the
                    // tab(s) it serves, not "Vayuna UI".
                    if let Some(label) = internal_tab_label(source, &tabs) {
                        labelled = Some(label);
                        break;
                    }
                    if is_chrome_ui_source(source) {
                        labelled = Some((
                            "Vayuna UI".to_string(),
                            None,
                            None,
                            None,
                            false,
                        ));
                        break;
                    }
                    if let Some(rest) = source.strip_prefix("chrome-extension://") {
                        let ext_id = rest.split('/').next().unwrap_or("");
                        let label = extension_names
                            .get(ext_id)
                            .map(|n| format!("Extension: {n}"))
                            .unwrap_or_else(|| {
                                format!("Extension: {}", &ext_id[..ext_id.len().min(8)])
                            });
                        labelled = Some((label, None, None, None, false));
                        break;
                    }
                    if let Some((id, url, title)) = match_tab_for_source(source, &tabs) {
                        let shown = if title.trim().is_empty() {
                            host_of(url).unwrap_or_else(|| url.clone())
                        } else {
                            title.clone()
                        };
                        labelled = Some((
                            format!("Tab: {shown}"),
                            Some(*id),
                            Some(title.clone()),
                            Some(url.clone()),
                            true,
                        ));
                        break;
                    }
                }
                labelled.unwrap_or_else(|| {
                    // No tab matched (suspended/discarded renderer,
                    // service worker, shared renderer): label by
                    // host when we have one, never invent a tab.
                    let host = sources.iter().find_map(|s| host_of(s));
                    match host {
                        Some(h) => (
                            format!("Renderer: {h}"),
                            None,
                            None,
                            sources.first().map(|s| s.to_string()),
                            false,
                        ),
                        // No frame infos at all: spare renderer,
                        // closed-tab remnant, or service worker.
                        // Chromium keeps these warm; MEMORY_ARGS
                        // disables the spare, the rest drain over
                        // time / on discard.
                        None => (
                            "Renderer (idle / spare)".to_string(),
                            None,
                            None,
                            None,
                            false,
                        ),
                    }
                })
            }
            _ => (
                "WebView2 process".to_string(),
                None,
                None,
                None,
                false,
            ),
        };
        entries.push((name, kind, proc.pid, tab_id, tab_title, tab_url, can_end));
    }

    let mut rows: Vec<TaskRow> = Vec::new();
    for (name, kind, pid, tab_id, tab_title, tab_url, can_end) in entries {
        if !seen.insert(pid) {
            continue;
        }
        let (memory_bytes, private_bytes, created, cpu) = process_usage(pid);
        let cpu_percent = match (samples.get(&pid), cpu) {
            (Some(&(prev_created, prev_cpu, prev_at)), Some(cpu_now))
                if prev_created == created && created != 0 =>
            {
                cpu_percent_between(prev_cpu, cpu_now, now - prev_at, logical_cpus)
            }
            _ => None,
        };
        if let Some(cpu_now) = cpu {
            samples.insert(pid, (created, cpu_now, now));
        }
        let group = task_group(&name, &kind, tab_id).to_string();
        rows.push(TaskRow {
            name,
            kind,
            group,
            pid,
            cpu_percent,
            memory_bytes,
            private_bytes,
            tab_id,
            tab_title,
            tab_url,
            can_end,
        });
    }
    // Forget pids that are gone so the sample map stays tiny.
    samples.retain(|pid, _| seen.contains(pid));
    drop(samples);

    rows.sort_by(|a, b| b.memory_bytes.cmp(&a.memory_bytes));
    let total_memory_bytes: u64 = rows.iter().map(|r| r.memory_bytes).sum();
    let total_private_bytes: u64 = rows.iter().map(|r| r.private_bytes).sum();
    let cpu_values: Vec<f64> = rows.iter().filter_map(|r| r.cpu_percent).collect();
    let total_cpu_percent = if cpu_values.is_empty() {
        None
    } else {
        Some(cpu_values.iter().sum::<f64>().clamp(0.0, 100.0))
    };
    // Honest idle-renderer note: --renderer-process-limit=6
    // (Aggressive) is a soft Chromium cap — extension/service-
    // worker renderers and site-isolated subframes are exempt and
    // can push the count past it, which is how 10+ idle rows
    // appear. Say so, and say when the cap is not even active
    // this launch (Balanced/Safe/env override/pre-restart).
    let idle = rows
        .iter()
        .filter(|r| r.name == "Renderer (idle / spare)")
        .count();
    let note = if idle >= 4 {
        let cap_active = state
            .args
            .lock()
            .unwrap()
            .contains("--renderer-process-limit");
        let extra = if cap_active {
            format!(
                "{idle} idle/spare renderers: the Aggressive \
                 renderer cap is active but Chromium treats it as a \
                 soft limit — extension, service-worker and \
                 site-isolated subframe renderers are exempt. They \
                 drain as tabs suspend/discard; disabling unused \
                 extensions cuts them fastest."
            )
        } else {
            format!(
                "{idle} idle/spare renderers and no renderer cap \
                 is active this launch (Balanced/Safe/env override, \
                 or Aggressive selected but not yet restarted). \
                 Settings → Performance → Aggressive + restart caps \
                 them (soft Chromium limit; extensions exempt)."
            )
        };
        Some(match note {
            Some(n) => format!("{n} {extra}"),
            None => extra,
        })
    } else {
        note
    };
    Ok(TaskManagerData {
        process_count: rows.len(),
        rows,
        total_cpu_percent,
        total_memory_bytes,
        total_private_bytes,
        source,
        note,
    })
}

/// End process: tab renderers only, implemented as closing that tab
/// (safe: session/history keep the tab restorable, crash-recovery
/// never sees a surprise TerminateProcess). Browser/GPU/utility
/// rows are refused — killing them would take the whole browser.
#[tauri::command]
async fn task_manager_end(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    tab_id: u64,
) -> Result<(), String> {
    close_tab_internal(&app, &state, tab_id)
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
    refresh_adblock_exception_flag(&state);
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
    // Spreadsheet formula injection: leading =,+,-,@ executes.
    let owned;
    let s: &str = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        owned = format!("'{s}");
        &owned
    } else {
        s
    };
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
    clear_site_data_internal(app, state.inner().clone(), host)
}

fn clear_site_data_internal(
    app: AppHandle,
    state: Arc<AppState>,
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
    refresh_adblock_exception_flag(&state);
    #[cfg(windows)]
    {
        if let Some(profile) = profile_webview(&app, &state) {
            let host2 = host.clone();
            let _ = profile.with_webview(move |w| unsafe {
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
    if !url.starts_with("https://") {
        return Err("URL must start with https://".into());
    }
    let staging = extensions_dir(&state).join(".download");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let file = staging.join("extension.zip");
    let output = std::process::Command::new("curl")
        .args([
            "-fsSL", "--proto", "=https", "--proto-redir", "=https",
            "--max-redirs", "5", "--max-filesize", "67108864",
            "--max-time", "120", "-o",
        ])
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
    let oauth_state = {
        use rand::RngCore;
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        base64_url(&bytes)
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("cannot open loopback listener: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}");
    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256&state={}&access_type=offline&prompt=consent",
        percent_encode_component(&client_id),
        percent_encode_component(&redirect),
        percent_encode_component("https://www.googleapis.com/auth/drive.appdata openid email"),
        challenge,
        oauth_state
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
                // Require exact state match: a local process must
                // not inject its own authorization code.
                let param = |name: &str| -> Option<String> {
                    let pat = format!("{name}=");
                    let start = req.find(&pat)? + pat.len();
                    let rest = &req[start..];
                    let end = rest
                        .find(|c: char| c == '&' || c.is_whitespace())
                        .unwrap_or(rest.len());
                    Some(rest[..end].replace("%2F", "/").replace("%3D", "="))
                };
                if param("state").as_deref() == Some(oauth_state.as_str()) {
                    code = param("code");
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
    let (bookmarks, mut settings) = {
        let inner = state.inner.lock().unwrap();
        (inner.bookmarks.clone(), inner.settings.clone())
    };
    // Secrets never enter the bundle (it is encrypted by the sync
    // passphrase itself; embedding it would be self-defeating).
    settings.webdav_pass.clear();
    settings.sync_passphrase.clear();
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
            let handler = AcceleratorKeyPressedEventHandler::create(Box::new(guarded_cb("accelerator-key", 
                move |_sender, args: Option<ICoreWebView2AcceleratorKeyPressedEventArgs>| {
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
            )));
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
            let handler = WebResourceRequestedEventHandler::create(Box::new(guarded_cb("web-resource-requested", 
                move |_sender, args: Option<ICoreWebView2WebResourceRequestedEventArgs>| {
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
            )));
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
    let dl_app = app.clone();
    let dl_state = state.clone();
    let win_state = state.clone();
    let win_app = app.clone();
    let label_owned = label.to_string();

    let builder = WebviewBuilder::new(label, WebviewUrl::External(parsed))
        .additional_browser_args(&state.args.lock().unwrap().clone())
        .data_directory(state.webview_data_dir.lock().unwrap().clone())
        .browser_extensions_enabled(false)
        .incognito(true)
        .focused(false)
        .on_navigation(move |url| {
            let url = url.to_string();
            if !nav_scheme_allowed(&url) || internal_route(&url).is_some() {
                startup_log(&format!("incognito navigation blocked: {url}"));
                return false;
            }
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
                if is_dangerous_download(&suggested)
                    && !confirm_dangerous_download(&suggested)
                {
                    return false;
                }
                let ask = dl_state
                    .inner
                    .lock()
                    .unwrap()
                    .settings
                    .ask_download_location;
                let _ = std::fs::create_dir_all(&dl_state.downloads_dir);
                if ask {
                    match ask_save_path(&dl_app, &dl_state.downloads_dir, &suggested) {
                        Some(p) => *destination = p,
                        None => return false,
                    }
                } else {
                    *destination = unique_download_path(&dl_state.downloads_dir, &suggested);
                }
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
    hook_process_failed_com(app, state, &webview, None);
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
            .additional_browser_args(&state.args.lock().unwrap().clone())
            .data_directory(state.webview_data_dir.lock().unwrap().clone())
            .browser_extensions_enabled(false)
            .incognito(true)
            .on_navigation(|url| {
                app_page_allowed(&url.to_string(), "/incognito.html")
            })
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
    open_incognito_window_internal(app, state.inner().clone(), url)
}

fn open_incognito_window_internal(
    app: AppHandle,
    state: Arc<AppState>,
    url: Option<String>,
) -> Result<(), String> {
    let input = url.map(|u| {
        let inner = state.inner.lock().unwrap();
        normalize_input(&u, &inner.settings.search_engine, &inner.settings.custom_search_url)
    });
    let state = state.clone();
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
    // Internal pages live in the main window only (incognito is a
    // documented web-chrome fallback; no internal tabs there).
    let url = if internal_route(&url).is_some() {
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

/// AppUserModelID: groups Vayuna's windows/taskbar buttons under one
/// identity ("SRIYANK.Vayuna") and is the identity Task Manager's
/// Processes tab uses for the host app. Honest limit: it does NOT
/// rename or regroup the msedgewebview2.exe child processes in the
/// Details tab — those are Microsoft's Evergreen runtime binary, and
/// no WebView2/Chromium switch renames them. See README/Settings.
#[cfg(windows)]
fn set_app_user_model_id() {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    let _ = unsafe {
        SetCurrentProcessExplicitAppUserModelID(&HSTRING::from("SRIYANK.Vayuna"))
    };
}
#[cfg(not(windows))]
fn set_app_user_model_id() {}

fn main() {
    // Must run before any window is created.
    set_app_user_model_id();
    install_panic_hook();
    startup_log(&format!(
        "=== Vayuna {} starting: exe={:?} cli={:?} log={:?}",
        env!("CARGO_PKG_VERSION"),
        std::env::current_exe().ok(),
        std::env::args().collect::<Vec<_>>(),
        startup_log_path()
    ));

    let result = tauri::Builder::default()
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
            native_chrome_omnibox_done,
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
            task_manager_data,
            task_manager_end,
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
            startup_log(&format!("profile={profile_name} data_dir={data_dir:?} webview_data_dir={webview_data_dir:?}"));
            // One-time legacy folder migration BEFORE any webview
            // creation (Default profile only; named profiles already
            // had an explicit folder).
            if profile_name == "Default" {
                migrate_legacy_webview_dir(&data_dir, &webview_data_dir);
            }
            let _ = std::fs::create_dir_all(&webview_data_dir);
            let downloads_dir = app
                .path()
                .download_dir()
                .unwrap_or_else(|_| data_dir.join("downloads"));
            let conn = match init_db(&data_dir.join("vayuna.db")) {
                Ok(c) => {
                    startup_log("db ok");
                    c
                }
                Err(e) => {
                    startup_log(&format!(
                        "db init FAILED ({e:?}); falling back to in-memory db"
                    ));
                    Connection::open_in_memory().expect("in-memory db")
                }
            };
            let settings = load_settings(&conn);
            let (args, safe_mode, active_gpu_preset) =
                browser_args(&settings);
            startup_log(&format!("settings ok; preset={active_gpu_preset} safe_mode={safe_mode} args={args}"));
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
                        if internal_route(&url).is_some()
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
                            crashed: false,
                            crash_reloads: 0,
                            last_crash_reload: None,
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
                    crashed: false,
                    crash_reloads: 0,
                    last_crash_reload: None,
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
                    crashed: false,
                    crash_reloads: 0,
                    last_crash_reload: None,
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
                        crashed: false,
                        crash_reloads: 0,
                        last_crash_reload: None,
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
            let adblock_site_exceptions_nonempty =
                AtomicBool::new(!adblock_disabled_sites.is_empty());
            // Profiles/workspaces caches are only read by Settings /
            // workspace UI, so they load on a background thread after
            // first paint instead of blocking window creation on a
            // directory scan + workspace JSON parse. Zoom cache stays
            // synchronous: first tab activation needs it.
            let profiles_cache: Vec<String> = Vec::new();
            let workspaces_cache: Vec<WorkspaceInfo> = Vec::new();
            let zoom_cache = load_zoom_cache(&conn);

            // Native chrome desired state: setting (default on) with
            // env override; app-mode and vertical-tabs-at-startup are
            // documented web-chrome fallbacks. Actual native mode
            // also requires strip creation to succeed below; if it
            // fails, the chrome webview is created as before.
            let native_chrome_desired = native_chrome_flag(&settings)
                && !app_mode
                && !settings.vertical_tabs;
            startup_log(&format!(
                "native chrome: desired={native_chrome_desired} (setting={} env={:?} vertical={} app_mode={app_mode})",
                settings.native_chrome,
                std::env::var("VAYUNA_NATIVE_CHROME").ok(),
                settings.vertical_tabs,
            ));

            let state = Arc::new(AppState {
                download_ops: Mutex::new(HashMap::new()),
                adblock_on: AtomicBool::new(settings.adblock),
                adblock_site_exceptions_nonempty,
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
                    native_hwnd: 0,
                    native_omnibox_reveal: false,
                    native_edit_hwnd: 0,
                    native_edit_mode: 0,
                    native_edit_original: String::new(),
                    native_find_text: String::new(),
                    native_edit_suppress_change: false,
                    native_edit_suppress_blur: false,
                    native_suggest_hwnd: 0,
                    native_suggestions: Vec::new(),
                    native_suggest_selected: None,
                    native_menu_suppress_focus: false,
                    native_consent_prompted: false,
                    bootstrap_label: None,
                    native_permission_once: HashSet::new(),
                    native_paint_sig: 0,
                    native_edit_brush: 0,
                    native_edit_brush_color: 0,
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
                    browser_fullscreen: false,
                    html_fullscreen_tab: None,
                    fullscreen_before_html: false,
                    popup_burst: HashMap::new(),
                    native_find_count: None,
                    native_rename_group: None,
                }),
                db: Mutex::new(conn),
                args: Mutex::new(args.clone()),
                safe_mode,
                active_gpu_preset,
                downloads_dir,
                blocked_count: AtomicU64::new(0),
                main_thread: Mutex::new(Some(std::thread::current().id())),
                data_dir: data_dir.clone(),
                root_data_dir: root_data_dir.clone(),
                profile_name: profile_name.clone(),
                webview_data_dir: Mutex::new(webview_data_dir.clone()),
                filter_domains: RwLock::new(HashSet::new()),
                filter_exceptions: RwLock::new(HashSet::new()),
                vault: Mutex::new(VaultState::default()),
                incognito: Mutex::new(HashMap::new()),
                next_incognito_id: AtomicU64::new(1),
                task_samples: Mutex::new(HashMap::new()),
                task_sample_in_flight: AtomicBool::new(false),
                task_sample_cache: Mutex::new(None),
                favicon_cache: Mutex::new(HashMap::new()),
                favicon_pending: Mutex::new(HashSet::new()),
                ext_icon_cache: Mutex::new(HashMap::new()),
                pinned_ext_cache: Mutex::new(Vec::new()),
                self_weak: Mutex::new(None),
                app_mode,
                ephemeral_session,
                native_chrome: native_chrome_desired,
            });
            *state.self_weak.lock().unwrap() = Some(Arc::downgrade(&state));
            refresh_pinned_extensions(&state);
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

            {
                let state = state.clone();
                let app = handle.clone();
                std::thread::spawn(move || {
                    let profiles = list_profiles(&state.root_data_dir);
                    let workspaces =
                        load_workspaces(&state.db.lock().unwrap());
                    {
                        let mut inner = state.inner.lock().unwrap();
                        // Merge, never clobber: a profile/workspace
                        // created in the first moments must survive.
                        for p in profiles {
                            if !inner.profiles_cache.contains(&p) {
                                inner.profiles_cache.push(p);
                            }
                        }
                        for w in workspaces {
                            if !inner
                                .workspaces_cache
                                .iter()
                                .any(|x| x.name == w.name)
                            {
                                inner.workspaces_cache.push(w);
                            }
                        }
                    }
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
                .build()
                .map_err(|e| {
                    startup_log(&format!("window build FAILED: {e:?}"));
                    e
                })?;
            startup_log("window built");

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

            // --- native chrome strip (default on) ---
            // Created first: success means NO chrome webview is
            // created at all (no Vayuna UI renderer; internal/NTP
            // tabs are internal-* webviews, menus/omnibox native).
            // Failure leaves native_hwnd=0 and the chrome webview is
            // created below exactly as before (retry ladder kept).
            let mut strip_ok = false;
            if state.native_chrome {
                #[cfg(windows)]
                {
                    match window.hwnd() {
                        Ok(hwnd) => {
                            strip_ok = native_chrome_create(
                                &handle,
                                &state,
                                hwnd.0 as isize,
                                size.width as i32,
                                (base * scale).round() as i32,
                            );
                        }
                        Err(e) => startup_log(&format!(
                            "native chrome: main window HWND unavailable {e:?}; webview chrome fallback"
                        )),
                    }
                }
                #[cfg(not(windows))]
                startup_log("native chrome: Windows only; webview chrome fallback");
            }
            let native_mode = state.native_chrome && strip_ok;
            if native_mode {
                startup_log(
                    "native chrome active: chrome webview will NOT be created (bootstrap webview for extension sync, closed after dispatch)",
                );
            }

            // --- first webview: bootstrap (native) or chrome strip ---
            // First webview creation is where WebView2 environment
            // creation happens: bad browser args or a user-data folder
            // locked/mismatched by another process fail HERE
            // (ERROR_INVALID_STATE 0x8007139F when another Vayuna
            // instance holds the folder with different browser args —
            // e.g. preset changed while a window was open; there is
            // deliberately no single-instance lock because new-window
            // / move-tab are extra processes by design).
            // Retry ladder, each step logged with exact args:
            //  1. same args + same folder once more after a short
            //     delay (transient lock from a closing instance);
            //  2. same args (Fast preset preserved) + alternate
            //     folder (cookies/extensions unavailable, GPU args
            //     intact);
            //  3. BASE args + alternate folder (SAFE FALLBACK).
            // state.args / state.webview_data_dir are swapped to
            // whichever combination won, so every later webview uses
            // byte-identical args in that folder.
            let first_kind = if native_mode { "bootstrap" } else { "chrome" };
            let make_first = |args: &str, dir: &PathBuf| -> Result<tauri::Webview, String> {
                if native_mode {
                    // Hidden internal.html#newtab, 1x1: proves the
                    // args/folder combination and carries extension
                    // sync, then closes. Not a UI renderer.
                    create_bootstrap_webview(&handle, &state, args, dir)
                } else {
                    let b = WebviewBuilder::new(
                        CHROME_LABEL,
                        WebviewUrl::App("index.html".into()),
                    )
                    .additional_browser_args(args)
                    .data_directory(dir.clone())
                    .browser_extensions_enabled(true)
                    .on_navigation(|url| {
                        app_page_allowed(&url.to_string(), "/index.html")
                    })
                    .focused(false);
                    window
                        .add_child(
                            b,
                            LogicalPosition::new(0.0, 0.0),
                            LogicalSize::new(width, base),
                        )
                        .map_err(|e| e.to_string())
                }
            };
            let first_webview = match make_first(&args, &webview_data_dir) {
                Ok(c) => {
                    startup_log(&format!(
                        "{first_kind} webview created (preset={} args={args})", state.active_gpu_preset
                    ));
                    c
                }
                Err(e) => {
                    startup_log(&format!(
                        "{first_kind} webview FAILED: {e} args={args} folder={webview_data_dir:?}; another Vayuna instance may be running with different args — retrying same args+folder once"
                    ));
                    std::thread::sleep(Duration::from_millis(600));
                    match make_first(&args, &webview_data_dir) {
                        Ok(c) => {
                            startup_log(&format!(
                                "{first_kind} webview created on retry (transient folder lock)"
                            ));
                            c
                        }
                        Err(e2) => {
                            startup_log(&format!(
                                "{first_kind} webview retry FAILED: {e2}; trying same args in alternate folder"
                            ));
                            let alt_dir =
                                data_dir.join("webview2-fallback-folder");
                            let _ = std::fs::create_dir_all(&alt_dir);
                            match make_first(&args, &alt_dir) {
                                Ok(c) => {
                                    *state.webview_data_dir.lock().unwrap() =
                                        alt_dir;
                                    startup_log(&format!(
                                        "FALLBACK-FOLDER active: same args preserved (preset={} args={args}), alternate user-data folder (cookies/extensions from main folder unavailable this session; close other Vayuna instances and relaunch to return to the main folder)", state.active_gpu_preset
                                    ));
                                    c
                                }
                                Err(e3) => {
                                    startup_log(&format!(
                                        "{first_kind} webview alternate-folder FAILED: {e3}; trying BASE args"
                                    ));
                                    let safe_dir =
                                        data_dir.join("webview2-safe-fallback");
                                    let _ =
                                        std::fs::create_dir_all(&safe_dir);
                                    match make_first(BASE_ARGS, &safe_dir) {
                                        Ok(c) => {
                                            *state.args.lock().unwrap() =
                                                BASE_ARGS.to_string();
                                            *state
                                                .webview_data_dir
                                                .lock()
                                                .unwrap() = safe_dir;
                                            startup_log(&format!(
                                                "SAFE FALLBACK active: base args={BASE_ARGS}, alternate user-data folder (cookies/extensions from main folder unavailable this session)"
                                            ));
                                            c
                                        }
                                        Err(e4) => {
                                            startup_log(&format!(
                                                "{first_kind} webview safe fallback ALSO FAILED: {e4}"
                                            ));
                                            return Err(e4.into());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            };

            if !native_mode {
                hook_process_failed_com(&handle, &state, &first_webview, None);
            }

            // Side panel webview is created lazily on first toggle and
            // closed when toggled off, so it costs 0 RAM while unused.

            // Remember the chrome host HWND so the overlay can be raised
            // above content webviews created later.
            #[cfg(windows)]
            if !native_mode {
                let state = state.clone();
                let app_for_layout = handle.clone();
                let state_for_layout = state.clone();
                let _ = first_webview.with_webview(move |w| unsafe {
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
            let focus_app = handle.clone();
            window.on_window_event(move |event| match event {
                // UI renderer memory: chrome webview drops to LOW
                // memory target while the window is inactive/minimized
                // (pages its caches out), back to NORMAL on focus
                // before any interaction can happen. The strip is
                // always visible while active, so never LOW then —
                // that would jank suggestions/menus.
                WindowEvent::Focused(focused) => {
                    if let Some(chrome) = focus_app.get_webview(CHROME_LABEL) {
                        com_set_memory_target(&chrome, !focused);
                    }
                }
                WindowEvent::CloseRequested { .. } => {
                    // Final session state (hot-path persists are
                    // throttled; close always writes).
                    persist_session(&close_state);
                    // Clear-on-exit (opt-in): history rows now; cookies/
                    // cache via profile browsing-data clear. Best effort
                    // before the window goes away.
                    if close_state.inner.lock().unwrap().settings.clear_on_exit {
                        {
                            let conn = close_state.db.lock().unwrap();
                            let _ = conn.execute("DELETE FROM history", []);
                        }
                        #[cfg(windows)]
                        if let Some(profile) =
                            profile_webview(&close_app, &close_state)
                        {
                            let _ = profile.with_webview(move |w| unsafe {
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
                startup_log("extensions sync dispatched");
            }

            // --- load only the active tab; the rest stay Cold ---
            // Non-fatal: a failed first-tab webview must not close the
            // whole browser; chrome is up and the user can open a tab.
            if let Err(e) = activate_tab_internal(&handle, &state, active_id) {
                startup_log(&format!(
                    "first tab activation FAILED (continuing): {e}"
                ));
            } else {
                startup_log("first tab activated");
            }
            if !app_mode && state.inner.lock().unwrap().settings.side_panel_open {
                let _ = ensure_side_panel(&handle, &state);
            }
            layout(&handle, &state);
            let _ = window.set_focus();

            if native_mode {
                // Extension sync was dispatched through the bootstrap
                // webview (or skipped for ephemeral windows); close
                // it once the async profile work has had time to land.
                schedule_bootstrap_close(&handle, &state, Duration::from_secs(8));
                let (consent_done, active_url) = {
                    let inner = state.inner.lock().unwrap();
                    (
                        inner.settings.consent_done,
                        active_url_of(&inner).unwrap_or_default(),
                    )
                };
                if !consent_done {
                    // First launch: native consent menu (Accept /
                    // Restore from sync -> Settings / Later). The
                    // fallback frontend banner covers web chrome.
                    native_consent_prompt(&handle, &state);
                } else if active_url == NEW_TAB_URL {
                    // NTP: omnibox focused, like the web chrome did.
                    native_omnibox_focus(&handle, &state);
                }
            }

            spawn_sweeper(handle.clone(), state.clone());
            startup_log("setup done");
            Ok(())
        })
        .run(tauri::generate_context!());
    match &result {
        Ok(()) => startup_log("=== Vayuna exited normally"),
        Err(e) => startup_log(&format!("=== Vayuna run() failed: {e:?}")),
    }
    result.expect("error while running Vayuna");
}


#[cfg(test)]
mod gpu_args_tests {
    use super::{
        base64_encode, bookmarks_bar_visible, copy_dir_best_effort,
        crash_reload_allowed, dir_score, history_csv, host_of_uri_fast,
        process_failed_kind_name, process_failed_reason_name, CopyStats, Tab,
        TabState,
        is_blocked_host, manifest_options_path, manifest_popup_path,
        merge_browser_args, migrate_settings, netscape_bookmarks_html,
        normalize_settings, parse_filter_list, privacy_browser_args,
        sanitize_extra_args, shortcut_file_name, unique_download_path, Settings,
        cpu_percent_between, internal_tab_label, is_chrome_ui_source,
        match_tab_for_source,
        normalize_internal, task_group, task_kind_name,
        extension_sync_action, ExtensionSyncAction, browser_args,
    };
    use std::time::Duration;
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
            super::MEMORY_ARGS,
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
    fn fast_preset_is_default_and_merges_cleanly() {
        // New profiles default to Fast (stable); stored choices in
        // existing profiles are untouched (field present in JSON).
        let s = Settings::default();
        assert_eq!(s.gpu_preset, "maxfps");
        let merged = merge_browser_args(&[
            super::BASE_ARGS,
            super::MEMORY_ARGS,
            super::MAX_FPS_ARGS,
            &privacy_browser_args(&s),
        ]);
        assert!(merged.contains("--num-raster-threads=4"));
        assert!(merged.contains("SpareRendererForSitePerProcess"));
        assert!(merged.contains("--disable-back-forward-cache"));
        assert!(!merged.contains("renderer-process-limit"));
        assert!(merged.contains("CanvasOopRasterization"));
        assert!(merged.contains("MediaRouter"));
        assert!(merged.contains("CalculateNativeWinOcclusion"));
        assert_eq!(merged.matches("--enable-features=").count(), 1);
        assert_eq!(merged.matches("--disable-features=").count(), 1);
        // Refresh-following: no uncapping switches in Fast.
        assert!(!merged.contains("disable-gpu-vsync"));
        assert!(!merged.contains("disable-frame-rate-limit"));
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
    fn migration_copy_skips_caches_and_locks() {
        let base = std::env::temp_dir().join(format!(
            "vayuna-migration-test-{}",
            std::process::id()
        ));
        let src = base.join("EBWebView");
        let dst = base.join("out").join("EBWebView");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(src.join("Default").join("Cache")).unwrap();
        std::fs::create_dir_all(src.join("Default").join("Local Storage")).unwrap();
        std::fs::write(src.join("Default").join("Cookies"), b"cookies").unwrap();
        std::fs::write(
            src.join("Default").join("Local Storage").join("leveldb.log"),
            b"ls",
        )
        .unwrap();
        std::fs::write(src.join("Default").join("Cache").join("big"), b"cache").unwrap();
        std::fs::write(src.join("SingletonLock"), b"lock").unwrap();
        let mut stats = CopyStats::default();
        copy_dir_best_effort(&src, &dst, &mut stats);
        assert_eq!(stats.errors, 0);
        assert_eq!(stats.files, 2);
        assert!(dst.join("Default").join("Cookies").exists());
        assert!(!dst.join("Default").join("Cache").exists());
        assert!(!dst.join("SingletonLock").exists());
        let (bytes, files, _) = dir_score(&src);
        assert_eq!(files, 3); // Cookies + leveldb + SingletonLock (Cache skipped)
        assert!(bytes >= 11);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn crash_reload_budget_and_names() {
        let mut tab = Tab {
            id: 1,
            label: None,
            url: "https://example.com/".into(),
            title: "x".into(),
            pinned: false,
            group_id: None,
            state: TabState::Live,
            loading: false,
            audio: false,
            muted: false,
            scroll_y: 0.0,
            last_active: std::time::Instant::now(),
            pending_scroll: false,
            crashed: true,
            crash_reloads: 0,
            last_crash_reload: None,
        };
        assert!(crash_reload_allowed(&mut tab));
        assert!(crash_reload_allowed(&mut tab));
        assert!(!crash_reload_allowed(&mut tab));
        assert_eq!(process_failed_kind_name(6), "gpu-process-exited");
        assert_eq!(process_failed_kind_name(1), "render-process-exited");
        assert_eq!(process_failed_kind_name(99), "unknown-process-exited");
        assert_eq!(process_failed_reason_name(5), "out-of-memory");
    }

    #[test]
    fn task_manager_cpu_math_and_mapping() {
        // 1s wall, 0.5s CPU on 8 logical CPUs = 6.25% of total.
        let pct = cpu_percent_between(0, 5_000_000, Duration::from_secs(1), 8)
            .unwrap();
        assert!((pct - 6.25).abs() < 0.001);
        // Full machine busy clamps at 100; backwards/zero wall = None.
        assert_eq!(
            cpu_percent_between(0, 80_000_000, Duration::from_secs(1), 8),
            Some(100.0)
        );
        assert_eq!(
            cpu_percent_between(10, 5, Duration::from_secs(1), 8),
            None
        );
        assert_eq!(cpu_percent_between(0, 5, Duration::ZERO, 8), None);
        assert_eq!(task_kind_name(1), "renderer");
        assert_eq!(task_kind_name(4), "gpu");
        assert_eq!(task_kind_name(-1), "unknown");
        // Helium grouping: tabs/extensions vs browser processes.
        assert_eq!(task_group("Tab: SILENCIO", "renderer", Some(1)), "tabs");
        assert_eq!(task_group("Extension: uBlock Origin Lite", "renderer", None), "tabs");
        assert_eq!(task_group("Renderer: example.com", "renderer", None), "tabs");
        assert_eq!(task_group("Renderer (idle / spare)", "renderer", None), "browser");
        assert_eq!(task_group("Vayuna UI", "renderer", None), "browser");
        assert_eq!(task_group("GPU process", "gpu", None), "browser");
        assert_eq!(task_group("Vayuna (browser shell)", "browser", None), "browser");
        assert_eq!(task_group("WebView2 process", "unknown", None), "browser");
        assert!(is_chrome_ui_source("http://tauri.localhost/index.html"));
        assert!(is_chrome_ui_source("http://localhost:1420/index.html"));
        assert!(!is_chrome_ui_source("https://example.com/index.html/page"));
        // Internal-page tabs are tabs, not "Vayuna UI" (native mode
        // has no chrome UI renderer). Fragment may be stripped by
        // WebView2 frame sources; process-per-site shares one
        // renderer across internal tabs.
        assert!(!is_chrome_ui_source("http://localhost:1420/internal.html"));
        assert!(!is_chrome_ui_source("http://tauri.localhost/internal.html#taskmanager"));
        let itabs = vec![
            (1u64, "https://www.youtube.com/".to_string(), "YouTube".to_string()),
            (2u64, "about:blank".to_string(), "New tab".to_string()),
            (3u64, "vayuna://taskmanager".to_string(), "Task manager".to_string()),
        ];
        let (name, id, _, _, can_end) =
            internal_tab_label("http://localhost:1420/internal.html#taskmanager", &itabs).unwrap();
        assert_eq!((name.as_str(), id, can_end), ("Tab: Task manager", Some(3), true));
        let (name, id, _, _, can_end) =
            internal_tab_label("http://localhost:1420/internal.html", &itabs).unwrap();
        assert_eq!(name, "Tabs: New tab, Task manager");
        assert_eq!((id, can_end), (None, false));
        assert_eq!(task_group(&name, "renderer", None), "tabs");
        assert!(internal_tab_label("https://example.com/", &itabs).is_none());
        let tabs = vec![
            (1u64, "https://silencio.es/supermarket".to_string(), "SILENCIO".to_string()),
            (2u64, "https://example.com/a".to_string(), "A".to_string()),
            (3u64, "https://example.com/b".to_string(), "B".to_string()),
        ];
        // Exact URL wins; unique host matches; shared host = no guess.
        assert_eq!(
            match_tab_for_source("https://silencio.es/supermarket", &tabs)
                .map(|t| t.0),
            Some(1)
        );
        assert_eq!(
            match_tab_for_source("https://silencio.es/other", &tabs).map(|t| t.0),
            Some(1)
        );
        assert!(match_tab_for_source("https://example.com/c", &tabs).is_none());
        assert!(match_tab_for_source("https://elsewhere.test/", &tabs).is_none());
        assert_eq!(
            normalize_internal("vayuna://taskmanager").as_deref(),
            Some("vayuna://taskmanager")
        );
        assert_eq!(
            normalize_internal("vayuna:taskmanager").as_deref(),
            Some("vayuna://taskmanager")
        );
    }

    #[test]
    fn extension_removal_and_disable_stick() {
        use ExtensionSyncAction::*;
        // Built-ins never touched, whatever else is true.
        assert_eq!(extension_sync_action(true, true, None, true), Leave);
        // Removed (tombstoned): profile copy removed, never re-added
        // even if a registry row somehow reappears enabled.
        assert_eq!(extension_sync_action(false, true, None, true), RemoveFromProfile);
        assert_eq!(extension_sync_action(false, true, Some(true), true), RemoveFromProfile);
        assert_eq!(extension_sync_action(false, true, Some(true), false), Leave);
        // Unknown leftover in profile (other user-data folder): removed.
        assert_eq!(extension_sync_action(false, false, None, true), RemoveFromProfile);
        assert_eq!(extension_sync_action(false, false, None, false), Leave);
        // Disabled stays disabled; missing disabled is never re-added.
        assert_eq!(extension_sync_action(false, false, Some(false), true), SetEnabled(false));
        assert_eq!(extension_sync_action(false, false, Some(false), false), Leave);
        // Enabled: matched in profile, added when missing.
        assert_eq!(extension_sync_action(false, false, Some(true), true), SetEnabled(true));
        assert_eq!(extension_sync_action(false, false, Some(true), false), AddToProfile);
    }

    #[test]
    fn memory_saver_levels_and_migration() {
        // New-profile defaults are leaner.
        let d = Settings::default();
        assert_eq!((d.suspend_mins, d.discard_mins, d.max_loaded_tabs), (2, 15, 5));
        // Aggressive is the default level (ui_version 4).
        assert_eq!(d.memory_saver_level, "aggressive");
        assert!(!d.reduce_site_isolation);
        // Default (Aggressive): cap + per-site, no isolation weakening.
        let (args, _, _) = browser_args(&d);
        assert!(args.contains("--renderer-process-limit=6"));
        assert!(args.contains("--process-per-site"));
        assert!(args.contains("--disk-cache-size=268435456"));
        assert!(args.contains("--media-cache-size=67108864"));
        assert!(!args.contains("disable-site-isolation"));
        assert!(args.contains("SpareRendererForSitePerProcess"));
        assert_eq!(args.matches("--disable-features=").count(), 1);
        // Balanced: no renderer cap, no isolation weakening.
        let mut b = d.clone();
        b.memory_saver_level = "balanced".into();
        let (args, _, _) = browser_args(&b);
        assert!(!args.contains("renderer-process-limit"));
        assert!(!args.contains("process-per-site"));
        assert!(!args.contains("disk-cache-size"));
        assert!(!args.contains("disable-site-isolation"));
        let mut a = d.clone();
        let (args, _, _) = browser_args(&a);
        assert!(args.contains("--renderer-process-limit=6"));
        assert!(args.contains("--process-per-site"));
        assert!(!args.contains("disable-site-isolation"));
        // Reduced isolation only via explicit setting.
        a.reduce_site_isolation = true;
        let (args, _, _) = browser_args(&a);
        assert!(args.contains("--disable-site-isolation-trials"));
        assert_eq!(args.matches("--disable-features=").count(), 1);
        // v3 migration: exact old defaults move, customized stay.
        let json = r#"{"searchEngine":"duckduckgo","suspendMins":5,
            "discardMins":30,"maxLoadedTabs":8,"bookmarksBar":true,
            "adblock":true,"uiVersion":2,"accent":"neutral"}"#;
        let mut s: Settings = serde_json::from_str(json).unwrap();
        assert!(migrate_settings(&mut s));
        assert_eq!((s.suspend_mins, s.discard_mins, s.max_loaded_tabs), (2, 15, 5));
        assert_eq!(s.bookmarks_bar_mode, "newtab");
        // v4 migration: old Balanced default moves to Aggressive.
        assert_eq!(s.memory_saver_level, "aggressive");
        assert_eq!(s.ui_version, crate::CURRENT_UI_VERSION);
        // Re-picking Balanced after migration sticks (no re-run).
        s.memory_saver_level = "balanced".into();
        assert!(!migrate_settings(&mut s));
        assert_eq!(s.memory_saver_level, "balanced");
        let json2 = json.replace("\"maxLoadedTabs\":8", "\"maxLoadedTabs\":12");
        let mut s2: Settings = serde_json::from_str(&json2).unwrap();
        assert!(migrate_settings(&mut s2));
        assert_eq!((s2.suspend_mins, s2.discard_mins, s2.max_loaded_tabs), (5, 30, 12));
        // Invalid level normalized to the Aggressive default.
        s.memory_saver_level = "extreme".into();
        normalize_settings(&mut s);
        assert_eq!(s.memory_saver_level, "aggressive");
    }

    #[test]
    fn sanitize_strips_quotes_and_security_switches() {
        let cleaned = sanitize_extra_args(
            "--use-angle=gl \"--num-raster-threads=4\" --no-sandbox              --remote-debugging-port=9222 plain --enable-features=SkiaGraphite",
        );
        assert_eq!(cleaned, "--use-angle=gl --enable-features=SkiaGraphite");
        // Beta hardening: extension loading, JS flags, proxy, file
        // access and isolation-feature disables are all stripped.
        let cleaned = sanitize_extra_args(
            "--load-extension=C:/evil --js-flags=--expose-gc --proxy-server=127.0.0.1:8080 --allow-file-access-from-files --disable-features=IsolateOrigins,SitePerProcess --use-angle=d3d11",
        );
        assert_eq!(cleaned, "--use-angle=d3d11");
    }

    #[test]
    fn download_filename_cannot_traverse_or_reserve() {
        let dir = std::path::PathBuf::from("C:/Users/test/Downloads");
        assert_eq!(
            unique_download_path(&dir, ".."),
            dir.join("download")
        );
        assert_eq!(
            unique_download_path(&dir, "../evil.exe"),
            dir.join(".._evil.exe")
        );
        assert_eq!(
            unique_download_path(&dir, "CON.txt"),
            dir.join("_CON.txt")
        );
        assert_eq!(
            unique_download_path(&dir, "report.pdf..."),
            dir.join("report.pdf")
        );
    }
}
