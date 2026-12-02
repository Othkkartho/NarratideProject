# 03. LLM 어댑터 및 파라미터 한계(짤림·반복) 대응 전략서

본 문서는 **LM Studio + Gemma 4 31B**를 1차 검증 기준으로 삼되, 작은 파라미터/컨텍스트 모델부터 대형 모델까지 짤리거나 같은 내용을 반복하지 않도록 보장하는 LLM 추상화, 토큰 버짓 관리, 스트리밍 감시 및 복구 메커니즘을 정의합니다.

---

## 1. LLM Provider 추상화 (`crates/core/src/llm/`)

### 1.1. `LlmProvider` 트레이트 명세
모든 추론 서버 연동은 UI와 분리된 비동기 트레이트로 추상화합니다.

```rust
#[async_trait::async_trait]
pub trait LlmProvider: Send + Sync {
    /// SSE / NDJSON 기반 스트리밍 생성 (본문 및 reasoning 채널 분리 전달)
    async fn generate_stream(
        &self,
        req: LlmRequest,
        tx: tokio::sync::mpsc::Sender<StreamChunk>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<LlmResponseMeta, CoreError>;

    /// JSON Schema를 강제하여 구조화 객체 추출 (파싱 실패 시 최대 2회 자동 재시도)
    async fn generate_structured<T: serde::de::DeserializeOwned + schemars::JsonSchema>(
        &self,
        req: LlmRequest,
    ) -> Result<(T, LlmResponseMeta), CoreError>;

    /// 서버 연결 및 모델 로드 상태 확인
    async fn health_check(&self) -> Result<ProviderHealth, CoreError>;

    /// 사용 가능한 모델 목록 조회
    async fn list_models(&self) -> Result<Vec<ModelInfo>, CoreError>;
}
```

### 1.2. 지원 프로바이더 구현체
| 구현체 | 대상 서버 | 프로토콜 및 핵심 파라미터 |
| :--- | :--- | :--- |
| `OpenAiCompatProvider` | **LM Studio (주력)**, vLLM, llama-server | `POST /v1/chat/completions` (`stream: true`, `stream_options: { include_usage: true }`), `GET /v1/models`, `response_format: { type: "json_schema", json_schema: { strict: true, schema } }`. SSE `data: [DONE]` 및 `finish_reason` 파싱 |
| `OllamaProvider` | Ollama Native | `POST /api/chat` (`stream: true`, `options: { num_ctx, temperature, top_p, repeat_penalty, num_predict }`), `GET /api/tags`, `format: <json_schema>`. NDJSON 스트림 및 `done_reason` 파싱 |

### 1.3. Structured Output 3단계 복구 전략 (`generate_structured<T>`)
로컬 26B~31B 모델이 가끔 JSON 앞뒤에 마크다운 코드 펜스(```` ```json ... ``` ````)를 붙이거나 쉼표 오류를 내는 경우에 대비합니다:
1. **1차 시도**: API 레벨 `json_schema` 강제(`ExtractionPreset`)로 호출.
2. **결정적 전처리(Sanitizer)**: 응답 문자열에서 `<think>...</think>` 블록과 마크다운 코드 펜스 제거 후 JSON 경계(`{ ... }`) 추출하여 역직렬화 시도.
3. **자동 재시도 (최대 2회)**: 역직렬화 실패 시 직전 출력과 `serde_json` 파싱 에러 메시지를 에러 피드백 프롬프트에 실어 재요청. 2회 초과 실패 시 `CoreError::StructuredParseFailed` 반환(체크포인트는 안전하게 유지).

---

## 2. LM Studio + Gemma 4 31B 테스트 프로필 및 실무 대응

1차 테스트 환경인 **LM Studio + Gemma 4 31B**의 특성과 로컬 VRAM 제약을 반영한 설계 포인트입니다.

