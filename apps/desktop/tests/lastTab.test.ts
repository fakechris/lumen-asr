import test from "node:test";
import assert from "node:assert/strict";
import { restoreTab, saveTab } from "../src/lastTab.ts";

const nav = [{ id: "history" }, { id: "performance" }, { id: "meeting" }] as const;

test("start on history, restore the last tab, and ignore retired tabs", () => {
  const data = new Map<string, string>();
  const host = {
    localStorage: {
      getItem: (key: string) => data.get(key) ?? null,
      setItem: (key: string, value: string) => data.set(key, value),
    } as Storage,
  };
  assert.equal(restoreTab(nav, host), "history");
  for (const tab of ["meeting", "performance", "history"] as const) {
    saveTab(tab, host);
    assert.equal(restoreTab(nav, host), tab);
  }
  saveTab("performance", host);
  assert.equal(restoreTab(nav.slice(0, 1), host), "history");
});

test("storage access failure does not prevent navigation", () => {
  const host = {
    get localStorage(): Storage {
      throw new Error("denied");
    },
  };
  assert.doesNotThrow(() => saveTab("meeting", host));
  assert.equal(restoreTab(nav, host), "history");
});
