//! Streaming and non-streaming separation of `<think>`/`<thought>` reasoning blocks
//! and resilient JSON payload extraction for structured outputs.

use crate::llm::StreamChunk;

const OPEN_TAGS: [&str; 2] = ["<think>", "<thought>"];
const CLOSE_THINK: &str = "</think>";
const CLOSE_THOUGHT: &str = "</thought>";

/// Incremental parser that splits `<think>...</think>` and `<thought>...</thought>`
/// blocks from prose even when tags span arbitrary SSE/NDJSON chunk boundaries.
#[derive(Debug, Default)]
pub struct ThinkingStreamSplitter {
    in_thinking: bool,
    closing_tag: &'static str,
    pending: String,
}

impl ThinkingStreamSplitter {
    /// Creates a new stream splitter initialized in prose mode.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a raw content delta and returns zero or more classified `StreamChunk`s.
    pub fn push(&mut self, chunk: &str) -> Vec<StreamChunk> {
        if chunk.is_empty() {
            return Vec::new();
        }
        self.pending.push_str(chunk);
        let mut out = Vec::new();

        loop {
            if !self.in_thinking {
                if let Some((pos, open_tag, close_tag)) = find_earliest_open_tag(&self.pending) {
                    if pos > 0 {
                        let prose = self.pending[..pos].to_string();
                        out.push(StreamChunk {
                            delta: prose,
                            is_reasoning: false,
                        });
                    }
                    self.pending.drain(..pos + open_tag.len());
                    self.in_thinking = true;
                    self.closing_tag = close_tag;
                    continue;
                }

                let hold_bytes = longest_partial_suffix(&self.pending, &OPEN_TAGS);
                let emit_end = self.pending.len() - hold_bytes;
                if emit_end > 0 {
                    let prose = self.pending[..emit_end].to_string();
                    self.pending.drain(..emit_end);
                    out.push(StreamChunk {
                        delta: prose,
                        is_reasoning: false,
                    });
                }
                break;
            } else {
                let close_tag = self.closing_tag;
                if let Some(pos) = self.pending.find(close_tag) {
                    if pos > 0 {
                        let reasoning = self.pending[..pos].to_string();
                        out.push(StreamChunk {
                            delta: reasoning,
                            is_reasoning: true,
                        });
                    }
                    self.pending.drain(..pos + close_tag.len());
                    self.in_thinking = false;
                    self.closing_tag = "";
                    continue;
                }

                let hold_bytes = longest_partial_suffix(&self.pending, &[close_tag]);
                let emit_end = self.pending.len() - hold_bytes;
                if emit_end > 0 {
                    let reasoning = self.pending[..emit_end].to_string();
                    self.pending.drain(..emit_end);
                    out.push(StreamChunk {
                        delta: reasoning,
                        is_reasoning: true,
                    });
                }
                break;
            }
        }

        out
    }

    /// Flushes any buffered partial tag characters when the stream completes.
    pub fn flush(&mut self) -> Vec<StreamChunk> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let remainder = std::mem::take(&mut self.pending);
        vec![StreamChunk {
            delta: remainder,
            is_reasoning: self.in_thinking,
        }]
    }
}

/// Separates `<think>`/`<thought>` blocks from a complete response string.
/// Returns `(prose, reasoning)`.
pub fn strip_thinking_blocks(input: &str) -> (String, String) {
    let mut splitter = ThinkingStreamSplitter::new();
    let mut chunks = splitter.push(input);
    chunks.extend(splitter.flush());

    let mut prose = String::new();
    let mut reasoning = String::new();
    for chunk in chunks {
        if chunk.is_reasoning {
            reasoning.push_str(&chunk.delta);
        } else {
            prose.push_str(&chunk.delta);
        }
    }

    (prose.trim().to_string(), reasoning.trim().to_string())
}

/// Extracts the cleanest JSON object or array payload from a model response,
/// stripping thinking tags, markdown code fences, and surrounding prose.
pub fn extract_json_payload(input: &str) -> String {
    let (prose, _) = strip_thinking_blocks(input);
    let mut text = prose.trim();

    if let Some(stripped) = strip_markdown_fence(text) {
        text = stripped.trim();
    }

    if let Some(bounded) = slice_outer_json(text) {
        return bounded.trim().to_string();
    }

    text.to_string()
}

