//! Session-local cleanup. Only confirmed, matching sentence boundaries can
//! contribute a prefix. Pause previews are opt-in and checked against the final.
use crate::config::{AppConfig, VolcDictationMode};
use crate::context_capture::CorrectorContextProjection;
use crate::corrector_svc::{run_identity, run_with_turn, CorrectorRunIdentity, DictationTurn};
use lumen_core::performance::RevisionReuse;
use lumen_corrector::{CorrectOutcome, CorrectorFallbackReason};
use lumen_prompts::IntentSpec;
use lumen_store::{ContextStageUsage, PipelineStage};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const MAX_EARLY_REQUESTS: usize = 8;
const MAX_ADAPTIVE_REQUESTS: usize = 96;
const LONG_TURN_BYTES: usize = 512;
const SHORT_TAIL_BYTES: usize = 128;
const LONG_TURN_INTERVAL: Duration = Duration::from_secs(30);
const MAX_TURN_BYTES: usize = 8192;
pub(crate) const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;
const FINAL_BUDGET: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub text: String,
    pub preview: bool,
    pub released: bool,
    // Byte boundary of the latest server confirmation still present
    // verbatim in this preview. Never infer it from punctuation alone.
    pub confirmed_bytes: usize,
}

impl From<&str> for Snapshot {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            preview: false,
            released: false,
            confirmed_bytes: 0,
        }
    }
}

#[derive(Clone)]
struct Checked {
    source: String,
    answer: CorrectOutcome,
    // Only the most recent turn is sent as conversation history.
    turn_start: usize,
    output_start: usize,
}

#[derive(Clone, Default)]
struct Cache {
    confirmed: Option<Arc<Checked>>,
    // Only the direct parent of the last accepted turn. An explicit
    // correction can reopen that turn without rewriting the whole session.
    parent: Option<Arc<Checked>>,
    draft: Option<Arc<Checked>>,
    // Short alternatives may reappear in the final after a late ASR rewrite.
    // They may only satisfy exact matches, never supply a prefix.
    recent: Vec<Arc<Checked>>,
    // Wake finish even when this snapshot was coalesced or rejected.
    deferred: Option<Arc<str>>,
}

fn sentence_end(s: &str) -> bool {
    s.ends_with(['。', '！', '？', '!', '?']) || (s.ends_with('.') && !s.ends_with(".."))
}

fn repair_cue(text: &str) -> bool {
    let start: String = text
        .trim_start_matches(|c: char| c.is_whitespace() || "嗯啊呃，,。…".contains(c))
        .chars()
        .take(32)
        .collect::<String>()
        .to_lowercase();
    [
        "不对",
        "等一下",
        "取消刚才",
        "上一句",
        "前面说的",
        "刚才说的",
        "我改一下",
        "不是",
        "说错",
        "更正",
        "改成",
        "改为",
        "算了",
        "等等",
        "应该是",
        "我是说",
        "no,",
        "no ",
        "sorry",
        "actually",
        "i mean",
        "make it",
        "rather",
        "wait,",
    ]
    .iter()
    .any(|cue| start.starts_with(cue))
}

fn added_period(source: &str, text: &str) -> bool {
    !sentence_end(source)
        && text
            .strip_prefix(source)
            .is_some_and(|end| matches!(end, "。" | "."))
}

// Match only equivalent displays. Never adopt a digit from a preview.
// Restrict grouping to exact triples, and clocks to a valid 24-hour range.
fn same_number_format(source: &str, text: &str) -> bool {
    if source.len().max(text.len()) > 1024 || !source.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let target = text.strip_suffix('。').unwrap_or(text);
    let source = source.strip_suffix('。').unwrap_or(source);
    if source == target {
        return false;
    }
    let mut normalized = String::new();
    let mut rest = source;
    while let Some(offset) = rest.find(|c: char| c.is_ascii_digit()) {
        normalized.push_str(&rest[..offset]);
        rest = &rest[offset..];
        let size = rest.bytes().take_while(u8::is_ascii_digit).count();
        let (digits, suffix) = rest.split_at(size);
        normalized.push_str(digits);
        rest = suffix;
        if size <= 2 && digits.parse::<u8>().is_ok_and(|hour| hour < 24) {
            if let Some(after) = rest.strip_prefix("点半") {
                normalized.push_str(":30");
                rest = after;
                continue;
            }
        }
        if size <= 3 && !digits.starts_with('0') {
            while let Some(next) = rest.strip_prefix(',') {
                if next.bytes().take_while(u8::is_ascii_digit).count() != 3 {
                    break;
                }
                normalized.push_str(&next[..3]);
                rest = &next[3..];
            }
        }
    }
    normalized.push_str(rest);
    normalized == target
}

fn display_only(source: &str, revision: &str, text: &str) -> Option<String> {
    use lumen_corrector::tidy_cjk_latin_spacing;
    if !same_number_format(source, text) {
        return None;
    }
    let original = tidy_cjk_latin_spacing(source);
    if revision != original && !added_period(&original, revision) {
        return None;
    }
    Some(tidy_cjk_latin_spacing(text))
}

// A short recognition replacement is safe to transplant only if the model
// preserved the complete local phrase and its position is unambiguous.
fn patch_word(source: &str, revised: &str, text: &str) -> Option<String> {
    if source.len().max(text.len()) > 1024 || source == text {
        return None;
    }
    let left = source
        .chars()
        .zip(text.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let a: Vec<_> = source.chars().collect();
    let b: Vec<_> = text.chars().collect();
    let right = a[left..]
        .iter()
        .rev()
        .zip(b[left..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if left < 3 || right < 3 {
        return None;
    }
    let old = &a[left..a.len() - right];
    let new = &b[left..b.len() - right];
    let safe = |part: &[char]| {
        (1..=3).contains(&part.len())
            && part.iter().all(|c| {
                ('一'..='鿿').contains(c)
                    && !"不没无别勿否非零一二三四五六七八九十百千万亿两".contains(*c)
            })
    };
    if !safe(old) || !safe(new) {
        return None;
    }
    let anchor: String = a[left - 3..a.len() - right + 3].iter().collect();
    let replacement: String = b[left - 3..b.len() - right + 3].iter().collect();
    if source.matches(&anchor).count() != 1
        || revised.matches(&anchor).count() != 1
        || revised.contains(&replacement)
    {
        return None;
    }
    lumen_corrector::validate_context_integrity(source, text).ok()?;
    let patched = revised.replacen(&anchor, &replacement, 1);
    lumen_corrector::validate_context_integrity(text, &patched).ok()?;
    Some(patched)
}

impl Cache {
    fn remember(&mut self, checked: &Arc<Checked>) {
        if checked.turn_start != 0 || checked.source.len() > MAX_TURN_BYTES {
            return;
        }
        self.recent.retain(|item| item.source != checked.source);
        self.recent.insert(0, Arc::clone(checked));
        self.recent.truncate(3);
    }

    fn partial(&self, text: &str, reason: CorrectorFallbackReason) -> Option<CorrectOutcome> {
        let (item, tail) = self.split(text)?;
        // A rejected turn has already been replaced by its exact source in
        // retain_source. Only previous verified differences can survive here.
        if item.source == item.answer.result.text {
            return None;
        }
        let mut answer = item.answer.clone();
        answer.result.model_applied = true;
        answer.result.text.push_str(tail);
        answer.result.fallback_reason = Some(reason);
        answer.result.discarded_text = None;
        Some(answer)
    }

    fn timed_out(&self, text: &str) -> CorrectOutcome {
        if let Some(answer) = self.partial(text, CorrectorFallbackReason::Timeout) {
            return answer;
        }
        let mut result = lumen_corrector::preprocess_only(text, &Default::default());
        result.text = text.to_owned();
        result.fallback_reason = Some(CorrectorFallbackReason::Timeout);
        result.into()
    }

    // A rejected edit is never used as history or returned as a correction.
    // Its confirmed ASR sentence is still a safe boundary when later input
    // contains those exact bytes. Keep earlier verified edits if compatible.
    fn retain_source(&mut self, checked: &Checked) {
        let mut raw = checked.clone();
        let text = raw.source.as_str();
        // Do not propagate warnings or discarded output from a rejected turn.
        raw.answer = lumen_corrector::preprocess_only(text, &Default::default()).into();
        raw.answer.result.text = if let Some((prior, tail)) = self.split(text) {
            raw.answer.warnings.clone_from(&prior.answer.warnings);
            format!("{}{tail}", prior.answer.result.text)
        } else {
            text.to_owned()
        };
        raw.answer.result.fallback_reason = checked
            .answer
            .result
            .fallback_reason
            .filter(|r| r.refused_output());
        raw.turn_start = 0;
        raw.output_start = 0;
        self.parent = None;
        self.confirmed = Some(Arc::new(raw));
    }

    fn reusable(&self, text: &str) -> Option<Arc<Checked>> {
        let entries = [
            self.confirmed
                .as_ref()
                .filter(|c| c.answer.result.model_applied),
            self.draft.as_ref(),
        ];
        for item in entries.into_iter().flatten() {
            if item.source == text {
                return Some(Arc::clone(item));
            }
        }
        if let Some(item) = self.recent.iter().find(|item| item.source == text) {
            return Some(Arc::clone(item));
        }
        for item in entries.into_iter().flatten() {
            if added_period(&item.source, text) && item.answer.result.text.ends_with(['。', '.']) {
                let mut hit = item.as_ref().clone();
                hit.source = text.to_owned();
                return Some(Arc::new(hit));
            }
        }
        // A display or local word change may only touch the last turn. Require
        // the entire preceding source, including the inter-turn gap, verbatim.
        let item = self.draft.as_deref()?;
        let (prefix, source) = item.source.split_at(item.turn_start);
        let tail = text.strip_prefix(prefix)?;
        // A newly recognized retraction can change the preceding sentence.
        if item.turn_start != 0 && repair_cue(tail) {
            return None;
        }
        let (kept, revision) = item.answer.result.text.split_at(item.output_start);
        let patched = display_only(source, revision, tail).or_else(|| {
            // The final ASR and the model may independently add the same
            // ending. Compare the phrase without that extra punctuation.
            let phrase = if !sentence_end(source) && revision.ends_with('。') {
                tail.strip_suffix('。').unwrap_or(tail)
            } else {
                tail
            };
            patch_word(source, revision, phrase)
        })?;
        let mut hit = item.clone();
        hit.source = text.to_owned();
        hit.answer.result.text = format!("{kept}{patched}");
        Some(Arc::new(hit))
    }

    fn split<'a>(&self, text: &'a str) -> Option<(&Checked, &'a str)> {
        let item = self.confirmed.as_deref()?;
        if let Some(tail) = eligible_tail(&item.source, &item.answer.result.text, text) {
            return Some((item, tail));
        }
        let correction = text
            .strip_prefix(&item.source)?
            .trim_start_matches(|c: char| c.is_whitespace() || "嗯啊呃，,。…".contains(c));
        if !["不对", "说错了", "上一句改成", "上一句改为"]
            .iter()
            .any(|cue| correction.starts_with(cue))
        {
            return None;
        }
        // A local correction cue can introduce a reference to an older
        // sentence. Leave that sentence editable in the full transcript.
        if [
            "前面",
            "之前",
            "刚才",
            "上上句",
            "第一句",
            "开头",
            "最早",
            "前一句",
            "前两句",
        ]
        .iter()
        .any(|reference| correction.contains(reference))
            || (correction.contains('第') && correction.contains('句'))
        {
            return None;
        }
        let parent = self.parent.as_deref()?;
        let tail = eligible_tail(&parent.source, &parent.answer.result.text, text)?;
        (tail.len() <= MAX_TURN_BYTES).then_some((parent, tail))
    }
}

fn eligible_tail<'a>(source: &str, output: &str, text: &'a str) -> Option<&'a str> {
    let tail = text.strip_prefix(source)?;
    let last = source.trim_end_matches(['。', '！', '？', '!', '?', '.']);
    if !sentence_end(source)
        || !sentence_end(output)
        || tail.trim().is_empty()
        || repair_cue(tail)
        || ["不对", "不是", "改成", "no", "sorry", "i mean"]
            .iter()
            .any(|cue| last.ends_with(cue))
        || (source.ends_with('.') && !tail.starts_with(char::is_whitespace))
    {
        return None;
    }
    Some(tail)
}

