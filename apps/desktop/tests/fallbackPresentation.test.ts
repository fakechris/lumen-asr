import assert from "node:assert/strict";
import test from "node:test";

import {
  copyToastLabel,
  recoverySessionId,
  correctorFallbackKeptText,
  correctorFallbackNotice,
  correctorFallbackReasonLabel,
  dictationDoneNotice,
  formatAsrEngineLabel,
  PASTE_NOT_LANDED_NOTICE,
} from "../src/fallbackPresentation.ts";

test("explains granular context-integrity fallback reasons", () => {
  assert.equal(
    correctorFallbackReasonLabel("context_protected_token_mismatch"),
    "数字或编号保护检查未通过",
  );
  assert.equal(
    correctorFallbackReasonLabel("context_safety_marker_mismatch"),
    "关键动作或否定含义检查未通过",
  );
});

test("provider failures do not claim the model was skipped", () => {
  assert.equal(
    correctorFallbackKeptText("provider_client_error"),
    "AI 服务拒绝了请求。已保留识别文本。",
  );
  assert.equal(
    correctorFallbackKeptText("output_expanded"),
    "AI 输出超出原始文本范围（可能回答了问题而非整理）。已保留基础整理文本，且没有再次调用大模型。",
  );
});

test("explains a truncated revision", () => {
  assert.equal(
    correctorFallbackNotice("output_truncated"),
    "识别完成，校对未应用：修订结果超出长度上限被截断",
  );
});

test("fallback notice says that the model revision was not used", () => {
  assert.equal(
    correctorFallbackNotice("timeout"),
    "识别完成，校对未应用：AI 服务响应超时",
  );
});

test("done notice keeps insert failure separate from ASR failure", () => {
  assert.equal(dictationDoneNotice({}), null);
  assert.equal(dictationDoneNotice({ insertNotice: "已复制" }), "已复制");
  assert.equal(
    dictationDoneNotice({
      fallbackReason: "timeout",
      insertNotice: "已复制",
    }),
    "已复制 · 识别完成，校对未应用：AI 服务响应超时",
  );
  assert.equal(
    dictationDoneNotice({
      insertNotice: "未能插入，也无法写入剪贴板。请从历史记录复制结果。",
    }),
    "未能插入，也无法写入剪贴板。请从历史记录复制结果。",
  );
});

test("copy toast is the short confirmation, not the full insert help", () => {
  assert.equal(copyToastLabel(null), null);
  assert.equal(copyToastLabel("已复制"), "已复制");
  assert.equal(copyToastLabel("已复制 · 请开启辅助功能后可自动插入"), "已复制");
  assert.equal(copyToastLabel("未能插入，也无法写入剪贴板。请从历史记录复制结果。"), null);
});

test("a paste that did not land is not shown as a plain copy", () => {
  assert.equal(copyToastLabel(PASTE_NOT_LANDED_NOTICE), "未能插入，已复制到剪贴板");
  assert.equal(
    dictationDoneNotice({ insertNotice: PASTE_NOT_LANDED_NOTICE }),
    "未能插入，已复制到剪贴板",
  );
});

test("history labels the local engine when cloud ASR timed out", () => {
  assert.equal(formatAsrEngineLabel("sensevoice"), "sensevoice");
  assert.equal(
    formatAsrEngineLabel("openai_audio→sensevoice"),
    "sensevoice（在线超时，改用本地）",
  );
});

test("a slow tail preserves the checked prefix in both notices", () => {
  const message = "末段校对超时，已保留前文校对和末段原文";
  assert.equal(correctorFallbackNotice("tail_timeout"), message);
  assert.equal(correctorFallbackKeptText("tail_timeout"), message);
});

test("a rejected tail does not report the entire correction as lost", () => {
  const reason = "tail_context_protected_token_mismatch";
  assert.equal(correctorFallbackNotice(reason), "末段数字或编号保护检查未通过，已保留前文校对和末段原文");
  assert.equal(correctorFallbackKeptText(reason), correctorFallbackNotice(reason));
});

test("labels hyphenated rejection reasons from the backend", () => {
  for (const key of ["output-expanded", "output-foreign", "quoted-payload"]) {
    const detail = correctorFallbackReasonLabel(key.replace(/-/g, "_"));
    assert.equal(correctorFallbackReasonLabel(key), detail);
    assert.ok(correctorFallbackReasonLabel("tail_" + key).includes(detail));
  }
});

test("recovery links only a saved failed delivery, never an intentional copy or uncertain selection", () => {
  for (const notice of [
    "未插入文字，请检查输入框或剪贴板",
    "需要「辅助功能」权限才能插入到其他 App，并且复制到剪贴板也失败了。请先从历史记录复制结果，并到 系统设置 → 隐私与安全性 → 辅助功能 打开 Lumen（或 lumen-asr-desktop）后重试。",
    PASTE_NOT_LANDED_NOTICE,
    "目标应用已切换，已复制到剪贴板",
    "无法确认当前输入目标，已复制到剪贴板",
    "未能插入，也无法写入剪贴板。",
  ]) {
    assert.equal(recoverySessionId("a", notice), "a");
    assert.equal(recoverySessionId(undefined, notice), null);
  }
  for (const notice of [null, "已复制", "已发送改写，请检查选区", "未替换，请检查选区和校对设置"]) {
    assert.equal(recoverySessionId("a", notice), null);
  }
});
