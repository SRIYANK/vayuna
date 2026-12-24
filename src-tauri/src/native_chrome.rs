//! Native chrome UI (Phase 1 integration, behind VAYUNA_NATIVE_CHROME=1).
//!
//! Goal: replace the chrome WebView2 renderer (~60 MB private working set)
//! with native drawing in the shell process. This module is deliberately
//! self-contained: pure layout/hit-test/theme/menu code (unit-tested,
//! platform independent) plus a `cfg(windows)` GDI strip paint and a
//! generic native popup menu (`win::show_menu`), using only `windows`
//! crate features already in Cargo.toml (Win32_Foundation,
//! Win32_UI_WindowsAndMessaging, Win32_UI_Input_KeyboardAndMouse,
//! Win32_Graphics_Gdi). GDI + Segoe UI text and Segoe Fluent/MDL2 icon glyphs (see `icons`);
//! Direct2D/DirectWrite would need extra feature flags on the same
//! crate (no new dependency) if ever wanted; see
//! ~/workspace/browser-research/NATIVE-CHROME.md.
//!
//! Integrated in main.rs behind VAYUNA_NATIVE_CHROME=1 (env only in
//! Phase 1); webview chrome remains for panels/NTP and is the fallback
//! when the flag is off. Phase 1 saves 0 RAM by design.

#![allow(dead_code)]

// ---------------------------------------------------------------------------
// Geometry constants — must match the compact web chrome (style.css /
// main.rs CHROME_BASE=80, BOOKMARKS_BAR_HEIGHT=30, tab strip 36, toolbar 44).
// All values are logical pixels (DIPs); multiply by DPI scale at paint time.
// ---------------------------------------------------------------------------

pub const TAB_STRIP_H: f32 = 36.0;
pub const TOOLBAR_H: f32 = 44.0;
pub const BOOKMARKS_BAR_H: f32 = 30.0;
/// Bookmarks bar item geometry (Chrome-like, uncrowded): 24 DIP
/// pill centred in the 30 DIP bar, 16 DIP icon, 6 DIP icon/text
/// gap, 8 DIP side padding, 4 DIP between items.
pub const BOOKMARK_ITEM_H: f32 = 24.0;
pub const BOOKMARK_ITEM_GAP: f32 = 4.0;
pub const BOOKMARK_ITEM_PAD_X: f32 = 8.0;
pub const BOOKMARK_ICON_SIZE: f32 = 16.0;
pub const BOOKMARK_ICON_GAP: f32 = 6.0;
pub const BOOKMARK_ITEM_MAX_W: f32 = 190.0;
pub const BOOKMARK_OVERFLOW_W: f32 = 28.0;
/// Toolbar button pitch: 32 DIP hit area + 4 DIP gap, both sides,
/// so right-side icons are evenly spaced (user screenshot).
pub const TOOLBAR_BTN_GAP: f32 = 4.0;
pub const CHROME_BASE_H: f32 = TAB_STRIP_H + TOOLBAR_H; // 80
pub const TAB_MAX_W: f32 = 240.0;
pub const TAB_MIN_W: f32 = 56.0;
pub const TAB_H: f32 = 32.0;
pub const TAB_TOP_MARGIN: f32 = 4.0;
pub const TAB_RADIUS: f32 = 8.0;
pub const PINNED_TAB_W: f32 = 40.0;
pub const NEW_TAB_BTN_W: f32 = 26.0;
pub const WIN_CONTROL_W: f32 = 44.0;
pub const TOOLBAR_BTN_W: f32 = 32.0;
pub const OMNIBOX_H: f32 = 32.0;
pub const OMNIBOX_RADIUS: f32 = 16.0;
/// Tab close hit/hover disc (Chrome ~20 DIP) and the breathing room
/// title text must keep from it. The old 16 DIP disc 2 DIP from the
/// ellipsised title made "…" crowd/overlap the × (user crop).
pub const TAB_CLOSE_SIZE: f32 = 20.0;
pub const TAB_CLOSE_RIGHT_PAD: f32 = 6.0;
pub const TAB_TITLE_CLOSE_GAP: f32 = 8.0;
pub const TAB_FAVICON_SIZE: f32 = 16.0;
pub const TAB_FAVICON_X: f32 = 8.0;
pub const TAB_TITLE_X: f32 = 30.0;

// ---------------------------------------------------------------------------
// Professional icons: Segoe Fluent Icons (Win11) / Segoe MDL2 Assets
// (Win10) Private Use Area glyphs, drawn as text in the shell process.
// Replaces the hand-drawn GDI pen icons the user called out as looking
// "hand drawn" next to Thorium/Chrome. Codepoints verified against
// Microsoft's published Segoe MDL2 Assets / Segoe Fluent Icons tables
// (learn.microsoft.com, "Segoe MDL2 Assets icons" / "Segoe Fluent
// Icons font"); Fluent is a superset of MDL2 at the same codepoints
// for every glyph used here. Note E74C is OEM, not a puzzle piece —
// the real Puzzle glyph is EA86. win::draw_icon picks the font via
// EnumFontFamiliesExW: Fluent -> MDL2 -> Segoe UI Symbol fallback
// glyphs (only reached when neither icon font exists, i.e. pre-Win10).
// ---------------------------------------------------------------------------

pub mod icons {
    pub const BACK: &str = "\u{E72B}"; // Back
    pub const FORWARD: &str = "\u{E72A}"; // Forward
    pub const REFRESH: &str = "\u{E72C}"; // Refresh
    pub const STOP: &str = "\u{E711}"; // Cancel (stop-loading X, Chrome-style)
    pub const HOME: &str = "\u{E80F}"; // Home
    pub const LOCK: &str = "\u{E72E}"; // Lock
    pub const GLOBE: &str = "\u{E774}"; // Globe
    pub const INFO: &str = "\u{E946}"; // Info
    pub const STAR: &str = "\u{E734}"; // FavoriteStar (outline)
    pub const STAR_FILL: &str = "\u{E735}"; // FavoriteStarFill
    pub const BOOKMARKS: &str = "\u{E8A4}"; // Bookmarks
    pub const PUZZLE: &str = "\u{EA86}"; // Puzzle (extensions)
    pub const DOWNLOAD: &str = "\u{E896}"; // Download
    pub const MENU: &str = "\u{E700}"; // GlobalNavigationButton (hamburger)
    pub const ADD: &str = "\u{E710}"; // Add (new tab +)
    pub const CANCEL: &str = "\u{E711}"; // Cancel (tab close / menu close)
    pub const CHROME_CLOSE: &str = "\u{E8BB}"; // ChromeClose (window)
    pub const MINIMIZE: &str = "\u{E921}"; // ChromeMinimize
    pub const MAXIMIZE: &str = "\u{E922}"; // ChromeMaximize
    pub const RESTORE: &str = "\u{E923}"; // ChromeRestore
    pub const PIN: &str = "\u{E718}"; // Pin
    pub const UNPIN: &str = "\u{E77A}"; // Unpin
    pub const VOLUME: &str = "\u{E767}"; // Volume (audible tab)
    pub const MUTE: &str = "\u{E74F}"; // Mute
    pub const SEARCH: &str = "\u{E721}"; // Search / find
    pub const SETTINGS: &str = "\u{E713}"; // Setting (gear)
    pub const CHECK: &str = "\u{E73E}"; // CheckMark
    pub const HISTORY: &str = "\u{E81C}"; // History
    pub const INPRIVATE: &str = "\u{E727}"; // InPrivate
    pub const READING_LIST: &str = "\u{E7BC}"; // ReadingList
    pub const READING_MODE: &str = "\u{E736}"; // ReadingMode
    pub const TASK_MANAGER: &str = "\u{E9F3}"; // Process
    pub const LANGUAGE: &str = "\u{E775}"; // TimeLanguage (translate)
    pub const CONTACT: &str = "\u{E77B}"; // Contact (address fill)
    pub const LINK: &str = "\u{E71B}"; // Link (desktop shortcut)
    pub const OPEN_NEW_WINDOW: &str = "\u{E8A7}"; // OpenInNewWindow
    pub const NEW_WINDOW: &str = "\u{E78B}"; // NewWindow
    pub const SPLIT: &str = "\u{E90C}"; // DockLeft
    pub const SIDE_PANEL: &str = "\u{E90D}"; // DockRight
    pub const GROUP: &str = "\u{E902}"; // Group (workspaces / tab groups)
    pub const ZOOM_IN: &str = "\u{E8A3}"; // ZoomIn
    pub const ZOOM_OUT: &str = "\u{E71F}"; // ZoomOut
    pub const ZOOM: &str = "\u{E71E}"; // Zoom
    pub const PRINT: &str = "\u{E749}"; // Print
    pub const SAVE: &str = "\u{E74E}"; // Save
    pub const CAMERA: &str = "\u{E722}"; // Camera (screenshot)
    pub const VIDEO: &str = "\u{E714}"; // Video (picture in picture)
    pub const CODE: &str = "\u{E943}"; // Code (view source / devtools)
    pub const FULLSCREEN: &str = "\u{E740}"; // FullScreen
    pub const DELETE: &str = "\u{E74D}"; // Delete
    pub const COPY: &str = "\u{E8C8}"; // Copy (duplicate tab)
    pub const HIBERNATE: &str = "\u{E708}"; // QuietHours (moon)
    pub const NEVER_SLEEP: &str = "\u{E945}"; // LightningBolt
    pub const PAUSE: &str = "\u{E769}"; // Pause
    pub const PLAY: &str = "\u{E768}"; // Play
    pub const FOLDER: &str = "\u{E8B7}"; // Folder
    pub const CHEVRON_DOWN: &str = "\u{E70D}"; // ChevronDown (folder bar item)
    pub const FAVICON: &str = "\u{E737}"; // Favicon (suggestion fallback)
    pub const SWITCH_APPS: &str = "\u{E8F9}"; // SwitchApps (open-tab suggestion)
    pub const SYNC: &str = "\u{E895}"; // Sync (restore from sync)
    pub const EDIT: &str = "\u{E70F}"; // Edit (rename)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
}

// ---------------------------------------------------------------------------
// Theme — mirrors style.css variables (neutral default, dark/light).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color(pub u8, pub u8, pub u8);

