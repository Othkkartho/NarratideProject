# Changelog

## [0.5.0] - 2026-12-07

### Changed
- **Unified Stage 5 Proofreading & Revision (`crates/core`, `crates/desktop`, `crates/cli`, `prompts/`)**:
  - Merged the former Stage 5A (`Overlap Audit`) and Stage 5B (`Surgical Proofreading`) into a single integrated **Stage 5 (`5. 퇴고` / `5. Proofread & Revise`)** execution flow.
  - Integrated cross-episode overlap/duplication verification (`audit_chapter_overlaps_cancellable` / `audit_project_overlaps_cancellable`), deterministic intra-episode duplicate-paragraph & repeated-sentence detection (`detect_intra_chapter_repetition_hints`), foreign-script Koreanization checks, and minimal-invasive paragraph revision into `proofread_chapter` and `proofread_all_chapters_with_audit_cancellable` (`prompts/proofread_patch.j2` receives overlap & repetition alerts directly).
  - Simplified Desktop UI (`#tab-review` and Full-Auto options) and CLI (`narratide proofread` / `narratide auto`) to expose a single unified Stage 5 (`퇴고`) control surface while keeping legacy `audit-overlap` hidden for CLI script backwards compatibility.

### Fixed
- **Stage 4 Reasoning Watchdog False Positives & Empty-Prose Recovery (`crates/core/src/llm/`, `crates/core/src/pipeline/drafting.rs`)**:
  - Added `WatchdogConfig::max_consecutive_sentence_repeats` and `WatchdogConfig::for_reasoning()` (`ngram_words = 12`, `max_ngram_repeats = 6`, `min_sentence_chars = 24`, `max_sentence_repeats = 6`, `max_consecutive_sentence_repeats = 3`) and switched `reasoning_watchdog` in `stream_with_watchdog` to use it so normal `<think>` self-editing rehearsals no longer abort before prose output, while final prose keeps strict default thresholds and genuine reasoning loops still abort.
  - Updated `draft_chapter` retry handling to set `enable_thinking = false` across beat retries (and subsequent continuation/length-guard passes) whenever a stream aborts inside reasoning or returns empty prose, preventing 3-attempt empty-prose failures.

## [0.4.2] - 2026-12-07

### Fixed
- **Stage 2 Synopsis Thinking Ceiling & Empty-Prose Recovery (`crates/core`, `crates/desktop`)**:
  - Replaced the inverted `max_reasoning_chars_ceiling` formula (which previously shrank to `1,681` chars when `enable_thinking = true`, aborting synopsis generation before prose output) with a `12,000..=36,000` char runaway safety cap and added `SamplingPreset::effective_completion_max_tokens` to allocate thinking headroom on top of `max_tokens`/`num_predict`.
  - Added automatic Stage 2 retry (`MAX_SYNOPSIS_ATTEMPTS = 2`) in `generate_synopsis` that disables `<think>` on retry if the first attempt hits a reasoning ceiling/repetition abort or produces empty prose, and updated `generate_structured_cancellable` to disable thinking and omit empty assistant messages on retry.
  - Formatted Stage 2 repetition warnings cleanly in Desktop UI instead of `#0-0`.
- **LM Studio `reasoning_effort` Warning Compatibility (`crates/core/src/llm/openai_compat.rs`)**:
  - Restricted top-level `reasoning_effort` (`"low"`/`"medium"`/`"high"`/`"none"`) to OpenAI reasoning-effort model families (`gpt-oss`, `o1`, `o3`, `o4`), omitting it for binary `'on'`/`'off'` local GGUF models (e.g. `Ornith-1.5-35B-A3B`) that rely on `chat_template_kwargs.enable_thinking`.

## [0.4.1] - 2026-12-07

### Fixed
- **Strict `"state": "loaded"` Model Auto-Detection (`crates/core`, `crates/desktop`, `crates/cli`)**:
  - Updated `ModelInfo` and `LlmProvider::list_loaded_models` (`filter_loaded_models`) so auto-detection strictly filters models by `"state": "loaded"` (excluding `"not-loaded"`, `"unloaded"`, and embedding models) and reports a clear error (`"로딩된 모델이 없습니다. 모델을 로딩한 후 다시 시도해 주세요."`) whenever zero models are loaded across model probe, context detection, and Doctor diagnostics.
  - Updated `OpenAiCompatProvider` to inspect `state` across both LM Studio `/api/v0/models` and `/v1/models`, suppress `max_context_length` for unloaded models, support `/api/v0`/`/api/v1` base URL origins, and prefer `"state": "loaded"` entries in `health_check()` and context detection.
  - Updated `OllamaProvider::list_loaded_models` to resolve actively loaded models from `/api/ps`.
  - Removed the hardcoded `#init-model` default in Desktop UI and ignored stale/unloaded `preferredModel` values unless manual editing is enabled, and made `narratide init --model` auto-detect the loaded model when omitted.

### Added
- **Post-Update Restart Confirmation Modal & Self-Restart (`crates/core`, `crates/desktop`)**:
  - Added a post-update confirmation popup (`"재시작 하시겠습니까?"`) in App Settings that automatically spawns the newly updated binary (`restart_app` + `resolve_restart_executable` handling `.old` and `" (deleted)"` paths) and exits the old process when confirmed.

## [0.4.0] - 2026-12-07

### Added
- **Per-Stage Model Profile Customization (`crates/core`, `crates/desktop`, `crates/cli`)**:
  - Independent Stage 1~6 configuration (`enable_thinking`, `think_budget_ratio`, `max_tokens`, `temperature`, `top_p`) editable regardless of auto-lock rules.
  - Custom model profiles with parameter size range (`min_param_b` ~ `max_param_b` B), strict duplicate-name rejection, and automatic matching against detected models (presenting a selection dropdown when multiple profiles overlap).
  - Model profile sharing via standard JSON and YAML export/import (`narratide profiles` CLI + Desktop Model Profiles tab).
- **Folder Shortcuts**:
  - Added direct OS file explorer shortcuts inside Genre Profiles, Glossary, and Model Profiles views.
- **macOS CI/CD & Release Packaging**:
  - Added `macos-latest` runner to `.github/workflows/ci.yml` and universal `aarch64` + `x86_64` `.dmg` and `.zip` asset packaging to `.github/workflows/release.yml`.

### Improved
- **OS File Explorer Integration**: Validated project directory existence, directory type, and accessibility before launching Windows Explorer, macOS Finder, or `xdg-open`, returning descriptive errors when missing.
- **Full-Auto Stage Range & Toggles**: Added configurable `start_stage..=end_stage` (`1..=6`) and independent toggles for Stage 5A (Overlap Audit), Stage 5B (Proofread), and Stage 6 (Export), cleanly skipping excluded stages.
- **Pre-Creation LLM Environment Gate & Locking**: Enabled `[Create & Initialize Project]` only after `[Load Models & Detect Context]` succeeds; resolved model size by priority (1st: API metadata, 2nd: Model ID string parsing) and locked detected fields unless `[Allow editing detected model info]` is enabled in App Settings.
- **Complete Korean Localization**: Translated remaining UI status badges, stage labels, overview metrics, patch categories/statuses, and notifications into standard Korean terminology.
- **macOS Bundle Writable Data Paths**: Anchored config, log, and relative workspace paths to `~/Library/Application Support/Narratide` when launched from a macOS `.app` bundle.
