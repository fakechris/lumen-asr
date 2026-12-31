const FALLBACK_REASON_LABELS: Record<string, string> = {
  tail_timeout: "末段校对超时，已保留前文校对和末段原文",
  timeout: "AI 服务响应超时",
  http: "AI 服务网络请求失败",
  authentication: "AI 服务鉴权失败",
  rate_limited: "AI 服务请求过于频繁",
  provider_client_error: "AI 服务拒绝了请求",
  provider_server_error: "AI 服务暂时不可用",
  provider_rejected: "AI 服务未返回可用结果",
  malformed_response: "AI 服务返回格式异常",
  empty_output: "AI 服务返回了空结果",
  empty_after_sanitization: "修订结果清理后为空",
  output_truncated: "修订结果超出长度上限被截断",
  context_protected_token_mismatch: "数字或编号保护检查未通过",
  context_safety_marker_mismatch: "关键动作或否定含义检查未通过",
  context_unicode_separator: "修订结果包含不安全换行符",
  context_empty_mismatch: "修订结果意外变为空文本",
  context_content_too_long: "修订文本超出安全长度",
  context_excessive_growth: "修订新增内容过多",
  context_excessive_shrink: "修订删减内容过多",
  context_low_overlap: "修订与原转写重合度过低",
  context_excessive_edit_distance: "修订改动幅度过大",
  context_integrity_rejected: "修订内容安全检查未通过",
  output_expanded: "AI 输出超出原始文本范围（可能回答了问题而非整理）",
  output_foreign: "AI 输出包含原文中不存在的概念（可能产生幻觉）",
  output_shrunk: "AI 修订删减过多（低于原文 1/3，可能错误执行了指令）",
  quoted_payload: "AI 输出包含原文中不存在的引号内容",
  build_failed: "AI 修订器启动失败",
  model_not_applied: "AI 修订未能应用",
  other: "AI 修订发生未知错误",
};

export function correctorFallbackReasonLabel(reason?: string | null): string {
  if (!reason) return FALLBACK_REASON_LABELS.model_not_applied;
  if (reason.startsWith("tail_") && reason !== "tail_timeout") {
    const detail = FALLBACK_REASON_LABELS[reason.slice(5).replace(/-/g, "_")] || "校对未应用";
    return `末段${detail}，已保留前文校对和末段原文`;
  }
  return FALLBACK_REASON_LABELS[reason.replace(/-/g, "_")] || `AI 修订回退（${reason}）`;
}

export function correctorFallbackNotice(reason?: string | null): string {
  if (reason?.startsWith("tail_")) return correctorFallbackReasonLabel(reason);
  return `识别完成，校对未应用：${correctorFallbackReasonLabel(reason)}`;
}

const PROVIDER_FAILURES = new Set([
  "timeout",
  "http",
  "authentication",
  "rate_limited",
  "provider_client_error",
  "provider_server_error",
  "provider_rejected",
  "malformed_response",
]);

/** History copy. Provider failures did call the model; integrity failures did not call it again. */
export function correctorFallbackKeptText(reason?: string | null): string {
  const label = correctorFallbackReasonLabel(reason);
  if (reason?.startsWith("tail_")) return label;
  if (reason && PROVIDER_FAILURES.has(reason)) {
    return `${label}。已保留识别文本。`;
  }
  return `${label}。已保留基础整理文本，且没有再次调用大模型。`;
}

export function dictationDoneNotice(opts: {
  fallbackReason?: string | null;
  insertNotice?: string | null;
}): string | null {
  const insert = opts.insertNotice?.trim() ?? "";
  const fallback = opts.fallbackReason
    ? correctorFallbackNotice(opts.fallbackReason)
    : "";
  if (insert.startsWith("已复制")) {
    return fallback ? `${insert} · ${fallback}` : insert;
  }
  const parts: string[] = [];
  if (fallback) parts.push(fallback);
  if (insert) parts.push(insert);
  return parts.length > 0 ? parts.join(" ") : null;
}

/** Shown when a paste verifiably did not land and the text stayed on the clipboard. */
export const PASTE_NOT_LANDED_NOTICE = "未能插入，已复制到剪贴板";

/** Floating overlay copy confirmation. Longer insert help stays on the capsule. */
export function copyToastLabel(insertNotice?: string | null): string | null {
  if (!insertNotice?.includes("已复制")) return null;
  // A failed insert must not read like a successful copy-only result.
  if (insertNotice.startsWith(PASTE_NOT_LANDED_NOTICE)) return PASTE_NOT_LANDED_NOTICE;
  return "已复制";
}

/** History label for the engine that actually produced the transcript. */
export function formatAsrEngineLabel(engine?: string | null): string {
  if (!engine) return "";
  const sep = engine.indexOf("→");
  if (sep < 0) return engine;
  return `${engine.slice(sep + 1)}（在线超时，改用本地）`;
}

// A plain copy confirmation can be intentional. Keep only a session ID for
// recoverable failures, never a second copy of the transcript.
export function recoverySessionId(id?: string, notice?: string | null): string | null {
  if (!id || !notice) return null;
  return notice.startsWith(PASTE_NOT_LANDED_NOTICE) ||
    notice.includes("无法写入剪贴板") ||
    notice.includes("复制到剪贴板也失败了") ||
    notice.startsWith("未插入文字") ||
    notice.startsWith("开始听写时未识别到输入目标") ||
    notice.startsWith("无法确认当前输入目标") ||
    notice.startsWith("目标应用已切换") ||
    notice.startsWith("已复制 · 目标窗口可能以管理员运行")
    ? id
    : null;
}
