import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

type Health = {
  lost?: boolean;
  paused?: boolean;
  mic?: boolean;
  system?: boolean | null;
  preview?: number | null;
  gaps?: { track: string; start: number; end: number }[];
};

function clock(seconds: number) {
  const tenths = Math.round(Math.max(0, seconds) * 10);
  return Math.floor(tenths / 600) + ":" + ((tenths % 600) / 10).toFixed(1).padStart(4, "0");
}

export function CaptureHealth({ meetingId, live = false, seek }: {
  meetingId: string;
  live?: boolean;
  seek?: (time: number) => void;
}) {
  const [health, setHealth] = useState<Health>({});
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    let active = true;
    let timer: number | undefined;
    async function update() {
      try {
        const next = await invoke<Health>("meeting_capture_health", { meetingId });
        if (active) setHealth(next);
      } catch {
        if (active) setHealth({});
      }
      if (active && live) timer = window.setTimeout(update, 1000);
    }
    void update();
    return () => { active = false; window.clearTimeout(timer); };
  }, [meetingId, live]);
  async function retry(track: string) {
    setBusy(true);
    setError("");
    try { await invoke("retry_meeting_track", { meetingId, track }); }
    catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  }
  if (!live) {
    if (!health.gaps?.length) return null;
    return <div style={{ padding: 8, overflowY: "auto", maxHeight: 100, flexShrink: 0 }}>
      未采集的声音无法补回
      {health.gaps.map((gap, i) => <button key={i} className="btn small ghost"
        onClick={() => seek?.(Math.max(0, gap.start))}>
        {gap.track === "mic" ? "麦克风" : "系统音频"} {clock(gap.start)}–{clock(gap.end)}
      </button>)}
    </div>;
  }
  if (health.mic == null) return <span>正在检查音轨…</span>;
  if (health.paused) return <span>录音已暂停</span>;
  const stopped = health.mic && health.system !== false;
  const missing = health.mic || health.system;
  return <div role={stopped ? "alert" : "status"} style={{
    display: "flex", alignItems: "center", flexWrap: "wrap", gap: 10,
    padding: "6px 12px", background: stopped ? "#a21b25" : undefined, color: stopped ? "white" : undefined,
  }}>
    {stopped && <strong>没有音轨在采集，请立即重试</strong>}
    {(["mic", "system"] as const).map(track => <span key={track}>
      {track === "mic" ? "麦克风" : "系统音频"} · {health[track] == null ? "未启用" : health[track] ?
        <button className="btn small" disabled={busy} onClick={() => void retry(track)}>中断，重试</button> : "采集中"}
    </span>)}
    <span>实时转写 · {health.preview == null ? "未启用" : health.lost ?
      (missing ? "预览有缺失，仅已录音频可补转" : "预览有缺失，录音仍正常，可在会后补转") : health.preview > 0 ? "已开启，曾丢包，已录音频可补转" : "已开启"}</span>
    {missing && <span>未采集的声音无法补回</span>}
    {error && missing && <span>{error}</span>}
  </div>;
}
