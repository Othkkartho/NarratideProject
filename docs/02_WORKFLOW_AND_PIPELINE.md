# 02. 5단계 소설 집필·검증·최소 침습 퇴고 파이프라인 설계서

본 문서는 사용자가 정의한 소설 집필 흐름(주제 설정 → 시놉시스 → 트리트먼트 → 회차 집필 → 교차 중복 검증 및 1편씩 최소 침습 퇴고)을 26B~31B급 로컬 LLM 환경에서 실패 없이 실행하기 위한 상태 머신과 세부 알고리즘을 정의합니다.

---

## 1. 전체 파이프라인 상태 머신

```mermaid
stateDiagram-v2
    [*] --> TopicSetup: "프로젝트 생성 및 프롬프트 입력"
    TopicSetup --> SynopsisGen: "Stage 2 시작"
    SynopsisGen --> SynopsisReview: "synopsis.txt 저장 및 DB 추출"
    SynopsisReview --> SynopsisGen: "사용자 수정/재생성 요청"
    SynopsisReview --> TreatmentGen: "시놉시스 확정"

    TreatmentGen --> TreatmentReview: "아크 단위 트리트먼트 생성 및 txt 저장"
    TreatmentReview --> TreatmentGen: "회차 조정/재생성"
    TreatmentReview --> DraftingLoop: "트리트먼트 확정"

    state DraftingLoop {
        [*] --> AssembleMemory: "3-Tier 컨텍스트 조립"
        AssembleMemory --> BeatLoop: "비트 분할 실행"
        BeatLoop --> MergeDraft: "ep_NNN.txt 저장"
        MergeDraft --> PostExtract: "요약/캐릭터/복선 갱신"
        PostExtract --> [*]: "다음 회차 또는 완료"
    }

    DraftingLoop --> OverlapAudit: "집필 완료 (또는 2~3편 누적 단위)"
    OverlapAudit --> DraftingLoop: "중복/이탈 발견 시 표적 재생성"
    OverlapAudit --> ProofreadLoop: "중복 검증 통과"

    state ProofreadLoop {
        [*] --> PreScan: "외국어/비문 사전 스캔"
        PreScan --> PatchGen: "문단 ID 패치 목록 생성"
        PatchGen --> GuardrailCheck: "보존율 및 한글화 검증"
        GuardrailCheck --> SaveRevised: "05_revised/ep_NNN.txt 저장"
        SaveRevised --> [*]
    }

    ProofreadLoop --> Completed: "최종 txt/md 내보내기"
    Completed --> [*]
```

---

## 2. Stage 1: 주제 선정 및 시스템 프롬프트 설정 (`TopicSetup`)

사용자로부터 소설의 핵심 구상과 전 과정에 일관되게 유지될 규칙을 입력받습니다.

### 입력 파라미터 및 유효성 제약
| 필드 | 설명 | 기본값 | 허용 범위 |
| :--- | :--- | :--- | :--- |
| `topic_prompt` | 어떤 소설을 쓰고 싶은지에 대한 주제·장르·핵심 아이디어 프롬프트 | 필수 입력 | 10자 이상 |
| `system_prompt` | 시놉시스~퇴고까지 계속 이어질 고정 시스템 프롬프트(작가 페르소나/금기사항 등) | 기본 한국어 소설가 템플릿 + 사용자 추가분 | 필수 |
| `chapter_min_chars` | 회당 최소 목표 글자 수 (공백 포함/제외 옵션 선택 가능, 기본 공백 포함 한국어 글자 수) | **2,500자** | 1,000 ~ 9,500자 |
| `chapter_max_chars` | 회당 최대 목표 글자 수 | **5,500자** | `min` 이상 ~ **10,000자 이하** |
| `target_chapters` | 총 회차 수 | **20편** (권장 **50편**) | **1 ~ 100편 이내** |
| `llm_profile` | 연결 엔드포인트, 모델명, `ModelProfile` (`Small`/`Medium`/`Large`/Custom) | `Medium (Gemma 4 31B)` | - |

### 영속화
- SQLite `projects` 테이블에 저장하고, `00_prompts/topic_prompt.txt`, `00_prompts/system_prompt.txt`, `project.toml`로 즉시 기록합니다.

---

## 3. Stage 2: 시놉시스 작성 및 파일 저장 (`SynopsisGen` → `SynopsisReview`)

