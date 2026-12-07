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
    /// Maximum consecutive identical normalized sentences that trigger an immediate abort.
    pub max_consecutive_sentence_repeats: usize,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            ngram_words: 10,
            max_ngram_repeats: 3,
            window_chars: 2_000,
            min_sentence_chars: 18,
            max_sentence_repeats: 2,
            max_consecutive_sentence_repeats: 2,
        }
    }
}

impl WatchdogConfig {
    /// Relaxed thresholds calibrated for internal `<think>` reasoning streams.
    ///
    /// Thinking models routinely draft, quote, critique, and confirm candidate
    /// prose sentences multiple times while planning a scene, which triggers
    /// false positives under strict final-prose thresholds. Runaway loops are
    /// still caught via consecutive repeats, 6x total repeats, N-gram windows,
    /// short-period tail checks, and the per-stage reasoning char ceiling.
    pub fn for_reasoning() -> Self {
        Self {
            ngram_words: 12,
            max_ngram_repeats: 6,
            window_chars: 2_000,
            min_sentence_chars: 24,
            max_sentence_repeats: 6,
            max_consecutive_sentence_repeats: 3,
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

/// Monitors accumulated Korean prose chunks for sentence, line, whitespace, or N-gram loops.
#[derive(Debug)]
pub struct RepetitionWatchdog {
    config: WatchdogConfig,
    buffer: String,
    scan_cursor: usize,
    line_scan_cursor: usize,
    sentence_counts: HashMap<String, usize>,
    last_sentence_norm: Option<String>,
    consecutive_sentence_repeats: usize,
    sentence_repeat_rollback_bytes: Option<usize>,
    last_line_norm: Option<String>,
    consecutive_line_repeats: usize,
    line_repeat_rollback_bytes: Option<usize>,
    clean_prefix_bytes: Option<usize>,
}

impl RepetitionWatchdog {
    /// Creates a new watchdog with the supplied configuration.
    pub fn new(config: WatchdogConfig) -> Self {
        Self {
            config,
            buffer: String::new(),
            scan_cursor: 0,
            line_scan_cursor: 0,
            sentence_counts: HashMap::new(),
            last_sentence_norm: None,
            consecutive_sentence_repeats: 0,
            sentence_repeat_rollback_bytes: None,
            last_line_norm: None,
            consecutive_line_repeats: 0,
            line_repeat_rollback_bytes: None,
            clean_prefix_bytes: None,
        }
    }

    /// Appends a prose delta and checks for sentence, line, whitespace, short-period, or N-gram repetition.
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

        if let Some(verdict) = self.check_excessive_whitespace() {
            return verdict;
        }
        if let Some(verdict) = self.check_consecutive_lines() {
            return verdict;
        }
        if let Some(verdict) = self.check_completed_sentences() {
            return verdict;
        }
        if let Some(verdict) = self.check_short_period_tail_loop() {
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

    fn check_excessive_whitespace(&mut self) -> Option<WatchdogVerdict> {
        let mut ws_chars = 0_usize;
        let mut newline_count = 0_usize;

        for (idx, ch) in self.buffer.char_indices().rev() {
            if !ch.is_whitespace() {
                break;
            }
            ws_chars += 1;
            if ch == '\n' {
                newline_count += 1;
            }
            if newline_count >= 10 || ws_chars >= 40 {
                let rollback = self.rollback_boundary_before(idx);
                self.clean_prefix_bytes = Some(rollback);
                return Some(WatchdogVerdict::RepetitionDetected {
                    reason: format!(
                        "excessive trailing whitespace/newlines ({ws_chars} whitespace, {newline_count} newlines)"
                    ),
                    clean_prefix_bytes: rollback,
                });
            }
        }
        None
    }

    fn check_consecutive_lines(&mut self) -> Option<WatchdogVerdict> {
        while let Some(rel_nl) = self.buffer[self.line_scan_cursor..].find('\n') {
            let line_start = self.line_scan_cursor;
            let line_end = line_start + rel_nl;
            let next_cursor = line_end + 1;
            let trimmed = self.buffer[line_start..line_end].trim();
            self.line_scan_cursor = next_cursor;

            if trimmed.is_empty() {
                continue;
            }

            let norm = normalize_sentence(trimmed);
            if norm.chars().count() < 4 {
                self.last_line_norm = None;
                self.consecutive_line_repeats = 0;
                self.line_repeat_rollback_bytes = None;
                continue;
            }

            if self.last_line_norm.as_deref() == Some(norm.as_str()) {
                self.consecutive_line_repeats += 1;
                if self.consecutive_line_repeats >= 3 {
                    let rollback = self.line_repeat_rollback_bytes.unwrap_or(line_start);
                    self.clean_prefix_bytes = Some(rollback);
                    return Some(WatchdogVerdict::RepetitionDetected {
                        reason: format!(
                            "consecutive identical line repeated {} times: '{norm}'",
                            self.consecutive_line_repeats
                        ),
                        clean_prefix_bytes: rollback,
                    });
                }
            } else {
                self.last_line_norm = Some(norm);
                self.consecutive_line_repeats = 1;
                self.line_repeat_rollback_bytes = Some(next_cursor);
            }
        }
        None
    }

    fn check_short_period_tail_loop(&mut self) -> Option<WatchdogVerdict> {
        let start_byte = tail_char_start(&self.buffer, 240);
        let tail_indices: Vec<(usize, char)> = self.buffer[start_byte..]
            .char_indices()
            .map(|(rel, ch)| (start_byte + rel, ch))
            .collect();
        let len = tail_indices.len();

        for k in 2..=32 {
            if len < k * 6 {
                break;
            }
            let pat: Vec<char> = tail_indices[len - k..].iter().map(|(_, c)| *c).collect();
            if pat.iter().all(|&c| c == '.' || c.is_whitespace()) {
                continue;
            }
            let repeated = (1..6).all(|step| {
                let block_start = len - (step + 1) * k;
                let block_end = len - step * k;
                tail_indices[block_start..block_end]
                    .iter()
                    .enumerate()
                    .all(|(i, (_, c))| *c == pat[i])
            });
            if repeated {
                let trigger_start = tail_indices[len - k * 6].0;
                let rollback = self.rollback_boundary_before(trigger_start);
                self.clean_prefix_bytes = Some(rollback);
                return Some(WatchdogVerdict::RepetitionDetected {
                    reason: format!("short-period {k}-char pattern repeated 6 times"),
                    clean_prefix_bytes: rollback,
                });
            }
        }
        None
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
                self.consecutive_sentence_repeats += 1;
                if self.consecutive_sentence_repeats
                    >= self.config.max_consecutive_sentence_repeats.max(2)
                {
                    let rollback = self
                        .sentence_repeat_rollback_bytes
                        .unwrap_or(sentence_start);
                    self.clean_prefix_bytes = Some(rollback);
                    return Some(WatchdogVerdict::RepetitionDetected {
                        reason: format!(
                            "consecutive repeated sentence detected ({} times): '{norm}'",
                            self.consecutive_sentence_repeats
                        ),
                        clean_prefix_bytes: rollback,
                    });
                }
            } else {
                self.last_sentence_norm = Some(norm.clone());
                self.consecutive_sentence_repeats = 1;
                self.sentence_repeat_rollback_bytes = Some(sentence_end);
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

    #[test]
    fn detects_repeated_short_lines_excessive_newlines_and_short_period_loops() {
        let mut wd_lines = RepetitionWatchdog::new(WatchdogConfig::default());
        assert_eq!(wd_lines.push("* 등장인물: 이안\n"), WatchdogVerdict::Ok);
        assert_eq!(wd_lines.push("* 등장인물: 이안\n"), WatchdogVerdict::Ok);
        assert!(matches!(
            wd_lines.push("* 등장인물: 이안\n"),
            WatchdogVerdict::RepetitionDetected { .. }
        ));
        assert_eq!(wd_lines.clean_text(), "* 등장인물: 이안\n");

        let mut wd_nl = RepetitionWatchdog::new(WatchdogConfig::default());
        assert_eq!(wd_nl.push("첫 문장입니다."), WatchdogVerdict::Ok);
        assert!(matches!(
            wd_nl.push("\n\n\n\n\n\n\n\n\n\n"),
            WatchdogVerdict::RepetitionDetected { .. }
        ));
        assert_eq!(wd_nl.clean_text(), "첫 문장입니다.");

        let mut wd_short = RepetitionWatchdog::new(WatchdogConfig::default());
        assert_eq!(wd_short.push("도입 문장입니다. "), WatchdogVerdict::Ok);
        assert!(matches!(
            wd_short.push(&"가나다 ".repeat(6)),
            WatchdogVerdict::RepetitionDetected { .. }
        ));
        assert_eq!(wd_short.clean_text(), "도입 문장입니다.");
    }

    #[test]
    fn reasoning_watchdog_allows_self_editing_rehearsals_but_catches_real_loops() {
        let mut wd = RepetitionWatchdog::new(WatchdogConfig::for_reasoning());
        let rehearsal_chunks = [
            "도입 문장의 어조를 먼저 점검해 보자. ",
            "기내에서 내려 두 시간이 지났지만 유나의 정장은 여전히 단정했다. ",
            "분위기가 괜찮은데, 차가운 공항 밖 밤공기를 한 문장 덧붙일까? ",
            "기내에서 내려 두 시간이 지났지만 유나의 정장은 여전히 단정했다. ",
            "차가운 새벽 공기를 가르며 검은 승용차가 터미널 입구로 천천히 미끄러져 ",
            "아니, 첫 문장 리듬은 그대로 두고 뒤 문장만 다듬자. ",
            "기내에서 내려 두 시간이 지났지만 유나의 정장은 여전히 단정했다. ",
            "차가운 새벽 공기를 가르며 검은 승용차가 터미널 입구로 천천히 미끄러져 ",
            "두 번째 후보와 나란히 두고 흐름을 다시 읽어 보자. ",
            "차가운 새벽 공기를 가르며 검은 승용차가 터미널 입구로 천천히 미끄러져 ",
            "기내에서 내려 두 시간이 지났지만 유나의 정장은 여전히 단정했다. ",
            "차가운 새벽 공기를 가르며 검은 승용차가 터미널 입구로 천천히 미끄러져 들어왔다.",
        ];
        for chunk in rehearsal_chunks {
            assert_eq!(wd.push(chunk), WatchdogVerdict::Ok);
        }

        // 3 consecutive identical long sentences (>= 24 chars) still abort in reasoning.
        let mut wd_consec = RepetitionWatchdog::new(WatchdogConfig::for_reasoning());
        let repeated_sentence =
            "검은 안개가 성벽 아래까지 조용히 밀려들기 시작했고 병사들이 숨을 죽였다. ";
        assert_eq!(wd_consec.push(repeated_sentence), WatchdogVerdict::Ok);
        assert_eq!(wd_consec.push(repeated_sentence), WatchdogVerdict::Ok);
        assert!(matches!(
            wd_consec.push(repeated_sentence),
            WatchdogVerdict::RepetitionDetected { .. }
        ));

        // 6x repeated 12-word phrase inside the trailing window still aborts in reasoning.
        let mut wd_ngram = RepetitionWatchdog::new(WatchdogConfig::for_reasoning());
        let repeated_phrase =
            " 그때 어두운 복도 끝에서 낡은 철문을 두드리는 낯선 그림자의 발소리가 천천히 다가오며";
        for _ in 0..5 {
            assert_eq!(wd_ngram.push(repeated_phrase), WatchdogVerdict::Ok);
        }
        match wd_ngram.push(repeated_phrase) {
            WatchdogVerdict::RepetitionDetected { reason, .. } => {
                assert!(
                    reason.contains("12-word phrase repeated 6 times"),
                    "unexpected abort reason: {reason}"
                );
            }
            WatchdogVerdict::Ok => panic!("expected 6x 12-word phrase loop to abort"),
        }
    }
}
