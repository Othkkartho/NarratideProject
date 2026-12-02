# 06. Phase 2 실전 검증 리포트 (LM Studio + Gemma 4 31B)

본 문서는 **Phase 1(Core 엔진 + CLI)** 구현 완료 후, 실제 로컬 환경에서 실행 중인 **LM Studio + `gemma-4-31b-jang_4m-crack`** 모델을 대상으로 수행한 **Phase 2 실전 연동 검증 결과**, 실측 수치, 발견 및 즉시 수정한 구조적 이슈 6건, 그리고 향후 장편 집필·Phase 3 진행을 위한 개선 권고사항을 기록합니다.

---

## 1. 실전 검증 환경 및 실측 성능

| 항목 | 실측 값 |
| :--- | :--- |
| **추론 서버** | LM Studio (`http://127.0.0.1:1234/v1`, OpenAI Compatible API) |
| **로드된 대상 모델** | `gemma-4-31b-jang_4m-crack` |
| **연결 상태 (`narratide doctor`)** | 정상 연결 (`connected (2 models)`) |
| **실측 생성 속도** | **약 1.25 ~ 1.30 tokens/sec** (`32`토큰 = `25.4초`, `28`토큰 = `23.0초`, `281`토큰 = `203.2초`) |
| **기본 추론 모드** | 모델 기본값으로 **Thinking 모드 활성** (`reasoning_tokens: 29 / 32` 관측) |

> [!NOTE]
> 현재 로컬 환경의 ~1.25 tokens/sec 속도는 31B 급 모델의 상당수 레이어가 CPU RAM으로 오프로드된 상태일 때 나타나는 전형적인 대역폭 제한 수치입니다. 이로 인해 장시간 다회차(20~50편) 실전 완주 테스트 대신 핵심 단위 기능별 실전 프로브 및 제한 시간 검증으로 Phase 2를 수행했습니다.

---

## 2. Phase 2 실전 검증 중 발견 및 즉시 해결한 6대 이슈

실제 `gemma-4-31b-jang_4m-crack` 서버에 연동하면서 단위 테스트나 Mock 서버에서는 드러나지 않았던 6가지 실무 문제를 발견하여 코어 엔진에 즉시 반영했습니다.