### 실행 흐름
1. **컨텍스트 전달**: `system_prompt` + `topic_prompt` + 목표 규모(`target_chapters`편, 회당 `min~max`자)를 `prompts/synopsis.j2`에 바인딩하여 AI에게 전달합니다.
2. **필수 포함 섹션**:
   - **배경 설정**: 세계관, 시대적/공간적 배경, 핵심 규칙(마법/기술/사회 구조 등)
   - **인물 설정**: 주인공·조연·적대자의 이름, 역할, 성격·외형·말투(정적 프로필), 초기 위치·상태·소지품·인간관계(동적 상태)
   - **사건 설정**: 전체 기승전결, 5편 단위 아크(Arc) 흐름, 주요 갈등 및 핵심 복선
   - **시점(POV)**: 1인칭 주인공 / 3인칭 제한 시점 / 3인칭 전지적 시점 등 고정 규칙
   - **문체 가이드**: 문장 호흡, 어조, 묘사 밀도, 대화 비중
3. **2단계 생성 및 구조화 추출**:
   - **Step 2-1 (`ProsePreset`)**: 사람이 읽고 편집하기 좋은 완성된 한국어 시놉시스 산문을 생성하여 `01_synopsis/synopsis.txt`에 저장합니다.
   - **Step 2-2 (`ExtractionPreset`)**: 생성된 `synopsis.txt`를 대상으로 `generate_structured<SynopsisEntities>()`를 호출해 `characters`, `plot_threads`, `pov`, `style_guide`, `worldbuilding`을 추출하고 `01_synopsis/synopsis_structured.json` 및 SQLite에 저장합니다.
4. **사용자 검토 및 수동 편집 동기화**:
   - 사용자가 외부 에디터로 `01_synopsis/synopsis.txt`를 수정하면 SHA-256 해시 비교를 통해 변경을 감지하고 엔티티를 재추출해 DB와 동기화할 수 있습니다.

---

## 4. Stage 3: 회차별 트리트먼트 구성 및 저장 (`TreatmentGen` → `TreatmentReview`)

### 핵심 설계 과제: 50~100편 장편 트리트먼트의 짤림 방지
31B급 모델에게 한 번에 50~100편 분량의 회차별 사건과 핵심 대사를 요청하면 출력 토큰 한계로 인해 15~20편 이후부터 내용이 급격히 부실해지거나 응답이 잘립니다. 이를 해결하기 위해 **아크 단위 청크 생성(Arc-Chunked Generation)**을 사용합니다.

### 아크 단위 청크 생성 알고리즘
1. 총 회차 `target_chapters`를 `treatment_batch_size`(기본 **5편 = 1개 아크**, 소형 모델은 3편) 단위로 분할합니다.
2. 각 아크 청크(`K`화 ~ `K + batch - 1`화) 호출 시 전달하는 입력:
   - `system_prompt` + 시놉시스 핵심(배경/인물/전체 사건)
   - 이전 아크까지의 압축 요약 + 직전 회차(`K-1`화) 트리트먼트 원문
   - 이번 아크(`K ~ K+4`)가 담당해야 할 거시적 전개 목표 및 미회수 복선(`OPEN`) 목록
3. 각 회차 트리트먼트의 필수 출력 스키마(`EpisodeTreatment`):
   - `chapter_number`, `title`
   - `core_events`: 회차 내 시간순 핵심 사건 3~6개
   - `key_dialogues`: 캐릭터 말투가 드러나는 핵심 대사 2~5개
   - `appearing_characters`: 등장인물 이름 목록
   - `chapter_hook`: 다음 화로 이어지는 엔딩 훅
4. **자동 비트(Beat) 분해**:
   - 회차 목표 글자 수(`target_chars`)와 모델의 `safe_chars_per_beat`를 기준으로 각 회차의 `core_events`와 `key_dialogues`를 **3~10개의 순차 비트(`chapter_beats`)**로 자동 매핑해 DB에 저장합니다.
5. **파일 저장**:
   - 전체 합본: `02_treatments/treatment_full.txt`
   - 회차별 개별 파일: `02_treatments/ep_001_treatment.txt` ~ `ep_NNN_treatment.txt`
   - 기존 `.agents/GEMINI.md` 요구사항과 호환되도록 YAML/TOML 형식의 트리트먼트 임포트·익스포트도 지원합니다.

---

## 5. Stage 4: 회차별 본문 집필 (`DraftingLoop`)

1편부터 N편까지 순차적으로 집필하며, 각 회차 완료 즉시 `.txt` 파일로 저장하고 3-Tier 메모리를 갱신합니다.

