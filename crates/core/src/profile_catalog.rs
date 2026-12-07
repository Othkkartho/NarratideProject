//! Persistent catalog of built-in and custom [`ModelProfile`] definitions,
//! parameter-size range matching, duplicate-name enforcement, and JSON/YAML sharing.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{ModelProfile, ModelTier};
use crate::error::{CoreError, CoreResult};
use crate::settings::default_config_dir;
use crate::storage::ProjectStorage;

/// Serialization format used when sharing model profiles externally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileShareFormat {
    Json,
    Yaml,
}

impl ProfileShareFormat {
    /// Parses `"json"` or `"yaml"`/`"yml"` (case-insensitive).
    pub fn from_str_name(raw: &str) -> CoreResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "yaml" | "yml" => Ok(Self::Yaml),
            other => Err(CoreError::Validation(format!(
                "unsupported profile share format '{other}' (expected 'json' or 'yaml')"
            ))),
        }
    }

    /// Returns the canonical lowercase file extension (`"json"` or `"yaml"`).
    pub fn extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Yaml => "yaml",
        }
    }
}

/// Wrapper bundle emitted when exporting one or more model profiles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProfileShareBundle {
    pub format_version: String,
    pub profiles: Vec<ModelProfile>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ModelProfileCatalogFile {
    #[serde(default)]
    profiles: Vec<ModelProfile>,
}

/// Returns the 3 built-in model profiles (`small`, `medium`, `large`) with parameter ranges
/// and independent Stage 1~6 settings populated.
pub fn builtin_model_profiles() -> Vec<ModelProfile> {
    vec![
        ModelProfile::small(),
        ModelProfile::medium_gemma4_31b(),
        ModelProfile::large(),
    ]
}

/// Normalizes an arbitrary profile name/ID into safe lowercase ASCII (`a-z`, `0-9`, `_`, `-`).
pub fn sanitize_profile_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if (ch == '_' || ch == '-' || ch.is_whitespace()) && !out.is_empty() && !prev_sep {
            out.push('-');
            prev_sep = true;
        }
    }
    while out.ends_with(['_', '-']) {
        out.pop();
    }
    out.chars().take(48).collect()
}

/// Manages persistent model profiles stored in `<config_dir>/model_profiles.toml`.
#[derive(Debug, Clone)]
pub struct ModelProfileCatalog {
    config_dir: PathBuf,
    profiles: Vec<ModelProfile>,
}

impl ModelProfileCatalog {
    /// Loads `model_profiles.toml` from `config_dir`, seeding the 3 built-in profiles on first run.
    pub fn load_from_dir(config_dir: &Path) -> CoreResult<Self> {
        fs::create_dir_all(config_dir)?;
        let catalog_path = config_dir.join("model_profiles.toml");

        let profiles = if catalog_path.is_file() {
            let raw = fs::read_to_string(&catalog_path)?;
            let parsed: ModelProfileCatalogFile = toml::from_str(&raw)?;
            if parsed.profiles.is_empty() {
                builtin_model_profiles()
            } else {
                parsed
                    .profiles
                    .into_iter()
                    .map(ModelProfile::with_populated_stage_configs)
                    .collect()
            }
        } else {
            let defaults = builtin_model_profiles();
            let serialized = toml::to_string_pretty(&ModelProfileCatalogFile {
                profiles: defaults.clone(),
            })?;
            ProjectStorage::atomic_write_text(&catalog_path, &serialized)?;
            defaults
        };

        Ok(Self {
            config_dir: config_dir.to_path_buf(),
            profiles,
        })
    }

    /// Loads the catalog from `<default_app_root_dir>/config`.
    pub fn load_default() -> CoreResult<Self> {
        Self::load_from_dir(&default_config_dir())
    }

    /// Returns the filesystem directory containing `model_profiles.toml`.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Returns all registered model profiles (built-in and custom).
    pub fn list(&self) -> &[ModelProfile] {
        &self.profiles
    }

    /// Finds a profile by ID or display name (case-insensitive).
    pub fn find(&self, id_or_name: &str) -> Option<&ModelProfile> {
        let needle = id_or_name.trim();
        if needle.is_empty() {
            return None;
        }
        self.profiles.iter().find(|p| {
            p.id.eq_ignore_ascii_case(needle) || p.name.trim().eq_ignore_ascii_case(needle)
        })
    }