### 2.1. 실무 주의점 및 아키텍처 반영 사항
1. **명목 컨텍스트 vs 실제 로드 컨텍스트(`n_ctx`) 분리**
   - 모델 자체의 최대 지원 컨텍스트가 크더라도, 로컬 GPU VRAM 한계로 인해 LM Studio에서 `Context Length`를 `8192`, `16384`, 또는 `32768`로 낮춰 로드하는 경우가 흔합니다.
   - 따라서 앱은 `/v1/models` 메타데이터만 맹신하지 않고, 프로젝트 설정의 **`effective_context_limit`**을 기준으로 토큰 예산을 계산합니다(초기 헬스 체크 시 모델 로드 상태와 설정 불일치 경고).
2. **Thinking / Reasoning 토큰 분리 파서**
   - Gemma 4 31B 변형이나 LM Studio 채팅 템플릿 설정에 따라 응답에 추론 과정(`delta.reasoning_content` 필드 또는 본문 내 `<thought>...</thought>`, `<think>...</think>` 태그)이 포함될 수 있습니다.
   - 스트리밍 파서 단계에서 추론 토큰은 `StreamToken { is_reasoning: true }`로 분리해 UI(로그)에만 표시하고, **소설 본문 버퍼·한국어 글자 수 계산·`.txt` 저장·반복 감시 윈도우에서는 완전히 제외**합니다.
3. **Gemma 계열 반복 페널티 과적용 방지**
   - Gemma 계열 모델에 `repeat_penalty`를 1.2 이상 강하게 걸면 한국어 조사·어미 변형이 부자연스러워지거나 영문/한자 토큰으로 도피하는 현상이 발생할 수 있습니다.
   - 기본 `ProsePreset`은 완만한 페널티(`repeat_penalty: 1.06`, `frequency_penalty: 0.15`, `presence_penalty: 0.10`)로 시작하고, 반복 감시자가 개입한 재시도(`BackoffPreset`) 시에만 단계적으로 상향합니다.

### 2.2. 작업 유형별 샘플링 프리셋

| 프리셋 | 용도 | `temperature` | `top_p` | `min_p` | `freq / pres penalty` | `repeat_penalty` |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| `OutlinePreset` | Stage 2 시놉시스, Stage 3 트리트먼트 | 0.55 | 0.90 | 0.05 | 0.10 / 0.05 | 1.05 |
| `ProsePreset` | Stage 4 본문 비트 집필, 이어쓰기 | 0.78 | 0.92 | 0.05 | 0.15 / 0.10 | 1.06 |
| `ExtractionPreset` | Stage 4 사후 추출, 아크 요약, Stage 5A 중복 감사 | 0.15 | 0.85 | 0.02 | 0.00 / 0.00 | 1.02 |
| `ProofreadPreset` | Stage 5B 문단 ID 최소 침습 패치 추출 | 0.10 | 0.80 | 0.02 | 0.00 / 0.00 | 1.02 |
| `BackoffPreset` | 반복 감시자 중단 후 재시도 전용 | 0.68 | 0.88 | 0.06 | 0.35 / 0.25 | 1.12 |

---

## 3. 소형 ~ 대형 모델 탄력 대응 (`ModelProfile` 계층)

사용자 환경에 따라 작은 파라미터 모델(7B~14B, 8K 컨텍스트)을 쓰거나 큰 파라미터 모델(70B+, 64K+ 컨텍스트)을 쓸 수 있으므로, 하드코딩된 수치 대신 **`ModelProfile`** 구조체로 작업 단위를 동적 스케일링합니다.

| 파라미터 | `Small` (7B~14B / 8K~16K) | `Medium` (24B~35B / 16K~32K) **[Gemma 4 31B 기본]** | `Large` (70B+ / 32K~128K) |
| :--- | :---: | :---: | :---: |
| `effective_context_limit` | 8,192 ~ 16,384 | **24,576 ~ 32,768** | 65,536+ |
| `safe_output_tokens` | 1,200 | **2,200** | 3,500 |
| `target_chars_per_beat` | 650 ~ 850자 | **1,000 ~ 1,300자** | 1,500 ~ 2,000자 |
| `treatment_batch_size` | 3편 / 호출 | **5편 / 호출** | 8~10편 / 호출 |
| `proofread_chunk_chars` | 800자 | **1,300자** | 2,200자 |
| `rolling_tail_chars` | 450자 | **650자** | 900자 |
| `summary_tier2_window` | 직전 3편 (`N-1`~`N-3`) | **직전 4편 (`N-1`~`N-4`)** | 직전 6편 (`N-1`~`N-6`) |

