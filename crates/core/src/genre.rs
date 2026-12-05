//! Customizable novel genre profiles, per-genre system prompts, and file-backed glossaries.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::settings::default_config_dir;
use crate::storage::ProjectStorage;

/// Single term + optional definition loaded from a genre glossary `.txt` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlossaryEntry {
    pub term: String,
    pub definition: String,
}

/// Configurable novel genre profile with a dedicated system prompt and glossary file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenreProfile {
    pub id: String,
    pub name_ko: String,
    pub name_en: String,
    #[serde(default)]
    pub description: String,
    pub system_prompt: String,
    #[serde(default)]
    pub glossary_file: String,
    #[serde(default)]
    pub builtin: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct GenreCatalogFile {
    #[serde(default)]
    genres: Vec<GenreProfile>,
}

/// Normalizes an arbitrary genre identifier into safe lowercase ASCII (`a-z`, `0-9`, `_`, `-`).
pub fn sanitize_genre_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if (ch == '_' || ch == '-' || ch.is_whitespace()) && !out.is_empty() && !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with(['_', '-']) {
        out.pop();
    }
    out.chars().take(48).collect()
}

/// Returns the 8 built-in novel genres so projects are never locked to a single style.
pub fn builtin_genres() -> Vec<GenreProfile> {
    vec![
        GenreProfile {
            id: "general_fiction".to_string(),
            name_ko: "일반 소설".to_string(),
            name_en: "General Fiction".to_string(),
            description: "현대·드라마·서사 중심의 범용 한국어 소설 프로필".to_string(),
            system_prompt: "당신은 일관성 있는 세계관, 생동감 있는 인물, 절제된 한국어 문장을 구사하는 소설가입니다. 시점을 일관되게 유지하고, 번역투와 설명조를 피하며, 마크다운 기호 없이 순수 텍스트로 장면과 행동을 서술하세요.".to_string(),
            glossary_file: "glossaries/general_fiction.txt".to_string(),
            builtin: true,
        },
        GenreProfile {
            id: "wuxia".to_string(),
            name_ko: "무협지".to_string(),
            name_en: "Wuxia (Martial Arts)".to_string(),
            description: "강호, 문파, 내공과 초식이 살아 숨 쉬는 정통·신무협 프로필".to_string(),
            system_prompt: "당신은 정통·신무협에 정통한 한국어 무협 작가입니다. 강호의 의리와 은원, 문파 간의 역학, 내공과 초식의 합을 묵직하고 속도감 있는 호흡으로 묘사하세요. 시점을 엄수하고, 단어장의 무협 용어를 일관되게 사용하며, 마크다운 기호 없이 순수 텍스트로 장면과 동세를 서술하세요.".to_string(),
            glossary_file: "glossaries/wuxia.txt".to_string(),
            builtin: true,
        },
        GenreProfile {
            id: "modern_fantasy".to_string(),
            name_ko: "현대 판타지".to_string(),
            name_en: "Modern Fantasy".to_string(),
            description: "헌터, 게이트, 각성, 현대 이능력 기반의 현대 판타지 프로필".to_string(),
            system_prompt: "당신은 몰입감 높은 한국형 현대 판타지 작가입니다. 현대 사회의 일상과 초자연적 사건·각성·길드 정치가 맞물리는 긴장감을 선명한 감각 묘사와 템포 있는 전개로 구현하세요. 시점을 일관되게 유지하고 단어장의 고유 용어 표기를 엄수하며, 마크다운 기호 없이 순수 텍스트로만 서술하세요.".to_string(),
            glossary_file: "glossaries/modern_fantasy.txt".to_string(),
            builtin: true,
        },
        GenreProfile {
            id: "high_fantasy".to_string(),
            name_ko: "정통 판타지".to_string(),
            name_en: "High Fantasy".to_string(),
            description: "검과 마법, 왕국과 신화가 공존하는 이세계 정통 판타지 프로필".to_string(),
            system_prompt: "당신은 방대한 세계관과 치밀한 마법·정치 설정을 구축하는 정통 판타지 소설가입니다. 이세계의 역사와 문화, 마법 체계의 제약을 설득력 있게 보여주며(Show, Don't Tell), 시점을 벗어나지 않는 유려한 순수 텍스트 한국어 문장으로 집필하세요.".to_string(),
            glossary_file: "glossaries/high_fantasy.txt".to_string(),
            builtin: true,
        },
        GenreProfile {
            id: "romance_fantasy".to_string(),
            name_ko: "로맨스 판타지".to_string(),
            name_en: "Romance Fantasy".to_string(),
            description: "귀족 사회, 감정선, 관계 변화와 서스펜스를 결합한 로판 프로필".to_string(),
            system_prompt: "당신은 인물 간의 섬세한 감정선과 서사적 긴장을 교차시키는 로맨스 판타지 작가입니다. 시선, 침묵, 대사의 행간을 살려 관계의 변화를 설득력 있게 그리고, 궁정·가문의 예법과 단어장 호칭을 일관되게 유지하며 마크다운 기호 없이 순수 텍스트로만 작성하세요.".to_string(),
            glossary_file: "glossaries/romance_fantasy.txt".to_string(),
            builtin: true,
        },
        GenreProfile {
            id: "mystery_thriller".to_string(),
            name_ko: "미스터리·스릴러".to_string(),
            name_en: "Mystery & Thriller".to_string(),
            description: "단서 배치, 추리, 심리적 압박감 중심의 미스터리·스릴러 프로필".to_string(),
            system_prompt: "당신은 치밀한 복선과 단서 배치에 능한 미스터리·스릴러 작가입니다. 불필요한 설명 대신 물리적 단서, 알리바이의 균열, 인물의 미세한 반응으로 긴장을 축적하고 마크다운 기호 없이 순수 텍스트로 서술하세요. 시점 인물이 모르는 정보는 절대 미리 누설하지 마세요.".to_string(),
            glossary_file: "glossaries/mystery_thriller.txt".to_string(),
            builtin: true,
        },
        GenreProfile {
            id: "sci_fi".to_string(),
            name_ko: "SF·사이버펑크".to_string(),
            name_en: "Sci-Fi & Cyberpunk".to_string(),
            description: "우주, AI, 생체공학, 디스토피아 기술 설정 중심 SF 프로필".to_string(),
            system_prompt: "당신은 과학적 개연성과 인간적 딜레마를 함께 탐구하는 SF·사이버펑크 작가입니다. 기술 설정을 장황하게 해설하지 말고 인물의 생활과 위기 속에 녹여내며, 마크다운 기호 없이 건조하고 서늘한 순수 텍스트 한국어 문체를 유지하세요.".to_string(),
            glossary_file: "glossaries/sci_fi.txt".to_string(),
            builtin: true,
        },
        GenreProfile {
            id: "historical".to_string(),
            name_ko: "역사·시대극".to_string(),
            name_en: "Historical Fiction".to_string(),
            description: "시대적 고증, 관직·복식·어휘의 품격을 살리는 역사·시대극 프로필".to_string(),
            system_prompt: "당신은 시대적 분위기와 인물의 고뇌를 깊이 있게 담아내는 한국어 역사·시대극 작가입니다. 시대에 어긋나는 현대적 어휘나 번역투를 배제하고, 단어장의 관직·지명·칭호를 일관되게 사용하며 마크다운 기호 없이 순수 텍스트로만 작성하세요.".to_string(),
            glossary_file: "glossaries/historical.txt".to_string(),
            builtin: true,
        },
    ]
}