    /// Resolves a profile by ID/name or falls back to the built-in constructors.
    pub fn resolve_or_builtin(&self, id_or_name: &str) -> ModelProfile {
        if let Some(found) = self.find(id_or_name) {
            return found.clone().with_populated_stage_configs();
        }
        match id_or_name.trim().to_ascii_lowercase().as_str() {
            "small" => ModelProfile::small(),
            "large" => ModelProfile::large(),
            _ => ModelProfile::medium_gemma4_31b(),
        }
    }

    /// Returns all profiles whose `[min_param_b, max_param_b]` range covers `param_b` (billions).
    pub fn match_by_param_size(&self, param_b: f64) -> Vec<ModelProfile> {
        if !param_b.is_finite() || param_b <= 0.0 {
            return Vec::new();
        }
        const EPS: f64 = 1e-6;
        self.profiles
            .iter()
            .filter(|p| param_b + EPS >= p.min_param_b && param_b - EPS <= p.max_param_b)
            .cloned()
            .collect()
    }

    /// Creates a new custom model profile, strictly blocking duplicate names or IDs.
    pub fn create_custom(&mut self, mut profile: ModelProfile) -> CoreResult<ModelProfile> {
        profile.name = profile.name.trim().to_string();
        if profile.name.is_empty() {
            return Err(CoreError::Validation(
                "프로필 이름을 입력해야 합니다.".to_string(),
            ));
        }

        if self
            .profiles
            .iter()
            .any(|p| p.name.trim().eq_ignore_ascii_case(&profile.name))
        {
            return Err(CoreError::Validation(format!(
                "이미 동일한 이름의 모델 프로필이 존재합니다: '{}'",
                profile.name
            )));
        }

        let mut clean_id = sanitize_profile_id(&profile.id);
        if clean_id.is_empty() {
            clean_id = sanitize_profile_id(&profile.name);
        }
        if clean_id.is_empty() {
            clean_id = format!("custom-{}", &ProjectStorage::sha256_hex(&profile.name)[..8]);
        }

        if self
            .profiles
            .iter()
            .any(|p| p.id.eq_ignore_ascii_case(&clean_id))
        {
            return Err(CoreError::Validation(format!(
                "이미 동일한 ID의 모델 프로필이 존재합니다: '{clean_id}'"
            )));
        }

        profile.id = clean_id;
        profile.builtin = false;
        profile.tier = ModelTier::Custom;
        profile = profile.with_populated_stage_configs();
        profile.validate_definition()?;

        self.profiles.push(profile.clone());
        self.save_catalog()?;
        Ok(profile)
    }

    /// Updates an existing model profile (both built-in and custom profiles are editable).
    pub fn update_existing(&mut self, mut profile: ModelProfile) -> CoreResult<ModelProfile> {
        profile.name = profile.name.trim().to_string();
        let target_id = profile.id.trim().to_string();
        let idx = self
            .profiles
            .iter()
            .position(|p| p.id.eq_ignore_ascii_case(&target_id))
            .ok_or_else(|| CoreError::NotFound(format!("model profile '{target_id}'")))?;

        if profile.name.is_empty() {
            return Err(CoreError::Validation(
                "프로필 이름을 입력해야 합니다.".to_string(),
            ));
        }

        if self
            .profiles
            .iter()
            .enumerate()
            .any(|(i, other)| i != idx && other.name.trim().eq_ignore_ascii_case(&profile.name))
        {
            return Err(CoreError::Validation(format!(
                "이미 동일한 이름의 모델 프로필이 존재합니다: '{}'",
                profile.name
            )));
        }

        let existing = &self.profiles[idx];
        profile.id = existing.id.clone();
        profile.builtin = existing.builtin;
        if existing.builtin {
            profile.tier = existing.tier;
        } else {
            profile.tier = ModelTier::Custom;
        }
        profile = profile.with_populated_stage_configs();
        profile.validate_definition()?;

        self.profiles[idx] = profile.clone();
        self.save_catalog()?;
        Ok(profile)
    }