| 번호 | 관측된 문제 현상 | 근본 원인 | 적용한 코드/프롬프트 수정 | 검증 결과 |
| :---: | :--- | :--- | :--- | :--- |
| **1** | 32토큰 생성 시 `reasoning_tokens: 29`, `content: ""`, `finish_reason: "length"` 발생 | Gemma 4 변형이 기본 Thinking 모드로 동작해 본문/JSON 대신 `reasoning_content`에 토큰과 시간을 소진함 | `SamplingPreset`에 `enable_thinking: bool` (기본 `false`) 추가 → OpenAI-Compat에 `reasoning_effort: "none"` + `chat_template_kwargs: { enable_thinking: false }`, Ollama에 `think: false` 전송 | `reasoning_tokens: 0` 달성, 한국어 인사 및 `json_schema` 1회 성공 (`8.1초`/`23.0초`) |
| **2** | G4-T5(`live_gemma4_31b_proofread_precision`) 초기 실행 시 `applied=0, rejected=0` 반환 | `schemars::schema_for!` 기본 출력(`$ref` + `definitions`)과 LM Studio `strict: true` GBNF 변환 간 호환 저하 + `proofread_patch.j2`의 `[P숫자]` 매핑 설명 부족 | `SchemaSettings::draft07()`에서 `inline_subschemas = true` 활성화, `proofread_patch.j2`에 `paragraph_id` 숫자 매핑 및 외국어 패치 필수 생성 지시 추가 | **G4-T5 100% 통과** (`applied=4, rejected=0, retention=0.943, remaining_foreign=0`) |
| **3** | 시놉시스 스트리밍(42줄 완성) 후 추출 단계 지연 취소 시 시놉시스 본문 미저장 | `generate_synopsis`가 구조화 추출 완료 후에만 `01_synopsis/synopsis.txt`를 기록했음 | `stream_with_watchdog` 직후 추출 호출 **이전**에 `01_synopsis/synopsis.txt` 즉시 선저장 | 파일 유실 원천 차단 (`4,893`바이트 `.txt` 보존 확인) |
| **4** | `generate_json_raw` 비스트리밍 고정 600초 타임아웃 초과 (`task-490`) | ~1.25 tok/sec 환경에서 긴 JSON 생성 시간이 600초를 넘거나, 반대로 서버 멈춤 시 조기 감지가 불가능함 | `generate_json_raw`를 `stream: true` + **180초 청크 유휴 타임아웃**으로 전환 (비스트리밍 응답도 호환 유지) + `finish_reason == "length"` 재시도 시 `max_tokens` 1.5배 자동 증액 | 정상 스트리밍 유지 및 유휴 장애 180초 내 탐지 확보 |
| **5** | `SynopsisExtraction` 생성 중 `line 7 column 1185` 문자열 팽창 루프 발생 (`task-530`) | 무페널티(`freq=0.0, repeat=1.02`) + 중첩 객체 스키마(`strict: true`) 하에서 양자화 모델이 문자열 반복 루프에 빠짐 | `ExtractionPreset` 페널티 보강(`temp=0.20, freq=0.10, pres=0.05, repeat=1.06`), `synopsis_extract.j2` 간결화 지시, **JSON 스트리밍 런어웨이 감시자 `detect_json_runaway()`** 추가 | `line 7 column 119` 시점에서 `consecutive 4x JSON token loop detected`를 즉시 탐지해 16분 대기를 ~120초 내 조기 차단 확인 (`task-584`) |
| **6** | 문단 내 한 문장만 전면 개작할 때 전체 문단 보존율이 94%로 통과하던 허점 | `proofread.rs`가 문단 전체 LCS 보존율만 검사함 | 15자 이상 스팬 수정 시 **문단 보존율과 스팬 보존율을 동시 검사**(`min(para, span)`)하도록 보강 | Mock E2E 과잉 개작 패치 차단(`RejectedGuardrail`) 검증 완료 |
| **7** | `SynopsisExtraction` 등 중첩 스키마에서 `strict: true` GBNF 루프 및 경미한 타입 불일치 발생 (`task-584`) | 양자화 모델이 중첩 배열 `strict` 제약을 따라가며 문자열 루프에 빠지거나 배열 대신 단일 문자열을 반환함 | `SamplingPreset.strict_json_schema` 폴백 도입(`generate_structured` 재시도 시 `strict: false` 전환 + 페널티 상향 `+0.20 freq / +0.06 repeat` + `schema_keys` 힌트) 및 `parse_synopsis_markdown_fallback()` 마크다운 보조 파서 추가 | `narratide synopsis --sync` 재실행(`task-636`)에서 Attempt 1(`strict=true` 조기 차단) → Attempt 2(`strict=false` 루프 없이 `stop` 종료) → **Attempt 3 정상 성공 (`exit code 0`)**, 3인물·복선 2건 저장 |

---

## 3. 검증 항목별 실측 결과 매트릭스

