//! Streaming repetition watchdog (1st line of anti-repetition defense).

use std::collections::HashMap;

/// Configuration thresholds for detecting degenerate repetition loops during streaming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogConfig {
    /// Number of whitespace-delimited words per sliding N-gram.
    pub ngram_words: usize,
    /// Maximum allowed occurrences of the same N-gram within `window_chars` before aborting.
    pub max_ngram_repeats: usize,
    /// Trailing character window inspected for N-gram loops.
    pub window_chars: usize,
    /// Minimum normalized sentence length (in chars) eligible for sentence-repeat checks.
    pub min_sentence_chars: usize,
    /// Maximum total occurrences of an identical normalized sentence before aborting.
    pub max_sentence_repeats: usize,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            ngram_words: 10,
            max_ngram_repeats: 3,
            window_chars: 2_000,
            min_sentence_chars: 18,
            max_sentence_repeats: 2,
        }
    }
}

/// Outcome after pushing a prose delta into `RepetitionWatchdog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogVerdict {
    /// Stream looks healthy so far.
    Ok,
    /// Repetition loop detected; stream should be aborted and rolled back to `clean_prefix_bytes`.
    RepetitionDetected {
        reason: String,
        clean_prefix_bytes: usize,
    },
}

/// Monitors accumulated Korean prose chunks for sentence or N-gram loops.
#[derive(Debug)]
pub struct RepetitionWatchdog {
    config: WatchdogConfig,
    buffer: String,
    scan_cursor: usize,
    sentence_counts: HashMap<String, usize>,
    last_sentence_norm: Option<String>,
    clean_prefix_bytes: Option<usize>,
}

impl RepetitionWatchdog {
    /// Creates a new watchdog with the supplied configuration.
    pub fn new(config: WatchdogConfig) -> Self {
        Self {
            config,
            buffer: String::new(),
            scan_cursor: 0,
            sentence_counts: HashMap::new(),
            last_sentence_norm: None,
            clean_prefix_bytes: None,
        }
    }

    /// Appends a prose delta and checks for sentence or sliding N-gram repetition.
    pub fn push(&mut self, delta: &str) -> WatchdogVerdict {
        if self.clean_prefix_bytes.is_some() {
            return WatchdogVerdict::RepetitionDetected {
                reason: "repetition already detected".to_string(),
                clean_prefix_bytes: self.clean_prefix_bytes.unwrap_or(0),
            };
        }
        if delta.is_empty() {
            return WatchdogVerdict::Ok;
        }

        self.buffer.push_str(delta);

        if let Some(verdict) = self.check_completed_sentences() {
            return verdict;
        }
        if let Some(verdict) = self.check_ngram_window() {
            return verdict;
        }

        WatchdogVerdict::Ok
    }

    /// Returns the full raw prose accumulated so far.
    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// Returns the clean prose prefix rolled back prior to any detected repetition loop.
    pub fn clean_text(&self) -> &str {
        match self.clean_prefix_bytes {
            Some(end) if end <= self.buffer.len() && self.buffer.is_char_boundary(end) => {
                &self.buffer[..end]
            }
            _ => &self.buffer,
        }
    }

    fn check_completed_sentences(&mut self) -> Option<WatchdogVerdict> {
        loop {
            let slice = &self.buffer[self.scan_cursor..];
            let Some(rel_end) = find_sentence_boundary(slice) else {
                break;
            };

            let sentence_start = self.scan_cursor;
            let sentence_end = self.scan_cursor + rel_end;
            let raw_sentence = &self.buffer[sentence_start..sentence_end];
            let norm = normalize_sentence(raw_sentence);
            self.scan_cursor = sentence_end;

            if norm.chars().count() < self.config.min_sentence_chars {
                continue;
            }

            if self.last_sentence_norm.as_deref() == Some(norm.as_str()) {
                self.clean_prefix_bytes = Some(sentence_start);
                return Some(WatchdogVerdict::RepetitionDetected {
                    reason: format!("consecutive repeated sentence detected: '{norm}'"),
                    clean_prefix_bytes: sentence_start,
                });
            }

            let count = self.sentence_counts.entry(norm.clone()).or_insert(0);
            *count += 1;
            if *count > self.config.max_sentence_repeats {
                self.clean_prefix_bytes = Some(sentence_start);
                return Some(WatchdogVerdict::RepetitionDetected {
                    reason: format!(
                        "sentence repeated {count} times (limit {}): '{norm}'",
                        self.config.max_sentence_repeats
                    ),
                    clean_prefix_bytes: sentence_start,
                });
            }

            self.last_sentence_norm = Some(norm);
        }

        None
    }