type Writer = dyn Fn(uuid::Uuid, Vec<String>, &[u8]) -> Result<lumen_store::ContextStageUsage, String>
    + Send
    + Sync;

#[derive(Clone)]
pub(crate) struct UsageLog {
    pub id: uuid::Uuid,
    writer: Option<Arc<Writer>>,
    pub screen: Arc<std::sync::OnceLock<Option<CorrectorContextProjection>>>,
    usages: Arc<std::sync::Mutex<Vec<lumen_store::ContextStageUsage>>>,
}
impl Default for UsageLog {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            writer: None,
            screen: Default::default(),
            usages: Default::default(),
        }
    }
}
impl UsageLog {
    pub fn new(
        writer: impl Fn(uuid::Uuid, Vec<String>, &[u8]) -> Result<lumen_store::ContextStageUsage, String>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            writer: Some(Arc::new(writer)),
            ..Default::default()
        }
    }
    fn record(&self, entries: &[lumen_dictionary::DictionaryEntry], text: &str) -> Option<usize> {
        let dict = crate::corrector_svc::dictionary_context(entries, text);
        if dict.terms.is_empty() && dict.replacements.is_empty() {
            return None;
        }
        let projection = serde_json::to_vec(&dict).ok()?;
        self.persist(
            vec!["personal_dictionary".into()],
            &projection,
            "dictionary_provenance_persistence_failed",
        )
    }
    fn persist(&self, mut sources: Vec<String>, projection: &[u8], failure: &str) -> Option<usize> {
        let mut log = self.usages.lock().ok()?;
        let index = log.len();
        sources.push(format!("revision_{index}"));
        let usage = self
            .writer
            .as_ref()
            .and_then(|write| write(self.id, sources.clone(), projection).ok());
        if let Some(usage) = usage {
            log.push(usage);
            Some(index)
        } else {
            log.push(ContextStageUsage {
                stage: PipelineStage::Corrector,
                sources,
                captured: true,
                not_used_reason: Some(failure.into()),
                ..Default::default()
            });
            None
        }
    }
    fn context(&self, cfg: &AppConfig) -> Option<(usize, String)> {
        if !cfg.context.enabled || !cfg.corrector.use_captured_context {
            return None;
        }
        // Pin one immutable input for the lifetime of the prefix cache.
        let view = self.screen.get_or_init(|| None).as_ref()?;
        let sources = view.source_names();
        if sources.is_empty() {
            return None;
        }
        let json = view.to_model_json().ok()?;
        let index = self.persist(
            sources,
            json.as_bytes(),
            "captured_context_provenance_persistence_failed",
        )?;
        Some((index, json))
    }
    fn sent(&self, index: usize) {
        if let Ok(mut log) = self.usages.lock() {
            log[index].sent = true;
            log[index].consumed = true;
        }
    }
    pub fn attach(&self, attempt: &mut lumen_store::DictationAttemptRecord) {
        if let Ok(log) = self.usages.lock() {
            attempt
                .pipeline_inputs
                .stage_usages
                .extend(log.iter().cloned());
        }
    }
}

async fn revise(
    config: &AppConfig,
    text: &str,
    cache: &Cache,
    vocabulary: &[lumen_dictionary::DictionaryEntry],
    log: &UsageLog,
) -> Checked {
    let split = cache.split(text);
    let (turn_start, output_start, turn, previous) = match split {
        Some((item, tail)) => {
            let prior = &item.source[item.turn_start..];
            let edited = &item.answer.result.text[item.output_start..];
            let history = (item.answer.result.model_applied && prior.len() + edited.len() <= 4096)
                .then_some((prior, edited));
            let start = text.len() - tail.trim_start().len();
            (
                start,
                item.answer.result.text.len() + start - item.source.len(),
                tail.trim_start(),
                history,
            )
        }
        None => (0, 0, text, None),
    };
    let entries = crate::speech_tools::turn_entries(vocabulary, turn);
    let recorded = log.record(&entries, turn);
    let disclosed = if recorded.is_some() {
        entries.as_slice()
    } else {
        &[]
    };
    let context = log.context(config);
    let mut answer = run_with_turn(
        config,
        turn,
        disclosed,
        IntentSpec::Default,
        context.as_ref().map(|(_, json)| json.as_str()),
        Some(DictationTurn { previous }),
    )
    .await;
    if !matches!(
        answer.result.fallback_reason,
        Some(CorrectorFallbackReason::BuildFailed)
    ) {
        for index in recorded.into_iter().chain(context.map(|(i, _)| i)) {
            log.sent(index);
        }
    }
    if answer.result.model_applied {
        let revised = answer.result.text.trim();
        let echo = previous
            .is_some_and(|(_, prior)| revised.starts_with(prior) && !turn.starts_with(prior));
        let check = if !crate::speech_tools::preserves_names(turn, revised, &entries) {
            Err(CorrectorFallbackReason::ContextProtectedTokenMismatch)
        } else if echo {
            Err(CorrectorFallbackReason::ContextIntegrityRejected)
        } else {
            lumen_corrector::validate_context_integrity(turn, revised)
        };
        if let Err(reason) = check {
            answer.result.model_applied = false;
            answer.result.fallback_reason = Some(reason);
        } else if let Some((item, _)) = split {
            let gap = &text[item.source.len()..turn_start];
            answer.result.text = format!("{}{gap}{revised}", item.answer.result.text);
            answer.warnings.extend_from_slice(&item.answer.warnings);
        }
    }
    if !answer.result.model_applied {
        answer.result.text = text.to_owned();
    }
    Checked {
        source: text.to_owned(),
        answer,
        turn_start,
        output_start,
    }
}