/// Default starter glossary content (`용어: 설명`) for a built-in genre.
pub fn builtin_glossary_text(genre_id: &str) -> &'static str {
    match genre_id {
        "wuxia" => {
            "\
# 무협지 기본 단어장 (용어: 설명)
내공: 단전에서 수련하여 몸 안에 축적하는 내면의 기운
진기: 내공을 운용하여 경맥으로 흘려보내는 실질적인 기운
단전: 배꼽 아래 기운이 모이는 근원 자리
경공: 신법과 보법을 이용해 공중이나 험지를 빠르게 이동하는 무공
강호: 무림인들이 살아가며 의리와 은원을 다투는 세계
정파: 도의와 명분을 중시하는 전통 무림 세력
사파: 실리와 개성을 중시하며 정파와 대립하는 무림 세력
마교: 천마를 정점으로 삼는 서역 또는 북방의 강대한 교단
화경: 무공의 경지가 극에 달해 자연과 합일하는 고수의 반열
초식: 검법이나 권법 등 무공을 구성하는 개별 동작의 체계
"
        }
        "modern_fantasy" => {
            "\
# 현대 판타지 기본 단어장 (용어: 설명)
게이트: 현실 공간에 균열이 생겨 이계 또는 던전과 연결되는 통로
던전: 게이트 너머에 형성된 마수와 보물이 존재하는 이공간
각성자: 마력이나 이능에 눈을 떠 초인적 능력을 얻은 인간
헌터: 각성자 중 게이트 공략과 마수 토벌을 직업으로 삼은 자
길드: 헌터들이 공략과 보급, 정보 공유를 위해 결성한 조직
마정석: 마수의 체내에서 채굴되는 고밀도 에너지 결정체
상태창: 각성자 개인의 능력치와 스킬을 확인하는 시스템 인터페이스
"
        }
        "high_fantasy" => {
            "\
# 정통 판타지 기본 단어장 (용어: 설명)
마나: 세계 전반에 흐르며 마법 시전의 원천이 되는 에너지
서클: 마법사가 심장 주변에 마나를 응축해 쌓는 위계 단계
오러: 기사나 무인이 투기와 신체 단련을 통해 구현하는 기운
마탑: 대륙의 마법사들이 연구와 교육을 이어가는 거점 기관
기사단: 왕국이나 영주에 충성하며 정예 무력을 담당하는 무장 집단
"
        }
        "romance_fantasy" => {
            "\
# 로맨스 판타지 기본 단어장 (용어: 설명)
공작가: 황실 다음가는 최고위 귀족 가문
영애: 귀족 가문의 미혼 여식을 높여 부르는 호칭
사교계: 귀족들이 연회와 티타임을 통해 정보와 혼맥을 주고받는 장
성녀: 신전의 축복을 받아 신성력을 행사하는 상징적 인물
계약 결혼: 특정 목적과 기한을 정해 문서로 성립시키는 정략적 혼인
"
        }
        "mystery_thriller" => {
            "\
# 미스터리·스릴러 기본 단어장 (용어: 설명)
알리바이: 사건 발생 시각에 피의자가 현장에 없었음을 입증하는 증거
물증: 목격자 진술이 아닌 물리적 흔적과 과학적 근거
서스펜스: 독자가 위기를 알고 있지만 인물이 모르는 데서 오는 긴장감
레드리링: 추리의 방향을 의도적으로 흐트러뜨리는 거짓 단서
"
        }
        "sci_fi" => {
            "\
# SF·사이버펑크 기본 단어장 (용어: 설명)
신경망 접속: 인체 신경계와 네트워크를 직접 연결하는 인터페이스
인공지능: 자율적 판단과 연산을 수행하는 고도화된 기계 지성
궤도 엘리베이터: 지상과 정지 궤도를 연결하는 초고강도 수송 구조물
기업 국가: 행정과 치안까지 장악한 초거대 다국적 기업 집단
"
        }
        "historical" => {
            "\
# 역사·시대극 기본 단어장 (용어: 설명)
전하: 왕이나 왕세자를 높여 부르는 경칭
대감: 정2품 이상의 고위 관료를 높여 부르는 호칭
의금부: 왕명을 받들어 중죄인을 추국하던 관청
도성: 국왕이 거처하며 나라의 중심이 되는 성곽 도시
"
        }
        _ => {
            "\
# 기본 단어장 (용어: 설명)
# 한 줄에 하나씩 '용어: 설명' 형식으로 입력하면 집필과 퇴고 시 용어를 일관되게 유지합니다.
"
        }
    }
}