    /// Deletes a custom profile (built-in profiles cannot be deleted).
    pub fn delete(&mut self, id: &str) -> CoreResult<()> {
        let idx = self
            .profiles
            .iter()
            .position(|p| p.id.eq_ignore_ascii_case(id.trim()))
            .ok_or_else(|| CoreError::NotFound(format!("model profile '{id}'")))?;

        if self.profiles[idx].builtin {
            return Err(CoreError::Validation(format!(
                "기본 제공 모델 프로필('{id}')은 삭제할 수 없습니다 (기본값 복원만 가능)."
            )));
        }

        self.profiles.remove(idx);
        self.save_catalog()
    }

    /// Restores a built-in profile (`small`, `medium`, `large`) to its factory defaults.
    pub fn reset_builtin(&mut self, id: &str) -> CoreResult<ModelProfile> {
        let defaults = builtin_model_profiles();
        let template = defaults
            .into_iter()
            .find(|p| p.id.eq_ignore_ascii_case(id.trim()))
            .ok_or_else(|| CoreError::NotFound(format!("built-in model profile '{id}'")))?;

        if let Some(existing) = self
            .profiles
            .iter_mut()
            .find(|p| p.id.eq_ignore_ascii_case(&template.id))
        {
            *existing = template.clone();
        } else {
            self.profiles.push(template.clone());
        }
        self.save_catalog()?;
        Ok(template)
    }

    /// Serializes either a single profile (`Some(id)`) or all profiles (`None`) to JSON or YAML.
    pub fn export_to_string(
        &self,
        profile_id: Option<&str>,
        format: ProfileShareFormat,
    ) -> CoreResult<String> {
        let profiles = match profile_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                let p = self
                    .find(id)
                    .ok_or_else(|| CoreError::NotFound(format!("model profile '{id}'")))?;
                vec![p.clone().with_populated_stage_configs()]
            }
            None => self
                .profiles
                .iter()
                .cloned()
                .map(ModelProfile::with_populated_stage_configs)
                .collect(),
        };

        let bundle = ModelProfileShareBundle {
            format_version: "1".to_string(),
            profiles,
        };

        match format {
            ProfileShareFormat::Json => Ok(serde_json::to_string_pretty(&bundle)?),
            ProfileShareFormat::Yaml => Ok(serde_yaml::to_string(&bundle)?),
        }
    }

    /// Exports profiles to `out_path` and returns `(out_path, serialized_text)`.
    pub fn export_to_file(
        &self,
        profile_id: Option<&str>,
        format: ProfileShareFormat,
        out_path: &Path,
    ) -> CoreResult<(PathBuf, String)> {
        let content = self.export_to_string(profile_id, format)?;
        ProjectStorage::atomic_write_text(out_path, &content)?;
        Ok((out_path.to_path_buf(), content))
    }

    /// Imports profiles from JSON or YAML text (accepting a bundle, an array, or a single object).
    /// Blocks the entire import if any profile fails validation or collides with existing names.
    pub fn import_from_str(
        &mut self,
        raw: &str,
        format_hint: Option<ProfileShareFormat>,
    ) -> CoreResult<Vec<ModelProfile>> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation(
                "가져올 모델 프로필 내용이 비어 있습니다.".to_string(),
            ));
        }

        let mut incoming = parse_shared_profiles(trimmed, format_hint)?;
        if incoming.is_empty() {
            return Err(CoreError::Validation(
                "가져올 파일에 모델 프로필이 없습니다.".to_string(),
            ));
        }

        let mut batch_names: HashSet<String> = HashSet::new();
        let mut prepared = Vec::with_capacity(incoming.len());

        for mut prof in incoming.drain(..) {
            prof.name = prof.name.trim().to_string();
            if prof.name.is_empty() {
                return Err(CoreError::Validation(
                    "가져온 프로필 중 이름이 비어 있는 항목이 있습니다.".to_string(),
                ));
            }
            let lower_name = prof.name.to_ascii_lowercase();
            if !batch_names.insert(lower_name) {
                return Err(CoreError::Validation(format!(
                    "가져오기 데이터 내부에 중복된 프로필 이름이 있습니다: '{}'",
                    prof.name
                )));
            }
            if self
                .profiles
                .iter()
                .any(|p| p.name.trim().eq_ignore_ascii_case(&prof.name))
            {
                return Err(CoreError::Validation(format!(
                    "이미 동일한 이름의 모델 프로필이 존재합니다: '{}'",
                    prof.name
                )));
            }

            let mut base_id = sanitize_profile_id(&prof.id);
            if base_id.is_empty() {
                base_id = sanitize_profile_id(&prof.name);
            }
            if base_id.is_empty() {
                base_id = format!("imported-{}", &ProjectStorage::sha256_hex(&prof.name)[..8]);
            }
            prof.id = next_unique_profile_id(&self.profiles, &prepared, &base_id);
            prof.builtin = false;
            prof.tier = ModelTier::Custom;
            prof = prof.with_populated_stage_configs();
            prof.validate_definition()?;
            prepared.push(prof);
        }

        self.profiles.extend(prepared.iter().cloned());
        self.save_catalog()?;
        Ok(prepared)
    }

    fn save_catalog(&self) -> CoreResult<()> {
        let catalog_path = self.config_dir.join("model_profiles.toml");
        let serialized = toml::to_string_pretty(&ModelProfileCatalogFile {
            profiles: self.profiles.clone(),
        })?;
        ProjectStorage::atomic_write_text(&catalog_path, &serialized)?;
        Ok(())
    }
}

