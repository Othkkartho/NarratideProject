//! 5-stage novel generation, overlap auditing, and surgical proofreading pipeline.

pub mod auto;
pub mod drafting;
pub mod overlap;
pub mod proofread;
pub mod synopsis;
pub mod treatment;

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::Database;
use crate::events::EventBus;
use crate::llm::LlmProvider;
use crate::prompt::PromptEngine;
use crate::storage::ProjectStorage;

pub(crate) fn deserialize_null_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

/// Returns `true` when `s` is empty or a common LLM placeholder (`~`, `-`, `없음`, `none`, `null`).
pub(crate) fn is_placeholder_text(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return true;
    }
    matches!(
        trimmed,
        "~" | "-" | "--" | "---" | "없음" | "해당 없음" | "해당없음"
    ) || matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "none" | "null" | "n/a" | "na"
    )
}

/// Derives a concise title from a longer plain-text sentence without slicing words mid-syllable.
pub(crate) fn summarize_plot_thread_title(clean_text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = clean_text.chars().collect();
    if chars.len() <= max_chars {
        return clean_text.to_string();
    }
    let limit = max_chars.min(chars.len());
    if let Some(space_idx) = chars[..limit].iter().rposition(|c| c.is_whitespace()) {
        if space_idx >= 4 {
            let prefix: String = chars[..space_idx].iter().collect();
            let trimmed = prefix
                .trim_end()
                .trim_end_matches([':', ',', '-', '·', '—'])
                .trim_end();
            if !trimmed.is_empty() {
                return format!("{trimmed}…");
            }
        }
    }
    let fallback_len = max_chars.saturating_sub(1).max(1).min(chars.len());
    let prefix: String = chars[..fallback_len].iter().collect();
    format!("{prefix}…")
}

/// Parses a string-valued plot thread (either `"title: description"` or a descriptive sentence)
/// into `(title, description)`, filtering out placeholders and stripping Markdown.
pub(crate) fn parse_plot_thread_string(raw: &str) -> Option<(String, String)> {
    let stripped = strip_markdown_formatting(raw);
    let trimmed = stripped.trim();
    if is_placeholder_text(trimmed) {
        return None;
    }
    let clean = trimmed.trim_start_matches(['-', '•']).trim();
    if is_placeholder_text(clean) {
        return None;
    }
    if let Some((left, right)) = clean
        .split_once(':')
        .or_else(|| clean.split_once('：'))
        .or_else(|| clean.split_once(" - "))
    {
        let title = left.trim();
        let desc = right.trim();
        if is_placeholder_text(title) {
            return None;
        }
        return Some((
            title.to_string(),
            if is_placeholder_text(desc) {
                title.to_string()
            } else {
                desc.to_string()
            },
        ));
    }
    let title = summarize_plot_thread_title(clean, 32);
    Some((title, clean.to_string()))
}