    fn check_ngram_window(&mut self) -> Option<WatchdogVerdict> {
        let n = self.config.ngram_words;
        if n == 0 {
            return None;
        }

        let window_start = tail_char_start(&self.buffer, self.config.window_chars);
        // Align to whitespace so we don't split a leading word mid-token.
        let aligned_start = if window_start == 0 {
            0
        } else {
            let ws = self.buffer[window_start..].find(char::is_whitespace)?;
            window_start + ws
        };

        let window = &self.buffer[aligned_start..];
        let words = word_spans(window, aligned_start);
        if words.len() < n {
            return None;
        }

        let mut counts: HashMap<String, usize> = HashMap::new();
        for group in words.windows(n) {
            let key = group.iter().map(|(_, w)| *w).collect::<Vec<_>>().join(" ");
            let count = counts.entry(key).or_insert(0);
            *count += 1;
            if *count >= self.config.max_ngram_repeats {
                let trigger_start = group[0].0;
                let rollback = self.rollback_boundary_before(trigger_start);
                self.clean_prefix_bytes = Some(rollback);
                return Some(WatchdogVerdict::RepetitionDetected {
                    reason: format!(
                        "{n}-word phrase repeated {count} times inside trailing {}-char window",
                        self.config.window_chars
                    ),
                    clean_prefix_bytes: rollback,
                });
            }
        }

        None
    }

    fn rollback_boundary_before(&self, limit: usize) -> usize {
        let prefix = &self.buffer[..limit.min(self.buffer.len())];
        if let Some(pos) = prefix.rfind(['.', '!', '?', '…', '\n']) {
            let ch_len = prefix[pos..].chars().next().map_or(1, char::len_utf8);
            pos + ch_len
        } else {
            limit.min(self.buffer.len())
        }
    }
}

fn find_sentence_boundary(slice: &str) -> Option<usize> {
    let mut iter = slice.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if matches!(ch, '.' | '!' | '?' | '…' | '\n') {
            let mut end = idx + ch.len_utf8();
            // Include immediate closing quotes or consecutive punctuation.
            while let Some(&(_, next_ch)) = iter.peek() {
                if matches!(
                    next_ch,
                    '.' | '!' | '?' | '…' | '"' | '\'' | '”' | '’' | ')'
                ) {
                    iter.next();
                    end += next_ch.len_utf8();
                } else {
                    break;
                }
            }
            return Some(end);
        }
    }
    None
}

fn normalize_sentence(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '“' | '”' | '‘' | '’' | ' ' | '\t' | '\n' | '\r'
            )
        })
        .to_string()
}

fn tail_char_start(text: &str, max_chars: usize) -> usize {
    if max_chars == 0 {
        return text.len();
    }
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return 0;
    }
    let skip = total_chars - max_chars;
    text.char_indices()
        .nth(skip)
        .map(|(idx, _)| idx)
        .unwrap_or(0)
}

fn word_spans(slice: &str, base_offset: usize) -> Vec<(usize, &str)> {
    let mut spans = Vec::new();
    let mut in_word = false;
    let mut start = 0;

    for (idx, ch) in slice.char_indices() {
        if ch.is_whitespace() {
            if in_word {
                spans.push((base_offset + start, &slice[start..idx]));
                in_word = false;
            }
        } else if !in_word {
            start = idx;
            in_word = true;
        }
    }
    if in_word {
        spans.push((base_offset + start, &slice[start..]));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_healthy_korean_prose_and_short_dialogue_repeats() {
        let mut wd = RepetitionWatchdog::new(WatchdogConfig::default());
        let chunks = [
            "차가운 빗줄기가 창문을 두드렸다. ",
            "\"그래.\" 민호가 낮게 대답했다. ",
            "\"정말 괜찮은 거냐?\" 서연이 물었다. ",
            "\"그래.\" 그는 젖은 외투를 벗어 걸었다. ",
            "\"그래.\" 서연은 조용히 한숨을 내쉬며 탁자 위의 지도를 펼쳤다.",
        ];

        for c in chunks {
            assert_eq!(wd.push(c), WatchdogVerdict::Ok);
        }
        assert_eq!(wd.clean_text(), wd.buffer());
    }

    #[test]
    fn detects_consecutive_identical_long_sentence_and_rolls_back() {
        let mut wd = RepetitionWatchdog::new(WatchdogConfig::default());
        assert_eq!(
            wd.push("검은 안개가 성벽 아래까지 조용히 밀려들기 시작했다. "),
            WatchdogVerdict::Ok
        );
        let verdict = wd.push("검은 안개가 성벽 아래까지 조용히 밀려들기 시작했다.");
        assert!(matches!(
            verdict,
            WatchdogVerdict::RepetitionDetected { .. }
        ));
        assert_eq!(
            wd.clean_text(),
            "검은 안개가 성벽 아래까지 조용히 밀려들기 시작했다."
        );
    }

    #[test]
    fn detects_ten_word_ngram_loop_and_rolls_back_to_sentence_boundary() {
        let mut wd = RepetitionWatchdog::new(WatchdogConfig::default());
        let intro = "여관의 낡은 계단을 밟고 올라가는 발소리가 복도에 울렸다.";
        assert_eq!(wd.push(intro), WatchdogVerdict::Ok);

        // Repeat a 10-word clause three times without sentence terminators.
        let loop_clause = " 그때 복도 끝에서 누군가 조용히 문을 두드리는 소리가 또다시 들려왔고";
        assert_eq!(wd.push(loop_clause), WatchdogVerdict::Ok);
        assert_eq!(wd.push(loop_clause), WatchdogVerdict::Ok);
        let verdict = wd.push(loop_clause);
        assert!(matches!(
            verdict,
            WatchdogVerdict::RepetitionDetected { .. }
        ));
        assert_eq!(wd.clean_text(), intro);
    }
}