- **회차당 목표 글자 수 10,000자 대응**: 사용자가 회차당 10,000자를 지정하더라도 `Small` 프로필에서는 자동으로 약 12~14개 비트로, `Medium (Gemma 4 31B)`에서는 약 8~9개 비트로 쪼개어 각 API 호출의 출력 길이를 안전 범위 내에 유지합니다.

---

## 4. 한국어 토큰 버짓 매니저 (`crates/core/src/memory/`)

### 4.1. 입력 토큰 상한 공식
모델의 컨텍스트를 꽉 채우면 출력 공간이 부족해 짤림이 발생하거나 "Lost in the Middle"로 앞부분 설정을 잊게 됩니다.

$$\text{input\_budget} = \min\left(\lfloor \text{context\_limit} \times 0.75 \rfloor,\ \text{context\_limit} - \text{reserved\_output\_tokens} - \text{safety\_margin}\right)$$

- `safety_margin`: 기본 512 토큰(채팅 템플릿 오버헤드 및 JSON 스키마 여유분).

### 4.2. 보수적 한국어 토큰 추정 및 실시간 보정
로컬 LLM마다 토크나이저(Gemma SentencePiece, Qwen BPE 등)의 한국어 분할 비율이 다릅니다.
- **초기 보수적 추정식**:
  - 한글 음절(완성형/자모): 문자당 **1.35 tokens** (초기 안전 계수)
  - 영문/숫자/기호: 문자당 **0.45 tokens**
  - 공백/줄바꿈: 문자당 **0.35 tokens**
- **실시간 사용량 보정(Adaptive Calibration)**:
  - LM Studio / Ollama 응답의 `usage.prompt_tokens`와 실제 전달한 문자 수를 비교해 `generation_runs`에 기록하고, 최근 5회 이동 평균으로 프로젝트별 `ko_tokens_per_char` 계수를 자동 보정합니다.

### 4.3. 예산 초과 시 5단계 계층적 자동 트리밍 (Trimming Priority)
총 추정 입력 토큰이 `input_budget`을 초과하면 아래 순서대로 덜 중요한 컨텍스트부터 축소합니다.

1. **1단계**: 가장 오래된 `arc_summaries`를 한 줄 압축 또는 생략
2. **2단계**: 현재 화 트리트먼트에 등장하지 않는 비등장 인물의 프로필 제외 (등장인물 상태는 유지)
3. **3단계**: 최근 요약 창 축소 (`N-4` → `N-3` → `N-2` 순으로 제거, `N-1` 상세 요약은 유지)
4. **4단계**: 오래되었거나 현재 아크와 무관한 `OPEN` 복선 후순위화
5. **5단계**: 직전 화 `ending_tail` 및 Rolling Tail 축소 (`800자 → 600자 → 400자`)

> [!CAUTION]
> **절대 트리밍 금지 영역 (Protected Core):** `system_prompt`, 현재 화 트리트먼트, 현재 Beat 지시사항, 직전 Beat 말미 최소 350자, Structured Output JSON Schema 지시는 어떤 경우에도 삭제하지 않습니다.

---

## 5. 짤림 방지 (Anti-Truncation) 4중 방어 설계

1. **동적 비트 분할 공식**
   - 회차 목표 글자 수 `C_target`과 프로필의 `safe_chars_per_beat`를 이용해 비트 수 $B = \max(3, \lceil C_{\text{target}} / \text{safe\_chars\_per\_beat} \rceil)$를 산출하여 단건 출력이 절대 모델의 `safe_output_tokens`를 넘지 않게 설계합니다.
2. **이중 미완결 감지 (Meta + Heuristic)**
   - **API 메타데이터**: `finish_reason == "length"` (LM Studio) 또는 `done_reason == "length"` (Ollama) 감지.
   - **문장 종결 휴리스틱**: `stop`으로 끝났더라도 마지막 비공백 문자가 한국어 종결 부호(`.`, `!`, `?`, `”`, `’`, `"`, `'`, `…`)가 아니거나 열린 따옴표가 닫히지 않은 경우 미완결로 판정.