### 5.1. 3-Tier 계층형 메모리 조립 (2편 이후)
단순 요약 나열 대신 정보 중요도와 최신성에 따라 컨텍스트를 계층화합니다.

| 계층 | 포함 내용 | 목적 |
| :--- | :--- | :--- |
| **Tier 1: Story Bible** | 고정 `system_prompt` + 세계관/시점/문체 + **현재 화에 등장하는 캐릭터의 최신 동적 상태** | 설정 붕괴, 캐릭터 부상/소지품/위치 망각 방지 |
| **Tier 2: Hierarchical Summaries** | - 직전 화(`N-1`): 상세 요약(`summary_detailed`) + 마지막 600~800자 원문(`ending_tail`)<br>- 최근 화(`N-2` ~ `N-4`): 압축 요약(`summary_brief`)<br>- 과거 화(`1` ~ `N-5`): 5편 단위 아크 요약(`arc_summaries`) | 직전 화 어조/장면 연결성 유지 + 50~100편 장기 기억 보존 |
| **Tier 3: Plot Threads** | 현재 `OPEN` 또는 `DEVELOPING` 상태의 미회수 복선 목록 | 복선 방치 및 맥거핀화 방지 |
| **Current Task** | 현재 화 트리트먼트(사건/핵심 대사) + 현재 Beat 지시 + 이전 Beat 마지막 600자 Rolling Tail + 다음 Beat 경계 안내 | 현재 장면 집중 및 분량 확보 |

### 5.2. Beat-by-Beat 순차 집필 및 분량 제어 루프
1. 회차 목표 글자 수에 따라 분할된 Beat `1..M`을 순서대로 실행합니다.
   - 예: 목표 3,000~5,000자 & Gemma 4 31B(`safe_chars_per_beat` ≈ 1,100자) → 3~5개 Beat.
   - 예: 목표 9,000~10,000자 → 8~10개 Beat.
2. **경계 엄수 프롬프트**:
   - *"직전 문맥(Rolling Tail)의 사건을 다시 요약하거나 반복 서술하지 말고, 바로 이어지는 순간부터 서술하라."*
   - *"현재 비트에 배정된 사건만 깊이 있게 묘사하고, 다음 비트의 사건을 미리 앞당겨 쓰지 마라."*
3. **실시간 스트리밍 + 짤림·반복 방어**: 상세 메커니즘은 [03_LLM_AND_LIMITS_STRATEGY.md](03_LLM_AND_LIMITS_STRATEGY.md) 참조.
4. **Length Guard (분량 미달 보강)**:
   - 생성 완료된 비트의 한국어 글자 수가 해당 비트 목표치의 **70% 미만**이면, 보강(Continuation) 프롬프트로 **1회 자동 이어쓰기**를 수행합니다. (단, 이미 반복 징후가 있거나 비트 사건이 완결된 경우 무리한 부풀리기를 막기 위해 상한 검사 후 종료).
5. **체크포인트 커밋**:
   - 각 Beat 완료 즉시 SQLite `chapter_beats`에 커밋합니다. 서버 장애 후 재개 시 `COMPLETED` 비트는 건너뛰고 실패/미완료 비트부터 이어서 생성합니다.
6. **병합 및 저장**:
   - 모든 비트가 완료되면 접합부 공백/문단 경계를 정리해 병합하고 `03_drafts/ep_NNN.txt`로 저장합니다.

### 5.3. 장 완료 후 사후 추출 (`PostExtract`)
회차 초안이 확정되면 `ExtractionPreset`으로 `generate_structured<PostChapterExtraction>()`를 호출합니다:
- `summary_detailed` (400~600자 상세 요약)
- `summary_brief` (120~200자 핵심 사건 요약)
- `character_updates` (등장인물의 바뀐 위치, 부상/컨디션, 소지품, 관계 변화)
- `new_plot_threads` / `resolved_plot_threads` (신규 및 회수된 복선 상태 갱신)
- **5편 단위 아크 요약**: `chapter_number % 5 == 0`일 때 직전 5편의 `summary_detailed`를 종합해 `arc_summaries`를 자동 생성합니다.

---

## 6. Stage 5A: 교차 중복·반복 검증 (`OverlapAudit`)

작성된 소설에 동일한 장면, 대사, 문단, 사건이 중복 생성되지 않았는지 검증하는 단계입니다. 사용자가 요구한 **두 가지 검증 방식**을 모두 통합 지원합니다.

