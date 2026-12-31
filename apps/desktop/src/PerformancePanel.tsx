import { useEffect, useMemo, useState } from "react";
import { api } from "./api";
import {
  ai,
  audioQueue,
  revisionMetrics,
  reuseLabels,
  buckets,
  corrected,
  delivery,
  elapsed,
  engineLabel,
  stages,
  stream,
  summarize,
  tokens,
  type Metric,
  type Sample,
  type Stat,
} from "./performance";
import "./performance.css";

const ranges = [
  [1, "1 小时"],
  [24, "24 小时"],
  [168, "7 天"],
  [720, "30 天"],
  [2160, "90 天"],
] as const;
const number = (n?: number | null) =>
  n == null ? "—" : n.toLocaleString("zh-CN", { maximumFractionDigits: n < 10 ? 1 : 0 });
const stamp = (ms: number, date = true) =>
  new Date(ms).toLocaleString("zh-CN", {
    ...(date ? { month: "2-digit", day: "2-digit" } : {}),
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  });
const outcomes: Record<string, string> = {
  inserted: "已确认",
  sent: "已发送",
  copied: "已复制",
  failed: "失败",
  blocked: "阻止",
  not_requested: "未写入",
};

type Series = ReturnType<typeof buckets>;
function Trend({
  title,
  metrics,
  series,
  stat,
  note,
  unit,
}: {
  title: string;
  metrics: Metric[];
  series: Series;
  stat: Stat;
  note: string;
  unit?: string;
}) {
  const { bins, span } = series;
  const [hover, setHover] = useState<number | null>(null);
  const [hidden, setHidden] = useState<string[]>([]);
  const values = useMemo(
    () => metrics.map((m) => bins.map((b) => summarize(b.rows.map(m.read), stat))),
    [bins, metrics, stat],
  );
  const visible = values.filter((_, i) => !hidden.includes(metrics[i].label));
  const peak = Math.max(0, ...visible.flat().map((v) => v ?? 0));
  const scale = 10 ** Math.floor(Math.log10(Math.max(1, peak)));
  const top = Math.max(2, (Math.ceil((peak / scale) * 2) * scale) / 2);
  const width = 720,
    height = 124,
    step = width / bins.length;
  const index =
    hover == null
      ? bins.reduce((last, b, i) => (b.rows.length ? i : last), 0)
      : Math.min(hover, bins.length - 1);
  const selected = bins[index];
  const hasData = visible.some((row) => row.some((n) => n != null));
  return (
    <section className="perf-box">
      <header>
        <strong>{title}</strong>
        <small>
          {stat} · {unit ?? (stat === "总和" ? "tokens" : "ms")}
        </small>
      </header>
      <div className="perf-keys">
        {metrics.map((m, i) => (
          <button
            key={m.label}
            aria-pressed={!hidden.includes(m.label)}
            onClick={() =>
              setHidden((h) => (h.includes(m.label) ? h.filter((k) => k !== m.label) : [...h, m.label]))
            }
          >
            <i style={{ background: m.color }} />
            {m.label} <b>{number(values[i][index])}</b>
          </button>
        ))}
      </div>
      {hasData ? (
        <>
          <div className="perf-plot">
            <div className="perf-scale">
              {[top, top / 2, 0].map((n) => (
                <span key={n}>{number(n)}</span>
              ))}
            </div>
            <svg
              viewBox="0 0 720 124"
              preserveAspectRatio="none"
              aria-label={title}
              role="img"
              tabIndex={0}
              onPointerMove={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                setHover(Math.max(0, Math.floor(((e.clientX - r.left) / r.width) * bins.length)));
              }}
              onPointerLeave={() => setHover(null)}
              onKeyDown={(e) => {
                if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
                  e.preventDefault();
                  setHover(Math.max(0, Math.min(bins.length - 1, index + (e.key === "ArrowLeft" ? -1 : 1))));
                }
              }}
            >
              <rect x={index * step} width={step} height={height} fill="currentColor" opacity=".09" />
              {metrics.map((m, i) =>
                hidden.includes(m.label) ? null : (
                  <g key={m.label} stroke={m.color} fill={m.color}>
                    {values[i].map((v, j) => {
                      if (v == null) return null;
                      const y = height * (1 - v / top),
                        x = j * step,
                        prev = values[i][j - 1];
                      return (
                        <g key={j}>
                          <rect x={x} y={y} width={step} height={height - y} opacity=".14" stroke="none" />
                          <path
                            d={
                              prev == null
                                ? "M" + x + " " + y + "h" + step
                                : "M" + x + " " + height * (1 - prev / top) + "V" + y + "h" + step
                            }
                            strokeWidth="2"
                            fill="none"
                            vectorEffect="non-scaling-stroke"
                          />
                        </g>
                      );
                    })}
                  </g>
                ),
              )}
            </svg>
          </div>
          <div className="perf-axis">
            {[0, 0.25, 0.5, 0.75, 1].map((t) => (
              <span key={t}>{stamp(bins[0].start + bins.length * span * t, span > 1800000)}</span>
            ))}
          </div>
          <small>
            {stamp(selected.start)} – {stamp(selected.start + span, span >= 86400000)} ·{" "}
            {selected.rows.length} 次听写
          </small>
        </>
      ) : (
        <div className="perf-empty">{visible.length ? "此时间段没有可用读数" : "点击图例显示指标"}</div>
      )}
      <p>{note}</p>
    </section>
  );
}