| 테스트 ID | 검증 내용 | 실행 결과 | 관측 수치 및 비고 |
| :--- | :--- | :---: | :--- |
| **G4-T1 (연결/스키마)** | `narratide doctor`, Thinking 비활성화, `json_schema (strict: true)` 응답 확인 | **통과** | 모델 `gemma-4-31b-jang_4m-crack` 인식, `reasoning_tokens: 0`, `ProbeSchema` JSON 정상 역직렬화 |
| **G4-T5 (퇴고/한글화)** | `live_gemma4_31b_proofread_precision` (정상 문단 2개 + 한자 `記憶`·영문 `regret`/`shadow`·일본어 `さようなら` 혼용 문단 1개) | **통과** | **적용 4건 / 거부 0건 / 보존율 `0.943` / 잔여 외국어 `0건`** (정상 문단 1·3 100% 원형 보존, 240.55초) |
| **G4-T2 / G4-T4 (시놉시스)** | CLI `init` (8K 컨텍스트, `Small` 프로필) + `synopsis` 한국어 시놉시스 스트리밍 | **통과** | `겨울의 관문` 42줄(4,893바이트) 고품질 시놉시스(배경·인물·사건·시점·문체 5섹션) 스트리밍 생성 성공 (`task-445`) |
| **G4-T2 (구조화 추출)** | `narratide synopsis --sync` (`SynopsisExtraction`, `gemma-4-31b-jang_4m-crack`) | **통과** | `strict_json_schema: false` 폴백 적용 후 Attempt 3 **exit code 0 성공** (`task-636`); 인물 3명(`이안`, `세라`, `설영`)·복선 2건 `synopsis_structured.json` 및 SQLite 동기화 완료 |
| **자동화 테스트 스위트** | `cargo test --workspace --offline` (단위 테스트 + Mock E2E 6편 파이프라인/크래시 Resume/10,000자 YAML + Desktop 백엔드 테스트) | **전부 통과** | **단위 테스트 40개(`core` 39 + `desktop` 1) + E2E 통합 테스트 3개 = 총 43개 통과** (`0 failed`, 라이브 2개 `#[ignore]`) |

---

## 4. `gemma-4-31b-jang_4m-crack` 실전 관측 분석 및 권고사항

### 4.1. 관측된 모델 특성
1. **산문 및 소형 패치 품질 우수**: 한국어 시놉시스 작성(배경·인물·시점·문체 구성력)과 G4-T5 최소 침습 퇴고(`ProofreadPatchList`: `記憶` → `기억`, `regret` → `후회`, `shadow` → `그림자`, `さようなら` → `작별 인사`)에서 매우 자연스럽고 정확한 결과를 출력했습니다.
2. **복합 중첩 `strict: true` JSON 폴백 해소**: `SynopsisExtraction`처럼 다중 중첩 배열(`characters[]` 내부에 `initial_inventory[]` 등)이 포함된 스키마에서 `strict: true` GBNF 루프가 발생할 경우, `generate_structured`가 자동으로 `strict_json_schema: false` + 페널티 보강(`+0.20 freq / +0.06 repeat`) + `schema_keys` 힌트로 재시도하고, 실패 시 `parse_synopsis_markdown_fallback()`으로 폴백하도록 개선해 라이브 `synopsis --sync` 통과를 확인했습니다.

### 4.2. 장편(20~50편) 실전 집필을 위한 LM Studio 환경 권고
현재 **~1.25 tokens/sec** 속도에서는 1편(3,000자 ≈ 약 2,000토큰) 집필에 약 25~30분이 소요되므로 20~50편 완주에 수십 시간이 걸립니다. LM Studio 설정에서 아래를 점검하면 추론 속도를 크게 높일 수 있습니다:
1. **GPU Offload 최대화**: VRAM 용량에 맞춰 최대한 많은 레이어를 GPU로 오프로드하고, VRAM이 16~24GB 환경이라면 `Q4_K_M` 표준 GGUF 또는 24B~27B급 모델로 비교 테스트 권장.
2. **Flash Attention & KV Cache Quantization (`Q8_0`)**: LM Studio 모델 로드 설정에서 Flash Attention 활성화 및 Context Length `16384` 또는 `24576` 지정으로 메모리 대역폭 절약.
3. **표준 인스트럭트 모델 교차 검증**: `jang_4m-crack` 변형 외에 공식 `gemma-4-31b-it` 또는 `qwen2.5/3-32b` 계열로 `SynopsisExtraction` 및 5편 연속 집필(`draft --all`) 추가 검증 권장.
