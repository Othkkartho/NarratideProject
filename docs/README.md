# Narratide 설계 문서 (Design Documentation)

**Narratide**는 26B~31B급 중소형 로컬 LLM(기준 테스트 환경: **LM Studio + Gemma 4 31B**)의 제한된 컨텍스트 윈도우, 출력 토큰 상한, 그리고 장문 집필 시 발생하는 문맥 유실(Lost in the Middle)·반복(Repetition)·문장 짤림(Truncation) 문제를 구조적으로 해결하여 일관성 있는 한국어 장편 소설을 안정적으로 집필하기 위한 **API-Only Rust 애플리케이션**입니다.

> [!NOTE]
> 본 문서 세트는 실제 Rust 코드 구현에 앞서 전체 시스템 아키텍처, 5단계 집필·퇴고 파이프라인, 모델 파라미터 한계 대응 전략, 데이터 모델, 그리고 단계별 구현 계획을 정의한 설계 기준서입니다.

---

## 1. 핵심 목표 및 제약 사양

| 항목 | 설계 사양 | 비고 |
| :--- | :--- | :--- |
| **회차별 목표 분량** | 기본 **2,500 ~ 5,500자** (한국어 기준) | 사용자 지정 가능, 최대 **10,000자 이하** |
| **총 회차 수** | 기본 **20편 이상**, 권장 **50편** | 사용자 지정 가능, 최대 **100편 이내** |
| **LLM 연동 방식** | **API-Only** (외부 서버 HTTP 호출 전용) | 앱 내부 모델 로딩(`llama.cpp` 임베딩 등) 금지 |
| **기준 테스트 모델** | **LM Studio + Gemma 4 31B** | Ollama(`/api/chat`) 및 소형/대형 모델 프로필 동시 지원 |
| **저장 및 복구** | **SQLite + `.txt` 파일 이중 영속성** | 단계/비트 완료 즉시 저장, 중단 시 실패 지점 재개(Resume) |
| **플랫폼 우선순위** | **앱(App) 우선** (`core` → `cli` → Tauri `desktop`) | **웹(`web`)은 앱 완전 개발 완료 후 착수 (일정 미정 / TBD)** |

---

## 2. 문서 목차

| 문서 | 제목 | 주요 내용 |
| :--- | :--- | :--- |
| [01_ARCHITECTURE.md](01_ARCHITECTURE.md) | 시스템 아키텍처 및 Rust Workspace 설계서 | API-Only 원칙, Workspace 구조(`core`/`cli`/`desktop`/`web`), 이벤트 스트림, 기술 스택 |
| [02_WORKFLOW_AND_PIPELINE.md](02_WORKFLOW_AND_PIPELINE.md) | 5단계 집필·검증·퇴고 파이프라인 설계서 | 주제 선정 → 시놉시스 → 트리트먼트 → 본문 집필(3-Tier/Beat) → 교차 중복 검사 & 최소 침습 퇴고 |
| [03_LLM_AND_LIMITS_STRATEGY.md](03_LLM_AND_LIMITS_STRATEGY.md) | LLM 어댑터 및 파라미터 한계 대응 전략서 | Gemma 4 31B 튜닝, 소형/중형/대형 모델 프로필, 토큰 버짓, 짤림·반복 4중 방어 |
| [04_DATA_MODEL_AND_STORAGE.md](04_DATA_MODEL_AND_STORAGE.md) | 데이터 모델 및 이중 영속성 설계서 | SQLite DDL, ER 다이어그램, 워크스페이스 `.txt` 파일 구조, 파일-DB 해시 동기화 |
| [05_IMPLEMENTATION_PLAN_AND_ROADMAP.md](05_IMPLEMENTATION_PLAN_AND_ROADMAP.md) | 구현 계획 및 로드맵 | Phase 0~4 단계별 구현 계획, Gemma 4 31B 검증 매트릭스, 리스크 대응, 웹 일정 미정(TBD) |
| [06_PHASE2_GEMMA4_VERIFICATION_REPORT.md](06_PHASE2_GEMMA4_VERIFICATION_REPORT.md) | Phase 2 실전 검증 리포트 (LM Studio + Gemma 4 31B) | 실측 속도, Thinking 비활성화/런어웨이 방어/JSON 폴백 수정 내역 및 검증 매트릭스 |

---

## 3. 전체 5단계 소설 집필 워크플로우 요약

사용자가 정의한 집필 절차는 **선형적 일괄 생성**이 아니라, 각 단계의 산출물을 파일(`.txt`)과 DB에 고정한 뒤 다음 단계로 전달하고 마지막에 **교차 중복 검증 + 최소 침습 퇴고**를 수행하는 파이프라인입니다.

```mermaid
flowchart LR
    S1["Stage 1: 주제 및 시스템 프롬프트 설정"] --> S2["Stage 2: 시놉시스 생성 및 저장"]
    S2 --> S3["Stage 3: 아크 기반 트리트먼트 구성"]
    S3 --> S4["Stage 4: 1편씩 비트 분할 집필 (txt 저장)"]
    S4 --> S5A["Stage 5A: 2~3편 묶음 및 앞/중/끝 슬라이스 중복 검증"]
    S5A -->|"중복/이탈 발견"| S4Fix["문제 구간 표적 재생성"]
    S4Fix --> S5A
    S5A -->|"검증 통과"| S5B["Stage 5B: 1편씩 최소 침습 회고 및 한글화 퇴고"]
    S5B --> EXP["Stage 6: 최종 txt / md 병합 내보내기"]
```

---

## 4. 핵심 설계 차별점

1. **문단 단위 최소 침습 퇴고 (Surgical Proofreading)**
   - AI에게 통째로 수정을 맡기면 멀쩡한 문장까지 개작해 문체가 훼손되는 문제를 막기 위해, 전체 재작성을 금지하고 **문단 ID 기반 Search-Replace 패치 목록**만 생성합니다.
   - 한자·영어·일본어 등 비한글 표기를 한글로 순화하고 비문/오탈자만 교정하며, Rust 가드레일이 원문 보존율(Retention Ratio)을 검증해 과잉 수정을 자동 차단합니다.
2. **모델 파라미터 한계 탄력 대응 (`ModelProfile` & Token Budget)**
   - 작은 컨텍스트/파라미터 모델에서는 비트(Beat)와 트리트먼트 아크를 더 잘게 쪼개고, 큰 모델에서는 더 넓은 컨텍스트와 큰 단위로 처리하여 **짤림(Truncation)과 동어 반복(Repetition Loop)**을 구조적으로 억제합니다.
3. **하이브리드 중복 감사 (Deterministic + Semantic)**
   - 2~3편 묶음 교차 검증과 회차별 앞/중/끝(Head/Middle/Tail) 슬라이스 비교를 결합해, Rust의 Zero-Token N-gram/SimHash 분석 후 LLM 의미적 중복 검사를 수행합니다.