3. **무결성 이어쓰기 (Seamless Continuation)**
   - 미완결 감지 시 이미 생성된 본문의 마지막 500~600자를 컨텍스트로 넣고 `beat_continue.j2`를 호출해 끊긴 문장부터 이어 씁니다.
   - 이어쓰기 응답 앞부분에 직전 문장이 일부 겹쳐 생성된 경우 **최장 공통 접두사/접미사(Overlap Prefix) 매칭**으로 중복 접합부를 자동 제거한 뒤 병합합니다(최대 2회).
4. **분량 제어 (Length Guard)**
   - 정상 종료되었으나 생성된 비트 글자 수가 목표치의 **70% 미만**이면, 직전 내용을 유지한 채 장면 묘사와 대사를 보강하는 Continuation 1회를 수행합니다.
   - 단, 직전 실행에서 이미 반복 경고가 떴거나 보강 결과 증가분이 100자 미만이면 무한 루프를 막기 위해 즉시 중단하고 다음 비트로 넘어갑니다.

---

## 6. 반복 방지 (Anti-Repetition) 4중 방어 설계

소형~중형 로컬 LLM(26B~31B)에서 장문 생성 시 가장 치명적인 "같은 문장·장면 무한 반복 루프"를 4단계로 차단합니다.

```mermaid
flowchart TD
    GEN["LLM 스트리밍 토큰 수신"] --> WD{"1차: 실시간 Watchdog - 동일 문장/12어절 N-gram 3회 반복?"}
    WD -->|"감지됨"| ABORT["즉시 HTTP 스트림 중단 및 정상 경계 롤백"]
    ABORT --> RETRY["BackoffPreset(페널티 상향)으로 재시도"]
    WD -->|"정상 완료"| GATE{"2차: 비트 직후 Jaccard Gate - 직전 비트와 5-gram 유사도 25% 이상?"}
    GATE -->|"임계치 초과"| RETRY2["폐기 후 Anti-Repetition 힌트 추가 재생성"]
    GATE -->|"통과"| SAVE["SQLite 비트 저장 및 ep_NNN.txt 누적"]
    SAVE --> AUDIT["3차/4차: Stage 5A - 2~3편 묶음 및 앞/중/끝 슬라이스 교차 감사"]
```

1. **1차: 실시간 스트리밍 반복 감시자 (Streaming Repetition Watchdog)**
   - 스트리밍 도중 누적 본문을 어절/문장 단위로 슬라이딩 윈도우 추적합니다.
   - 동일 문장(정규화 기준)이 2회 이상 반복되거나, 10~15어절 N-gram 블록이 최근 1,500자 내에 3회 이상 반복 출현하면 응답 완료를 기다리지 않고 **`CancellationToken`으로 HTTP 스트림을 즉시 중단**합니다.
   - 마지막 정상 문장까지 롤백하거나 `BackoffPreset`으로 즉시 재시도하여 시간과 토큰 낭비를 막습니다.
2. **2차: 비트 직후 결정적 유사도 게이트 (Post-Beat Similarity Gate)**
   - 비트 생성 직후 직전 비트 및 같은 화 내 앞선 비트들과 5-gram 어절 Jaccard 유사도를 계산합니다.
   - 유사도가 임계치(기본 0.25) 이상이면 직전 장면을 재탕한 것으로 판단해 폐기하고, *"직전 비트에서 이미 다룬 [핵심 구절]을 다시 서술하지 말 것"*이라는 부정 제약을 추가해 재생성합니다(최대 2회).
3. **3차: 경계 엄수 + 부정 제약 프롬프트**
   - Rolling Tail(직전 600자) 전달 시 *"이 부분은 이미 작성 완료된 원문이다. 이 내용을 다시 쓰지 말고 마지막 문장 바로 다음 동작부터 이어서 작성하라"*를 명시합니다.
4. **4차: 회차 완료 후 교차 감사 (Stage 5A)**
   - 2~3편 묶음 검증 및 앞/중/끝 슬라이스 비교로 회차를 넘어가는 거시적 중복까지 최종 차단합니다.