impl Color {
    /// Linear blend toward `other` (t=0 self, t=1 other). Used to
    /// derive menu hover/disabled shades from the theme at paint time.
    pub fn blend(self, other: Color, t: f32) -> Color {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
        Color(mix(self.0, other.0), mix(self.1, other.1), mix(self.2, other.2))
    }
    /// Windows COLORREF is 0x00BBGGRR.
    pub fn to_colorref(self) -> u32 {
        (self.0 as u32) | ((self.1 as u32) << 8) | ((self.2 as u32) << 16)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ChromeTheme {
    pub strip_bg: Color,
    pub toolbar_bg: Color,
    pub active_tab_bg: Color,
    pub tab_hover_bg: Color,
    pub omnibox_bg: Color,
    pub text: Color,
    pub text_muted: Color,
    pub border: Color,
    pub accent: Color,
    pub close_hover_bg: Color,
}

impl ChromeTheme {
    pub fn dark_neutral() -> Self {
        Self {
            strip_bg: Color(0x1c, 0x1d, 0x1f),
            toolbar_bg: Color(0x2b, 0x2c, 0x2f),
            active_tab_bg: Color(0x2b, 0x2c, 0x2f),
            tab_hover_bg: Color(0x26, 0x27, 0x2a),
            omnibox_bg: Color(0x1c, 0x1d, 0x1f),
            text: Color(0xe8, 0xea, 0xed),
            text_muted: Color(0x9a, 0xa0, 0xa6),
            border: Color(0x3c, 0x40, 0x43),
            accent: Color(0xb8, 0xc0, 0xcc),
            close_hover_bg: Color(0xe8, 0x11, 0x23),
        }
    }
    pub fn light_neutral() -> Self {
        Self {
            strip_bg: Color(0xde, 0xe1, 0xe6),
            toolbar_bg: Color(0xff, 0xff, 0xff),
            active_tab_bg: Color(0xff, 0xff, 0xff),
            tab_hover_bg: Color(0xe8, 0xea, 0xed),
            omnibox_bg: Color(0xf0, 0xf2, 0xf5),
            text: Color(0x1f, 0x1f, 0x1f),
            text_muted: Color(0x5f, 0x63, 0x68),
            border: Color(0xda, 0xdc, 0xe0),
            accent: Color(0x5f, 0x63, 0x68),
            close_hover_bg: Color(0xe8, 0x11, 0x23),
        }
    }
}

/// On/off switch palette (Chrome-style, readable in both themes).
/// The neutral accent (#b8c0cc dark / #5f6368 light) as the ON track
/// read washed-out grey-on-grey with a white knob (user: "do good
/// on off colors"), so: saturated user accent wins; neutral falls
/// back to Chrome green. OFF is a neutral grey track with a light
/// knob; hover brightens, pressed darkens, dimmed blends to bg.
/// Returns (track, knob, knob_border).
pub fn toggle_colors(
    theme: &ChromeTheme,
    on: bool,
    hovered: bool,
    pressed: bool,
    dimmed: bool,
) -> (Color, Color, Color) {
    let light = theme.toolbar_bg.0 as u32 + theme.toolbar_bg.1 as u32 + theme.toolbar_bg.2 as u32
        > 384;
    let a = theme.accent;
    let saturated = a.0.max(a.1).max(a.2) as i32 - a.0.min(a.1).min(a.2) as i32 > 48;
    let (mut track, knob) = if on {
        let base = if saturated {
            // Dark-theme accents are pastel (white knob would vanish);
            // deepen toward black so the white knob reads.
            if light { a } else { a.blend(Color(0, 0, 0), 0.28) }
        } else if light {
            Color(0x13, 0x73, 0x33) // Chrome green, light
        } else {
            Color(0x1e, 0x8e, 0x3e) // Chrome green, dark
        };
        (base, Color(0xff, 0xff, 0xff))
    } else if light {
        (Color(0xbd, 0xc1, 0xc6), Color(0xff, 0xff, 0xff))
    } else {
        (Color(0x5f, 0x63, 0x68), Color(0xda, 0xdc, 0xe0))
    };
    if hovered && !pressed {
        track = track.blend(Color(0xff, 0xff, 0xff), 0.14);
    }
    if pressed {
        track = track.blend(Color(0, 0, 0), 0.16);
    }
    let border = if light && !on {
        Color(0x9a, 0xa0, 0xa6)
    } else {
        track.blend(Color(0, 0, 0), 0.25)
    };
    if dimmed {
        let bg = theme.toolbar_bg;
        return (track.blend(bg, 0.55), knob.blend(bg, 0.45), border.blend(bg, 0.55));
    }
    (track, knob, border)
}

// ---------------------------------------------------------------------------
// Layout — pure functions, unit-tested below.
// ---------------------------------------------------------------------------

/// Decoded favicon pixels: premultiplied BGRA, row-major, top-down
/// (WIC 32bppPBGRA). Shared via Arc so paint data clones are cheap.
#[derive(Debug, Clone)]
pub struct FaviconPixels {
    /// Process-unique id: key for the paint-side HBITMAP cache, so a
    /// decoded icon is uploaded to GDI once and every later repaint
    /// AlphaBlends the same bitmap (no per-paint DIB alloc/copy, no
    /// letter-disc flash between repaints).
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl FaviconPixels {
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            bgra,
        }
    }
}

/// Favicon rect inside a tab: 16 DIP, vertically centred; centred
/// horizontally too on pinned (icon-only) tabs.
pub fn tab_favicon_rect(tab: Rect, pinned: bool) -> Rect {
    let x = if pinned {
        tab.x + (tab.w - TAB_FAVICON_SIZE) / 2.0
    } else {
        tab.x + TAB_FAVICON_X
    };
    Rect::new(
        x,
        tab.y + (tab.h - TAB_FAVICON_SIZE) / 2.0,
        TAB_FAVICON_SIZE,
        TAB_FAVICON_SIZE,
    )
}

/// Title rect inside a tab: starts after the favicon, ends a full
/// TAB_TITLE_CLOSE_GAP before the close disc (plus room for the
/// audio indicator when present) so DT_END_ELLIPSIS never crowds
/// the ×. Narrow tabs without a close disc keep a small right pad.
pub fn tab_title_rect(tab: Rect, has_close: bool, audible: bool) -> Rect {
    let mut right_reserve = if has_close {
        TAB_CLOSE_RIGHT_PAD + TAB_CLOSE_SIZE + TAB_TITLE_CLOSE_GAP
    } else {
        8.0
    };
    if audible {
        right_reserve += 24.0;
    }
    Rect::new(
        tab.x + TAB_TITLE_X,
        tab.y,
        (tab.w - TAB_TITLE_X - right_reserve).max(0.0),
        tab.h,
    )
}

#[derive(Debug, Clone)]
pub struct TabInfo {
    pub id: u64,
    pub title: String,
    pub pinned: bool,
    pub active: bool,
    pub audible: bool,
    pub crashed: bool,
    pub favicon: Option<std::sync::Arc<FaviconPixels>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    Tab(u64),
    TabClose(u64),
    NewTabButton,
    Minimize,
    MaximizeRestore,
    CloseWindow,
    Back,
    Forward,
    Reload,
    Home,
    SiteInfo,
    Omnibox,
    BookmarkStar,
    BookmarksButton,
    ExtensionsButton,
    /// Index into PaintData::pinned_extensions (cap 6 shown).
    PinnedExtension(usize),
    DownloadsButton,
    MenuButton,
    Bookmark(usize),
    BookmarkOverflow,
    DragRegion,
    None,
}

#[derive(Debug, Clone)]
pub struct ChromeLayout {
    pub tab_rects: Vec<(u64, Rect)>,
    pub tab_close_rects: Vec<(u64, Rect)>,
    pub new_tab_btn: Rect,
    pub drag_region: Rect,
    pub win_min: Rect,
    pub win_max: Rect,
    pub win_close: Rect,
    pub back: Rect,
    pub forward: Rect,
    pub reload: Rect,
    pub home: Rect,
    pub omnibox: Rect,
    pub site_info: Rect,
    pub bookmark_star: Rect,
    pub bookmarks_btn: Rect,
    pub extensions_btn: Rect,
    pub pinned_ext_rects: Vec<(usize, Rect)>,
    pub downloads_btn: Rect,
    pub menu_btn: Rect,
    pub bookmarks_bar: Option<Rect>,
    pub bookmark_rects: Vec<(usize, Rect)>,
    /// >> button at the bar's right edge when entries overflow.
    pub bookmark_overflow_btn: Option<Rect>,
    /// First bar-entry index hidden behind the >> button.
    pub bookmark_overflow_start: Option<usize>,
    pub total_height: f32,
}

/// Width of one unpinned tab given strip width and tab counts.
/// Chrome behaviour: grow to TAB_MAX_W, shrink evenly, floor TAB_MIN_W
/// (below that the strip would scroll — Phase 1 keeps shrinking to fit so
/// the + button is never clipped, matching current web chrome).
pub fn tab_width(strip_w: f32, unpinned: usize, pinned: usize) -> f32 {
    if unpinned == 0 {
        return 0.0;
    }
    let reserved = pinned as f32 * PINNED_TAB_W
        + NEW_TAB_BTN_W
        + 3.0 * WIN_CONTROL_W
        + 16.0; // strip padding + gaps
    let avail = (strip_w - reserved).max(0.0);
    let w = avail / unpinned as f32;
    w.min(TAB_MAX_W).max(24.0)
}

pub fn compute_layout(
    window_w: f32,
    tabs: &[TabInfo],
    bookmarks_bar_visible: bool,
    show_home: bool,
    pinned_ext_count: usize,
) -> ChromeLayout {
    compute_layout_ex(window_w, tabs, bookmarks_bar_visible, show_home, pinned_ext_count, &[], &[])
}

/// Bookmark bar entries (top-level bookmarks + folder buttons, in
/// display order) with titles for width estimation and a parallel
/// is-folder flag. Entries that do not fit whole go behind the >>
/// overflow button (bookmark_overflow_start) — never half-cut at
/// the right edge (user screenshot: crowded truncated row).
pub fn compute_layout_ex(
    window_w: f32,
    tabs: &[TabInfo],
    bookmarks_bar_visible: bool,
    show_home: bool,
    pinned_ext_count: usize,
    bookmark_titles: &[String],
    bookmark_folders: &[bool],
) -> ChromeLayout {
    // --- tab strip ---
    let pinned = tabs.iter().filter(|t| t.pinned).count();
    let unpinned = tabs.len() - pinned;
    let tw = tab_width(window_w, unpinned, pinned);
    let mut x = 6.0;
    let mut tab_rects = Vec::with_capacity(tabs.len());
    let mut tab_close_rects = Vec::new();
    for t in tabs {
        let w = if t.pinned { PINNED_TAB_W } else { tw };
        let r = Rect::new(x, TAB_TOP_MARGIN, w, TAB_H);
        if !t.pinned && w >= 64.0 {
            tab_close_rects.push((
                t.id,
                Rect::new(
                    r.right() - TAB_CLOSE_RIGHT_PAD - TAB_CLOSE_SIZE,
                    r.y + (TAB_H - TAB_CLOSE_SIZE) / 2.0,
                    TAB_CLOSE_SIZE,
                    TAB_CLOSE_SIZE,
                ),
            ));
        }
        tab_rects.push((t.id, r));
        x += w + 2.0;
    }
    let new_tab_btn = Rect::new(x, TAB_TOP_MARGIN + 3.0, NEW_TAB_BTN_W, NEW_TAB_BTN_W);
    let win_close = Rect::new(window_w - WIN_CONTROL_W, 0.0, WIN_CONTROL_W, TAB_STRIP_H);
    let win_max = Rect::new(win_close.x - WIN_CONTROL_W, 0.0, WIN_CONTROL_W, TAB_STRIP_H);
    let win_min = Rect::new(win_max.x - WIN_CONTROL_W, 0.0, WIN_CONTROL_W, TAB_STRIP_H);
    let drag_region = Rect::new(
        new_tab_btn.right(),
        0.0,
        (win_min.x - new_tab_btn.right()).max(0.0),
        TAB_STRIP_H,
    );

    // --- toolbar ---
    let ty = TAB_STRIP_H + (TOOLBAR_H - TOOLBAR_BTN_W) / 2.0;
    let mut bx = 6.0;
    let btn = |bx: &mut f32| {
        let r = Rect::new(*bx, ty, TOOLBAR_BTN_W, TOOLBAR_BTN_W);
        *bx += TOOLBAR_BTN_W + TOOLBAR_BTN_GAP;
        r
    };
    let back = btn(&mut bx);
    let forward = btn(&mut bx);
    let reload = btn(&mut bx);
    let home = if show_home {
        btn(&mut bx)
    } else {
        Rect::new(bx, ty, 0.0, 0.0)
    };
    // Right-side buttons: menu, downloads, extensions, bookmarks, pinned exts.
    let mut rx = window_w - 6.0;
    let rbtn = |rx: &mut f32| {
        *rx -= TOOLBAR_BTN_W;
        let r = Rect::new(*rx, ty, TOOLBAR_BTN_W, TOOLBAR_BTN_W);
        *rx -= TOOLBAR_BTN_GAP;
        r
    };
    let menu_btn = rbtn(&mut rx);
    let downloads_btn = rbtn(&mut rx);
    let extensions_btn = rbtn(&mut rx);
    let bookmarks_btn = rbtn(&mut rx);
    let pinned_shown = pinned_ext_count.min(6);
    let pinned_ext_rects: Vec<(usize, Rect)> = (0..pinned_shown)
        .map(|i| {
            (
                i,
                Rect::new(
                    rx - (pinned_shown - i) as f32 * (TOOLBAR_BTN_W + TOOLBAR_BTN_GAP)
                        + TOOLBAR_BTN_GAP,
                    ty,
                    TOOLBAR_BTN_W,
                    TOOLBAR_BTN_W,
                ),
            )
        })
        .collect();
    rx -= pinned_shown as f32 * (TOOLBAR_BTN_W + TOOLBAR_BTN_GAP);
    // 8 DIP clear of the neighbouring buttons on both sides.
    let omnibox = Rect::new(
        bx + 4.0,
        TAB_STRIP_H + (TOOLBAR_H - OMNIBOX_H) / 2.0,
        (rx - bx - 8.0).max(80.0),
        OMNIBOX_H,
    );
    let site_info = Rect::new(omnibox.x + 2.0, omnibox.y + 2.0, 28.0, 28.0);
    let bookmark_star = Rect::new(omnibox.right() - 34.0, omnibox.y, 32.0, 32.0);

    let bookmarks_bar = if bookmarks_bar_visible {
        Some(Rect::new(0.0, CHROME_BASE_H, window_w, BOOKMARKS_BAR_H))
    } else {
        None
    };
    let mut bookmark_rects = Vec::new();
    let mut bookmark_overflow_btn = None;
    let mut bookmark_overflow_start = None;
    if bookmarks_bar_visible && !bookmark_titles.is_empty() {
        let width_of = |i: usize, title: &String| {
            let folder = bookmark_folders.get(i).copied().unwrap_or(false);
            let chevron = if folder { 16.0 } else { 0.0 };
            (BOOKMARK_ITEM_PAD_X * 2.0
                + BOOKMARK_ICON_SIZE
                + BOOKMARK_ICON_GAP
                + title.chars().count() as f32 * 6.2
                + chevron)
                .clamp(56.0, BOOKMARK_ITEM_MAX_W)
        };
        let widths: Vec<f32> = bookmark_titles
            .iter()
            .enumerate()
            .map(|(i, t)| width_of(i, t))
            .collect();
        let total: f32 =
            widths.iter().sum::<f32>() + BOOKMARK_ITEM_GAP * (widths.len() - 1) as f32;
        let avail = (window_w - 16.0).max(0.0);
        let overflow = total > avail;
        let limit = if overflow {
            window_w - 8.0 - BOOKMARK_OVERFLOW_W - BOOKMARK_ITEM_GAP
        } else {
            window_w - 8.0
        };
        let item_y = CHROME_BASE_H + (BOOKMARKS_BAR_H - BOOKMARK_ITEM_H) / 2.0;
        let mut bx = 8.0;
        for (i, w) in widths.iter().enumerate() {
            if bx + w > limit {
                if bookmark_rects.is_empty() && limit - bx >= 56.0 {
                    // One very long title in a narrow window: show it
                    // ellipsised rather than an empty bar + >> only.
                    bookmark_rects.push((i, Rect::new(bx, item_y, limit - bx, BOOKMARK_ITEM_H)));
                    if i + 1 < widths.len() {
                        bookmark_overflow_start = Some(i + 1);
                    }
                } else {
                    bookmark_overflow_start = Some(i);
                }
                break;
            }
            bookmark_rects.push((i, Rect::new(bx, item_y, *w, BOOKMARK_ITEM_H)));
            bx += w + BOOKMARK_ITEM_GAP;
        }
        if bookmark_overflow_start.is_some() {
            bookmark_overflow_btn = Some(Rect::new(
                window_w - 8.0 - BOOKMARK_OVERFLOW_W,
                item_y,
                BOOKMARK_OVERFLOW_W,
                BOOKMARK_ITEM_H,
            ));
        }
    }
    let total_height = CHROME_BASE_H
        + if bookmarks_bar_visible {
            BOOKMARKS_BAR_H
        } else {
            0.0
        };

    ChromeLayout {
        tab_rects,
        tab_close_rects,
        new_tab_btn,
        drag_region,
        win_min,
        win_max,
        win_close,
        back,
        forward,
        reload,
        home,
        omnibox,
        site_info,
        bookmark_star,
        bookmarks_btn,
        extensions_btn,
        pinned_ext_rects,
        downloads_btn,
        menu_btn,
        bookmarks_bar,
        bookmark_rects,
        bookmark_overflow_btn,
        bookmark_overflow_start,
        total_height,
    }
}

pub fn hit_test(layout: &ChromeLayout, px: f32, py: f32) -> HitTarget {
    for (id, r) in &layout.tab_close_rects {
        if r.contains(px, py) {
            return HitTarget::TabClose(*id);
        }
    }
    for (id, r) in &layout.tab_rects {
        if r.contains(px, py) {
            return HitTarget::Tab(*id);
        }
    }
    let checks: [(Rect, HitTarget); 14] = [
        (layout.new_tab_btn, HitTarget::NewTabButton),
        (layout.win_min, HitTarget::Minimize),
        (layout.win_max, HitTarget::MaximizeRestore),
        (layout.win_close, HitTarget::CloseWindow),
        (layout.back, HitTarget::Back),
        (layout.forward, HitTarget::Forward),
        (layout.reload, HitTarget::Reload),
        (layout.home, HitTarget::Home),
        (layout.site_info, HitTarget::SiteInfo),
        (layout.bookmark_star, HitTarget::BookmarkStar),
        (layout.bookmarks_btn, HitTarget::BookmarksButton),
        (layout.extensions_btn, HitTarget::ExtensionsButton),
        (layout.downloads_btn, HitTarget::DownloadsButton),
        (layout.menu_btn, HitTarget::MenuButton),
    ];
    for (r, t) in checks {
        if r.w > 0.0 && r.contains(px, py) {
            return t;
        }
    }
    for (i, r) in &layout.pinned_ext_rects {
        if r.contains(px, py) {
            return HitTarget::PinnedExtension(*i);
        }
    }
    if let Some(r) = &layout.bookmark_overflow_btn {
        if r.contains(px, py) {
            return HitTarget::BookmarkOverflow;
        }
    }
    for (i, r) in &layout.bookmark_rects {
        if r.contains(px, py) {
            return HitTarget::Bookmark(*i);
        }
    }
    if layout.omnibox.contains(px, py) {
        return HitTarget::Omnibox;
    }
    if layout.drag_region.contains(px, py) {
        return HitTarget::DragRegion;
    }
    HitTarget::None
}

/// One pinned extension shown as a toolbar icon in the native strip.
#[derive(Debug, Clone)]
pub struct PinnedExtension {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Decoded manifest icon; None = puzzle glyph fallback.
    pub icon: Option<std::sync::Arc<FaviconPixels>>,
}

/// Everything paint needs, built by main.rs from AppState per repaint.
#[derive(Debug, Clone)]
pub struct PaintData {
    pub tabs: Vec<TabInfo>,
    pub omnibox_text: String,
    /// EDIT control is up and owns the pill text: paint NO text
    /// (not even the placeholder) behind it. Painting the
    /// placeholder while editing made the address bar flicker
    /// between the typed text and "Search or type a URL" on every
    /// strip repaint.
    pub omnibox_editing: bool,
    /// Find-in-page match count while find EDIT is up (None = not
    /// finding / not counted yet). Painted muted at pill right.
    pub find_count: Option<i64>,
    pub theme: ChromeTheme,
    pub bookmarks_bar_visible: bool,
    pub bookmark_titles: Vec<String>,
    /// Parallel to bookmark_titles (same index = same bar entry;
    /// folder entries are None and paint the folder glyph).
    pub bookmark_favicons: Vec<Option<std::sync::Arc<FaviconPixels>>>,
    /// Parallel to bookmark_titles: entry is a folder button.
    pub bookmark_folders: Vec<bool>,
    /// 0 = info (internal/blank), 1 = lock (https), 2 = globe (http).
    pub site_icon_kind: u8,
    pub show_home: bool,
    pub maximized: bool,
    pub bookmarked: bool,
    pub loading: bool,
    pub download_progress: Option<f32>,
    pub hover: Option<HitTarget>,
    /// Button currently held down (pressed-state paint).
    pub pressed: Option<HitTarget>,
    /// Pinned extensions (first 6 drawn left of the bookmarks button;
    /// the rest stay reachable via the extensions menu).
    pub pinned_extensions: Vec<PinnedExtension>,
}

impl Default for PaintData {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            omnibox_text: String::new(),
            omnibox_editing: false,
            find_count: None,
            theme: ChromeTheme::dark_neutral(),
            bookmarks_bar_visible: false,
            bookmark_titles: Vec::new(),
            bookmark_favicons: Vec::new(),
            bookmark_folders: Vec::new(),
            site_icon_kind: 0,
            show_home: false,
            maximized: false,
            bookmarked: false,
            loading: false,
            download_progress: None,
            hover: None,
            pressed: None,
            pinned_extensions: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Native popup menu — pure types + layout/selection logic (unit-tested).
// The Win32 window lives in `win::show_menu`; main.rs builds a MenuConfig
// per menu (main menu, tab context, bookmarks, ...) and gets the picked
// item id back through the callback. All sizes DIPs unless noted.
// ---------------------------------------------------------------------------

pub const MENU_ITEM_H: f32 = 36.0;
pub const MENU_ITEM_SUB_H: f32 = 44.0; // row with a sub line
pub const MENU_SEPARATOR_H: f32 = 9.0;
pub const MENU_PAD_Y: f32 = 6.0; // top/bottom padding inside the popup
pub const MENU_RADIUS: f32 = 8.0;
pub const MENU_ICON_COL_W: f32 = 28.0;
pub const MENU_DEFAULT_W: f32 = 320.0;

#[derive(Debug, Clone)]
pub struct MenuItemDef {
    pub id: String,
    pub label: String,
    /// Optional second line (smaller, muted); makes the row 44 DIP.
    pub sub: String,
    /// Right-aligned muted shortcut text, e.g. "Ctrl+T" (display only).
    pub shortcut: String,
    /// Segoe Fluent/MDL2 PUA glyph (see `icons`) drawn in the 28 DIP
    /// icon column. Empty = blank column (always reserved, Chrome-style).
    pub icon: String,
    pub enabled: bool,
    pub separator: bool,
    /// Draws a checkmark in the icon column (replaces `icon`).
    pub checked: bool,
    /// Real site favicon for bookmark/suggestion rows; drawn in the
    /// icon column instead of `icon` when present.
    pub favicon: Option<std::sync::Arc<FaviconPixels>>,
    /// Paint label/icon muted (disabled extension) while the row
    /// stays selectable + its accessories stay clickable. Distinct
    /// from `enabled=false`, which kills selection entirely.
    pub dimmed: bool,
    /// On/off switch accessory at the row's right edge. Clicking it
    /// flips the state in place, fires the accessory callback with
    /// `toggle_id`, and keeps the menu open (Chrome extensions menu).
    pub toggle: Option<bool>,
    pub toggle_id: String,
    /// Pin/unpin button left of the toggle. Same stay-open contract,
    /// fires the accessory callback with `pin_id`.
    pub pin: Option<bool>,
    pub pin_id: String,
    /// Right-click on the row closes the menu delivering this id as
    /// the pick (main.rs opens the row's context menu). Empty = the
    /// old behaviour (right-click inside does nothing).
    pub context_id: String,
}

impl Default for MenuItemDef {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            sub: String::new(),
            shortcut: String::new(),
            icon: String::new(),
            enabled: true,
            separator: false,
            checked: false,
            favicon: None,
            dimmed: false,
            toggle: None,
            toggle_id: String::new(),
            pin: None,
            pin_id: String::new(),
            context_id: String::new(),
        }
    }
}