/// Parses plot thread entries from flexible JSON (`Vec<Object | String>`, single `Object`, or `String`)
/// into sanitized `(title, description)` pairs.
pub(crate) fn parse_plot_thread_values(val: Option<Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let items = match val {
        Some(Value::Array(arr)) => arr,
        Some(other @ (Value::Object(_) | Value::String(_))) => vec![other],
        _ => return out,
    };

    for item in items {
        match item {
            Value::String(s) => {
                if let Some(pair) = parse_plot_thread_string(&s) {
                    out.push(pair);
                }
            }
            Value::Object(map) => {
                let raw_title = map
                    .get("title")
                    .or_else(|| map.get("name"))
                    .or_else(|| map.get("thread"))
                    .or_else(|| map.get("subject"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let title = strip_markdown_formatting(raw_title).trim().to_string();

                let raw_desc = map
                    .get("description")
                    .or_else(|| map.get("detail"))
                    .or_else(|| map.get("summary"))
                    .or_else(|| map.get("content"))
                    .or_else(|| map.get("event"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let desc = strip_markdown_formatting(raw_desc).trim().to_string();

                if is_placeholder_text(&title) {
                    if !is_placeholder_text(&desc) {
                        if let Some(pair) = parse_plot_thread_string(&desc) {
                            out.push(pair);
                        }
                    }
                    continue;
                }

                let final_desc = if is_placeholder_text(&desc) {
                    title.clone()
                } else {
                    desc
                };
                out.push((title, final_desc));
            }
            _ => {}
        }
    }
    out
}

/// Shared dependencies injected into all pipeline stages.
pub struct PipelineContext<'a> {
    pub db: &'a Database,
    pub storage: &'a ProjectStorage,
    pub provider: &'a dyn LlmProvider,
    pub prompts: &'a PromptEngine,
    pub events: &'a EventBus,
}

/// Foreign script family detected by the deterministic pre-scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ForeignScriptKind {
    Hanja,
    English,
    Japanese,
}

/// Single foreign-script match inside a paragraph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignScriptHit {
    pub kind: ForeignScriptKind,
    pub text: String,
}

/// Extracts the leading `n` Unicode characters safely at a UTF-8 boundary.
pub fn head_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Extracts `n` Unicode characters centered around the midpoint of `text`.
pub fn middle_chars(text: &str, n: usize) -> String {
    if n == 0 || text.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= n {
        return text.to_string();
    }
    let start = (chars.len() - n) / 2;
    chars[start..start + n].iter().collect()
}

/// Extracts the trailing `n` Unicode characters safely at a UTF-8 boundary.
pub fn tail_chars(text: &str, n: usize) -> String {
    crate::memory::tail_chars(text, n)
}

/// Heuristic check for whether Korean prose ended mid-sentence or with an unclosed quote.
pub fn is_sentence_incomplete(text: &str) -> bool {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return true;
    }

    let last = trimmed.chars().next_back().unwrap_or(' ');
    let valid_ending = matches!(
        last,
        '.' | '!' | '?' | '…' | '"' | '\'' | '”' | '’' | ')' | '」' | '』'
    );
    if !valid_ending {
        return true;
    }

    // Check unclosed asymmetric Korean quotes.
    let open_double = trimmed.matches('“').count();
    let close_double = trimmed.matches('”').count();
    if open_double > close_double {
        return true;
    }

    let ascii_double = trimmed.matches('"').count();
    !ascii_double.is_multiple_of(2)
}

/// Strips any duplicated prefix in `continuation` that overlaps with the tail of `existing`
/// (minimum 8 characters) to ensure clean stitching.
pub fn strip_overlap_prefix<'a>(existing: &str, continuation: &'a str) -> &'a str {
    let existing_trimmed = existing.trim_end();
    let cont_trimmed = continuation.trim_start();
    if existing_trimmed.is_empty() || cont_trimmed.is_empty() {
        return continuation;
    }

    let tail: Vec<char> = tail_chars(existing_trimmed, 200).chars().collect();
    let cont_indices: Vec<(usize, char)> = cont_trimmed.char_indices().take(200).collect();
    let cont_chars: Vec<char> = cont_indices.iter().map(|(_, c)| *c).collect();

    let max_k = tail.len().min(cont_chars.len());
    for k in (8..=max_k).rev() {
        if tail[tail.len() - k..] == cont_chars[..k] {
            let cut_byte = if k < cont_indices.len() {
                cont_indices[k].0
            } else {
                cont_trimmed.len()
            };
            return &cont_trimmed[cut_byte..];
        }
    }

    continuation
}

/// Computes word N-gram Jaccard similarity (`0.0..=1.0`) between two Korean texts.
pub fn compute_ngram_jaccard(a: &str, b: &str, n: usize) -> f64 {
    if n == 0 {
        return 0.0;
    }
    let words_a: Vec<&str> = a.split_whitespace().collect();
    let words_b: Vec<&str> = b.split_whitespace().collect();
    if words_a.len() < n || words_b.len() < n {
        return 0.0;
    }

    let set_a: HashSet<String> = words_a.windows(n).map(|w| w.join(" ")).collect();
    let set_b: HashSet<String> = words_b.windows(n).map(|w| w.join(" ")).collect();
    if set_a.is_empty() || set_b.is_empty() {
        return 0.0;
    }

    let intersection = set_a.intersection(&set_b).count();
    let union = set_a.union(&set_b).count();
    if union == 0 {
        0.0
    } else {
        intersection as f64 / union as f64
    }
}

