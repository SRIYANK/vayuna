<div align="center">

<img src="src/assets/logo.svg" width="120" alt="Vayuna logo">

# Vayuna

**A light, fast browser for modest hardware.** Tauri 2 + Rust + WebView2.
From *Vayu* — wind: light, fast, near-invisible RAM footprint.

[![License: MIT](https://img.shields.io/badge/license-MIT-green.svg)](LICENSE)
![Platform: Windows](https://img.shields.io/badge/platform-Windows%20(WebView2)-blue.svg)
![Status: beta](https://img.shields.io/badge/status-v1.0.0--beta.1-orange.svg)

</div>

> **Status: v1.0.0-beta.1.** Vayuna is a real, daily-drivable browser
> in public beta: the final benchmark suite is still pending and the
> installer is unsigned (SmartScreen will warn — More info → Run
> anyway). Windows only for now (it renders with Microsoft's WebView2
> / Chromium engine). See [CHANGELOG.md](CHANGELOG.md) and
> [SECURITY.md](SECURITY.md).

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

Real screenshots from the developer's PC (Ryzen 3 3100, GTX 1650 SUPER
4 GB, 16 GB RAM, Windows 11), dev build during v1.0.0-beta.1 tuning,
native chrome + Aggressive memory saver. "Memory" is private working
set (resident RAM, the Windows Task Manager metric); "Private" is
committed private bytes including paged-out memory, so it reads higher.

![Vayuna task manager showing 146 MB total memory](docs/screenshots/task-manager-146mb.png)

*Built-in task manager (Shift+Esc): **146 MB total** with YouTube, a
new tab and the task manager open — hidden tabs paged out by the
Aggressive memory saver, no always-on UI renderer, shell ~8 MB.*

![Vayuna task manager with YouTube live at 287 MB](docs/screenshots/task-manager-youtube-287mb.png)

*YouTube live in a background tab: **287 MB total** across all
22 processes, extensions included.*

![Vayuna task manager with Silencio 3D and YouTube at 311 MB](docs/screenshots/task-manager-silencio-youtube-311mb.png)

*Heavy load: Silencio's 3D supermarket + YouTube + task manager =
**311 MB resident total**. The 3D tab itself is 39.7 MB resident
(978 MB private, paged out while hidden).*

## Features

**Browsing core**
- Tabs with pinning, groups, workspaces, split view, vertical-tabs mode,
  tab search (Ctrl+Shift+A), reopen-closed, lazy session restore
- Omnibox with history/bookmark suggestions, configurable search engine,
  offline `!bangs` (`!g !yt !gh !w !ddg !so !r`), HTTPS-first upgrades
- Internal pages as real tabs: `vayuna://settings`, `vayuna://history`,
  `vayuna://newtab`, `vayuna://benchmark`, and friends
- Built-in task manager (`vayuna://taskmanager`, Shift+Esc): live CPU +
  memory per Vayuna process, renderers mapped to their tab/site, totals
  for honest comparisons — sampling runs only while the page is open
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
- GPU presets: **Fast (stable)** (default for new profiles; ANGLE D3D11,
  canvas OOP rasterization, GPU-blocklist override, 4 raster threads,
  unused Edge services off, vsync on — follows display refresh like
  Thorium) and **Balanced** (GPU rasterization + zero-copy), plus
  Experimental GPU/Vulkan and Safe — explicit browser args, no mystery flags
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
Helium and Edge on a release build is still pending.

With native chrome + Aggressive memory saver, the built-in task
manager reported (user-reported, dev build, private working set over
all Vayuna processes): **146 MB** with YouTube + New tab + Task
manager open (hidden tabs paged out), **287 MB** with YouTube active,
**311 MB** with Silencio (heavy 3D) + YouTube + Task manager open.
Private commit reads much higher — that is paged-out memory, not
resident RAM; the task manager shows both so you can check.

| Test | Vayuna | Thorium | Conditions |
|---|---|---|---|
| Speedometer | **23.9** | 15.0 | Dev build, Balanced GPU preset |
| FishGL 500 | ~3 fps behind | — | Phase 0 prototype, dev build |
| RAM, light use | ~200 MB reported | — | Phase 1, 1 tab class workload |

### Where the RAM actually goes

Vayuna's Rust shell (`vayuna.exe`) is only a few MB. Almost all memory
is the Chromium/WebView2 process model: a browser process, a GPU
process, utility processes, and roughly one renderer process per site
and per extension. That is the same model Chrome/Thorium use — Rust
makes the shell and UI logic lean, it cannot repeal Chromium's
per-process cost. The built-in task manager (Shift+Esc) shows every
process with private working set (the Windows Task Manager metric)
plus private commit, so numbers can be compared honestly.

Levers, in order: 3-state tab memory saver (hidden tabs drop to a LOW
memory target immediately, suspend after 2 min, discard after 15 min,
max 5 loaded tabs by default); spare renderer and back/forward cache
disabled; prerender/speculation rules off; background
sync/default-apps/metrics off. Settings → Performance → **Memory saver
level** defaults to **Aggressive**: renderer processes capped at 6,
one renderer shared per site, and disk/media cache capped at
256/64 MB (fewer processes and bounded cache growth; weaker
isolation, one crash can hit several tabs, more re-downloads on
revisits; Balanced restores per-site-instance renderers and uncapped
cache). Reducing site isolation further is a separate, explicitly
warned opt-in — it is a real security downgrade and never a default.
Extensions each cost a renderer/service worker; disabling unused ones
is free RAM. The GPU process grows on heavy WebGL; the Balanced GPU
preset is the leaner A/B against Fast (stable). The task manager
groups rows Helium/Chrome-style (Tabs & extensions / Browser / All
tasks) but its totals line always covers every Vayuna process, so a
grouped view never understates the footprint.

Deliberately not used: a JS heap cap (`--js-flags=
--max-old-space-size`) can crash heavy sites (3D/video) instead of
saving RAM gracefully; omnibox DNS prefetch/preconnect would leak
typed hosts before Enter, breaking the local-only suggestions
promise; manually raising renderer process priority fights
Chromium's own scheduler and can starve the GPU/browser processes.
Startup defers profile/workspace cache loads off the first-paint
path, and tab switches throttle session persistence (window close
still writes immediately).

RAM design targets (the budget the memory saver is tuned against;
measured as private working set summed over all Vayuna processes,
fresh launch, 60 s settle, extensions as noted):

In Task Manager's **Processes** tab (sorted by Name), Vayuna's WebView2
child processes group under the Vayuna app (AppUserModelID
`SRIYANK.Vayuna`). In the **Details** tab they still show as
`msedgewebview2.exe`: that is Microsoft's shared Evergreen runtime
binary, and no WebView2/Chromium switch renames it. Renaming would
require bundling the Fixed-Version runtime (~180 MB compressed,
~600 MB extracted, no automatic security updates) — not worth it for
a process name, so Vayuna stays on Evergreen.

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

- **Native Rust chrome.** The tab strip, toolbar, omnibox (a real
  Windows EDIT control), menus, suggestions and bookmarks bar are
  drawn by the Rust shell process — there is no always-on UI
  renderer. Internal pages (settings, NTP, task manager…) are local
  pages in a tab renderer, costing memory only while open. The old
  web chrome remains as a fallback (`VAYUNA_NATIVE_CHROME=0`).
  Content webviews get **no Tauri capability** — a web page cannot
  invoke Vayuna commands; only chrome/internal pages can.
- **Non-overlapping chrome.** The window is opaque and the strip
  never overlaps the page in normal browsing, so the compositor
  never pays for transparency or occlusion guessing. Fullscreen
  (F11 or HTML5 video) hides the strip entirely.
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
- Small stuff: favicons are a `/favicon.ico` guess with a letter-tile
  fallback, closing a tab cancels its active download, reader
  extraction is heuristic rather than Readability-grade.
- **Accessibility:** keyboard operation is complete and the omnibox
  is a real EDIT control, but the native strip has no UIA provider
  yet — screen readers see one titled window plus the EDIT. The web
  chrome fallback is the more accessible option for now.
- **Popup blocking** is a burst guard (script popup spam opens in
  the background), not a full per-site popup blocker yet.
- **Google Drive sync** needs your own OAuth client ID until a
  verified first-party client ships; WebDAV/local folder work as-is.

## Roadmap

- [ ] Final A/B benchmark suite on a release build (FishGL / MotionMark /
      Speedometer / RAM vs Thorium, Jello, Helium, Edge) → 1.0
- [x] Screenshots in README
- [ ] A proper release page
- [ ] UIA accessibility provider for the native strip
- [ ] Code-signed installer
- [ ] DPAPI / Windows Hello vault unlock
- [ ] Tab drag-reorder, default-browser registration polish
- [ ] Deeper cosmetic adblock rules if they can stay near-zero-cost

## License

[MIT](LICENSE) — do what you like, no warranty.

Made by [SRIYANK](https://github.com/SRIYANK).