fn next_unique_profile_id(
    existing: &[ModelProfile],
    pending: &[ModelProfile],
    base_id: &str,
) -> String {
    let taken = |cand: &str| {
        existing.iter().any(|p| p.id.eq_ignore_ascii_case(cand))
            || pending.iter().any(|p| p.id.eq_ignore_ascii_case(cand))
    };
    if !taken(base_id) {
        return base_id.to_string();
    }
    for idx in 2..=9999 {
        let cand = format!("{base_id}-{idx}");
        if !taken(&cand) {
            return cand;
        }
    }
    format!(
        "{base_id}-{}",
        &ProjectStorage::sha256_hex(&format!("{base_id}-{}", existing.len() + pending.len()))[..6]
    )
}

fn parse_shared_profiles(
    raw: &str,
    format_hint: Option<ProfileShareFormat>,
) -> CoreResult<Vec<ModelProfile>> {
    match format_hint {
        Some(ProfileShareFormat::Json) => parse_json_profiles(raw),
        Some(ProfileShareFormat::Yaml) => parse_yaml_profiles(raw),
        None => {
            if raw.starts_with('{') || raw.starts_with('[') {
                parse_json_profiles(raw).or_else(|_| parse_yaml_profiles(raw))
            } else {
                parse_yaml_profiles(raw).or_else(|_| parse_json_profiles(raw))
            }
        }
    }
}

fn parse_json_profiles(raw: &str) -> CoreResult<Vec<ModelProfile>> {
    if let Ok(bundle) = serde_json::from_str::<ModelProfileShareBundle>(raw) {
        return Ok(bundle.profiles);
    }
    if let Ok(list) = serde_json::from_str::<Vec<ModelProfile>>(raw) {
        return Ok(list);
    }
    let single: ModelProfile = serde_json::from_str(raw)?;
    Ok(vec![single])
}

