import { CaptureHealth } from "./CaptureHealth";
import type {
  ChangeEvent,
  Dispatch,
  KeyboardEvent as ReactKeyboardEvent,
  MutableRefObject,
  ReactNode,
  SetStateAction,
} from "react";
import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { MeetingBrief } from "./MeetingBrief";
import { LiveQuestions } from "./LiveQuestions";
import { api } from "./api";
import { RecordingStyle } from "./RecordingStyle";
import { ReviewEditor } from "./ReviewEditor";
import {
  useMeetingModels,
  type MeetingModels,
  type ModelProgressState,
  type ModelTarget,
} from "./meetingModels";
import { Icon } from "./Icons";
import { diarGuidance, isNoLlmMarker } from "./meetingGuidance";
import {
  minutesOriginLabel,
  pickMinutesRow,
  type MinutesOrigin,
} from "./meetingDraft";
import { isMeaningfulMeetingTrim } from "./meetingTrim";
import {
  detailEscapeGoesBack,
  libraryKeyAction,
  moveCursor,
  searchFieldLabel,
  splitSnippet,
} from "./meetingSearch";
import {
  askKeyAction,
  citationLabel,
  formatCitationTime,
  formatMeetingDate,
  splitAnswer,
} from "./meetingAsk";
import { buildSpeakerColorMap, colorForSpeaker } from "./speakerColors";
import type {
  AskMeetingsResult,
  ActionItem,
  EnrolledSpeaker,
  ExportTarget,
  LiveAnnotation,
  Meeting,
  MeetingDetail,
  MeetingSearchHit,
  MeetingStatus,
  Minutes,
  Speaker,
  SourceRef,
  TabId,
  TranscriptSegment,
} from "./types";

// ---- formatting helpers -------------------------------------------------

const STATUS_META: Record<
  MeetingStatus,
  { label: string; tone: "live" | "work" | "done" | "bad" }
> = {
  recording: { label: "录制中", tone: "live" },
  processing: { label: "处理中", tone: "work" },
  transcribing: { label: "转录中", tone: "work" },
  summarizing: { label: "总结中", tone: "work" },
  ready: { label: "完成", tone: "done" },
  failed: { label: "失败", tone: "bad" },
};

const IN_PROGRESS: MeetingStatus[] = [
  "recording",
  "processing",
  "transcribing",
  "summarizing",
];

function isInProgress(status: MeetingStatus): boolean {
  return IN_PROGRESS.includes(status);
}

function meetingTitle(m: Meeting): string {
  const t = m.title?.trim();
  return t && t.length > 0 ? t : "未命名会议";
}

function pad2(n: number): string {
  return n < 10 ? `0${n}` : String(n);
}

/** mm:ss (or h:mm:ss) for a duration in seconds. */
function formatDuration(seconds?: number | null): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds <= 0) return "—";
  const s = Math.round(seconds);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  return h > 0 ? `${h}:${pad2(m)}:${pad2(sec)}` : `${m}:${pad2(sec)}`;
}

/** mm:ss timestamp used for click-to-jump labels. */
function formatClock(seconds: number): string {
  const s = Math.max(0, Math.round(seconds));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  return h > 0 ? `${h}:${pad2(m)}:${pad2(sec)}` : `${pad2(m)}:${pad2(sec)}`;
}

function startOfDay(d: Date): number {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
}

/** 今天 / 昨天 / 更早 grouping key for the list. */
function dayGroup(iso: string): "today" | "yesterday" | "earlier" {
  const then = new Date(iso);
  if (Number.isNaN(then.getTime())) return "earlier";
  const today = startOfDay(new Date());
  const day = startOfDay(then);
  const oneDay = 86_400_000;
  if (day === today) return "today";
  if (day === today - oneDay) return "yesterday";
  return "earlier";
}

const GROUP_LABEL: Record<"today" | "yesterday" | "earlier", string> = {
  today: "今天",
  yesterday: "昨天",
  earlier: "更早",
};

function formatTimeOfDay(iso: string): string {
  try {
    return new Date(iso).toLocaleTimeString([], {
      hour: "2-digit",
      minute: "2-digit",
    });
  } catch {
    return iso;
  }
}

function formatFullDate(iso: string): string {
  try {
    return new Date(iso).toLocaleString();
  } catch {
    return iso;
  }
}

/**
 * A speaker's display: confirmed speakers show their name; an unconfirmed
 * cluster shows its engine label and is flagged so the UI never presents a
 * tentative cluster as a real identity (docs/MEETING_M4_UX.md, 说话人修正).
 */
function speakerDisplay(speaker?: Speaker | null): {
  name: string;
  confirmed: boolean;
} {
  if (!speaker) return { name: "未知说话人", confirmed: false };
  const name = speaker.display_name?.trim();
  if (name && name.length > 0) return { name, confirmed: true };
  return { name: speaker.label, confirmed: false };
}

/** True when the meeting is `ready` but its minutes were skipped because no LLM
 * was configured (the backend leaves a sentinel `summary` row). */
function noLlmMinutes(detail: MeetingDetail): boolean {
  const row = detail.summaries.find((s) => s.kind === "summary");
  return row != null && isNoLlmMarker(row.content);
}

/** Parse the structured Minutes JSON to render: the final `summary`-kind row,
 * else the live-transcript draft, else the local recap (see `pickMinutesRow`
 * for the order). The no-LLM sentinel is never rendered as real minutes. */
function parseMinutes(
  detail: MeetingDetail,
): { minutes: Minutes; origin: MinutesOrigin } | null {
  const row = pickMinutesRow(detail.summaries);
  if (!row) return null;
  try {
    const raw = JSON.parse(row.content) as Partial<Minutes>;
    return {
      minutes: {
        one_liner: raw.one_liner ?? "",
        decisions: raw.decisions ?? [],
        action_items: raw.action_items ?? [],
        discussion: raw.discussion ?? [],
        open_questions: raw.open_questions ?? [],
      },
      origin: row.origin,
    };
  } catch {
    return null;
  }
}

// ---- panel root ---------------------------------------------------------