function Recent({ rows }: { rows: Sample[] }) {
  const [limit, setLimit] = useState(12);
  return (
    <section className="perf-box">
      <header>
        <strong>逐次记录</strong>
        <small>点击展开 · 耗时单位 ms</small>
      </header>
      <div className="perf-table">
        <div className="perf-line">
          <span>时间</span>
          <span>录音</span>
          <span>识别</span>
          <span>修正</span>
          <span>写入</span>
          <span>总计</span>
          <span>修正状态</span>
        </div>
        {rows.slice(0, limit).map((r) => {
          const a = r.timing?.ai;
          return (
            <details key={r.created_at}>
              <summary className="perf-line">
                <span>{stamp(Date.parse(r.created_at))}</span>
                <span>{number(r.audio_ms / 1000)}s</span>
                {[stages[1], stages[3], stages[4], elapsed[0]].map((m) => (
                  <span key={m.label}>{number(m.read(r))}</span>
                ))}
                <span className={r.fallback ? "perf-warn" : ""}>
                  {r.timeout ? "超时" : r.fallback ? "回退" : corrected(r) ? "完成" : "跳过"}
                </span>
              </summary>
              <div className="perf-detail">
                <p>
                  {engineLabel(r)} · {corrected(r) ? r.model || "未知模型" : "未调用修正模型"} · 写入
                  {outcomes[r.outcome] ?? "未知"}
                </p>
                <div>
                  {[...stages, ...elapsed, ...delivery, ...stream, ...ai.slice(0, -1), ...tokens].map((m) => (
                    <span key={m.label}>
                      {m.label}{" "}
                      <b>
                        {number(m.read(r))}
                        {tokens.includes(m) ? " tokens" : ""}
                      </b>
                    </span>
                  ))}
                </div>
                <p>
                  松键前 AI 请求 {number(a?.before_stop)} 次 · 松键后{" "}
                  {number(a ? a.requests - a.before_stop : null)} 次 · 最终等待上限{" "}
                  {number(a?.final_budget_ms)} ms
                  {a?.revision_reuse && " · " + reuseLabels[a.revision_reuse]}
                </p>
                <p>
                  {r.timing?.stream?.local_review_ms != null && (
                    <>本机复听 {number(r.timing.stream.local_review_ms)} ms · {r.timing.stream.local_review_applied ? "已采纳" : "未采纳"} · </>
                  )}
                  {audioQueue(r) && audioQueue(r) + " · "}
                  预览更新 {number(r.timing?.stream?.updates)} 次 · 滞后采样{" "}
                  {number(r.timing?.stream?.lag_samples)} 次 · AI 请求 {number(a?.requests)} 次 · 有效响应{" "}
                  {number(a?.responses)} 次 · 双向用量回报 {number(a?.usage_reports)} 次
                </p>
              </div>
            </details>
          );
        })}
      </div>
      {limit < rows.length && (
        <button className="linkish" onClick={() => setLimit(limit + 30)}>
          显示更多
        </button>
      )}
    </section>
  );
}