### 6.1. 두 가지 검증 모드
1. **2~3편 묶음 교차 검증 (`BATCH_WINDOW`)**
   - `(1, 2, 3)`, `(3, 4, 5)` 또는 `(N-1, N, N+1)` 슬라이딩 윈도우 단위로 2~3편을 묶어 연속된 회차 사이에 같은 사건을 두 번 쓰거나, 직전 회차 도입부·엔딩을 다음 회차에서 재서술한 경우를 탐지합니다.
2. **구간 슬라이싱 샘플링 검증 (`SLICE_COMPARE`)**
   - 장편 전체(20~100편) 또는 대용량 회차(최대 10,000자)에서 컨텍스트 한계를 넘지 않도록 각 편의 **앞부분(Head 600~800자)**, **중간부분(Middle 600~800자)**, **마지막부분(Tail 600~800자)**을 절단(Slice)해 추출합니다.
   - 추출된 슬라이스들을 **(a) 동일 편 내부(앞 vs 중 vs 끝)** 및 **(b) 타 회차 슬라이스 간** 교차 비교하여 루프성 반복을 탐지합니다.

### 6.2. 하이브리드 2단 검사 엔진
1. **1차 결정적 Rust 분석기 (Zero-Token, 100% 재현 가능)**
   - **표면 중복 탐지**: 문단/문장 정규화 후 5-gram ~ 8-gram Jaccard 유사도, SimHash, 최장 공통 부분문자열(LCS) 계산. 임계치 초과 쌍을 자동 플래그.
   - **언어/표기 사전 스캔**:
     - 한자: `[\u4E00-\u9FFF\u3400-\u4DBF]`
     - 영문: `[A-Za-z]{2,}` (단, 사용자가 허용한 고유명사 화이트리스트 제외 옵션 제공)
     - 일본어(히라가나/가타카나): `[\u3040-\u309F\u30A0-\u30FF]`
   - **메타 텍스트 스캔**: `---`, `***`, `[장면 전환]`, `**계속**`, `1화 끝` 등 소설 본문에 섞여 들어간 LLM 메타 출력 탐지.
2. **2차 LLM 의미적 중복 감사기 (`ExtractionPreset`)**
   - 1차 통과분 또는 의심 구간에 대해 2~3편 묶음 요약/슬라이스를 모델 컨텍스트 한계 내에서 전달하여, 단어는 다르지만 **같은 사건·감정·대화를 의미적으로 반복 서술한 구간**을 JSON 리포트로 추출합니다.
3. **판정 및 복구**:
   - 모든 감사 결과는 `04_reviews/overlap_report.txt` 및 SQLite `overlap_reports`에 기록됩니다.
   - 중복이 발견되면 해당 회차의 문제 비트(Beat) 또는 구간만 **표적 재생성(Targeted Rewrite)**한 뒤 Stage 5A를 재실행하고, 이상이 없으면 Stage 5B로 진행합니다.

---

## 7. Stage 5B: 1편씩 최소 침습 회고 및 퇴고 (`ProofreadLoop`)

> [!IMPORTANT]
> **"그냥 수정하라고 하면 괜찮은 문장도 다 수정한다"**는 로컬 LLM의 과잉 개작(Over-editing) 문제를 구조적으로 차단하기 위해, **전체 문장 재출력을 원천 금지**하고 **문단 ID 기반 Search-Replace 패치** 방식만 허용합니다.

### 7.1. 퇴고 절차 (1편 단위 순차 처리)
1. **문단 인덱싱 및 청크 분할**
   - 1편의 본문을 문단 번호(`[P01]`, `[P02]`, ...)를 부여한 **1,000~1,500자 단위의 청크**로 나눕니다(회당 최대 10,000자에서도 소형 모델 출력 짤림 방지).
   - 문맥 연결을 위해 앞뒤 1개 문단은 읽기 전용(Read-Only Context)으로만 제공합니다.
2. **사전 스캔 힌트 주입**
   - Stage 5A의 Rust 스캐너가 찾아낸 **한자·영어·일본어 포함 문단**, 반복 표현 의심 문단, 메타 기호 포함 문단을 `[HINT: P04에 영문/한자 포함]` 형태로 LLM에게 명시적으로 알려줍니다.