export function MeetingPanel({
  onError,
  onNavigate,
  onToast,
  openMeeting,
  onOpenMeetingConsumed,
}: {
  onError: (e: string | null) => void;
  /** Switch the top-level app tab (used by the "配置 LLM" / "去设置" links). */
  onNavigate?: (tab: TabId) => void;
  /** Surface a brief notification toast at the top level. */
  onToast?: (text: string) => void;
  /** Meeting to open programmatically (dock icon / notification click). */
  openMeeting?: { id: string; seq: number } | null;
  /** Tell the parent the request was consumed (so a repeat click re-fires). */
  onOpenMeetingConsumed?: () => void;
}) {
  const dirtyReview=useRef(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  // 问会议 state lives here, not in the library: opening a citation unmounts
  // the library, and checking citations one by one must not lose the answer.
  const [askMode, setAskMode] = useState(false);
  const [askQuestion, setAskQuestion] = useState("");
  const [askResult, setAskResult] = useState<AskMeetingsResult | null>(null);
  // Where to land in the opened meeting (seconds), e.g. from a 问会议 citation.
  const [openSeek, setOpenSeek] = useState<number | null>(null);
  const openFromLibrary = useCallback((id: string, seekSeconds?: number) => {
    setOpenSeek(seekSeconds ?? null);
    setSelectedId(id);
  }, []);
  // App-level model state (from MeetingModelsProvider at the App root). It is
  // not tied to this panel's lifetime, so a running (~1GB) download's
  // progress/cancel survive switching tabs away and back, and the library and
  // detail view always share one listener and one in-flight download.
  const models = useMeetingModels();

  // A programmatic open (from the macOS `app-reopened` event) wins over
  // whatever the library was showing: select the meeting and report back so
  // clicking the same meeting's notification again later still re-opens it.
  useEffect(() => {
    if (openMeeting) {
      if (dirtyReview.current && !window.confirm("修改尚未保存，放弃修改并切换会议？")) {
        onOpenMeetingConsumed?.();
        return;
      }
      setOpenSeek(null);
      setSelectedId(openMeeting.id);
      onOpenMeetingConsumed?.();
    }
  }, [openMeeting, onOpenMeetingConsumed]);

  if (selectedId) {
    return (
      <MeetingDetailView
        key={selectedId}
        onPart={openFromLibrary}
        meetingId={selectedId}
        initialSeekSeconds={openSeek}
        dirtyReview={dirtyReview}
        onBack={() => {
          if (!dirtyReview.current || window.confirm("修改尚未保存，放弃修改并返回？")) setSelectedId(null);
        }}
        onError={onError}
        onNavigate={onNavigate}
        onToast={onToast}
        models={models}
      />
    );
  }
  return (
    <MeetingLibrary
      onOpen={openFromLibrary}
      onError={onError}
      models={models}
      askMode={askMode}
      setAskMode={setAskMode}
      askQuestion={askQuestion}
      setAskQuestion={setAskQuestion}
      askResult={askResult}
      setAskResult={setAskResult}
    />
  );
}

// ---- library (high-density list, non-card) ------------------------------

type FilterId = "all" | "in_progress" | "ready" | "failed";

const FILTERS: { id: FilterId; label: string }[] = [
  { id: "all", label: "全部" },
  { id: "in_progress", label: "处理中" },
  { id: "ready", label: "已完成" },
  { id: "failed", label: "失败" },
];

function matchesFilter(status: MeetingStatus, filter: FilterId): boolean {
  switch (filter) {
    case "all":
      return true;
    case "in_progress":
      return isInProgress(status);
    case "ready":
      return status === "ready";
    case "failed":
      return status === "failed";
  }
}

/** Where a search hit matched, shown under the row title. */
type RowMatch = Pick<MeetingSearchHit, "field" | "snippet">;

/** Dialogs and menus that own the keyboard while open; list shortcuts and the
 * detail view's Esc-to-go-back stay out of their way. */
const KEYBOARD_OVERLAY_SELECTOR = [
  ".meeting-modal-overlay",
  '[aria-modal="true"]',
  '[role="menu"]',
  ".meeting-live-annotate-menu",
].join(", ");

function keyboardOverlayOpen(): boolean {
  return document.querySelector(KEYBOARD_OVERLAY_SELECTOR) !== null;
}

/** True for elements that consume typing (inputs, textareas, editables). */
function isTextField(el: Element | null): boolean {
  if (!el) return false;
  if (el instanceof HTMLElement && el.isContentEditable) return true;
  return (
    el instanceof HTMLInputElement ||
    el instanceof HTMLTextAreaElement ||
    el instanceof HTMLSelectElement
  );
}

function MeetingLibrary({
  onOpen,
  onError,
  models,
  askMode,
  setAskMode,
  askQuestion,
  setAskQuestion,
  askResult,
  setAskResult,
}: {
  onOpen: (id: string, seekSeconds?: number) => void;
  onError: (e: string | null) => void;
  models: MeetingModels;
  /** 问会议: the list pane shows the question box and answer instead of rows. */
  askMode: boolean;
  setAskMode: Dispatch<SetStateAction<boolean>>;
  askQuestion: string;
  setAskQuestion: (q: string) => void;
  askResult: AskMeetingsResult | null;
  setAskResult: (r: AskMeetingsResult | null) => void;
}) {
  const [meetings, setMeetings] = useState<Meeting[]>([]);
  // Per-meeting match info while a search is active (`null` = plain list).
  const [matches, setMatches] = useState<Record<string, RowMatch> | null>(
    null,
  );
  const [filter, setFilter] = useState<FilterId>("all");
  const [query, setQuery] = useState("");
  // Keyboard cursor (↑/↓ + Enter); a row id, not an index, so it survives
  // polling reloads that reorder or insert rows.
  const [cursor, setCursor] = useState<string | null>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  // Only the latest refresh may write results: a slow search for an older
  // query must not overwrite the newer one.
  const refreshSeq = useRef(0);
  const [loading, setLoading] = useState(false);
  // Local recording handle set on start; `null` when idle. Kept alongside the
  // list-derived recording row so the recording bar keeps an accurate start
  // time even before the next poll reflects the new meeting.
  const [active, setActive] = useState<{ id: string; startedAtMs: number } | null>(
    null,
  );
  const [titleDraft, setTitleDraft] = useState("");
  const [starting, setStarting] = useState(false);
  const [importing, setImporting] = useState(false);
  const [dropActive, setDropActive] = useState(false);

  const refresh = useCallback(
    async (q: string) => {
      const seq = ++refreshSeq.current;
      try {
        const trimmed = q.trim();
        if (trimmed) {
          const hits = await api.searchMeetings(trimmed, { limit: 200 });
          if (seq !== refreshSeq.current) return;
          setMeetings(hits.map((h) => h.meeting));
          setMatches(
            Object.fromEntries(
              hits.map((h) => [
                h.meeting.id,
                { field: h.field, snippet: h.snippet },
              ]),
            ),
          );
        } else {
          const rows = await api.listMeetings({ limit: 200 });
          if (seq !== refreshSeq.current) return;
          setMeetings(rows);
          setMatches(null);
        }
      } catch (e) {
        if (seq === refreshSeq.current) onError(String(e));
      }
    },
    [onError],
  );

  // Initial load + debounced reload on search.
  useEffect(() => {
    setLoading(true);
    const t = window.setTimeout(() => {
      void refresh(query).finally(() => setLoading(false));
    }, 220);
    return () => window.clearTimeout(t);
  }, [query, refresh]);

  // Light polling while anything is still processing, so 转录中/总结中 advance
  // without a manual refresh.
  const anyInProgress = meetings.some((m) => isInProgress(m.status));
  useEffect(() => {
    if (!anyInProgress) return;
    const id = window.setInterval(() => void refresh(query), 6000);
    return () => window.clearInterval(id);
  }, [anyInProgress, query, refresh]);

  const counts = useMemo(() => {
    const c: Record<FilterId, number> = {
      all: meetings.length,
      in_progress: 0,
      ready: 0,
      failed: 0,
    };
    for (const m of meetings) {
      if (isInProgress(m.status)) c.in_progress += 1;
      else if (m.status === "ready") c.ready += 1;
      else if (m.status === "failed") c.failed += 1;
    }
    return c;
  }, [meetings]);

  // A backend meeting still in `recording` status is the source of truth for
  // "we are recording"; `active` supplies the accurate wall-clock start time.
  const listRecording = meetings.find((m) => m.status === "recording") ?? null;
  const recording =
    active ??
    (listRecording
      ? {
          id: listRecording.id,
          startedAtMs: Date.parse(listRecording.created_at),
        }
      : null);

  const startMeeting = useCallback(async (event?: {key:string;title:string}) => {
    setStarting(true);
    onError(null);
    try {
      const id = await api.startMeetingRecording(event?.title || titleDraft.trim() || undefined, event?.key);
      setActive({ id, startedAtMs: Date.now() });
      setTitleDraft("");
      await refresh(query);
      // Land the user straight in the two-pane recording view. The library
      // still derives its own "录制中" indicator from the meeting row, so
      // navigating back (← 会议库) shows the recording and can re-open it.
      onOpen(id);
    } catch (e) {
      onError(String(e));
    } finally {
      setStarting(false);
    }
  }, [titleDraft, refresh, query, onError, onOpen]);

  const importFile = useCallback(
    async (path?: string) => {
      if (recording || starting || importing) return;
      setImporting(true);
      onError(null);
      try {
        const id = await api.importMeetingFile(path);
        await refresh(query);
        onOpen(id);
      } catch (e) {
        const message = String(e);
        if (!message.includes("已取消")) onError(message);
      } finally {
        setImporting(false);
      }
    },
    [recording, starting, importing, refresh, query, onError, onOpen],
  );

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    void getCurrentWebview()
      .onDragDropEvent((event) => {
        if (event.payload.type === "enter" || event.payload.type === "over") {
          setDropActive(true);
        } else if (event.payload.type === "leave") {
          setDropActive(false);
        } else if (event.payload.type === "drop") {
          setDropActive(false);
          const path = event.payload.paths.find((p) =>
            /\.(wav|wave|mp3|m4a|mp4|opus|ogg)$/i.test(p),
          );
          if (path) {
            void importFile(path);
          } else if (event.payload.paths.length > 0) {
            onError("仅支持 wav / mp3 / m4a / mp4 / opus / ogg");
          }
        }
      })
      .then((fn) => {
        unlisten = fn;
      });
    return () => unlisten?.();
  }, [importFile, onError]);

  const onStopped = useCallback(() => {
    setActive(null);
    void refresh(query);
  }, [refresh, query]);

  // Rename a meeting in place, then refresh so the row shows the new title.
  const renameMeeting = useCallback(
    async (id: string, title: string) => {
      onError(null);
      try {
        await api.renameMeeting(id, title);
        await refresh(query);
      } catch (e) {
        onError(String(e));
      }
    },
    [refresh, query, onError],
  );

  // Reveal a meeting's audio file in the system file manager.
  const revealMeetingAudio = useCallback(
    (id: string) => {
      onError(null);
      api.revealAudioInFolder("meeting", id).catch((e) => onError(String(e)));
    },
    [onError],
  );

  // Delete flow: a row asks to delete → we hold the target here and render a
  // confirmation dialog; only an explicit confirm calls the backend.
  const [pendingDelete, setPendingDelete] = useState<Meeting | null>(null);
  const [deleting, setDeleting] = useState(false);
  const confirmDelete = useCallback(async () => {
    if (!pendingDelete) return;
    setDeleting(true);
    onError(null);
    try {
      await api.deleteMeeting(pendingDelete.id);
      setPendingDelete(null);
      await refresh(query);
    } catch (e) {
      onError(String(e));
    } finally {
      setDeleting(false);
    }
  }, [pendingDelete, refresh, query, onError]);

  // Search results keep the backend's relevance order in one flat group;
  // the plain list is grouped by day, preserving its newest-first order.
  const groups = useMemo(() => {
    const visible = meetings.filter((m) => matchesFilter(m.status, filter));
    const out: { key: string; label: string; items: Meeting[] }[] = [];
    if (matches) {
      if (visible.length > 0) {
        out.push({ key: "results", label: "搜索结果", items: visible });
      }
      return out;
    }
    for (const key of ["today", "yesterday", "earlier"] as const) {
      const items = visible.filter((m) => dayGroup(m.created_at) === key);
      if (items.length > 0) out.push({ key, label: GROUP_LABEL[key], items });
    }
    return out;
  }, [meetings, matches, filter]);
  const rowIds = useMemo(
    () => groups.flatMap((g) => g.items.map((m) => m.id)),
    [groups],
  );

  // Keep the cursor on a visible row: a search lands it on the top hit (so
  // Enter opens it straight from the search box); the plain list drops it
  // when its row disappears.
  useEffect(() => {
    setCursor((current) => {
      if (current !== null && rowIds.includes(current)) return current;
      return matches && rowIds.length > 0 ? rowIds[0] : null;
    });
  }, [rowIds, matches]);

  useEffect(() => {
    if (!cursor) return;
    listRef.current
      ?.querySelector(`[data-meeting-id="${cursor}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [cursor]);

  // Library keyboard shortcuts: ⌘F search, ↑/↓ move, Enter open, Esc clear.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      const active = document.activeElement;
      const inSearch = active === searchRef.current;
      // The ask pane owns its keys; ⌘F still returns to the search box.
      if (askMode) {
        if ((e.metaKey || e.ctrlKey) && !e.altKey && e.key.toLowerCase() === "f") {
          e.preventDefault();
          setAskMode(false);
          window.setTimeout(() => searchRef.current?.focus(), 0);
        }
        return;
      }
      const action = libraryKeyAction({
        key: e.key,
        metaKey: e.metaKey,
        ctrlKey: e.ctrlKey,
        altKey: e.altKey,
        inSearch,
        inOtherField: !inSearch && isTextField(active),
        overlayOpen: pendingDelete !== null || keyboardOverlayOpen(),
        hasQuery: query.trim().length > 0,
        hasCursor: cursor !== null,
      });
      if (action === null) return;
      // A focused button (row, filter, action) already opens on Enter.
      if (action === "open" && active instanceof HTMLButtonElement) return;
      e.preventDefault();
      switch (action) {
        case "focus-search":
          searchRef.current?.focus();
          searchRef.current?.select();
          break;
        case "down":
        case "up":
          setCursor((current) =>
            moveCursor(rowIds, current, action === "down" ? 1 : -1),
          );
          break;
        case "open":
          if (cursor) onOpen(cursor);
          break;
        case "clear-search":
          setQuery("");
          break;
        case "blur-search":
          searchRef.current?.blur();
          break;
      }
    };
    // Capture phase: decide while a dialog closing on the same Esc is still
    // in the DOM.
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [rowIds, cursor, query, pendingDelete, onOpen, askMode]);

  return (
    <div className="split meeting-layout">
      <aside className="card meeting-filters">
        <div className="card-head">
          <h2>会议库</h2>
          <button
            type="button"
            className="icon-btn"
            disabled={loading}
            onClick={() => void refresh(query)}
            title="刷新"
            aria-label="刷新"
          >
            <Icon name="refresh" size={16} />
          </button>
        </div>
        <label className="meeting-search">
          <Icon name="search" size={15} />
          <input
            ref={searchRef}
            className="meeting-search-input"
            type="search"
            value={query}
            placeholder="搜索标题、逐字稿、纪要、笔记（⌘F）"
            aria-label="搜索会议"
            onChange={(e) => {
              setQuery(e.target.value);
              setAskMode(false);
            }}
          />
        </label>
        <button
          type="button"
          className={`meeting-filter meeting-ask-toggle ${askMode ? "active" : ""}`}
          aria-pressed={askMode}
          onClick={() => setAskMode((v) => !v)}
        >
          <span>问会议</span>
          <span className="meeting-filter-count">AI</span>
        </button>
        <nav className="meeting-filter-list" aria-label="会议过滤">
          {FILTERS.map((f) => (
            <button
              key={f.id}
              type="button"
              className={`meeting-filter ${filter === f.id ? "active" : ""}`}
              onClick={() => setFilter(f.id)}
            >
              <span>{f.label}</span>
              <span className="meeting-filter-count">{counts[f.id]}</span>
            </button>
          ))}
        </nav>
        <p className="muted-text meeting-filter-note">
          收藏与标签暂未开放（需后端 favorite 字段，推迟到后续迭代）。
        </p>
      </aside>

      <section className={`card meeting-list-pane${dropActive ? " drop-target" : ""}`}>
        <div className="meeting-start-bar">
          {recording ? (
            <RecordingBar
              meetingId={recording.id}
              startedAtMs={recording.startedAtMs}
              onStopped={onStopped}
              onError={onError}
              models={models}
            />
          ) : (
            <form
              className="meeting-start"
              onSubmit={(e) => {
                e.preventDefault();
                void startMeeting();
              }}
            >
              <input
                className="meeting-start-title"
                type="text"
                value={titleDraft}
                placeholder="会议标题（可选）"
                disabled={starting || importing}
                onChange={(e) => setTitleDraft(e.target.value)}
              />
              <button
                type="submit"
                className="btn meeting-start-btn"
                disabled={starting || importing}
              >
                <Icon name="mic" size={16} />
                {starting ? "正在开始…" : "开始会议"}
              </button>
              <button
                type="button"
                className="btn ghost meeting-start-btn"
                disabled={starting || importing}
                onClick={() => void importFile()}
              >
                <Icon name="add" size={16} />
                {importing ? "正在导入…" : "导入文件"}
              </button>
            </form>
          )}
        </div>
        {!recording && /Mac/.test(navigator.platform) && (
          <MeetingBrief meetings={meetings} onOpen={onOpen} start={startMeeting} disabled={starting || importing} />
        )}
        <MeetingModelSetup models={models} />
        {askMode ? (
          <MeetingAsk
            onOpen={onOpen}
            onExit={() => setAskMode(false)}
            onError={onError}
            question={askQuestion}
            setQuestion={setAskQuestion}
            result={askResult}
            setResult={setAskResult}
          />
        ) : rowIds.length === 0 ? (
          <div className="meeting-empty">
            <p className="empty-history-title">
              {loading ? "正在加载…" : "没有会议"}
            </p>
            <p className="muted-text">
              {query.trim()
                ? "标题、逐字稿、纪要和笔记中都没有匹配的内容。"
                : "点上方“开始会议”录一场，或“导入文件”选择 wav / mp3 / m4a / mp4 / opus / ogg。也可把文件拖到这里。"}
            </p>
          </div>
        ) : (
          <div className="meeting-groups" ref={listRef}>
            {groups.map((g) => (
              <div key={g.key} className="meeting-group">
                <div className="meeting-group-head">{g.label}</div>
                <ul className="meeting-rows">
                  {g.items.map((m) => (
                    <li key={m.id} data-meeting-id={m.id}>
                      <MeetingRow
                        meeting={m}
                        match={matches?.[m.id]}
                        cursor={cursor === m.id}
                        onOpen={() => onOpen(m.id)}
                        onRename={(title) => renameMeeting(m.id, title)}
                        onRevealAudio={() => revealMeetingAudio(m.id)}
                        onRequestDelete={() => setPendingDelete(m)}
                      />
                    </li>
                  ))}
                </ul>
              </div>
            ))}
          </div>
        )}
      </section>

      {pendingDelete && (
        <ConfirmDialog
          title="永久删除整场会议及所有分段？"
          message={`「${meetingTitle(pendingDelete)}」将被永久删除，包括所有续录段的逐字稿、说话人、纪要与录音文件。此操作不可撤销。`}
          confirmLabel="删除"
          busy={deleting}
          onConfirm={() => void confirmDelete()}
          onCancel={() => setPendingDelete(null)}
        />
      )}
    </div>
  );
}

// ---- 问会议 (ask past meetings) -----------------------------------------

function MeetingAsk({
  onOpen,
  onExit,
  onError,
  question,
  setQuestion,
  result,
  setResult,
}: {
  onOpen: (id: string, seekSeconds?: number) => void;
  onExit: () => void;
  onError: (e: string | null) => void;
  /** Owned by `MeetingPanel` so they survive opening a cited meeting. */
  question: string;
  setQuestion: (q: string) => void;
  result: AskMeetingsResult | null;
  setResult: (r: AskMeetingsResult | null) => void;
}) {
  const [running, setRunning] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);
  // Only the latest question may write results; cancelling bumps it so a
  // late answer is ignored (the backend call itself cannot be aborted).
  const askSeq = useRef(0);

  useEffect(() => {
    if (!running) inputRef.current?.focus();
  }, [running]);

  const ask = useCallback(async () => {
    const q = question.trim();
    if (!q) return;
    const seq = ++askSeq.current;
    setRunning(true);
    setResult(null);
    onError(null);
    try {
      const r = await api.askMeetings(q);
      if (seq === askSeq.current) setResult(r);
    } catch (e) {
      if (seq === askSeq.current) onError(String(e));
    } finally {
      if (seq === askSeq.current) setRunning(false);
    }
  }, [question, onError, setResult]);

  const cancel = useCallback(() => {
    askSeq.current += 1;
    setRunning(false);
  }, []);

  // The input is disabled while running, so Esc-to-cancel listens globally.
  useEffect(() => {
    if (!running) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || keyboardOverlayOpen()) return;
      e.preventDefault();
      cancel();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [running, cancel]);

  const onKeyDown = (e: ReactKeyboardEvent<HTMLInputElement>) => {
    const action = askKeyAction({
      key: e.key,
      isComposing: e.nativeEvent.isComposing,
      running,
      hasText: question.trim().length > 0,
      hasResult: result !== null,
    });
    if (action === null) return;
    e.preventDefault();
    if (action === "submit") void ask();
    else if (action === "cancel") cancel();
    else if (action === "clear") {
      setQuestion("");
      setResult(null);
    } else onExit();
  };

  const open = (id: string, ms?: number | null) =>
    onOpen(id, ms == null ? undefined : ms / 1000);

  return (
    <div className="meeting-ask">
      <form
        className="meeting-ask-form"
        onSubmit={(e) => {
          e.preventDefault();
          void ask();
        }}
      >
        <input
          ref={inputRef}
          className="meeting-ask-input"
          type="text"
          value={question}
          disabled={running}
          placeholder="问过去的会议，例如：上周二关于预算定了什么？"
          aria-label="问会议"
          onChange={(e) => setQuestion(e.target.value)}
          onKeyDown={onKeyDown}
        />
        <button
          type="submit"
          className="btn meeting-start-btn"
          disabled={running || !question.trim()}
        >
          {running && <span className="mtg-spinner" aria-hidden />}
          {running ? "正在查找…" : "提问"}
        </button>
      </form>
      <p className="muted-text meeting-ask-hint">
        {running
          ? "正在检索会议并整理回答，按 Esc 取消。"
          : "Enter 提问，Esc 取消或清空。回答只依据会议库中的记录，并标注出处。"}
      </p>
      {result && <MeetingAskResult result={result} onOpen={open} />}
    </div>
  );
}

function MeetingAskResult({
  result,
  onOpen,
}: {
  result: AskMeetingsResult;
  onOpen: (id: string, ms?: number | null) => void;
}) {
  const parts = useMemo(
    () => splitAnswer(result.answer, result.citations),
    [result.answer, result.citations],
  );
  const meetings = result.meetings_considered;
  return (
    <div className="meeting-ask-result">
      {result.used_llm ? (
        <div className="meeting-ask-answer">
          {parts.map((part, i) =>
            part.kind === "text" ? (
              <span key={i}>{part.text}</span>
            ) : (
              <button
                key={i}
                type="button"
                className="meeting-source meeting-ask-cite"
                title="打开会议并跳到这里"
                onClick={() => onOpen(part.citation.meeting_id, part.citation.ms)}
              >
                {citationLabel(part.citation)}
              </button>
            ),
          )}
        </div>
      ) : (
        <p className="meeting-ask-notice">
          {result.llm_error
            ? `AI 回答失败（${result.llm_error}），以下为相关会议`
            : "未配置 AI，以下为相关会议"}
        </p>
      )}
      {meetings.length > 0 ? (
        <div className="meeting-ask-meetings">
          <div className="meeting-group-head">
            {result.used_llm ? "参考的会议" : "相关会议"}
          </div>
          <ul className="meeting-rows">
            {meetings.map((m) => (
              <li key={m.meeting_id}>
                <button
                  type="button"
                  className="meeting-row-open meeting-ask-meeting"
                  onClick={() => onOpen(m.meeting_id, m.snippet_ms)}
                >
                  <span className="meeting-row-title">
                    {m.title?.trim() || "未命名会议"}
                  </span>
                  <span className="meeting-row-meta">
                    {formatMeetingDate(m.created_at)}
                    {m.snippet_ms != null && (
                      <>
                        <span className="dotsep">·</span>
                        {formatCitationTime(m.snippet_ms)}
                      </>
                    )}
                    {m.matched_keywords.length > 0 && (
                      <>
                        <span className="dotsep">·</span>
                        命中 {m.matched_keywords.join("、")}
                      </>
                    )}
                  </span>
                  {m.snippet && (
                    <span className="meeting-row-snippet">{m.snippet}</span>
                  )}
                </button>
              </li>
            ))}
          </ul>
        </div>
      ) : (
        !result.used_llm && (
          <p className="muted-text">没有找到相关会议。</p>
        )
      )}
    </div>
  );
}

// ---- meeting model install (Paraformer) --------------------------------
// The download state lives app-level in `./meetingModels` (survives tab
// switches); these are just the cards/rows that render it. Streaming =
// record-time preview (~1GB); offline = word-timestamped final transcript +
// speaker alignment (optional — dictation engine still produces a transcript
// without it).

const PHASE_LABEL: Record<string, string> = {
  waiting: "排队中",
  downloading: "下载中",
  extracting: "解压中",
  done: "完成",
  error: "出错",
};

function ModelProgressBar({ progress }: { progress: ModelProgressState }) {
  const pct = progress.percent;
  const label = PHASE_LABEL[progress.phase] ?? progress.phase;
  return (
    <div className="meeting-model-progress">
      <div className="meeting-model-bar" aria-hidden>
        <div
          className={`meeting-model-bar-fill ${pct == null ? "indeterminate" : ""}`}
          style={{ width: pct == null ? "100%" : `${Math.min(100, pct)}%` }}
        />
      </div>
      <span className="muted-text meeting-model-progress-text">
        {label}
        {progress.message ? ` · ${progress.message}` : ""}
        {pct != null ? ` · ${pct.toFixed(0)}%` : ""}
      </span>
    </div>
  );
}

function ModelRow({
  title,
  desc,
  ready,
  target,
  models,
}: {
  title: string;
  desc: string;
  ready: boolean;
  target: ModelTarget;
  models: MeetingModels;
}) {
  const downloading = models.active === target;
  const otherBusy = models.active !== null && !downloading;
  return (
    <div className="meeting-model-row">
      <div className="meeting-model-row-main">
        <div className="meeting-model-row-title">
          <span>{title}</span>
          <span className={`meeting-model-badge ${ready ? "ok" : ""}`}>
            {ready ? "已安装" : "未安装"}
          </span>
        </div>
        <p className="muted-text meeting-model-row-desc">{desc}</p>
        {downloading && models.progress && (
          <ModelProgressBar progress={models.progress} />
        )}
      </div>
      <div className="meeting-model-row-actions">
        {ready ? (
          <span className="muted-text meeting-model-done">✓</span>
        ) : downloading ? (
          <button
            type="button"
            className="btn ghost small"
            onClick={() => void models.cancel()}
          >
            取消
          </button>
        ) : (
          <button
            type="button"
            className="btn small"
            disabled={otherBusy}
            onClick={() => void models.download(target)}
          >
            下载模型
          </button>
        )}
      </div>
    </div>
  );
}

/** Install card shown near the meeting start bar. Collapses to a one-line
 * "ready" note once both models are installed; hidden entirely until status
 * loads. */
function MeetingModelSetup({ models }: { models: MeetingModels }) {
  const { status } = models;
  if (!status) return null;
  const streamingReady = status.paraformerStreamingReady;
  const offlineReady = status.paraformerOfflineReady;
  if (streamingReady && offlineReady) {
    return (
      <p className="muted-text meeting-model-ready">会议模型已就绪</p>
    );
  }
  return (
    <div className="card meeting-model-setup">
      <div className="meeting-model-head">
        <Icon name="mic" size={14} />
        <span>会议模型</span>
        <span className="muted-text meeting-model-head-note">
          会议转写需要 Paraformer 模型（听写无需）
        </span>
      </div>
      <ModelRow
        title="实时预览 · Paraformer streaming"
        desc="录制中实时逐字稿预览。安装包较大（约 1GB），下载时可取消。"
        ready={streamingReady}
        target="streaming"
        models={models}
      />
      <ModelRow
        title="离线终稿 · Paraformer offline（可选）"
        desc="带词级时间戳的离线终稿 + 说话人对齐；不装也能靠听写引擎出稿。"
        ready={offlineReady}
        target="offline"
        models={models}
      />
      {models.error && (
        <p className="meeting-model-error">{models.error}</p>
      )}
    </div>
  );
}

// ---- inline recording state --------------------------------------------
// A deliberately restrained recording strip: ● 正在录制 + elapsed timer + stop,
// plus a rolling **live transcript** (P3) beneath it when the streaming
// Paraformer model is installed (macOS). The live text is an unpolished,
// speaker-less preview — the authoritative, speaker-attributed transcript is
// produced by the offline pipeline after stop and shown on the detail page. No
// in-meeting editing and no mic level (there is no meeting-recorder level
// interface yet).
//
// Intentionally **start/stop only — no pause/resume here**. This bar is
// reconstructed from the backend `recording` row on remount (only the meeting
// id + start time survive), so it cannot know a pause state; showing a pause
// button would let "paused" be silently lost across a tab switch and mislead
// the user with a running clock. Proper pause/resume (with backend-reported
// elapsed that excludes paused gaps) belongs to the full recording window; the
// `pause_meeting_recording` / `resume_meeting_recording` commands stay wired in
// `api.ts` for it. The elapsed clock here is plain wall-clock since start, which
// is exact without pauses; the authoritative duration is set at stop.
function RecordingBar({
  meetingId,
  startedAtMs,
  onStopped,
  onError,
  models,
}: {
  meetingId: string;
  startedAtMs: number;
  onStopped: () => void;
  onError: (e: string | null) => void;
  models: MeetingModels;
}) {
  // Seconds elapsed since start. Seed from the (possibly reconstructed) start
  // time so a remount mid-recording shows the right clock.
  const initial = Number.isFinite(startedAtMs)
    ? Math.max(0, Math.floor((Date.now() - startedAtMs) / 1000))
    : 0;
  const [seconds, setSeconds] = useState(initial);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    const id = window.setInterval(() => setSeconds((s) => s + 1), 1000);
    return () => window.clearInterval(id);
  }, []);

  async function stop() {
    setBusy(true);
    onError(null);
    try {
      await api.stopMeetingRecording(meetingId);
      onStopped();
    } catch (e) {
      onError(String(e));
      // Even on a stop error the backend restores the mic/hotkey; clear the
      // recording UI so the user is not stuck with a dead bar.
      onStopped();
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="meeting-recording-wrap">
      <div className="meeting-recording">
        <span className="meeting-rec-dot" aria-hidden />
        <span className="meeting-rec-label">正在录制</span>
        <span className="meeting-rec-timer" aria-live="off">
          {formatClock(seconds)}
        </span>
        <span
          className="meeting-rec-hint muted-text"
          title="会议模式独占麦克风，已暂挂全局听写热键以免录制时误触；停止后自动恢复。"
        >
          录制中 · 听写快捷键暂停
        </span>
        <span className="meeting-rec-actions">
          <button
            type="button"
            className="btn danger small"
            disabled={busy}
            onClick={() => void stop()}
          >
            <Icon name="stop" size={15} />
            停止
          </button>
        </span>
      </div>
      <CaptureHealth key={"health-"+meetingId} meetingId={meetingId} live />
      <LiveTranscript key={meetingId} meetingId={meetingId} models={models} onError={onError} />
    </div>
  );
}

// Rolling live transcript (P3). Listens for `meeting-live-transcript` events
// emitted by the streaming worker while recording. Events are **revisable
// segments** on the meeting's unified timeline: each carries a stable
// `segmentId` per utterance per track (mic = 现场, system = 远端), partials
// re-emit the same id with an increasing `revision` (rendered greyed,
// updated in place), and the finalizing event fixes the line (an empty final
// retracts it). Rendering keeps a Map of the latest event per segment,
// ordered by `startSeconds`. If the streaming model is not installed (or the
// platform is not macOS), no events ever arrive and a muted hint is shown
// instead — the recording and the offline final transcript are unaffected
// either way.
/** Voiceprint speaker attribution appended by the live verifier (L3) as an
 * extra revision of a finalized segment. Manual chip annotations (L2) always
 * take display precedence over this. */
type LiveSpeakerAttribution = {
  /** Enrolled identity id. Absent for a session-voiceprint hit (L3.5): the
   * name was seeded by a manual annotation this meeting only, with no
   * permanent identity behind it. */
  identityId?: string;
  displayName: string;
  source: "voiceprint";
  /** true → tentative ("李明?"), false → auto-verified. */
  provisional: boolean;
};

type LiveEvent = {
  meetingId: string;
  segmentId: string;
  revision: number;
  track: "mic" | "system";
  startSeconds: number;
  endSeconds?: number;
  text: string;
  isFinal: boolean;
  /** Set only on the verifier's attribution revision; absent otherwise. */
  speaker?: LiveSpeakerAttribution;
};

const LIVE_TRACK_LABEL: Record<LiveEvent["track"], string> = {
  mic: "现场",
  system: "远端",
};

/** Payload of `meeting-processing-progress`: which offline-pipeline stage a
 * recorded meeting is on, its per-stage sub-progress (for the loop-heavy
 * transcribe/cleanup stages), and an overall percent. Emitted by the backend
 * ([`process_meeting`]) at each stage boundary and, throttled, inside the loops. */
type ProcessingProgress = {
  meetingId: string;
  stage: string;
  track: "mic" | "system" | null;
  stageIndex: number;
  stageTotal: number;
  done: number;
  total: number;
  stagePercent: number | null;
  overallPercent: number;
};

/** Friendly Chinese label per pipeline stage. */
const PROCESSING_STAGE_LABEL: Record<string, string> = {
  diarize: "正在分离说话人",
  voiceprint: "正在提取声纹",
  transcribe: "正在识别语音",
  correct: "正在校正词典",
  cleanup: "正在用 AI 清洗逐字稿",
  identify: "正在识别说话人身份",
  unify: "正在合并跨轨说话人",
  minutes: "正在生成会议纪要",
};

const PROCESSING_TRACK_LABEL: Record<string, string> = {
  mic: "本机音轨",
  system: "系统音轨",
};

/** Compose the one-line progress headline, e.g. "正在识别语音 3/12 段（系统音轨）". */
function processingStageText(p: ProcessingProgress): string {
  let text = PROCESSING_STAGE_LABEL[p.stage] ?? "正在处理";
  // The loop-heavy stages carry an item count worth surfacing.
  if (p.total > 0 && (p.stage === "transcribe" || p.stage === "cleanup")) {
    text += ` ${p.done}/${p.total} 段`;
  }
  if (p.track && PROCESSING_TRACK_LABEL[p.track]) {
    text += `（${PROCESSING_TRACK_LABEL[p.track]}）`;
  }
  return text;
}

/** One quick-pick entry in the annotate menu: a name the user can apply with a
 * single click. Merged + deduped from the enrolled identity library and every
 * name already used this meeting (see the `candidates` builder). */
type MenuCandidate = {
  /** Canonical name (the annotate payload + the match/filter key). */
  name: string;
  /** Enrolled identity behind the name, when it is library-backed. */
  identityId?: string;
  /** The self identity ("这是我"): rendered as "我" and pinned first. */
  isSelf: boolean;
  /** ms of the newest use this meeting; 0 = library entry not yet used. */
  lastUsedAt: number;
};

// Front-end mirror of the reconciliation model (annotate.rs, timeline
// boundaries). Used only to label chips locally — the authoritative split +
// attribution happens offline after stop.
//
// Every annotation is a boundary at its `start_seconds` opening a range that
// runs until the next boundary on the same track. A line is governed by the
// boundary with the greatest start at/before the line's start (newest wins on
// ties) — mirrors the offline `governing_outcome`.
function boundaryForLine(
  annotations: LiveAnnotation[],
  seg: LiveEvent,
): LiveAnnotation | null {
  let best: LiveAnnotation | null = null;
  for (const a of annotations) {
    if (a.channel !== seg.track) continue;
    if (a.start_seconds > seg.startSeconds + 1e-9) continue;
    if (
      !best ||
      a.start_seconds > best.start_seconds ||
      (a.start_seconds === best.start_seconds &&
        a.created_at >= best.created_at)
    ) {
      best = a;
    }
  }
  return best;
}

/** Boundaries anchored ON this line (for 清除): same track, start within the
 * line's span. Clearing removes the boundary marks the user made on this line
 * (an inherited range from an earlier line is cleared on its own line). */
function boundariesAnchoredOnLine(
  annotations: LiveAnnotation[],
  seg: LiveEvent,
): LiveAnnotation[] {
  const start = seg.startSeconds;
  const end = seg.endSeconds ?? seg.startSeconds;
  return annotations.filter(
    (a) =>
      a.channel === seg.track &&
      a.start_seconds >= start - 1e-9 &&
      a.start_seconds <= end + 1e-9,
  );
}

/** The speaker identity a live line is colored by: the manual boundary name
 * (L2), else the voiceprint guess (L3), else none (bare 标注 / 未指定). Mirrors
 * the chip's display priority so the color and the chip label always agree. */
function liveSpeakerIdentity(
  annotations: LiveAnnotation[],
  seg: LiveEvent,
  selfIdentityId: string | null,
): { key: string | null; self: boolean } {
  const boundary = seg.isFinal ? boundaryForLine(annotations, seg) : null;
  if (boundary) {
    if (boundary.unassigned) return { key: null, self: false };
    return {
      key: boundary.display_name,
      self:
        boundary.identity_id != null &&
        boundary.identity_id === selfIdentityId,
    };
  }
  const vp = seg.speaker ?? null;
  if (vp) {
    return {
      key: vp.displayName,
      self: vp.identityId != null && vp.identityId === selfIdentityId,
    };
  }
  return { key: null, self: false };
}

function LiveTranscript({
  meetingId,
  models,
  onError,
}: {
  meetingId: string;
  models: MeetingModels;
  onError: (e: string | null) => void;
}) {
  // Latest event per segmentId (revision-guarded).
  const [segments, setSegments] = useState<Map<string, LiveEvent>>(
    () => new Map(),
  );
  // Whether we've received any event at all (distinguishes "no model" from
  // "recording started, nothing said yet").
  const [active, setActive] = useState(false);
  const scrollRef = useRef<HTMLDivElement | null>(null);

  // ---- live speaker annotation chips (L2) -------------------------------
  // Enrolled identities feed the chip menu; stored annotations label the
  // chips (and survive a remount mid-recording). Every pick is persisted
  // immediately; the offline pipeline applies it to the final transcript.
  const [identities, setIdentities] = useState<EnrolledSpeaker[]>([]);
  const [annotations, setAnnotations] = useState<LiveAnnotation[]>([]);
  const [selfIdentityId, setSelfIdentityId] = useState<string | null>(null);
  const [menuFor, setMenuFor] = useState<string | null>(null);
  // Viewport (fixed) coordinates of the open menu, measured from the chip at
  // open time. Fixed positioning escapes the scroll container's clipping;
  // the menu opens downward by default and flips upward only when the space
  // below is too tight — so the first and last lines are both fully usable.
  const [menuPos, setMenuPos] = useState<{
    left: number;
    top?: number;
    bottom?: number;
  } | null>(null);
  // A single search/name box at the top of the open menu: it filters the
  // quick-pick candidates by prefix AND doubles as the free-text entry for a
  // brand-new name (Enter → first match, or create). Only one menu is open at
  // a time, so one query string suffices; it resets on open/close.
  const [menuQuery, setMenuQuery] = useState("");
  // When set, the open menu is in "rename this speaker" mode: the input edits
  // the existing name and submitting renames every line marked with it.
  const [renameFrom, setRenameFrom] = useState<string | null>(null);

  useEffect(() => {
    let disposed = false;
    // An empty/missing identity library is a normal state — the chip still
    // offers ad-hoc names — so a failed list only degrades the menu.
    void api
      .listEnrolledSpeakers()
      .then((list) => {
        if (!disposed) setIdentities(list);
      })
      .catch(() => {});
    // "这是我" rendering hint; a failed read just shows the real name.
    void api
      .getSelfIdentity()
      .then((id) => {
        if (!disposed) setSelfIdentityId(id);
      })
      .catch(() => {});
    void api
      .listLiveAnnotations(meetingId)
      .then((rows) => {
        if (!disposed) setAnnotations(rows);
      })
      .catch((e) => onError(String(e)));
    return () => {
      disposed = true;
    };
  }, [meetingId, onError]);

  const closeMenus = useCallback(() => {
    setMenuFor(null);
    setMenuPos(null);
    setMenuQuery("");
    setRenameFrom(null);
  }, []);

  /** Open the annotate menu for a line, positioned from the chip's viewport
   * rect: downward by default, upward only when the space below is tight. */
  const openMenu = useCallback((seg: LiveEvent, chip: HTMLElement) => {
    const rect = chip.getBoundingClientRect();
    // Generous estimate of the tallest menu (search input + candidates +
    // 不指定 + clear).
    const estimatedHeight = 260;
    const spaceBelow = window.innerHeight - rect.bottom;
    const openDown = spaceBelow >= estimatedHeight || spaceBelow >= rect.top;
    const left = Math.max(
      8,
      Math.min(rect.left, window.innerWidth - 8 - 160),
    );
    setMenuFor(seg.segmentId);
    setMenuPos(
      openDown
        ? { left, top: rect.bottom + 4 }
        : { left, bottom: window.innerHeight - rect.top + 4 },
    );
    setMenuQuery("");
  }, []);

  // Esc or a click outside the open menu closes it without submitting. (The
  // custom-name input handles its own Esc to cancel just the input.)
  useEffect(() => {
    if (menuFor === null) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") closeMenus();
    };
    const onDown = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null;
      if (target && target.closest(".meeting-live-annotate")) return;
      closeMenus();
    };
    document.addEventListener("keydown", onKey);
    document.addEventListener("mousedown", onDown, true);
    return () => {
      document.removeEventListener("keydown", onKey);
      document.removeEventListener("mousedown", onDown, true);
    };
  }, [menuFor, closeMenus]);

  const annotate = useCallback(
    async (
      seg: LiveEvent,
      displayName: string,
      opts?: { identityId?: string; unassigned?: boolean },
    ) => {
      closeMenus();
      try {
        // Every mark is a boundary at the line's start: it holds from here
        // until the next boundary on the track (see `boundaryForLine`). A "无"
        // boundary carries no speaker (unassigned).
        const row = await api.annotateLiveSegment({
          meetingId,
          segmentId: seg.segmentId,
          startSeconds: seg.startSeconds,
          endSeconds: null,
          channel: seg.track,
          identityId: opts?.identityId ?? null,
          displayName,
          unassigned: opts?.unassigned ?? false,
        });
        // The chip shows the name immediately from local state — no backend
        // event round trip.
        setAnnotations((prev) => [...prev, row]);
      } catch (e) {
        onError(String(e));
      }
    },
    [meetingId, onError, closeMenus],
  );

  const clearAnnotation = useCallback(
    async (seg: LiveEvent) => {
      closeMenus();
      // Remove every boundary anchored on this line, so an older mark cannot
      // resurface at reconciliation time. Ranges inherited from earlier lines
      // are left alone (clear them on their own line).
      const covering = boundariesAnchoredOnLine(annotations, seg);
      const results = await Promise.allSettled(
        covering.map((a) => api.deleteLiveAnnotation(a.id)),
      );
      const firstFailure = results.find(
        (r): r is PromiseRejectedResult => r.status === "rejected",
      );
      if (!firstFailure) {
        // Every row is gone from the store — mirror that locally.
        setAnnotations((prev) =>
          prev.filter((a) => !covering.some((c) => c.id === a.id)),
        );
        return;
      }
      // Partial failure: some rows may already be deleted while others
      // survived. Never guess — re-list so the chips converge on the store's
      // real state, and surface the failure.
      onError(String(firstFailure.reason));
      try {
        setAnnotations(await api.listLiveAnnotations(meetingId));
      } catch (e) {
        // Keep the (stale) local state; the next mount re-lists anyway.
        onError(String(e));
      }
    },
    [annotations, meetingId, onError, closeMenus],
  );

  /** Rename a mistyped name across the whole meeting: every line marked
   * `oldName` becomes the new name. Fixes a typo without re-annotating each
   * line one by one. */
  const renameAnnotationName = useCallback(
    async (oldName: string, rawNew: string) => {
      const next = rawNew.trim();
      if (!next || next === oldName) {
        closeMenus();
        return;
      }
      try {
        await api.renameLiveAnnotations(meetingId, oldName, next);
        // Relabel chips immediately from local state — no event round trip.
        setAnnotations((prev) =>
          prev.map((a) =>
            a.display_name === oldName ? { ...a, display_name: next } : a,
          ),
        );
        closeMenus();
      } catch (e) {
        onError(String(e));
      }
    },
    [meetingId, onError, closeMenus],
  );

  useEffect(() => {
    let un: (() => void) | undefined;
    let disposed = false;
    const changed = new Set<string>();
    void listen<LiveEvent>("meeting-live-transcript", (e) => {
      const p = e.payload;
      if (p.meetingId !== meetingId) return; // stale worker / other recording
      changed.add(p.segmentId);
      setActive(true);
      setSegments((prev) => {
        const current = prev.get(p.segmentId);
        if (current && current.revision >= p.revision) return prev; // out of order
        const next = new Map(prev);
        if (p.isFinal && !p.text.trim()) {
          next.delete(p.segmentId); // retracted segment
        } else {
          next.set(p.segmentId, p);
        }
        return next;
      });
    }).then((fn) => {
      if (!disposed) {
        void invoke<{ rows: LiveEvent[] }>("live_snapshot", {meetingId, history:true}).then(({rows}) => {
          if (disposed || !rows.length) return;
          setActive(true);
          setSegments(previous => {
            const next = new Map(previous);
            for (const row of rows) if (!changed.has(row.segmentId)) next.set(row.segmentId, row);
            return next;
          });
        }).catch(() => { /* Live updates still work without a journal. */ });
      }
      if (disposed) fn();
      else un = fn;
    });
    return () => {
      disposed = true;
      un?.();
    };
  }, [meetingId]);

  // Preview-degradation note: the backend's live worker emits
  // `meeting-live-degraded` when a track's bounded fan-out drops packets
  // (consumer fell behind). Advisory only — the WAV recording is unaffected.
  // Tracked per track: mic and system degrade and recover independently.
  const [degraded, setDegraded] = useState<
    Partial<Record<"mic" | "system", { lostSeconds: number }>>
  >({});
  useEffect(() => {
    let unDegraded: (() => void) | undefined;
    let unCleared: (() => void) | undefined;
    let disposed = false;
    Promise.all([
      listen<{ meetingId: string; track: "mic" | "system"; estimatedLostSeconds: number }>(
        "meeting-live-degraded",
        (e) => {
          if (e.payload.meetingId !== meetingId) return;
          setDegraded((prev) => ({
            ...prev,
            [e.payload.track]: { lostSeconds: e.payload.estimatedLostSeconds },
          }));
        },
      ),
      listen<{ meetingId: string; track: "mic" | "system" }>(
        "meeting-live-degraded-cleared",
        (e) => {
          if (e.payload.meetingId !== meetingId) return;
          setDegraded((prev) => {
            if (!(e.payload.track in prev)) return prev;
            const next = { ...prev };
            delete next[e.payload.track];
            return next;
          });
        },
      ),
    ]).then(([degraded, cleared]) => {
      if (disposed) {
        degraded();
        cleared();
      } else {
        unDegraded = degraded;
        unCleared = cleared;
      }
    });
    return () => {
      disposed = true;
      unDegraded?.();
      unCleared?.();
    };
  }, [meetingId]);

  // Unified-timeline order across both tracks (id as a stable tiebreak).
  const ordered = useMemo(
    () =>
      [...segments.values()].sort(
        (a, b) =>
          a.startSeconds - b.startSeconds ||
          a.segmentId.localeCompare(b.segmentId),
      ),
    [segments],
  );

  // Stable per-speaker colors across the lines currently shown. Keyed by the
  // same identity the chip displays, so the dot/name color matches the label.
  const speakerColors = useMemo(
    () =>
      buildSpeakerColorMap(
        ordered.map(
          (seg) => liveSpeakerIdentity(annotations, seg, selfIdentityId).key,
        ),
      ),
    [ordered, annotations, selfIdentityId],
  );

  const followLive = useRef(true);
  // Keep the newest text in view — but never yank the viewport (and the
  // fixed-positioned menu with it) while the user has a menu open.
  useEffect(() => {
    if (menuFor !== null || !followLive.current) return;
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [ordered, menuFor]);

  // Quick-pick candidates for the annotate menu = the enrolled identity library
  // PLUS every name already used this meeting (manual annotations + live
  // voiceprint guesses), deduped by name. This is the fix for the core pain:
  // a custom/session-only name typed once becomes a one-click pick next time,
  // instead of forcing the user to retype it. Ordering: self ("我") first, then
  // most-recently-used this session (whoever just spoke floats up), then the
  // rest alphabetically. Recomputes from live state, so a name annotated now
  // appears in the next menu immediately.
  const candidates = useMemo<MenuCandidate[]>(() => {
    const byKey = new Map<string, MenuCandidate>();
    const add = (
      rawName: string,
      opts: { identityId?: string | null; usedAt?: number },
    ) => {
      const name = rawName.trim();
      if (!name) return;
      const key = name.toLowerCase();
      const existing = byKey.get(key);
      const identityId = opts.identityId ?? existing?.identityId ?? undefined;
      const isSelf =
        (existing?.isSelf ?? false) ||
        (identityId != null && identityId === selfIdentityId);
      byKey.set(key, {
        name: existing?.name ?? name,
        identityId: identityId ?? undefined,
        isSelf,
        lastUsedAt: Math.max(existing?.lastUsedAt ?? 0, opts.usedAt ?? 0),
      });
    };
    // 1) Enrolled identity library (name-ordered from the backend).
    for (const p of identities) add(p.name, { identityId: p.id });
    // 2) Names already annotated this meeting — the key addition. A "无"
    //    boundary carries no name, so it is skipped.
    for (const a of annotations) {
      if (a.unassigned) continue;
      add(a.display_name, {
        identityId: a.identity_id,
        usedAt: Date.parse(a.created_at) || 0,
      });
    }
    // 3) Live voiceprint guesses seen this meeting (optional; no "?" suffix).
    for (const seg of segments.values()) {
      if (seg.speaker)
        add(seg.speaker.displayName, { identityId: seg.speaker.identityId });
    }
    return [...byKey.values()].sort(
      (a, b) =>
        Number(b.isSelf) - Number(a.isSelf) ||
        b.lastUsedAt - a.lastUsedAt ||
        a.name.localeCompare(b.name),
    );
  }, [identities, annotations, segments, selfIdentityId]);

  return (
    <div className="meeting-live" aria-live="polite">
      <div className="meeting-live-head">
        <Icon name="mic" size={12} />
        <span>实时预览</span>
        <span className="muted-text meeting-live-note">
          点行尾「标注」可记录谁在说 · 停止后生成带说话人最终稿
        </span>
      </div>
      <LiveQuestions lines={ordered} meetingId={meetingId} clock={formatClock}
        speaker={id => {
          const line = segments.get(id)!;
          const boundary = boundaryForLine(annotations, line);
          return boundary?.unassigned ? "未指定" : boundary?.display_name || line.speaker?.displayName || LIVE_TRACK_LABEL[line.track];
        }} />
      {(Object.entries(degraded) as ["mic" | "system", { lostSeconds: number }][]).map(
        ([track, info]) => (
          <p key={track} className="muted-text meeting-live-note" role="status">
            {LIVE_TRACK_LABEL[track]}轨实时预览可能缺词（已丢约{" "}
            {Math.max(1, Math.round(info.lostSeconds))} 秒预览音频），录音不受影响。
          </p>
        ),
      )}
      <div
        className="meeting-live-body"
        ref={scrollRef}
        // The menu is fixed-positioned from the chip's rect at open time; any
        // scroll would leave it floating detached, so close it instead.
        onScroll={e => {
          const el = e.currentTarget;
          followLive.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
          closeMenus();
        }}
      >
        {active ? (
          <div className="meeting-live-text">
            {ordered.map((seg) => {
              // The boundary governing this line (timeline model): a named
              // boundary labels the chip; a "无" boundary shows "未指定".
              const boundary = seg.isFinal
                ? boundaryForLine(annotations, seg)
                : null;
              const namedBoundary =
                boundary && !boundary.unassigned ? boundary : null;
              const unassignedBoundary =
                boundary && boundary.unassigned ? boundary : null;
              // Chip display priority: manual boundary (L2) > voiceprint
              // attribution (L3, "我" when it is the self identity, "?" when
              // provisional) > the bare 标注 affordance. A "无" boundary
              // suppresses the voiceprint guess and shows "未指定".
              const voiceprint = boundary ? null : (seg.speaker ?? null);
              const voiceprintName = voiceprint
                ? (voiceprint.identityId === selfIdentityId
                    ? "我"
                    : voiceprint.displayName) +
                  (voiceprint.provisional ? "?" : "")
                : null;
              const chipLabel = namedBoundary
                ? namedBoundary.display_name
                : unassignedBoundary
                  ? "未指定"
                  : (voiceprintName ?? "标注");
              const anchored = seg.isFinal
                ? boundariesAnchoredOnLine(annotations, seg)
                : [];
              // Color follows the identity the chip shows (manual > voiceprint);
              // a bare 标注 / 未指定 line stays neutral (no color).
              const ident = liveSpeakerIdentity(
                annotations,
                seg,
                selfIdentityId,
              );
              const spkColor = colorForSpeaker(speakerColors, ident.key, {
                self: ident.self,
              });
              const colored =
                spkColor != null && (namedBoundary != null || voiceprint != null);
              return (
                <p
                  id={"live-" + seg.segmentId} key={seg.segmentId}
                  className={
                    seg.isFinal ? "meeting-live-final" : "meeting-live-partial"
                  }
                >
                  <span
                    className={`meeting-live-track meeting-live-track-${seg.track}`}
                  >
                    {LIVE_TRACK_LABEL[seg.track]}
                  </span>
                  {seg.text}
                  {seg.isFinal && (
                    <span className="meeting-live-annotate">
                      <button
                        type="button"
                        className={`meeting-live-chip${
                          namedBoundary
                            ? " named"
                            : unassignedBoundary
                              ? " unassigned"
                              : voiceprint
                                ? ` voiceprint${voiceprint.provisional ? " provisional" : ""}`
                                : ""
                        }`}
                        title="标注这句话是谁在说（此句及之后）"
                        style={
                          colored && spkColor
                            ? {
                                // Color the label text + border only; no
                                // same-hue fill behind the text, so the label
                                // keeps its full foreground/card contrast
                                // (≥4.5:1) in both themes.
                                color: spkColor,
                                borderColor: `color-mix(in srgb, ${spkColor} 45%, var(--border))`,
                                background: "transparent",
                              }
                            : undefined
                        }
                        onClick={(e) => {
                          if (menuFor === seg.segmentId) closeMenus();
                          else openMenu(seg, e.currentTarget);
                        }}
                      >
                        {colored && (
                          <span className="meeting-spk-dot" aria-hidden />
                        )}
                        {chipLabel}
                      </button>
                      {menuFor === seg.segmentId &&
                        menuPos &&
                        (() => {
                          const menuStyle = {
                            left: menuPos.left,
                            top: menuPos.top,
                            bottom: menuPos.bottom,
                          };
                          // Rename mode: edit the existing name; submitting
                          // renames every line marked with it across the whole
                          // meeting (fixes a typo without re-marking each line).
                          if (renameFrom !== null) {
                            return (
                              <span
                                className="meeting-live-annotate-menu"
                                role="menu"
                                style={menuStyle}
                              >
                                <input
                                  className="meeting-live-annotate-input"
                                  autoFocus
                                  value={menuQuery}
                                  placeholder="输入新名字…"
                                  onChange={(e) => setMenuQuery(e.target.value)}
                                  onKeyDown={(e) => {
                                    if (e.key === "Enter") {
                                      e.preventDefault();
                                      void renameAnnotationName(
                                        renameFrom,
                                        menuQuery,
                                      );
                                    } else if (e.key === "Escape") {
                                      // Return to the candidate menu, not close
                                      // the whole menu (the document Esc handler
                                      // would otherwise call closeMenus).
                                      e.stopPropagation();
                                      setRenameFrom(null);
                                    }
                                  }}
                                />
                                <button
                                  type="button"
                                  className="meeting-live-annotate-new"
                                  onClick={() =>
                                    void renameAnnotationName(
                                      renameFrom,
                                      menuQuery,
                                    )
                                  }
                                >
                                  保存改名
                                </button>
                                <button
                                  type="button"
                                  onClick={() => setRenameFrom(null)}
                                >
                                  取消
                                </button>
                              </span>
                            );
                          }
                          // Prefix-filter the merged candidates by the search
                          // box (case-insensitive). Self also matches when the
                          // query is a prefix of "我". Enter applies the first
                          // match, or creates the typed name when nothing
                          // matches — so the keyboard alone can pick-or-create.
                          const q = menuQuery.trim().toLowerCase();
                          const shown =
                            q === ""
                              ? candidates
                              : candidates.filter(
                                  (c) =>
                                    c.name.toLowerCase().startsWith(q) ||
                                    (c.isSelf && "我".startsWith(q)),
                                );
                          const exact = candidates.find(
                            (c) => c.name.toLowerCase() === q,
                          );
                          const canCreate = q !== "" && !exact;
                          return (
                            <span
                              className="meeting-live-annotate-menu"
                              role="menu"
                              style={menuStyle}
                            >
                              <input
                                className="meeting-live-annotate-input"
                                autoFocus
                                value={menuQuery}
                                placeholder="选择或输入名字…"
                                onChange={(e) => setMenuQuery(e.target.value)}
                                onKeyDown={(e) => {
                                  if (e.key !== "Enter") return;
                                  e.preventDefault();
                                  const raw = menuQuery.trim();
                                  if (!raw) return;
                                  const pick = exact ?? shown[0];
                                  if (pick) {
                                    void annotate(seg, pick.name, {
                                      identityId: pick.identityId,
                                    });
                                  } else {
                                    void annotate(seg, raw);
                                  }
                                }}
                              />
                              {shown.map((c) => (
                                <button
                                  key={c.identityId ?? `name:${c.name}`}
                                  type="button"
                                  onClick={() =>
                                    void annotate(seg, c.name, {
                                      identityId: c.identityId,
                                    })
                                  }
                                >
                                  {c.isSelf ? "我" : c.name}
                                </button>
                              ))}
                              {canCreate && (
                                <button
                                  type="button"
                                  className="meeting-live-annotate-new"
                                  onClick={() =>
                                    void annotate(seg, menuQuery.trim())
                                  }
                                >
                                  新建「{menuQuery.trim()}」
                                </button>
                              )}
                              {shown.length === 0 && !canCreate && (
                                <span className="muted-text meeting-live-annotate-empty">
                                  输入名字以新建
                                </span>
                              )}
                              {namedBoundary && (
                                <button
                                  type="button"
                                  onClick={() => {
                                    setRenameFrom(namedBoundary.display_name);
                                    setMenuQuery(namedBoundary.display_name);
                                  }}
                                >
                                  重命名「{namedBoundary.display_name}」
                                </button>
                              )}
                              <button
                                type="button"
                                onClick={() =>
                                  void annotate(seg, "", { unassigned: true })
                                }
                              >
                                从这里起不指定
                              </button>
                              {anchored.length > 0 && (
                                <button
                                  type="button"
                                  onClick={() => void clearAnnotation(seg)}
                                >
                                  清除
                                </button>
                              )}
                            </span>
                          );
                        })()}
                    </span>
                  )}
                </p>
              );
            })}
            {ordered.length === 0 && (
              <p className="muted-text meeting-live-listening">正在聆听…</p>
            )}
          </div>
        ) : models.status?.paraformerStreamingReady ? (
          <p className="muted-text meeting-live-empty">正在聆听…</p>
        ) : (
          <div className="meeting-live-empty">
            <p className="muted-text">
              安装 Paraformer streaming 模型可在录制中实时预览逐字稿（停止后仍会生成带说话人的最终稿）。
            </p>
            {models.active === "streaming" && models.progress ? (
              <ModelProgressBar progress={models.progress} />
            ) : (
              <button
                type="button"
                className="btn small meeting-live-install"
                disabled={models.active !== null}
                onClick={() => void models.download("streaming")}
              >
                下载模型
              </button>
            )}
            {models.error && (
              <p className="meeting-model-error">{models.error}</p>
            )}
          </div>
        )}
      </div>
    </div>
  );
}

// ---- two-pane recording workspace (Granola-style) ----------------------
// While a meeting is `recording`, the detail page becomes a two-pane
// workspace. Left (the star, wider): the live transcript — reusing
// `RecordingBar`, which already stacks the ● 录制 strip + stop button on top of
// the auto-scrolling `LiveTranscript`. Right: a free-form notes editor whose
// text autosaves and is fused into the minutes LLM pass after stop, so what the
// user jots here shapes the generated 纪要.
function RecordingWorkspace({
  meeting,
  onStopped,
  onError,
  models,
}: {
  meeting: Meeting;
  onStopped: () => void;
  onError: (e: string | null) => void;
  models: MeetingModels;
}) {
  return (
    <div className="meeting-rec">
      <div className="meeting-rec-left">
        <RecordingBar
          meetingId={meeting.id}
          startedAtMs={Date.parse(meeting.created_at)}
          onStopped={onStopped}
          onError={onError}
          models={models}
        />
      </div>
      <div className="meeting-rec-right">
        <RecordingStyle key={meeting.id} meetingId={meeting.id} />
        <MeetingNotesEditor
          meetingId={meeting.id}
          initialNotes={meeting.notes}
          onError={onError}
        />
      </div>
    </div>
  );
}

// Free-form notes editor with debounced autosave. The latest typed value is
// mirrored into a ref so `blur` and unmount (e.g. when the recording stops and
// this view is torn down) can flush the final value even if the debounce timer
// has not yet fired — no lost characters. Saves are last-write-wins on the
// backend; a failed save rolls the "persisted" marker back so a later edit
// retries.
const NOTES_DEBOUNCE_MS = 800;

function MeetingNotesEditor({
  meetingId,
  initialNotes,
  onError,
}: {
  meetingId: string;
  initialNotes: string;
  onError: (e: string | null) => void;
}) {
  const [value, setValue] = useState(initialNotes);
  const [saved, setSaved] = useState(false);
  // Latest typed value (for flush) and the value last persisted (to skip
  // no-op saves and to detect what still needs writing).
  const latestRef = useRef(initialNotes);
  const savedValueRef = useRef(initialNotes);
  const timerRef = useRef<number | null>(null);
  const savedFadeRef = useRef<number | null>(null);

  const flush = useCallback(async () => {
    if (timerRef.current != null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    const next = latestRef.current;
    if (next === savedValueRef.current) return;
    const prev = savedValueRef.current;
    savedValueRef.current = next; // optimistic — blocks a duplicate concurrent save
    try {
      await api.saveMeetingNotes(meetingId, next);
      setSaved(true);
      if (savedFadeRef.current != null) window.clearTimeout(savedFadeRef.current);
      savedFadeRef.current = window.setTimeout(() => setSaved(false), 1500);
    } catch (e) {
      savedValueRef.current = prev; // let a later flush retry the failed write
      onError(String(e));
    }
  }, [meetingId, onError]);

  const onChange = useCallback(
    (e: ChangeEvent<HTMLTextAreaElement>) => {
      const next = e.target.value;
      setValue(next);
      latestRef.current = next;
      setSaved(false);
      if (timerRef.current != null) window.clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => void flush(), NOTES_DEBOUNCE_MS);
    },
    [flush],
  );

  // Flush the final value on unmount (covers the recording→processing teardown
  // when the user hits stop). `flush` is stable, so this runs only on unmount.
  useEffect(() => {
    return () => {
      if (savedFadeRef.current != null) window.clearTimeout(savedFadeRef.current);
      void flush();
    };
  }, [flush]);

  return (
    <div className="card meeting-rec-notes">
      <div className="meeting-rec-notes-head">
        <Icon name="clipboard" size={13} />
        <span>我的笔记</span>
        {saved && <span className="meeting-rec-saved">已保存</span>}
      </div>
      <textarea
        className="meeting-rec-notes-input"
        value={value}
        onChange={onChange}
        onBlur={() => void flush()}
        placeholder="随手记要点…（停止后 AI 会结合逐字稿整理成纪要）"
      />
    </div>
  );
}

function StatusBadge({
  status,
  title,
}: {
  status: MeetingStatus;
  title?: string;
}) {
  const meta = STATUS_META[status];
  return (
    <span className={`meeting-badge ${meta.tone}`} title={title}>
      {isInProgress(status) && <span className="mtg-spinner" aria-hidden />}
      {meta.label}
    </span>
  );
}

function MeetingRow({
  meeting,
  match,
  cursor,
  onOpen,
  onRename,
  onRevealAudio,
  onRequestDelete,
}: {
  meeting: Meeting;
  /** Where the active search matched this meeting (absent when not searching). */
  match?: RowMatch;
  /** Highlighted by the library's keyboard cursor. */
  cursor: boolean;
  onOpen: () => void;
  /** Persist a new title. Resolves when the backend write + refresh finish. */
  onRename: (title: string) => Promise<void>;
  /** Reveal this meeting's audio file in the system file manager. */
  onRevealAudio: () => void;
  /** Ask the library to open the delete-confirmation dialog for this meeting. */
  onRequestDelete: () => void;
}) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(meeting.title ?? "");
  const [saving, setSaving] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  // A recording meeting is still being captured; renaming/deleting it mid-flight
  // is confusing, so hide the row actions until it leaves `recording`.
  const locked = meeting.status === "recording";

  const beginEdit = useCallback(() => {
    setDraft(meeting.title ?? "");
    setEditing(true);
  }, [meeting.title]);

  useEffect(() => {
    if (editing) inputRef.current?.select();
  }, [editing]);

  const commit = useCallback(async () => {
    const next = draft.trim();
    // No change → just close the editor (empty ↔ untitled counts as no change).
    if (next === (meeting.title ?? "").trim()) {
      setEditing(false);
      return;
    }
    setSaving(true);
    try {
      await onRename(next);
      setEditing(false);
    } finally {
      setSaving(false);
    }
  }, [draft, meeting.title, onRename]);

  if (editing) {
    return (
      <div className="meeting-row meeting-row-editing">
        <input
          ref={inputRef}
          className="meeting-row-rename-input"
          type="text"
          value={draft}
          placeholder="会议标题"
          disabled={saving}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") void commit();
            else if (e.key === "Escape") setEditing(false);
          }}
        />
        <div className="meeting-row-actions">
          <button
            type="button"
            className="btn small"
            disabled={saving}
            onClick={() => void commit()}
          >
            {saving ? "保存中…" : "保存"}
          </button>
          <button
            type="button"
            className="btn ghost small"
            disabled={saving}
            onClick={() => setEditing(false)}
          >
            取消
          </button>
        </div>
      </div>
    );
  }

  return (
    <div className={`meeting-row${cursor ? " cursor" : ""}`}>
      <button
        type="button"
        className="meeting-row-open"
        aria-current={cursor ? "true" : undefined}
        onClick={onOpen}
      >
        <div className="meeting-row-main">
          <span className="meeting-row-title">{meetingTitle(meeting)}</span>
          <span className="meeting-row-meta">
            {formatTimeOfDay(meeting.created_at)}
            <span className="dotsep">·</span>
            {formatDuration(meeting.duration_seconds)}
            {meeting.language ? (
              <>
                <span className="dotsep">·</span>
                {meeting.language}
              </>
            ) : null}
          </span>
          {match && match.field !== "title" && (
            <span className="meeting-row-snippet">
              <span className="meeting-row-snippet-field">
                {searchFieldLabel(match.field)}
              </span>
              {splitSnippet(match.snippet).map((part, i) =>
                part.hit ? (
                  <mark key={i}>{part.text}</mark>
                ) : (
                  <span key={i}>{part.text}</span>
                ),
              )}
            </span>
          )}
        </div>
        <StatusBadge
          status={meeting.status}
          title={
            meeting.status === "failed"
              ? (meeting.failure_reason ?? undefined)
              : undefined
          }
        />
      </button>
      {!locked && (
        <div className="meeting-row-actions">
          {(meeting.audio_path || meeting.system_audio_path) && (
            <button
              type="button"
              className="icon-btn"
              title="在文件夹中显示音频"
              aria-label="在文件夹中显示音频"
              onClick={onRevealAudio}
            >
              <Icon name="folder" size={15} />
            </button>
          )}
          <button
            type="button"
            className="icon-btn"
            title="重命名"
            aria-label="重命名会议"
            onClick={beginEdit}
          >
            <Icon name="pencil" size={15} />
          </button>
          <button
            type="button"
            className="icon-btn danger"
            title="删除"
            aria-label="删除会议"
            onClick={onRequestDelete}
          >
            <Icon name="delete" size={15} />
          </button>
        </div>
      )}
    </div>
  );
}

/** A small centered confirmation dialog for destructive actions. Reuses the
 * meeting modal chrome; Esc / overlay-click cancels, so an accidental open is
 * cheap to back out of. The confirm button is `danger` and auto-focused. */
function ConfirmDialog({
  title,
  message,
  confirmLabel,
  busy,
  onConfirm,
  onCancel,
}: {
  title: string;
  message: string;
  confirmLabel: string;
  busy: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const confirmRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    confirmRef.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !busy) onCancel();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [busy, onCancel]);

  return (
    <div
      className="meeting-modal-overlay"
      role="presentation"
      onClick={() => {
        if (!busy) onCancel();
      }}
    >
      <div
        className="card meeting-confirm"
        role="alertdialog"
        aria-modal="true"
        aria-label={title}
        onClick={(e) => e.stopPropagation()}
      >
        <h3 className="meeting-confirm-title">{title}</h3>
        <p className="meeting-confirm-message muted-text">{message}</p>
        <div className="meeting-confirm-actions">
          <button
            type="button"
            className="btn ghost small"
            disabled={busy}
            onClick={onCancel}
          >
            取消
          </button>
          <button
            ref={confirmRef}
            type="button"
            className="btn small danger"
            disabled={busy}
            onClick={onConfirm}
          >
            {busy ? "处理中…" : confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}

/** A deliberately small editor for the common failure mode: recording starts
 * too early or is left running too long. It keeps one continuous interval and
 * makes the destructive consequence explicit; playback remains the source of
 * truth for choosing the two boundaries. */
function MeetingTrimDialog({
  duration,
  currentTime,
  audioRef,
  busy,
  onConfirm,
  onCancel,
}: {
  duration: number;
  currentTime: number;
  audioRef: MutableRefObject<HTMLAudioElement | null>;
  busy: boolean;
  onConfirm: (start: number, end: number) => void;
  onCancel: () => void;
}) {
  const total = Math.max(0, duration);
  const [start, setStart] = useState(0);
  const [end, setEnd] = useState(total);
  const [playhead, setPlayhead] = useState(currentTime);
  const [playing, setPlaying] = useState(false);
  const previewingRef = useRef(false);
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const cancelRef = useRef<HTMLButtonElement | null>(null);
  const kept = Math.max(0, end - start);
  const discarded = Math.max(0, start) + Math.max(0, total - end);
  const changed = isMeaningfulMeetingTrim(start, end, total);
  const valid = kept >= 1 && changed;

  const stopPreview = useCallback(() => {
    if (!previewingRef.current) return;
    previewingRef.current = false;
    audioRef.current?.pause();
  }, [audioRef]);

  useEffect(() => {
    const previousFocus =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const frame = window.requestAnimationFrame(() => cancelRef.current?.focus());
    return () => {
      window.cancelAnimationFrame(frame);
      previousFocus?.focus();
    };
  }, []);

  useEffect(() => {
    const audio = audioRef.current;
    if (!audio) return;
    const stopAtBoundary = () => {
      setPlayhead(audio.currentTime);
      if (previewingRef.current && audio.currentTime >= end) stopPreview();
    };
    const markPlaying = () => setPlaying(true);
    const markPaused = () => setPlaying(false);
    audio.addEventListener("timeupdate", stopAtBoundary);
    audio.addEventListener("play", markPlaying);
    audio.addEventListener("pause", markPaused);
    audio.addEventListener("ended", markPaused);
    setPlayhead(audio.currentTime);
    setPlaying(!audio.paused);
    return () => {
      audio.removeEventListener("timeupdate", stopAtBoundary);
      audio.removeEventListener("play", markPlaying);
      audio.removeEventListener("pause", markPaused);
      audio.removeEventListener("ended", markPaused);
      stopPreview();
    };
  }, [audioRef, end, stopPreview]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !busy) onCancel();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [busy, onCancel]);

  const preview = useCallback(() => {
    const audio = audioRef.current;
    if (!audio || kept < 1) return;
    audio.currentTime = start;
    setPlayhead(start);
    previewingRef.current = true;
    void audio.play().catch(() => {
      previewingRef.current = false;
    });
  }, [audioRef, kept, start]);

  const togglePlayback = useCallback(() => {
    const audio = audioRef.current;
    if (!audio) return;
    previewingRef.current = false;
    if (audio.paused) void audio.play().catch(() => {});
    else audio.pause();
  }, [audioRef]);

  const usePlayheadForStart = () => {
    setStart(Math.min(Math.max(0, playhead), Math.max(0, end - 1)));
  };
  const usePlayheadForEnd = () => {
    setEnd(Math.max(Math.min(total, playhead), Math.min(total, start + 1)));
  };

  return (
    <div
      className="meeting-modal-overlay"
      role="presentation"
      onClick={() => {
        if (!busy) onCancel();
      }}
    >
      <div
        ref={dialogRef}
        className="card meeting-trim"
        role="dialog"
        aria-modal="true"
        aria-label="剪辑会议音频"
        onClick={(event) => event.stopPropagation()}
        onKeyDown={(event) => {
          if (event.key !== "Tab") return;
          const focusable = Array.from(
            dialogRef.current?.querySelectorAll<HTMLElement>(
              'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
            ) ?? [],
          );
          if (focusable.length === 0) {
            event.preventDefault();
            return;
          }
          const first = focusable[0];
          const last = focusable[focusable.length - 1];
          if (event.shiftKey && document.activeElement === first) {
            event.preventDefault();
            last.focus();
          } else if (!event.shiftKey && document.activeElement === last) {
            event.preventDefault();
            first.focus();
          }
        }}
      >
        <div className="meeting-modal-head">
          <div>
            <h3 className="meeting-modal-title">保留会议有效片段</h3>
            <p className="meeting-trim-intro muted-text">
              选择一段连续内容。范围外的音频会被永久删除，逐字稿和纪要随后重新生成。
            </p>
          </div>
          <button
            type="button"
            className="icon-btn meeting-modal-close"
            aria-label="关闭"
            disabled={busy}
            onClick={onCancel}
          >
            ×
          </button>
        </div>

        <div className="meeting-trim-summary">
          <span>
            保留 <strong>{formatDuration(kept)}</strong>
          </span>
          <span className="muted-text">
            删除 {formatClock(discarded)} · 原始 {formatDuration(total)}
          </span>
        </div>

        <div className="meeting-trim-playback">
          <button
            type="button"
            className="btn ghost small"
            disabled={busy}
            onClick={togglePlayback}
          >
            {playing ? "暂停" : "播放"}
          </button>
          <span className="meeting-audio-time">{formatClock(playhead)}</span>
          <input
            type="range"
            min={0}
            max={total}
            step={0.1}
            value={Math.min(total, Math.max(0, playhead))}
            disabled={busy}
            aria-label="剪辑播放位置"
            onChange={(event) => {
              const next = Number(event.currentTarget.value);
              setPlayhead(next);
              previewingRef.current = false;
              if (audioRef.current) audioRef.current.currentTime = next;
            }}
          />
          <span className="meeting-audio-time">{formatClock(total)}</span>
        </div>

        <label className="meeting-trim-boundary">
          <span>
            开头 <strong>{formatClock(start)}</strong>
          </span>
          <button
            type="button"
            className="btn ghost small"
            disabled={busy}
            onClick={usePlayheadForStart}
          >
            设为当前播放位置
          </button>
          <input
            type="range"
            min={0}
            max={Math.max(0, end - 1)}
            step={0.1}
            value={Math.min(start, Math.max(0, end - 1))}
            disabled={busy}
            aria-label="保留片段开头"
            onChange={(event) => setStart(Number(event.currentTarget.value))}
          />
        </label>

        <label className="meeting-trim-boundary">
          <span>
            结尾 <strong>{formatClock(end)}</strong>
          </span>
          <button
            type="button"
            className="btn ghost small"
            disabled={busy}
            onClick={usePlayheadForEnd}
          >
            设为当前播放位置
          </button>
          <input
            type="range"
            min={Math.min(total, start + 1)}
            max={total}
            step={0.1}
            value={Math.max(end, Math.min(total, start + 1))}
            disabled={busy}
            aria-label="保留片段结尾"
            onChange={(event) => setEnd(Number(event.currentTarget.value))}
          />
        </label>

        <div className="meeting-trim-actions">
          <button
            type="button"
            className="btn ghost small"
            disabled={kept < 1 || busy}
            onClick={preview}
          >
            试听保留片段
          </button>
          <span className="meeting-trim-spacer" />
          <button
            ref={cancelRef}
            type="button"
            className="btn ghost small"
            disabled={busy}
            onClick={onCancel}
          >
            取消
          </button>
          <button
            type="button"
            className="btn danger small"
            disabled={!valid || busy}
            onClick={() => onConfirm(start, end)}
          >
            {busy ? "正在剪辑…" : "删除范围外内容"}
          </button>
        </div>
      </div>
    </div>
  );
}

// ---- detail (transcript-first; minutes as a left index) -----------------
// dogfood revision (docs/MEETING_M4_UX.md, 2026-07-29): the transcript is the
// default, always-visible main area; the structured minutes collapse into a
// narrow left index whose items scroll+flash the matching transcript turn. No
// more 纪要/逐字稿 tab toggle. A "查看完整纪要" entry still opens the full minutes.

function MeetingDetailView({
  onPart,
  dirtyReview,
  meetingId,
  initialSeekSeconds,
  onBack,
  onError,
  onNavigate,
  onToast,
  models,
}: {
  meetingId: string;
  onPart: (id: string) => void;
  /** Scroll the transcript to (and park the player at) this many seconds
   * once the meeting has loaded — a 问会议 citation open. */
  initialSeekSeconds?: number | null;
  dirtyReview: MutableRefObject<boolean>;
  onBack: () => void;
  onError: (e: string | null) => void;
  onNavigate?: (tab: TabId) => void;
  onToast?: (text: string) => void;
  models: MeetingModels;
}) {
  const [detail, setDetail] = useState<MeetingDetail | null>(null);
  const [loading, setLoading] = useState(true);
  const [exporting, setExporting] = useState(false);
  const [exportOpen, setExportOpen] = useState(false);
  const [trimOpen, setTrimOpen] = useState(false);
  const [trimming, setTrimming] = useState(false);
  // Whether the full-minutes reading overlay is open.
  const [fullOpen, setFullOpen] = useState(false);
  // A jump request from a minutes index item → transcript. The token forces the
  // transcript to (re)scroll even when the target seconds repeat.
  const [jump, setJump] = useState<{ seconds: number; token: number } | null>(
    null,
  );
  // Inline title editing on the detail header.
  const [editingTitle, setEditingTitle] = useState(false);
  const [titleDraft, setTitleDraft] = useState("");
  const [savingTitle, setSavingTitle] = useState(false);
  const titleInputRef = useRef<HTMLInputElement>(null);

  const load = useCallback(async () => {
    try {
      const d = await api.getMeetingDetail(meetingId);
      setDetail(d);
    } catch (e) {
      onError(String(e));
    } finally {
      setLoading(false);
    }
  }, [meetingId, onError]);

  // Failed-meeting retry: rerun the offline pipeline with the current
  // settings. `process_meeting_now` returns immediately; the status flips to
  // processing, which re-arms the poll below, and the progress events stream
  // as usual.
  const [reprocessing, setReprocessing] = useState(false);
  const retryProcessing = useCallback(async () => {
    if (reprocessing) return;
    if (dirtyReview.current && !window.confirm("修改尚未保存，放弃修改并重新处理？")) return;
    setReprocessing(true);
    try {
      await api.processMeetingNow(meetingId);
      await load();
    } catch (e) {
      onError(String(e));
    } finally {
      setReprocessing(false);
    }
  }, [meetingId, load, onError, reprocessing]);

  useEffect(() => {
    setLoading(true);
    void load();
  }, [load]);

  // Esc returns to the library when nothing else wants it. Capture phase, so
  // this runs before an open dialog's own Esc handler can close it (and a
  // single Esc never both closes the dialog and leaves the meeting).
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      const goBack = detailEscapeGoesBack({
        key: e.key,
        defaultPrevented: e.defaultPrevented,
        inField: isTextField(document.activeElement),
        overlayOpen: keyboardOverlayOpen(),
      });
      if (!goBack) return;
      e.preventDefault();
      onBack();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onBack]);

  const status = detail?.meeting.status;
  useEffect(() => {
    if (!status || !isInProgress(status)) return;
    const id = window.setInterval(() => void load(), 6000);
    return () => window.clearInterval(id);
  }, [status, load]);

  // Granular offline-processing progress (stage + per-stage percent + overall).
  // The backend streams `meeting-processing-progress` while a recorded meeting
  // runs through the pipeline; we keep the latest one for this meeting.
  const [progress, setProgress] = useState<ProcessingProgress | null>(null);
  // Reset on meeting switch (this component instance is reused across meetings).
  useEffect(() => {
    setProgress(null);
  }, [meetingId]);
  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | undefined;
    void listen<ProcessingProgress>("meeting-processing-progress", (e) => {
      if (e.payload.meetingId !== meetingId) return;
      setProgress(e.payload);
    }).then((fn) => {
      if (active) unlisten = fn;
      else fn();
    });
    return () => {
      active = false;
      unlisten?.();
    };
  }, [meetingId]);
  // Once the meeting reaches a terminal state, drop the progress so the detail
  // page shows the final content (or an empty/failed note) instead of a bar.
  useEffect(() => {
    if (status && !isInProgress(status)) setProgress(null);
  }, [status]);

  const parsedMinutes = useMemo(
    () => (detail ? parseMinutes(detail) : null),
    [detail],
  );
  const minutes = parsedMinutes?.minutes ?? null;
  // Draft minutes (from the live transcript) and the local recap (no LLM
  // configured) carry a label until final minutes replace them; null when
  // showing final minutes or none.
  const minutesOrigin = parsedMinutes?.origin ?? null;
  const minutesLabel =
    minutesOrigin && status
      ? minutesOriginLabel(minutesOrigin, isInProgress(status))
      : null;
  const localRecap = minutesOrigin === "local_recap";

  const jumpToSource = useCallback((src: SourceRef) => {
    // Transcript is already visible; just (re)scroll it to the source turn.
    setJump({ seconds: src.start, token: Date.now() });
  }, []);

  // ---- audio playback (review mode) --------------------------------------
  // A single <audio> element (rendered by the bottom player bar) is shared with
  // the transcript so clicking a sentence can seek it and playback can highlight
  // the current sentence. `currentTime` is the playhead in seconds.
  const audioRef = useRef<HTMLAudioElement | null>(null);
  const [currentTime, setCurrentTime] = useState(0);

  // Only expose a player when the meeting is done and has recorded audio. WAV
  // files stream + seek directly through Tauri's asset protocol (scoped to the
  // meetings dir in tauri.conf.json) without shuttling megabytes of PCM over
  // IPC. Ogg-Opus files (the default for new recordings) cannot play in
  // WKWebView, so they are decoded server-side to in-memory WAV bytes (cached
  // there) and played from a blob URL — seeking works the same once loaded.
  const [audioSrc, setAudioSrc] = useState<string | null>(null);
  useEffect(() => {
    const path = detail?.meeting.audio_path;
    // Reset first: while an Opus decode is in flight the player must not keep
    // serving the previous meeting's audio (this component instance is reused
    // across meetings).
    setAudioSrc(null);
    if (!path || detail?.meeting.status !== "ready") {
      return;
    }
    if (!/\.opus$/i.test(path)) {
      setAudioSrc(convertFileSrc(path));
      return;
    }
    let cancelled = false;
    let blobUrl: string | null = null;
    api
      .readMeetingAudioWav(meetingId)
      .then((buf) => {
        if (cancelled) return;
        blobUrl = URL.createObjectURL(new Blob([buf], { type: "audio/wav" }));
        setAudioSrc(blobUrl);
      })
      .catch(() => {
        if (!cancelled) setAudioSrc(null);
      });
    return () => {
      cancelled = true;
      if (blobUrl) URL.revokeObjectURL(blobUrl);
    };
  }, [detail?.meeting.audio_path, detail?.meeting.status, meetingId]);

  // Reset the playhead when the audio source changes (switching meetings reuses
  // this component instance, so state would otherwise carry over).
  useEffect(() => {
    setCurrentTime(0);
  }, [audioSrc]);

  // A citation open: scroll the transcript once the detail has loaded, and
  // move the playhead (without auto-playing) once the audio is ready.
  const pendingSeek = useRef<number | null>(initialSeekSeconds ?? null);
  const pendingScroll = useRef<number | null>(initialSeekSeconds ?? null);
  useEffect(() => {
    const seconds = pendingScroll.current;
    if (seconds == null || !detail) return;
    pendingScroll.current = null;
    setJump({ seconds, token: Date.now() });
  }, [detail]);
  useEffect(() => {
    const seconds = pendingSeek.current;
    const el = audioRef.current;
    if (seconds == null || !audioSrc || !el) return;
    const apply = () => {
      pendingSeek.current = null;
      el.currentTime = seconds;
      setCurrentTime(seconds);
    };
    if (el.readyState >= 1) {
      apply();
      return;
    }
    el.addEventListener("loadedmetadata", apply, { once: true });
    return () => el.removeEventListener("loadedmetadata", apply);
  }, [audioSrc]);

  const seekTo = useCallback((seconds: number) => {
    const el = audioRef.current;
    if (!el) return;
    el.currentTime = seconds;
    void el.play().catch(() => {});
  }, []);

  // Patch one segment's text in place after an inline edit — cheaper (and less
  // jarring) than a full reload, which would reset scroll and the playhead.
  const applySegmentText = useCallback((segmentId: string, text: string) => {
    setDetail((prev) =>
      prev
        ? {
            ...prev,
            segments: prev.segments.map((s) =>
              s.id === segmentId ? { ...s, text } : s,
            ),
          }
        : prev,
    );
  }, []);

  // Patch one speaker's display name in place after a rename. Because the
  // transcript turns and the participant list both read the speaker off
  // `detail.speakers`, this one update re-labels the speaker everywhere at once
  // (participants → "已确认", every attributed turn shows the real name) without
  // a reload that would reset scroll and the playhead. A blank name clears back
  // to `null` so the speaker reverts to its engine label / "未确认" — mirroring
  // how the store normalizes it.
  const applySpeakerName = useCallback(
    (speakerId: string, displayName: string) => {
      const trimmed = displayName.trim();
      setDetail((prev) =>
        prev
          ? {
              ...prev,
              speakers: prev.speakers.map((s) =>
                s.id === speakerId
                  ? { ...s, display_name: trimmed.length > 0 ? trimmed : null }
                  : s,
              ),
            }
          : prev,
      );
    },
    [],
  );

  const beginTitleEdit = useCallback(() => {
    setTitleDraft(detail?.meeting.title ?? "");
    setEditingTitle(true);
  }, [detail?.meeting.title]);

  useEffect(() => {
    if (editingTitle) titleInputRef.current?.select();
  }, [editingTitle]);

  const commitTitle = useCallback(async () => {
    const next = titleDraft.trim();
    const current = (detail?.meeting.title ?? "").trim();
    if (next === current) {
      setEditingTitle(false);
      return;
    }
    setSavingTitle(true);
    onError(null);
    try {
      await api.renameMeeting(meetingId, next);
      setEditingTitle(false);
      await load();
    } catch (e) {
      onError(String(e));
    } finally {
      setSavingTitle(false);
    }
  }, [titleDraft, detail?.meeting.title, meetingId, load, onError]);

  async function doExportFile(target: ExportTarget) {
    setExportOpen(false);
    setExporting(true);
    onError(null);
    try {
      const result = await api.exportMeetingFile(meetingId, target);
      onToast?.(`已导出并定位文件：${result.filename}`);
    } catch (e) {
      onError(String(e));
    } finally {
      setExporting(false);
    }
  }

  async function doTrim(startSeconds: number, endSeconds: number) {
    if (dirtyReview.current && !window.confirm("修改尚未保存，放弃修改并裁剪？")) return;
    setTrimming(true);
    onError(null);
    audioRef.current?.pause();
    try {
      await api.trimMeetingAudio(meetingId, startSeconds, endSeconds);
      setTrimOpen(false);
      await load();
    } catch (e) {
      onError(String(e));
    } finally {
      setTrimming(false);
    }
  }

  const meeting = detail?.meeting;
  const speakerCount = detail?.speakers.length ?? 0;

  return (
    <div className="meeting-detail">
      <header className="meeting-detail-head">
        <button
          type="button"
          className="btn ghost small meeting-back"
          onClick={onBack}
        >
          ← 会议库
        </button>
        <div className="meeting-detail-titles">
          {editingTitle && meeting ? (
            <div className="meeting-detail-title-edit">
              <input
                ref={titleInputRef}
                className="meeting-detail-title-input"
                type="text"
                value={titleDraft}
                placeholder="会议标题"
                disabled={savingTitle}
                onChange={(e) => setTitleDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void commitTitle();
                  else if (e.key === "Escape") setEditingTitle(false);
                }}
              />
              <button
                type="button"
                className="btn small"
                disabled={savingTitle}
                onClick={() => void commitTitle()}
              >
                {savingTitle ? "保存中…" : "保存"}
              </button>
              <button
                type="button"
                className="btn ghost small"
                disabled={savingTitle}
                onClick={() => setEditingTitle(false)}
              >
                取消
              </button>
            </div>
          ) : (
            <h2 className="meeting-detail-title">
              {meeting ? meetingTitle(meeting) : "加载中…"}
              {/* Rename is allowed during recording too — the calendar link
                  only fills an *untitled* meeting, so it never overwrites a
                  title the user sets live. */}
              {meeting && (
                <button
                  type="button"
                  className="icon-btn meeting-detail-title-edit-btn"
                  title="重命名"
                  aria-label="重命名会议"
                  onClick={beginTitleEdit}
                >
                  <Icon name="pencil" size={15} />
                </button>
              )}
            </h2>
          )}
          {meeting && (
            <div className="meeting-detail-sub muted-text">
              {formatFullDate(meeting.created_at)}
              <span className="dotsep">·</span>
              {formatDuration(meeting.duration_seconds)}
              <span className="dotsep">·</span>
              {speakerCount} 位说话人
              <StatusBadge status={meeting.status} />
            </div>
          )}
        </div>
        <div className="meeting-detail-actions">
          {(meeting?.audio_path || meeting?.system_audio_path) && (
            <button
              type="button"
              className="icon-btn"
              title="在文件夹中显示音频"
              aria-label="在文件夹中显示音频"
              onClick={() => {
                onError(null);
                void api
                  .revealAudioInFolder("meeting", meetingId)
                  .catch((e) => onError(String(e)));
              }}
            >
              <Icon name="folder" size={15} />
            </button>
          )}
          {audioSrc && (
            <button
              type="button"
              className="btn ghost small"
              disabled={trimming}
              onClick={() => setTrimOpen(true)}
            >
              剪辑音频
            </button>
          )}
          <div className="meeting-export">
            <button
              type="button"
              className="btn ghost small"
              disabled={exporting || !detail}
              onClick={() => setExportOpen((v) => !v)}
            >
              导出
            </button>
            {exportOpen && (
              <div className="meeting-export-menu" role="menu">
                <button type="button" onClick={() => void doExportFile("parts")}>全部分段、字幕与原始音轨</button>
                <button
                  type="button"
                  onClick={() => void doExportFile("minutes_md")}
                >
                  会议纪要.md（全段）
                </button>
                <button
                  type="button"
                  onClick={() => void doExportFile("transcript_md")}
                >
                  完整逐字稿.md（全段）
                </button>
                <button
                  type="button"
                  onClick={() => void doExportFile("subtitles_srt")}
                >
                  字幕.srt（本段）
                </button>
                <button
                  type="button"
                  onClick={() => void doExportFile("data_json")}
                >
                  会议数据.json（本段）
                </button>
                {detail?.meeting.audio_path && (
                  <>
                    <div className="meeting-export-divider" />
                    <button
                      type="button"
                      onClick={() => void doExportFile("mp3")}
                    >
                      录音音频.mp3（本段）
                    </button>
                    <button
                      type="button"
                      onClick={() => void doExportFile("ogg")}
                    >
                      录音音频.ogg（本段）
                    </button>
                    <button
                      type="button"
                      onClick={() => void doExportFile("wav")}
                    >
                      录音音频.wav（本段）
                    </button>
                  </>
                )}
              </div>
            )}
          </div>
        </div>
      </header>
      {meeting && meeting.status !== "recording" && <CaptureHealth key={meeting.id} meetingId={meeting.id}
        seek={(seconds) => { seekTo(seconds); setJump({seconds, token: Date.now()}); }} />}
      {meeting && <RecordingParts canLeave={() => !dirtyReview.current || window.confirm("修改尚未保存，放弃修改并切换录音段？")} meeting={meeting} open={onPart} onError={onError} />}

      {loading && !detail ? (
        <div className="card meeting-empty">
          <p className="muted-text">正在读取会议…</p>
        </div>
      ) : !detail ? (
        <div className="card meeting-empty">
          <p className="muted-text">无法读取这场会议。</p>
        </div>
      ) : detail.meeting.status === "recording" ? (
        // Granola-style two-pane recording view: live transcript (star, left)
        // + free-form notes editor (right). Replaces the old recording banner;
        // once stopped the status leaves `recording` and the review body below
        // renders instead.
        <RecordingWorkspace
          meeting={detail.meeting}
          onStopped={() => void load()}
          onError={onError}
          models={models}
        />
      ) : (
        <>
          <div className="meeting-detail-body">
            <aside className="card meeting-index">
              {(detail.meeting.status === "ready" || detail.meeting.status === "failed") && (
                <ReviewEditor dirtyRef={dirtyReview} key={meetingId} detail={detail} reload={load} />
              )}
              <MinutesIndex
                detail={detail}
                minutes={minutes}
                originLabel={minutesLabel}
                localRecap={localRecap}
                onJump={jumpToSource}
                onNavigate={onNavigate}
                onOpenFull={() => setFullOpen(true)}
                onSpeakerRenamed={applySpeakerName}
                onError={onError}
              />
            </aside>
            <TranscriptView
              detail={detail}
              jump={jump}
              currentTime={currentTime}
              playable={audioSrc != null}
              progress={progress}
              onSeek={seekTo}
              onSegmentEdited={applySegmentText}
              onError={onError}
              onRetry={() => void retryProcessing()}
              retrying={reprocessing}
            />
          </div>
          {audioSrc && (
            <MeetingAudioBar
              src={audioSrc}
              audioRef={audioRef}
              currentTime={currentTime}
              onTime={setCurrentTime}
              durationHint={detail.meeting.duration_seconds ?? null}
              onError={onError}
            />
          )}
        </>
      )}

      {fullOpen && detail && minutes && (
        <MinutesFullModal
          minutes={minutes}
          originLabel={minutesLabel}
          localRecap={localRecap}
          onJump={(src) => {
            setFullOpen(false);
            jumpToSource(src);
          }}
          onClose={() => setFullOpen(false)}
        />
      )}
      {trimOpen && detail?.meeting.duration_seconds && audioSrc && (
        <MeetingTrimDialog
          duration={detail.meeting.duration_seconds}
          currentTime={currentTime}
          audioRef={audioRef}
          busy={trimming}
          onConfirm={(start, end) => void doTrim(start, end)}
          onCancel={() => setTrimOpen(false)}
        />
      )}
    </div>
  );
}

// ---- status note (processing / failed) ----------------------------------

/** A failed meeting: shows the concrete failure reason plus, when the reason
 * points at diarization, an actionable hint (install models / macOS-only). */
function FailureNote({
  detail,
  kind,
  onRetry,
  retrying,
}: {
  detail: MeetingDetail;
  kind: "summary" | "transcript";
  /** Wired by the detail view: rerun the offline pipeline with the current
   * settings (the retry the failure copy promises). */
  onRetry?: () => void;
  retrying?: boolean;
}) {
  const reason = detail.meeting.failure_reason?.trim() || null;
  const guidance = diarGuidance(reason);
  return (
    <div className="meeting-statusnote bad">
      <div>
        <strong>处理失败</strong>
        <p className="muted-text">
          这场会议的{kind === "summary" ? "纪要" : "逐字稿"}没有生成成功。
        </p>
        {reason && <p className="meeting-fail-reason">原因：{reason}</p>}
        {guidance === "install_models" && (
          <p className="meeting-fail-guide">
            说话人分离模型未安装。请将 <code>seg.onnx</code>、
            <code>emb.onnx</code> 和 <code>plda</code> 放入应用模型目录的{" "}
            <code>diar/</code> 子目录（上面的路径即缺失位置），然后重新处理。
          </p>
        )}
        {guidance === "macos_only" && (
          <p className="meeting-fail-guide">
            离线说话人分离目前仅在 macOS 上支持，此平台无法生成逐字稿。
          </p>
        )}
        {!guidance && (
          <p className="muted-text">
            已修改转写设置（如切换云端引擎、补填 API Key）后，可直接重新处理，或查看原始音频。
          </p>
        )}
        {onRetry && (
          <button
            type="button"
            className="btn"
            disabled={retrying}
            style={{ marginTop: 8 }}
            onClick={onRetry}
          >
            {retrying ? "正在启动重新处理…" : "重新处理"}
          </button>
        )}
      </div>
    </div>
  );
}

function StatusNote({
  detail,
  kind,
  progress,
  onRetry,
  retrying,
}: {
  detail: MeetingDetail;
  kind: "summary" | "transcript";
  /** Live offline-processing progress; drives the granular stage view when set. */
  progress?: ProcessingProgress | null;
  /** See [FailureNote]. */
  onRetry?: () => void;
  retrying?: boolean;
}) {
  const status = detail.meeting.status;
  if (status === "failed") {
    return (
      <FailureNote detail={detail} kind={kind} onRetry={onRetry} retrying={retrying} />
    );
  }
  // A terminal (ready) meeting that simply has no content must not show a
  // "transcribing…" spinner — the pipeline is done, there is just nothing here.
  if (!isInProgress(status)) {
    return (
      <div className="meeting-statusnote">
        <div>
          <strong>{kind === "summary" ? "暂无纪要" : "暂无逐字稿"}</strong>
          <p className="muted-text">
            这场会议没有可用的{kind === "summary" ? "结构化纪要" : "逐字稿内容"}。
          </p>
        </div>
      </div>
    );
  }
  // Granular processing view: when the backend has told us which stage we are
  // on, show the friendly stage name + this stage's percent + an overall bar,
  // instead of the bare "离线转录进行中".
  if (progress) {
    const stagePct =
      progress.stagePercent != null ? Math.round(progress.stagePercent) : null;
    const overallPct = Math.min(100, Math.max(0, Math.round(progress.overallPercent)));
    return (
      <div className="meeting-statusnote">
        <span className="mtg-spinner big" aria-hidden />
        <div className="meeting-progress">
          <strong>{processingStageText(progress)}</strong>
          <div className="meeting-model-progress">
            <div className="meeting-model-bar" aria-hidden>
              <div
                className="meeting-model-bar-fill"
                style={{ width: `${overallPct}%` }}
              />
            </div>
            <span className="muted-text meeting-model-progress-text">
              {`第 ${progress.stageIndex}/${progress.stageTotal} 步`}
              {stagePct != null ? ` · 本步 ${stagePct}%` : ""}
              {` · 总进度 ${overallPct}%`}
            </span>
          </div>
        </div>
      </div>
    );
  }
  const label = STATUS_META[status].label;
  return (
    <div className="meeting-statusnote">
      <span className="mtg-spinner big" aria-hidden />
      <div>
        <strong>{label}…</strong>
        <p className="muted-text">
          {kind === "summary"
            ? "转录完成后会自动生成结构化纪要。"
            : "离线转录进行中，完成后逐字稿会出现在这里。"}
        </p>
      </div>
    </div>
  );
}

// ---- summary view (structured minutes) ----------------------------------

function SourceChip({
  source,
  onJump,
}: {
  source?: SourceRef | null;
  onJump: (src: SourceRef) => void;
}) {
  if (!source) return null;
  return (
    <button
      type="button"
      className="meeting-source"
      title="跳到逐字稿对应位置"
      onClick={() => onJump(source)}
    >
      {formatClock(source.start)}
    </button>
  );
}

/** One compact, clickable index row: the minutes text plus a small timestamp.
 * The whole row jumps to the matching transcript turn when it has a source. */
function IndexItem({
  text,
  sub,
  source,
  onJump,
}: {
  text: string;
  sub?: string | null;
  source?: SourceRef | null;
  onJump: (src: SourceRef) => void;
}) {
  const body = (
    <>
      <span className="meeting-index-item-text">{text}</span>
      {sub && <span className="meeting-index-item-sub muted-text">{sub}</span>}
    </>
  );
  if (!source) {
    return <li className="meeting-index-item static">{body}</li>;
  }
  return (
    <li>
      <button
        type="button"
        className="meeting-index-item"
        title="跳到逐字稿对应位置"
        onClick={() => onJump(source)}
      >
        {body}
        <span className="meeting-index-item-time">
          {formatClock(source.start)}
        </span>
      </button>
    </li>
  );
}

function actionSub(item: ActionItem): string {
  const owner = item.owner?.trim() ? item.owner.trim() : "原文未明确";
  const parts = [`负责人：${owner}`];
  if (item.due?.trim()) parts.push(`截止：${item.due.trim()}`);
  return parts.join(" · ");
}

/** The narrow left column: structured minutes rendered as a compact, clickable
 * index into the transcript, plus participant/meeting info folded in at the
 * bottom. Restrained styling (muted, small, grouped) so it stays a secondary
 * index and the transcript keeps the stage. */
function MinutesIndex({
  detail,
  minutes,
  originLabel,
  localRecap,
  onJump,
  onNavigate,
  onOpenFull,
  onSpeakerRenamed,
  onError,
}: {
  detail: MeetingDetail;
  minutes: Minutes | null;
  /** Set when `minutes` is the live-transcript draft or the local recap, not
   * the final minutes. */
  originLabel: string | null;
  /** `minutes` is the keyword-extracted local recap (no LLM configured). */
  localRecap: boolean;
  onJump: (src: SourceRef) => void;
  onNavigate?: (tab: TabId) => void;
  onOpenFull: () => void;
  onSpeakerRenamed: (speakerId: string, displayName: string) => void;
  onError: (e: string | null) => void;
}) {
  const hasMinutes = minutes != null && !minutesEmpty(minutes);
  const status = detail.meeting.status;

  let guide: ReactNode = null;
  if (!hasMinutes) {
    if (status === "failed") {
      guide = (
        <p className="muted-text meeting-index-note">
          纪要未生成（处理失败）。详情见右侧。
        </p>
      );
    } else if (isInProgress(status)) {
      guide = (
        <p className="muted-text meeting-index-note">
          <span className="mtg-spinner" aria-hidden />{" "}
          {status === "summarizing"
            ? "正在生成纪要…"
            : "转录完成后会自动生成纪要索引。"}
        </p>
      );
    } else if (noLlmMinutes(detail)) {
      guide = (
        <div className="meeting-index-note">
          <strong>未配置 LLM</strong>
          <p className="muted-text">
            逐字稿已生成，但尚未配置语言模型，无法自动生成会议纪要
            （摘要 / 决策 / 行动项）。配置后即可在此看到纪要索引。
          </p>
          {onNavigate && (
            <button
              type="button"
              className="btn small meeting-config-llm"
              onClick={() => onNavigate("settings")}
            >
              去设置配置 LLM
            </button>
          )}
        </div>
      );
    } else if (status === "ready") {
      guide = (
        <p className="muted-text meeting-index-note">
          逐字稿已生成，纪要未生成。稿仍可复制或导出。
        </p>
      );
    } else {
      guide = (
        <p className="muted-text meeting-index-note">
          这场会议没有可用的结构化纪要。
        </p>
      );
    }
  }

  return (
    <div className="meeting-index-inner">
      <div className="meeting-index-head">
        <h3 className="meeting-index-heading">纪要索引</h3>
        {hasMinutes && (
          <button
            type="button"
            className="btn ghost small meeting-index-more"
            onClick={onOpenFull}
          >
            查看完整纪要
          </button>
        )}
      </div>

      {guide}

      {hasMinutes && originLabel && (
        <p className="muted-text meeting-index-note meeting-draft-label">
          {originLabel}
        </p>
      )}

      {hasMinutes && localRecap && (
        <div className="meeting-index-note">
          <p className="muted-text">
            以下内容按关键词从逐字稿中摘录，并非 AI 总结。配置语言模型并重新处理后，将替换为会议纪要。
          </p>
          {onNavigate && (
            <button
              type="button"
              className="btn small meeting-config-llm"
              onClick={() => onNavigate("settings")}
            >
              去设置配置 LLM
            </button>
          )}
        </div>
      )}

      {hasMinutes && (
        <>
          {minutes!.one_liner.trim() && (
            <p className="meeting-index-oneliner">{minutes!.one_liner}</p>
          )}

          {minutes!.decisions.length > 0 && (
            <section className="meeting-index-sec">
              <h4 className="meeting-index-title">决策</h4>
              <ul className="meeting-index-list">
                {minutes!.decisions.map((d, i) => (
                  <IndexItem
                    key={i}
                    text={d.text}
                    source={d.source}
                    onJump={onJump}
                  />
                ))}
              </ul>
            </section>
          )}

          {minutes!.action_items.length > 0 && (
            <section className="meeting-index-sec">
              <h4 className="meeting-index-title">行动项</h4>
              <ul className="meeting-index-list">
                {minutes!.action_items.map((a, i) => (
                  <IndexItem
                    key={i}
                    text={a.text}
                    sub={localRecap ? undefined : actionSub(a)}
                    source={a.source}
                    onJump={onJump}
                  />
                ))}
              </ul>
            </section>
          )}

          {minutes!.discussion.length > 0 && (
            <section className="meeting-index-sec">
              <h4 className="meeting-index-title">
                {localRecap ? "原文摘录" : "关键讨论"}
              </h4>
              <ul className="meeting-index-list">
                {minutes!.discussion.map((d, i) => (
                  <IndexItem
                    key={i}
                    text={d.topic}
                    source={d.source}
                    onJump={onJump}
                  />
                ))}
              </ul>
            </section>
          )}

          {minutes!.open_questions.length > 0 && (
            <section className="meeting-index-sec">
              <h4 className="meeting-index-title">未决问题</h4>
              <ul className="meeting-index-list">
                {minutes!.open_questions.map((q, i) => (
                  <IndexItem
                    key={i}
                    text={q.text}
                    source={q.source}
                    onJump={onJump}
                  />
                ))}
              </ul>
            </section>
          )}
        </>
      )}

      <MeetingSideInfo
        detail={detail}
        onRenamed={onSpeakerRenamed}
        onError={onError}
      />
    </div>
  );
}

/** Participants + meeting facts, folded into the left column bottom (kept
 * compact so it never competes with the minutes index above it).
 *
 * Each diarized speaker can be given a real name inline: click the name to edit,
 * Enter/保存 to commit (calls `rename_speaker`), Escape to cancel. A speaker with
 * a name reads as "已确认"; a blank name reverts it to the engine label + "未确认".
 * The commit patches the parent detail in place (`onRenamed`) so the transcript
 * and this list re-label the speaker at once, without a reload.
 *
 * Voiceprint enrollment (M5): a confirmed speaker whose cluster has a stored
 * embedding gets a "注册声纹" action — enrolling stores the voiceprint in the
 * local identity library so later meetings auto-assign the name. Speakers whose
 * name is already enrolled show a "已注册声纹" badge instead (auto-identified
 * speakers therefore arrive pre-badged). A small collapsible 声纹库 list allows
 * removing enrolled identities. */
function MeetingSideInfo({
  detail,
  onRenamed,
  onError,
}: {
  detail: MeetingDetail;
  onRenamed: (speakerId: string, displayName: string) => void;
  onError: (e: string | null) => void;
}) {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  const [saving, setSaving] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);
  /** speakerId → has a stored voiceprint embedding (enrollable). */
  const [voiceprints, setVoiceprints] = useState<Record<string, boolean>>({});
  const [enrolled, setEnrolled] = useState<EnrolledSpeaker[]>([]);
  const [enrollingId, setEnrollingId] = useState<string | null>(null);
  const [libraryOpen, setLibraryOpen] = useState(false);
  const [reidentifying, setReidentifying] = useState(false);
  const [reidMsg, setReidMsg] = useState<string | null>(null);

  const meetingId = detail.meeting.id;

  // Same per-speaker colors as the transcript (built from the same speaker list
  // in the same order), so a participant's avatar/name matches their turns.
  const speakerColors = useMemo(
    () => buildSpeakerColorMap(detail.speakers.map((s) => speakerDisplay(s).name)),
    [detail.speakers],
  );

  const [selfIdentityId, setSelfIdentityId] = useState<string | null>(null);

  const refreshEnrollment = useCallback(async () => {
    // Supplementary info: each read degrades independently (allSettled) so one
    // failure only hides its own affordance — the participants list and the
    // other voiceprint data still render; the first failure is surfaced.
    const [prints, identities, selfId] = await Promise.allSettled([
      api.getMeetingVoiceprints(meetingId),
      api.listEnrolledSpeakers(),
      api.getSelfIdentity(),
    ]);
    if (prints.status === "fulfilled") {
      setVoiceprints(
        Object.fromEntries(
          prints.value.map((p) => [p.speakerId, p.hasEmbedding]),
        ),
      );
    }
    if (identities.status === "fulfilled") setEnrolled(identities.value);
    if (selfId.status === "fulfilled") setSelfIdentityId(selfId.value);
    const failed = [prints, identities, selfId].find(
      (r): r is PromiseRejectedResult => r.status === "rejected",
    );
    if (failed) onError(String(failed.reason));
  }, [meetingId, onError]);

  /** Mark an enrolled identity as the user themself (or clear the mark).
   * Live captions and future meetings then render this person as "我". */
  const toggleSelf = useCallback(
    async (identityId: string) => {
      onError(null);
      try {
        const next = selfIdentityId === identityId ? null : identityId;
        setSelfIdentityId(await api.setSelfIdentity(next));
      } catch (e) {
        onError(String(e));
      }
    },
    [selfIdentityId, onError],
  );

  /** 回溯重认: re-run voiceprint matching over this meeting with the current
   * library, filling any 说话人N that now matches an enrolled voice. Manual
   * names are never touched. Updates the labels in place. */
  const reidentify = useCallback(async () => {
    setReidentifying(true);
    setReidMsg(null);
    onError(null);
    try {
      const r = await api.reidentifyMeeting(meetingId);
      for (const hit of r.updated) {
        const speaker = detail.speakers.find((s) => s.label === hit.label);
        if (speaker) onRenamed(speaker.id, hit.name);
      }
      setReidMsg(
        r.updated.length > 0
          ? `已更新 ${r.updated.length} 位：${r.updated
              .map((h) => `${h.label}→${h.name}`)
              .join("、")}`
          : `没有可自动识别的说话人（${r.examined} 位未命名的都没匹配到已注册声纹）`,
      );
    } catch (e) {
      onError(String(e));
    } finally {
      setReidentifying(false);
    }
  }, [meetingId, detail.speakers, onRenamed, onError]);

  useEffect(() => {
    void refreshEnrollment();
  }, [refreshEnrollment]);

  const enrolledNames = useMemo(
    () => new Set(enrolled.map((i) => i.name)),
    [enrolled],
  );

  const enroll = useCallback(
    async (speaker: Speaker) => {
      setEnrollingId(speaker.id);
      onError(null);
      try {
        await api.enrollSpeaker(meetingId, speaker.id);
        await refreshEnrollment();
      } catch (e) {
        onError(String(e));
      } finally {
        setEnrollingId(null);
      }
    },
    [meetingId, refreshEnrollment, onError],
  );

  const removeEnrolled = useCallback(
    async (identityId: string) => {
      onError(null);
      try {
        await api.removeEnrolledSpeaker(identityId);
        await refreshEnrollment();
      } catch (e) {
        onError(String(e));
      }
    },
    [refreshEnrollment, onError],
  );

  useEffect(() => {
    if (editingId) inputRef.current?.select();
  }, [editingId]);

  const beginEdit = useCallback((speaker: Speaker) => {
    setDraft(speaker.display_name?.trim() ?? "");
    setEditingId(speaker.id);
  }, []);

  const commit = useCallback(
    async (speakerId: string) => {
      const next = draft.trim();
      const current =
        detail.speakers.find((s) => s.id === speakerId)?.display_name?.trim() ??
        "";
      // No change (including opening then closing an already-blank name) → just
      // leave edit mode without a needless write.
      if (next === current) {
        setEditingId(null);
        return;
      }
      setSaving(true);
      onError(null);
      try {
        await api.renameSpeaker(speakerId, next);
        onRenamed(speakerId, next);
        setEditingId(null);
      } catch (e) {
        onError(String(e));
      } finally {
        setSaving(false);
      }
    },
    [draft, detail.speakers, onRenamed, onError],
  );

  return (
    <div className="meeting-index-info">
      <section className="meeting-side-sec">
        <h4 className="meeting-index-title">参与者</h4>
        {detail.speakers.length === 0 ? (
          <p className="muted-text meeting-index-note">尚未识别到说话人。</p>
        ) : (
          <ul className="meeting-participants">
            {detail.speakers.map((s) => {
              const { name, confirmed } = speakerDisplay(s);
              const editing = editingId === s.id;
              const swatch =
                colorForSpeaker(speakerColors, name) ?? "var(--muted)";
              return (
                <li key={s.id} className="meeting-participant">
                  <span
                    className="meeting-avatar sm"
                    aria-hidden
                    style={{
                      // Neutral fill + colored ring/initial (see transcript
                      // turn head) so the initial keeps full contrast.
                      color: swatch,
                      background: "var(--card-soft)",
                      border: "1.5px solid",
                      borderColor: swatch,
                    }}
                  >
                    {name.slice(0, 1)}
                  </span>
                  {editing ? (
                    <>
                      <input
                        ref={inputRef}
                        className="meeting-participant-input"
                        type="text"
                        value={draft}
                        placeholder={s.label}
                        disabled={saving}
                        onChange={(e) => setDraft(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === "Enter") void commit(s.id);
                          else if (e.key === "Escape") setEditingId(null);
                        }}
                      />
                      <button
                        type="button"
                        className="btn small"
                        disabled={saving}
                        onClick={() => void commit(s.id)}
                      >
                        {saving ? "…" : "保存"}
                      </button>
                    </>
                  ) : (
                    <>
                      <button
                        type="button"
                        className="meeting-participant-name meeting-participant-edit"
                        title="点击设置真实姓名"
                        onClick={() => beginEdit(s)}
                      >
                        {name}
                      </button>
                      {confirmed ? (
                        <span className="meeting-confirmed">已确认</span>
                      ) : (
                        <span className="meeting-unconfirmed">未确认</span>
                      )}
                      {confirmed && enrolledNames.has(name) ? (
                        <span
                          className="meeting-voiceprint-badge"
                          title="此人已注册声纹，新会议会自动识别"
                        >
                          已注册声纹
                        </span>
                      ) : confirmed && voiceprints[s.id] ? (
                        <button
                          type="button"
                          className="btn small meeting-enroll-btn"
                          title="注册此人的声纹，之后的会议将自动识别（仅保存在本机）"
                          disabled={enrollingId === s.id}
                          onClick={() => void enroll(s)}
                        >
                          {enrollingId === s.id ? "…" : "注册声纹"}
                        </button>
                      ) : null}
                    </>
                  )}
                </li>
              );
            })}
          </ul>
        )}
      </section>
      {enrolled.length > 0 && (
        <section className="meeting-side-sec">
          <button
            type="button"
            className="btn small"
            disabled={reidentifying}
            title="用当前声纹库重新识别未命名的说话人（不会改动你手动标注的名字）"
            onClick={() => void reidentify()}
          >
            {reidentifying ? "识别中…" : "按声纹库重新识别"}
          </button>
          {reidMsg && <p className="meeting-reid-msg muted">{reidMsg}</p>}
        </section>
      )}
      {enrolled.length > 0 && (
        <section className="meeting-side-sec">
          <button
            type="button"
            className="meeting-index-title meeting-voiceprint-toggle"
            aria-expanded={libraryOpen}
            onClick={() => setLibraryOpen((open) => !open)}
          >
            声纹库（{enrolled.length}）{libraryOpen ? "▾" : "▸"}
          </button>
          {libraryOpen && (
            <ul className="meeting-voiceprint-list">
              {enrolled.map((identity) => (
                <li key={identity.id} className="meeting-voiceprint-item">
                  <span className="meeting-voiceprint-name">
                    {identity.name}
                    {selfIdentityId === identity.id && (
                      <span
                        className="meeting-voiceprint-self"
                        title="这是你自己：实时字幕与识别结果将显示为「我」"
                      >
                        我
                      </span>
                    )}
                  </span>
                  <button
                    type="button"
                    className="btn small"
                    title={
                      selfIdentityId === identity.id
                        ? "取消「这是我」标记"
                        : "把这个声纹标记为你自己，识别到时显示「我」"
                    }
                    onClick={() => void toggleSelf(identity.id)}
                  >
                    {selfIdentityId === identity.id ? "取消我" : "这是我"}
                  </button>
                  <button
                    type="button"
                    className="btn small"
                    title="删除此声纹（已识别的会议不受影响，之后的会议不再自动识别）"
                    onClick={() => void removeEnrolled(identity.id)}
                  >
                    删除
                  </button>
                </li>
              ))}
            </ul>
          )}
        </section>
      )}
      <section className="meeting-side-sec">
        <h4 className="meeting-index-title">会议信息</h4>
        <dl className="meeting-info">
          <dt>时长</dt>
          <dd>{formatDuration(detail.meeting.duration_seconds)}</dd>
          <dt>日期</dt>
          <dd>{formatFullDate(detail.meeting.created_at)}</dd>
          <dt>来源</dt>
          <dd>本地麦克风</dd>
        </dl>
      </section>
    </div>
  );
}

/** On-demand full minutes reading view (opened from "查看完整纪要"). Source
 * chips still jump into the transcript behind it, closing the overlay first. */
function MinutesFullModal({
  minutes,
  originLabel,
  localRecap,
  onJump,
  onClose,
}: {
  minutes: Minutes;
  originLabel: string | null;
  localRecap: boolean;
  onJump: (src: SourceRef) => void;
  onClose: () => void;
}) {
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  return (
    <div
      className="meeting-modal-overlay"
      role="presentation"
      onClick={onClose}
    >
      <div
        className="card meeting-modal"
        role="dialog"
        aria-modal="true"
        aria-label="完整纪要"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="meeting-modal-head">
          <h3 className="meeting-modal-title">完整纪要</h3>
          <button
            type="button"
            className="icon-btn meeting-modal-close"
            onClick={onClose}
            aria-label="关闭"
            title="关闭"
          >
            ×
          </button>
        </div>
        <div className="meeting-modal-body">
          {originLabel && (
            <p className="muted-text meeting-draft-label">{originLabel}</p>
          )}
          {minutes.one_liner.trim() && (
            <section className="meeting-sec">
              <p className="meeting-oneliner">{minutes.one_liner}</p>
            </section>
          )}

          {minutes.decisions.length > 0 && (
            <section className="meeting-sec">
              <h3 className="meeting-sec-title">决策</h3>
              <ul className="meeting-itemlist">
                {minutes.decisions.map((d, i) => (
                  <li key={i} className="meeting-item">
                    <span className="meeting-item-text">{d.text}</span>
                    <SourceChip source={d.source} onJump={onJump} />
                  </li>
                ))}
              </ul>
            </section>
          )}

          {minutes.action_items.length > 0 && (
            <section className="meeting-sec">
              <h3 className="meeting-sec-title">行动项</h3>
              <ul className="meeting-itemlist">
                {minutes.action_items.map((a, i) => (
                  <li key={i} className="meeting-item">
                    <div className="meeting-item-body">
                      <span className="meeting-item-text">{a.text}</span>
                      {!localRecap && <ActionMeta item={a} />}
                    </div>
                    <SourceChip source={a.source} onJump={onJump} />
                  </li>
                ))}
              </ul>
            </section>
          )}

          {minutes.discussion.length > 0 && (
            <section className="meeting-sec">
              <h3 className="meeting-sec-title">
                {localRecap ? "原文摘录" : "关键讨论"}
              </h3>
              <ul className="meeting-itemlist">
                {minutes.discussion.map((d, i) => (
                  <li key={i} className="meeting-item">
                    <span className="meeting-item-text">{d.topic}</span>
                    <SourceChip source={d.source} onJump={onJump} />
                  </li>
                ))}
              </ul>
            </section>
          )}

          {minutes.open_questions.length > 0 && (
            <section className="meeting-sec">
              <h3 className="meeting-sec-title">未决问题</h3>
              <ul className="meeting-itemlist">
                {minutes.open_questions.map((q, i) => (
                  <li key={i} className="meeting-item">
                    <span className="meeting-item-text">{q.text}</span>
                    <SourceChip source={q.source} onJump={onJump} />
                  </li>
                ))}
              </ul>
            </section>
          )}
        </div>
      </div>
    </div>
  );
}

function minutesEmpty(m: Minutes): boolean {
  return (
    m.one_liner.trim() === "" &&
    m.decisions.length === 0 &&
    m.action_items.length === 0 &&
    m.discussion.length === 0 &&
    m.open_questions.length === 0
  );
}

function ActionMeta({ item }: { item: ActionItem }) {
  return <span className="meeting-item-sub muted-text">{actionSub(item)}</span>;
}

// ---- transcript view (segment-level: seek + highlight + inline edit) -----
// Consecutive same-speaker segments merge into one turn (one avatar/timestamp),
// but each segment stays its own row so it can be clicked to seek the audio,
// highlighted while it plays, and edited in place. The minutes index still
// scrolls here via `jump`.

type Turn = {
  speakerId: string | null;
  segments: TranscriptSegment[];
};

function buildTurns(segments: TranscriptSegment[]): Turn[] {
  const turns: Turn[] = [];
  for (const seg of segments) {
    const sid = seg.speaker_id ?? null;
    const last = turns[turns.length - 1];
    // Only merge consecutive segments that share the *same known* speaker.
    // Unattributed segments (no speaker id) each stand alone — merging them
    // would wrongly collapse distinct unknown speakers into one turn.
    if (last && sid !== null && last.speakerId === sid) {
      last.segments.push(seg);
    } else {
      turns.push({ speakerId: sid, segments: [seg] });
    }
  }
  return turns;
}

/** Grow a textarea to fit its content so an edited sentence is fully visible. */
function autosizeTextarea(el: HTMLTextAreaElement) {
  el.style.height = "auto";
  el.style.height = `${el.scrollHeight}px`;
}

/** One transcript sentence: click the text to seek the audio, click ✎ to edit
 * the words in place. Owns its own edit state so a keyed re-render (e.g. the
 * playback highlight ticking) never drops an in-progress edit.
 *
 * Wrapped in `memo`: the playhead ticks ~4×/s during playback, but only the two
 * rows whose `active` flips (leaving one sentence, entering the next) actually
 * change props — every other row (and its edit state) is skipped. The callback
 * props are stable (`useCallback`), and `segment` keeps its identity unless its
 * own text was edited, so the memo comparison is cheap and correct. */
const SegmentRow = memo(function SegmentRow({
  segment,
  playable,
  active,
  flash,
  onSeek,
  onEdited,
  onError,
  registerRef,
}: {
  segment: TranscriptSegment;
  playable: boolean;
  active: boolean;
  flash: boolean;
  onSeek: (seconds: number) => void;
  onEdited: (segmentId: string, text: string) => void;
  onError: (e: string | null) => void;
  registerRef: (segmentId: string, el: HTMLElement | null) => void;
}) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(segment.text);
  const [saving, setSaving] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);

  const begin = useCallback(() => {
    setDraft(segment.text);
    setEditing(true);
  }, [segment.text]);

  useEffect(() => {
    if (!editing) return;
    const el = textareaRef.current;
    if (!el) return;
    el.focus();
    el.setSelectionRange(el.value.length, el.value.length);
    autosizeTextarea(el);
  }, [editing]);

  const commit = useCallback(async () => {
    if (saving) return;
    const next = draft.trim();
    // Refuse an empty save: a blank sentence would persist as "", render as a
    // ~0-height row whose hover-only ✎ is unreachable, and be effectively
    // unrecoverable. A transcript sentence should never be empty, so treat a
    // cleared line as a cancel — restore the original text and leave edit mode.
    if (next === "") {
      setDraft(segment.text);
      setEditing(false);
      return;
    }
    // Nothing changed → just leave edit mode without a round trip.
    if (next === segment.text.trim()) {
      setEditing(false);
      return;
    }
    setSaving(true);
    onError(null);
    try {
      await api.editMeetingSegment(segment.id, next);
      onEdited(segment.id, next);
      setEditing(false);
    } catch (e) {
      onError(String(e));
    } finally {
      setSaving(false);
    }
  }, [draft, saving, segment.id, segment.text, onEdited, onError]);

  const cancel = useCallback(() => {
    setDraft(segment.text);
    setEditing(false);
  }, [segment.text]);

  if (editing) {
    return (
      <div
        className="meeting-seg editing"
        ref={(el) => registerRef(segment.id, el)}
      >
        <textarea
          ref={textareaRef}
          className="meeting-seg-edit"
          value={draft}
          disabled={saving}
          onChange={(e) => {
            setDraft(e.currentTarget.value);
            autosizeTextarea(e.currentTarget);
          }}
          // Blur saves (per spec). Cancel/Save buttons preventDefault on
          // mousedown so they don't blur-save before their click runs.
          onBlur={() => void commit()}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              cancel();
            } else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
              e.preventDefault();
              void commit();
            }
          }}
        />
        <div className="meeting-seg-actions">
          <button
            type="button"
            className="btn small"
            disabled={saving}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => void commit()}
          >
            保存
          </button>
          <button
            type="button"
            className="btn ghost small"
            disabled={saving}
            onMouseDown={(e) => e.preventDefault()}
            onClick={cancel}
          >
            取消
          </button>
        </div>
      </div>
    );
  }

  const cls = `meeting-seg${active ? " active" : ""}${flash ? " flash" : ""}`;
  return (
    <div className={cls} ref={(el) => registerRef(segment.id, el)}>
      {playable ? (
        <button
          type="button"
          className="meeting-seg-text seekable"
          title="跳到此处播放"
          onClick={() => onSeek(segment.start_seconds)}
        >
          {segment.text}
        </button>
      ) : (
        <span className="meeting-seg-text">{segment.text}</span>
      )}
      <button
        type="button"
        className="meeting-seg-edit-btn"
        title="编辑这句"
        aria-label="编辑这句"
        onClick={begin}
      >
        ✎
      </button>
    </div>
  );
});

function TranscriptView({
  detail,
  jump,
  currentTime,
  playable,
  progress,
  onSeek,
  onSegmentEdited,
  onError,
  onRetry,
  retrying,
}: {
  detail: MeetingDetail;
  jump: { seconds: number; token: number } | null;
  /** Current audio playhead (seconds) used to highlight the playing sentence. */
  currentTime: number;
  /** Whether an audio player is available (ready meeting with a recording). */
  playable: boolean;
  /** Latest offline-processing progress for this meeting, when in progress. */
  progress: ProcessingProgress | null;
  onSeek: (seconds: number) => void;
  onSegmentEdited: (segmentId: string, text: string) => void;
  onError: (e: string | null) => void;
  /** Rerun the offline pipeline (failed-meeting retry); see [FailureNote]. */
  onRetry?: () => void;
  retrying?: boolean;
}) {
  const turns = useMemo(() => buildTurns(detail.segments), [detail.segments]);
  const speakerById = useMemo(() => {
    const map = new Map<string, Speaker>();
    for (const s of detail.speakers) map.set(s.id, s);
    return map;
  }, [detail.speakers]);
  // Per-speaker colors, keyed by the same display the turn head shows (real name
  // when confirmed, else the engine cluster label). Built from the canonical
  // speaker list so the transcript and the participant list agree exactly.
  const speakerColors = useMemo(
    () => buildSpeakerColorMap(detail.speakers.map((s) => speakerDisplay(s).name)),
    [detail.speakers],
  );

  // Per-segment DOM refs, so a minutes-index jump can scroll to the right line.
  const segRefs = useRef<Map<string, HTMLElement>>(new Map());
  const registerRef = useCallback((id: string, el: HTMLElement | null) => {
    if (el) segRefs.current.set(id, el);
    else segRefs.current.delete(id);
  }, []);
  const [flashSegId, setFlashSegId] = useState<string | null>(null);

  // The sentence the playhead is currently inside (start ≤ t < end). Linear
  // scan is fine for a meeting's segment count and keeps the mapping obvious.
  const activeSegId = useMemo(() => {
    if (!playable) return null;
    for (const s of detail.segments) {
      if (currentTime >= s.start_seconds && currentTime < s.end_seconds) {
        return s.id;
      }
    }
    return null;
  }, [detail.segments, currentTime, playable]);

  // Scroll to (and briefly flash) the segment covering the requested seconds
  // when a jump arrives from the minutes index.
  useEffect(() => {
    if (!jump) return;
    const segs = detail.segments;
    let target = segs.find(
      (s) => jump.seconds >= s.start_seconds && jump.seconds < s.end_seconds,
    );
    if (!target) {
      // Fall back to the last segment that starts at/before the target.
      let best: TranscriptSegment | undefined;
      for (const s of segs) {
        if (s.start_seconds <= jump.seconds) best = s;
      }
      target = best;
    }
    if (!target) return;
    segRefs.current.get(target.id)?.scrollIntoView({
      behavior: "smooth",
      block: "center",
    });
    setFlashSegId(target.id);
    const t = window.setTimeout(() => setFlashSegId(null), 1600);
    return () => window.clearTimeout(t);
  }, [jump, detail.segments]);

  if (turns.length === 0) {
    return (
      <div className="card meeting-empty">
        <StatusNote
          detail={detail}
          kind="transcript"
          progress={progress}
          onRetry={onRetry}
          retrying={retrying}
        />
      </div>
    );
  }

  return (
    <div className="card meeting-transcript">
      <p className="muted-text meeting-transcript-note">
        {playable
          ? "逐字稿（按说话轮次分段）。点句子跳到对应录音位置，点 ✎ 修改文字。"
          : "逐字稿（按说话轮次分段）。点 ✎ 修改文字。"}
      </p>
      <ul className="meeting-turns">
        {turns.map((turn) => {
          const speaker = turn.speakerId
            ? speakerById.get(turn.speakerId)
            : null;
          const { name, confirmed } = speakerDisplay(speaker);
          const head = turn.segments[0];
          // Color the head by the speaker; an unattributed turn (no speaker)
          // stays neutral gray. Name text still carries the identity, so color
          // is only a secondary, at-a-glance cue.
          const spkColor = colorForSpeaker(
            speakerColors,
            speaker ? name : null,
          );
          const swatch = spkColor ?? "var(--muted)";
          return (
            <li
              key={head.id}
              className="meeting-turn"
              style={{ borderLeftColor: swatch }}
            >
              <div className="meeting-turn-head">
                <span
                  className="meeting-avatar sm"
                  aria-hidden
                  style={{
                    // Neutral fill + colored ring/initial: the initial keeps
                    // full contrast against a near-card background instead of
                    // sitting on a same-hue tint.
                    color: swatch,
                    background: "var(--card-soft)",
                    border: "1.5px solid",
                    borderColor: swatch,
                  }}
                >
                  {name.slice(0, 1)}
                </span>
                <span className="meeting-turn-name" style={{ color: swatch }}>
                  {name}
                </span>
                {head.channel === "system" && (
                  <span
                    className="meeting-channel-system"
                    title="来自系统音频（远端参会者）"
                  >
                    对方
                  </span>
                )}
                {!confirmed && (
                  <span className="meeting-unconfirmed">未确认</span>
                )}
                <span className="meeting-turn-time">
                  {formatClock(head.start_seconds)}
                </span>
              </div>
              <div className="meeting-turn-body">
                {turn.segments.map((seg) => (
                  <SegmentRow
                    key={seg.id}
                    segment={seg}
                    playable={playable}
                    active={activeSegId === seg.id}
                    flash={flashSegId === seg.id}
                    onSeek={onSeek}
                    onEdited={onSegmentEdited}
                    onError={onError}
                    registerRef={registerRef}
                  />
                ))}
              </div>
            </li>
          );
        })}
      </ul>
    </div>
  );
}

/** Bottom playback bar for the review page: play/pause, scrubber, current /
 * total time. Owns the single shared <audio>; its `onTime` lifts the playhead
 * up to the detail view so the transcript can highlight the playing sentence.
 * The WAV loads over Tauri's asset protocol, so scrubbing is a real range seek
 * rather than a full download. */
function MeetingAudioBar({
  src,
  audioRef,
  currentTime,
  onTime,
  durationHint,
  onError,
}: {
  src: string;
  audioRef: MutableRefObject<HTMLAudioElement | null>;
  currentTime: number;
  onTime: (seconds: number) => void;
  durationHint: number | null;
  onError: (e: string | null) => void;
}) {
  const [duration, setDuration] = useState(durationHint ?? 0);
  const [playing, setPlaying] = useState(false);

  const total = duration > 0 ? duration : durationHint ?? 0;

  const toggle = useCallback(() => {
    const a = audioRef.current;
    if (!a) return;
    if (a.paused) void a.play().catch(() => {});
    else a.pause();
  }, [audioRef]);

  return (
    <div className="meeting-audiobar">
      <audio
        ref={audioRef}
        src={src}
        preload="metadata"
        onLoadedMetadata={(e) => {
          const d = e.currentTarget.duration;
          if (Number.isFinite(d) && d > 0) setDuration(d);
        }}
        onTimeUpdate={(e) => onTime(e.currentTarget.currentTime)}
        onPlay={() => setPlaying(true)}
        onPause={() => setPlaying(false)}
        onEnded={() => setPlaying(false)}
        // The asset: URL can fail silently (scope/ACL reject, missing/renamed
        // WAV) — surface it so the bar isn't a dead control that swallows the
        // reason. `toggle`/`seekTo` also swallow play() rejections by design;
        // this is the one visible signal.
        onError={() => {
          setPlaying(false);
          onError("无法加载会议录音，音频可能缺失或无法访问。");
        }}
      />
      <button
        type="button"
        className="btn small meeting-audio-toggle"
        onClick={toggle}
      >
        {playing ? "暂停" : "播放"}
      </button>
      <span className="meeting-audio-time">{formatClock(currentTime)}</span>
      <input
        type="range"
        className="meeting-audio-scrub"
        min={0}
        max={total || 0}
        step={0.1}
        value={Math.min(currentTime, total || 0)}
        aria-label="播放进度"
        onChange={(e) => {
          const t = Number(e.currentTarget.value);
          onTime(t);
          const a = audioRef.current;
          if (a) a.currentTime = t;
        }}
      />
      <span className="meeting-audio-time">{formatClock(total)}</span>
    </div>
  );
}

function RecordingParts({ meeting, open, onError, canLeave }: {
  canLeave: () => boolean;
  meeting: Meeting;
  open: (id: string) => void;
  onError: (message: string) => void;
}) {
  const [parts, setParts] = useState<Meeting[]>([]);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    let active = true;
    let timer: number | undefined;
    function refreshParts() { void api.recordingParts(meeting.id).then(rows => {
      if (!active) return;
      setParts(rows);
      if (rows.some(p => p.id !== meeting.id && !["ready","failed"].includes(p.status))) {
        timer = window.setTimeout(refreshParts, 2500);
      }
    }).catch(error => { if (active) onError(String(error)); });
    }
    refreshParts();
    return () => { active = false; window.clearTimeout(timer); };
  }, [meeting.id, meeting.status, onError]);
  const canContinue = parts[0]?.status === "ready" &&
    parts.every(part => part.status === "ready" || part.status === "failed");
  if (!canContinue && parts.length < 2) return null;
  return (
    <nav aria-label="录音分段" style={{ display: "flex", gap: 8, overflowX: "auto", flexShrink: 0, padding: "4px 16px", alignItems: "center", whiteSpace: "nowrap" }}>
      {parts.map((part, i) => {
        const previous = parts[i - 1];
        const gap = previous?.duration_seconds == null ? null :
          Math.max(0, (Date.parse(part.created_at) - Date.parse(previous.created_at)) / 1000 - previous.duration_seconds);
        return <span key={part.id}>
          {previous && <span className="muted-text">{gap === null ? "间隔未知" : "间隔约 " + formatDuration(gap)} · </span>}
          <button type="button" className="btn ghost small" disabled={part.id === meeting.id || busy}
            aria-current={part.id === meeting.id} onClick={() => canLeave() && open(part.id)}>
            第 {i + 1} 段 · {formatDuration(part.duration_seconds)}
            {part.status !== "ready" && <StatusBadge status={part.status} />}
          </button>
        </span>;
      })}
      {canContinue && <button type="button" className="btn small" disabled={busy}
        onClick={async () => {
          if (!canLeave()) return;
          setBusy(true);
          try { open(await api.continueMeeting(meeting.id)); }
          catch (error) { onError(String(error)); setBusy(false); }
        }}>继续录音</button>}
    </nav>
  );
}
