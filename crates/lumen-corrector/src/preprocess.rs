//! Lightweight text normalization before the model.

use regex::Regex;
use std::sync::LazyLock;

static MULTI_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s{2,}").unwrap());
static SPACE_BEFORE_CN_PUNCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+([，、。；：！？])").unwrap());
static SPACE_AFTER_CN_PUNCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([，、。；：！？])\s+").unwrap());

/// Rule preprocess only — not a substitute for the model corrector.
pub fn preprocess(text: &str) -> String {
    let mut s = text.trim().to_string();
    s = MULTI_SPACE.replace_all(&s, " ").into_owned();
    s = SPACE_BEFORE_CN_PUNCT.replace_all(&s, "$1").into_owned();
    s = SPACE_AFTER_CN_PUNCT.replace_all(&s, "$1").into_owned();
    s
}

/// Chinese ideographs: the characters that take a space before and after a
/// Latin letter or a digit. Kana and Hangul are left out — Japanese and
/// Korean do not use those spaces.
const HAN: &str = r"\u{3400}-\u{4DBF}\u{4E00}-\u{9FFF}\u{F900}-\u{FAFF}\u{20000}-\u{3FFFF}";

static HAN_BEFORE_LATIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"([{HAN}])[ \t]*([A-Za-z0-9])")).unwrap());
/// A percent sign belongs to the number before it: "50%左右" is "50% 左右".
static LATIN_BEFORE_HAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"([A-Za-z0-9]%?)[ \t]*([{HAN}])")).unwrap());

/// Put exactly one half-width space wherever a Chinese character meets a
/// Latin letter or a digit. Done in code rather than asked of a model, so
/// the text is spaced the same whichever model answered — or none did.
/// Existing spaces at those junctions are normalized to one; line breaks,
/// punctuation and everything inside a Latin run are left alone.
pub fn tidy_cjk_latin_spacing(text: &str) -> String {
    let spaced = HAN_BEFORE_LATIN.replace_all(text, "$1 $2");
    LATIN_BEFORE_HAN.replace_all(&spaced, "$1 $2").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_spaces_and_cn_punct() {
        assert_eq!(preprocess("  你好  ，  世界  "), "你好，世界");
    }

    #[test]
    fn spaces_go_between_chinese_and_latin() {
        let tidy = tidy_cjk_latin_spacing;
        assert_eq!(
            tidy("我们的服务用Kubernetes部署"),
            "我们的服务用 Kubernetes 部署"
        );
        assert_eq!(tidy("这个PR我review过了"), "这个 PR 我 review 过了");
        assert_eq!(tidy("第1章第2节"), "第 1 章第 2 节");
        assert_eq!(tidy("版本号是v1.2.3"), "版本号是 v1.2.3");
        assert_eq!(tidy("Qwen3-ASR的识别"), "Qwen3-ASR 的识别");
        assert_eq!(tidy("替换成Token鉴权"), "替换成 Token 鉴权");
        assert_eq!(tidy("提升了50%左右"), "提升了 50% 左右");
    }

    #[test]
    fn existing_spaces_are_normalized_to_one() {
        assert_eq!(tidy_cjk_latin_spacing("用  Qwen3   跑"), "用 Qwen3 跑");
        assert_eq!(tidy_cjk_latin_spacing("用 Qwen3 跑"), "用 Qwen3 跑");
        // Idempotent: tidying an already tidied text changes nothing.
        let once = tidy_cjk_latin_spacing("这个PR我review过了");
        assert_eq!(tidy_cjk_latin_spacing(&once), once);
    }

    #[test]
    fn punctuation_urls_and_other_scripts_are_left_alone() {
        let tidy = tidy_cjk_latin_spacing;
        assert_eq!(
            tidy("这个 PR，我看过了。（SGLang）"),
            "这个 PR，我看过了。（SGLang）"
        );
        assert_eq!(
            tidy("http://a.com/中文路径/x?p=1"),
            "http://a.com/中文路径/x?p=1"
        );
        assert_eq!(tidy("zhangsan@example.com"), "zhangsan@example.com");
        // A line break is not a place for a space.
        assert_eq!(tidy("第一\nEnglish"), "第一\nEnglish");
        // Japanese and Korean keep their own conventions.
        assert_eq!(tidy("JSONパース를한다"), "JSONパース를한다");
        // Full-width letters are not Latin.
        assert_eq!(tidy("用ＡＢＣ跑"), "用ＡＢＣ跑");
    }
}
