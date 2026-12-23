<div align="center">

<img src="src/assets/logo.svg" width="120" alt="Vayuna logo">

# Vayuna

**A light, fast browser for modest hardware.** Tauri 2 + Rust + WebView2.
From *Vayu* — wind: light, fast, near-invisible RAM footprint.

[![License: MIT](https://img.shields.io/badge/license-MIT-green.svg)](LICENSE)
![Platform: Windows](https://img.shields.io/badge/platform-Windows%20(WebView2)-blue.svg)
![Status: pre-1.0](https://img.shields.io/badge/status-v0.9.0%20pre--1.0-orange.svg)

</div>

> **Status: v0.9.0, pre-1.0.** Vayuna is a real, daily-drivable browser,
> but the final benchmark suite and some extension-popup behaviour are
> still being verified, so it isn't calling itself 1.0 yet. Windows only
> for now (it renders with Microsoft's WebView2 / Chromium engine).

## Why another browser?

Most Chromium browsers carry a full browser's worth of services, sync
accounts, telemetry and UI weight before you open a single tab. Vayuna
keeps the engine (WebView2, so sites just work) and throws away the rest:
a small Rust shell, a conventional neutral UI in the spirit of
[Helium](https://github.com/imputnet/helium), aggressive tab memory
management, and **no account, no telemetry, no ads** — the ad blocking is
built in, not sold back to you.

It was built and tuned on a Ryzen 3 3100 + GTX 1650 SUPER, not a flagship
machine. If it's fast there, it's fast on your PC.

## Screenshots

<!-- TODO: add screenshots to docs/screenshots/ and reference them here,
     e.g. ![Vayuna main window](docs/screenshots/main.png) -->

*Screenshots coming with the 1.0 release.*

## Features

**Browsing core**
- Tabs with pinning, groups, workspaces, split view, vertical-tabs mode,
  tab search (Ctrl+Shift+A), reopen-closed, lazy session restore
- Omnibox with history/bookmark suggestions, configurable search engine,
  offline `!bangs` (`!g !yt !gh !w !ddg !so !r`), HTTPS-first upgrades
- Internal pages as real tabs: `vayuna://settings`, `vayuna://history`,
  `vayuna://newtab`, `vayuna://benchmark`, and friends
- Bookmarks bar, history, downloads, find-in-page, per-site zoom,
  reader mode, page translate, native print dialog
- Hamburger main menu and Chrome-style site-info dropdown; neutral,
  conventional chrome that never overlaps the page
- Incognito windows (ephemeral profile, nothing recorded), multiple
  named profiles, per-site permission rules
- New window (Ctrl+N) and move-tab-to-new-window (same profile, new
  process; the spawned window never overwrites your restored session)
- Desktop shortcuts and chromeless app windows (`--app=<url>`):
  Menu → Create desktop shortcut / Install as app
- Saved-address autofill (Menu → Fill address, explicit click only;
  stored in the profile database, not the vault; payment cards are
  never stored)

**Performance**
- **3-state tab memory saver**: hidden tabs drop to a LOW memory target
  immediately, suspend after idle, and are fully discarded (webview
  closed, ~0 RAM) after longer idle or past a loaded-tab cap. The active
  tab is always live at NORMAL priority; pinned/audible/downloading and
  never-sleep sites are exempt
- GPU presets: **Balanced** (GPU rasterization + zero-copy) and
  **Fast (stable)** (ANGLE D3D11, canvas OOP rasterization, GPU-blocklist
  override, vsync on) — explicit browser args, no mystery flags
- Side panel, reader, translate and other extras are created lazily and
  cost 0 RAM until opened

**Privacy & security**
- No telemetry, no account, no Vayuna server. A first-launch consent gate
  means no optional service (filter-list updates, crash reports) runs
  before you opt in — and crash reports don't exist yet
- **Native adblock**: EasyList-syntax domain rules enforced at network
  level (bundled list, optional consent-gated EasyList/EasyPrivacy
  update, per-site disable), cosmetic ad-slot hiding, and a YouTube
  ad-skip scriptlet. Zero JS/RAM cost — but honestly weaker than
  uBlock Origin's full cosmetic/scriptlet engine
- **Password vault**: local-only, master password → Argon2id →
  XChaCha20-Poly1305-sealed file, auto-lock, generator, Chrome CSV
  import. Autofill and save-login run **only on explicit click**, with a
  host-mismatch warning — no background credential scraping
- **Encrypted sync, your storage**: bookmarks/history/settings/workspaces
  plus the still-encrypted vault in one passphrase-encrypted bundle
  (Argon2id + XChaCha20-Poly1305), synced via Google Drive, WebDAV /
  Nextcloud, or a local folder. Vayuna never sees your data or passphrase

**Extensions & import**
- Install unpacked folders, `.crx` or `.zip` extensions (MV3 subset
  supported by WebView2), enable/disable/remove from the panel
- Pin extensions to the toolbar (up to 6 icons, overflow in the
  extensions menu) and open their popups; extensions without a popup
  open their options page
- Import bookmarks, history and extensions from Thorium (also detects
  Chrome, Brave and Edge profiles)

## Performance, honestly

Measured on the development PC (Ryzen 3 3100, GTX 1650 SUPER 4 GB,
16 GB RAM, Windows 11). These are single-machine, dev-build numbers —
indicative, not a lab result. The full A/B suite against Thorium, Jello,
Helium and Edge on a release build is still pending, which is one reason
this is 0.9.0 and not 1.0.

| Test | Vayuna | Thorium | Conditions |
|---|---|---|---|
| Speedometer | **23.9** | 15.0 | Dev build, Balanced GPU preset |
| FishGL 500 | ~3 fps behind | — | Phase 0 prototype, dev build |
| RAM, light use | ~200 MB reported | — | Phase 1, 1 tab class workload |

RAM design targets (the budget the memory saver is tuned against):

| Scenario | Target |
|---|---|
| Idle | ≤ 180 MB |
| 1 tab | ≤ 350 MB |
| 10 tabs | ≤ 450 MB |
| 30 tabs | ≤ 600 MB |

## Privacy stance

- **No telemetry.** Nothing phones home. Optional network features
  (filter-list updates, sync to *your* Drive/WebDAV/folder, translate via
  Google) only run when you turn them on or click them, and the UI says
  what leaves the machine.
- **Consent gate.** First launch asks before any optional service is
  enabled; the choice is recorded so nothing can turn on silently later.
- **Encrypted sync.** Sync bundles are encrypted with your passphrase
  before they touch Google Drive, WebDAV or a shared folder. The vault
  inside stays encrypted under its own master password.
- **SmartScreen note, plainly:** Vayuna disables Microsoft SmartScreen
  protection in WebView2 (`msSmartScreenProtection`), because it sends
  URLs to Microsoft. The trade-off is real: you lose Microsoft's
  phishing/malware URL reputation checks. HTTPS-first, per-site
  permissions and the adblocker still apply, but be sensible about
  downloads — nobody is reputation-checking them for you.

## Build from source

Prerequisites (Windows):

- [Rust](https://rustup.rs/) stable (MSVC toolchain)
- [Node.js](https://nodejs.org/) 20+
- Visual Studio Build Tools with the C++ workload
- WebView2 Runtime (ships with Windows 11; otherwise the
  [Evergreen installer](https://developer.microsoft.com/en-us/microsoft-edge/webview2/))

If PowerShell refuses to run npm scripts, allow local scripts once:

```powershell
Set-ExecutionPolicy -Scope CurrentUser RemoteSigned
```

Then:

```powershell
git clone https://github.com/SRIYANK/vayuna.git
cd vayuna
npm install
npm run tauri dev     # development build with hot reload
npm run tauri build   # release exe + NSIS installer in src-tauri\target\release\
```

Profile data (SQLite history/bookmarks/session/settings, vault,
extensions) lives in `%APPDATA%\com.vayuna.browser\`; named profiles get
their own subfolder, database, vault and WebView2 folder. Launch one
directly with `--profile=Work`.

App icons are generated, not hand-edited: `python3 scripts/generate-icons.py`
(requires Pillow) redraws `src-tauri/icons/` from the logo geometry.

## Architecture

- **Rust shell, two kinds of webview.** The chrome (tab strip, omnibox,
  menus) is a local webview; each tab is a WebView2 content webview.
  Content webviews get **no Tauri capability** — a web page cannot invoke
  Vayuna commands. Only the chrome can.
- **Region-clipped, non-overlapping chrome.** The window is opaque and
  the chrome strip never overlaps the page in normal browsing, so the
  compositor never pays for transparency or occlusion guessing. Menus,
  panels and suggestions are temporary *shaped overlays*: the chrome
  region expands over the page, then shrinks back.
- **3-state tab memory** (live → low/suspended → discarded) via WebView2
  memory-target and suspend APIs, with scroll-position restore.
- **No injected scripts by default.** Find, zoom, reader extraction and
  autofill evaluate in the page only on explicit user action (the
  YouTube ad-skip scriptlet is the one deliberate, toggleable exception).
- **Crypto is RustCrypto, never hand-rolled**: Argon2id KDF +
  XChaCha20-Poly1305 AEAD for the vault and sync bundles, keys zeroized
  on lock.

## Known limitations

- **Windows only.** WebView2 is the engine; there is no macOS/Linux
  build, and porting would mean a different engine story.
- **Extensions are WebView2's MV3 subset.** Many MV3 extensions work;
  MV2 extensions (full uBlock Origin, etc.) generally will not load.
  Extension toolbar popups are still being verified.
- **No Chrome Web Store install** — and there can't be: the Web Store
  only serves Chrome. Install by unpacked folder / `.crx` / `.zip`, or
  import from Thorium.
- **Widevine is L3** (software DRM), as with most WebView2 apps — some
  streaming services cap resolution accordingly.
- Adblock is domain rules + basic cosmetic hiding, not full
  uBlock-grade cosmetic/scriptlet filtering.
- Small stuff: find has no match count, favicons are a `/favicon.ico`
  guess with a letter-tile fallback, closing a tab cancels its active
  download, reader extraction is heuristic rather than Readability-grade.

## Roadmap

- [ ] Final A/B benchmark suite on a release build (FishGL / MotionMark /
      Speedometer / RAM vs Thorium, Jello, Helium, Edge) → 1.0
- [ ] Extension toolbar buttons/popups verified end-to-end
- [ ] Screenshots and a proper release page
- [ ] DPAPI / Windows Hello vault unlock
- [ ] Tab drag-reorder, default-browser registration polish
- [ ] Deeper cosmetic adblock rules if they can stay near-zero-cost

## License

[MIT](LICENSE) — do what you like, no warranty.

Made by [SRIYANK](https://github.com/SRIYANK).
