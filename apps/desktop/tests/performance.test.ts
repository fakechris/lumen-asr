import test from "node:test";
import assert from "node:assert/strict";
import { engineLabel, buckets, summarize, stages, tokens, stream, type Sample } from "../src/performance.ts";

test("nearest-rank percentiles exclude missing and invalid samples, retain zero", () => {
  const values = [...Array.from({ length: 20 }, (_, i) => i), null, undefined, NaN, -1];
  assert.equal(summarize(values, "P95"), 18);
  assert.equal(summarize(values, "P50"), 9);
  assert.equal(summarize(values, "平均"), 9.5);
  assert.equal(summarize([null, undefined], "总和"), null);
  assert.equal(summarize([0, 5, null], "总和"), 5);
});
test("time bins retain gaps and include each boundary just once", () => {
  const end = Date.UTC(2026, 9, 4, 3);
  const rows = [-3600001, -3600000, -3540000, 0, 1].map(
    (t) => ({ created_at: new Date(end + t).toISOString() }) as Sample,
  );
  const { bins } = buckets(rows, end, 1);
  assert.equal(bins.length, 60);
  assert.deepEqual(bins.map((b) => b.rows.length).slice(0, 3), [1, 1, 0]);
  assert.equal(bins[59].rows.length, 1);
  assert.equal(bins.flatMap((b) => b.rows).length, 3);
});
test("bypassed correction and old stream metrics do not create artificial zeros", () => {
  const old = { corrector_ms: 0, timing: null, insert_ms: 0, outcome: "not_requested" } as Sample;
  for (const m of [...tokens, ...stream, stages[3], stages[4]])
    assert.equal(summarize([m.read(old)], "平均"), null);
});

test("a batch fallback retains diagnostics without claiming streaming success", () => {
  const row = { engine: "batch", timing: { stream: { batch_fallback: true, two_pass: true } } } as Sample;
  assert.equal(engineLabel(row), "batch · 回退批量识别");
});
