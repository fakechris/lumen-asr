type Reading = number | null;
export type Sample = {
  created_at: string;
  engine: string;
  model: string | null;
  audio_ms: number;
  preprocess_ms: number;
  asr_ms: number;
  enhancement_ms: number;
  corrector_ms: number;
  insert_ms: number;
  total_ms: number;
  fallback: boolean;
  timeout: boolean;
  outcome: string;
  timing: null | {
    focus_ms: Reading;
    delivery_ms: Reading;
    before_inject_ms: Reading;
    inject_ms: Reading;
    after_inject_ms: Reading;
    text_ready_ms: Reading;
    stream: null | {
      recorded_samples?: Reading;
      local_review_ms?: Reading;
      local_review_applied?: boolean | null;
      queued_samples?: Reading;
      peak_buffer_units?: Reading;
      queue_overflow?: boolean | null;
      batch_fallback?: boolean;
      two_pass: boolean;
      incremental: boolean;
      pause_preview: boolean;
      first_partial_ms: Reading;
      updates: number;
      mean_gap_ms: Reading;
      max_gap_ms: Reading;
      mean_lag_ms: Reading;
      lag_samples: number;
      finish_ms: Reading;
    };
    ai: {
      revision_reuse?: "full" | "prefix" | "miss" | null;
      requests: number;
      before_stop: number;
      final_budget_ms: Reading;
      responses: number;
      first_headers_ms: Reading;
      first_text_ms: Reading;
      response_sum_ms: number;
      usage_reports: number;
      input_tokens: Reading;
      output_tokens: Reading;
    };
  };
};

export type Metric = {
  label: string;
  color: string;
  read: (row: Sample) => Reading | undefined;
};
const blue = "#4583ce",
  green = "#299b83",
  orange = "#d78a38",
  purple = "#9870c8",
  red = "#d66159";
export function engineLabel(r: Sample) {
  const s = r.timing?.stream;
  if (!s) return r.engine || "未知引擎";
  if (s.batch_fallback) return (r.engine || "未知引擎") + " · 回退批量识别";
  const mode = s.pause_preview ? "停顿预修正" : s.incremental ? "增量修正" : s.two_pass ? "二遍识别" : "实时";
  return r.engine + " · " + mode;
}

export const corrected = (r: Sample) =>
  r.corrector_ms > 0 && (r.timing ? r.timing.ai.requests > 0 : !!r.model);
export const stages: Metric[] = [
  { label: "预处理", color: purple, read: (r) => r.preprocess_ms },
  { label: "识别", color: green, read: (r) => r.asr_ms },
  { label: "增强", color: "#869461", read: (r) => r.enhancement_ms || null },
  { label: "AI 修正", color: blue, read: (r) => (corrected(r) ? r.corrector_ms : null) },
  { label: "写入", color: orange, read: (r) => (r.outcome === "not_requested" ? null : r.insert_ms) },
];
export const elapsed: Metric[] = [
  { label: "松键至完成", color: red, read: (r) => r.total_ms },
  { label: "文字就绪", color: purple, read: (r) => r.timing?.text_ready_ms },
  { label: "目标准备", color: green, read: (r) => r.timing?.focus_ms },
  { label: "写入调用", color: blue, read: (r) => r.timing?.delivery_ms },
];
export const delivery: Metric[] = [
  { label: "写入前准备", color: purple, read: (r) => r.timing?.before_inject_ms },
  { label: "系统写入与验证", color: blue, read: (r) => r.timing?.inject_ms },
  { label: "写入后处理", color: orange, read: (r) => r.timing?.after_inject_ms },
];
export const stream: Metric[] = [
  { label: "预览首字", color: green, read: (r) => r.timing?.stream?.first_partial_ms },
  { label: "实时滞后", color: orange, read: (r) => r.timing?.stream?.mean_lag_ms },
  { label: "更新间隔", color: blue, read: (r) => r.timing?.stream?.mean_gap_ms },
  { label: "最长间隔", color: red, read: (r) => r.timing?.stream?.max_gap_ms },
  { label: "等待终稿", color: purple, read: (r) => r.timing?.stream?.finish_ms },
];
export const ai: Metric[] = [
  { label: "响应头", color: green, read: (r) => r.timing?.ai.first_headers_ms },
  { label: "首次正文", color: purple, read: (r) => r.timing?.ai.first_text_ms },
  {
    label: "单次平均",
    color: orange,
    read: (r) => {
      const a = r.timing?.ai;
      return a?.responses ? a.response_sum_ms / a.responses : null;
    },
  },
  stages[3],
];
export const tokens: Metric[] = [
  { label: "输入", color: green, read: (r) => r.timing?.ai.input_tokens },
  { label: "输出", color: blue, read: (r) => r.timing?.ai.output_tokens },
];
export type Stat = "P50" | "P95" | "平均" | "总和";
export function summarize(readings: (Reading | undefined)[], stat: Stat): Reading {
  const values = readings.filter((v): v is number => typeof v === "number" && Number.isFinite(v) && v >= 0);
  const n = values.length;
  if (!n) return null;
  if (stat === "平均" || stat === "总和")
    return values.reduce((a, b) => a + b, 0) / (stat === "平均" ? n : 1);
  values.sort((a, b) => a - b);
  return values[Math.ceil(n * (stat === "P95" ? 0.95 : 0.5)) - 1];
}

export function buckets(rows: Sample[], end: number, hours: number) {
  const count = hours === 1 ? 60 : hours === 24 ? 48 : hours === 168 ? 56 : hours === 720 ? 60 : 90;
  const span = (hours * 3600000) / count;
  const start = end - count * span;
  const bins = Array.from({ length: count }, (_, i) => ({ start: start + i * span, rows: [] as Sample[] }));
  for (const row of rows) {
    const time = Date.parse(row.created_at);
    if (!(time >= start && time <= end)) continue;
    bins[Math.min(count - 1, Math.floor((time - start) / span))].rows.push(row);
  }
  return { bins, span };
}

export const reuseLabels = { full: "整段复用", prefix: "前缀复用", miss: "未复用" };
export const revisionMetrics: Metric[] = (["full", "prefix", "miss"] as const).map((kind, i) => ({
  label: reuseLabels[kind],
  color: [green, blue, orange][i],
  read: (row: Sample) => {
    const value = row.timing?.ai.revision_reuse;
    return value == null ? null : Number(value === kind);
  },
}));

export function audioQueue(row: Sample) {
  const s = row.timing?.stream;
  if (s?.queued_samples == null || s.recorded_samples == null) return null;
  const difference = s.recorded_samples - s.queued_samples;
  const status = s.queue_overflow ? "缓冲溢出" : difference === 0 ? "采样数一致" : "采样数差 " + difference;
  return "实时入队 " + s.queued_samples + " / 录音 " + s.recorded_samples + " · " + status;
}
