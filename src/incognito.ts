import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./style.css";
import "./incognito.css";
import { initWindowControls } from "./window-controls";

initWindowControls();

// Incognito chrome strip. Separate state channel from the main window;
// nothing here is recorded (no history/session/bookmarks in Rust either).

interface IncTab {
  id: number;
  url: string;
  title: string;
  loading: boolean;
}

interface IncognitoSnapshot {
  windowId: number;
  tabs: IncTab[];
  activeId: number;
}

const $ = <T extends HTMLElement>(sel: string) =>
  document.querySelector<T>(sel)!;

const tabsEl = $("#tabs");
const omnibox = $<HTMLInputElement>("#omnibox");

let snap: IncognitoSnapshot | null = null;

function activeTab(): IncTab | undefined {
  return snap?.tabs.find((t) => t.id === snap?.activeId);
}

function faviconUrl(url: string): string | null {
  try {
    const u = new URL(url);
    if (u.protocol === "http:" || u.protocol === "https:") {
      return `${u.origin}/favicon.ico`;
    }
  } catch {
    /* about:blank */
  }
  return null;
}

function render(next: IncognitoSnapshot) {
  snap = next;
  const newTabBtn = tabsEl.querySelector("#new-tab");
  tabsEl.innerHTML = "";
  for (const tab of snap.tabs) {
    const el = document.createElement("div");
    el.className = "tab" + (tab.id === snap.activeId ? " active" : "");
    el.title = `${tab.title}\n${tab.url}\nMiddle-click: close`;

    if (tab.loading) {
      const spinner = document.createElement("span");
      spinner.className = "tab-spinner";
      el.appendChild(spinner);
    } else {
      const fav = faviconUrl(tab.url);
      if (fav) {
        const img = document.createElement("img");
        img.className = "tab-favicon";
        img.src = fav;
        img.alt = "";
        img.onerror = () => {
          const letter = document.createElement("span");
          letter.className = "tab-favicon-letter";
          letter.textContent = "🕵";
          img.replaceWith(letter);
        };
        el.appendChild(img);
      } else {
        const letter = document.createElement("span");
        letter.className = "tab-favicon-letter";
        letter.textContent = "🕵";
        el.appendChild(letter);
      }
    }

    const title = document.createElement("span");
    title.className = "tab-title";
    title.textContent = tab.title || "New incognito tab";
    el.appendChild(title);

    const close = document.createElement("button");
    close.className = "tab-close";
    close.textContent = "✕";
    close.title = "Close tab (Ctrl+W)";
    close.addEventListener("click", (e) => {
      e.stopPropagation();
      void invoke("incognito_close_tab", { id: tab.id });
    });
    el.appendChild(close);

    el.addEventListener("click", () => {
      if (tab.id !== snap?.activeId) {
        void invoke("incognito_activate_tab", { id: tab.id });
      }
    });
    el.addEventListener("auxclick", (e) => {
      if (e.button === 1) {
        e.preventDefault();
        void invoke("incognito_close_tab", { id: tab.id });
      }
    });
    tabsEl.appendChild(el);
  }
  if (newTabBtn) tabsEl.appendChild(newTabBtn);

  const tab = activeTab();
  if (document.activeElement !== omnibox) {
    omnibox.value = tab && tab.url !== "about:blank" ? tab.url : "";
  }
  document.title = tab?.title
    ? `${tab.title} — Incognito`
    : "Vayuna — Incognito";
  const reloadBtn = $("#reload");
  reloadBtn.innerHTML = tab?.loading ? "✕" : "↻";
}

$("#toolbar").addEventListener("submit", (e) => {
  e.preventDefault();
  const input = omnibox.value.trim();
  if (!input) return;
  void invoke("incognito_navigate", { input });
  omnibox.blur();
  void invoke("incognito_focus_content");
});
omnibox.addEventListener("focus", () => omnibox.select());
omnibox.addEventListener("blur", () => {
  const tab = activeTab();
  omnibox.value = tab && tab.url !== "about:blank" ? tab.url : "";
});

$("#back").addEventListener("click", () => void invoke("incognito_go_back"));
$("#forward").addEventListener("click", () =>
  void invoke("incognito_go_forward"),
);
$("#reload").addEventListener("click", () => void invoke("incognito_reload"));
$("#new-tab").addEventListener("click", async () => {
  await invoke("incognito_new_tab", { url: null });
  omnibox.focus();
  omnibox.select();
});

async function handleShortcut(action: string) {
  if (!snap) return;
  const tabs = snap.tabs;
  const index = tabs.findIndex((t) => t.id === snap?.activeId);
  switch (action) {
    case "ctrl+t":
      await invoke("incognito_new_tab", { url: null });
      omnibox.focus();
      omnibox.select();
      break;
    case "ctrl+w":
      await invoke("incognito_close_tab", { id: snap.activeId });
      break;
    case "ctrl+tab": {
      const next = tabs[(index + 1) % tabs.length];
      if (next) await invoke("incognito_activate_tab", { id: next.id });
      break;
    }
    case "ctrl+shift+tab": {
      const prev = tabs[(index - 1 + tabs.length) % tabs.length];
      if (prev) await invoke("incognito_activate_tab", { id: prev.id });
      break;
    }
    case "ctrl+l":
      omnibox.focus();
      omnibox.select();
      break;
    case "ctrl+r":
    case "f5":
      await invoke("incognito_reload");
      break;
    case "ctrl+p":
      await invoke("incognito_print");
      break;
    case "ctrl+shift+n":
      await invoke("open_incognito_window", { url: null });
      break;
    case "alt+left":
      await invoke("incognito_go_back");
      break;
    case "alt+right":
      await invoke("incognito_go_forward");
      break;
    case "esc":
      omnibox.blur();
      await invoke("incognito_focus_content");
      break;
    default: {
      const match = /^ctrl\+([1-9])$/.exec(action);
      if (match) {
        const n = Number(match[1]);
        const target = n === 9 ? tabs[tabs.length - 1] : tabs[n - 1];
        if (target) await invoke("incognito_activate_tab", { id: target.id });
      }
    }
  }
}

window.addEventListener("keydown", (e) => {
  const key = e.key.toLowerCase();
  let action: string | null = null;
  if ((e.ctrlKey || e.metaKey) && e.shiftKey) {
    if (key === "tab") action = "ctrl+shift+tab";
    else if (key === "n") action = "ctrl+shift+n";
  } else if (e.ctrlKey || e.metaKey) {
    if ("twlrp".includes(key)) action = `ctrl+${key}`;
    else if (key === "tab") action = "ctrl+tab";
    else if (/^[1-9]$/.test(key)) action = `ctrl+${key}`;
  } else if (e.altKey && key === "arrowleft") action = "alt+left";
  else if (e.altKey && key === "arrowright") action = "alt+right";
  else if (key === "f5") action = "f5";
  else if (key === "escape") action = "esc";
  if (action) {
    e.preventDefault();
    void handleShortcut(action);
  }
});

void listen<IncognitoSnapshot>("vayuna://incognito-state", (event) =>
  render(event.payload),
);
void listen<string>("vayuna://shortcut", (event) => {
  void handleShortcut(event.payload);
});

void invoke<IncognitoSnapshot>("incognito_get_state").then(async (initial) => {
  render(initial);
  if (activeTab()?.url === "about:blank") {
    omnibox.focus();
    omnibox.select();
  }
});
