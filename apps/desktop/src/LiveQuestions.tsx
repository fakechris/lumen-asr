import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { validatedClaims, snapshot, type Claim } from "./liveQuestion";

type Line = Parameters<typeof snapshot>[0][number];
type Answer = {
  lines: (Line & { speaker: string })[];
  items: Claim[];
  question: string;
  until: number;
};

export function LiveQuestions({
  lines,
  meetingId,
  clock,
  speaker,
}: {
  lines: Line[];
  meetingId: string;
  clock: (time: number) => string;
  speaker: (id: string) => string;
}) {
  const generation = useRef(0);
  const [question, setQuestion] = useState("");
  const [recent, setRecent] = useState(true);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState("");
  const [answer, setAnswer] = useState<Answer>();
  useEffect(
    () => () => {
      generation.current++;
    },
    [],
  );

  async function ask(q: string, short: boolean) {
    if (busy || !q.trim()) return;
    const request = ++generation.current;
    setNotice("");
    setAnswer(undefined);
    setBusy(true);
    try {
      const { seconds } = await invoke<{ seconds: number }>("live_snapshot", {
        meetingId,
        history: false,
      });
      if (request !== generation.current) return;
      const rows = snapshot(lines, meetingId, seconds, short).map((l) => ({
        ...l,
        speaker: speaker(l.segmentId),
      }));
      if (!rows.length)
        return setNotice("所选时段还没有稳定的实时稿，请稍后再试。");
      const evidence = rows.map((l, source) => ({
        source,
        speaker: l.speaker,
        text: l.text,
      }));
      const until = Math.max(
        ...rows.map((l) => l.endSeconds ?? l.startSeconds),
      );
      const raw = await invoke<string>("ask_live", {
        meetingId,
        question: q,
        evidence,
      });
      if (request !== generation.current) return;
      setAnswer({
        lines: rows,
        items: validatedClaims(raw, rows.length),
        question: q,
        until,
      });
    } catch (e) {
      if (request === generation.current) setNotice(String(e));
    } finally {
      if (request === generation.current) setBusy(false);
    }
  }

  return (
    <details className="live-questions">
      <summary>问本场会议 · 实时稿</summary>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          void ask(question, recent);
        }}
      >
        <select
          aria-label="提问范围"
          value={recent ? "recent" : "all"}
          onChange={(e) => setRecent(e.target.value === "recent")}
        >
          <option value="recent">最近五分钟</option>
          <option value="all">本场至今</option>
        </select>
        <input
          aria-label="问本场会议"
          maxLength={500}
          placeholder="刚才决定了什么？"
          value={question}
          onChange={(e) => setQuestion(e.target.value)}
        />
        {busy ? (
          <button
            type="button"
            className="btn small"
            onClick={(e) => {
              e.preventDefault();
              generation.current++;
              setBusy(false);
            }}
          >
            取消
          </button>
        ) : (
          <button className="btn small" disabled={!question.trim()}>
            提问
          </button>
        )}
      </form>
      {["回顾讨论", "已定事项", "待确认与建议追问"].map((q) => (
        <button
          className="btn small"
          type="button"
          key={q}
          disabled={busy}
          onClick={() => void ask(q, recent)}
        >
          {q}
        </button>
      ))}
      <div role="status">{busy ? "正在核对实时稿…" : notice}</div>
      {answer && (
        <>
          <p>
            {answer.question} · 临时回答，依据{" "}
            {clock(answer.lines[0].startSeconds)} 至 {clock(answer.until)}{" "}
            的已确认片段，可能有缺漏
          </p>
          {!answer.items.length && <p>没有足够的可核对依据。</p>}
          {answer.items.map((item, i) => {
            const line = answer.lines[item.source];
            return (
              <details key={i}>
                <summary>
                  {item.suggestion ? "建议追问 · " : ""}
                  {item.text} <strong>{clock(line.startSeconds)}</strong>
                </summary>
                <blockquote>
                  {line.speaker} · {line.text}
                </blockquote>
                {lines.find((l) => l.segmentId === line.segmentId)?.text !==
                line.text ? (
                  "原话已修订或撤回"
                ) : (
                  <button
                    type="button"
                    className="btn small"
                    onClick={() =>
                      document
                        .getElementById("live-" + line.segmentId)
                        ?.scrollIntoView({ block: "center" })
                    }
                  >
                    定位原话
                  </button>
                )}
              </details>
            );
          })}
        </>
      )}
    </details>
  );
}
