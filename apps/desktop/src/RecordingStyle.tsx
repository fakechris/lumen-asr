import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { api, type MinutesTemplateInfo } from "./api";

type Choice = [boolean, string | null, string | null, string];

export function RecordingStyle({ meetingId }: { meetingId: string }) {
  const [styles, setStyles] = useState<MinutesTemplateInfo[]>([]);
  const [choice, setChoice] = useState<Choice>();
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const [refresh, setRefresh] = useState(0);
  const revision = useRef(0);

  useEffect(() => {
    let disposed = false;
    const load = async () => {
      const request = revision.current;
      try {
        const [list, result] = await Promise.all([
          api.listMinutesTemplates(),
          invoke<Choice>("meeting_style", { meetingId }),
        ]);
        if (!disposed && revision.current === request) {
          setStyles(list);
          setChoice(result);
          setError("");
        }
      } catch (e) {
        if (!disposed) setError(String(e));
      }
    };
    void load();
    // The calendar lookup runs after the recorder starts.
    const timer = window.setTimeout(load, 3500);
    return () => {
      disposed = true;
      window.clearTimeout(timer);
    };
  }, [meetingId, refresh]);

  async function save(series: boolean, name: string) {
    revision.current++;
    setSaving(true);
    try {
      setChoice(await invoke<Choice>("meeting_style", { meetingId, series, name: name || null }));
      setError("");
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  }

  if (!choice) return error ? <small role="alert">{error}</small> : null;
  const [linked, selected, series, effective] = choice;
  function picker(label: string, value: string | null, recurring: boolean) {
    return <label>{label} <select disabled={saving} value={value ?? ""}
      onChange={e => void save(recurring, e.currentTarget.value)}>
      <option value="">{recurring ? "跟随全局" : "自动"}</option>
      {value && !styles.some(s => s.id === value) && <option disabled value={value}>模板已移除</option>}
      {styles.map(s => <option value={s.id} key={s.id}>{s.name}</option>)}
    </select></label>;
  }
  return <details onToggle={e => { if (e.currentTarget.open) setRefresh(x => x+1); }} style={{ padding: "6px 0", fontSize: 13 }}>
    <summary style={{cursor:"pointer"}}>纪要模板 · {effective}</summary>
    <div>{picker("仅本场", selected, false)}</div>
    {linked && <div>{picker("系列默认", series, true)}</div>}
    {error && <small role="alert">{error}</small>}
  </details>;
}
