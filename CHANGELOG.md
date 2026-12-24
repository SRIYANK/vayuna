# Changelog

## 1.0.0-beta.1 — 2026-12-24

First public beta. Windows only (WebView2 engine).

### Highlights
- **Native Rust chrome by default**: tab strip, toolbar, omnibox,
  menus, suggestions and bookmarks bar are drawn by the Rust shell —
  no always-on UI renderer. Web chrome remains as a fallback
  (`VAYUNA_NATIVE_CHROME=0` or Settings → Appearance).
- **Aggressive memory saver by default**: hidden tabs drop to a LOW
  memory target, suspend after 2 min, discard after 15 min, max 5
  loaded tabs, renderer cap + process-per-site, disk/media cache caps.
- **Built-in task manager** (Shift+Esc): every Vayuna process with
  private working set + private commit, grouped Tabs & extensions /
  Browser / All tasks, totals always cover everything.
- True fullscreen: F11 and HTML5 video fullscreen hide the strip and
  fill the display edge-to-edge; Esc/F11 restores.
- Extensions: install folder/.crx/.zip/URL, Thorium import, pin to
  toolbar with popups, on/off + pin + right-click in the native menu,
  removal tombstones (removed extensions never resurrect). Only
  uBlock Origin Lite is offered by default; everything else is manual.
- Encrypted sync (Google Drive / WebDAV / local folder) and password
  vault: Argon2id + XChaCha20-Poly1305, no Vayuna server, no telemetry.
- Native adblock (domain rules + cosmetic hiding + YouTube ad-skip),
  per-site exceptions; uBlock Origin Lite (MV3) supported on top.
- Internal pages as real tabs (settings, history, downloads,
  extensions, bookmarks, task manager, benchmark…), bookmarks-bar
  modes (Always / Only on new tab / Never), light/dark/system themes,
  user-selectable accent, neutral Helium-like design.
- Ask-where-to-save downloads, native find match count, tab-group
  rename/colour/collapse from the native tab menu, user-visible error
  notices in native mode, popup-burst guard.

### Known beta limitations
- Unsigned installer: Windows SmartScreen will warn
  (More info → Run anyway).
- Extensions are WebView2's MV3 subset; MV2 (full uBlock Origin)
  generally will not load. No Chrome Web Store install (Google
  restricts it to Chrome).
- Widevine is software DRM (L3-class); some services cap resolution.
- Google Drive sync needs your own OAuth client ID (see Settings →
  Profiles & sync); WebDAV/local-folder sync need no setup.
- Native strip accessibility: keyboard-complete and the omnibox is a
  real EDIT control, but there is no UIA provider for the custom
  strip yet — screen readers see one titled window plus the EDIT.
- Final A/B benchmark suite vs Thorium/Jello/Helium/Edge on a release
  build is still pending; performance numbers in the README are
  single-machine, dev-build, user-reported.

## 0.9.0 — 2026-12-24
Pre-beta: full feature set with web chrome, Fast (stable) GPU preset,
Speedometer 23.9 vs Thorium 15.0 reported on the dev PC.
