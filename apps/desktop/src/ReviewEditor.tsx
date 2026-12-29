import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import type { MeetingDetail, Minutes } from "./types";
import { pickMinutesRow } from "./meetingDraft";

type Version = { notes: string; minutes: string | null };
type Draft = { notes: string; doc: Minutes };

function decode(notes: string, content?: string | null): Draft {
  const doc: Minutes = {
    one_liner: "",
    decisions: [],
    discussion: [],
    action_items: [],
    open_questions: [],
  };
  try {
    if (content) Object.assign(doc, JSON.parse(content));
  } catch {
    /* Unstructured legacy notes remain readable in the main panel. */
  }
  return { notes, doc };
}

function display(doc: Minutes) {
  const at = (item: {source?: {start:number;end:number}|null}) =>
    item.source ? " (" + item.source.start + "–" + item.source.end + "s)" : "";
  return [
    doc.one_liner,
    ...doc.decisions.map((i) => "决定 · " + i.text + at(i)),
    ...doc.action_items.map((i) =>
      ["待办", i.text, i.owner, i.due].filter(Boolean).join(" · ") + at(i),
    ),
    ...doc.discussion.map((i) => "讨论 · " + i.topic + at(i)),
    ...doc.open_questions.map((i) => "待确认 · " + i.text + at(i)),
  ].join("\n");
}

export function ReviewEditor({
  detail,
  reload,
  dirtyRef,
}: {
  detail: MeetingDetail;
  reload: () => Promise<void>;
  dirtyRef: {current:boolean};
}) {
  const { meeting, summaries } = detail;
  const manual = summaries.find(
    (s) => s.kind === "summary" && s.model === "user-edited",
  );
  const original = pickMinutesRow(
    summaries.filter((s) => s.model !== "user-edited"),
  )?.content;
  const [base, setBase] = useState<Version>({
    notes: meeting.notes,
    minutes: manual?.content ?? null,
  });
  const [draft, setDraft] = useState(() =>
    decode(base.notes, base.minutes ?? original),
  );
  const [previous, setPrevious] = useState<Version>();
  const [busy, setBusy] = useState(false);
  const [waiting, setWaiting] = useState(false);
  const [error, setError] = useState("");
  const [field, setField] = useState(0);
  const [suggestion, setSuggestion] = useState<Draft>();
  const revision = useRef(0);
  const { doc } = draft;
  const fields: [string, string, (d: Draft, t: string) => void][] = [
    ["我的笔记", draft.notes, (d, t) => (d.notes = t)],
    ["纪要摘要", doc.one_liner, (d, t) => (d.doc.one_liner = t)],
  ];
  for (const [key, label] of [
    ["decisions", "决定"],
    ["action_items", "待办"],
    ["discussion", "讨论"],
    ["open_questions", "待确认"],
  ] as const) {
    doc[key]?.forEach((item, i) =>
      fields.push([
        label + " " + (i + 1),
        "topic" in item ? item.topic : item.text,
        (d, t) => {
          const row = d.doc[key][i];
          if ("topic" in row) row.topic = t;
          else row.text = t;
        },
      ]),
    );
  }
  const active = fields[field] ?? fields[0];
  const initial = decode(base.notes, base.minutes ?? original);
  const changedDoc = JSON.stringify(doc) !== JSON.stringify(initial.doc);
  const dirty = changedDoc || draft.notes !== base.notes;
  useEffect(() => {
    dirtyRef.current = dirty || busy;
    return () => {dirtyRef.current = false;};
  }, [dirtyRef, dirty, busy]);
  function replace(value: Draft) {
    revision.current++;
    setDraft(value);
    setSuggestion(undefined);
    setWaiting(false);
  }

  async function save(value: Draft, undo = false) {
    const next = undo
      ? previous!
      : {
          notes: value.notes,
          minutes:
            JSON.stringify(value.doc) === JSON.stringify(initial.doc)
              ? base.minutes
              : JSON.stringify(value.doc),
        };
    setBusy(true);
    setError("");
    try {
      await invoke("edit_review", {
        meetingId: meeting.id,
        ...base,
        nextNotes: next.notes,
        nextMinutes: next.minutes,
      });
      const before = value === suggestion ? {
        notes:draft.notes,minutes:changedDoc ? JSON.stringify(doc) : base.minutes
      } : base;
      setPrevious(undo ? undefined : before);
      setBase(next);
      replace(decode(next.notes, next.minutes ?? original));
      setField(0);
      await reload();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  async function polish() {
    const request = ++revision.current;
    setWaiting(true);
    setError("");
    setSuggestion(undefined);
    try {
      const text = await invoke<string>("suggest_review", { text: active[1] });
      if (request !== revision.current) return;
      const next = structuredClone(draft);
      active[2](next, text);
      setSuggestion(next);
    } catch (e) {
      if (request === revision.current) setError(String(e));
    } finally {
      if (request === revision.current) setWaiting(false);
    }
  }

  return (
    <details className="meeting-review-editor">
      <summary>
        我的笔记与纪要 {dirty ? "· 未保存" : manual ? "· 已修订" : ""}
      </summary>
      <select
        aria-label="编辑内容"
        disabled={busy}
        value={field}
        onChange={(e) => {
          replace(draft);
          setField(Number(e.target.value));
        }}
      >
        {fields.map(([label], i) => (
          <option key={label} value={i}>
            {label}
          </option>
        ))}
      </select>
      <textarea
        rows={6}
        placeholder="写下补充内容"
        aria-label={active[0]}
        disabled={busy}
        value={active[1]}
        onChange={(e) => {
          const next = structuredClone(draft);
          active[2](next, e.target.value);
          replace(next);
        }}
      />
      <button
        className="btn small"
        disabled={busy || !dirty}
        onClick={() => void save(draft)}
      >
        保存修改
      </button>
      <button
        className="btn small"
        disabled={busy || waiting || !active[1]?.trim()}
        onClick={() => void polish()}
      >
        {waiting ? "润色中…" : "AI 润色本段"}
      </button>
      {previous && (
        <button
          className="btn small"
          disabled={busy || dirty}
          onClick={() => void save(draft, true)}
        >
          撤销上次保存
        </button>
      )}
      {base.minutes && original && (
        <button
          className="btn small"
          disabled={busy || waiting || dirty}
          onClick={() => setSuggestion(decode(draft.notes, original))}
        >
          对比自动纪要
        </button>
      )}
      {suggestion && (
        <>
          <p>保留当前版本，直到你接受修改。</p>
          <del>
            {suggestion.notes !== draft.notes ? draft.notes : display(doc)}
          </del>
          <ins>
            {suggestion.notes !== draft.notes
              ? suggestion.notes
              : display(suggestion.doc)}
          </ins>
          <button
            className="btn small"
            disabled={busy}
            onClick={() => void save(suggestion)}
          >
            接受并保存
          </button>
          <button
            className="btn small"
            disabled={busy}
            onClick={() => setSuggestion(undefined)}
          >
            拒绝
          </button>
        </>
      )}
      {error && <p role="alert">{error}</p>}
    </details>
  );
}