3. **LLM 최소 변경 패치 생성 (`ProofreadPreset`, Structured Output)**
   - **Preserve-First(원문 최대한 보존) 시스템 지시**:
     - 잘 쓰인 문장의 어휘, 문체, 리듬, 묘사는 **절대 바꾸지 말 것**.
     - 수정은 오직 다음 4가지 결함으로 제한할 것:
       1. `FOREIGN_SCRIPT`: 한자, 영어, 일본어 등 외국어 문자 및 불필요한 외래어를 자연스러운 한글(순우리말 또는 한국어 음차)로 교정
       2. `AWKWARD_STYLE`: 번역투(`~에 의해`, `그녀는 ~했다` 남발 등), 조사 오류, 비문, 시점 이탈 교정
       3. `TYPO_WORDING`: 문맥상 어색하거나 틀린 단어, 오탈자 교정
       4. `REPETITION`: 문단 내 불필요하게 중복된 어구 정리
     - 수정할 필요가 없는 문단은 출력 목록에 **포함하지 말 것**.
   - 출력 JSON 스키마(`ProofreadPatchList`):
     ```json
     {
       "patches": [
         {
           "paragraph_id": "P04",
           "original_span": "그녀의 눈빛에는 알 수 없는 sadness가 어려 있었다.",
           "revised_span": "그녀의 눈빛에는 알 수 없는 슬픔이 어려 있었다.",
           "category": "FOREIGN_SCRIPT",
           "reason": "영문 단어 'sadness'를 자연스러운 한글 '슬픔'으로 교정"
         }
       ]
     }
     ```
4. **Rust 패치 가드레일 검증기 (Programmatic Guardrail)**
   - LLM이 제안한 각 패치를 원문에 바로 적용하지 않고 Rust 코드가 3중 검증합니다:
     - **정확 일치 검증**: `original_span`이 해당 `paragraph_id` 원문에 정확히 1회 존재하는지 확인(불일치 시 거부).
     - **원문 보존율(Retention Ratio) 검증**: `FOREIGN_SCRIPT`나 `REPETITION`이 아닌 `AWKWARD_STYLE`/`TYPO_WORDING` 패치에서 문자 단위 유사도(Levenshtein/LCS 기반 보존율)가 **75% 미만**이거나 문장 길이가 30% 이상 급감하면 **과잉 개작(Over-rewrite)**으로 판단해 `REJECTED_GUARDRAIL` 처리하고 Diff 로그에 경고 표시(필요 시 사용자가 수동 승인 가능).
     - **잔여 외국어 재스캔**: 패치 적용 후 해당 문단에 한자·영어·일본어가 여전히 남아 있으면 1회 재교정 요청 또는 사용자 확인 플래그.
5. **결과 저장**
   - 검증을 통과한 패치만 적용된 최종 본문은 `05_revised/ep_NNN.txt`에 저장됩니다.
   - 원본(`03_drafts/ep_NNN.txt`)을 덮어쓰지 않으므로 언제든 비교·롤백이 가능하며, 모든 수정 내역과 거부된 패치 이유는 `04_reviews/diffs/ep_NNN_diff.txt`에 기록됩니다.

---

## 8. 프롬프트 템플릿 전략 (`prompts/*.j2`)

모든 프롬프트는 `crates/core/src/prompt/`에서 `minijinja`로 렌더링하며, 프로젝트의 `system_prompt`와 공통 한국어 소설 집필 규칙을 결합합니다.

| 템플릿 파일 | 사용 단계 | 핵심 포함 지시사항 |
| :--- | :--- | :--- |
| `synopsis.j2` | Stage 2 | 배경·인물·사건·시점·문체 구조화 작성, 20~100편 규모 정합성 유지 |
| `treatment_arc.j2` | Stage 3 | 3~5편 아크 단위 사건·핵심 대사 구성, 직전 아크/회차와 연결 |
| `beat_draft.j2` | Stage 4 | 3-Tier 메모리 + Rolling Tail + 비트 경계 엄수 + Show Don't Tell + 번역투/메타출력/외국어 금지 |
| `beat_continue.j2` | Stage 4 | 짤림 복구 및 70% 미만 보강 이어쓰기(앞부분 반복 금지) |
| `post_extract.j2` | Stage 4 | 상세/압축 요약, 캐릭터 동적 상태 변화, 복선 생성/회수 JSON 추출 |
| `arc_summary.j2` | Stage 4 | 5편 단위 직전 회차들을 단일 아크 요약으로 압축 |
| `overlap_audit.j2` | Stage 5A | 2~3편 묶음 또는 앞/중/끝 슬라이스 간 사건·대사·묘사 의미적 중복 탐지 |
| `proofread_patch.j2` | Stage 5B | 원문 최대 보존(Preserve-First), 비문·오류·외국어(한자/영어/일본어) 한글화 패치만 추출 |