pub(crate) struct Revision {
    pub(crate) log: UsageLog,
    pub(crate) meter: lumen_corrector::meter::Meter,
    input: watch::Sender<Snapshot>,
    boundaries: tokio::sync::mpsc::Sender<String>,
    output: watch::Receiver<Cache>,
    active: watch::Receiver<Option<Snapshot>>,
    task: tokio::task::JoinHandle<()>,
    identity: CorrectorRunIdentity,
    snapshot: Arc<AppConfig>,
    vocabulary: Arc<Vec<lumen_dictionary::DictionaryEntry>>,
}
impl Drop for Revision {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn enabled(config: &AppConfig, intent: &IntentSpec) -> bool {
    matches!(intent, IntentSpec::Default)
        && config.asr.provider == "volcengine"
        && config.asr.realtime_enabled
        && matches!(
            config.asr.volc_dictation_mode,
            VolcDictationMode::Incremental | VolcDictationMode::Adaptive
        )
        && run_identity(config, IntentSpec::Default).provider != "none"
}

impl Revision {
    #[cfg(test)]
    pub fn start(config: AppConfig, intent: &IntentSpec) -> Option<Self> {
        Self::with_vocabulary(config, intent, Default::default())
    }
    #[cfg(test)]
    fn with_vocabulary(
        config: AppConfig,
        intent: &IntentSpec,
        vocabulary: Arc<Vec<lumen_dictionary::DictionaryEntry>>,
    ) -> Option<Self> {
        Self::recorded(
            config,
            intent,
            vocabulary,
            UsageLog::new(|_, sources, _| {
                Ok(lumen_store::ContextStageUsage {
                    sources,
                    selected: true,
                    ..Default::default()
                })
            }),
        )
    }
    pub fn recorded(
        config: AppConfig,
        intent: &IntentSpec,
        vocabulary: Arc<Vec<lumen_dictionary::DictionaryEntry>>,
        log: UsageLog,
    ) -> Option<Self> {
        let early_log = log.clone();
        let early = vocabulary.clone();
        if !enabled(&config, intent) {
            return None;
        }
        let identity = run_identity(&config, IntentSpec::Default);
        let snapshot = Arc::new(config);
        let config = Arc::clone(&snapshot);
        let (input, mut changes) = watch::channel(Snapshot::default());
        let (boundaries, mut pending) = tokio::sync::mpsc::channel::<String>(4);
        let (results, output) = watch::channel(Cache::default());
        let (running, active) = watch::channel(None);
        let meter = lumen_corrector::meter::Meter::default();
        let preview_meter = meter.clone();
        let task = tokio::spawn(async move {
            let adaptive = config.asr.volc_dictation_mode == VolcDictationMode::Adaptive;
            let limit = if adaptive {
                MAX_ADAPTIVE_REQUESTS
            } else {
                MAX_EARLY_REQUESTS
            };
            let mut requests = 0;
            let mut last_requested_bytes = 0;
            let mut last_request = tokio::time::Instant::now();
            let mut cache = Cache::default();
            let mut release_requested = false;
            let mut last_boundary = String::new();
            let mut revisit_preview = false;
            while revisit_preview || changes.changed().await.is_ok() {
                revisit_preview = false;
                // Pause detection already coalesces previews. During drain,
                // start immediately so the request overlaps the final ASR pass.
                if !changes.borrow().preview {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let mut input = changes.borrow_and_update().clone();
                // Keep a bounded FIFO of server-confirmed sentence ends
                // independent of the replaceable preview. A newer full
                // snapshot invalidates any queued prefix it contradicts.
                // At release, discard backlog and go straight to the latest.
                while let Ok(prefix) = pending.try_recv() {
                    if !input.released
                        && prefix.len() >= LONG_TURN_BYTES
                        && prefix.len() < input.text.len()
                        && prefix != last_boundary
                        && input.text.starts_with(&prefix)
                        && sentence_end(&prefix)
                    {
                        input.text = prefix;
                        input.preview = false;
                        revisit_preview = true;
                        break;
                    }
                }
                // A longer preview can replace a pending confirmation while
                // we're waiting on the model. Process that boundary first,
                // then pick up the newest preview without buffering a queue.
                if adaptive
                    && input.preview
                    && !input.released
                    && input.text.len() >= LONG_TURN_BYTES
                {
                    if let Some(prefix) = input.text.get(..input.confirmed_bytes) {
                        if sentence_end(prefix) && prefix != last_boundary {
                            input.text.truncate(input.confirmed_bytes);
                            input.preview = false;
                            revisit_preview = true;
                        }
                    }
                }
                if !input.preview {
                    last_boundary.clone_from(&input.text);
                }
                let text = input.text.trim();
                if text.is_empty() || (input.preview && !adaptive) {
                    continue;
                }
                if text.len() > MAX_SNAPSHOT_BYTES {
                    break;
                }
                cache.deferred = None;
                let checked = if let Some(hit) = cache.reusable(text) {
                    hit
                } else {
                    let turn = cache.split(text).map_or(text, |(_, tail)| tail);
                    if turn.len() > MAX_TURN_BYTES {
                        break;
                    }
                    // Short pauses are useful at the start. For long sessions,
                    // aggregate small turns so the request budget lasts.
                    // Count new audio transcript bytes, not the full draft:
                    // a long, still-open sentence would otherwise trigger a
                    // request on every revision. Reserve the next slot for
                    // confirmation if the server is providing boundaries.
                    let growth = text.len().saturating_sub(last_requested_bytes);
                    let wait_for_confirmation = input.preview
                        && cache.confirmed.is_some()
                        && last_request.elapsed() < LONG_TURN_INTERVAL * 2;
                    // Once a rolling transcript is long, previews should not
                    // spend the short-session budget just before a confirmed
                    // sentence arrives.
                    // A short tail (such as a time or number) remains cheap
                    // even if its already checked prefix is very long.
                    let long_session = (text.len() >= LONG_TURN_BYTES
                        && turn.len() > SHORT_TAIL_BYTES)
                        || requests >= MAX_EARLY_REQUESTS;
                    // Spend one remaining request on a matching tail at
                    // release, overlapping the second pass. Ordinary pauses
                    // still yield to server-confirmed sentences.
                    let on_release =
                        input.released && !release_requested && cache.split(text).is_some();
                    let early_sentence = !input.preview
                        && requests < MAX_ADAPTIVE_REQUESTS / 3
                        && sentence_end(text)
                        && cache.split(text).is_some()
                        && (growth >= LONG_TURN_BYTES / 2
                            || last_request.elapsed() >= LONG_TURN_INTERVAL / 2);
                    if adaptive
                        && !on_release
                        && !early_sentence
                        && ((long_session && wait_for_confirmation)
                            || (requests >= MAX_EARLY_REQUESTS
                                && growth < LONG_TURN_BYTES
                                && last_request.elapsed() < LONG_TURN_INTERVAL))
                    {
                        cache.deferred = Some(Arc::from(text));
                        if results.send(cache.clone()).is_err() {
                            break;
                        }
                        continue;
                    }
                    release_requested |= on_release;
                    requests += 1;
                    last_requested_bytes = text.len();
                    last_request = tokio::time::Instant::now();
                    running.send_replace(Some(input.clone()));
                    let checked = preview_meter
                        .scope(revise(&config, text, &cache, &early, &early_log))
                        .await;
                    running.send_replace(None);
                    Arc::new(checked)
                };
                if !checked.answer.result.model_applied {
                    // One rejected edit must not disable the entire session.
                    // Stop on transport / account failures or budget exhaustion.
                    if requests < limit
                        && checked
                            .answer
                            .result
                            .fallback_reason
                            .is_some_and(|r| r.refused_output())
                    {
                        if adaptive && !input.preview && sentence_end(text) {
                            cache.retain_source(&checked);
                        }
                        cache.deferred = Some(Arc::from(text));
                        if results.send(cache.clone()).is_ok() {
                            continue;
                        }
                    }
                    break;
                }
                if adaptive {
                    cache.remember(&checked);
                }
                // A server-finalized pause can still end mid-sentence.
                // Retain the last safe boundary until the sentence closes.
                if input.preview
                    || !sentence_end(text)
                    || !sentence_end(&checked.answer.result.text)
                {
                    if adaptive && !input.preview && sentence_end(text) {
                        cache.retain_source(&checked);
                    }
                    cache.draft = Some(checked);
                } else {
                    // A delayed server confirmation can still be behind the
                    // local pause. Keep a compatible, longer draft for final verification.
                    cache.draft = cache.draft.take().filter(|draft| {
                        draft.source.len() > text.len() && draft.source.starts_with(text)
                    });
                    cache.parent = cache.confirmed.take().filter(|previous| {
                        previous.answer.result.model_applied
                            && checked.turn_start > 0
                            && checked.source[..checked.turn_start].trim_end() == previous.source
                            && checked.answer.result.text[..checked.output_start].trim_end()
                                == previous.answer.result.text
                    });
                    cache.confirmed = Some(checked);
                }
                if results.send(cache.clone()).is_err() || requests >= limit {
                    break;
                }
            }
        });
        Some(Self {
            meter,
            boundaries,
            input,
            output,
            active,
            task,
            identity,
            vocabulary,
            log,
            snapshot,
        })
    }
    pub fn boundary_sender(&self) -> tokio::sync::mpsc::Sender<String> {
        self.boundaries.clone()
    }
    pub fn sender(&self) -> watch::Sender<Snapshot> {
        self.input.clone()
    }

    pub fn bind_final(
        &mut self,
        cfg: &AppConfig,
        intent: &IntentSpec,
        view: Option<&CorrectorContextProjection>,
    ) {
        if !cfg.corrector.use_captured_context || !cfg.context.enabled {
            return;
        }
        let final_view = view.cloned();
        if self.log.screen.set(final_view.clone()).is_ok()
            || self.log.screen.get() == Some(&final_view)
        {
            return;
        }
        // A late or more restrictive snapshot must not reuse an unrelated preview.
        let log = UsageLog {
            screen: Arc::new(std::sync::OnceLock::from(final_view)),
            ..self.log.clone()
        };
        if let Some(mut fresh) = Self::recorded(cfg.clone(), intent, self.vocabulary.clone(), log) {
            fresh.meter = self.meter.clone();
            *self = fresh;
        }
    }
    pub fn matches(&self, config: &AppConfig, intent: &IntentSpec) -> bool {
        enabled(config, intent)
            && self.snapshot.corrector.use_captured_context == config.corrector.use_captured_context
            && self.snapshot.context.enabled == config.context.enabled
            && self.snapshot.asr.volc_dictation_mode == config.asr.volc_dictation_mode
            && self.identity == run_identity(config, IntentSpec::Default)
            && self.snapshot.corrector.active_profile_id == config.corrector.active_profile_id
            && self.snapshot.corrector.base_url == config.corrector.base_url
            && self.snapshot.corrector.effective_api_key() == config.corrector.effective_api_key()
    }

    #[cfg(test)]
    async fn finish(self, config: &AppConfig, text: &str) -> CorrectOutcome {
        self.finish_after(config, text, Duration::ZERO).await
    }

    pub async fn finish_after(
        self,
        config: &AppConfig,
        text: &str,
        since_stop: Duration,
    ) -> CorrectOutcome {
        let vocabulary = self.vocabulary.clone();
        let meter = self.meter.clone();
        let mut answer = self.finish_checked(config, text, since_stop).await;
        // A local patch to a cached preview must also preserve the final names.
        if answer.result.model_applied
            && !crate::speech_tools::preserves_names(text, &answer.result.text, &vocabulary)
        {
            answer.result.model_applied = false;
            answer.result.text = text.to_owned();
            answer.result.fallback_reason =
                Some(CorrectorFallbackReason::ContextProtectedTokenMismatch);
            meter.revision_reuse(RevisionReuse::Miss);
        }
        answer
    }
    async fn finish_checked(
        mut self,
        config: &AppConfig,
        text: &str,
        since_stop: Duration,
    ) -> CorrectOutcome {
        let adaptive = config.asr.volc_dictation_mode == VolcDictationMode::Adaptive;
        // Only a matching confirmed prefix lets us return useful work if
        // ASR consumes the budget. Keep the full wait for a fresh correction.
        let remaining = if adaptive && self.output.borrow().split(text).is_some() {
            FINAL_BUDGET.saturating_sub(since_stop)
        } else {
            FINAL_BUDGET
        };
        self.meter.final_budget(remaining);
        self.meter.revision_reuse(RevisionReuse::Miss);
        let timeout_answer = |cache: &Cache| {
            let answer = cache.timed_out(text);
            if answer.result.model_applied {
                self.meter.revision_reuse(RevisionReuse::Prefix);
            }
            answer
        };
        if remaining.is_zero() {
            let cache = self.output.borrow();
            if let Some(hit) = cache.reusable(text) {
                self.meter.revision_reuse(RevisionReuse::Full);
                return hit.answer.clone();
            }
            return timeout_answer(&cache);
        }
        // The latest queued snapshot can match the final even though the
        // single worker is blocked on a different, obsolete preview. Never
        // spend the final budget waiting behind that request.
        let candidate = self
            .active
            .borrow()
            .clone()
            .unwrap_or_else(|| self.input.borrow().clone());
        let source = candidate.text;
        let pending = !source.is_empty()
            && !self.task.is_finished()
            && (source == text
                || added_period(&source, text)
                || (candidate.preview && {
                    let cache = self.output.borrow();
                    let offset = cache
                        .split(&source)
                        .map_or(0, |(item, _)| item.source.len());
                    text.strip_prefix(&source[..offset]).is_some_and(|tail| {
                        if offset != 0 && repair_cue(tail) {
                            return false;
                        }
                        let preview = &source[offset..];
                        // This only decides whether to wait. Recheck the
                        // actual model output in reusable before adopting.
                        let phrase = if sentence_end(preview) {
                            tail
                        } else {
                            tail.strip_suffix('。').unwrap_or(tail)
                        };
                        same_number_format(preview, tail)
                            || (adaptive && patch_word(preview, preview, phrase).is_some())
                    })
                }));
        // Give an already running confirmed sentence a small part of the
        // existing budget. Never wait behind a queued or speculative prefix.
        let wait_prefix = adaptive
            && !pending
            && !candidate.preview
            && self.active.borrow().is_some()
            && eligible_tail(&source, &source, text).is_some()
            && self.output.borrow().split(text).is_none();
        let request = async {
            let deadline =
                tokio::time::Instant::now() + (remaining / 5).min(Duration::from_millis(120));
            loop {
                let ready = {
                    let cache = self.output.borrow_and_update();
                    if let Some(hit) = cache.reusable(text) {
                        self.meter.revision_reuse(RevisionReuse::Full);
                        tracing::debug!("reused checked dictation revision");
                        return hit.answer.clone();
                    }
                    // A confirmed, already rejected last sentence has no tail
                    // to split. Keep the checked prefix and the original sentence
                    // without submitting the entire recording a second time.
                    if adaptive {
                        if let Some(item) = cache.confirmed.as_ref().filter(|item| {
                            item.source == text
                                && !item.answer.result.model_applied
                                && item.answer.result.fallback_reason.is_some()
                                && item.answer.result.text != text
                        }) {
                            self.meter.revision_reuse(RevisionReuse::Prefix);
                            let mut answer = item.answer.clone();
                            answer.result.model_applied = true;
                            return answer;
                        }
                    }
                    // The pre-release deferral may describe the same text
                    // that is now in flight. Let that request publish before
                    // deciding whether a final request is necessary.
                    let running = self
                        .active
                        .borrow()
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.text == source);
                    (!running && cache.deferred.as_deref() == Some(source.as_str()))
                        || [&cache.confirmed, &cache.draft]
                            .iter()
                            .any(|entry| entry.as_ref().is_some_and(|item| item.source == source))
                };
                if ready {
                    break;
                }
                if wait_prefix {
                    if !matches!(
                        tokio::time::timeout_at(deadline, self.output.changed()).await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                } else if !pending || self.output.changed().await.is_err() {
                    break;
                }
            }
            self.task.abort();
            let cache = self.output.borrow().clone();
            let result = revise(config, text, &cache, &self.vocabulary, &self.log).await;
            tracing::debug!(
                prefix_bytes = result.turn_start,
                final_bytes = text.len(),
                "dictation correction completed"
            );
            if result.turn_start > 0 && result.answer.result.model_applied {
                self.meter.revision_reuse(RevisionReuse::Prefix);
            }
            result.answer
        };
        let mut answer = match tokio::time::timeout(remaining, request).await {
            Ok(answer) => answer,
            Err(_) if adaptive => return timeout_answer(&self.output.borrow()),
            Err(_) => {
                let mut result = lumen_corrector::preprocess_only(text, &Default::default());
                result.fallback_reason = Some(CorrectorFallbackReason::Timeout);
                result.into()
            }
        };
        if !answer.result.model_applied || answer.result.text.trim().is_empty() {
            if adaptive {
                if let Some(partial) = answer
                    .result
                    .fallback_reason
                    .and_then(|reason| self.output.borrow().partial(text, reason))
                {
                    self.meter.revision_reuse(RevisionReuse::Prefix);
                    return partial;
                }
            }
            answer.result.model_applied = false;
            answer.result.text = text.to_owned();
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.asr.provider = "volcengine".into();
        cfg.asr.realtime_enabled = true;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Incremental;
        cfg.corrector.enabled = true;
        cfg.corrector.provider = "openai_compatible".into();
        cfg.corrector.model = "fixture".into();
        cfg.corrector.api_key.clear();
        cfg.corrector.base_url = "http://127.0.0.1:1/v1".into();
        cfg.output.cleanup = "medium".into();
        cfg
    }

    #[test]
    fn legacy_configuration_never_enables_background_requests() {
        let old: crate::config::AsrServiceConfig =
            toml::from_str("provider='volcengine'\nrealtime_enabled=true").unwrap();
        assert_eq!(old.volc_dictation_mode, VolcDictationMode::Legacy);
        let mut cfg = config();
        assert!(enabled(&cfg, &IntentSpec::Default));
        assert!(!enabled(&cfg, &IntentSpec::Raw));
        cfg.asr.volc_dictation_mode = VolcDictationMode::TwoPass;
        assert!(!enabled(&cfg, &IntentSpec::Default));
        cfg.asr.volc_dictation_mode = VolcDictationMode::Incremental;
        cfg.corrector.enabled = false;
        assert!(!enabled(&cfg, &IntentSpec::Default));
        cfg.corrector.enabled = true;
        cfg.asr.provider = "openai_audio".into();
        assert!(!enabled(&cfg, &IntentSpec::Default));
    }

    async fn mock(answers: Vec<&str>) -> (AppConfig, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        mock_on(listener, answers)
    }

    fn mock_on(
        listener: tokio::net::TcpListener,
        answers: Vec<&str>,
    ) -> (AppConfig, tokio::task::JoinHandle<Vec<String>>) {
        let mut cfg = config();
        cfg.corrector.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let answers: Vec<String> = answers.into_iter().map(str::to_owned).collect();
        let task = tokio::spawn(async move {
            let mut messages = vec![];
            for answer in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                loop {
                    let n = stream.read_buf(&mut data).await.unwrap();
                    assert!(n > 0 && data.len() < 100000);
                    if let Some(end) = data.windows(4).position(|p| p == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
                        let size: usize = header
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .unwrap()
                            .trim()
                            .parse()
                            .unwrap();
                        if data.len() >= end + 4 + size {
                            let body: serde_json::Value =
                                serde_json::from_slice(&data[end + 4..]).unwrap();
                            messages.push(body["messages"].to_string());
                            break;
                        }
                    }
                }
                let body=serde_json::json!({"choices":[{"message":{"content":answer},"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":2}}).to_string();
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",body.len(),body).as_bytes()).await.unwrap();
            }
            messages
        });
        (cfg, task)
    }

    #[tokio::test]
    async fn screen_is_bound_to_preview_and_final_only_after_sealing() {
        for (enabled, seal) in [(true, true), (true, false), (false, true)] {
            let (mut cfg, server) = mock(vec!["查看文档。"]).await;
            cfg.corrector.use_captured_context = enabled;
            let view = CorrectorContextProjection {
                visible_text: vec!["OrchidScreen".into()],
                ..Default::default()
            };
            let log = UsageLog::new(move |_, sources, bytes| {
                assert!(std::str::from_utf8(bytes).unwrap().contains("OrchidScreen"));
                if !seal {
                    return Err("unavailable".into());
                }
                Ok(lumen_store::ContextStageUsage {
                    sources,
                    selected: true,
                    ..Default::default()
                })
            });
            log.screen.set(Some(view.clone())).unwrap();
            let mut w = Revision::recorded(
                cfg.clone(),
                &IntentSpec::Default,
                Default::default(),
                log.clone(),
            )
            .unwrap();
            submit(&mut w, "查看文档。", false).await;
            w.bind_final(&cfg, &IntentSpec::Default, Some(&view));
            let _ = w.finish(&cfg, "查看文档。").await;
            assert_eq!(
                server.await.unwrap()[0].contains("OrchidScreen"),
                enabled && seal
            );
            assert_eq!(
                log.usages.lock().unwrap().iter().any(|u| u.sent),
                enabled && seal
            );
        }
    }

    #[tokio::test]
    async fn late_screen_invalidates_context_free_preview() {
        let (mut cfg, server) = mock(vec!["查看文档。", "查看文档。"]).await;
        cfg.corrector.use_captured_context = true;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "查看文档。", false).await;
        worker.bind_final(
            &cfg,
            &IntentSpec::Default,
            Some(&CorrectorContextProjection {
                visible_text: vec!["LateScreen".into()],
                ..Default::default()
            }),
        );
        let _ = worker.finish(&cfg, "查看文档。").await;
        let sent = server.await.unwrap();
        assert!(!sent[0].contains("LateScreen") && sent[1].contains("LateScreen"));
    }

    #[tokio::test]
    async fn rewrite_allows_compression_with_automatic_cleanup_disabled() {
        let (mut cfg, server) = mock(vec!["按期完成。"]).await;
        cfg.output.cleanup = "none".into();
        let instruction = format!("{}保留尾部要求", "简".repeat(994));
        let result = crate::corrector_svc::rewrite_draft(
            &cfg,
            "这项工作目前已经按照之前约定的时间全部完成了。",
            &instruction,
        )
        .await
        .unwrap();
        assert!(result.model_applied);
        assert!(server.await.unwrap()[0].contains("保留尾部要求"));
        assert!(
            crate::corrector_svc::rewrite_draft(&cfg, "正文", &format!("{instruction}超"))
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn failed_projection_omits_terms_before_request() {
        let (cfg, server) = mock(vec!["打开文档。"]).await;
        let log = UsageLog::default();
        let worker = Revision::recorded(
            cfg.clone(),
            &IntentSpec::Default,
            Arc::new(vec![lumen_dictionary::DictionaryEntry::term("OrchidDB")]),
            log.clone(),
        )
        .unwrap();
        let _ = worker.finish(&cfg, "打开文档。").await;
        assert!(!server.await.unwrap()[0].contains("OrchidDB"));
        let rows = log.usages.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].sent && !rows[0].selected);
    }

    #[tokio::test]
    async fn incremental_turns_send_confirmed_names_and_only_matching_aliases() {
        use lumen_dictionary::DictionaryEntry;
        let (cfg, server) = mock(vec!["查看云舟。", "打开星河。"]).await;
        let mut hidden = DictionaryEntry::term("未确认");
        hidden.confirmed = false;
        let entries = vec![
            DictionaryEntry::term("OrchidDB"),
            hidden,
            DictionaryEntry::replacement("星合", "星河"),
        ];
        let mut worker =
            Revision::with_vocabulary(cfg.clone(), &IntentSpec::Default, Arc::new(entries))
                .unwrap();
        submit(&mut worker, "查看云舟。", false).await;
        let _ = worker.finish(&cfg, "查看云舟。打开星合。").await;
        let sent = server.await.unwrap();
        assert!(sent
            .iter()
            .all(|s| s.contains("OrchidDB") && !s.contains("未确认")));
        assert!(!sent[0].contains("星河"));
        assert!(sent[1].contains("星河"));
    }

    #[tokio::test]
    async fn never_adopt_a_preview_that_changed_a_confirmed_name() {
        let (cfg, server) = mock(vec!["查询银河的进度。"]).await;
        let worker = Revision::with_vocabulary(
            cfg.clone(),
            &IntentSpec::Default,
            Arc::new(vec![lumen_dictionary::DictionaryEntry::term("星河")]),
        )
        .unwrap();
        let answer = worker.finish(&cfg, "查询星河的进度。").await;
        assert_eq!(answer.result.text, "查询星河的进度。");
        assert!(!answer.result.model_applied);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn preview_and_final_requests_share_only_their_own_attempt_meter() {
        let (mut cfg, server) = mock(vec!["准备好了。", "收到。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let meter = worker.meter.clone();
        submit(&mut worker, "准备好了。", false).await;
        meter.mark_stop();
        meter
            .scope(worker.finish_after(&cfg, "准备好了。收到。", Duration::from_millis(300)))
            .await;
        assert_eq!(server.await.unwrap().len(), 2);
        let m = meter.snapshot();
        assert_eq!(m.revision_reuse, Some(RevisionReuse::Prefix));
        assert_eq!((m.before_stop, m.requests, m.responses), (1, 2, 2));
        assert_eq!((m.input_tokens, m.output_tokens), (Some(18), Some(4)));
        assert_eq!(
            m.final_budget_ms,
            Some((FINAL_BUDGET.as_millis() - 300) as u64)
        );
    }

    #[tokio::test]
    async fn active_sentence_finishes_before_correcting_only_the_tail() {
        let (mut cfg, server) = mock(vec!["准备好了。", "收到。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let meter = worker.meter.clone();
        worker.sender().send_replace("嗯，准备好了。".into());
        tokio::time::timeout(Duration::from_secs(3), worker.active.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(worker.active.borrow().is_some());
        let answer = worker.finish(&cfg, "嗯，准备好了。收到。").await;
        assert_eq!(answer.result.text, "准备好了。收到。");
        assert_eq!(meter.snapshot().revision_reuse, Some(RevisionReuse::Prefix));
        assert_eq!(server.await.unwrap().len(), 2);
        assert!(eligible_tail("收到。", "收到。", "收到。不对，取消。").is_none());
    }

    #[tokio::test]
    async fn confirmed_text_reuses_one_checked_answer() {
        let (cfg, server) = mock(vec!["明天开会。"]).await;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        worker.sender().send_replace("明天开会".into());
        tokio::time::timeout(Duration::from_secs(3), worker.output.changed())
            .await
            .unwrap()
            .unwrap();
        let meter = worker.meter.clone();
        let answer = worker.finish(&cfg, "明天开会").await;
        assert_eq!(meter.snapshot().revision_reuse, Some(RevisionReuse::Full));
        assert!(answer.result.model_applied);
        assert_eq!(answer.result.text, "明天开会。");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn long_preview_preserves_a_pending_server_boundary() {
        let prefix = "明天开会。".repeat(36);
        let (mut cfg, server) = mock(vec![&prefix, "带电脑。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let text = format!("{prefix}带电脑");
        worker.sender().send_replace(Snapshot {
            text: text.clone(),
            preview: true,
            released: false,
            confirmed_bytes: prefix.len(),
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while worker.output.borrow().draft.is_none() {
                worker.output.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(
            worker.output.borrow().confirmed.as_ref().unwrap().source,
            prefix
        );
        let answer = worker.finish(&cfg, &text).await;
        assert_eq!(answer.result.text, format!("{text}。"));
        let messages = server.await.unwrap();
        assert!(!messages[0].contains("带电脑"));
        assert!(messages[1].contains("带电脑"));
    }

    #[tokio::test]
    async fn queued_sentences_skip_revised_prefixes_and_keep_compatible_order() {
        let prefix = "准备发车。".repeat(36);
        let (mut cfg, server) = mock(vec![&prefix, "注意安全。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let queue = worker.boundary_sender();
        queue.try_send("计划取消。".repeat(36)).unwrap();
        queue.try_send(prefix.clone()).unwrap();
        let text = format!("{prefix}注意安全。");
        submit(&mut worker, &text, false).await;
        let out = worker.finish(&cfg, &text).await;
        assert_eq!(out.result.text, text);
        let calls = server.await.unwrap();
        assert_eq!(calls.len(), 2);
        assert!(!calls[0].contains("取消"));
        assert!(!calls[0].contains("注意安全"));
        assert!(calls[1].contains("注意安全"));
    }

    #[tokio::test]
    async fn burst_only_sends_the_newest_confirmed_snapshot() {
        let (cfg, server) = mock(vec!["明天开会。"]).await;
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let input = worker.sender();
        input.send_replace("明天".into());
        input.send_replace("明天开会".into());
        let answer = worker.finish(&cfg, "明天开会").await;
        assert_eq!(answer.result.text, "明天开会。");
        let requests = server.await.unwrap();
        assert!(requests[0].contains("明天开会"));
    }

    #[tokio::test]
    async fn corrected_final_cannot_reuse_superseded_text() {
        let (cfg, server) = mock(vec!["明天开会。", "后天开会。"]).await;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        worker.sender().send_replace("明天开会".into());
        tokio::time::timeout(Duration::from_secs(3), worker.output.changed())
            .await
            .unwrap()
            .unwrap();
        let answer = worker.finish(&cfg, "后天开会").await;
        assert_eq!(answer.result.text, "后天开会。");
        let requests = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(requests[1].contains("后天开会"));
    }

    #[tokio::test]
    async fn changed_profile_and_cancel_discard_the_worker() {
        let mut cfg = config();
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let sender = worker.sender();
        assert!(worker.matches(&cfg, &IntentSpec::Default));
        cfg.corrector.api_key = "test-replacement".into();
        assert!(!worker.matches(&cfg, &IntentSpec::Default));
        cfg.corrector.api_key.clear();
        cfg.corrector.active_profile_id.push_str("-other");
        assert!(!worker.matches(&cfg, &IntentSpec::Default));
        drop(worker);
        tokio::time::timeout(Duration::from_secs(1), sender.closed())
            .await
            .unwrap();
    }

    async fn submit(worker: &mut Revision, text: &str, preview: bool) {
        worker.sender().send_replace(Snapshot {
            text: text.to_owned(),
            preview,
            released: false,
            confirmed_bytes: 0,
        });
        tokio::time::timeout(Duration::from_secs(3), worker.output.changed())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn three_turns_reuse_only_the_matching_prefix_and_one_previous_turn() {
        let (cfg, server) = mock(vec!["明天开会。", "请带电脑。", "下午3点见。"]).await;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "明天开会。", false).await;
        submit(&mut worker, "明天开会。请带电脑。", false).await;
        let text = "明天开会。请带电脑。下午3点见";
        let answer = worker.finish(&cfg, text).await;
        assert_eq!(answer.result.text, "明天开会。请带电脑。下午 3 点见。");
        let requests = server.await.unwrap();
        let last: serde_json::Value = serde_json::from_str(&requests[2]).unwrap();
        assert_eq!(last.as_array().unwrap().len(), 4);
        assert_eq!(last[1]["content"], "请带电脑。");
        assert_eq!(last[2]["role"], "assistant");
        assert_eq!(last[2]["content"], "请带电脑。");
        assert_eq!(last[3]["content"], "下午 3 点见");
    }

    #[tokio::test]
    async fn immediate_repair_reopens_the_last_turn_and_preserves_earlier_edits() {
        let (mut cfg, server) =
            mock(vec!["会议结束。", "周二见。", "周二见。不对，周五见。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "嗯，会议结束。", false).await;
        submit(&mut worker, "嗯，会议结束。周二见。", false).await;
        let cache = worker.output.borrow().clone();
        let text = "嗯，会议结束。周二见。不对，周五见。";
        assert_eq!(cache.split(text).unwrap().1, "周二见。不对，周五见。");
        for cue in [
            "不对，前面说的会议还没结束。",
            "说错了，第一句改成会议延期。",
        ] {
            let earlier = format!("嗯，会议结束。周二见。{cue}");
            assert!(cache.split(&earlier).is_none());
            assert_eq!(cache.timed_out(&earlier).result.text, earlier);
        }
        assert!(cache
            .split("嗯，会议结束。周二见。取消刚才的安排。")
            .is_none());
        assert!(cache
            .split("嗯，会议结束。周一见。不对，周五见。")
            .is_none());
        assert_eq!(
            cache.timed_out(text).result.text,
            "会议结束。周二见。不对，周五见。"
        );
        let answer = worker.finish(&cfg, text).await;
        assert_eq!(answer.result.text, "会议结束。周二见。不对，周五见。");
        let requests = server.await.unwrap();
        let last: serde_json::Value = serde_json::from_str(requests.last().unwrap()).unwrap();
        assert_eq!(
            last.as_array().unwrap().last().unwrap()["content"],
            "周二见。不对，周五见。"
        );
    }

    #[tokio::test]
    async fn self_correction_and_rewritten_prefix_get_the_entire_transcript() {
        for text in ["周二见。不对，周五见。", "周五见。请带电脑。"] {
            let (cfg, server) = mock(vec!["周二见。", text]).await;
            let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
            submit(&mut worker, "周二见。", false).await;
            let result = worker.finish(&cfg, text).await;
            assert_eq!(result.result.text, text);
            let requests = server.await.unwrap();
            let last: serde_json::Value = serde_json::from_str(&requests[1]).unwrap();
            assert_eq!(last.as_array().unwrap().len(), 2);
            assert_eq!(last[1]["content"], text);
        }
    }

    #[tokio::test]
    async fn preview_is_never_the_basis_for_a_partial_splice() {
        let (mut cfg, server) = mock(vec!["上午9点。", "上午9点半开会。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "上午9点。", true).await;
        let answer = worker.finish(&cfg, "上午9点半开会。").await;
        assert_eq!(answer.result.text, "上午 9 点半开会。");
        let requests = server.await.unwrap();
        let last: serde_json::Value = serde_json::from_str(&requests[1]).unwrap();
        assert_eq!(last[1]["content"], "上午 9 点半开会。");
    }

    #[tokio::test]
    async fn pause_with_only_a_final_period_change_reuses_the_checked_reply() {
        let (mut cfg, server) = mock(vec!["上午开会。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "上午开会", true).await;
        submit(&mut worker, "上午开会。", false).await;
        let answer = worker.finish(&cfg, "上午开会。").await;
        assert!(answer.result.model_applied);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn corrupted_tail_returns_complete_raw_text() {
        for bad in ["下午5点到。", "明天开会。下午3点到。"] {
            let (cfg, server) = mock(vec!["明天开会。", bad]).await;
            let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
            submit(&mut worker, "明天开会。", false).await;
            let text = "明天开会。下午3点到";
            let answer = worker.finish(&cfg, text).await;
            assert_eq!(answer.result.text, text);
            assert!(!answer.result.model_applied);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn continued_dictation_can_cross_the_old_snapshot_limit() {
        let sentence = "今天检查设备。".repeat(40);
        let first = sentence.as_str();
        let (mut cfg, server) = mock(vec![first; 88]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let mut text = String::new();
        for _ in 0..87 {
            text.push_str(first);
            submit(&mut worker, &text, false).await;
        }
        assert!(text.len() > MAX_TURN_BYTES);
        // A duplicate confirmation is a hit, not an oversized new turn.
        submit(&mut worker, &text, false).await;
        assert!(!worker.task.is_finished());
        text.push_str(first);
        let answer = worker.finish(&cfg, &text).await;
        assert_eq!(answer.result.text, text);
        assert!(answer.result.model_applied);
        let requests = server.await.unwrap();
        for req in requests {
            let messages: serde_json::Value = serde_json::from_str(&req).unwrap();
            assert_eq!(
                messages.as_array().unwrap().last().unwrap()["content"],
                first
            );
        }
    }

    #[test]
    fn equivalent_displays_keep_the_final_numbers_and_reject_other_edits() {
        assert_eq!(
            display_only("余额2,500元", "余额 2,500 元。", "余额2500元。").as_deref(),
            Some("余额 2500 元。")
        );
        assert_eq!(
            display_only("下午4点半见", "下午 4 点半见。", "下午4:30见。").as_deref(),
            Some("下午 4:30 见。")
        );
        assert!(display_only("下午4点半见", "下午 4 点半见。", "下午4:35见。").is_none());
        assert!(display_only("下午4点半见", "晚上 4 点半见。", "下午4:30见。").is_none());
        assert!(!same_number_format("1,23", "123"));
        assert!(!same_number_format("5,500", "5501"));
        assert!(!same_number_format("25点半", "25:30"));
        assert!(!same_number_format("总计5,500元", "总计5500美元"));
    }

    #[tokio::test]
    async fn display_change_after_a_long_prefix_reuses_only_the_checked_tail() {
        let prefix = "已经到站。".repeat(90);
        let (mut cfg, server) = mock(vec![&prefix, "下午4点半见。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, &prefix, false).await;
        submit(&mut worker, &format!("{prefix} 下午4点半见"), true).await;
        let cache = worker.output.borrow().clone();
        assert!(cache.reusable(&format!("{prefix} 下午4:35见。")).is_none());
        assert!(cache
            .reusable(&format!("改了。{prefix} 下午4:30见。"))
            .is_none());
        let answer = worker.finish(&cfg, &format!("{prefix} 下午4:30见。")).await;
        assert!(answer.result.model_applied);
        assert_eq!(answer.result.text, format!("{prefix} 下午 4:30 见。"));
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn final_retraction_invalidates_the_checked_prefix() {
        let (mut cfg, server) = mock(vec!["下周开会。", "取消刚材的会议安排。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "下周开会。", false).await;
        submit(&mut worker, "下周开会。 取消刚材的会议安排", true).await;
        let cache = worker.output.borrow().clone();
        let text = "下周开会。 取消刚才的会议安排。";
        assert!(cache.split(text).is_none());
        assert!(cache.reusable(text).is_none());
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn verified_last_phrase_can_change_after_an_exact_long_prefix() {
        let prefix = "小组已到站。".repeat(80);
        let (mut cfg, server) = mock(vec![&prefix, "请检查数据酷连接状态。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let raw = format!("嗯，{prefix}");
        submit(&mut worker, &raw, false).await;
        submit(
            &mut worker,
            &format!("{raw}  嗯，请检查数据酷连接状态"),
            true,
        )
        .await;
        let cache = worker.output.borrow().clone();
        for changed in [
            format!("{raw} 嗯，请检查数据库连接状态。"),
            format!("{prefix}  嗯，请检查数据库连接状态。"),
            format!("{raw}  嗯，请检查数据不连接状态。"),
            format!("{raw}  嗯，请检查数据库连接状态并重试。"),
        ] {
            assert!(cache.reusable(&changed).is_none());
        }
        let answer = worker
            .finish_after(
                &cfg,
                &format!("{raw}  嗯，请检查数据库连接状态。"),
                FINAL_BUDGET,
            )
            .await;
        assert!(answer.result.model_applied);
        assert_eq!(
            answer.result.text,
            format!("{prefix}  请检查数据库连接状态。")
        );
        assert_eq!(answer.result.fallback_reason, None);
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn queued_final_does_not_wait_behind_a_stalled_preview() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config();
        cfg.corrector.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let sender = worker.sender();
        sender.send_replace(Snapshot {
            text: "明天下午".into(),
            preview: true,
            released: false,
            confirmed_bytes: 0,
        });
        let (_stalled, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let (_, server) = mock_on(listener, vec!["明天下午开会。"]);
        sender.send_replace(Snapshot {
            text: "明天下午开会".into(),
            preview: true,
            released: false,
            confirmed_bytes: 0,
        });
        let answer = worker.finish(&cfg, "明天下午开会。").await;
        assert!(answer.result.model_applied);
        assert_eq!(answer.result.text, "明天下午开会。");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn pending_phrase_change_waits_for_the_matching_turn_only() {
        let (mut cfg, server) = mock(vec!["请检查数据酷连接状态。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        worker.sender().send_replace(Snapshot {
            text: "嗯，请检查数据酷连接状态".into(),
            preview: true,
            released: true,
            confirmed_bytes: 0,
        });
        tokio::time::timeout(Duration::from_secs(3), worker.active.changed())
            .await
            .unwrap()
            .unwrap();
        let answer = worker.finish(&cfg, "嗯，请检查数据库连接状态。").await;
        assert_eq!(answer.result.text, "请检查数据库连接状态。");
        assert_eq!(answer.result.fallback_reason, None);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn pending_display_change_waits_for_one_checked_request() {
        let (mut cfg, server) = mock(vec!["下午4点半见。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        worker.sender().send_replace(Snapshot {
            text: "下午4点半见".into(),
            preview: true,
            released: false,
            confirmed_bytes: 0,
        });
        let answer = worker.finish(&cfg, "下午4:30见。").await;
        assert!(answer.result.model_applied);
        assert_eq!(answer.result.text, "下午 4:30 见。");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[test]
    fn patch_only_one_short_unambiguous_preserved_phrase() {
        assert_eq!(
            patch_word(
                "请检查数据酷连接状态",
                "请检查数据酷连接状态。",
                "请检查数据库连接状态"
            )
            .as_deref(),
            Some("请检查数据库连接状态。")
        );
        for (first, last) in [
            ("请检查周三预定会议", "请检查周五预定会议"),
            ("明天上午9点请来", "明天上午8点请来"),
            ("发版之前不要清理文件", "发版之前需要清理文件"),
            ("请检查数据酷连接状态", "请检查数据库连接"),
            ("请检查数据酷连接状态", "请检查数据库连接状态并重试"),
            (
                "请检查数据酷连接状态请检查数据酷连接状态",
                "请检查数据库连接状态请检查数据酷连接状态",
            ),
        ] {
            assert!(patch_word(first, first, last).is_none());
        }
        assert!(patch_word(
            "请检查数据酷连接状态",
            "请查看连接状态。",
            "请检查数据库连接状态"
        )
        .is_none());
    }

    #[tokio::test]
    async fn incomplete_confirmation_does_not_replace_a_safe_boundary() {
        let (cfg, server) =
            mock(vec!["准备完毕。", "请检查设备。", "请检查设备，然后出发。"]).await;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "准备完毕。", false).await;
        submit(&mut worker, "准备完毕。请检查设备", false).await;
        let answer = worker.finish(&cfg, "准备完毕。请检查设备 然后出发。").await;
        assert_eq!(answer.result.text, "准备完毕。请检查设备，然后出发。");
        let requests = server.await.unwrap();
        let last: serde_json::Value = serde_json::from_str(&requests[2]).unwrap();
        assert_eq!(last[3]["content"], "请检查设备 然后出发。");
    }

    #[tokio::test]
    async fn a_long_pause_draft_reserves_the_next_request_for_a_sentence() {
        let prefix = "检查状态。".repeat(36);
        let lead = "检查设备之后".repeat(9);
        let sentence = format!("{lead}开始整理。");
        let (mut cfg, server) = mock(vec![&prefix, &sentence, "明天继续。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, &prefix, false).await;
        for draft in ["开始", "开始整理", "开始整理。明天"] {
            submit(&mut worker, &format!("{prefix}{lead}{draft}"), true).await;
            assert!(worker.output.borrow().deferred.is_some());
        }
        submit(&mut worker, &format!("{prefix}{sentence}"), false).await;
        let text = format!("{prefix}{sentence}明天继续。");
        let answer = worker.finish(&cfg, &text).await;
        assert!(answer.result.model_applied);
        assert_eq!(answer.result.text, text);
        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn large_unfinished_turn_does_not_spend_a_request_on_each_preview() {
        let tail = "检查设备然后继续".repeat(26);
        let finished = format!("{tail}完成。");
        let mut answers = vec!["准备好了。"; MAX_EARLY_REQUESTS];
        answers.extend([tail.as_str(), finished.as_str()]);
        let (mut cfg, server) = mock(answers).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let mut text = String::new();
        for _ in 0..MAX_EARLY_REQUESTS {
            text.push_str("准备好了。");
            submit(&mut worker, &text, false).await;
        }
        text.push_str(&tail);
        submit(&mut worker, &text, true).await;
        assert_eq!(
            worker.output.borrow().deferred.as_deref(),
            Some(text.as_str())
        );
        submit(&mut worker, &text, false).await;
        assert!(worker.output.borrow().deferred.is_none());
        text.push_str("完成");
        submit(&mut worker, &text, false).await;
        assert_eq!(
            worker.output.borrow().deferred.as_deref(),
            Some(text.as_str())
        );
        text.push('。');
        let answer = worker.finish(&cfg, &text).await;
        assert!(answer.result.model_applied);
        assert_eq!(answer.result.text, text);
        assert_eq!(server.await.unwrap().len(), MAX_EARLY_REQUESTS + 2);
    }

    #[tokio::test]
    async fn release_can_revisit_a_deferred_tail_without_waiting_for_the_final() {
        let mut replies = vec!["开始。"; MAX_EARLY_REQUESTS];
        replies.push("再见。");
        let (mut cfg, server) = mock(replies).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let mut text = String::new();
        for _ in 0..MAX_EARLY_REQUESTS {
            text.push_str("开始。");
            submit(&mut worker, &text, false).await;
        }
        text.push_str("再见");
        submit(&mut worker, &text, true).await;
        assert!(worker.output.borrow().deferred.is_some());
        worker.sender().send_replace(Snapshot {
            text: text.clone(),
            preview: true,
            released: true,
            confirmed_bytes: 0,
        });
        tokio::time::timeout(Duration::from_secs(3), worker.output.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(worker.output.borrow().reusable(&text).is_some());
        let answer = worker.finish(&cfg, &text).await;
        assert_eq!(answer.result.text, format!("{text}。"));
        assert_eq!(server.await.unwrap().len(), MAX_EARLY_REQUESTS + 1);
    }

    #[tokio::test]
    async fn final_waits_for_an_active_release_even_when_the_preview_was_deferred() {
        let mut replies = vec!["开始。"; MAX_EARLY_REQUESTS];
        replies.push("明天见。");
        let (mut cfg, server) = mock(replies).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let mut text = String::new();
        for _ in 0..MAX_EARLY_REQUESTS {
            text.push_str("开始。");
            submit(&mut worker, &text, false).await;
        }
        text.push_str("明天见");
        submit(&mut worker, &text, true).await;
        assert!(worker.output.borrow().deferred.is_some());
        worker.active.borrow_and_update();
        worker.sender().send_replace(Snapshot {
            text: text.clone(),
            preview: true,
            released: true,
            confirmed_bytes: 0,
        });
        tokio::time::timeout(Duration::from_secs(3), worker.active.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(worker.active.borrow().is_some());
        let answer = worker.finish(&cfg, &text).await;
        assert_eq!(answer.result.text, format!("{text}。"));
        assert_eq!(server.await.unwrap().len(), MAX_EARLY_REQUESTS + 1);
    }

    #[tokio::test]
    async fn rejected_final_tail_preserves_valid_prefix_and_original_quantity() {
        let (mut cfg, server) = mock(vec!["明天开会。", "下午5点见。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "嗯，明天开会。", false).await;
        let answer = worker.finish(&cfg, "嗯，明天开会。  下午3点见。").await;
        assert_eq!(answer.result.text, "明天开会。  下午3点见。");
        assert_eq!(
            answer.result.fallback_reason,
            Some(CorrectorFallbackReason::ContextProtectedTokenMismatch)
        );
        assert!(answer.result.model_applied);
        assert!(answer.result.discarded_text.is_none());
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn long_session_coalesces_short_turns_but_never_defers_finish() {
        let mut answers = vec!["准备好了。"; MAX_EARLY_REQUESTS];
        answers.push("开始。结束。");
        let (mut cfg, server) = mock(answers).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let mut text = String::new();
        for _ in 0..MAX_EARLY_REQUESTS {
            text.push_str("准备好了。");
            submit(&mut worker, &text, false).await;
        }
        text.push_str("开始。");
        submit(&mut worker, &text, false).await;
        text.push_str("结束。");
        submit(&mut worker, &text, false).await;
        assert_eq!(
            worker.output.borrow().deferred.as_deref(),
            Some(text.as_str())
        );
        let answer = worker.finish(&cfg, &text).await;
        assert!(answer.result.model_applied);
        assert_eq!(answer.result.text, text);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), MAX_EARLY_REQUESTS + 1);
        let last: serde_json::Value = serde_json::from_str(requests.last().unwrap()).unwrap();
        assert_eq!(last[3]["content"], "开始。结束。");
    }

    #[tokio::test]
    async fn rejected_confirmed_turn_keeps_only_source_and_never_enters_history() {
        let (mut cfg, server) = mock(vec!["上午8点。", "下午开会。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "上午9点。", false).await;
        let cache = worker.output.borrow().clone();
        assert!(cache.reusable("上午9点。").is_none());
        assert!(cache.split("上午8点。下午开会。").is_none());
        assert!(cache.split("上午9点。不对，下午开会。").is_none());
        let answer = worker.finish(&cfg, "上午9点。下午开会。").await;
        assert_eq!(answer.result.text, "上午9点。下午开会。");
        assert!(answer.result.model_applied);
        let requests = server.await.unwrap();
        let msg: serde_json::Value = serde_json::from_str(&requests[1]).unwrap();
        assert_eq!(msg.as_array().unwrap().len(), 2);
        assert_eq!(msg[1]["content"], "下午开会。");
    }

    #[tokio::test]
    async fn confirmed_rejection_at_release_keeps_checked_prefix_without_retry() {
        for elapsed in [Duration::ZERO, FINAL_BUDGET] {
            let (mut cfg, server) = mock(vec!["准备完成。", "还剩8天。"]).await;
            cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
            let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
            let text = "嗯，准备完成。还剩6天。";
            submit(&mut worker, "嗯，准备完成。", false).await;
            submit(&mut worker, text, false).await;
            let out = worker.finish_after(&cfg, text, elapsed).await;
            assert_eq!(out.result.text, "准备完成。还剩6天。");
            assert!(out.result.model_applied);
            assert!(out.result.discarded_text.is_none());
            assert_eq!(
                out.result.fallback_reason,
                Some(CorrectorFallbackReason::ContextProtectedTokenMismatch)
            );
            assert_eq!(server.await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn rejected_middle_turn_never_undoes_an_earlier_edit_on_timeout() {
        let (mut cfg, server) = mock(vec!["明天开会。", "上午8点。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "嗯，明天开会。", false).await;
        submit(&mut worker, "嗯，明天开会。上午9点。", false).await;
        let out = worker
            .finish_after(&cfg, "嗯，明天开会。上午9点。带电脑", FINAL_BUDGET)
            .await;
        assert_eq!(out.result.text, "明天开会。上午9点。带电脑");
        assert!(out.result.model_applied);
        assert!(out.result.discarded_text.is_none());
        assert_eq!(
            out.result.fallback_reason,
            Some(CorrectorFallbackReason::Timeout)
        );
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn rejected_preview_does_not_poison_the_next_turn() {
        let (mut cfg, server) = mock(vec!["上午8点。", "明天开会。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "上午9点", true).await;
        assert!(worker.output.borrow().draft.is_none());
        submit(&mut worker, "明天开会", true).await;
        let answer = worker.finish(&cfg, "明天开会。").await;
        assert_eq!(answer.result.text, "明天开会。");
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn expired_release_budget_preserves_a_verified_prefix_and_exact_raw_tail() {
        let (mut cfg, server) = mock(vec!["明天开会。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        submit(&mut worker, "嗯，明天开会。", false).await;
        let cache = worker.output.borrow().clone();
        for changed in [
            "后天开会。带电脑。",
            "嗯，明天开会。不对，取消。",
            "嗯，明天开会。嗯，不对，改成后天。",
        ] {
            let result = cache.timed_out(changed);
            assert_eq!(result.result.text, changed);
            assert!(!result.result.model_applied);
        }
        let out = worker
            .finish_after(&cfg, "嗯，明天开会。  记得带电脑", FINAL_BUDGET)
            .await;
        assert_eq!(out.result.text, "明天开会。  记得带电脑");
        assert!(out.result.model_applied);
        assert_eq!(
            out.result.fallback_reason,
            Some(CorrectorFallbackReason::Timeout)
        );
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn fresh_short_correction_keeps_its_wait_after_slow_asr() {
        let (mut cfg, server) = mock(vec!["上午开会。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let out = worker.finish_after(&cfg, "上午开会", FINAL_BUDGET).await;
        assert_eq!(out.result.text, "上午开会。");
        assert!(out.result.model_applied);
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_earlier_exact_preview_can_win_without_starting_a_late_request() {
        let (mut cfg, server) = mock(vec!["上午开会。", "下午开会。", "明天开会。"]).await;
        cfg.asr.volc_dictation_mode = VolcDictationMode::Adaptive;
        let mut worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        for source in ["上午开会", "下午开会", "明天开会"] {
            submit(&mut worker, source, true).await;
        }
        assert!(worker.output.borrow().split("上午开会。请带电脑").is_none());
        let out = worker.finish_after(&cfg, "上午开会", FINAL_BUDGET).await;
        assert_eq!(out.result.text, "上午开会。");
        assert!(out.result.model_applied);
        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn stalled_model_returns_exact_asr_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config();
        cfg.corrector.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let worker = Revision::start(cfg.clone(), &IntentSpec::Default).unwrap();
        let answer = worker.finish(&cfg, "明天开会").await;
        assert_eq!(answer.result.text, "明天开会");
        assert!(!answer.result.model_applied);
        assert_eq!(
            answer.result.fallback_reason,
            Some(CorrectorFallbackReason::Timeout)
        );
    }
}