impl MenuItemDef {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            ..Default::default()
        }
    }
    pub fn separator() -> Self {
        Self {
            separator: true,
            enabled: false,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct MenuConfig {
    pub items: Vec<MenuItemDef>,
    /// Popup width in DIPs (<= 0 = MENU_DEFAULT_W).
    pub width: f32,
    pub theme: ChromeTheme,
    /// DPI scale (DPI / 96) of the owner window.
    pub scale: f32,
    /// Anchor in SCREEN pixels: the popup's top-left corner, or its
    /// top-right corner when `align_right`. Clamped into the monitor
    /// work area at show time.
    pub anchor_x: i32,
    pub anchor_y: i32,
    pub align_right: bool,
    /// Max popup height in DIPs; taller content scrolls (wheel +
    /// keyboard). <= 0 = fit content, capped to the work area.
    pub max_height: f32,
}

impl Default for MenuConfig {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            width: MENU_DEFAULT_W,
            theme: ChromeTheme::dark_neutral(),
            scale: 1.0,
            anchor_x: 0,
            anchor_y: 0,
            align_right: false,
            max_height: 0.0,
        }
    }
}

pub fn menu_item_height(item: &MenuItemDef) -> f32 {
    if item.separator {
        MENU_SEPARATOR_H
    } else if item.sub.is_empty() {
        MENU_ITEM_H
    } else {
        MENU_ITEM_SUB_H
    }
}

/// Sum of row heights, excluding top/bottom padding.
pub fn menu_rows_height(items: &[MenuItemDef]) -> f32 {
    items.iter().map(menu_item_height).sum()
}

/// Full popup height for the content (rows + padding), uncapped.
pub fn menu_content_height(items: &[MenuItemDef]) -> f32 {
    menu_rows_height(items) + 2.0 * MENU_PAD_Y
}

/// Popup height actually shown: content capped at `max_height`
/// (<= 0 = uncapped here; the Win32 layer also caps to the work area).
pub fn menu_visible_height(items: &[MenuItemDef], max_height: f32) -> f32 {
    let content = menu_content_height(items);
    if max_height > 0.0 {
        content.min(max_height)
    } else {
        content
    }
}

/// Y offset (DIPs, from the first row's top, padding excluded) of row
/// `index`'s top edge.
pub fn menu_row_top(items: &[MenuItemDef], index: usize) -> f32 {
    items.iter().take(index).map(menu_item_height).sum()
}

pub fn menu_selectable(item: &MenuItemDef) -> bool {
    !item.separator && item.enabled
}

/// Row index at `y` DIPs from the popup's top edge (padding included),
/// given the current scroll offset in DIPs. Returns separators/disabled
/// rows too (hover clears selection on them); None in the padding or
/// past the last row. Caller checks `menu_selectable`.
pub fn menu_hit_index(items: &[MenuItemDef], y: f32, scroll: f32) -> Option<usize> {
    let mut cy = y - MENU_PAD_Y + scroll;
    if cy < 0.0 {
        return None;
    }
    for (i, item) in items.iter().enumerate() {
        let h = menu_item_height(item);
        if cy < h {
            return Some(i);
        }
        cy -= h;
    }
    None
}

/// Move keyboard selection by `delta` rows (typically ±1, or a page),
/// skipping separators/disabled and wrapping at both ends. From no
/// selection, a positive delta picks the first selectable row, negative
/// the last. None when nothing is selectable.
pub fn menu_move_selection(
    items: &[MenuItemDef],
    current: Option<usize>,
    delta: i32,
) -> Option<usize> {
    let n = items.len();
    if n == 0 || !items.iter().any(menu_selectable) {
        return None;
    }
    let step: i32 = if delta < 0 { -1 } else { 1 };
    let mut remaining = delta.unsigned_abs().max(1);
    let mut idx = match current {
        Some(c) if c < n => c as i32,
        _ => {
            // Start just outside the list so the first step lands on the
            // first (or last) row.
            if step > 0 {
                -1
            } else {
                n as i32
            }
        }
    };
    loop {
        idx = (idx + step).rem_euclid(n as i32);
        if menu_selectable(&items[idx as usize]) {
            remaining -= 1;
            if remaining == 0 {
                return Some(idx as usize);
            }
        }
    }
}

/// First selectable row at/after `from` (wrapping), for Home/End.
pub fn menu_edge_selection(items: &[MenuItemDef], last: bool) -> Option<usize> {
    if last {
        items.iter().rposition(menu_selectable)
    } else {
        items.iter().position(menu_selectable)
    }
}

/// Type-ahead: next selectable row after `current` (wrapping, current
/// last) whose label starts with `ch`, case-insensitive.
pub fn menu_type_ahead(
    items: &[MenuItemDef],
    current: Option<usize>,
    ch: char,
) -> Option<usize> {
    let n = items.len();
    if n == 0 {
        return None;
    }
    let start = current.map(|c| c + 1).unwrap_or(0);
    (0..n).find_map(|k| {
        let i = (start + k) % n;
        let item = &items[i];
        let hit = menu_selectable(item)
            && item
                .label
                .chars()
                .next()
                .map(|c| c.eq_ignore_ascii_case(&ch))
                .unwrap_or(false);
        if hit {
            Some(i)
        } else {
            None
        }
    })
}

/// Largest legal scroll offset for a popup `visible_h` DIPs tall.
pub fn menu_max_scroll(items: &[MenuItemDef], visible_h: f32) -> f32 {
    (menu_rows_height(items) - (visible_h - 2.0 * MENU_PAD_Y)).max(0.0)
}

/// Adjust `scroll` the minimum amount so row `index` is fully inside
/// the visible row area of a popup `visible_h` DIPs tall; clamped to
/// the legal scroll range.
pub fn menu_ensure_visible(
    items: &[MenuItemDef],
    index: usize,
    scroll: f32,
    visible_h: f32,
) -> f32 {
    if index >= items.len() {
        return scroll.clamp(0.0, menu_max_scroll(items, visible_h));
    }
    let view_h = (visible_h - 2.0 * MENU_PAD_Y).max(0.0);
    let top = menu_row_top(items, index);
    let bottom = top + menu_item_height(&items[index]);
    let mut s = scroll;
    if top < s {
        s = top;
    } else if bottom > s + view_h {
        s = bottom - view_h;
    }
    s.clamp(0.0, menu_max_scroll(items, visible_h))
}


// --- menu scrollbar + row accessories (pure geometry, unit-tested) ---

/// Scrollbar hit/paint lane at the popup's right edge. Wide enough
/// to grab (the old 3 DIP thumb at w-6 was paint-only: clicks fell
/// through to the row underneath, which is why users could not
/// click/drag it).
pub const MENU_SCROLLBAR_W: f32 = 12.0;
pub const MENU_TOGGLE_W: f32 = 36.0;
pub const MENU_TOGGLE_H: f32 = 20.0;
pub const MENU_PIN_W: f32 = 28.0;

pub fn menu_scrollable(items: &[MenuItemDef], visible_h: f32) -> bool {
    menu_max_scroll(items, visible_h) > 0.0
}

/// Width rows may paint into: the scrollbar lane is reserved when
/// the menu scrolls so accessories/labels never slide under it.
pub fn menu_content_width(width: f32, scrollable: bool) -> f32 {
    if scrollable {
        (width - MENU_SCROLLBAR_W).max(0.0)
    } else {
        width
    }
}

pub fn menu_scrollbar_track(width: f32, visible_h: f32) -> Rect {
    Rect::new(
        width - MENU_SCROLLBAR_W,
        MENU_PAD_Y,
        MENU_SCROLLBAR_W,
        (visible_h - 2.0 * MENU_PAD_Y).max(0.0),
    )
}

/// Thumb rect, or None when everything fits. Thumb height is the
/// visible fraction of the track (min 28 DIP so it stays grabbable
/// on very long lists), positioned by scroll fraction.
pub fn menu_scrollbar_thumb(
    items: &[MenuItemDef],
    width: f32,
    visible_h: f32,
    scroll: f32,
) -> Option<Rect> {
    let max_scroll = menu_max_scroll(items, visible_h);
    if max_scroll <= 0.0 {
        return None;
    }
    let track = menu_scrollbar_track(width, visible_h);
    let content = menu_rows_height(items).max(1.0);
    let thumb_h = (track.h * track.h / content).clamp(28.0, track.h.max(28.0));
    let frac = (scroll / max_scroll).clamp(0.0, 1.0);
    Some(Rect::new(
        track.x + 3.0,
        track.y + (track.h - thumb_h) * frac,
        MENU_SCROLLBAR_W - 6.0,
        thumb_h,
    ))
}

/// Scroll offset for a thumb whose top edge is dragged to `thumb_y`
/// (DIPs from popup top). Inverse of menu_scrollbar_thumb.
pub fn menu_scroll_for_thumb_y(
    items: &[MenuItemDef],
    visible_h: f32,
    thumb_y: f32,
) -> f32 {
    let max_scroll = menu_max_scroll(items, visible_h);
    if max_scroll <= 0.0 {
        return 0.0;
    }
    let track = menu_scrollbar_track(0.0, visible_h);
    let content = menu_rows_height(items).max(1.0);
    let thumb_h = (track.h * track.h / content).clamp(28.0, track.h.max(28.0));
    let travel = (track.h - thumb_h).max(1.0);
    ((thumb_y - track.y) / travel).clamp(0.0, 1.0) * max_scroll
}

/// Toggle switch rect for a row whose top edge is `row_y` (already
/// scroll-adjusted) in a popup `width` DIPs wide.
pub fn menu_toggle_rect(row_y: f32, row_h: f32, width: f32, scrollable: bool) -> Rect {
    let cw = menu_content_width(width, scrollable);
    Rect::new(
        cw - 12.0 - MENU_TOGGLE_W,
        row_y + (row_h - MENU_TOGGLE_H) / 2.0,
        MENU_TOGGLE_W,
        MENU_TOGGLE_H,
    )
}

/// Pin button rect: immediately left of the toggle when both exist,
/// else at the toggle's slot.
pub fn menu_pin_rect(
    row_y: f32,
    row_h: f32,
    width: f32,
    scrollable: bool,
    has_toggle: bool,
) -> Rect {
    let cw = menu_content_width(width, scrollable);
    let right = if has_toggle {
        cw - 12.0 - MENU_TOGGLE_W - 4.0
    } else {
        cw - 12.0
    };
    Rect::new(
        right - MENU_PIN_W,
        row_y + (row_h - MENU_PIN_W) / 2.0,
        MENU_PIN_W,
        MENU_PIN_W,
    )
}