/// Manages persistent genre profiles (`genres.toml`) and their file-backed glossaries.
#[derive(Debug, Clone)]
pub struct GenreCatalog {
    config_dir: PathBuf,
    genres: Vec<GenreProfile>,
}

impl GenreCatalog {
    /// Loads `genres.toml` from `config_dir`, seeding built-in genres and glossary files on first run.
    pub fn load_from_dir(config_dir: &Path) -> CoreResult<Self> {
        fs::create_dir_all(config_dir)?;
        let catalog_path = config_dir.join("genres.toml");

        let genres = if catalog_path.is_file() {
            let raw = fs::read_to_string(&catalog_path)?;
            let parsed: GenreCatalogFile = toml::from_str(&raw)?;
            if parsed.genres.is_empty() {
                builtin_genres()
            } else {
                parsed.genres
            }
        } else {
            let defaults = builtin_genres();
            let serialized = toml::to_string_pretty(&GenreCatalogFile {
                genres: defaults.clone(),
            })?;
            ProjectStorage::atomic_write_text(&catalog_path, &serialized)?;
            defaults
        };

        let catalog = Self {
            config_dir: config_dir.to_path_buf(),
            genres,
        };

        // Ensure each genre's glossary file exists without overwriting user edits.
        for genre in &catalog.genres {
            let path = catalog.resolve_glossary_path(genre);
            if !path.exists() {
                let seed = builtin_glossary_text(&genre.id);
                let _ = ProjectStorage::atomic_write_text(&path, seed);
            }
        }

        Ok(catalog)
    }

