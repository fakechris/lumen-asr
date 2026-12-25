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

fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3FFFF
    )
}

static HAN_BEFORE_LATIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"([{HAN}])[ \t]*([A-Za-z0-9])")).unwrap());
/// A percent sign belongs to the number before it: "50%左右" is "50% 左右".
static LATIN_BEFORE_HAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"([A-Za-z0-9]%?)[ \t]*([{HAN}])")).unwrap());

/// Put exactly one half-width space wherever a Chinese character meets a
/// Latin letter or a digit. Done in code rather than asked of a model, so
/// the text is spaced the same whichever model answered — or none did.
/// Existing spaces at those junctions are normalized to one; line breaks,
/// punctuation, web addresses and everything inside a Latin run are left
/// alone.
pub fn tidy_cjk_latin_spacing(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in url_spans(text) {
        out.push_str(&space_junctions(&text[cursor..start]));
        // An address begins and ends with a Latin character, so it takes a
        // space against a Chinese neighbour like any other.
        if text[..start].chars().next_back().is_some_and(is_han) {
            out.push(' ');
        }
        out.push_str(&text[start..end]);
        if text[end..].chars().next().is_some_and(is_han) {
            out.push(' ');
        }
        cursor = end;
    }
    if cursor < text.len() {
        out.push_str(&space_junctions(&text[cursor..]));
    }
    out
}

fn space_junctions(text: &str) -> String {
    let spaced = HAN_BEFORE_LATIN.replace_all(text, "$1 $2");
    LATIN_BEFORE_HAN.replace_all(&spaced, "$1 $2").into_owned()
}

/// Byte ranges of `text` that hold a web address. One starts at a scheme or
/// at "www." and runs on through printable ASCII, up to a quote or bracket.
/// Chinese characters belong to it while the address goes on after them, as
/// in "/中文路径/x", and inside its path or query even at its end, as in
/// "example.com/中文" — a space inside an address breaks it. Right after the
/// bare host they are text, as in "http://run.sh的输出", and take a space
/// before them.
fn url_spans(text: &str) -> Vec<(usize, usize)> {
    const STARTS: [&str; 4] = ["http://", "https://", "ftp://", "www."];
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut spans = Vec::new();
    let mut position = 0;
    while position < chars.len() {
        let at = chars[position].0;
        let rest = &text[at..];
        let Some(start) = STARTS.iter().find(|start| {
            rest.get(..start.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(start))
        }) else {
            position += 1;
            continue;
        };
        let after_scheme = at + start.len();
        let mut end = after_scheme;
        position += start.chars().count();
        while let Some(&(index, c)) = chars.get(position) {
            if is_han(c) {
                let run_end = (position..chars.len())
                    .take_while(|&i| is_han(chars[i].1))
                    .last()
                    .map_or(position, |i| i + 1);
                // The Chinese run is part of the address when the address
                // goes on after it, or when it sits in the path or query.
                let goes_on = chars
                    .get(run_end)
                    .is_some_and(|&(_, after)| is_address_char(after));
                let in_path = text[after_scheme..index].contains(['/', '?', '#']);
                if !goes_on && !in_path {
                    break;
                }
                let last = run_end - 1;
                end = chars[last].0 + chars[last].1.len_utf8();
                position = run_end;
                continue;
            }
            if !is_address_char(c) {
                break;
            }
            position += 1;
            end = index + c.len_utf8();
        }
        spans.push((at, end));
    }
    spans
}

/// A character a web address may be made of, other than the quotes and
/// brackets that end it.
fn is_address_char(c: char) -> bool {
    c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '<' | '>' | '`' | '[' | ']' | '{' | '}')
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
    fn punctuation_and_other_scripts_are_left_alone() {
        let tidy = tidy_cjk_latin_spacing;
        assert_eq!(
            tidy("这个 PR，我看过了。（SGLang）"),
            "这个 PR，我看过了。（SGLang）"
        );
        assert_eq!(tidy("zhangsan@example.com"), "zhangsan@example.com");
        // A line break is not a place for a space.
        assert_eq!(tidy("第一\nEnglish"), "第一\nEnglish");
        // Japanese and Korean keep their own conventions.
        assert_eq!(tidy("JSONパースを한다"), "JSONパースを한다");
        // Full-width letters are not Latin.
        assert_eq!(tidy("用ＡＢＣ跑"), "用ＡＢＣ跑");
    }

    #[test]
    fn web_addresses_are_not_spaced() {
        let tidy = tidy_cjk_latin_spacing;
        // A Chinese path segment followed by more address is one address.
        assert_eq!(tidy("http://a.com/中文abc"), "http://a.com/中文abc");
        assert_eq!(
            tidy("http://a.com/中文路径/x?p=1"),
            "http://a.com/中文路径/x?p=1"
        );
        // So is one that ends the address, in its path or its query.
        assert_eq!(tidy("https://example.com/中文"), "https://example.com/中文");
        assert_eq!(
            tidy("https://example.com/API中文"),
            "https://example.com/API中文"
        );
        assert_eq!(
            tidy("见https://a.com/search?q=中文"),
            "见 https://a.com/search?q=中文"
        );
        // What follows an address with a path stays with it: a space inside
        // an address breaks it, a missing one before a trailing word only
        // looks odd.
        assert_eq!(
            tidy("看https://a.com/中文路径/x?p=1了"),
            "看 https://a.com/中文路径/x?p=1了"
        );
        // Right after the bare host, a Chinese word is text and gets its
        // spaces.
        assert_eq!(
            tidy("跑一下http://run.sh的输出看看"),
            "跑一下 http://run.sh 的输出看看"
        );
        assert_eq!(tidy("www.example.com中文"), "www.example.com 中文");
        // The address stops at a closing quote or bracket.
        assert_eq!(tidy("（http://a.com/x）这个"), "（http://a.com/x）这个");
    }
}
