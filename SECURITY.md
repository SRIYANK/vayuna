# Security

Vayuna is a Windows browser built on Microsoft's WebView2 (Chromium)
engine with a Rust shell and native Rust chrome. This document states
the security posture plainly, including the trade-offs. A read-only
security audit was run before the 1.0.0-beta.1 cut; the fixes below
marked (beta.1) came from it.

## Reporting

Found a vulnerability? Open a GitHub issue on
[SRIYANK/vayuna](https://github.com/SRIYANK/vayuna) (or contact the
maintainer privately for anything actively exploitable). Beta builds
are unsigned; verify downloads come from the official repository.

## Architecture boundaries

- **Content tabs can never load the app origin (beta.1).** Tauri
  custom commands are not capability-gated for local origins, so the
  real boundary is navigation: content, incognito and extension-popup
  webviews block the exact Tauri app origin (`tauri.localhost`, any
  path) and any non-allowlisted scheme (`file:`, `data:`, `edge:`,
  `chrome:`, external protocol handlers like `ms-settings:` are all
  denied; `view-source:` only wraps http/https). Trusted UI webviews
  (chrome, side panel, incognito chrome, bootstrap) may only load
  their own app page. Internal pages run under a strict CSP
  (`script-src 'self'`, `object-src 'none'`, `frame-src 'none'`).
- **No telemetry, no account, no Vayuna server.** Optional network
  features (filter-list updates, sync to your own storage, translate)
  are consent-gated or explicit-click, and the UI says what leaves
  the machine.
- **Crypto is RustCrypto, never hand-rolled**: Argon2id KDF +
  XChaCha20-Poly1305 AEAD, fresh salt+nonce per envelope, for the
  password vault and sync bundles. The vault auto-locks;
  autofill/save-login run only on explicit click with host-match
  checks — no background credential scraping. Sync bundles never
  contain the WebDAV password or sync passphrase (beta.1), and
  importing a bundle cannot overwrite local security-relevant
  settings (GPU args, site isolation, download dir, sync endpoints).
- **Site permissions default to deny** with per-host remembered
  decisions and an explicit prompt; local/internal pages and
  incognito get no permissions.
- **Custom GPU args are an allowlist (beta.1)**, not a blocklist:
  only known GPU/perf switches with validated values survive. Proxy,
  extension-loading, certificate, sandbox, isolation, logging and
  cache-dir switches are dropped by construction.
- **Downloads (beta.1)**: filenames sanitized (traversal, reserved
  names, trailing dots/spaces, bidi spoofing), dangerous types
  (.exe/.scr/.hta/.lnk/.iso/…) require a native confirm, completed
  downloads get Mark-of-the-Web (`Zone.Identifier`, ZoneId=3) so
  SmartScreen reputation applies when opened, and ask-where-to-save
  uses the native Windows save dialog. SmartScreen protection is no
  longer disabled in browser args.
- **Extensions** are WebView2's MV3 subset. Installs are explicit
  (folder/.crx/.zip/https-URL or import from another browser —
  read-only source paths); archive extraction is zip-slip-safe with
  entry/expanded-size caps enforced on actual bytes; manifest
  icon/popup/options/locale paths cannot escape the extension folder
  (beta.1); removed extensions are tombstoned and never silently
  re-added. Only uBlock Origin Lite is offered by default.
- **Favicon fetch (beta.1)** never probes private/loopback/link-local
  hosts and only follows http/https redirects (max 5).
- **Google OAuth (beta.1)** uses PKCE S256 plus a random `state`
  that must match exactly before the loopback code is accepted.
- History records http/https only; CSV export neutralises
  spreadsheet formula injection.

## Known trade-offs / residual risks

- **Secrets at rest**: WebDAV password, sync passphrase and the
  Google refresh token are stored in the profile folder (SQLite /
  JSON), not yet DPAPI-encrypted. Anyone with your Windows profile
  files can read them. The vault and sync bundles themselves stay
  encrypted. DPAPI storage is planned.
- **Permission attribution** is per top-level host: a cross-origin
  iframe's request is prompted as the top site, and grants are
  host-keyed (not scheme/port). Allow-once has no expiry yet.
- **Vault list** returns entries including passwords to the internal
  vault page while unlocked (metadata-only + reveal-one is planned);
  clipboard copies are not auto-cleared yet.
- **Aggressive memory saver** (default) caps renderer processes and
  shares one renderer per site: weaker isolation than
  process-per-site-instance, and one renderer crash can affect
  several tabs. Balanced mode restores the stronger model. Reduced
  site isolation is a separate, explicitly warned opt-in.
- **Adblock scriptlets**: the YouTube ad-skip and generic cosmetic
  hiding scriptlets are the deliberate exceptions to "no injected
  scripts"; both are scoped, toggleable with the adblocker, respect
  per-site exceptions, and are best-effort (a page can pre-set the
  guard flag to disable them). Filter-list exceptions (`@@`) fully
  unblock a host; lists are consent-gated https downloads, unsigned.
- **Extension install** has no permissions consent prompt yet and
  CRX signatures are not verified; only install extensions you trust.
- **Popup guard** is a burst mitigation (extra popups open in
  background), not a full popup blocker with per-site rules.
- **Google Drive sync** needs your own OAuth client ID.
- **Unsigned beta installer**: SmartScreen will warn on install.
  Code signing is on the roadmap.

## Updates

WebView2 is the Evergreen runtime: Microsoft updates the engine
(including security fixes and Widevine) independently of Vayuna.
Vayuna itself updates by installing a newer release; profile data in
`%APPDATA%\com.vayuna.browser\` is preserved across installs.