function Charts({ rows, end, hours, stat }: { rows: Sample[]; end: number; hours: number; stat: Stat }) {
  const series = useMemo(() => buckets(rows, end, hours), [rows, end, hours]);
  if (!rows.length)
    return <section className="perf-box perf-empty">此范围内没有已保存的听写，试试更长的时间范围。</section>;
  const aiRows = rows.filter(corrected);
  const count = aiRows.filter((r) => r.timeout).length;
  const coverage = rows.reduce((sum, r) => sum + (r.timing?.ai.usage_reports ?? 0), 0);
  const requests = rows.reduce((sum, r) => sum + (r.timing?.ai.requests ?? 0), 0);
  const latest = rows[0];
  const points = [
    [
      "松键至完成 · P50",
      number(
        summarize(
          rows.map((r) => r.total_ms),
          "P50",
        ),
      ),
      "ms",
    ],
    [
      "松键至完成 · P95",
      number(
        summarize(
          rows.map((r) => r.total_ms),
          "P95",
        ),
      ),
      "ms",
    ],
    ["预览首字 · P50", number(summarize(rows.map(stream[0].read), "P50")), "ms"],
    [
      "修正超时",
      aiRows.length ? number((count / aiRows.length) * 100) + "%" : "—",
      count + " / " + aiRows.length + " 次",
    ],
  ];
  return (
    <>
      <div className="perf-stats">
        {points.map(([key, value, unit]) => (
          <div className="perf-box" key={key}>
            <small>{key}</small>
            <div>
              <strong>{value}</strong> <small>{unit}</small>
            </div>
          </div>
        ))}
      </div>
      <section className="perf-box">
        <header>
          <strong>最近一次 · {number(latest.total_ms)} ms</strong>
          <small>
            {stamp(Date.parse(latest.created_at))} · 录音 {number(latest.audio_ms / 1000)} s ·{" "}
            {outcomes[latest.outcome] ?? "未知"}
          </small>
        </header>
        <div className="perf-bar">
          {stages.map((m) => (
            <span
              key={m.label}
              style={{
                background: m.color,
                width: (100 * (m.read(latest) ?? 0)) / Math.max(1, latest.total_ms) + "%",
              }}
            />
          ))}
        </div>
        <div className="perf-keys">
          {stages.map((m) => (
            <span key={m.label}>
              <i style={{ background: m.color }} />
              {m.label} {number(m.read(latest))}
            </span>
          ))}
          {latest.fallback && <b className="perf-warn">{latest.timeout ? "AI 修正超时" : "AI 修正回退"}</b>}
        </div>
        <p>灰色为其他等待。写入包括目标准备、写入调用及结果检查，完成时间不代表已确认上屏。</p>
      </section>
      <Trend
        title="各阶段耗时"
        metrics={stages}
        series={series}
        stat={stat}
        note="按松键后的等待时间统计。预修正可与录音重叠，跳过的修正不计入分位数。"
      />
      <section className="perf-box">
        <header>
          <strong>全时段分布</strong>
          <small>有效样本 · 单位 ms</small>
        </header>
        <div className="perf-table">
          <table>
            <thead>
              <tr>
                {["指标", "次数", "平均", "P50", "P95", "最大"].map((t) => (
                  <th key={t}>{t}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {[
                ...elapsed.slice(0, 2),
                ...stages,
                ...stream,
                ...ai.slice(0, -1),
                ...elapsed.slice(2),
                ...delivery,
              ].map((m) => {
                const v = rows
                  .map(m.read)
                  .filter((n): n is number => n != null && Number.isFinite(n) && n >= 0);
                return (
                  v.length > 0 && (
                    <tr key={m.label}>
                      <td>{m.label}</td>
                      <td>{v.length}</td>
                      {(["平均", "P50", "P95"] as const).map((s) => (
                        <td key={s}>{number(summarize(v, s))}</td>
                      ))}
                      <td>{number(Math.max(...v))}</td>
                    </tr>
                  )
                );
              })}
            </tbody>
          </table>
        </div>
        <p>P50 和 P95 取排序后第 50% 和 95% 的读数，位置向上取整。未采集的指标不参与计算。</p>
      </section>
      <Trend
        title="实时识别"
        metrics={stream}
        series={series}
        stat={stat}
        note="首字从启动实时识别算起，包含开口前的静音。滞后按分句结束时间估算，间隔为预览变化之间的时间，可能包含停顿。"
      />
      <Trend
        title="AI 请求"
        metrics={ai}
        series={series}
        stat={stat}
        note="响应头、首次可用正文从各自请求发出时算起。非流式接口整段返回，无法测到模型首 token。单次平均只计收到的响应。"
      />
      <Trend
        title="增量修正复用"
        metrics={revisionMetrics}
        series={series}
        stat="总和"
        unit="次"
        note="每次进入增量收尾的听写计一次。整段复用无需再次请求，前缀复用保留已检查的部分。缺少记录的历史听写不计入。"
      />
      <Trend
        title="文字就绪与写入"
        metrics={elapsed}
        series={series}
        stat={stat}
        note="文字就绪和完成都从松键计时。目标准备、写入调用是写入阶段的子项。"
      />
      <Trend
        title="写入调用明细"
        metrics={delivery}
        series={series}
        stat={stat}
        note="系统写入包括粘贴或键入及结果验证。写入后处理只计同步等待，终端窗格的后台观察不计入完成时间。"
      />
      <Trend
        title="Token 用量"
        metrics={tokens}
        series={series}
        stat="总和"
        note={
          "所选范围内输入 " +
          number(summarize(rows.map(tokens[0].read), "总和")) +
          "、输出 " +
          number(summarize(rows.map(tokens[1].read), "总和")) +
          " tokens。" +
          coverage +
          " / " +
          requests +
          " 次已记录请求返回双向用量，超时或未上报时可能不完整，不代表账单。"
        }
      />
      <Recent rows={rows} />
    </>
  );
}

export function PerformancePanel() {
  const [hours, setHours] = useState(24);
  const [stat, setStat] = useState<Stat>("P50");
  const [engine, setEngine] = useState("");
  const [model, setModel] = useState("");
  const [version, refresh] = useState(0);
  const [data, setData] = useState<{ rows: Sample[]; end: number; hours: number }>();
  const [error, setError] = useState(false);
  useEffect(() => {
    let disposed = false,
      running = false;
    async function load() {
      if (running) return;
      running = true;
      try {
        const rows = await api.dictationPerformance(hours);
        if (!disposed) {
          setData({ rows, end: Date.now(), hours });
          setError(false);
        }
      } catch {
        if (!disposed) setError(true);
      } finally {
        running = false;
      }
    }
    void load();
    const timer = window.setInterval(() => {
      if (!document.hidden) void load();
    }, 30000);
    return () => {
      disposed = true;
      window.clearInterval(timer);
    };
  }, [hours, version]);
  const rows = useMemo(
    () =>
      data?.rows
        .slice(0, 5000)
        .filter(
          (r) => (!engine || engineLabel(r) === engine) && (!model || (corrected(r) && r.model === model)),
        ) ?? [],
    [data, engine, model],
  );
  return (
    <div className="perf">
      <div className="perf-controls">
        <div>
          {ranges.map(([n, label]) => (
            <button
              key={n}
              aria-pressed={n === hours}
              onClick={() => {
                setHours(n);
                setEngine("");
                setModel("");
              }}
            >
              {label}
            </button>
          ))}
        </div>
        <select aria-label="识别引擎" value={engine} onChange={(e) => setEngine(e.target.value)}>
          <option value="">全部引擎</option>
          {[...new Set(data?.rows.map(engineLabel).filter(Boolean))].map((e) => (
            <option key={e}>{e}</option>
          ))}
        </select>
        <select aria-label="修正模型" value={model} onChange={(e) => setModel(e.target.value)}>
          <option value="">全部模型</option>
          {[...new Set(data?.rows.filter(corrected).map((r) => r.model))].map(
            (m) => m && <option key={m}>{m}</option>,
          )}
        </select>
        <select aria-label="延迟统计方式" value={stat} onChange={(e) => setStat(e.target.value as Stat)}>
          {["P50", "P95", "平均"].map((v) => (
            <option key={v}>{v}</option>
          ))}
        </select>
        <button onClick={() => refresh((v) => v + 1)}>刷新</button>
      </div>
      {error ? (
        <div role="alert">读取性能数据失败，请刷新重试。</div>
      ) : data?.hours !== hours ? (
        <div>正在读取本机记录…</div>
      ) : (
        <>
          <small>
            {rows.length} 次听写{data.rows.length > 5000 ? " · 仅显示最近 5,000 次" : ""} ·{" "}
            {stamp(data.end, false)} 更新 · 每 30 秒刷新 · 缺失数据留空，旧记录不补算
          </small>
          <Charts rows={rows} end={data.end} hours={hours} stat={stat} />
        </>
      )}
    </div>
  );
}