/// Right-edge space (DIPs) a row's accessories reserve, so label
/// text ellipsises before them instead of under them.
pub fn menu_accessory_reserve(item: &MenuItemDef) -> f32 {
    let mut w = 0.0;
    if item.toggle.is_some() {
        w += MENU_TOGGLE_W + 4.0;
    }
    if item.pin.is_some() {
        w += MENU_PIN_W + 4.0;
    }
    if w > 0.0 {
        w + 12.0
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAccessory {
    Toggle,
    Pin,
}

/// Which accessory (if any) of row `index` is under (`x`,`y`) DIPs
/// from the popup's top-left, given scroll + visible height.
pub fn menu_accessory_at(
    items: &[MenuItemDef],
    index: usize,
    x: f32,
    y: f32,
    width: f32,
    visible_h: f32,
    scroll: f32,
) -> Option<MenuAccessory> {
    let item = items.get(index)?;
    let row_y = MENU_PAD_Y + menu_row_top(items, index) - scroll;
    let row_h = menu_item_height(item);
    if y < row_y || y >= row_y + row_h {
        return None;
    }
    let scrollable = menu_scrollable(items, visible_h);
    if item.toggle.is_some() && menu_toggle_rect(row_y, row_h, width, scrollable).contains(x, y) {
        return Some(MenuAccessory::Toggle);
    }
    if item.pin.is_some()
        && menu_pin_rect(row_y, row_h, width, scrollable, item.toggle.is_some()).contains(x, y)
    {
        return Some(MenuAccessory::Pin);
    }
    None
}

// ---------------------------------------------------------------------------
// Windows GDI paint (Phase 1; Direct2D replaces this in Phase 2).
// main.rs owns the window procedure + input; this module paints.
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub mod win {
    use super::*;
    use std::cell::RefCell;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        AlphaBlend, BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
        CreateDIBSection, CreateFontW, CreatePen,
        CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse,
        EndPaint, EnumFontFamiliesExW, FillRect, GetMonitorInfoW, GetStockObject,
        IntersectClipRect, InvalidateRect, LineTo, LOGFONTW, MonitorFromPoint, MoveToEx,
        RestoreDC, RoundRect, SaveDC, SelectObject, TEXTMETRICW,
        SetBkMode,
        SetTextColor, SetWindowRgn, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
        DEFAULT_PITCH, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_RIGHT,
        DT_SINGLELINE, DT_VCENTER, HBITMAP, HDC, HFONT, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        NULL_BRUSH,
        AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, DIB_RGB_COLORS,
        RGBQUAD,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetCapture, ReleaseCapture, SetCapture, SetFocus, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME,
        VK_NEXT, VK_PRIOR, VK_RETURN, VK_SPACE, VK_TAB, VK_UP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowRect, IsIconic,
        IsWindow, KillTimer, LoadCursorW, RegisterClassExW, SetForegroundWindow, SetTimer,
        ShowWindow, CS_DBLCLKS, CS_DROPSHADOW, CS_HREDRAW, CS_VREDRAW, IDC_ARROW, SW_SHOW,
        WA_INACTIVE,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_CAPTURECHANGED, WM_CHAR, WM_DESTROY,
        WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL,
        WM_LBUTTONUP, WM_PAINT, WM_RBUTTONDOWN, WM_TIMER, WNDCLASSEXW, WNDPROC, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// DIP -> device px, rounded (truncation shaved a px off right/bottom
    /// edges at fractional scales and left flash slivers).
    fn px(v: f32, scale: f32) -> i32 {
        (v * scale).round() as i32
    }

    fn rect_px(r: Rect, scale: f32) -> RECT {
        RECT {
            left: px(r.x, scale),
            top: px(r.y, scale),
            right: px(r.right(), scale),
            bottom: px(r.bottom(), scale),
        }
    }

    /// Segoe UI at `size_dip` (negative height = em size), ClearType.
    unsafe fn make_font(size_dip: f32, scale: f32, weight: i32) -> HFONT {
        make_font_family("Segoe UI", size_dip, scale, weight)
    }

    unsafe fn make_font_family(family: &str, size_dip: f32, scale: f32, weight: i32) -> HFONT {
        let name = wide(family);
        CreateFontW(
            -px(size_dip, scale),
            0,
            0,
            0,
            weight,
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
    }


    thread_local! {
        /// Resolved icon font family: outer None = not probed yet,
        /// inner None = neither Fluent nor MDL2 installed.
        static ICON_FAMILY: std::cell::Cell<Option<Option<&'static str>>> =
            const { std::cell::Cell::new(None) };
    }

    unsafe extern "system" fn font_found_cb(
        _lf: *const LOGFONTW,
        _tm: *const TEXTMETRICW,
        _font_type: u32,
        lparam: LPARAM,
    ) -> i32 {
        *(lparam.0 as *mut bool) = true;
        0 // stop enumerating
    }

    unsafe fn font_family_exists(hdc: HDC, family: &str) -> bool {
        let mut lf = LOGFONTW {
            lfCharSet: DEFAULT_CHARSET,
            ..Default::default()
        };
        for (dst, src) in lf.lfFaceName.iter_mut().zip(family.encode_utf16()) {
            *dst = src;
        }
        let mut found = false;
        EnumFontFamiliesExW(
            hdc,
            &lf,
            Some(font_found_cb),
            LPARAM(&mut found as *mut bool as isize),
            0,
        );
        found
    }

    /// Segoe Fluent Icons (Win11) -> Segoe MDL2 Assets (Win10) ->
    /// None (Segoe UI Symbol fallback glyphs in draw_icon). Probed
    /// once per UI thread; paint always runs there.
    unsafe fn icon_family(hdc: HDC) -> Option<&'static str> {
        if let Some(cached) = ICON_FAMILY.with(|c| c.get()) {
            return cached;
        }
        let resolved = ["Segoe Fluent Icons", "Segoe MDL2 Assets"]
            .into_iter()
            .find(|f| font_family_exists(hdc, f));
        ICON_FAMILY.with(|c| c.set(Some(resolved)));
        resolved
    }

    /// Segoe UI Symbol stand-in for a PUA icon glyph, used only when
    /// neither icon font is installed (pre-Win10). Keeps every icon
    /// legible instead of tofu boxes; never reached on Win10/11.
    fn icon_fallback(glyph: &str) -> &'static str {
        match glyph {
            icons::BACK => "\u{2190}",
            icons::FORWARD => "\u{2192}",
            icons::REFRESH | icons::HISTORY | icons::SYNC => "\u{21BB}",
            icons::CANCEL | icons::CHROME_CLOSE => "\u{2715}",
            icons::HOME | icons::CONTACT => "\u{2302}",
            icons::LOCK => "\u{1F512}",
            icons::GLOBE | icons::LANGUAGE => "\u{1F310}",
            icons::INFO => "\u{2139}",
            icons::STAR | icons::READING_LIST => "\u{2606}",
            icons::STAR_FILL | icons::BOOKMARKS => "\u{2605}",
            icons::PUZZLE => "\u{1F9E9}",
            icons::DOWNLOAD => "\u{2193}",
            icons::MENU => "\u{2630}",
            icons::ADD | icons::ZOOM_IN => "\u{002B}",
            icons::MINIMIZE | icons::ZOOM_OUT => "\u{2212}",
            icons::MAXIMIZE | icons::FULLSCREEN => "\u{26F6}",
            icons::RESTORE | icons::NEW_WINDOW | icons::OPEN_NEW_WINDOW => "\u{2750}",
            icons::PIN | icons::UNPIN => "\u{1F4CC}",
            icons::VOLUME => "\u{266A}",
            icons::MUTE => "\u{1F507}",
            icons::SEARCH | icons::ZOOM => "\u{2315}",
            icons::SETTINGS => "\u{2699}",
            icons::CHECK => "\u{2713}",
            icons::INPRIVATE => "\u{25D0}",
            icons::READING_MODE | icons::GROUP | icons::SPLIT | icons::SIDE_PANEL => "\u{25A4}",
            icons::TASK_MANAGER => "\u{25A5}",
            icons::LINK => "\u{1F517}",
            icons::PRINT => "\u{2399}",
            icons::SAVE => "\u{1F4BE}",
            icons::CAMERA => "\u{1F4F7}",
            icons::VIDEO => "\u{25B6}",
            icons::CODE => "</>",
            icons::DELETE => "\u{1F5D1}",
            icons::COPY => "\u{29C9}",
            icons::HIBERNATE => "\u{263E}",
            icons::NEVER_SLEEP => "\u{26A1}",
            icons::PAUSE => "\u{275A}\u{275A}",
            icons::PLAY => "\u{25B6}",
            icons::FOLDER => "\u{1F4C1}",
            icons::FAVICON | icons::SWITCH_APPS => "\u{25A6}",
            _ => "\u{2022}",
        }
    }

    /// Draw one professional icon glyph centred in `r`. `size_dip` is
    /// the font em size; Fluent/MDL2 glyphs share one advance/origin
    /// grid, so DT_CENTER|DT_VCENTER lines every icon up identically
    /// (the old pen icons and mixed font glyphs never did). On-grid
    /// sizes per Microsoft guidance: 20 toolbar/menu, 16 site/audio/
    /// new-tab, 12 tab close, 10 caption buttons.
    pub unsafe fn draw_icon(
        hdc: HDC,
        r: Rect,
        glyph: &str,
        c: Color,
        scale: f32,
        size_dip: f32,
    ) {
        let (family, text) = match icon_family(hdc) {
            Some(f) => (f, glyph),
            None => ("Segoe UI Symbol", icon_fallback(glyph)),
        };
        let font = make_font_family(family, size_dip, scale, 400);
        draw_text(hdc, font, r, text, c, scale, DT_CENTER);
        let _ = DeleteObject(font.into());
    }

    unsafe fn fill(hdc: HDC, r: Rect, c: Color, scale: f32) {
        let brush = CreateSolidBrush(COLORREF(c.to_colorref()));
        let rc = rect_px(r, scale);
        FillRect(hdc, &rc, brush);
        let _ = DeleteObject(brush.into());
    }

    unsafe fn round_fill(hdc: HDC, r: Rect, radius: f32, c: Color, scale: f32) {
        let brush = CreateSolidBrush(COLORREF(c.to_colorref()));
        let pen = CreatePen(PS_SOLID, 1, COLORREF(c.to_colorref()));
        let old_b = SelectObject(hdc, brush.into());
        let old_p = SelectObject(hdc, pen.into());
        let _ = RoundRect(
            hdc,
            px(r.x, scale),
            px(r.y, scale),
            px(r.right(), scale),
            px(r.bottom(), scale),
            px(radius * 2.0, scale),
            px(radius * 2.0, scale),
        );
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(brush.into());
        let _ = DeleteObject(pen.into());
    }

    /// Rounded-rect outline only (menu border).
    unsafe fn round_outline(hdc: HDC, r: Rect, radius: f32, c: Color, scale: f32) {
        let pen = CreatePen(
            PS_SOLID,
            px(1.0, scale).max(1),
            COLORREF(c.to_colorref()),
        );
        let old_b = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        let old_p = SelectObject(hdc, pen.into());
        let _ = RoundRect(
            hdc,
            px(r.x, scale),
            px(r.y, scale),
            px(r.right(), scale),
            px(r.bottom(), scale),
            px(radius * 2.0, scale),
            px(radius * 2.0, scale),
        );
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(pen.into());
    }

    /// `w` is pen width in DIPs, scaled to device px (min 1).
    unsafe fn line(hdc: HDC, x1: f32, y1: f32, x2: f32, y2: f32, c: Color, scale: f32, w: f32) {
        let pen = CreatePen(PS_SOLID, px(w, scale).max(1), COLORREF(c.to_colorref()));
        let old = SelectObject(hdc, pen.into());
        let _ = MoveToEx(hdc, px(x1, scale), px(y1, scale), None);
        let _ = LineTo(hdc, px(x2, scale), px(y2, scale));
        SelectObject(hdc, old);
        let _ = DeleteObject(pen.into());
    }

    /// Single-line text, vertically centred, ellipsised. DT_NOPREFIX so
    /// '&' in titles/labels is literal, not a mnemonic underline.
    /// `align` is DT_CENTER / DT_RIGHT / DRAW_TEXT_FORMAT(0) for left.
    unsafe fn draw_text(
        hdc: HDC,
        font: HFONT,
        r: Rect,
        text: &str,
        c: Color,
        scale: f32,
        align: DRAW_TEXT_FORMAT,
    ) {
        let mut rc = rect_px(r, scale);
        if rc.right <= rc.left || text.is_empty() {
            return;
        }
        let old_font = SelectObject(hdc, font.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(c.to_colorref()));
        let mut w = wide(text);
        DrawTextW(
            hdc,
            &mut w,
            &mut rc,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX | align,
        );
        SelectObject(hdc, old_font);
    }

    thread_local! {
        /// favicon id -> cached DIB-section HBITMAP (as isize).
        /// Paint runs on the UI thread (strip + menus), so a
        /// thread_local cache is safe and needs no locking. Cap
        /// evicts oldest-first; eviction only costs one re-upload.
        static FAVICON_BITMAPS: RefCell<(Vec<u64>, std::collections::HashMap<u64, isize>)> =
            RefCell::new((Vec::new(), std::collections::HashMap::new()));
    }
    const FAVICON_BITMAP_CACHE_CAP: usize = 160;

    /// Cached HBITMAP for a favicon, uploading pixels on first use.
    /// Returns 0 when pixels are unusable. The bitmap lives in the
    /// cache; callers must not DeleteObject it.
    unsafe fn favicon_bitmap(hdc: HDC, fav: &FaviconPixels) -> isize {
        if fav.width == 0
            || fav.height == 0
            || fav.bgra.len() < (fav.width * fav.height * 4) as usize
        {
            return 0;
        }
        if let Some(bmp) = FAVICON_BITMAPS.with(|c| c.borrow().1.get(&fav.id).copied()) {
            return bmp;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: fav.width as i32,
                biHeight: -(fav.height as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            bmiColors: [RGBQUAD::default()],
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            return 0;
        };
        if bits.is_null() {
            let _ = DeleteObject(bmp.into());
            return 0;
        }
        std::ptr::copy_nonoverlapping(
            fav.bgra.as_ptr(),
            bits as *mut u8,
            (fav.width * fav.height * 4) as usize,
        );
        let raw = bmp.0 as isize;
        FAVICON_BITMAPS.with(|c| {
            let mut c = c.borrow_mut();
            if c.1.len() >= FAVICON_BITMAP_CACHE_CAP {
                // Evict oldest quarter, not everything: clearing all
                // made every visible favicon flash back to its letter
                // disc and refetch.
                let evict: Vec<u64> = c.0.drain(..FAVICON_BITMAP_CACHE_CAP / 4).collect();
                for id in evict {
                    if let Some(old) = c.1.remove(&id) {
                        let _ = DeleteObject(HBITMAP(old as *mut _).into());
                    }
                }
            }
            c.0.push(fav.id);
            c.1.insert(fav.id, raw);
        });
        raw
    }

    /// Draw a decoded favicon (premultiplied BGRA) into `r` with
    /// alpha, from the cached HBITMAP — same bitmap every repaint,
    /// drawn into the double buffer, so it cannot flicker or swap
    /// back to the letter disc once loaded. Returns false when
    /// pixels are unusable (caller falls back to the letter disc).
    pub unsafe fn draw_favicon(hdc: HDC, r: Rect, fav: &FaviconPixels, scale: f32) -> bool {
        draw_favicon_alpha(hdc, r, fav, scale, 255)
    }

    /// draw_favicon with a constant alpha (disabled pinned extension
    /// icons paint dimmed instead of vanishing).
    pub unsafe fn draw_favicon_alpha(
        hdc: HDC,
        r: Rect,
        fav: &FaviconPixels,
        scale: f32,
        alpha: u8,
    ) -> bool {
        let raw = favicon_bitmap(hdc, fav);
        if raw == 0 {
            return false;
        }
        let mem = CreateCompatibleDC(Some(hdc));
        let old = SelectObject(mem, HBITMAP(raw as *mut _).into());
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ok = AlphaBlend(
            hdc,
            px(r.x, scale),
            px(r.y, scale),
            px(r.w, scale).max(1),
            px(r.h, scale).max(1),
            mem,
            0,
            0,
            fav.width as i32,
            fav.height as i32,
            blend,
        )
        .as_bool();
        SelectObject(mem, old);
        let _ = DeleteDC(mem);
        ok
    }

    fn hover_bg(data: &PaintData, target: HitTarget) -> Option<Color> {
        if data.pressed == Some(target) {
            Some(data.theme.toolbar_bg.blend(data.theme.text, 0.18))
        } else if data.hover == Some(target) {
            Some(data.theme.toolbar_bg.blend(data.theme.text, 0.10))
        } else {
            None
        }
    }

    /// Paint the whole strip into `hdc` (already a memory DC when called
    /// via paint_window). Logical width in DIPs; scale = DPI/96.
    pub unsafe fn paint_chrome(hdc: HDC, window_w: f32, data: &PaintData, scale: f32) {
        let theme = &data.theme;
        let layout = compute_layout_ex(
            window_w,
            &data.tabs,
            data.bookmarks_bar_visible,
            data.show_home,
            data.pinned_extensions.len(),
            &data.bookmark_titles,
            &data.bookmark_folders,
        );
        // Segoe UI text 13.5 DIP; icons are Fluent/MDL2 glyphs via
        // draw_icon (own font), small 11.5 DIP letter discs.
        let font_text = make_font(13.5, scale, 400);
        let font_small = make_font(11.5, scale, 600);
        let font_bookmark = make_font(12.5, scale, 400);

        fill(hdc, Rect::new(0.0, 0.0, window_w, TAB_STRIP_H), theme.strip_bg, scale);
        fill(
            hdc,
            Rect::new(0.0, TAB_STRIP_H, window_w, TOOLBAR_H),
            theme.toolbar_bg,
            scale,
        );
        if let Some(bar) = layout.bookmarks_bar {
            fill(hdc, bar, theme.toolbar_bg, scale);
            // Subtle bottom separator so the bar reads as its own
            // strip above the page, not part of the toolbar.
            line(
                hdc,
                0.0,
                bar.bottom() - 0.5,
                window_w,
                bar.bottom() - 0.5,
                theme.border.blend(theme.toolbar_bg, 0.45),
                scale,
                1.0,
            );
        }

        // Tab separators first (under tab shapes): subtle vertical
        // rule between neighbouring inactive tabs, Chrome-style;
        // hidden next to the active/hovered tab whose shape already
        // separates it.
        for pair in data.tabs.windows(2).zip(layout.tab_rects.windows(2)) {
            let (tabs2, rects2) = pair;
            let (a, b) = (&tabs2[0], &tabs2[1]);
            let sep_x = rects2[1].1.x - 1.0;
            let near_active = a.active || b.active;
            let near_hover = data.hover == Some(HitTarget::Tab(a.id))
                || data.hover == Some(HitTarget::Tab(b.id));
            if !near_active && !near_hover {
                line(
                    hdc,
                    sep_x,
                    TAB_TOP_MARGIN + 8.0,
                    sep_x,
                    TAB_TOP_MARGIN + TAB_H - 8.0,
                    theme.border.blend(theme.strip_bg, 0.35),
                    scale,
                    1.0,
                );
            }
        }

        // Tabs
        for (t, (_, r)) in data.tabs.iter().zip(layout.tab_rects.iter()) {
            if t.active {
                // Active tab merges into toolbar: rounded top, square
                // bottom via overpainting the bottom corners, with a
                // hairline border on top/sides so it reads as a tab
                // shape against the strip (not a flat block).
                round_fill(hdc, *r, TAB_RADIUS, theme.active_tab_bg, scale);
                fill(
                    hdc,
                    Rect::new(r.x, r.bottom() - TAB_RADIUS, r.w, TAB_RADIUS),
                    theme.active_tab_bg,
                    scale,
                );
                let saved = SaveDC(hdc);
                IntersectClipRect(
                    hdc,
                    px(r.x, scale),
                    0,
                    px(r.right(), scale),
                    px(TAB_STRIP_H, scale),
                );
                round_outline(
                    hdc,
                    Rect::new(r.x + 0.5, r.y + 0.5, r.w - 1.0, r.h + TAB_RADIUS),
                    TAB_RADIUS,
                    theme.border.blend(theme.active_tab_bg, 0.45),
                    scale,
                );
                let _ = RestoreDC(hdc, saved);
                // Erase the outline's bottom edge: tab flows into
                // the toolbar with no seam.
                fill(
                    hdc,
                    Rect::new(r.x + 1.0, r.bottom() - 1.0, r.w - 2.0, 1.5),
                    theme.active_tab_bg,
                    scale,
                );
            } else if data.hover == Some(HitTarget::Tab(t.id)) {
                // Hover: inset pill (Chrome), not full-bleed.
                round_fill(
                    hdc,
                    Rect::new(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0),
                    TAB_RADIUS - 1.0,
                    theme.tab_hover_bg,
                    scale,
                );
            }
            // Favicon bitmap when cached; letter disc fallback. Both
            // occupy the same fixed rect, so arrival never shifts
            // the title.
            let fav_rect = tab_favicon_rect(*r, t.pinned);
            let drew_favicon = t
                .favicon
                .as_ref()
                .map(|f| draw_favicon(hdc, fav_rect, f, scale))
                .unwrap_or(false);
            if !drew_favicon {
                let disc = Rect::new(fav_rect.x - 1.0, fav_rect.y - 1.0, 18.0, 18.0);
                let disc_bg = theme.border.blend(theme.strip_bg, 0.25);
                let brush = CreateSolidBrush(COLORREF(disc_bg.to_colorref()));
                let pen = CreatePen(PS_SOLID, 1, COLORREF(disc_bg.to_colorref()));
                let ob = SelectObject(hdc, brush.into());
                let op = SelectObject(hdc, pen.into());
                let _ = Ellipse(
                    hdc,
                    px(disc.x, scale),
                    px(disc.y, scale),
                    px(disc.right(), scale),
                    px(disc.bottom(), scale),
                );
                SelectObject(hdc, ob);
                SelectObject(hdc, op);
                let _ = DeleteObject(brush.into());
                let _ = DeleteObject(pen.into());
                let letter = t
                    .title
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_else(|| "V".into());
                draw_text(hdc, font_small, disc, &letter, theme.text, scale, DT_CENTER);
            }
            let has_close = !t.pinned && r.w >= 64.0;
            if t.audible && !t.pinned {
                // Speaker indicator in the space tab_title_rect
                // reserves for it, left of the close disc.
                let ax = if has_close {
                    r.right() - TAB_CLOSE_RIGHT_PAD - TAB_CLOSE_SIZE - 20.0
                } else {
                    r.right() - 24.0
                };
                draw_icon(
                    hdc,
                    Rect::new(ax, r.y, 20.0, r.h),
                    icons::VOLUME,
                    theme.accent,
                    scale,
                    16.0,
                );
            }
            if !t.pinned {
                let label = if t.crashed { "Crashed \u{2014} reloading\u{2026}" } else { &t.title };
                let text_rect = tab_title_rect(*r, has_close, t.audible);
                draw_text(
                    hdc,
                    font_text,
                    text_rect,
                    label,
                    if t.crashed {
                        Color(0xf2, 0x8b, 0xa8)
                    } else if t.active {
                        theme.text
                    } else {
                        theme.text_muted
                    },
                    scale,
                    DRAW_TEXT_FORMAT(0),
                );
            }
        }
        for (id, r) in &layout.tab_close_rects {
            let hovered = data.hover == Some(HitTarget::TabClose(*id));
            if hovered {
                round_fill(hdc, *r, TAB_CLOSE_SIZE / 2.0, theme.border, scale);
            }
            let fg = if hovered { theme.text } else { theme.text_muted };
            draw_icon(hdc, *r, icons::CANCEL, fg, scale, 12.0);
        }
        if let Some(bg) = hover_bg(data, HitTarget::NewTabButton) {
            round_fill(hdc, layout.new_tab_btn, NEW_TAB_BTN_W / 2.0, bg, scale);
        }
        draw_icon(
            hdc,
            layout.new_tab_btn,
            icons::ADD,
            theme.text,
            scale,
            16.0,
        );

        // Window controls: Fluent/MDL2 caption glyphs (the same set
        // Windows itself uses), close hover red.
        for (rect, target) in [
            (layout.win_min, HitTarget::Minimize),
            (layout.win_max, HitTarget::MaximizeRestore),
            (layout.win_close, HitTarget::CloseWindow),
        ] {
            if data.hover == Some(target) {
                let bg = if target == HitTarget::CloseWindow {
                    theme.close_hover_bg
                } else {
                    theme.tab_hover_bg
                };
                fill(hdc, rect, bg, scale);
            }
            let fg = if data.hover == Some(HitTarget::CloseWindow)
                && target == HitTarget::CloseWindow
            {
                Color(0xff, 0xff, 0xff)
            } else {
                theme.text
            };
            let glyph = match target {
                HitTarget::Minimize => icons::MINIMIZE,
                HitTarget::MaximizeRestore if data.maximized => icons::RESTORE,
                HitTarget::MaximizeRestore => icons::MAXIMIZE,
                _ => icons::CHROME_CLOSE,
            };
            draw_icon(hdc, rect, glyph, fg, scale, 10.0);
        }

        // Toolbar buttons: hover disc + Fluent/MDL2 icon glyph,
        // one em size for all so the set lines up optically.
        for (rect, target) in [
            (layout.back, HitTarget::Back),
            (layout.forward, HitTarget::Forward),
            (layout.reload, HitTarget::Reload),
            (layout.home, HitTarget::Home),
            (layout.bookmarks_btn, HitTarget::BookmarksButton),
            (layout.extensions_btn, HitTarget::ExtensionsButton),
            (layout.downloads_btn, HitTarget::DownloadsButton),
            (layout.menu_btn, HitTarget::MenuButton),
        ] {
            if rect.w <= 0.0 {
                continue;
            }
            if let Some(bg) = hover_bg(data, target) {
                round_fill(hdc, rect, TOOLBAR_BTN_W / 2.0, bg, scale);
            }
            let glyph = match target {
                HitTarget::Back => icons::BACK,
                HitTarget::Forward => icons::FORWARD,
                HitTarget::Reload if data.loading => icons::STOP,
                HitTarget::Reload => icons::REFRESH,
                HitTarget::Home => icons::HOME,
                HitTarget::BookmarksButton => icons::BOOKMARKS,
                HitTarget::ExtensionsButton => icons::PUZZLE,
                HitTarget::DownloadsButton => icons::DOWNLOAD,
                _ => icons::MENU,
            };
            draw_icon(hdc, rect, glyph, theme.text, scale, 20.0);
        }
        // Pinned extension icons (cap 6): real manifest icon bitmap,
        // puzzle glyph fallback, dimmed when disabled. Click opens
        // the popup; right-click is handled in main.rs.
        for (i, r) in &layout.pinned_ext_rects {
            let Some(ext) = data.pinned_extensions.get(*i) else {
                continue;
            };
            if let Some(bg) = hover_bg(data, HitTarget::PinnedExtension(*i)) {
                round_fill(hdc, *r, TOOLBAR_BTN_W / 2.0, bg, scale);
            }
            let icon_rect = Rect::new(r.x + 6.0, r.y + 6.0, 20.0, 20.0);
            let drew = ext
                .icon
                .as_ref()
                .map(|f| {
                    draw_favicon_alpha(hdc, icon_rect, f, scale, if ext.enabled { 255 } else { 110 })
                })
                .unwrap_or(false);
            if !drew {
                draw_icon(
                    hdc,
                    *r,
                    icons::PUZZLE,
                    if ext.enabled { theme.text } else { theme.text_muted },
                    scale,
                    20.0,
                );
            }
        }
        // Download progress bar under the downloads button.
        if let Some(p) = data.download_progress {
            let r = layout.downloads_btn;
            fill(
                hdc,
                Rect::new(r.x + 3.0, r.bottom() - 3.0, (r.w - 6.0) * p.clamp(0.0, 1.0), 2.0),
                theme.accent,
                scale,
            );
        }

        // Omnibox pill: fill + hairline border; accent focus ring
        // while editing (EDIT up), border brightens on hover.
        round_fill(hdc, layout.omnibox, OMNIBOX_RADIUS, theme.omnibox_bg, scale);
        let omni_border = if data.omnibox_editing {
            theme.accent.blend(theme.omnibox_bg, 0.25)
        } else if data.hover == Some(HitTarget::Omnibox)
            || data.hover == Some(HitTarget::SiteInfo)
        {
            theme.border.blend(theme.text, 0.25)
        } else {
            theme.border.blend(theme.omnibox_bg, 0.35)
        };
        round_outline(
            hdc,
            Rect::new(
                layout.omnibox.x + 0.5,
                layout.omnibox.y + 0.5,
                layout.omnibox.w - 1.0,
                layout.omnibox.h - 1.0,
            ),
            OMNIBOX_RADIUS,
            omni_border,
            scale,
        );
        if let Some(bg) = hover_bg(data, HitTarget::SiteInfo) {
            round_fill(hdc, layout.site_info, 14.0, bg, scale);
        }
        let site_glyph = match data.site_icon_kind {
            1 => icons::LOCK,
            2 => icons::GLOBE,
            _ => icons::INFO,
        };
        draw_icon(
            hdc,
            layout.site_info,
            site_glyph,
            theme.text_muted,
            scale,
            16.0,
        );
        let omni_text = Rect::new(
            layout.omnibox.x + 36.0,
            layout.omnibox.y,
            (layout.omnibox.w - 72.0).max(0.0),
            layout.omnibox.h,
        );
        if !data.omnibox_editing {
            let (text, color) = if data.omnibox_text.is_empty() {
                ("Search or type a URL", theme.text_muted)
            } else {
                (data.omnibox_text.as_str(), theme.text)
            };
            draw_text(hdc, font_text, omni_text, text, color, scale, DRAW_TEXT_FORMAT(0));
        }
        if let Some(count) = data.find_count {
            let label = if count == 0 {
                "No matches".to_string()
            } else if count == 1 {
                "1 match".to_string()
            } else {
                format!("{count} matches")
            };
            draw_text(
                hdc,
                font_small,
                Rect::new(
                    layout.omnibox.right() - 132.0,
                    layout.omnibox.y,
                    92.0,
                    layout.omnibox.h,
                ),
                &label,
                theme.text_muted,
                scale,
                DT_RIGHT,
            );
        }
        if let Some(bg) = hover_bg(data, HitTarget::BookmarkStar) {
            round_fill(hdc, layout.bookmark_star, 16.0, bg, scale);
        }
        draw_icon(
            hdc,
            layout.bookmark_star,
            if data.bookmarked {
                icons::STAR_FILL
            } else {
                icons::STAR
            },
            if data.bookmarked {
                theme.accent
            } else {
                theme.text_muted
            },
            scale,
            20.0,
        );

        // Bookmarks bar items: 24 DIP pills, 16 DIP icon + 6 gap +
        // 12.5 DIP text, 8 DIP side padding. Icon slot is ALWAYS
        // reserved (real favicon, folder glyph, or letter disc) so
        // text never jumps sideways when a favicon arrives.
        for (i, r) in &layout.bookmark_rects {
            if let Some(bg) = hover_bg(data, HitTarget::Bookmark(*i)) {
                round_fill(hdc, *r, 6.0, bg, scale);
            }
            let folder = data.bookmark_folders.get(*i).copied().unwrap_or(false);
            let fav_rect = Rect::new(
                r.x + BOOKMARK_ITEM_PAD_X,
                r.y + (r.h - BOOKMARK_ICON_SIZE) / 2.0,
                BOOKMARK_ICON_SIZE,
                BOOKMARK_ICON_SIZE,
            );
            if folder {
                draw_icon(hdc, fav_rect, icons::FOLDER, theme.text_muted, scale, 16.0);
                // Chevron at the right edge: folder opens a menu.
                draw_icon(
                    hdc,
                    Rect::new(r.right() - 20.0, r.y, 16.0, r.h),
                    icons::CHEVRON_DOWN,
                    theme.text_muted,
                    scale,
                    12.0,
                );
            } else {
                let drew = data
                    .bookmark_favicons
                    .get(*i)
                    .and_then(|f| f.as_ref())
                    .map(|f| draw_favicon(hdc, fav_rect, f, scale))
                    .unwrap_or(false);
                if !drew {
                    let disc_bg = theme.border.blend(theme.toolbar_bg, 0.25);
                    let brush = CreateSolidBrush(COLORREF(disc_bg.to_colorref()));
                    let pen = CreatePen(PS_SOLID, 1, COLORREF(disc_bg.to_colorref()));
                    let ob = SelectObject(hdc, brush.into());
                    let op = SelectObject(hdc, pen.into());
                    let _ = Ellipse(
                        hdc,
                        px(fav_rect.x, scale),
                        px(fav_rect.y, scale),
                        px(fav_rect.right(), scale),
                        px(fav_rect.bottom(), scale),
                    );
                    SelectObject(hdc, ob);
                    SelectObject(hdc, op);
                    let _ = DeleteObject(brush.into());
                    let _ = DeleteObject(pen.into());
                    if let Some(title) = data.bookmark_titles.get(*i) {
                        let letter = title
                            .chars()
                            .next()
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_else(|| "B".into());
                        draw_text(hdc, font_small, fav_rect, &letter, theme.text, scale, DT_CENTER);
                    }
                }
            }
            if let Some(title) = data.bookmark_titles.get(*i) {
                let text_x = r.x + BOOKMARK_ITEM_PAD_X + BOOKMARK_ICON_SIZE + BOOKMARK_ICON_GAP;
                let text_right = r.right() - BOOKMARK_ITEM_PAD_X - if folder { 14.0 } else { 0.0 };
                draw_text(
                    hdc,
                    font_bookmark,
                    Rect::new(text_x, r.y, (text_right - text_x).max(0.0), r.h),
                    title,
                    theme.text,
                    scale,
                    DRAW_TEXT_FORMAT(0),
                );
            }
        }
        // Overflow >> button: proper pill, hover/pressed states.
        if let Some(r) = &layout.bookmark_overflow_btn {
            if let Some(bg) = hover_bg(data, HitTarget::BookmarkOverflow) {
                round_fill(hdc, *r, 6.0, bg, scale);
            }
            draw_text(
                hdc,
                font_bookmark,
                *r,
                "\u{bb}",
                theme.text_muted,
                scale,
                DT_CENTER,
            );
        }

        let _ = DeleteObject(font_text.into());
        let _ = DeleteObject(font_small.into());
        let _ = DeleteObject(font_bookmark.into());
    }

    /// WM_PAINT handler body: double-buffered paint of `data`.
    pub unsafe fn paint_window(hwnd: HWND, data: &PaintData, scale: f32) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let w = (ps.rcPaint.right - ps.rcPaint.left).max(1);
        let h = (ps.rcPaint.bottom - ps.rcPaint.top).max(1);
        // Full client size for layout width (rcPaint may be partial).
        let mut client = RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
        let cw = client.right.max(1);
        let ch = client.bottom.max(1);
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, cw, ch);
        let old = SelectObject(mem, bmp.into());
        // Clear the WHOLE bitmap first: paint_chrome covers the strip
        // exactly, but rounding/resize lag can leave a 1px sliver of
        // uninitialised bitmap flashing at the bottom/right edge.
        let clear = CreateSolidBrush(COLORREF(data.theme.toolbar_bg.to_colorref()));
        let full = RECT {
            left: 0,
            top: 0,
            right: cw,
            bottom: ch,
        };
        FillRect(mem, &full, clear);
        let _ = DeleteObject(clear.into());
        paint_chrome(mem, cw as f32 / scale, data, scale);
        // Blit ONLY the invalid region: full-strip blits on every
        // hover/favicon arrival repainted favicons/text the user
        // was looking at (visible flicker); the double buffer
        // already holds identical pixels outside rcPaint.
        let _ = BitBlt(
            hdc,
            ps.rcPaint.left,
            ps.rcPaint.top,
            w,
            h,
            Some(mem),
            ps.rcPaint.left,
            ps.rcPaint.top,
            SRCCOPY,
        );
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = (w, h);
        let _ = EndPaint(hwnd, &ps);
    }

    /// Register class (once per process; re-register is harmless) and
    /// create the child strip window with the caller's window procedure.
    /// Caller stores context via GWLP_USERDATA after creation.
    pub unsafe fn create_strip_window(
        parent: HWND,
        instance: HINSTANCE,
        width_px: i32,
        height_px: i32,
        wnd_proc: WNDPROC,
    ) -> Result<HWND, windows::core::Error> {
        let class_name = wide("VayunaNativeChrome");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: wnd_proc,
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            // WS_CLIPCHILDREN is load-bearing: without it the strip's
            // double-buffered BitBlt paints OVER the omnibox EDIT
            // child, then the EDIT repaints itself — the address
            // bar visibly flickered between painted text and typed
            // text on every state emit / title change.
            WINDOW_STYLE(
                WS_CHILD.0 | WS_VISIBLE.0 | WS_CLIPSIBLINGS.0 | WS_CLIPCHILDREN.0,
            ),
            0,
            0,
            width_px,
            height_px,
            Some(parent),
            None,
            Some(instance),
            None,
        )
    }

    // -----------------------------------------------------------------
    // Native popup menu (Phase 2). One menu at a time, owned WS_POPUP,
    // mouse capture + activation loss for outside-click dismissal,
    // keyboard navigation, wheel scroll. GDI paint, Segoe UI.
    //
    // Threading: show_menu/close_menu/menu_open must be called on the
    // thread that owns `owner` (the UI thread, from an input handler so
    // the popup can take foreground/focus). The callback fires exactly
    // once, on that thread: Some(id) on pick, None on any dismissal
    // (Esc, outside click, close_menu, replaced by a new menu, owner
    // moved/minimized/destroyed, or creation failure — in which case
    // show_menu returns false and the callback has already run).
    // The menu window is destroyed before the callback runs, so the
    // callback may immediately show another menu.
    // -----------------------------------------------------------------

    struct MenuState {
        config: MenuConfig,
        on_pick: Option<Box<dyn FnOnce(Option<String>) + Send>>,
        /// Stay-open accessory clicks (toggle/pin): fired with the
        /// accessory id after the item state flips in place; the
        /// menu does NOT close. None = accessories paint but the
        /// click is swallowed (still flips, for visual feedback).
        on_accessory: Option<Box<dyn FnMut(String) + Send>>,
        selected: Option<usize>,
        /// Accessory under the cursor (hover disc / switch brighten).
        hover_accessory: Option<(usize, MenuAccessory)>,
        pressed_accessory: Option<(usize, MenuAccessory)>,
        scrollbar_hover: bool,
        /// Thumb drag: grab offset (DIPs) from thumb top to cursor.
        scrollbar_drag: Option<f32>,
        scroll: f32, // DIPs
        width_dip: f32,
        height_dip: f32,
        scale: f32,
        hwnd: HWND,
        owner: HWND,
        owner_rect: RECT, // dismissal if the owner moves/resizes
    }

    thread_local! {
        static MENU: RefCell<Option<Box<MenuState>>> = const { RefCell::new(None) };
    }

    const MENU_TIMER_ID: usize = 1;

    pub fn menu_open() -> bool {
        MENU.with(|m| m.borrow().is_some())
    }

    /// Dismiss the open menu, if any (callback gets None). No-op when
    /// no menu is open. Call on owner move/resize if the timer poll in
    /// the menu proc is not prompt enough.
    pub unsafe fn close_menu() {
        finish_menu(None);
    }

    /// Take the state out first (so WM_DESTROY / WM_ACTIVATE /
    /// WM_CAPTURECHANGED re-entry during teardown is a no-op), destroy
    /// the window, then run the callback exactly once.
    unsafe fn finish_menu(result: Option<String>) {
        let state = MENU.with(|m| m.borrow_mut().take());
        let Some(mut state) = state else { return };
        if GetCapture() == state.hwnd {
            let _ = ReleaseCapture();
        }
        let _ = KillTimer(Some(state.hwnd), MENU_TIMER_ID);
        if IsWindow(Some(state.hwnd)).as_bool() {
            let _ = DestroyWindow(state.hwnd);
        }
        if let Some(cb) = state.on_pick.take() {
            cb(result);
        }
    }

    /// Show a popup menu. Returns true if shown; false on failure
    /// (empty items, window creation failed) — the callback has then
    /// already been invoked with None. Showing a menu while one is
    /// open closes the old one first (its callback gets None).
    pub unsafe fn show_menu(
        owner: HWND,
        instance: HINSTANCE,
        config: MenuConfig,
        on_pick: Box<dyn FnOnce(Option<String>) + Send>,
        on_accessory: Option<Box<dyn FnMut(String) + Send>>,
    ) -> bool {
        close_menu();
        if config.items.is_empty() {
            on_pick(None);
            return false;
        }
        let scale = if config.scale > 0.0 { config.scale } else { 1.0 };
        let width_dip = if config.width > 0.0 {
            config.width.max(160.0)
        } else {
            MENU_DEFAULT_W
        };

        // Monitor work area at the anchor, for clamping + height cap.
        let monitor = MonitorFromPoint(
            POINT {
                x: config.anchor_x,
                y: config.anchor_y,
            },
            MONITOR_DEFAULTTONEAREST,
        );
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT {
                left: config.anchor_x,
                top: config.anchor_y,
                right: config.anchor_x + px(width_dip, scale),
                bottom: config.anchor_y + 600,
            }
        };
        let work_h_dip = (work.bottom - work.top) as f32 / scale;
        let cap = if config.max_height > 0.0 {
            config.max_height.min(work_h_dip - 16.0)
        } else {
            work_h_dip - 16.0
        };
        let height_dip = menu_visible_height(&config.items, cap.max(MENU_ITEM_H));
        let w_px = px(width_dip, scale).max(1);
        let h_px = px(height_dip, scale).max(1);
        let mut x = if config.align_right {
            config.anchor_x - w_px
        } else {
            config.anchor_x
        };
        let mut y = config.anchor_y;
        x = x.clamp(work.left, (work.right - w_px).max(work.left));
        y = y.clamp(work.top, (work.bottom - h_px).max(work.top));

        let class_name = wide("VayunaNativeMenu");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            // CS_DROPSHADOW gives the popup its shadow; region rounds it.
            style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
            lpfnWndProc: Some(menu_wnd_proc),
            hInstance: instance,
            hCursor: match LoadCursorW(None, IDC_ARROW) {
                Ok(c) => c,
                Err(_) => {
                    on_pick(None);
                    return false;
                }
            },
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc); // re-register fails harmlessly
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(WS_POPUP.0),
            x,
            y,
            w_px,
            h_px,
            Some(owner), // owner window: stays above it, hides with it
            None,
            Some(instance),
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                on_pick(None);
                return false;
            }
        };
        // Rounded corners (region takes ownership of the HRGN).
        let rgn = CreateRoundRectRgn(
            0,
            0,
            w_px + 1,
            h_px + 1,
            px(MENU_RADIUS * 2.0, scale),
            px(MENU_RADIUS * 2.0, scale),
        );
        SetWindowRgn(hwnd, Some(rgn), true);

        let mut owner_rect = RECT::default();
        let _ = GetWindowRect(owner, &mut owner_rect);
        MENU.with(|m| {
            *m.borrow_mut() = Some(Box::new(MenuState {
                config,
                on_pick: Some(on_pick),
                on_accessory,
                selected: None,
                hover_accessory: None,
                pressed_accessory: None,
                scrollbar_hover: false,
                scrollbar_drag: None,
                scroll: 0.0,
                width_dip,
                height_dip,
                scale,
                hwnd,
                owner,
                owner_rect,
            }));
        });
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        // Capture: outside clicks land here (dismiss + swallow, like a
        // native menu) and hover keeps tracking outside the popup.
        SetCapture(hwnd);
        SetTimer(Some(hwnd), MENU_TIMER_ID, 200, None);
        let _ = InvalidateRect(Some(hwnd), None, false);
        true
    }

    unsafe fn paint_menu(hdc: HDC, st: &MenuState) {
        let theme = &st.config.theme;
        let scale = st.scale;
        let w = st.width_dip;
        let h = st.height_dip;
        let bg = theme.toolbar_bg;
        // Hover/disabled derived from the theme so dark and light both
        // read correctly (tab_hover_bg is darker than the menu bg in
        // the dark theme).
        let hover_bg = bg.blend(theme.text, 0.10);
        let disabled = theme.text_muted.blend(bg, 0.45);

        let font_label = make_font(14.0, scale, 400);
        let font_sub = make_font(12.0, scale, 400);
        let font_shortcut = make_font(12.5, scale, 400);

        fill(hdc, Rect::new(0.0, 0.0, w, h), bg, scale);
        let scrollable = menu_scrollable(&st.config.items, h);
        let cw = menu_content_width(w, scrollable);

        // Rows, clipped to the padded viewport so scrolled rows never
        // paint over the padding/border.
        let saved = SaveDC(hdc);
        IntersectClipRect(
            hdc,
            0,
            px(MENU_PAD_Y, scale),
            px(w, scale),
            px(h - MENU_PAD_Y, scale),
        );
        let mut row_y = MENU_PAD_Y - st.scroll;
        for (i, item) in st.config.items.iter().enumerate() {
            let rh = menu_item_height(item);
            let y = row_y;
            row_y += rh;
            if y + rh < MENU_PAD_Y || y > h - MENU_PAD_Y {
                continue;
            }
            if item.separator {
                line(
                    hdc,
                    12.0,
                    y + rh / 2.0,
                    cw - 12.0,
                    y + rh / 2.0,
                    theme.border,
                    scale,
                    1.0,
                );
                continue;
            }
            if st.selected == Some(i) && menu_selectable(item) {
                round_fill(hdc, Rect::new(4.0, y + 1.0, cw - 8.0, rh - 2.0), 6.0, hover_bg, scale);
            }
            // dimmed = disabled extension: muted paint, still
            // selectable so toggle/pin/right-click keep working.
            let fg = if item.enabled && !item.dimmed { theme.text } else { disabled };
            let muted = if item.enabled && !item.dimmed {
                theme.text_muted
            } else {
                disabled
            };
            // Icon column (checkmark replaces the icon when checked).
            let icon_rect = Rect::new(8.0, y, MENU_ICON_COL_W, rh);
            if item.checked {
                draw_icon(hdc, icon_rect, icons::CHECK, fg, scale, 20.0);
            } else if let Some(fav) = &item.favicon {
                let fav_rect = Rect::new(
                    icon_rect.x + (MENU_ICON_COL_W - 16.0) / 2.0,
                    y + (rh - 16.0) / 2.0,
                    16.0,
                    16.0,
                );
                if !draw_favicon_alpha(hdc, fav_rect, fav, scale, if item.dimmed { 110 } else { 255 })
                    && !item.icon.is_empty()
                {
                    draw_icon(hdc, icon_rect, &item.icon, muted, scale, 20.0);
                }
            } else if !item.icon.is_empty() {
                draw_icon(hdc, icon_rect, &item.icon, muted, scale, 20.0);
            }
            // Label (+ sub line), reserving room for the shortcut.
            let label_x = 8.0 + MENU_ICON_COL_W + 4.0;
            let shortcut_w = if item.shortcut.is_empty() {
                0.0
            } else {
                (item.shortcut.chars().count() as f32 * 7.0 + 20.0).min(w * 0.45)
            };
            let label_w =
                (cw - label_x - 16.0 - shortcut_w - menu_accessory_reserve(item)).max(0.0);
            if item.sub.is_empty() {
                draw_text(
                    hdc,
                    font_label,
                    Rect::new(label_x, y, label_w, rh),
                    &item.label,
                    fg,
                    scale,
                    DRAW_TEXT_FORMAT(0),
                );
            } else {
                draw_text(
                    hdc,
                    font_label,
                    Rect::new(label_x, y + 3.0, label_w, 20.0),
                    &item.label,
                    fg,
                    scale,
                    DRAW_TEXT_FORMAT(0),
                );
                draw_text(
                    hdc,
                    font_sub,
                    Rect::new(label_x, y + 23.0, label_w, 18.0),
                    &item.sub,
                    muted,
                    scale,
                    DRAW_TEXT_FORMAT(0),
                );
            }
            if !item.shortcut.is_empty() {
                draw_text(
                    hdc,
                    font_shortcut,
                    Rect::new(cw - 16.0 - shortcut_w, y, shortcut_w, rh),
                    &item.shortcut,
                    muted,
                    scale,
                    DT_RIGHT,
                );
            }
            // Pin button (left of toggle): accent when pinned.
            if let Some(pinned) = item.pin {
                let pr = menu_pin_rect(y, rh, w, scrollable, item.toggle.is_some());
                if st.hover_accessory == Some((i, MenuAccessory::Pin)) {
                    round_fill(hdc, pr, MENU_PIN_W / 2.0, hover_bg, scale);
                }
                draw_icon(
                    hdc,
                    pr,
                    if pinned { icons::PIN } else { icons::UNPIN },
                    if pinned { theme.accent } else { theme.text_muted },
                    scale,
                    16.0,
                );
            }
            // On/off switch: proper Chrome palette via
            // toggle_colors (green/saturated-accent ON + white knob,
            // grey OFF), hover brighten, pressed darken, knob
            // border + soft shadow so it reads as a switch, not a
            // grey pill (user: "do good on off colors").
            if let Some(on) = item.toggle {
                let tr = menu_toggle_rect(y, rh, w, scrollable);
                let hovered = st.hover_accessory == Some((i, MenuAccessory::Toggle));
                let pressed = st.pressed_accessory == Some((i, MenuAccessory::Toggle));
                let (track, knob_color, knob_border) =
                    toggle_colors(theme, on, hovered, pressed, item.dimmed && !on);
                round_fill(hdc, tr, MENU_TOGGLE_H / 2.0, track, scale);
                round_outline(
                    hdc,
                    Rect::new(tr.x + 0.5, tr.y + 0.5, tr.w - 1.0, tr.h - 1.0),
                    MENU_TOGGLE_H / 2.0,
                    track.blend(Color(0, 0, 0), 0.22),
                    scale,
                );
                let knob_d = MENU_TOGGLE_H - 4.0;
                let knob_x = if on {
                    tr.right() - 2.0 - knob_d
                } else {
                    tr.x + 2.0
                };
                let knob = Rect::new(knob_x, tr.y + 2.0, knob_d, knob_d);
                // Soft shadow under the knob.
                let shadow = Rect::new(knob.x, knob.y + 1.0, knob.w, knob.h);
                let sbrush = CreateSolidBrush(COLORREF(
                    track.blend(Color(0, 0, 0), 0.35).to_colorref(),
                ));
                let spen = CreatePen(
                    PS_SOLID,
                    1,
                    COLORREF(track.blend(Color(0, 0, 0), 0.35).to_colorref()),
                );
                let ob = SelectObject(hdc, sbrush.into());
                let op = SelectObject(hdc, spen.into());
                let _ = Ellipse(
                    hdc,
                    px(shadow.x, scale),
                    px(shadow.y, scale),
                    px(shadow.right(), scale),
                    px(shadow.bottom(), scale),
                );
                let brush = CreateSolidBrush(COLORREF(knob_color.to_colorref()));
                let pen = CreatePen(PS_SOLID, 1, COLORREF(knob_border.to_colorref()));
                SelectObject(hdc, brush.into());
                SelectObject(hdc, pen.into());
                let _ = Ellipse(
                    hdc,
                    px(knob.x, scale),
                    px(knob.y, scale),
                    px(knob.right(), scale),
                    px(knob.bottom(), scale),
                );
                SelectObject(hdc, ob);
                SelectObject(hdc, op);
                let _ = DeleteObject(sbrush.into());
                let _ = DeleteObject(spen.into());
                let _ = DeleteObject(brush.into());
                let _ = DeleteObject(pen.into());
            }
        }
        let _ = RestoreDC(hdc, saved);

        // Scrollbar: track lane + thumb, hover/drag brighten. The
        // lane is a real hit area (drag thumb, click track to page).
        if let Some(thumb) = menu_scrollbar_thumb(&st.config.items, w, h, st.scroll) {
            let track = menu_scrollbar_track(w, h);
            round_fill(
                hdc,
                Rect::new(track.x + 3.0, track.y, MENU_SCROLLBAR_W - 6.0, track.h),
                3.0,
                theme.border.blend(bg, 0.55),
                scale,
            );
            let thumb_color = if st.scrollbar_drag.is_some() {
                theme.text_muted.blend(theme.text, 0.35)
            } else if st.scrollbar_hover {
                theme.text_muted.blend(theme.text, 0.15)
            } else {
                theme.text_muted.blend(bg, 0.25)
            };
            round_fill(hdc, thumb, 3.0, thumb_color, scale);
        }

        round_outline(
            hdc,
            Rect::new(0.5, 0.5, w - 1.0, h - 1.0),
            MENU_RADIUS,
            theme.border,
            scale,
        );
        let _ = DeleteObject(font_label.into());
        let _ = DeleteObject(font_sub.into());
        let _ = DeleteObject(font_shortcut.into());
    }

    fn menu_point(lparam: LPARAM) -> (i32, i32) {
        (
            (lparam.0 & 0xffff) as u16 as i16 as i32,
            ((lparam.0 >> 16) & 0xffff) as u16 as i16 as i32,
        )
    }

    /// Mutate the open menu's selection/scroll; returns true if a
    /// repaint is needed. Borrow is never held across finish_menu.
    unsafe fn menu_update(hwnd: HWND, f: impl FnOnce(&mut MenuState) -> bool) {
        let repaint = MENU.with(|m| {
            m.borrow_mut()
                .as_deref_mut()
                .map(|st| st.hwnd == hwnd && f(st))
                .unwrap_or(false)
        });
        if repaint {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    unsafe extern "system" fn menu_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                let cw = client.right.max(1);
                let ch = client.bottom.max(1);
                let mem = CreateCompatibleDC(Some(hdc));
                let bmp = CreateCompatibleBitmap(hdc, cw, ch);
                let old = SelectObject(mem, bmp.into());
                MENU.with(|m| {
                    if let Some(st) = m.borrow().as_deref() {
                        if st.hwnd == hwnd {
                            paint_menu(mem, st);
                        }
                    }
                });
                let pw = (ps.rcPaint.right - ps.rcPaint.left).max(1);
                let ph = (ps.rcPaint.bottom - ps.rcPaint.top).max(1);
                let _ = BitBlt(
                    hdc,
                    ps.rcPaint.left,
                    ps.rcPaint.top,
                    pw,
                    ph,
                    Some(mem),
                    ps.rcPaint.left,
                    ps.rcPaint.top,
                    SRCCOPY,
                );
                SelectObject(mem, old);
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(mem);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_MOUSEMOVE => {
                let (mx, my) = menu_point(lparam);
                menu_update(hwnd, |st| {
                    let x = mx as f32 / st.scale;
                    let y = my as f32 / st.scale;
                    // Thumb drag owns the cursor until button-up.
                    if let Some(grab) = st.scrollbar_drag {
                        let new = menu_scroll_for_thumb_y(
                            &st.config.items,
                            st.height_dip,
                            y - grab,
                        );
                        let changed = (new - st.scroll).abs() > 0.01;
                        st.scroll = new;
                        st.selected = None;
                        st.hover_accessory = None;
                        return changed;
                    }
                    let inside = mx >= 0
                        && my >= 0
                        && x < st.width_dip
                        && y < st.height_dip;
                    let on_scrollbar = inside
                        && menu_scrollable(&st.config.items, st.height_dip)
                        && menu_scrollbar_track(st.width_dip, st.height_dip).contains(x, y);
                    let hit = if inside && !on_scrollbar {
                        menu_hit_index(&st.config.items, y, st.scroll)
                            .filter(|&i| menu_selectable(&st.config.items[i]))
                    } else {
                        None
                    };
                    let accessory = hit.and_then(|i| {
                        menu_accessory_at(
                            &st.config.items,
                            i,
                            x,
                            y,
                            st.width_dip,
                            st.height_dip,
                            st.scroll,
                        )
                        .map(|a| (i, a))
                    });
                    let changed = hit != st.selected
                        || accessory != st.hover_accessory
                        || on_scrollbar != st.scrollbar_hover;
                    st.selected = hit;
                    st.hover_accessory = accessory;
                    st.scrollbar_hover = on_scrollbar;
                    changed
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (mx, my) = menu_point(lparam);
                // Decide under the borrow, act after it is dropped.
                // Accessory clicks flip state in place and keep the
                // menu open; the callback fires after the borrow.
                enum Act {
                    Dismiss,
                    Pick(String),
                    Accessory(String),
                    Ignore,
                }
                let act = MENU.with(|m| {
                    let mut b = m.borrow_mut();
                    let Some(st) = b.as_deref_mut().filter(|st| st.hwnd == hwnd) else {
                        return Act::Ignore;
                    };
                    let x = mx as f32 / st.scale;
                    let y = my as f32 / st.scale;
                    let inside = mx >= 0 && my >= 0 && x < st.width_dip && y < st.height_dip;
                    if !inside {
                        return Act::Dismiss;
                    }
                    // Scrollbar first: thumb drag, track page up/down.
                    if menu_scrollable(&st.config.items, st.height_dip)
                        && menu_scrollbar_track(st.width_dip, st.height_dip).contains(x, y)
                    {
                        if let Some(thumb) = menu_scrollbar_thumb(
                            &st.config.items,
                            st.width_dip,
                            st.height_dip,
                            st.scroll,
                        ) {
                            if y >= thumb.y && y < thumb.bottom() {
                                st.scrollbar_drag = Some(y - thumb.y);
                            } else {
                                let page = (st.height_dip - 2.0 * MENU_PAD_Y) * 0.9;
                                let max = menu_max_scroll(&st.config.items, st.height_dip);
                                st.scroll = if y < thumb.y {
                                    (st.scroll - page).max(0.0)
                                } else {
                                    (st.scroll + page).min(max)
                                };
                            }
                            st.selected = None;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                        return Act::Ignore;
                    }
                    let Some(i) = menu_hit_index(&st.config.items, y, st.scroll) else {
                        return Act::Ignore;
                    };
                    if let Some(accessory) = menu_accessory_at(
                        &st.config.items,
                        i,
                        x,
                        y,
                        st.width_dip,
                        st.height_dip,
                        st.scroll,
                    ) {
                        st.pressed_accessory = Some((i, accessory));
                        let item = &mut st.config.items[i];
                        let id = match accessory {
                            MenuAccessory::Toggle => {
                                if let Some(on) = item.toggle {
                                    item.toggle = Some(!on);
                                    // Dimming follows the switch so a
                                    // disabled extension reads disabled
                                    // immediately, menu still open.
                                    item.dimmed = on;
                                }
                                item.toggle_id.clone()
                            }
                            MenuAccessory::Pin => {
                                if let Some(pinned) = item.pin {
                                    item.pin = Some(!pinned);
                                }
                                item.pin_id.clone()
                            }
                        };
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return Act::Accessory(id);
                    }
                    if menu_selectable(&st.config.items[i]) {
                        Act::Pick(st.config.items[i].id.clone())
                    } else {
                        // Separator/disabled/padding: stay open.
                        Act::Ignore
                    }
                });
                match act {
                    Act::Dismiss => finish_menu(None),
                    Act::Pick(id) => finish_menu(Some(id)),
                    Act::Accessory(id) => {
                        if !id.is_empty() {
                            // Take the callback out so it runs with
                            // NO menu borrow held: it persists state,
                            // relayouts the strip and repaints, any of
                            // which may touch menu state. Put it back
                            // if this menu is still the open one.
                            let cb = MENU.with(|m| {
                                m.borrow_mut()
                                    .as_deref_mut()
                                    .filter(|st| st.hwnd == hwnd)
                                    .and_then(|st| st.on_accessory.take())
                            });
                            if let Some(mut cb) = cb {
                                cb(id);
                                MENU.with(|m| {
                                    if let Some(st) = m
                                        .borrow_mut()
                                        .as_deref_mut()
                                        .filter(|st| st.hwnd == hwnd)
                                    {
                                        if st.on_accessory.is_none() {
                                            st.on_accessory = Some(cb);
                                        }
                                    }
                                });
                            }
                            // The callback may have changed strip
                            // layout (pin) but not this menu; repaint
                            // so switch/pin state is fresh.
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                    Act::Ignore => {}
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                menu_update(hwnd, |st| {
                    let was = st.scrollbar_drag.take().is_some();
                    let pressed = st.pressed_accessory.take().is_some();
                    was || pressed
                });
                LRESULT(0)
            }
            WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                let (mx, my) = menu_point(lparam);
                // Right-click a row with a context_id: close and
                // deliver it as the pick (main.rs opens the row's
                // context menu). Outside dismisses, as before.
                enum Act {
                    Dismiss,
                    Pick(String),
                    Ignore,
                }
                let act = MENU.with(|m| {
                    let b = m.borrow();
                    let Some(st) = b.as_deref().filter(|st| st.hwnd == hwnd) else {
                        return Act::Ignore;
                    };
                    let x = mx as f32 / st.scale;
                    let y = my as f32 / st.scale;
                    if mx < 0 || my < 0 || x >= st.width_dip || y >= st.height_dip {
                        return Act::Dismiss;
                    }
                    if msg == WM_RBUTTONDOWN {
                        if let Some(i) = menu_hit_index(&st.config.items, y, st.scroll) {
                            let ctx = &st.config.items[i].context_id;
                            if !ctx.is_empty() {
                                return Act::Pick(ctx.clone());
                            }
                        }
                    }
                    Act::Ignore
                });
                match act {
                    Act::Dismiss => finish_menu(None),
                    Act::Pick(id) => finish_menu(Some(id)),
                    Act::Ignore => {}
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xffff) as u16 as i16 as f32;
                menu_update(hwnd, |st| {
                    let max = menu_max_scroll(&st.config.items, st.height_dip);
                    if max <= 0.0 {
                        return false;
                    }
                    // ~1.5 rows per wheel notch.
                    let new = (st.scroll - delta / 120.0 * 54.0).clamp(0.0, max);
                    let changed = (new - st.scroll).abs() > 0.01;
                    st.scroll = new;
                    changed
                });
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = (wparam.0 & 0xffff) as u16;
                if vk == VK_ESCAPE.0 || vk == VK_TAB.0 {
                    finish_menu(None);
                } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                    let id = MENU.with(|m| {
                        let b = m.borrow();
                        b.as_deref()
                            .filter(|st| st.hwnd == hwnd)
                            .and_then(|st| {
                                st.selected
                                    .and_then(|i| st.config.items.get(i))
                                    .filter(|item| menu_selectable(item))
                                    .map(|item| item.id.clone())
                            })
                    });
                    if let Some(id) = id {
                        finish_menu(Some(id));
                    }
                } else if vk == VK_DOWN.0
                    || vk == VK_UP.0
                    || vk == VK_HOME.0
                    || vk == VK_END.0
                    || vk == VK_PRIOR.0
                    || vk == VK_NEXT.0
                {
                    menu_update(hwnd, |st| {
                        let items = &st.config.items;
                        let page = ((st.height_dip / MENU_ITEM_H) as i32).max(1);
                        let next = if vk == VK_DOWN.0 {
                            menu_move_selection(items, st.selected, 1)
                        } else if vk == VK_UP.0 {
                            menu_move_selection(items, st.selected, -1)
                        } else if vk == VK_HOME.0 {
                            menu_edge_selection(items, false)
                        } else if vk == VK_END.0 {
                            menu_edge_selection(items, true)
                        } else if vk == VK_PRIOR.0 {
                            menu_move_selection(items, st.selected, -page)
                        } else {
                            menu_move_selection(items, st.selected, page)
                        };
                        if let Some(i) = next {
                            st.selected = Some(i);
                            st.scroll =
                                menu_ensure_visible(items, i, st.scroll, st.height_dip);
                            true
                        } else {
                            false
                        }
                    });
                }
                LRESULT(0)
            }
            WM_CHAR => {
                if let Some(ch) = char::from_u32(wparam.0 as u32) {
                    if ch > ' ' && !ch.is_control() {
                        menu_update(hwnd, |st| {
                            match menu_type_ahead(&st.config.items, st.selected, ch) {
                                Some(i) => {
                                    st.selected = Some(i);
                                    st.scroll = menu_ensure_visible(
                                        &st.config.items,
                                        i,
                                        st.scroll,
                                        st.height_dip,
                                    );
                                    true
                                }
                                None => false,
                            }
                        });
                    }
                }
                LRESULT(0)
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xffff) as u16 == WA_INACTIVE as u16 {
                    finish_menu(None);
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                // Someone else took capture (Alt-Tab, system menu, ...).
                // Our own teardown clears the state first, so this only
                // fires for a live menu. lparam = new capture window.
                if HWND(lparam.0 as *mut core::ffi::c_void) != hwnd && menu_open() {
                    finish_menu(None);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                // Owner moved/resized/minimized/gone -> dismiss rather
                // than float detached from its anchor.
                let dismiss = MENU.with(|m| {
                    let b = m.borrow();
                    let Some(st) = b.as_deref().filter(|st| st.hwnd == hwnd) else {
                        return false;
                    };
                    if !IsWindow(Some(st.owner)).as_bool() || IsIconic(st.owner).as_bool() {
                        return true;
                    }
                    let mut r = RECT::default();
                    if GetWindowRect(st.owner, &mut r).is_err() {
                        return true;
                    }
                    r.left != st.owner_rect.left
                        || r.top != st.owner_rect.top
                        || r.right != st.owner_rect.right
                        || r.bottom != st.owner_rect.bottom
                });
                if dismiss {
                    finish_menu(None);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // Owner destroyed (owned popup goes with it) or other
                // external teardown: still deliver the callback once.
                // finish_menu's own DestroyWindow lands here with the
                // state already taken, so it is a no-op then.
                if menu_open() {
                    finish_menu(None);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests (pure layout/theme/hit-test; run on any platform)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: u64, pinned: bool, active: bool) -> TabInfo {
        TabInfo {
            id,
            title: format!("Tab {id}"),
            pinned,
            active,
            audible: false,
            crashed: false,
            favicon: None,
        }
    }

    #[test]
    fn icon_glyphs_are_pua_and_distinct_where_it_matters() {
        // Every icon is a single PUA codepoint (Fluent/MDL2 range);
        // a typo'd ASCII/emoji glyph here renders as tofu in the
        // icon font, which is exactly the bug class this prevents.
        let all = [
            icons::BACK, icons::FORWARD, icons::REFRESH, icons::HOME,
            icons::LOCK, icons::GLOBE, icons::INFO, icons::STAR,
            icons::STAR_FILL, icons::BOOKMARKS, icons::PUZZLE,
            icons::DOWNLOAD, icons::MENU, icons::ADD, icons::CANCEL,
            icons::CHROME_CLOSE, icons::MINIMIZE, icons::MAXIMIZE,
            icons::RESTORE, icons::PIN, icons::VOLUME, icons::MUTE,
            icons::SEARCH, icons::SETTINGS, icons::CHECK,
        ];
        for g in all {
            let mut chars = g.chars();
            let c = chars.next().unwrap();
            assert!(chars.next().is_none(), "{g:?} not single glyph");
            assert!((0xE700..=0xF8FF).contains(&(c as u32)), "{g:?} not PUA");
        }
        assert_ne!(icons::STAR, icons::STAR_FILL);
        assert_ne!(icons::BACK, icons::FORWARD);
        assert_ne!(icons::MINIMIZE, icons::MAXIMIZE);
    }

    #[test]
    fn tab_width_caps_at_240() {
        assert_eq!(tab_width(1920.0, 2, 0), TAB_MAX_W);
        assert_eq!(tab_width(1280.0, 1, 0), TAB_MAX_W);
    }

    #[test]
    fn tab_width_shrinks_with_many_tabs() {
        let w10 = tab_width(1920.0, 10, 0);
        assert!(w10 < TAB_MAX_W && w10 > 150.0, "w10={w10}");
        let w30 = tab_width(1920.0, 30, 0);
        assert!(w30 >= 24.0 && w30 < TAB_MIN_W + 10.0, "w30={w30}");
    }

    #[test]
    fn layout_new_tab_after_last_tab_not_far_right() {
        let tabs = vec![tab(1, false, true), tab(2, false, false)];
        let l = compute_layout(1920.0, &tabs, false, false, 0);
        assert_eq!(l.tab_rects[0].1.w, TAB_MAX_W);
        // + immediately after second tab, far from right edge
        assert!(l.new_tab_btn.x < 600.0, "plus x={}", l.new_tab_btn.x);
        assert!(l.drag_region.w > 800.0);
        assert_eq!(l.total_height, CHROME_BASE_H);
    }

    #[test]
    fn layout_bookmarks_bar_height() {
        let tabs = vec![tab(1, false, true)];
        let l = compute_layout(1280.0, &tabs, true, false, 0);
        assert_eq!(l.total_height, CHROME_BASE_H + BOOKMARKS_BAR_H);
        assert!(l.bookmarks_bar.is_some());
    }

    #[test]
    fn hit_test_targets() {
        let tabs = vec![tab(1, false, true), tab(2, false, false)];
        let l = compute_layout(1920.0, &tabs, false, false, 0);
        let t1 = l.tab_rects[0].1;
        assert_eq!(
            hit_test(&l, t1.x + 40.0, t1.y + 10.0),
            HitTarget::Tab(1)
        );
        let close = l.tab_close_rects[0].1;
        assert_eq!(
            hit_test(&l, close.x + 4.0, close.y + 4.0),
            HitTarget::TabClose(1)
        );
        assert_eq!(
            hit_test(&l, l.win_close.x + 10.0, 10.0),
            HitTarget::CloseWindow
        );
        assert_eq!(
            hit_test(&l, l.omnibox.x + 100.0, l.omnibox.y + 10.0),
            HitTarget::Omnibox
        );
        assert_eq!(
            hit_test(&l, l.new_tab_btn.x + 5.0, l.new_tab_btn.y + 5.0),
            HitTarget::NewTabButton
        );
        assert_eq!(hit_test(&l, 1200.0, 10.0), HitTarget::DragRegion);
    }

    #[test]
    fn colorref_byte_order() {
        assert_eq!(Color(0x11, 0x22, 0x33).to_colorref(), 0x00332211);
    }

    #[test]
    fn bookmark_bar_items_hit_test() {
        let tabs = vec![tab(1, false, true)];
        let titles = vec!["YouTube".to_string(), "GitHub".to_string()];
        let l = compute_layout_ex(1280.0, &tabs, true, false, 0, &titles, &[false, false]);
        assert_eq!(l.bookmark_rects.len(), 2);
        let r = l.bookmark_rects[1].1;
        assert_eq!(
            hit_test(&l, r.x + 4.0, r.y + 4.0),
            HitTarget::Bookmark(1)
        );
    }

    #[test]
    fn pinned_tabs_fixed_width() {
        let tabs = vec![tab(1, true, false), tab(2, false, true)];
        let l = compute_layout(1920.0, &tabs, false, false, 0);
        assert_eq!(l.tab_rects[0].1.w, PINNED_TAB_W);
        assert_eq!(l.tab_rects[1].1.w, TAB_MAX_W);
    }

    fn menu_items() -> Vec<MenuItemDef> {
        vec![
            MenuItemDef::new("new_tab", "New tab"),
            MenuItemDef {
                sub: "example.com".into(),
                ..MenuItemDef::new("history", "History")
            },
            MenuItemDef::separator(),
            MenuItemDef {
                enabled: false,
                ..MenuItemDef::new("print", "Print")
            },
            MenuItemDef::new("settings", "Settings"),
        ]
    }

    #[test]
    fn menu_height_calc() {
        let items = menu_items();
        // 36 + 44 (sub) + 9 (separator) + 36 + 36 = 161 rows, +12 pad.
        assert_eq!(menu_rows_height(&items), 161.0);
        assert_eq!(menu_content_height(&items), 173.0);
        assert_eq!(menu_visible_height(&items, 0.0), 173.0);
        assert_eq!(menu_visible_height(&items, 500.0), 173.0);
        assert_eq!(menu_visible_height(&items, 100.0), 100.0);
        assert_eq!(menu_item_height(&MenuItemDef::separator()), MENU_SEPARATOR_H);
        assert!(MenuItemDef::default().enabled);
        assert!(!MenuItemDef::separator().enabled);
    }

    #[test]
    fn menu_hit_index_rows_separator_and_scroll() {
        let items = menu_items();
        // Padding above first row.
        assert_eq!(menu_hit_index(&items, 2.0, 0.0), None);
        assert_eq!(menu_hit_index(&items, MENU_PAD_Y + 1.0, 0.0), Some(0));
        // Second row is 44 tall (sub): y in [42, 86) incl. pad.
        assert_eq!(menu_hit_index(&items, 50.0, 0.0), Some(1));
        assert_eq!(menu_hit_index(&items, 85.0, 0.0), Some(1));
        // Separator row [86, 95), disabled row [95, 131): both hit
        // (caller filters with menu_selectable).
        assert_eq!(menu_hit_index(&items, 90.0, 0.0), Some(2));
        assert_eq!(menu_hit_index(&items, 100.0, 0.0), Some(3));
        assert!(!menu_selectable(&items[2]));
        assert!(!menu_selectable(&items[3]));
        assert_eq!(menu_hit_index(&items, 140.0, 0.0), Some(4));
        assert_eq!(menu_hit_index(&items, 173.0, 0.0), None);
        // Scrolled: same screen y lands on later rows (row tops at
        // 0/36/80/89/125 in unscrolled row space).
        assert_eq!(menu_hit_index(&items, MENU_PAD_Y + 1.0, 40.0), Some(1));
        assert_eq!(menu_hit_index(&items, MENU_PAD_Y + 1.0, 80.0), Some(2));
        assert_eq!(menu_hit_index(&items, MENU_PAD_Y + 10.0, 80.0), Some(3));
    }

    #[test]
    fn menu_keyboard_skips_separator_and_disabled() {
        let items = menu_items();
        // From nothing: Down -> first, Up -> last selectable.
        assert_eq!(menu_move_selection(&items, None, 1), Some(0));
        assert_eq!(menu_move_selection(&items, None, -1), Some(4));
        assert_eq!(menu_move_selection(&items, Some(0), 1), Some(1));
        // Skips separator (2) and disabled Print (3).
        assert_eq!(menu_move_selection(&items, Some(1), 1), Some(4));
        assert_eq!(menu_move_selection(&items, Some(4), -1), Some(1));
        // Wraps at both ends.
        assert_eq!(menu_move_selection(&items, Some(4), 1), Some(0));
        assert_eq!(menu_move_selection(&items, Some(0), -1), Some(4));
        // Page move counts selectable rows only.
        assert_eq!(menu_move_selection(&items, Some(0), 2), Some(4));
        assert_eq!(menu_edge_selection(&items, false), Some(0));
        assert_eq!(menu_edge_selection(&items, true), Some(4));
        // Nothing selectable.
        let none = vec![MenuItemDef::separator()];
        assert_eq!(menu_move_selection(&none, None, 1), None);
        assert_eq!(menu_edge_selection(&none, false), None);
        assert_eq!(menu_move_selection(&[], None, 1), None);
    }

    #[test]
    fn menu_type_ahead_cycles() {
        let items = vec![
            MenuItemDef::new("a", "Apple"),
            MenuItemDef::new("b", "Banana"),
            MenuItemDef::new("c", "avocado"),
            MenuItemDef {
                enabled: false,
                ..MenuItemDef::new("d", "Apricot")
            },
        ];
        assert_eq!(menu_type_ahead(&items, None, 'a'), Some(0));
        assert_eq!(menu_type_ahead(&items, Some(0), 'A'), Some(2));
        // Wraps, skipping disabled Apricot.
        assert_eq!(menu_type_ahead(&items, Some(2), 'a'), Some(0));
        assert_eq!(menu_type_ahead(&items, Some(0), 'z'), None);
    }

    #[test]
    fn menu_scroll_ensure_visible() {
        let items: Vec<MenuItemDef> = (0..20)
            .map(|i| MenuItemDef::new(format!("i{i}"), format!("Item {i}")))
            .collect();
        // Visible 192 = 180 row area = exactly 5 rows.
        assert_eq!(menu_max_scroll(&items, 192.0), 20.0 * 36.0 - 180.0);
        assert_eq!(menu_max_scroll(&items, 10000.0), 0.0);
        // Already visible: unchanged.
        assert_eq!(menu_ensure_visible(&items, 2, 0.0, 192.0), 0.0);
        // Below the fold: scroll so its bottom is the last visible px.
        assert_eq!(menu_ensure_visible(&items, 7, 0.0, 192.0), 8.0 * 36.0 - 180.0);
        // Above the fold: scroll to its top.
        assert_eq!(menu_ensure_visible(&items, 1, 300.0, 192.0), 36.0);
        // Clamped at max scroll for the last row.
        assert_eq!(
            menu_ensure_visible(&items, 19, 0.0, 192.0),
            menu_max_scroll(&items, 192.0)
        );
    }

    #[test]
    fn tab_title_keeps_gap_before_close() {
        let tab_r = Rect::new(6.0, TAB_TOP_MARGIN, TAB_MAX_W, TAB_H);
        let title = tab_title_rect(tab_r, true, false);
        let close_x = tab_r.right() - TAB_CLOSE_RIGHT_PAD - TAB_CLOSE_SIZE;
        assert_eq!(title.x, tab_r.x + TAB_TITLE_X);
        assert!(
            title.right() <= close_x - TAB_TITLE_CLOSE_GAP + 0.01,
            "title right {} vs close {close_x}",
            title.right()
        );
        // Audible reserves indicator room too.
        assert!(tab_title_rect(tab_r, true, true).right() < title.right());
        // Favicon centred vertically; pinned centred both ways.
        let fav = tab_favicon_rect(tab_r, false);
        assert_eq!(fav.y + fav.h / 2.0, tab_r.y + tab_r.h / 2.0);
        let pinned = Rect::new(6.0, TAB_TOP_MARGIN, PINNED_TAB_W, TAB_H);
        let pfav = tab_favicon_rect(pinned, true);
        assert_eq!(pfav.x + pfav.w / 2.0, pinned.x + pinned.w / 2.0);
        // Close disc centred vertically in the tab.
        let tabs = vec![tab(1, false, true)];
        let l = compute_layout(1920.0, &tabs, false, false, 0);
        let close = l.tab_close_rects[0].1;
        assert_eq!(close.w, TAB_CLOSE_SIZE);
        assert_eq!(close.y + close.h / 2.0, TAB_TOP_MARGIN + TAB_H / 2.0);
    }

    #[test]
    fn favicon_pixels_unique_ids() {
        let a = FaviconPixels::new(1, 1, vec![0; 4]);
        let b = FaviconPixels::new(1, 1, vec![0; 4]);
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn color_blend() {
        assert_eq!(Color(0, 0, 0).blend(Color(100, 200, 255), 0.0), Color(0, 0, 0));
        assert_eq!(
            Color(0, 0, 0).blend(Color(100, 200, 255), 1.0),
            Color(100, 200, 255)
        );
        assert_eq!(Color(0, 0, 0).blend(Color(100, 100, 100), 0.5), Color(50, 50, 50));
    }

    #[test]
    fn menu_scrollbar_thumb_and_drag_round_trip() {
        let items: Vec<MenuItemDef> = (0..40)
            .map(|i| MenuItemDef::new(format!("i{i}"), format!("Item {i}")))
            .collect();
        // Fits: no thumb. Overflows: thumb inside track, top at
        // scroll 0, bottom at max scroll, drag mapping inverts it.
        assert!(menu_scrollbar_thumb(&items, 360.0, 10000.0, 0.0).is_none());
        let h = 452.0;
        let track = menu_scrollbar_track(360.0, h);
        assert_eq!(track.x, 360.0 - MENU_SCROLLBAR_W);
        let top = menu_scrollbar_thumb(&items, 360.0, h, 0.0).unwrap();
        assert_eq!(top.y, track.y);
        assert!(top.h >= 28.0 && top.bottom() <= track.bottom());
        let max = menu_max_scroll(&items, h);
        let bottom = menu_scrollbar_thumb(&items, 360.0, h, max).unwrap();
        assert!((bottom.bottom() - track.bottom()).abs() < 0.01);
        assert!((menu_scroll_for_thumb_y(&items, h, top.y) - 0.0).abs() < 0.01);
        assert!((menu_scroll_for_thumb_y(&items, h, bottom.y) - max).abs() < 0.01);
        let mid = menu_scrollbar_thumb(&items, 360.0, h, max / 2.0).unwrap();
        assert!((menu_scroll_for_thumb_y(&items, h, mid.y) - max / 2.0).abs() < 1.0);
    }

    #[test]
    fn menu_accessory_geometry_and_hit() {
        let mut item = MenuItemDef::new("ext:x:open", "Ext");
        item.sub = "1.0".into();
        item.toggle = Some(true);
        item.pin = Some(false);
        let items = vec![item];
        let h = menu_content_height(&items);
        let row_y = MENU_PAD_Y;
        let tr = menu_toggle_rect(row_y, MENU_ITEM_SUB_H, 360.0, false);
        assert_eq!(tr.right(), 360.0 - 12.0);
        assert_eq!(tr.w, MENU_TOGGLE_W);
        let pr = menu_pin_rect(row_y, MENU_ITEM_SUB_H, 360.0, false, true);
        assert!(pr.right() < tr.x, "pin left of toggle");
        // Scrollable menus reserve the scrollbar lane.
        let tr2 = menu_toggle_rect(row_y, MENU_ITEM_SUB_H, 360.0, true);
        assert_eq!(tr2.right(), 360.0 - MENU_SCROLLBAR_W - 12.0);
        let cy = row_y + MENU_ITEM_SUB_H / 2.0;
        assert_eq!(
            menu_accessory_at(&items, 0, tr.x + 2.0, cy, 360.0, h, 0.0),
            Some(MenuAccessory::Toggle)
        );
        assert_eq!(
            menu_accessory_at(&items, 0, pr.x + 2.0, cy, 360.0, h, 0.0),
            Some(MenuAccessory::Pin)
        );
        assert_eq!(menu_accessory_at(&items, 0, 100.0, cy, 360.0, h, 0.0), None);
        assert!(menu_accessory_reserve(&items[0]) >= MENU_TOGGLE_W + MENU_PIN_W);
        assert_eq!(menu_accessory_reserve(&MenuItemDef::new("a", "A")), 0.0);
    }

    #[test]
    fn toggle_colors_on_green_off_grey() {
        let dark = ChromeTheme::dark_neutral();
        let (track, knob, _) = toggle_colors(&dark, true, false, false, false);
        assert_eq!(track, Color(0x1e, 0x8e, 0x3e), "neutral ON is Chrome green");
        assert_eq!(knob, Color(0xff, 0xff, 0xff));
        let (off, off_knob, _) = toggle_colors(&dark, false, false, false, false);
        assert_eq!(off, Color(0x5f, 0x63, 0x68));
        assert_eq!(off_knob, Color(0xda, 0xdc, 0xe0));
        // Hover brightens, pressed darkens.
        let (hov, _, _) = toggle_colors(&dark, true, true, false, false);
        let (prs, _, _) = toggle_colors(&dark, true, false, true, false);
        assert!(hov.1 > track.1 && prs.1 < track.1);
        // Saturated accent wins over green; light theme darker green.
        let mut blue = dark;
        blue.accent = Color(0x8a, 0xb4, 0xf8);
        let (bt, _, _) = toggle_colors(&blue, true, false, false, false);
        assert!(bt.2 > bt.0 && bt != track);
        let light = ChromeTheme::light_neutral();
        assert_eq!(
            toggle_colors(&light, true, false, false, false).0,
            Color(0x13, 0x73, 0x33)
        );
        assert_eq!(
            toggle_colors(&light, false, false, false, false).0,
            Color(0xbd, 0xc1, 0xc6)
        );
    }

    #[test]
    fn bookmarks_bar_overflow_and_folder() {
        let tabs = vec![tab(1, false, true)];
        let titles: Vec<String> = (0..30).map(|i| format!("Bookmark number {i}")).collect();
        let folders = vec![false; 30];
        let l = compute_layout_ex(1280.0, &tabs, true, false, 0, &titles, &folders);
        let start = l.bookmark_overflow_start.expect("overflow");
        assert!(start > 0 && start < 30);
        assert_eq!(l.bookmark_rects.len(), start);
        let btn = l.bookmark_overflow_btn.expect(">> button");
        assert_eq!(btn.right(), 1280.0 - 8.0);
        // No item half-cut under the button; 4 DIP gaps; 24 DIP pills.
        for pair in l.bookmark_rects.windows(2) {
            assert_eq!(pair[1].1.x - pair[0].1.right(), BOOKMARK_ITEM_GAP);
        }
        let last = l.bookmark_rects.last().unwrap().1;
        assert!(last.right() <= btn.x - BOOKMARK_ITEM_GAP + 0.01);
        assert_eq!(last.h, BOOKMARK_ITEM_H);
        assert_eq!(
            hit_test(&l, btn.x + 4.0, btn.y + 4.0),
            HitTarget::BookmarkOverflow
        );
        // Everything fits: no overflow.
        let few = vec!["YouTube".to_string()];
        let l2 = compute_layout_ex(1280.0, &tabs, true, false, 0, &few, &[true]);
        assert!(l2.bookmark_overflow_btn.is_none());
        assert_eq!(l2.bookmark_rects.len(), 1);
    }

    #[test]
    fn toolbar_right_icons_even_gaps() {
        let tabs = vec![tab(1, false, true)];
        let l = compute_layout(1920.0, &tabs, false, false, 2);
        let rects = [
            l.pinned_ext_rects[0].1,
            l.pinned_ext_rects[1].1,
            l.bookmarks_btn,
            l.extensions_btn,
            l.downloads_btn,
            l.menu_btn,
        ];
        for r in rects {
            assert_eq!(r.w, TOOLBAR_BTN_W);
        }
        for pair in rects.windows(2) {
            assert_eq!(pair[1].x - pair[0].right(), TOOLBAR_BTN_GAP);
        }
        assert_eq!(l.menu_btn.right(), 1920.0 - 6.0);
        assert_eq!(l.bookmark_star.w, 32.0);
        assert_eq!(l.omnibox.right() - l.bookmark_star.right(), 2.0);
    }

    #[test]
    fn pinned_ext_rects_left_of_bookmarks_and_hit() {
        let tabs = vec![tab(1, false, true)];
        let l = compute_layout(1280.0, &tabs, false, false, 3);
        assert_eq!(l.pinned_ext_rects.len(), 3);
        // Left-to-right, ending one gap left of the bookmarks button,
        // omnibox shrinks to make room.
        assert!(l.pinned_ext_rects[0].1.x < l.pinned_ext_rects[1].1.x);
        assert!(l.pinned_ext_rects[2].1.right() <= l.bookmarks_btn.x);
        assert!(l.omnibox.right() <= l.pinned_ext_rects[0].1.x);
        let r = l.pinned_ext_rects[1].1;
        assert_eq!(
            hit_test(&l, r.x + 4.0, r.y + 4.0),
            HitTarget::PinnedExtension(1)
        );
        // Cap 6.
        let l9 = compute_layout(1920.0, &tabs, false, false, 9);
        assert_eq!(l9.pinned_ext_rects.len(), 6);
    }
}
