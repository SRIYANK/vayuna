import { invoke } from "@tauri-apps/api/core";

// Frameless window chrome: minimize/maximize/close buttons in the tab
// strip (Chrome position) + drag-by-empty-tab-strip. Shared by the main
// and incognito chrome webviews; Rust acts on the caller's window.

export function initWindowControls(): void {
  const strip = document.querySelector<HTMLElement>("#tab-strip");
  if (!strip) return;

  const setMaximized = (m: boolean) =>
    document.body.classList.toggle("maximized", m);

  const refresh = () => {
    void invoke<boolean>("window_control", { action: "state" })
      .then(setMaximized)
      .catch(() => undefined);
    void invoke<boolean>("window_control", { action: "is_fullscreen" })
      .then((fs) => document.body.classList.toggle("fullscreen", fs))
      .catch(() => undefined);
  };

  const control = (action: string) =>
    void invoke<boolean>("window_control", { action })
      .then(setMaximized)
      .catch(() => undefined);

  document
    .querySelector("#win-min")
    ?.addEventListener("click", () => control("minimize"));
  document
    .querySelector("#win-max")
    ?.addEventListener("click", () => control("toggle_maximize"));
  document
    .querySelector("#win-close")
    ?.addEventListener("click", () => control("close"));

  // Drag: only empty tab-strip area (strip background, #tabs gap area,
  // #drag-spacer) — never tabs, buttons, or the incognito badge.
  const isDragArea = (e: Event) =>
    !(e.target as HTMLElement).closest(
      "button, .tab, input, #incognito-badge, .group-chip",
    );

  let lastDown = 0;
  let lastToggle = 0;
  strip.addEventListener("mousedown", (e) => {
    if (e.button !== 0 || !isDragArea(e)) return;
    const now = performance.now();
    if (now - lastDown < 400) {
      // Double-click on caption area toggles maximize (manual detect:
      // start_dragging enters the OS move loop, so dblclick may never
      // reach the webview).
      lastDown = 0;
      lastToggle = now;
      control("toggle_maximize");
      return;
    }
    lastDown = now;
    control("start_dragging");
  });
  strip.addEventListener("dblclick", (e) => {
    if (!isDragArea(e)) return;
    if (performance.now() - lastToggle < 600) return; // already handled
    control("toggle_maximize");
  });

  let raf = 0;
  window.addEventListener("resize", () => {
    cancelAnimationFrame(raf);
    raf = requestAnimationFrame(refresh);
  });
  refresh();
}
