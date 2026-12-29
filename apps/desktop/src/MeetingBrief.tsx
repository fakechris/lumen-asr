import { useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { api } from "./api";
import { briefItems } from "./briefItems";
import type { Meeting, MeetingDetail } from "./types";
type EventInfo = {
  title: string;
  start: number;
  key: string;
  existing: string | null;
  history: string[];
};
export function MeetingBrief({
  meetings,
  onOpen,
  start,
  disabled,
}: {
  meetings: Meeting[];
  onOpen: (id: string, seconds?: number) => void;
  start: (event: EventInfo) => void;
  disabled: boolean;
}) {
  const [event, setEvent] = useState<EventInfo>();
  const [history, setHistory] = useState<MeetingDetail[]>([]);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  const generation = useRef(0);
  async function refresh() {
    const token = ++generation.current;
    setLoading(true);
    setEvent(undefined);
    setHistory([]);
    setError("");
    try {
      const e = await invoke<EventInfo>("meeting_brief");
      const rows = await Promise.all(
        e.history.map((id) => api.getMeetingDetail(id).catch(() => null)),
      );
      if (token !== generation.current) return;
      setEvent(e);
      setHistory(rows.filter((d): d is MeetingDetail => !!d));
    } catch (e) {
      if (token === generation.current) setError(String(e));
    } finally {
      if (token === generation.current) setLoading(false);
    }
  }
  async function include(id: string) {
    const token = generation.current;
    if (!id) return;
    try {
      const parts = await api.recordingParts(id);
      const details = await Promise.all(parts.filter(m => m.status === "ready").reverse().map(m => api.getMeetingDetail(m.id)));
      if (token === generation.current)
        setHistory(prev => [...prev, ...details.filter((d): d is MeetingDetail =>
          !!d && !prev.some(v => v.meeting.id === d.meeting.id))]);
    } catch {
      if (token === generation.current) setError("会议不可用，请刷新");
    }
  }
  async function jump(row: ReturnType<typeof briefItems>[number]) {
    const d = await api.getMeetingDetail(row.id).catch(() => null);
    if (
      !d ||
      !briefItems(d).some(
        (current) => JSON.stringify(current) === JSON.stringify(row),
      )
    ) {
      setHistory((prev) => prev.filter((v) => v.meeting.id !== row.id));
      setError("历史内容已变化，请刷新简报");
      return;
    }
    onOpen(row.id, row.at);
  }
  return (
    <details
      style={{ padding: "8px 0" }}
      onToggle={(e) => {
        if (e.currentTarget.open) void refresh();
        else generation.current++;
      }}
    >
      <summary style={{ cursor: "pointer" }}>
        会前简报 · 读取当前或一小时内的日程
      </summary>
      {loading && "正在读取日程…"}
      {error && <p role="status">{error}</p>}
      {event && (
        <>
          <p>
            <strong>{event.title}</strong> ·{" "}
            {new Date(event.start * 1000).toLocaleString()}
          </p>
          <button
            className="btn small"
            disabled={disabled}
            onClick={() =>
              event.existing ? onOpen(event.existing) : start(event)
            }
          >
            {event.existing ? "打开已有会议" : "开始录制这场会议"}
          </button>
          <button className="btn small" onClick={() => void refresh()}>
            刷新
          </button>
          <select
            aria-label="手动加入参考会议"
            value=""
            onChange={(e) => void include(e.currentTarget.value)}
          >
            <option value="">加入其他参考会议…</option>
            {meetings
              .filter(
                (m) =>
                  m.status === "ready" &&
                  m.id !== event.existing &&
                  !history.some((v) => v.meeting.id === m.id),
              )
              .map((m) => (
                <option key={m.id} value={m.id}>
                  {m.title || "未命名"} ·{" "}
                  {new Date(m.created_at).toLocaleDateString()}
                </option>
              ))}
          </select>
          {!history.length && <p>暂无同系列历史，可手动选择参考会议。</p>}
          {history.map((d) => (
            <section key={d.meeting.id}>
              <p>
                {event.history.includes(d.meeting.id) ? "同系列" : "手动加入"} ·{" "}
                {d.meeting.title} ·{" "}
                {new Date(d.meeting.created_at).toLocaleDateString()}
              </p>
              {briefItems(d).length === 0 && (
                <button
                  className="btn small"
                  onClick={() => onOpen(d.meeting.id)}
                >
                  暂无带出处的事项，查看原记录
                </button>
              )}
              {briefItems(d).map((row, i) => (
                <div key={i}>
                  <button
                    className="meeting-source"
                    onClick={() => void jump(row)}
                  >
                    {Math.floor(row.at / 60)}:
                    {String(Math.floor(row.at % 60)).padStart(2, "0")}
                  </button>{" "}
                  {row.label} · {row.text}
                  <blockquote>{row.quote}</blockquote>
                </div>
              ))}
            </section>
          ))}
        </>
      )}
    </details>
  );
}