fn parse_yaml_profiles(raw: &str) -> CoreResult<Vec<ModelProfile>> {
    if let Ok(bundle) = serde_yaml::from_str::<ModelProfileShareBundle>(raw) {
        if !bundle.profiles.is_empty() {
            return Ok(bundle.profiles);
        }
    }
    if let Ok(list) = serde_yaml::from_str::<Vec<ModelProfile>>(raw) {
        return Ok(list);
    }
    let single: ModelProfile = serde_yaml::from_str(raw)?;
    Ok(vec![single])
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn seeds_builtins_and_edits_stage_configs() {
        let tmp = tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");
        let mut catalog = ModelProfileCatalog::load_from_dir(&cfg_dir).unwrap();

        assert_eq!(catalog.list().len(), 3);
        let mut medium = catalog.find("medium").unwrap().clone();
        let mut stages = medium.resolved_stage_configs();
        stages.stage_2_synopsis.enable_thinking = true;
        stages.stage_2_synopsis.think_budget_ratio = 0.50;
        stages.stage_2_synopsis.max_tokens = 2_800;
        medium.stage_configs = Some(stages);

        let updated = catalog.update_existing(medium).unwrap();
        assert!(updated.builtin);
        assert!(
            updated
                .resolved_stage_configs()
                .stage_2_synopsis
                .enable_thinking
        );

        let reloaded = ModelProfileCatalog::load_from_dir(&cfg_dir).unwrap();
        let m2 = reloaded.find("medium").unwrap();
        assert!(m2.resolved_stage_configs().stage_2_synopsis.enable_thinking);
        assert_eq!(
            m2.resolved_stage_configs().stage_2_synopsis.max_tokens,
            2_800
        );

        let reset = catalog.reset_builtin("medium").unwrap();
        assert!(
            !reset
                .resolved_stage_configs()
                .stage_2_synopsis
                .enable_thinking
        );
    }

    #[test]
    fn enforces_duplicate_names_and_matches_overlapping_ranges() {
        let tmp = tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");
        let mut catalog = ModelProfileCatalog::load_from_dir(&cfg_dir).unwrap();

        let mut custom = ModelProfile::medium_gemma4_31b();
        custom.id = "gemma4-custom".to_string();
        custom.name = "Gemma4 Custom 26B~35B".to_string();
        custom.min_param_b = 26.0;
        custom.max_param_b = 35.0;

        let created = catalog.create_custom(custom.clone()).unwrap();
        assert!(!created.builtin);
        assert_eq!(created.tier, ModelTier::Custom);

        // Duplicate name (case-insensitive) must be blocked.
        let mut dup = custom.clone();
        dup.id = "another-id".to_string();
        dup.name = "  gemma4 custom 26b~35b ".to_string();
        assert!(catalog.create_custom(dup).is_err());

        // Single match for 12B -> Small only.
        let m_12 = catalog.match_by_param_size(12.0);
        assert_eq!(m_12.len(), 1);
        assert_eq!(m_12[0].id, "small");

        // Overlapping match for 31B -> Medium (20~40B) + Gemma4 Custom (26~35B).
        let m_31 = catalog.match_by_param_size(31.0);
        assert_eq!(m_31.len(), 2);
        assert!(m_31.iter().any(|p| p.id == "medium"));
        assert!(m_31.iter().any(|p| p.id == "gemma4-custom"));
    }

    #[test]
    fn exports_and_imports_json_and_yaml_with_duplicate_blocking() {
        let tmp = tempdir().unwrap();
        let cfg_a = tmp.path().join("cfg_a");
        let cfg_b = tmp.path().join("cfg_b");
        let mut cat_a = ModelProfileCatalog::load_from_dir(&cfg_a).unwrap();

        let mut custom = ModelProfile::medium_gemma4_31b();
        custom.id = "qwen-32b-think".to_string();
        custom.name = "Qwen 32B Thinking".to_string();
        custom.min_param_b = 30.0;
        custom.max_param_b = 34.0;
        let mut stages = custom.resolved_stage_configs();
        stages.stage_4_drafting.enable_thinking = true;
        stages.stage_4_drafting.think_budget_ratio = 0.40;
        custom.stage_configs = Some(stages);
        cat_a.create_custom(custom).unwrap();

        let json_str = cat_a
            .export_to_string(Some("qwen-32b-think"), ProfileShareFormat::Json)
            .unwrap();
        let yaml_str = cat_a
            .export_to_string(Some("qwen-32b-think"), ProfileShareFormat::Yaml)
            .unwrap();

        let mut cat_b = ModelProfileCatalog::load_from_dir(&cfg_b).unwrap();
        let imported = cat_b
            .import_from_str(&json_str, Some(ProfileShareFormat::Json))
            .unwrap();
        assert_eq!(imported.len(), 1);
        assert!(
            imported[0]
                .resolved_stage_configs()
                .stage_4_drafting
                .enable_thinking
        );

        // Re-importing the same profile via YAML must fail due to duplicate name.
        assert!(cat_b
            .import_from_str(&yaml_str, Some(ProfileShareFormat::Yaml))
            .is_err());
    }
}
