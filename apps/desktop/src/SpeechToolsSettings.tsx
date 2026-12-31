export type SpeechTools = {
  scenes: { scope: string; terms: string; cleanup: string }[];
  snippets: { trigger: string; body: string }[];
  localReview: boolean;
};

export const emptyTools: SpeechTools = { scenes: [], snippets: [], localReview: false };

export function SpeechToolsSettings({
  value,
  change,
  busy,
}: {
  value: SpeechTools;
  change: (value: SpeechTools) => void;
  busy: boolean;
}) {
  const { scenes, snippets } = value;
  return (
    <div className="speech-tools">
      <details>
        <summary>场景词库（{scenes.length}）</summary>
        <p className="muted-text">
          应用名或包名匹配后，优先把这些词发送给识别服务。@域名仅精确匹配，需允许使用上下文且能获取域名，用于增量模式的最终校对。规则本身不会作为热词发送。
        </p>
        {scenes.map((scene, i) => {
          const update = (patch: Partial<typeof scene>) =>
            change({ ...value, scenes: scenes.map((s, j) => (j === i ? { ...s, ...patch } : s)) });
          return (
            <fieldset key={i} disabled={busy}>
              <legend>场景 {i + 1}</legend>
              <input
                className="input"
                aria-label="应用或域名"
                placeholder="应用名、包名或 @docs.example.com"
                value={scene.scope}
                onChange={(e) => update({ scope: e.target.value })}
              />
              <textarea
                className="textarea"
                rows={2}
                aria-label="优先热词"
                placeholder="优先热词，用逗号隔开，最多 30 个"
                value={scene.terms}
                onChange={(e) => update({ terms: e.target.value })}
              />
              <div className="actions">
                <select
                  aria-label="场景整理强度"
                  value={scene.cleanup}
                  onChange={(e) => update({ cleanup: e.target.value })}
                >
                  <option value="">沿用整理强度</option>
                  <option value="none">不整理</option>
                  <option value="light">轻度</option>
                  <option value="medium">中度</option>
                  <option value="strong">强度整理</option>
                </select>
                <button
                  type="button"
                  className="linkish"
                  onClick={() => change({ ...value, scenes: scenes.filter((_, j) => i !== j) })}
                >
                  移除场景
                </button>
              </div>
            </fieldset>
          );
        })}
        <button
          type="button"
          className="btn small ghost"
          disabled={busy || scenes.length >= 100}
          onClick={() => change({ ...value, scenes: [...scenes, { scope: "", terms: "", cleanup: "" }] })}
        >
          添加场景
        </button>
      </details>
      <details>
        <summary>语音模板（{snippets.length}）</summary>
        <p className="muted-text">
          普通听写时单独说出口令，按原样插入模板。忽略末尾句号、问号和感叹号。正文保存在本机设置中，展开结果按听写历史设置保存，请勿填写密码。
        </p>
        {snippets.map((item, i) => {
          const update = (patch: Partial<typeof item>) =>
            change({ ...value, snippets: snippets.map((s, j) => (j === i ? { ...s, ...patch } : s)) });
          return (
            <fieldset key={i} disabled={busy}>
              <legend>模板 {i + 1}</legend>
              <input
                className="input"
                aria-label="语音口令"
                placeholder="例如，插入周报格式"
                value={item.trigger}
                onChange={(e) => update({ trigger: e.target.value })}
              />
              <textarea
                className="textarea"
                rows={4}
                aria-label="模板正文"
                placeholder="要原样插入的文字"
                value={item.body}
                onChange={(e) => update({ body: e.target.value })}
              />
              <button
                type="button"
                className="linkish"
                onClick={() => change({ ...value, snippets: snippets.filter((_, j) => i !== j) })}
              >
                移除模板
              </button>
            </fieldset>
          );
        })}
        <button
          type="button"
          className="btn small ghost"
          disabled={busy || snippets.length >= 100}
          onClick={() => change({ ...value, snippets: [...snippets, { trigger: "", body: "" }] })}
        >
          添加模板
        </button>
      </details>
      <label>
        <input
          type="checkbox"
          disabled={busy}
          checked={value.localReview}
          onChange={(e) => change({ ...value, localReview: e.target.checked })}
        />{" "}
        本机复听疑似错词
      </label>
      <p className="muted-text">
        实时听写命中一条已确认的替换规则时，用已安装的 SenseVoice 或 Whisper 复听对应短句。最长等待 800
        毫秒，不会发送给其他云服务。耗时和是否采纳可在性能页查看。
      </p>
    </div>
  );
}