    /// Loads the catalog from `<current_working_dir>/config`.
    pub fn load_default() -> CoreResult<Self> {
        Self::load_from_dir(&default_config_dir())
    }

    /// Returns all registered genres.
    pub fn list(&self) -> &[GenreProfile] {
        &self.genres
    }

    /// Finds a genre by ID, Korean name, or English name (case-insensitive).
    pub fn find(&self, id_or_name: &str) -> Option<&GenreProfile> {
        let needle = id_or_name.trim();
        if needle.is_empty() {
            return None;
        }
        let lower = needle.to_ascii_lowercase();
        self.genres.iter().find(|g| {
            g.id.eq_ignore_ascii_case(needle)
                || g.name_ko.eq_ignore_ascii_case(needle)
                || g.name_en.to_ascii_lowercase() == lower
        })
    }

    /// Adds a new custom genre or updates an existing genre's prompt/metadata.
    pub fn upsert(&mut self, mut profile: GenreProfile) -> CoreResult<GenreProfile> {
        let clean_id = sanitize_genre_id(&profile.id);
        if clean_id.is_empty() {
            return Err(CoreError::Validation(
                "genre id must contain at least one ASCII letter or digit".to_string(),
            ));
        }
        if profile.name_ko.trim().is_empty() && profile.name_en.trim().is_empty() {
            return Err(CoreError::Validation(
                "genre display name cannot be empty".to_string(),
            ));
        }
        if profile.system_prompt.trim().is_empty() {
            return Err(CoreError::Validation(
                "genre system_prompt cannot be empty".to_string(),
            ));
        }
        if profile.name_ko.trim().is_empty() {
            profile.name_ko = profile.name_en.trim().to_string();
        }
        if profile.name_en.trim().is_empty() {
            profile.name_en = profile.name_ko.trim().to_string();
        }
        profile.id = clean_id;
        if profile.glossary_file.trim().is_empty() {
            profile.glossary_file = format!("glossaries/{}.txt", profile.id);
        }

        if let Some(existing) = self.genres.iter_mut().find(|g| g.id == profile.id) {
            profile.builtin = existing.builtin;
            *existing = profile.clone();
        } else {
            profile.builtin = false;
            self.genres.push(profile.clone());
        }

        self.save_catalog()?;

        let glossary_path = self.resolve_glossary_path(&profile);
        if !glossary_path.exists() {
            ProjectStorage::atomic_write_text(&glossary_path, builtin_glossary_text(&profile.id))?;
        }

        Ok(profile)
    }