/// Computes character-level LCS similarity (`2 * lcs / (len_a + len_b)` in `0.0..=1.0`).
pub fn compute_char_retention_ratio(orig: &str, revised: &str) -> f64 {
    let a: Vec<char> = orig.chars().collect();
    let b: Vec<char> = revised.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }

    let mut prev = vec![0usize; b.len() + 1];
    let mut curr = vec![0usize; b.len() + 1];

    for &ca in &a {
        for (j, &cb) in b.iter().enumerate() {
            curr[j + 1] = if ca == cb {
                prev[j] + 1
            } else {
                prev[j + 1].max(curr[j])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
        curr.fill(0);
    }

    let lcs = prev[b.len()];
    (2.0 * lcs as f64) / ((a.len() + b.len()) as f64)
}

/// Scans `text` for Hanja, English words (2+ ASCII letters), and Japanese Kana.
pub fn scan_foreign_scripts(text: &str, whitelist: &[String]) -> Vec<ForeignScriptHit> {
    static RE_HANJA: OnceLock<Regex> = OnceLock::new();
    static RE_ENG: OnceLock<Regex> = OnceLock::new();
    static RE_KANA: OnceLock<Regex> = OnceLock::new();

    let re_hanja = RE_HANJA.get_or_init(|| Regex::new(r"[\u4E00-\u9FFF\u3400-\u4DBF]+").unwrap());
    let re_eng = RE_ENG.get_or_init(|| Regex::new(r"[A-Za-z]{2,}").unwrap());
    let re_kana = RE_KANA.get_or_init(|| Regex::new(r"[\u3040-\u309F\u30A0-\u30FF]+").unwrap());

    let whitelist_lower: HashSet<String> =
        whitelist.iter().map(|s| s.to_ascii_lowercase()).collect();

    let mut hits = Vec::new();
    for m in re_hanja.find_iter(text) {
        let token = m.as_str();
        if !whitelist.iter().any(|w| w == token) {
            hits.push(ForeignScriptHit {
                kind: ForeignScriptKind::Hanja,
                text: token.to_string(),
            });
        }
    }
    for m in re_eng.find_iter(text) {
        let token = m.as_str();
        if !whitelist_lower.contains(&token.to_ascii_lowercase()) {
            hits.push(ForeignScriptHit {
                kind: ForeignScriptKind::English,
                text: token.to_string(),
            });
        }
    }
    for m in re_kana.find_iter(text) {
        let token = m.as_str();
        if !whitelist.iter().any(|w| w == token) {
            hits.push(ForeignScriptHit {
                kind: ForeignScriptKind::Japanese,
                text: token.to_string(),
            });
        }
    }
    hits
}

/// Scans prose for stray LLM meta commentary or markdown dividers.
pub fn scan_meta_artifacts(text: &str) -> Vec<String> {
    static RE_META: OnceLock<Regex> = OnceLock::new();
    let re = RE_META.get_or_init(|| {
        Regex::new(r"(?m)(^\s*(?:---+|===+|\*\*\*+)\s*$|^\s*#{1,6}\s+|\[(?:장면|계속|요약|시퀀스)[^\]]*\]|\*\*[^*\n]{1,30}\*\*|^\s*\d+\s*화\s*끝\s*$)").unwrap()
    });
    re.find_iter(text)
        .map(|m| m.as_str().trim().to_string())
        .collect()
}

/// Strips Markdown syntax (`#` headings, `**`/`__`/`*` emphasis, inline code/fences,
/// blockquotes, links, horizontal rules, `*` bullets) so output is strictly plain text.
pub fn strip_markdown_formatting(text: &str) -> String {
    strip_markdown_inner(text, false)
}

/// Strips Markdown syntax from novel prose, also removing stray bullet prefixes so only
/// clean plain-text narrative paragraphs remain.
pub fn strip_markdown_prose(text: &str) -> String {
    strip_markdown_inner(text, true)
}

fn strip_markdown_inner(text: &str, prose_mode: bool) -> String {
    static RE_FENCE: OnceLock<Regex> = OnceLock::new();
    static RE_HR: OnceLock<Regex> = OnceLock::new();
    static RE_HEADING: OnceLock<Regex> = OnceLock::new();
    static RE_QUOTE: OnceLock<Regex> = OnceLock::new();
    static RE_STAR_BULLET: OnceLock<Regex> = OnceLock::new();
    static RE_LINK: OnceLock<Regex> = OnceLock::new();
    static RE_BOLD_STAR: OnceLock<Regex> = OnceLock::new();
    static RE_BOLD_UNDER: OnceLock<Regex> = OnceLock::new();
    static RE_ITALIC_STAR: OnceLock<Regex> = OnceLock::new();
    static RE_INLINE_CODE: OnceLock<Regex> = OnceLock::new();
    static RE_MULTI_BLANK: OnceLock<Regex> = OnceLock::new();

    let re_fence = RE_FENCE.get_or_init(|| Regex::new(r"(?m)^[ \t]*```[^\n]*\r?$").unwrap());
    let re_hr = RE_HR
        .get_or_init(|| Regex::new(r"(?m)^[ \t]*(?:---+|\*\*\*+|===+|___+)[ \t]*\r?$").unwrap());
    let re_heading = RE_HEADING.get_or_init(|| Regex::new(r"(?m)^([ \t]*)#{1,6}[ \t]+").unwrap());
    let re_quote = RE_QUOTE.get_or_init(|| Regex::new(r"(?m)^([ \t]*)>[ \t]?").unwrap());
    let re_star_bullet =
        RE_STAR_BULLET.get_or_init(|| Regex::new(r"(?m)^([ \t]*)\*[ \t]+").unwrap());
    let re_link = RE_LINK.get_or_init(|| Regex::new(r"\[([^\]\n]+)\]\([^)\n]+\)").unwrap());
    let re_bold_star = RE_BOLD_STAR.get_or_init(|| Regex::new(r"\*\*([^*\n]+)\*\*").unwrap());
    let re_bold_under = RE_BOLD_UNDER.get_or_init(|| Regex::new(r"__([^_\n]+)__").unwrap());
    let re_italic_star = RE_ITALIC_STAR.get_or_init(|| Regex::new(r"\*([^*\n]+)\*").unwrap());
    let re_inline_code = RE_INLINE_CODE.get_or_init(|| Regex::new(r"`([^`\n]+)`").unwrap());
    let re_multi_blank = RE_MULTI_BLANK.get_or_init(|| Regex::new(r"\n{3,}").unwrap());

    let normalized = text.replace("\r\n", "\n");
    let s = re_fence.replace_all(&normalized, "");
    let s = re_hr.replace_all(&s, "");
    let s = re_heading.replace_all(&s, "$1");
    let s = re_quote.replace_all(&s, "$1");
    let s = if prose_mode {
        re_star_bullet.replace_all(&s, "$1")
    } else {
        re_star_bullet.replace_all(&s, "$1- ")
    };
    let s = re_link.replace_all(&s, "$1");
    let s = re_bold_star.replace_all(&s, "$1");
    let s = re_bold_under.replace_all(&s, "$1");
    let s = re_italic_star.replace_all(&s, "$1");
    let s = re_inline_code.replace_all(&s, "$1");
    let s = s.replace("**", "");

    let cleaned_lines: Vec<&str> = s.lines().map(str::trim_end).collect();
    let joined = cleaned_lines.join("\n");
    re_multi_blank
        .replace_all(&joined, "\n\n")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_slicers_extract_head_middle_tail_safely() {
        let text = "가나다라마바사아자차카타파하";
        assert_eq!(head_chars(text, 4), "가나다라");
        assert_eq!(middle_chars(text, 4), "바사아자");
        assert_eq!(tail_chars(text, 4), "카타파하");
    }

    #[test]
    fn detects_incomplete_korean_sentences_and_unclosed_quotes() {
        assert!(!is_sentence_incomplete("차가운 바람이 불었다."));
        assert!(!is_sentence_incomplete("“괜찮아?” 그가 물었다.”"));
        assert!(is_sentence_incomplete("그가 조용히 문을 열었"));
        assert!(is_sentence_incomplete("“지금 당장 출발해야."));
        assert!(is_sentence_incomplete("   "));
    }

    #[test]
    fn strips_overlapping_continuation_prefix() {
        let existing = "그녀는 낡은 열쇠를 조심스럽게 들어 올렸다.";
        let cont = "조심스럽게 들어 올렸다. 열쇠 끝에는 붉은 인장이 새겨져 있었다.";
        let stitched = strip_overlap_prefix(existing, cont);
        assert_eq!(stitched, " 열쇠 끝에는 붉은 인장이 새겨져 있었다.");

        let clean_cont = "어둠 속에서 발소리가 들렸다.";
        assert_eq!(strip_overlap_prefix(existing, clean_cont), clean_cont);
    }

    #[test]
    fn computes_retention_ratio_and_foreign_script_hits() {
        let orig = "그는 차가운 빗속에서 묵묵히 걸음을 옮겼다.";
        let minimal = "그는 차가운 빗속에서 조용히 걸음을 옮겼다.";
        let rewritten = "비가 내리는 어두운 밤거리를 사내가 홀로 걸어가고 있었다.";

        assert!(compute_char_retention_ratio(orig, minimal) > 0.85);
        assert!(compute_char_retention_ratio(orig, rewritten) < 0.60);

        let mixed = "그의 記憶 속에는 regret와 さようなら가 남았다. OK?";
        let hits = scan_foreign_scripts(mixed, &["OK".to_string()]);
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().any(|h| h.kind == ForeignScriptKind::Hanja));
        assert!(hits.iter().any(|h| h.kind == ForeignScriptKind::English));
        assert!(hits.iter().any(|h| h.kind == ForeignScriptKind::Japanese));

        let meta = "본문입니다.\n---\n[장면 전환]\n다음 문장.";
        assert_eq!(scan_meta_artifacts(meta).len(), 2);
    }

    #[test]
    fn strips_markdown_headings_bold_italic_rules_and_preserves_korean_prose() {
        let md_synopsis = "### 1. 배경 설정\n*   **공간적 배경**: 제국의 최북단 `백야 관문`.\n---\n> *차가운 바람*이 불었다.";
        let plain_syn = strip_markdown_formatting(md_synopsis);
        assert!(!plain_syn.contains("###"));
        assert!(!plain_syn.contains("**"));
        assert!(!plain_syn.contains('`'));
        assert!(!plain_syn.contains("---"));
        assert!(!plain_syn.contains('>'));
        assert!(plain_syn.contains("1. 배경 설정"));
        assert!(plain_syn.contains("- 공간적 배경: 제국의 최북단 백야 관문."));
        assert!(plain_syn.contains("차가운 바람이 불었다."));

        let md_prose = "## 1화\n\n“괜찮아?” **이안**이 *조용히* 물었다.\n***\n* 눈발이 흩날렸다.";
        let plain_prose = strip_markdown_prose(md_prose);
        assert!(!plain_prose.contains("##"));
        assert!(!plain_prose.contains('*'));
        assert!(plain_prose.contains("“괜찮아?” 이안이 조용히 물었다."));
        assert!(plain_prose.contains("눈발이 흩날렸다."));
    }
}
