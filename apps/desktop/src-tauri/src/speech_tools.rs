//! Session-local vocabulary selection and explicit dictation shortcuts.
//! Scene keys and snippet bodies never enter the speech hints.
use lumen_dictionary::DictionaryEntry;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct SpeechTools {
    pub scenes: Vec<Scene>,
    pub snippets: Vec<Snippet>,
    pub local_review: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Scene {
    pub scope: String,
    pub terms: String,
    pub cleanup: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Snippet {
    pub trigger: String,
    pub body: String,
}

fn trigger(text: &str) -> &str {
    text.trim()
        .trim_end_matches(['。', '.', '！', '!', '？', '?'])
        .trim_end()
}

impl Scene {
    fn words(&self) -> impl Iterator<Item = &str> {
        self.terms
            .split([',', '，', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

impl SpeechTools {
    pub fn validate(&self) -> Result<(), String> {
        if self.scenes.len() > 100 || self.snippets.len() > 100 {
            return Err("场景和模板各最多 100 条".into());
        }
        let mut seen = HashSet::new();
        for s in &self.scenes {
            let key = s.scope.trim();
            if key.is_empty()
                || key != s.scope
                || key.len() > 256
                || !seen.insert(key.to_lowercase())
                || key.strip_prefix('@').is_some_and(|host| {
                    host.is_empty()
                        || host.split('.').any(|p| {
                            p.is_empty() || !p.chars().all(|c| c.is_alphanumeric() || c == '-')
                        })
                })
                || s.terms.len() > 2048
                || s.words().count() > 30
                || s.words().any(|w| w.chars().count() > 80)
                || (!s.cleanup.is_empty()
                    && lumen_prompts::CleanupLevel::parse(&s.cleanup).is_none())
            {
                return Err(
                    "检查场景名称、@域名、重复规则和整理强度。每组最多 30 个词，每词最多 80 字。"
                        .into(),
                );
            }
        }
        seen.clear();
        for s in &self.snippets {
            let key = trigger(&s.trigger);
            if key.chars().count() < 2
                || key.chars().count() > 64
                || !seen.insert(key.to_lowercase())
                || s.body.trim().is_empty()
                || s.body.chars().count() > 4096
            {
                return Err("口令需唯一且为 2–64 字，模板内容需为 1–4096 字。".into());
            }
        }
        Ok(())
    }

    pub fn scene(
        &self,
        bundle: Option<&str>,
        name: Option<&str>,
        domain: Option<&str>,
    ) -> Option<&Scene> {
        let site = domain.and_then(|host| {
            self.scenes.iter().find(|s| {
                s.scope
                    .strip_prefix('@')
                    .is_some_and(|h| h.eq_ignore_ascii_case(host.trim_end_matches('.')))
            })
        });
        site.or_else(|| {
            [bundle, name].into_iter().flatten().find_map(|key| {
                self.scenes
                    .iter()
                    .find(|s| !s.scope.starts_with('@') && s.scope.eq_ignore_ascii_case(key))
            })
        })
    }

    pub fn expansion(&self, raw: &str) -> Option<String> {
        let key = trigger(raw);
        self.snippets
            .iter()
            .find(|s| {
                !key.is_empty()
                    && key.eq_ignore_ascii_case(trigger(&s.trigger))
                    && !s.body.trim().is_empty()
            })
            .map(|s| s.body.clone())
    }
}

// Keep recent confirmations in the pool even when a few terms are used
// very often. Only explicitly confirmed entries may leave the application.
pub fn vocabulary(
    mut entries: Vec<DictionaryEntry>,
    scene: Option<&Scene>,
) -> Vec<DictionaryEntry> {
    entries.retain(|e| e.confirmed);
    entries.sort_by(|a, b| {
        b.updated_at.cmp(&a.updated_at).then_with(|| {
            a.term
                .as_deref()
                .map(str::trim)
                .cmp(&b.term.as_deref().map(str::trim))
        })
    });
    let mut pinned: Vec<_> = scene
        .into_iter()
        .flat_map(Scene::words)
        .map(DictionaryEntry::term)
        .collect();
    let mut frequent: Vec<_> = entries
        .iter()
        .filter(|e| e.hit_count > 0 && e.term.is_some())
        .collect();
    frequent.sort_by_key(|e| std::cmp::Reverse(e.hit_count));
    pinned.extend(frequent.into_iter().take(5).cloned());
    pinned.extend(entries);
    let mut seen = HashSet::new();
    pinned.retain(|e| {
        e.term
            .as_ref()
            .is_none_or(|t| seen.insert(t.trim().to_lowercase()))
    });
    pinned
}

pub fn hints(entries: &[DictionaryEntry]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|e| e.term.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(lumen_dictionary::REALTIME_HOTWORDS.max_terms)
        .map(str::to_owned)
        .collect()
}

pub fn turn_entries(entries: &[DictionaryEntry], text: &str) -> Vec<DictionaryEntry> {
    let lower = text.to_lowercase();
    let mut result = Vec::new();
    for e in entries.iter().filter(|e| e.confirmed) {
        let mention = e
            .term
            .as_ref()
            .or(e.from_text.as_ref())
            .is_some_and(|w| !w.trim().is_empty() && lower.contains(&w.to_lowercase()));
        if mention || (e.term.is_some() && result.len() < 12) {
            result.push(e.clone());
        }
    }
    result
}

pub fn preserves_names(raw: &str, edited: &str, entries: &[DictionaryEntry]) -> bool {
    fn counts(text: &str) -> std::collections::HashMap<&str, usize> {
        let mut counts = std::collections::HashMap::new();
        for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            if word.len() >= 2
                && word.bytes().any(|b| b.is_ascii_alphabetic())
                && (word.bytes().filter(u8::is_ascii_uppercase).count() >= 2
                    || word.contains('_')
                    || word.bytes().any(|b| b.is_ascii_digit()))
            {
                *counts.entry(word).or_default() += 1;
            }
        }
        counts
    }
    if counts(raw) != counts(edited) {
        let mut canonical = raw.to_owned();
        for rule in entries.iter().filter(|e| e.confirmed) {
            if let (Some(from), Some(to)) = (rule.from_text.as_deref(), rule.to_text.as_deref()) {
                if !from.is_empty()
                    && !to.is_empty()
                    && unique_word(raw, from)
                    && unique_word(edited, to)
                    && lumen_corrector::safe_alias_change(from, to)
                {
                    canonical = canonical.replacen(from, to, 1);
                }
            }
        }
        if counts(&canonical) != counts(edited) {
            return false;
        }
    }
    entries
        .iter()
        .filter_map(|e| e.term.as_deref())
        .filter(|t| t.chars().count() >= 2 && raw.contains(t))
        .all(|t| raw.matches(t).count() == edited.matches(t).count())
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub text: String,
    pub start: usize,
    pub end: usize,
}

pub fn segments(payload: &serde_json::Value) -> Vec<Segment> {
    let Some(rows) = payload
        .pointer("/result/utterances")
        .and_then(|v| v.as_array())
    else {
        return vec![];
    };
    rows.iter()
        .rev()
        .take(128)
        .filter_map(|row| {
            let text = row.get("text")?.as_str()?.trim();
            let sample = |key: &str| {
                usize::try_from(row.get(key)?.as_u64()?)
                    .ok()?
                    .checked_mul(16)
            };
            let start = sample("start_time")?;
            let end = sample("end_time")?;
            if text.is_empty() || text.len() > 2048 || end <= start || end - start > 16_000 * 12 {
                return None;
            }
            Some(Segment {
                text: text.to_owned(),
                start,
                end,
            })
        })
        .collect()
}

fn unique_word(text: &str, term: &str) -> bool {
    let Some((left, right)) = text.split_once(term) else {
        return false;
    };
    let identifier = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !right.contains(term)
        && !(term.starts_with(identifier) && left.ends_with(identifier))
        && !(term.ends_with(identifier) && right.starts_with(identifier))
}

pub struct Review {
    pub from: String,
    pub to: String,
    pub range: std::ops::Range<usize>,
}
pub fn review(
    raw: &str,
    entries: &[DictionaryEntry],
    parts: &[Segment],
    len: usize,
) -> Option<Review> {
    let mut matches = entries.iter().filter(|e| e.confirmed).filter_map(|e| {
        let from = e.from_text.as_deref()?.trim();
        let to = e.to_text.as_deref()?.trim();
        (from.chars().count() >= 2
            && from != to
            && !to.is_empty()
            && !raw.contains(to)
            && unique_word(raw, from)
            && !from.chars().chain(to.chars()).any(char::is_numeric)
            && lumen_corrector::safe_alias_change(from, to))
        .then_some((from, to))
    });
    let (from, to) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let range = if !parts.is_empty() {
        let mut matching = parts
            .iter()
            .filter(|p| p.text.contains(from) && raw.contains(&p.text));
        let part = matching.next()?;
        if matching.next().is_some() || part.end > len {
            return None;
        }
        part.start.saturating_sub(2400)..(part.end + 2400).min(len)
    } else if len <= 12 * 16_000 && len > 0 {
        0..len
    } else {
        return None;
    };
    Some(Review {
        from: from.into(),
        to: to.into(),
        range,
    })
}
impl Review {
    pub fn apply(&self, raw: &str, other: &str) -> Option<String> {
        if other.contains(&self.from) || !unique_word(other, &self.to) {
            return None;
        }
        let candidate = raw.replacen(&self.from, &self.to, 1);
        if !lumen_corrector::safe_alias_change(raw, &candidate) {
            return None;
        }
        Some(candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> SpeechTools {
        SpeechTools {
            scenes: vec![
                Scene {
                    scope: "example.editor".into(),
                    terms: "OrchidDB，云舟".into(),
                    cleanup: "light".into(),
                },
                Scene {
                    scope: "@notes.example.org".into(),
                    terms: "青岩".into(),
                    cleanup: "medium".into(),
                },
            ],
            snippets: vec![Snippet {
                trigger: "插入大纲".into(),
                body: "摘要\n\n进展\n下一步".into(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn exact_domain_wins_over_bundle_and_never_matches_a_suffix_attack() {
        let cfg = tools();
        cfg.validate().unwrap();
        let pick = |domain: &str| {
            cfg.scene(Some("example.editor"), None, Some(domain))
                .unwrap()
                .terms
                .clone()
        };
        assert_eq!(pick("NOTES.example.org."), "青岩");
        assert_eq!(pick("notes.example.org.invalid"), "OrchidDB，云舟");
        assert!(cfg
            .scene(None, None, Some("evilnotes.example.org"))
            .is_none());
        assert!(cfg.scene(None, None, None).is_none());
        let mut bad = cfg.clone();
        bad.scenes[0].scope = "@notes.example.org/private".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn scenes_rank_before_frequent_and_recent_entries_without_cross_site_leaks() {
        let mut common = DictionaryEntry::term("河谷");
        common.hit_count = 8;
        let mut hidden = DictionaryEntry::term("未确认");
        hidden.confirmed = false;
        let mut entries = vec![common, hidden, DictionaryEntry::term("orchiddb")];
        entries.extend((0..50).map(|i| DictionaryEntry::term(format!("新词{i}"))));
        let cfg = tools();
        let selected = hints(&vocabulary(
            entries,
            cfg.scene(None, Some("example.editor"), None),
        ));
        assert_eq!(&selected[..3], ["OrchidDB", "云舟", "河谷"]);
        assert_eq!(selected.len(), 30);
        assert!(!selected
            .iter()
            .any(|s| ["青岩", "未确认", "orchiddb"].contains(&s.as_str())));
    }

    #[test]
    fn templates_use_only_the_complete_spoken_trigger_and_roundtrip() {
        let mut cfg = tools();
        let output = crate::config::OutputConfig {
            speech_tools: cfg.clone(),
            ..Default::default()
        };
        let roundtrip: crate::config::OutputConfig =
            toml::from_str(&toml::to_string(&output).unwrap()).unwrap();
        assert_eq!(roundtrip.speech_tools, cfg);
        assert_eq!(cfg.expansion(" 插入大纲。 ").unwrap(), cfg.snippets[0].body);
        assert_eq!(cfg.expansion("不要插入大纲"), None);
        assert_eq!(cfg.expansion("插入大纲后再开会"), None);
        cfg.snippets.push(Snippet {
            trigger: "插入大纲！".into(),
            body: "重复".into(),
        });
        assert!(cfg.validate().is_err());
        assert_eq!(
            toml::from_str::<crate::config::OutputConfig>("")
                .unwrap()
                .speech_tools,
            SpeechTools::default()
        );
    }

    #[test]
    fn protect_word_identity_and_count() {
        let rules = [DictionaryEntry::replacement("sequel", "SQL")];
        assert!(preserves_names("使用sequel", "使用SQL", &rules));
        assert!(!preserves_names("使用sequel", "使用SQL API", &rules));
        let entries = [DictionaryEntry::term("星河")];
        for changed in [
            "换成星河 AB",
            "换成银河 API",
            "换成星河 API API",
            "换成星河 api",
        ] {
            assert!(!preserves_names("换成星河 API", changed, &entries));
        }
        assert!(preserves_names("嗯，星河API。", "星河 API。", &entries));
        assert!(!preserves_names("用a_5", "用a_6", &[]));
    }

    #[test]
    fn second_pass_needs_one_rule_one_segment_and_independent_confirmation() {
        assert!(!unique_word("myAPI", "API"));
        assert!(!unique_word("API_KEY", "API"));
        assert!(unique_word("打开API。", "API"));
        let rules = [DictionaryEntry::replacement("星合", "星河")];
        let raw = "周五去星合开会。";
        let rows = segments(&serde_json::json!({"result":{"utterances":[
            {"start_time":3000,"end_time":5500,"text":raw},
            {"start_time":9000,"end_time":8000,"text":"invalid"}
        ]}}));
        assert_eq!(rows.len(), 1);
        let plan = review(raw, &rules, &rows, 400000).unwrap();
        assert_eq!(plan.range, 45600..90400);
        assert_eq!(plan.apply(raw, "我听到星河").unwrap(), "周五去星河开会。");
        assert!(plan.apply(raw, "星合还是星河").is_none());
        assert!(plan.apply(raw, "开会").is_none());
        assert!(review(raw, &rules, &[], 400000).is_none());
        assert!(review(raw, &rules, &[], 16000).is_some());
        assert!(review("星合星合", &rules, &[], 16000).is_none());
        assert!(review(
            "不要发送",
            &[DictionaryEntry::replacement("不要", "需要")],
            &[],
            16000
        )
        .is_none());
        assert!(review(
            "预算30",
            &[DictionaryEntry::replacement("30", "40")],
            &[],
            16000
        )
        .is_none());
    }
}