fn find_earliest_open_tag(haystack: &str) -> Option<(usize, &'static str, &'static str)> {
    let think_pos = haystack
        .find("<think>")
        .map(|p| (p, "<think>", CLOSE_THINK));
    let thought_pos = haystack
        .find("<thought>")
        .map(|p| (p, "<thought>", CLOSE_THOUGHT));

    match (think_pos, thought_pos) {
        (Some(a), Some(b)) => {
            if a.0 <= b.0 {
                Some(a)
            } else {
                Some(b)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn longest_partial_suffix(text: &str, tags: &[&str]) -> usize {
    let max_tag_len = tags.iter().map(|t| t.len()).max().unwrap_or(0);
    if max_tag_len <= 1 || text.is_empty() {
        return 0;
    }

    let search_start = floor_char_boundary(text, text.len().saturating_sub(max_tag_len - 1));
    let mut best = 0;

    for (rel_idx, ch) in text[search_start..].char_indices() {
        if ch != '<' {
            continue;
        }
        let suffix = &text[search_start + rel_idx..];
        if tags
            .iter()
            .any(|tag| tag.len() > suffix.len() && tag.starts_with(suffix))
        {
            best = best.max(suffix.len());
        }
    }

    best
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn strip_markdown_fence(text: &str) -> Option<&str> {
    let fence_start = text.find("```")?;
    let after_fence = &text[fence_start + 3..];
    let body_start = after_fence.find('\n')? + 1;
    let body = &after_fence[body_start..];
    if let Some(fence_end) = body.rfind("```") {
        Some(&body[..fence_end])
    } else {
        Some(body)
    }
}

fn slice_outer_json(text: &str) -> Option<&str> {
    let obj_start = text.find('{');
    let arr_start = text.find('[');

    let (open_ch, close_ch, start) = match (obj_start, arr_start) {
        (Some(o), Some(a)) if a < o => ('[', ']', a),
        (Some(o), _) => ('{', '}', o),
        (None, Some(a)) => ('[', ']', a),
        (None, None) => return None,
    };

    let _ = open_ch;
    let end = text.rfind(close_ch)?;
    if end >= start {
        Some(&text[start..=end])
    } else {
        None
    }
}

/// Detects runaway JSON string or whitespace repetition loops during structured streaming.
pub fn detect_json_runaway(text: &str) -> Option<&'static str> {
    let total_chars = text.chars().count();
    if total_chars > 60_000 {
        return Some("JSON response exceeded 60,000 chars safety ceiling");
    }

    let trailing_ws = text.chars().rev().take_while(|c| c.is_whitespace()).count();
    if trailing_ws >= 40 {
        return Some("JSON trailing whitespace runaway (>= 40 chars)");
    }

    let trailing_line = text.rsplit('\n').next().unwrap_or(text);
    if trailing_line.chars().count() > 700 {
        return Some("JSON line exceeded 700 chars without newline");
    }

    if total_chars < 24 {
        return None;
    }

    let skip = total_chars.saturating_sub(360);
    let tail_chars: Vec<char> = text.chars().skip(skip).collect();
    let len = tail_chars.len();

    for k in 2..=11 {
        if len < k * 8 {
            break;
        }
        let pat = &tail_chars[len - k..len];
        if (1..8).all(|step| tail_chars[len - (step + 1) * k..len - step * k] == *pat) {
            return Some("consecutive 8x short JSON token loop detected");
        }
    }

    for k in 12..=80 {
        if len < k * 4 {
            break;
        }
        let pat = &tail_chars[len - k..len];
        if tail_chars[len - 2 * k..len - k] == *pat
            && tail_chars[len - 3 * k..len - 2 * k] == *pat
            && tail_chars[len - 4 * k..len - 3 * k] == *pat
        {
            return Some("consecutive 4x JSON token loop detected");
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_think_and_thought_tags_across_tiny_chunks() {
        let input = "도입 <th".to_string()
            + "ink>내부 추론 중</thi"
            + "nk>본문 시작 <thought>두 번째 생각</thou"
            + "ght>결말.";

        let mut splitter = ThinkingStreamSplitter::new();
        let mut chunks = Vec::new();
        // Feed 2 bytes at a time where valid UTF-8 allows, or char by char.
        for ch in input.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            chunks.extend(splitter.push(s));
        }
        chunks.extend(splitter.flush());

        let mut prose = String::new();
        let mut reasoning = String::new();
        for c in chunks {
            if c.is_reasoning {
                reasoning.push_str(&c.delta);
            } else {
                prose.push_str(&c.delta);
            }
        }

        assert_eq!(prose, "도입 본문 시작 결말.");
        assert_eq!(reasoning, "내부 추론 중두 번째 생각");
    }

    #[test]
    fn strips_thinking_and_extracts_json_from_fenced_response() {
        let raw = r#"<think>
스키마에 맞춰 JSON을 작성해야겠다.
</think>
Here is the JSON result:
```json
{
  "title": "북부의 밤",
  "count": 3
}
```
참고하세요."#;

        let (prose, reasoning) = strip_thinking_blocks(raw);
        assert!(reasoning.contains("스키마에 맞춰"));
        assert!(!prose.contains("<think>"));

        let json = extract_json_payload(raw);
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed["title"], "북부의 밤");
        assert_eq!(parsed["count"], 3);
    }

    #[test]
    fn detects_runaway_json_line_and_consecutive_loops() {
        let normal = "{\n  \"genre\": \"판타지\",\n  \"pov\": \"3인칭 제한\"\n}";
        assert_eq!(detect_json_runaway(normal), None);

        let long_line = format!("{{\"text\":\"{}\"}}", "가".repeat(705));
        assert!(detect_json_runaway(&long_line).is_some());

        let block_loop = format!("{{\"text\":\"{}", "반복되는 문구 패턴입니다. ".repeat(4));
        assert!(detect_json_runaway(&block_loop).is_some());

        let short_loop = format!("{{\"items\":[{}", "\",\n  \"".repeat(8));
        assert!(detect_json_runaway(&short_loop).is_some());

        let ws_loop = format!("{{\"a\":1{}", " ".repeat(42));
        assert!(detect_json_runaway(&ws_loop).is_some());
    }
}