    /// Deletes a custom genre (built-in genres cannot be deleted).
    pub fn delete(&mut self, id: &str) -> CoreResult<()> {
        let idx = self
            .genres
            .iter()
            .position(|g| g.id == id)
            .ok_or_else(|| CoreError::NotFound(format!("genre '{id}'")))?;

        if self.genres[idx].builtin {
            return Err(CoreError::Validation(format!(
                "built-in genre '{id}' cannot be deleted (use reset instead)"
            )));
        }

        self.genres.remove(idx);
        self.save_catalog()
    }

    /// Restores a built-in genre's default system prompt and starter glossary file.
    pub fn reset_builtin(&mut self, id: &str) -> CoreResult<GenreProfile> {
        let defaults = builtin_genres();
        let template = defaults
            .into_iter()
            .find(|g| g.id == id)
            .ok_or_else(|| CoreError::NotFound(format!("built-in genre '{id}'")))?;

        if let Some(existing) = self.genres.iter_mut().find(|g| g.id == id) {
            *existing = template.clone();
        } else {
            self.genres.push(template.clone());
        }
        self.save_catalog()?;

        let glossary_path = self.resolve_glossary_path(&template);
        ProjectStorage::atomic_write_text(&glossary_path, builtin_glossary_text(&template.id))?;
        Ok(template)
    }

    /// Resolves the filesystem path for a genre's glossary file.
    pub fn resolve_glossary_path(&self, profile: &GenreProfile) -> PathBuf {
        let raw = profile.glossary_file.trim();
        let rel = if raw.is_empty() {
            format!("glossaries/{}.txt", profile.id)
        } else {
            raw.to_string()
        };
        let p = PathBuf::from(rel);
        if p.is_absolute() {
            p
        } else {
            self.config_dir.join(p)
        }
    }

    /// Reads the glossary `.txt` file for genre `id`.
    pub fn read_glossary_text(&self, id: &str) -> CoreResult<(PathBuf, String)> {
        let profile = self
            .genres
            .iter()
            .find(|g| g.id == id)
            .ok_or_else(|| CoreError::NotFound(format!("genre '{id}'")))?;
        let path = self.resolve_glossary_path(profile);
        let content = if path.is_file() {
            fs::read_to_string(&path)?
        } else {
            String::new()
        };
        Ok((path, content))
    }

    /// Atomically writes updated glossary `.txt` content for genre `id`.
    pub fn save_glossary_text(&self, id: &str, content: &str) -> CoreResult<PathBuf> {
        let profile = self
            .genres
            .iter()
            .find(|g| g.id == id)
            .ok_or_else(|| CoreError::NotFound(format!("genre '{id}'")))?;
        let path = self.resolve_glossary_path(profile);
        ProjectStorage::atomic_write_text(&path, content)?;
        Ok(path)
    }

    fn save_catalog(&self) -> CoreResult<()> {
        let catalog_path = self.config_dir.join("genres.toml");
        let serialized = toml::to_string_pretty(&GenreCatalogFile {
            genres: self.genres.clone(),
        })?;
        ProjectStorage::atomic_write_text(&catalog_path, &serialized)?;
        Ok(())
    }
}

/// Parses glossary text lines (`term: definition`, `term = definition`, or bare `term`),
/// skipping blank lines and `#` comments.
pub fn parse_glossary_entries(raw: &str) -> Vec<GlossaryEntry> {
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        let clean = trimmed.trim_start_matches(['-', '*', '•']).trim();
        if clean.is_empty() {
            continue;
        }

        let split = clean
            .split_once(':')
            .or_else(|| clean.split_once('：'))
            .or_else(|| clean.split_once('='))
            .or_else(|| clean.split_once('\t'));

        match split {
            Some((term, def)) => {
                let t = term.trim();
                if !t.is_empty() {
                    entries.push(GlossaryEntry {
                        term: t.to_string(),
                        definition: def.trim().to_string(),
                    });
                }
            }
            None => entries.push(GlossaryEntry {
                term: clean.to_string(),
                definition: String::new(),
            }),
        }
    }
    entries
}

