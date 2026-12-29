import test from "node:test";
import assert from "node:assert/strict";
import { briefItems } from "../src/briefItems.ts";
test("require a current source and leave historical task progress unknown", () => {
  const item = { text: "核实设备", source: { start: 2, end: 3 } };
  const d = {
    meeting: { id: "a" },
    summaries: [
      {
        kind: "summary",
        content: JSON.stringify({
          action_items: [item],
          decisions: [{ text: "不明确" }],
        }),
      },
    ],
    segments: [{ start_seconds: 1, end_seconds: 4, text: "核实一下设备" }],
  };
  assert.deepEqual(briefItems(d as any), [
    {
      id: "a",
      at: 2,
      text: item.text,
      label: "进展未知",
      quote: "核实一下设备",
    },
  ]);
  assert.deepEqual(briefItems({ ...d, segments: [] } as any), []);
});
