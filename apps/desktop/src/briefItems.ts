import type { MeetingDetail, Minutes } from "./types.ts";
import { pickMinutesRow } from "./meetingDraft.ts";

export function briefItems(detail: MeetingDetail) {
  const picked = pickMinutesRow(detail.summaries);
  if (!picked) return [];
  try {
    const doc: Minutes = JSON.parse(picked.content);
    const rows = [
      ...(doc.decisions ?? []).map((i) => ({ ...i, label: "已决定" })),
      ...(doc.open_questions ?? []).map((i) => ({ ...i, label: "待确认" })),
      ...(doc.action_items ?? []).map((i) => ({ ...i, label: "进展未知" })),
    ];
    return rows
      .flatMap((item) => {
        const at = item.source?.start;
        if (at == null || !Number.isFinite(at) || at < 0 || !item.text)
          return [];
        const segment = detail.segments.find(s=>s.start_seconds===at && s.text.trim()) ?? detail.segments.find(
          (s) => s.start_seconds <= at && s.end_seconds > at && s.text.trim(),
        );
        if (!segment) return [];
        return [
          {
            id: detail.meeting.id,
            at,
            label: item.label,
            text: item.text,
            quote: segment.text,
          },
        ];
      })
      .slice(0, 6);
  } catch {
    return [];
  }
}
