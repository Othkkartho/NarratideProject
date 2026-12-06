# Changelog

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
