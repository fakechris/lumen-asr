import test from "node:test";
import assert from "node:assert/strict";
import { snapshot, validatedClaims } from "../src/liveQuestion.ts";
const line = {
  meetingId: "a",
  segmentId: "s",
  startSeconds: 60,
  endSeconds: 65,
  isFinal: true,
  text: "延期",
};
test("isolate meeting and five minute window, excluding partials and future text", () => {
  assert.deepEqual(
    snapshot(
      [
        line,
        { ...line, meetingId: "b" },
        { ...line, isFinal: false },
        { ...line, startSeconds: 59 },
        { ...line, endSeconds: 361 },
      ],
      "a",
      360,
      true,
    ),
    [line],
  );
  assert.equal(snapshot([line], "a", 361, true).length, 0);
  assert.equal(snapshot([line], "a", 100, true).length, 1);
});
test("reject invalid source indices and missing references", () => {
  const raw = JSON.stringify([
    { source: 0, text: "延期" },
    { source: 1, text: "通过" },
    { text: "未知" },
  ]);
  assert.deepEqual(validatedClaims(raw, 1), [{ source: 0, text: "延期" }]);
  assert.deepEqual(validatedClaims("oops", 1), []);
});
