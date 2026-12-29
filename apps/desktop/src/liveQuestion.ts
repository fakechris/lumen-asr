type Line = {
  meetingId: string;
  segmentId: string;
  startSeconds: number;
  endSeconds?: number;
  text: string;
  isFinal: boolean;
};

export function snapshot<T extends Line>(
  lines: T[],
  id: string,
  now: number,
  recent: boolean,
) {
  const start = recent ? Math.max(0, now - 300) : 0;
  return lines.filter(
    (l) =>
      l.meetingId === id &&
      l.isFinal &&
      l.text.trim() &&
      l.startSeconds >= start &&
      (l.endSeconds ?? l.startSeconds) <= now,
  );
}

export type Claim = { source: number; text: string; suggestion?: boolean };

export function validatedClaims(raw: string, count: number): Claim[] {
  try {
    const items = JSON.parse(raw.replace(/^```(?:json)?\s*|\s*```$/g, ""));
    if (!Array.isArray(items)) return [];
    return items.filter(
      (c) =>
        c &&
        Number.isInteger(c.source) &&
        c.source >= 0 &&
        c.source < count &&
        (c.suggestion === undefined || typeof c.suggestion === "boolean") &&
        typeof c.text === "string" &&
        c.text.trim(),
    );
  } catch {
    return [];
  }
}
