import type { TabId } from "./types";

const key = "lumen-asr.last-tab";

export function restoreTab(nav: readonly { id: TabId }[], host: Pick<Window, "localStorage">): TabId {
  try {
    const saved = host.localStorage.getItem(key);
    return nav.find((item) => item.id === saved)?.id ?? "history";
  } catch {
    return "history";
  }
}

export function saveTab(tab: TabId, host: Pick<Window, "localStorage">) {
  try {
    host.localStorage.setItem(key, tab);
  } catch {
    // Navigation still works when the webview has disabled persistent storage.
  }
}
