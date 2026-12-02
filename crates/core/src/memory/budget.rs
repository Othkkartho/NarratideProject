//! Korean-aware conservative token estimation, adaptive calibration, and context budgeting.

use crate::config::DEFAULT_KO_TOKENS_PER_CHAR;

/// Conservative character-weighted token estimator calibrated against server usage reports.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenEstimator {
    /// Average tokens per Hangul character (default `1.35`).
    pub ko_tokens_per_char: f64,
}

impl Default for TokenEstimator {
    fn default() -> Self {
        Self {
            ko_tokens_per_char: DEFAULT_KO_TOKENS_PER_CHAR,
        }
    }
}

impl TokenEstimator {
    /// Creates an estimator with the given Korean character-to-token multiplier.
    pub fn new(ko_tokens_per_char: f64) -> Self {
        Self {
            ko_tokens_per_char: ko_tokens_per_char.clamp(0.5, 3.0),
        }
    }

    /// Estimates token count conservatively for Korean/English/mixed prose.
    pub fn estimate_tokens(&self, text: &str) -> u32 {
        if text.is_empty() {
            return 0;
        }
        let mut total = 0.0_f64;
        for ch in text.chars() {
            if is_hangul(ch) {
                total += self.ko_tokens_per_char;
            } else if is_cjk_or_kana(ch) {
                total += 1.5;
            } else if ch.is_ascii_whitespace() {
                total += 0.35;
            } else if ch.is_ascii() {
                total += 0.45;
            } else {
                total += 1.0;
            }
        }
        total.ceil() as u32
    }

    /// Updates `ko_tokens_per_char` via exponential moving average against actual server usage.
    pub fn calibrate_ratio(current: f64, prompt_chars: usize, actual_prompt_tokens: u32) -> f64 {
        if prompt_chars < 50 || actual_prompt_tokens == 0 {
            return current.clamp(0.5, 3.0);
        }
        let observed = (actual_prompt_tokens as f64) / (prompt_chars as f64);
        let updated = 0.8 * current + 0.2 * observed;
        updated.clamp(0.5, 3.0)
    }

    /// Counts Unicode scalar characters (used consistently for Korean manuscript lengths).
    pub fn count_chars(text: &str) -> usize {
        text.chars().count()
    }
}

/// Computes safe prompt input token budget from `context_limit` and `reserved_output_tokens`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenBudget {
    pub context_limit: u32,
    pub reserved_output_tokens: u32,
    pub safety_margin: u32,
}

impl TokenBudget {
    /// Creates a budget with the standard 512-token chat-template/schema safety margin.
    pub fn new(context_limit: u32, reserved_output_tokens: u32) -> Self {
        Self {
            context_limit,
            reserved_output_tokens,
            safety_margin: 512,
        }
    }

    /// Creates a budget with an explicit safety margin.
    pub fn with_margin(
        context_limit: u32,
        reserved_output_tokens: u32,
        safety_margin: u32,
    ) -> Self {
        Self {
            context_limit,
            reserved_output_tokens,
            safety_margin,
        }
    }

    /// Maximum allowed input tokens: `min(floor(context_limit * 0.75), context_limit - reserved - margin)`.
    pub fn input_budget(&self) -> u32 {
        let cap_75 = (self.context_limit as f64 * 0.75).floor() as u32;
        let reserved_headroom = self.context_limit.saturating_sub(
            self.reserved_output_tokens
                .saturating_add(self.safety_margin),
        );
        cap_75.min(reserved_headroom)
    }
}

fn is_hangul(ch: char) -> bool {
    ('\u{AC00}'..='\u{D7A3}').contains(&ch)
        || ('\u{1100}'..='\u{11FF}').contains(&ch)
        || ('\u{3130}'..='\u{318F}').contains(&ch)
}

fn is_cjk_or_kana(ch: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&ch)
        || ('\u{3400}'..='\u{4DBF}').contains(&ch)
        || ('\u{3040}'..='\u{30FF}').contains(&ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_korean_and_mixed_text_conservatively() {
        let est = TokenEstimator::default();
        let ko = "차가운 바람이 성벽을 스쳤다.";
        let tokens = est.estimate_tokens(ko);
        // 13 non-space Hangul/punct + 3 spaces -> roughly 15..25 tokens
        assert!((14..=28).contains(&tokens), "unexpected tokens: {tokens}");
        assert_eq!(TokenEstimator::count_chars(ko), 16);
    }

    #[test]
    fn computes_75_percent_and_reserved_output_budget() {
        let b1 = TokenBudget::new(24_576, 2_200);
        // 75% of 24576 = 18432; 24576 - (2200 + 512) = 21864 -> min is 18432
        assert_eq!(b1.input_budget(), 18_432);

        let b2 = TokenBudget::new(4_096, 1_500);
        // 75% of 4096 = 3072; 4096 - (1500 + 512) = 2084 -> min is 2084
        assert_eq!(b2.input_budget(), 2_084);
    }

    #[test]
    fn calibrates_ratio_with_clamp() {
        let next = TokenEstimator::calibrate_ratio(1.35, 1000, 1600);
        assert!((next - 1.40).abs() < 1e-6);

        let clamped_low = TokenEstimator::calibrate_ratio(0.55, 1000, 100);
        assert!(clamped_low >= 0.5);

        let clamped_high = TokenEstimator::calibrate_ratio(2.9, 1000, 5000);
        assert!(clamped_high <= 3.0);
    }
}