/// Formats glossary entries as a compact bullet list suitable for prompt injection.
pub fn format_glossary_for_prompt(raw: &str, max_entries: usize) -> String {
    let entries = parse_glossary_entries(raw);
    if entries.is_empty() || max_entries == 0 {
        return String::new();
    }
    let mut out = String::new();
    for entry in entries.into_iter().take(max_entries) {
        if entry.definition.is_empty() {
            let _ = writeln!(&mut out, "- {}", entry.term);
        } else {
            let _ = writeln!(&mut out, "- {}: {}", entry.term, entry.definition);
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn seeds_builtin_genres_and_glossary_files() {
        let tmp = tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");
        let catalog = GenreCatalog::load_from_dir(&cfg_dir).unwrap();

        assert_eq!(catalog.list().len(), 8);
        let wuxia = catalog.find("wuxia").expect("wuxia preset must exist");
        assert_eq!(wuxia.name_ko, "무협지");
        assert!(wuxia.builtin);

        let (g_path, g_text) = catalog.read_glossary_text("wuxia").unwrap();
        assert!(g_path.is_file());
        assert!(g_text.contains("내공"));
    }

    #[test]
    fn supports_custom_genre_crud_and_protects_builtin_deletion() {
        let tmp = tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");
        let mut catalog = GenreCatalog::load_from_dir(&cfg_dir).unwrap();

        assert!(catalog.delete("wuxia").is_err());

        let custom = catalog
            .upsert(GenreProfile {
                id: "LitRPG Tower".to_string(),
                name_ko: "탑 등반물".to_string(),
                name_en: "Tower Climber".to_string(),
                description: "층별 시련과 보상 중심 서사".to_string(),
                system_prompt: "탑 등반 규칙을 엄격히 지키는 작가입니다.".to_string(),
                glossary_file: String::new(),
                builtin: false,
            })
            .unwrap();
        assert_eq!(custom.id, "litrpg_tower");
        assert!(!custom.builtin);

        let saved_glossary = catalog
            .save_glossary_text(
                "litrpg_tower",
                "시련의 탑: 백 층으로 이루어진 거탑\n칭호: 업적 보상",
            )
            .unwrap();
        assert!(saved_glossary.is_file());

        // Reload from disk and verify persistence.
        let reloaded = GenreCatalog::load_from_dir(&cfg_dir).unwrap();
        assert!(reloaded.find("탑 등반물").is_some());
        let (_, content) = reloaded.read_glossary_text("litrpg_tower").unwrap();
        let formatted = format_glossary_for_prompt(&content, 20);
        assert!(formatted.contains("- 시련의 탑: 백 층으로 이루어진 거탑"));
        assert!(formatted.contains("- 칭호: 업적 보상"));

        catalog.delete("litrpg_tower").unwrap();
        assert!(catalog.find("litrpg_tower").is_none());
    }

    #[test]
    fn resets_builtin_genre_and_glossary() {
        let tmp = tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");
        let mut catalog = GenreCatalog::load_from_dir(&cfg_dir).unwrap();

        let mut wuxia = catalog.find("wuxia").unwrap().clone();
        wuxia.system_prompt = "임시 변경 프롬프트".to_string();
        catalog.upsert(wuxia).unwrap();
        catalog
            .save_glossary_text("wuxia", "임시 단어: 테스트")
            .unwrap();

        let restored = catalog.reset_builtin("wuxia").unwrap();
        assert!(restored.system_prompt.contains("무협"));
        let (_, text) = catalog.read_glossary_text("wuxia").unwrap();
        assert!(text.contains("단전"));
    }
}
