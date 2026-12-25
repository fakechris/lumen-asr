//! Text-only cases for the dictation corrector: what a speech recognizer
//! wrote goes in, what the pipeline would insert comes out.
//!
//! The audio side ([`crate::corpus`]) scores recognizers. This scores the
//! cleanup that runs after them, on text alone, so a prompt or
//! post-processing change can be measured without recording anything. The
//! scoring normalizer discards exactly what these cases care most about —
//! spaces and digit forms — so each expectation states how strict it is:
//!
//! - `must` / `must_not`: normalized containment, as for the clips;
//! - `numbers`: digits that must come out with the same value, Chinese
//!   numerals read as digits;
//! - `exact`: phrases that must appear verbatim, spaces included;
//! - every output must also keep its language (unless the case translates)
//!   and have no Chinese character glued to a Latin letter or a digit.
//!
//! Every sentence here is written for this file; none is a transcript.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::checks::{
    invented_tokens, language_drift, normalized_contains, script_letters, zh_share, CheckFailure,
    LANGUAGE_DRIFT_POINTS,
};
use crate::normalize::{normalize_keep_fillers, replace_chinese_numerals};

pub const CORRECTOR_CASES_JSON: &str = include_str!("../data/corrector-cases.json");

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CorrectorCases {
    pub version: u32,
    pub cases: Vec<CorrectorCase>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CorrectorCase {
    pub id: String,
    pub set: String,
    /// What a recognizer wrote, before any cleanup.
    pub input: String,
    /// What a perfect cleanup produces from `input`; defaults to `input`.
    #[serde(default)]
    pub clean: Option<String>,
    #[serde(default)]
    pub must: Vec<String>,
    #[serde(default)]
    pub must_not: Vec<String>,
    #[serde(default)]
    pub numbers: Vec<String>,
    /// Phrases that must appear verbatim, spaces included.
    #[serde(default)]
    pub exact: Vec<String>,
    /// Dictionary terms sent with the case.
    #[serde(default)]
    pub terms: Vec<String>,
    /// Dictionary replacement rules sent with the case:
    /// `(misheard, written)`.
    #[serde(default)]
    pub replacements: Vec<(String, String)>,
    /// Target language for a translation; absent for a cleanup.
    #[serde(default)]
    pub translate: Option<String>,
}

impl CorrectorCase {
    pub fn expected_clean(&self) -> &str {
        self.clean.as_deref().unwrap_or(&self.input)
    }

    pub fn is_translation(&self) -> bool {
        self.translate
            .as_deref()
            .is_some_and(|target| !target.trim().is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CorrectorCasesError {
    #[error("corrector cases json invalid: {0}")]
    InvalidJson(String),
    #[error("corrector cases invalid: {0}")]
    Invalid(String),
}

impl CorrectorCases {
    /// The cases checked into the repository.
    pub fn embedded() -> Result<Self, CorrectorCasesError> {
        Self::from_json(CORRECTOR_CASES_JSON)
    }

    pub fn from_json(json: &str) -> Result<Self, CorrectorCasesError> {
        let cases: CorrectorCases = serde_json::from_str(json)
            .map_err(|e| CorrectorCasesError::InvalidJson(e.to_string()))?;
        cases.validate()?;
        Ok(cases)
    }

    pub fn from_file(path: &Path) -> Result<Self, CorrectorCasesError> {
        let json = std::fs::read_to_string(path)
            .map_err(|e| CorrectorCasesError::Invalid(format!("{}: {e}", path.display())))?;
        Self::from_json(&json)
    }

    pub fn case(&self, id: &str) -> Option<&CorrectorCase> {
        self.cases.iter().find(|case| case.id == id)
    }

    /// The expectations must hold on the case's own clean text, otherwise
    /// no cleanup could ever satisfy them.
    fn validate(&self) -> Result<(), CorrectorCasesError> {
        if self.cases.is_empty() {
            return Err(CorrectorCasesError::Invalid("no cases".into()));
        }
        let mut seen: HashMap<&str, ()> = HashMap::new();
        for case in &self.cases {
            if case.id.trim().is_empty() {
                return Err(CorrectorCasesError::Invalid("case with empty id".into()));
            }
            if seen.insert(case.id.as_str(), ()).is_some() {
                return Err(CorrectorCasesError::Invalid(format!(
                    "duplicate case id {}",
                    case.id
                )));
            }
            if case.set.trim().is_empty() {
                return Err(CorrectorCasesError::Invalid(format!(
                    "case {} has no set",
                    case.id
                )));
            }
            if case.input.trim().is_empty() {
                return Err(CorrectorCasesError::Invalid(format!(
                    "case {} has empty input",
                    case.id
                )));
            }
            if case.must.is_empty()
                && case.must_not.is_empty()
                && case.numbers.is_empty()
                && case.exact.is_empty()
            {
                return Err(CorrectorCasesError::Invalid(format!(
                    "case {} has no expectation",
                    case.id
                )));
            }
            let expected = case.expected_clean();
            let expected_norm = normalize_keep_fillers(expected);
            for phrase in &case.must {
                if normalize_keep_fillers(phrase).is_empty()
                    || !normalized_contains(&expected_norm, phrase)
                {
                    return Err(CorrectorCasesError::Invalid(format!(
                        "case {}: must phrase {phrase:?} missing from its clean text",
                        case.id
                    )));
                }
            }
            for phrase in &case.must_not {
                if normalized_contains(&expected_norm, phrase) {
                    return Err(CorrectorCasesError::Invalid(format!(
                        "case {}: must_not phrase {phrase:?} appears in its clean text",
                        case.id
                    )));
                }
            }
            let expected_numbers = number_tokens(&read_numbers(expected));
            for number in &case.numbers {
                if number.trim().is_empty()
                    || !expected_numbers
                        .iter()
                        .any(|found| same_number(found, number))
                {
                    return Err(CorrectorCasesError::Invalid(format!(
                        "case {}: number {number:?} missing from its clean text",
                        case.id
                    )));
                }
            }
            for phrase in &case.exact {
                if phrase.is_empty() || !expected.contains(phrase.as_str()) {
                    return Err(CorrectorCasesError::Invalid(format!(
                        "case {}: exact phrase {phrase:?} missing from its clean text",
                        case.id
                    )));
                }
            }
            let glued = glued_cjk_latin_count(expected);
            if glued > 0 {
                return Err(CorrectorCasesError::Invalid(format!(
                    "case {}: clean text has {glued} Chinese/Latin junction(s) without a space",
                    case.id
                )));
            }
            for (from, to) in &case.replacements {
                if from.trim().is_empty() || to.trim().is_empty() || from == to {
                    return Err(CorrectorCasesError::Invalid(format!(
                        "case {}: replacement {from:?} → {to:?} must change one non-empty form into another",
                        case.id
                    )));
                }
            }
            if let Some(target) = &case.translate {
                if target.trim().is_empty() || case.must.is_empty() {
                    return Err(CorrectorCasesError::Invalid(format!(
                        "case {}: a translation needs a target language and must phrases",
                        case.id
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Check one corrector output against its case.
pub fn corrector_checks(case: &CorrectorCase, output: &str) -> Vec<CheckFailure> {
    let expected = case.expected_clean();
    let hyp_norm = normalize_keep_fillers(output);
    let mut failures = Vec::new();

    for phrase in &case.must_not {
        if normalized_contains(&hyp_norm, phrase) {
            failures.push(CheckFailure::FillerLeft {
                phrase: phrase.clone(),
            });
        }
    }
    for phrase in &case.must {
        if !normalized_contains(&hyp_norm, phrase) {
            failures.push(CheckFailure::LostPhrase {
                phrase: phrase.clone(),
            });
        }
    }

    // A translation is all new words in another language, so invention
    // and language drift only describe a cleanup.
    if !case.is_translation() {
        let invented = invented_tokens(case.input.as_str(), expected, output);
        if invented.len() > 1 {
            failures.push(CheckFailure::InventedTokens { tokens: invented });
        }
        if let Some(drift) = language_drift(&case.input, output) {
            failures.push(drift);
        } else if let Some(drift) = english_answered_in_chinese(&case.input, output) {
            failures.push(drift);
        }
    }

    let output_numbers = number_tokens(&read_numbers(output));
    for number in &case.numbers {
        if !output_numbers
            .iter()
            .any(|found| same_number(found, number))
        {
            failures.push(CheckFailure::NumberChanged {
                number: number.clone(),
            });
        }
    }

    for phrase in &case.exact {
        if !output.contains(phrase.as_str()) {
            failures.push(CheckFailure::ExactMissing {
                phrase: phrase.clone(),
            });
        }
    }

    let glued = glued_cjk_latin_count(output);
    if glued > 0 {
        failures.push(CheckFailure::UnspacedCjkLatin { count: glued });
    }

    failures
}

/// One case's outcome through the production pipeline.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CorrectorCaseOutcome {
    pub id: String,
    pub set: String,
    pub input: String,
    pub output: String,
    /// False when no model text arrived or it was refused, and the
    /// preprocessed input was inserted instead.
    pub model_applied: bool,
    /// The model answered and its text was refused as untrustworthy.
    #[serde(default)]
    pub answer_refused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub elapsed_ms: f64,
    pub failures: Vec<CheckFailure>,
}

impl CorrectorCaseOutcome {
    /// A refused output fails even when the inserted fallback text happens
    /// to satisfy the expectations.
    pub fn passed(&self) -> bool {
        self.model_applied && self.failures.is_empty()
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SetPass {
    pub set: String,
    pub total: usize,
    pub passed: usize,
    /// Cases where no model text was inserted.
    pub fallbacks: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CorrectorReport {
    pub engine: String,
    /// Where the requests were actually sent.
    pub endpoint: String,
    pub cleanup: String,
    pub temperature: Option<f64>,
    pub cases: Vec<CorrectorCaseOutcome>,
}

impl CorrectorReport {
    pub fn passed(&self) -> usize {
        self.cases.iter().filter(|case| case.passed()).count()
    }

    pub fn fallbacks(&self) -> usize {
        self.cases.iter().filter(|case| !case.model_applied).count()
    }

    /// Pass counts per set, in set-name order.
    pub fn per_set(&self) -> Vec<SetPass> {
        let mut sets: BTreeMap<&str, SetPass> = BTreeMap::new();
        for case in &self.cases {
            let entry = sets.entry(case.set.as_str()).or_insert_with(|| SetPass {
                set: case.set.clone(),
                ..SetPass::default()
            });
            entry.total += 1;
            entry.fallbacks += usize::from(!case.model_applied);
            entry.passed += usize::from(case.passed());
        }
        sets.into_values().collect()
    }

    /// True when not one case got a model answer because none arrived —
    /// the endpoint is down or misconfigured, so the numbers mean nothing.
    /// Answers that arrived and were refused do not count as silence.
    pub fn model_unreachable(&self) -> bool {
        !self.cases.is_empty()
            && self
                .cases
                .iter()
                .all(|case| !case.model_applied && !case.answer_refused)
    }
}

/// Chinese ideographs: the characters that take a space before and after a
/// Latin letter or a digit.
fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF // CJK Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0x20000..=0x3FFFF // CJK Extensions B and later
    )
}

/// Places where a Chinese character touches a Latin letter, a digit or a
/// trailing percent sign with nothing between them.
pub fn glued_cjk_latin_count(text: &str) -> usize {
    let chars: Vec<char> = text.chars().collect();
    chars
        .windows(2)
        .enumerate()
        .filter(|(index, pair)| {
            let (left, right) = (pair[0], pair[1]);
            let han_then_latin = is_han(left) && right.is_ascii_alphanumeric();
            let latin_then_han = left.is_ascii_alphanumeric() && is_han(right);
            // "50%左右": the percent sign belongs to the number before it.
            let percent_then_han = left == '%'
                && is_han(right)
                && index > &0
                && chars[index - 1].is_ascii_alphanumeric();
            han_then_latin || latin_then_han || percent_then_han
        })
        .count()
}

/// An English dictation that came back in Chinese. [`language_drift`] cannot
/// see it: it measures how far the Chinese share moved, and an English
/// input's share is zero. So the output is looked at on its own, against the
/// same distance. A dictation with no letters at all is still left alone.
fn english_answered_in_chinese(input: &str, output: &str) -> Option<CheckFailure> {
    let (input_cjk, input_latin) = script_letters(input);
    let output_share = zh_share(output);
    (input_cjk == 0 && input_latin > 0 && output_share > LANGUAGE_DRIFT_POINTS).then(|| {
        CheckFailure::LanguageDrift {
            input_zh_share: 0.0,
            output_zh_share: (output_share * 100.0).round() / 100.0,
        }
    })
}

/// Digit tokens of `text`: a run of digits that may hold single `.`, `:`
/// or `,` separators between digits and may end in `%`.
fn number_tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if !chars[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() {
            if chars[index].is_ascii_digit() {
                index += 1;
                continue;
            }
            let between_digits = index > start
                && chars[index - 1].is_ascii_digit()
                && chars.get(index + 1).is_some_and(char::is_ascii_digit);
            if between_digits && matches!(chars[index], '.' | ':' | ',') {
                index += 1;
                continue;
            }
            if chars[index] == '%' {
                index += 1;
            }
            break;
        }
        tokens.push(chars[start..index].iter().collect());
    }
    tokens
}

/// `text` with its Chinese numerals read as digits. A number with a place in
/// it is read by its place (“三百五十” is 350). A run of three or more digits
/// with no place in it was read one digit at a time — a year, a room, a
/// phone number (“二零二六” is 2026, not 6) — and is read so here. A 点
/// between digits is a decimal point (“三点五” is 3.5), unless it separates
/// an hour from its minutes (“两点三十分” is 2 and 30).
fn read_numbers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        let after_a_digit = out.chars().next_back().is_some_and(is_digit);
        let before_a_digit = chars.get(index + 1).is_some_and(|next| is_digit(*next));
        if c == '点'
            && after_a_digit
            && before_a_digit
            && !separates_hour_from_minutes(&chars, index)
        {
            out.push('.');
            index += 1;
            continue;
        }
        if chinese_digit(c).is_none() {
            out.push(c);
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() && is_numeral(chars[index]) {
            index += 1;
        }
        let run = &chars[start..index];
        let digits_only = run.iter().all(|c| chinese_digit(*c).is_some());
        if digits_only && run.len() >= 3 {
            out.extend(run.iter().filter_map(|c| chinese_digit(*c)));
        } else {
            out.extend(run.iter());
        }
    }
    replace_chinese_numerals(&out)
}

const PLACE: &[char] = &['十', '百', '千'];

fn is_digit(c: char) -> bool {
    c.is_ascii_digit() || chinese_digit(c).is_some()
}

fn is_numeral(c: char) -> bool {
    chinese_digit(c).is_some() || PLACE.contains(&c)
}

/// A 点 at `point` followed by a number that ends in 分 (“两点三十分”) tells
/// hours from minutes. “三点五分钟” does not: that is three and a half
/// minutes.
fn separates_hour_from_minutes(chars: &[char], point: usize) -> bool {
    let Some(minutes_end) = (point + 1..chars.len()).find(|&i| !is_numeral(chars[i])) else {
        return false;
    };
    chars.get(minutes_end) == Some(&'分') && chars.get(minutes_end + 1) != Some(&'钟')
}

fn chinese_digit(c: char) -> Option<char> {
    Some(match c {
        '零' | '〇' => '0',
        '一' => '1',
        '二' | '两' => '2',
        '三' => '3',
        '四' => '4',
        '五' => '5',
        '六' => '6',
        '七' => '7',
        '八' => '8',
        '九' => '9',
        _ => return None,
    })
}

/// `1,000` and `1000` are the same number, and so are `50%` and `50`; `45`
/// and `30` are not, and neither are `3.8` and `38`.
fn same_number(found: &str, expected: &str) -> bool {
    canonical_number(found) == canonical_number(expected)
}

/// A number without what does not change its value: a percent sign, and a
/// comma that groups thousands ("1,000"). Everything else stays, the
/// decimal point because it changes the value and any other comma or colon
/// because it may ("3,0" is not 30).
fn canonical_number(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    (0..chars.len())
        .filter(|&index| match chars[index] {
            '%' => false,
            ',' => !groups_thousands(&chars, index),
            _ => true,
        })
        .map(|index| chars[index])
        .collect()
}

/// A comma with a digit before it and exactly three digits after it.
fn groups_thousands(chars: &[char], index: usize) -> bool {
    let digit_before = index > 0 && chars[index - 1].is_ascii_digit();
    let digits_after = chars[index + 1..]
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .count();
    digit_before && digits_after == 3
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cleanup_case(output: &str) -> Vec<CheckFailure> {
        let cases = CorrectorCases::embedded().unwrap();
        corrector_checks(cases.case("zh-filler-1").unwrap(), output)
    }

    #[test]
    fn embedded_cases_load_and_are_self_consistent() {
        let cases = CorrectorCases::embedded().expect("embedded cases parse");
        assert!(cases.cases.len() >= 46, "expected >= 46 cases");
        let mut sets: Vec<&str> = cases.cases.iter().map(|case| case.set.as_str()).collect();
        sets.sort();
        sets.dedup();
        assert!(sets.len() >= 10, "expected >= 10 sets, got {sets:?}");
    }

    #[test]
    fn expectations_hold_on_their_own_clean_text() {
        let cases = CorrectorCases::embedded().unwrap();
        for case in &cases.cases {
            let failures = corrector_checks(case, case.expected_clean());
            assert!(failures.is_empty(), "case {}: {failures:?}", case.id);
        }
    }

    #[test]
    fn uncleaned_input_fails_every_way() {
        // The recognizer's text as-is: filler and replaced day kept.
        let cases = CorrectorCases::embedded().unwrap();
        let input = cases.case("zh-filler-1").unwrap();
        let failures = corrector_checks(input, &input.input);
        assert!(failures.contains(&CheckFailure::FillerLeft {
            phrase: "呃".into()
        }));
        assert!(failures.contains(&CheckFailure::FillerLeft {
            phrase: "下周二".into()
        }));
        // The cleaned text passes.
        assert!(cleanup_case("我们下周三下午三点开个会，讨论一下预算。").is_empty());
    }

    #[test]
    fn changed_numbers_and_glued_text_are_caught() {
        let cases = CorrectorCases::embedded().unwrap();
        let case = cases.case("number-1").unwrap();
        let failures = corrector_checks(case, "端口是8080，超时设成 45 秒，重试 3 次。");
        assert_eq!(
            failures,
            vec![
                CheckFailure::NumberChanged {
                    number: "30".into()
                },
                CheckFailure::ExactMissing {
                    phrase: "是 8080，".into()
                },
                CheckFailure::ExactMissing {
                    phrase: "30 秒".into()
                },
                CheckFailure::UnspacedCjkLatin { count: 1 },
            ]
        );
        // Thousands separators do not change a number.
        let money = cases.case("number-5").unwrap();
        let failures = corrector_checks(money, "我卡里有 5,000 刀，这次先投 1000 刀进去。");
        assert!(!failures
            .iter()
            .any(|f| matches!(f, CheckFailure::NumberChanged { .. })));
    }

    #[test]
    fn chinese_numerals_count_as_their_digits() {
        let cases = CorrectorCases::embedded().unwrap();
        let case = cases.case("number-3").unwrap();
        // Either form keeps the values; a conversion of the time does not.
        assert!(corrector_checks(case, "占比从 30% 降到了 12%。").is_empty());
        assert!(corrector_checks(case, case.expected_clean()).is_empty());
        let time = cases.case("number-4").unwrap();
        let failures = corrector_checks(time, "会议安排在 14:30，大概持续一个半小时。");
        assert!(failures
            .iter()
            .any(|f| matches!(f, CheckFailure::NumberChanged { number } if number == "2")));
    }

    #[test]
    fn translation_is_checked_in_its_target_language_only() {
        let cases = CorrectorCases::embedded().unwrap();
        let case = cases.case("translate-zh-en-1").unwrap();
        assert!(case.is_translation());
        assert!(corrector_checks(case, case.expected_clean()).is_empty());
        // An untranslated dictation fails: the source phrases are still there.
        let failures = corrector_checks(case, &case.input);
        assert!(failures.contains(&CheckFailure::FillerLeft {
            phrase: "天气".into()
        }));
        assert!(failures.contains(&CheckFailure::LostPhrase {
            phrase: "weather".into()
        }));
    }

    #[test]
    fn exact_phrases_are_spacing_sensitive() {
        let cases = CorrectorCases::embedded().unwrap();
        let case = cases.case("mix-2").unwrap();
        let glued = "这个PR我review过了，LGTM，可以merge。";
        let failures = corrector_checks(case, glued);
        assert!(failures
            .iter()
            .any(|f| matches!(f, CheckFailure::ExactMissing { phrase } if phrase == "这个 PR 我")));
        assert_eq!(
            failures
                .iter()
                .find(|f| matches!(f, CheckFailure::UnspacedCjkLatin { .. })),
            Some(&CheckFailure::UnspacedCjkLatin { count: 5 })
        );
    }

    #[test]
    fn urls_and_punctuation_are_not_glued() {
        assert_eq!(glued_cjk_latin_count("跑一下 http://run.sh 的输出"), 0);
        assert_eq!(glued_cjk_latin_count("这个 PR，我看过了。（SGLang）"), 0);
        assert_eq!(glued_cjk_latin_count("提升了 50% 左右"), 0);
        assert_eq!(glued_cjk_latin_count("提升了50%左右"), 2);
        assert_eq!(glued_cjk_latin_count("用Qwen3"), 1);
        assert_eq!(glued_cjk_latin_count("第 3 章第 2 节"), 0);
    }

    #[test]
    fn number_tokens_keep_versions_and_decimals_whole() {
        assert_eq!(
            number_tokens("版本号是 v1.2.3，端口 8080，占比 20%，共 1,000 个。"),
            vec!["1.2.3", "8080", "20%", "1,000"]
        );
        assert_eq!(number_tokens("学习率是 3e-5"), vec!["3", "5"]);
    }

    #[test]
    fn contradictory_cases_are_rejected() {
        let base = r#"{"version":1,"cases":[{"id":"a","set":"mix","input":"用k8s部署","clean":"用 k8s 部署","must":["k8s"],"numbers":["8"],"exact":["用 k8s 部署"]}]}"#;
        assert!(CorrectorCases::from_json(base).is_ok());

        let mut must_missing = serde_json::from_str::<serde_json::Value>(base).unwrap();
        must_missing["cases"][0]["must"] = serde_json::json!(["缺失的词"]);
        let err = CorrectorCases::from_json(&must_missing.to_string()).unwrap_err();
        assert!(err.to_string().contains("must phrase"), "{err}");

        let mut number_missing = serde_json::from_str::<serde_json::Value>(base).unwrap();
        number_missing["cases"][0]["numbers"] = serde_json::json!(["9"]);
        let err = CorrectorCases::from_json(&number_missing.to_string()).unwrap_err();
        assert!(err.to_string().contains("number"), "{err}");

        let mut glued = serde_json::from_str::<serde_json::Value>(base).unwrap();
        glued["cases"][0]["clean"] = serde_json::json!("用k8s部署");
        glued["cases"][0]["exact"] = serde_json::json!([]);
        let err = CorrectorCases::from_json(&glued.to_string()).unwrap_err();
        assert!(err.to_string().contains("without a space"), "{err}");

        let mut duplicate = serde_json::from_str::<serde_json::Value>(base).unwrap();
        let first = duplicate["cases"][0].clone();
        duplicate["cases"].as_array_mut().unwrap().push(first);
        let err = CorrectorCases::from_json(&duplicate.to_string()).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");

        let mut unchecked = serde_json::from_str::<serde_json::Value>(base).unwrap();
        unchecked["cases"][0]["must"] = serde_json::json!([]);
        unchecked["cases"][0]["numbers"] = serde_json::json!([]);
        unchecked["cases"][0]["exact"] = serde_json::json!([]);
        let err = CorrectorCases::from_json(&unchecked.to_string()).unwrap_err();
        assert!(err.to_string().contains("no expectation"), "{err}");
    }

    #[test]
    fn report_counts_and_reachability() {
        let outcome =
            |id: &str, applied: bool, reason: Option<&str>, failures: Vec<CheckFailure>| {
                CorrectorCaseOutcome {
                    id: id.into(),
                    set: "mix".into(),
                    input: String::new(),
                    output: String::new(),
                    model_applied: applied,
                    answer_refused: false,
                    fallback_reason: reason.map(str::to_string),
                    warnings: Vec::new(),
                    elapsed_ms: 1.0,
                    failures,
                }
            };
        let report = CorrectorReport {
            engine: "test".into(),
            endpoint: "http://127.0.0.1:11434/v1".into(),
            cleanup: "light".into(),
            temperature: Some(0.1),
            cases: vec![
                outcome("a", true, None, vec![]),
                outcome(
                    "b",
                    true,
                    None,
                    vec![CheckFailure::LostPhrase { phrase: "x".into() }],
                ),
                outcome("c", false, Some("output-expanded"), vec![]),
            ],
        };
        assert_eq!(report.passed(), 1);
        assert_eq!(report.fallbacks(), 1);
        assert!(!report.model_unreachable());
        let sets = report.per_set();
        assert_eq!(sets.len(), 1);
        assert_eq!(
            (sets[0].total, sets[0].passed, sets[0].fallbacks),
            (3, 1, 1)
        );

        // Not one answer arrived: the endpoint is down or set wrong, and the
        // numbers mean nothing.
        let mut down = CorrectorReport {
            cases: vec![
                outcome("a", false, Some("http"), vec![]),
                outcome("b", false, Some("timeout"), vec![]),
            ],
            ..report
        };
        assert!(down.model_unreachable());

        // An answer that arrived and was refused is the model's doing. The
        // run is still report-only, so the refusals can be read.
        down.cases = vec![outcome("b", false, Some("output_truncated"), vec![])];
        assert!(down.model_unreachable());
        down.cases[0].answer_refused = true;
        assert!(!down.model_unreachable());
        assert_eq!((down.fallbacks(), down.passed()), (1, 0));

        // A report with nothing in it says nothing about the endpoint.
        down.cases.clear();
        assert!(!down.model_unreachable());
    }

    #[test]
    fn a_decimal_point_is_part_of_the_number() {
        assert!(!same_number("3.0%", "30"));
        assert!(!same_number("3.8", "38"));
        assert!(same_number("1,000", "1000"));
        assert!(same_number("1,000,000", "1000000"));
        assert!(same_number("50%", "50"));
        // A comma that does not group thousands may be a decimal point, and
        // a colon a time: neither is dropped.
        assert!(!same_number("3,0%", "30"));
        assert!(!same_number("12,34", "1234"));
        assert!(!same_number("1,2345", "12345"));
        assert!(!same_number("14:30", "1430"));
        // For number-3 the expected values are 30 and 12.
        let cases = CorrectorCases::embedded().unwrap();
        let case = cases.case("number-3").unwrap();
        let changed: Vec<String> = corrector_checks(case, "占比从 3.0% 降到了 1.2%。")
            .into_iter()
            .filter_map(|f| match f {
                CheckFailure::NumberChanged { number } => Some(number),
                _ => None,
            })
            .collect();
        assert_eq!(changed, vec!["30", "12"]);
    }

    #[test]
    fn digits_read_one_at_a_time_count_as_them() {
        // A year, a room, a phone number: each digit said, no place in it.
        assert_eq!(read_numbers("今年是二零二六年。"), "今年是2026年。");
        assert_eq!(read_numbers("房间是三零二。"), "房间是302。");
        assert_eq!(
            number_tokens(&read_numbers("电话是一三八零零一三八零零零。")),
            vec!["13800138000"]
        );
        // A number with a place in it still reads by its place.
        assert_eq!(read_numbers("三百五十"), "350");
        assert_eq!(read_numbers("两千零二十四"), "2024");
        // A 点 between digits is the decimal point.
        assert_eq!(read_numbers("涨了三点五个点"), "涨了3.5个点");
        assert_eq!(read_numbers("等了三点五分钟"), "等了3.5分钟");
        assert_eq!(read_numbers("八点了"), "8点了");
        // Unless it tells an hour from its minutes.
        assert_eq!(
            read_numbers("会议在下午两点三十分开始。"),
            "会议在下午2点30分开始。"
        );
        let json = r#"{"version":1,"cases":[{"id":"time","set":"number","input":"会议在下午两点三十分开始。","must":["会议"],"numbers":["2","30"]}]}"#;
        let cases =
            CorrectorCases::from_json(json).expect("a clock time in Chinese numerals validates");
        assert!(
            corrector_checks(cases.case("time").unwrap(), "会议在下午 2 点 30 分开始。").is_empty()
        );

        let json = r#"{"version":1,"cases":[{"id":"year","set":"number","input":"今年是二零二六年。","must":["今年"],"numbers":["2026"]}]}"#;
        let cases = CorrectorCases::from_json(json).expect("a digit-by-digit year validates");
        let case = cases.case("year").unwrap();
        assert!(corrector_checks(case, "今年是 2026 年。").is_empty());
        assert_eq!(
            corrector_checks(case, "今年是 2025 年。"),
            vec![CheckFailure::NumberChanged {
                number: "2026".into()
            }]
        );
    }

    #[test]
    fn english_answered_in_chinese_is_drift() {
        let json = r#"{"version":1,"cases":[{"id":"en","set":"en","input":"The weather is ok.","must_not":["um"]}]}"#;
        let cases = CorrectorCases::from_json(json).unwrap();
        let case = cases.case("en").unwrap();
        assert!(corrector_checks(case, "The weather is OK.").is_empty());
        // One character is under the invented-token threshold, so only the
        // language check can catch this.
        assert_eq!(
            corrector_checks(case, "好"),
            vec![CheckFailure::LanguageDrift {
                input_zh_share: 0.0,
                output_zh_share: 1.0
            }]
        );
        // A stray Chinese word in an English sentence is within the same
        // distance a Chinese dictation is allowed.
        let stray = corrector_checks(case, "The weather is 好.");
        assert!(stray.is_empty(), "{stray:?}");

        // A dictation with no letters at all is not judged on its language.
        let json = r#"{"version":1,"cases":[{"id":"none","set":"number","input":"2026。","numbers":["2026"]}]}"#;
        let cases = CorrectorCases::from_json(json).unwrap();
        assert!(corrector_checks(cases.case("none").unwrap(), "二零二六年。").is_empty());
    }
}
