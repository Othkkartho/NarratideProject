const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const state = {
  workspaceDir: "./projects",
  currentProjectDir: "",
  snapshot: null,
  running: false,
  fullAutoActive: false,
  pendingCreateInput: null,
};

const AUTO_STEPS = ["identity", "synopsis", "treatment", "drafting", "review", "export"];

const $ = (id) => document.getElementById(id);

function showToast(msg, isError = false) {
  const bar = $("toast-bar");
  bar.textContent = msg;
  bar.classList.remove("hidden", "error");
  if (isError) bar.classList.add("error");
  setTimeout(() => bar.classList.add("hidden"), 6000);
}

function setRunning(flag, label = "대기 중") {
  state.running = flag;
  const badge = $("active-task-indicator");
  badge.textContent = flag ? label : "대기 중";
  badge.className = `task-badge ${flag ? "running" : "idle"}`;
  $("btn-cancel-task").disabled = !flag;

  document.querySelectorAll("[data-action-btn]").forEach((btn) => {
    if (btn.id === "btn-resume-full-auto") {
      btn.disabled = flag || !state.currentProjectDir;
    } else {
      btn.disabled = flag;
    }
  });
  $("synopsis-editor").readOnly = flag;
  $("btn-close-auto-panel").disabled = flag;
}

function switchTab(tabName) {
  document.querySelectorAll(".nav-btn").forEach((b) => {
    b.classList.toggle("active", b.dataset.tab === tabName);
  });
  document.querySelectorAll(".tab-panel").forEach((p) => {
    p.classList.toggle("active", p.id === `tab-${tabName}`);
  });
}

document.querySelectorAll(".nav-btn").forEach((btn) => {
  btn.addEventListener("click", () => switchTab(btn.dataset.tab));
});

function updateSynopsisCharCount() {
  const len = $("synopsis-editor").value.length;
  $("synopsis-char-count").textContent = `${len.toLocaleString()}자`;
}

$("synopsis-editor").addEventListener("input", updateSynopsisCharCount);

function resetAutoPanel(headlineText = "작업을 준비 중입니다...") {
  $("full-auto-panel").classList.remove("hidden");
  $("full-auto-status").textContent = "진행 중";
  $("full-auto-status").className = "pill pill-ok";
  $("full-auto-headline").textContent = headlineText;
  $("full-auto-stream-preview").textContent = "";
  $("full-auto-stream-preview").classList.add("hidden");
  $("full-auto-log").textContent = "";
  document.querySelectorAll("#full-auto-stepper .step-chip").forEach((el) => {
    el.className = "step-chip pending";
  });
}

function mapStageToAutoStep(stage) {
  if (!stage) return null;
  if (stage === "identity") return "identity";
  if (stage === "synopsis") return "synopsis";
  if (stage === "treatment") return "treatment";
  if (stage.startsWith("draft")) return "drafting";
  if (stage === "overlap_audit" || stage.startsWith("proofread")) return "review";
  if (stage === "export") return "export";
  return null;
}

function setAutoStepState(stepKey, status) {
  if (!stepKey) return;
  const targetIdx = AUTO_STEPS.indexOf(stepKey);
  document.querySelectorAll("#full-auto-stepper .step-chip").forEach((el) => {
    const key = el.dataset.step;
    const idx = AUTO_STEPS.indexOf(key);
    if (key === stepKey) {
      el.className = `step-chip ${status}`;
    } else if (status === "active" && idx >= 0 && idx < targetIdx) {
      if (el.classList.contains("pending") || el.classList.contains("active")) {
        el.className = "step-chip done";
      }
    }
  });
}

function appendAutoLog(line) {
  const box = $("full-auto-log");
  const stamp = new Date().toLocaleTimeString("ko-KR", { hour12: false });
  box.textContent += `[${stamp}] ${line}\n`;
  box.scrollTop = box.scrollHeight;
}

$("btn-close-auto-panel").addEventListener("click", () => {
  if (!state.running) {
    $("full-auto-panel").classList.add("hidden");
  }
});

async function refreshProjects() {
  state.workspaceDir = $("workspace-dir-input").value.trim() || "./projects";
  try {
    const items = await invoke("list_workspace_projects", {
      workspaceDir: state.workspaceDir,
    });
    const sel = $("project-select");
    const box = $("workspace-projects-list");
    sel.innerHTML = '<option value="">-- 프로젝트 선택 --</option>';
    box.innerHTML = "";
    if (!items.length) {
      box.innerHTML = '<div class="muted">워크스페이스에 생성된 프로젝트가 없습니다.</div>';
      return;
    }
    for (const p of items) {
      const opt = document.createElement("option");
      opt.value = p.project_dir;
      opt.textContent = `${p.title} (${p.slug})`;
      if (p.project_dir === state.currentProjectDir) opt.selected = true;
      sel.appendChild(opt);

      const card = document.createElement("div");
      card.className = "item-card";
      card.innerHTML = `<strong>${escapeHtml(p.title)}</strong> <span class="muted">(${escapeHtml(p.slug)})</span><br/>
        <span class="muted">단계: ${escapeHtml(p.current_stage)} | 편수: ${p.target_chapters}편 | 모델: ${escapeHtml(p.llm_model)}</span>`;
      card.style.cursor = "pointer";
      card.addEventListener("click", () => loadSnapshot(p.project_dir));
      box.appendChild(card);
    }
  } catch (err) {
    showToast(`프로젝트 목록 조회 실패: ${err}`, true);
  }
}

async function loadSnapshot(projectDir) {
  if (!projectDir) return;
  try {
    const snap = await invoke("get_project_snapshot", { projectDir });
    state.currentProjectDir = projectDir;
    state.snapshot = snap;
    $("project-select").value = projectDir;
    if (!state.running) {
      $("btn-resume-full-auto").disabled = false;
    }
    renderSnapshot(snap);
  } catch (err) {
    showToast(`프로젝트 로드 실패: ${err}`, true);
  }
}

function renderSnapshot(snap) {
  const p = snap.project;
  $("header-project-title").textContent = `${p.title} (${p.slug})`;
  $("header-project-meta").textContent =
    `단계: ${p.current_stage} | 목표 ${p.target_chapters}편 (${p.chapter_min_chars}~${p.chapter_max_chars}자) | 모델: ${p.llm_model} (ctx ${p.context_limit}, ko_ratio ${p.ko_tokens_per_char.toFixed(2)})`;

  const draftedCount = snap.chapters.filter((c) => c.draft_char_count > 0).length;
  const revisedCount = snap.chapters.filter((c) => c.revised_char_count > 0).length;
  $("project-overview-box").innerHTML = `
    <div class="item-card">
      <div><strong>현재 단계:</strong> ${escapeHtml(p.current_stage)} | <strong>장르:</strong> ${escapeHtml(p.genre || "-")} | <strong>시점:</strong> ${escapeHtml(p.pov || "-")}</div>
      <div><strong>트리트먼트:</strong> ${snap.chapters.length}/${p.target_chapters}편 | <strong>초안:</strong> ${draftedCount}편 | <strong>퇴고:</strong> ${revisedCount}편</div>
    </div>`;

  // Synopsis tab (single editor, no duplicate Story Bible card)
  $("synopsis-editor").value = snap.synopsis_file_text || p.synopsis_text || "";
  updateSynopsisCharCount();

  // Treatments & Chapter dropdowns
  const trtBox = $("treatments-list");
  const draftSel = $("draft-chapter-select");
  const proofSel = $("proof-chapter-select");
  const prevDraft = draftSel.value;
  const prevProof = proofSel.value;
  draftSel.innerHTML = "";
  proofSel.innerHTML = "";
  trtBox.innerHTML = "";

  for (const ch of snap.chapters) {
    const opt1 = document.createElement("option");
    opt1.value = ch.chapter_number;
    opt1.textContent = `${ch.chapter_number}편 - ${ch.title} [${ch.status}]`;
    draftSel.appendChild(opt1);
    proofSel.appendChild(opt1.cloneNode(true));

    const card = document.createElement("div");
    card.className = "item-card";
    card.innerHTML = `<strong>${ch.chapter_number}편. ${escapeHtml(ch.title)}</strong> <span class="pill">${escapeHtml(ch.status)}</span>
      <div class="muted">초안 ${ch.draft_char_count}자 / 퇴고 ${ch.revised_char_count}자 (목표 ${ch.target_chars}자)</div>
      <pre class="report-pre" style="max-height:140px;margin-top:6px;">${escapeHtml(ch.treatment_text)}</pre>`;
    trtBox.appendChild(card);
  }
  if (prevDraft) draftSel.value = prevDraft;
  if (prevProof) proofSel.value = prevProof;

  if (snap.overlap_report_text) {
    $("overlap-report-view").textContent = snap.overlap_report_text;
  }

  refreshChapterDraftAndDiffViews();
}

async function refreshChapterDraftAndDiffViews() {
  if (!state.currentProjectDir) return;
  const chDraft = Number($("draft-chapter-select").value);
  if (chDraft > 0 && state.snapshot) {
    const ch = state.snapshot.chapters.find((c) => c.chapter_number === chDraft);
    $("saved-draft-view").value = ch ? ch.draft_content : "";
  }
  const chProof = Number($("proof-chapter-select").value);
  if (chProof > 0) {
    try {
      const diff = await invoke("get_chapter_diff_view", {
        projectDir: state.currentProjectDir,
        chapterNumber: chProof,
      });
      $("diff-draft-view").value = diff.draft_content || "";
      $("diff-revised-view").value = diff.revised_content || "";
      renderPatchList(chProof, diff.patches || []);
    } catch (_) {
      // Ignore when chapter not yet drafted
    }
  }
}

function renderPatchList(chapterNumber, patches) {
  const box = $("patch-list-view");
  if (!patches.length) {
    box.innerHTML = '<div class="muted">기록된 퇴고 패치가 없습니다.</div>';
    return;
  }
  box.innerHTML = "";
  for (const p of patches) {
    const div = document.createElement("div");
    div.className = "item-card";
    const isRejected = p.status === "REJECTED_GUARDRAIL";
    div.innerHTML = `
      <div><strong>[P${p.paragraph_index}] ${escapeHtml(p.category)}</strong>
      <span class="pill ${isRejected ? "pill-err" : "pill-ok"}">${escapeHtml(p.status)} (보존율 ${p.similarity_ratio.toFixed(2)})</span></div>
      <div class="muted">원문: ${escapeHtml(p.original_span)}</div>
      <div>수정: ${escapeHtml(p.revised_span)}</div>
      <div class="muted">${escapeHtml(p.reason)}</div>`;
    if (isRejected) {
      const btn = document.createElement("button");
      btn.className = "btn-secondary btn-sm";
      btn.style.marginTop = "6px";
      btn.textContent = "가드레일 예외 수동 승인 적용";
      btn.addEventListener("click", async () => {
        try {
          await invoke("override_revision_patch", {
            projectDir: state.currentProjectDir,
            chapterNumber,
            patchId: p.id,
            apply: true,
          });
          showToast(`패치 #${p.id} 수동 적용 완료`);
          await loadSnapshot(state.currentProjectDir);
        } catch (err) {
          showToast(`패치 적용 실패: ${err}`, true);
        }
      });
      div.appendChild(btn);
    }
    box.appendChild(div);
  }
}

async function runDoctor(provider, baseUrl) {
  const pill = $("health-pill");
  pill.textContent = "확인 중...";
  pill.className = "pill";
  try {
    const h = await invoke("check_llm_health", {
      provider,
      baseUrl,
      apiKey: null,
    });
    pill.textContent = `연결됨 (${h.available_models.length}개 모델)`;
    pill.className = "pill pill-ok";
    if (h.available_models.length && $("init-model")) {
      $("init-model").value = h.available_models[0];
    }
    showToast(`LLM 연결 정상: ${h.available_models.join(", ")}`);
  } catch (err) {
    pill.textContent = "연결 실패";
    pill.className = "pill pill-err";
    showToast(`LLM 연결 실패: ${err}`, true);
  }
}

function collectCreateInput() {
  return {
    workspace_dir: $("workspace-dir-input").value.trim() || "./projects",
    slug: $("init-slug").value.trim(),
    title: $("init-title").value.trim(),
    topic_prompt: $("init-topic").value,
    system_prompt: $("init-system").value,
    target_chapters: Number($("init-chapters").value),
    chapter_min_chars: Number($("init-min-chars").value),
    chapter_max_chars: Number($("init-max-chars").value),
    profile: $("init-profile").value,
    provider: $("init-provider").value,
    base_url: $("init-base-url").value.trim(),
    model: $("init-model").value.trim(),
    context_limit: Number($("init-ctx-limit").value),
  };
}

function closeCreationModal() {
  $("creation-mode-modal").classList.add("hidden");
  state.pendingCreateInput = null;
}

async function executeProjectCreation(fullAuto) {
  const input = state.pendingCreateInput;
  if (!input) return;
  closeCreationModal();

  if (fullAuto) {
    state.fullAutoActive = true;
    resetAutoPanel("1단계: 프로젝트 초기화 및 제목·슬러그 확인 중...");
    setAutoStepState("identity", "active");
    appendAutoLog("Full-Auto 모드로 프로젝트 생성 시작");
    setRunning(true, "Full-Auto (1→6단계)");
  } else {
    setRunning(true, "프로젝트 초기화 중");
  }

  try {
    const created = await invoke("create_project", { input, apiKey: null });
    if (created.auto_generated_title || created.auto_generated_slug) {
      $("init-title").value = created.title;
      $("init-slug").value = created.slug;
    }
    showToast(`프로젝트 생성 완료: ${created.title} (${created.slug})`);
    await refreshProjects();
    await loadSnapshot(created.project_dir);

    if (!fullAuto) {
      switchTab("synopsis");
      return;
    }

    setAutoStepState("identity", "done");
    appendAutoLog(`프로젝트 생성 완료: ${created.title} (${created.slug})`);
    await executeFullAuto(created.project_dir);
  } catch (err) {
    if (fullAuto) {
      setAutoStepState("identity", "error");
      $("full-auto-status").textContent = "오류/중단";
      $("full-auto-status").className = "pill pill-err";
      appendAutoLog(`실패: ${err}`);
    }
    showToast(`프로젝트 생성 실패: ${err}`, true);
  } finally {
    state.fullAutoActive = false;
    setRunning(false);
  }
}

async function executeFullAuto(projectDir) {
  $("synopsis-editor").value = "";
  $("draft-stream-view").textContent = "";
  $("thinking-log-view").textContent = "";
  $("beat-status-list").innerHTML = "";
  $("full-auto-headline").textContent = "2~6단계 자동 파이프라인 실행 중...";

  try {
    const res = await invoke("run_full_auto", {
      projectDir,
      apiKey: null,
    });
    setAutoStepState("export", "done");
    $("full-auto-status").textContent = "완료";
    $("full-auto-status").className = "pill pill-ok";
    $("full-auto-headline").textContent =
      `Full-Auto 완결: ${res.title} (${res.chapters_drafted}편 신규 집필, 퇴고 ${res.chapters_proofread}편, 내보내기 ${res.exported_paths.length}개)`;
    appendAutoLog(`전체 완결! 내보내기: ${res.exported_paths.join(", ")}`);
    if (res.exported_paths.length) {
      $("export-result-view").textContent = `내보내기 완료:\n${res.exported_paths.join("\n")}`;
    }
    showToast(`Full-Auto 완료: ${res.title}`);
    await loadSnapshot(projectDir);
    await refreshProjects();
  } catch (err) {
    $("full-auto-status").textContent = "중단/오류";
    $("full-auto-status").className = "pill pill-err";
    $("full-auto-headline").textContent = `실행 중단: ${err}`;
    appendAutoLog(`중단/오류: ${err}`);
    showToast(`Full-Auto 중단/오류: ${err}`, true);
    await loadSnapshot(projectDir);
  }
}

$("btn-refresh-projects").addEventListener("click", refreshProjects);
$("project-select").addEventListener("change", (e) => loadSnapshot(e.target.value));
$("draft-chapter-select").addEventListener("change", refreshChapterDraftAndDiffViews);
$("proof-chapter-select").addEventListener("change", refreshChapterDraftAndDiffViews);

$("btn-header-doctor").addEventListener("click", () => {
  const provider = state.snapshot?.project?.llm_provider || $("init-provider").value;
  const baseUrl = state.snapshot?.project?.llm_base_url || $("init-base-url").value;
  runDoctor(provider, baseUrl);
});

$("btn-probe-models").addEventListener("click", () => {
  runDoctor($("init-provider").value, $("init-base-url").value);
});

$("create-project-form").addEventListener("submit", (e) => {
  e.preventDefault();
  if (state.running) return;
  const input = collectCreateInput();
  state.pendingCreateInput = input;

  const titleLabel = input.title ? input.title : "(주제 프롬프트로 자동 생성 예정)";
  const slugLabel = input.slug ? input.slug : "(자동 생성 예정)";
  $("modal-creation-summary").textContent =
    `제목: ${titleLabel} | 슬러그: ${slugLabel} | ${input.target_chapters}편 (${input.chapter_min_chars}~${input.chapter_max_chars}자)`;
  $("creation-mode-modal").classList.remove("hidden");
});

$("btn-mode-cancel").addEventListener("click", closeCreationModal);
$("btn-mode-manual").addEventListener("click", () => executeProjectCreation(false));
$("btn-mode-full-auto").addEventListener("click", () => executeProjectCreation(true));

$("btn-resume-full-auto").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  state.fullAutoActive = true;
  resetAutoPanel("Full-Auto 재개 중...");
  setAutoStepState("identity", "done");
  appendAutoLog(`기존 프로젝트 Full-Auto 실행/재개: ${state.currentProjectDir}`);
  setRunning(true, "Full-Auto (재개)");
  try {
    await executeFullAuto(state.currentProjectDir);
  } finally {
    state.fullAutoActive = false;
    setRunning(false);
  }
});

$("btn-run-synopsis").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  $("synopsis-editor").value = "";
  updateSynopsisCharCount();
  setRunning(true, "시놉시스 생성 중");
  try {
    await invoke("run_synopsis", { projectDir: state.currentProjectDir, apiKey: null });
    showToast("시놉시스 생성 완료");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`시놉시스 오류: ${err}`, true);
  } finally {
    setRunning(false);
  }
});

$("btn-save-sync-synopsis").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  try {
    await invoke("save_and_sync_synopsis", {
      projectDir: state.currentProjectDir,
      synopsisText: $("synopsis-editor").value,
      apiKey: null,
    });
    showToast("시놉시스 저장 완료");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`저장 실패: ${err}`, true);
  }
});

$("btn-run-treatment").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  setRunning(true, "트리트먼트 구성 중");
  try {
    await invoke("run_treatments", { projectDir: state.currentProjectDir, apiKey: null });
    showToast("아크 단위 트리트먼트 생성 완료");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`트리트먼트 실패: ${err}`, true);
  } finally {
    setRunning(false);
  }
});

$("btn-toggle-yaml").addEventListener("click", () => {
  $("yaml-import-box").classList.toggle("hidden");
});

$("btn-submit-yaml").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  try {
    await invoke("import_yaml_treatment", {
      projectDir: state.currentProjectDir,
      yamlContent: $("yaml-input").value,
    });
    showToast("YAML 트리트먼트 임포트 완료");
    $("yaml-import-box").classList.add("hidden");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`YAML 임포트 실패: ${err}`, true);
  }
});

$("chk-show-thinking").addEventListener("change", (e) => {
  $("thinking-log-view").classList.toggle("hidden", !e.target.checked);
});

async function triggerDraft(chapterNumber) {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  $("draft-stream-view").textContent = "";
  $("thinking-log-view").textContent = "";
  $("beat-status-list").innerHTML = "";
  setRunning(true, chapterNumber ? `${chapterNumber}편 집필 중` : "전체 집필 중");
  try {
    await invoke("run_draft", {
      projectDir: state.currentProjectDir,
      chapterNumber,
      apiKey: null,
    });
    showToast("집필 및 사후 추출 완료");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`집필 중단/오류: ${err}`, true);
    await loadSnapshot(state.currentProjectDir);
  } finally {
    setRunning(false);
  }
}

$("btn-draft-one").addEventListener("click", () => {
  const ch = Number($("draft-chapter-select").value);
  if (!ch) return showToast("회차를 선택하세요.", true);
  triggerDraft(ch);
});

$("btn-draft-all").addEventListener("click", () => triggerDraft(null));

$("btn-cancel-task").addEventListener("click", async () => {
  await invoke("cancel_active_task");
  showToast("안전 중단 요청 전송됨 (완료된 비트는 SQLite에 보존됩니다)");
});

$("btn-run-overlap").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  setRunning(true, "중복 감사 중");
  try {
    const res = await invoke("run_overlap_audit", {
      projectDir: state.currentProjectDir,
      mode: $("audit-mode-select").value,
      windowSize: Number($("audit-window-input").value),
      useLlm: $("chk-audit-llm").checked,
      apiKey: null,
    });
    $("overlap-report-view").textContent = res.report_text;
    showToast(`중복 검사 완료 (발견 ${res.total_findings}건, 외국어 ${res.foreign_script_hits}건)`);
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`중복 감사 실패: ${err}`, true);
  } finally {
    setRunning(false);
  }
});

async function triggerProofread(chapterNumber) {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  setRunning(true, "최소 침습 퇴고 중");
  try {
    await invoke("run_proofread", {
      projectDir: state.currentProjectDir,
      chapterNumber,
      minRetention: Number($("proof-retention-input").value),
      apiKey: null,
    });
    showToast("퇴고 및 한글화 완료");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`퇴고 실패: ${err}`, true);
  } finally {
    setRunning(false);
  }
}

$("btn-run-proofread-one").addEventListener("click", () => {
  const ch = Number($("proof-chapter-select").value);
  if (!ch) return showToast("회차를 선택하세요.", true);
  triggerProofread(ch);
});

$("btn-run-proofread-all").addEventListener("click", () => triggerProofread(null));

$("btn-run-export").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  try {
    const paths = await invoke("run_export", {
      projectDir: state.currentProjectDir,
      format: $("export-format-select").value,
    });
    $("export-result-view").textContent = `내보내기 완료:\n${paths.join("\n")}`;
    showToast("원고 내보내기 완료");
  } catch (err) {
    showToast(`내보내기 실패: ${err}`, true);
  }
});

// Subscribe to live PipelineEvent broadcasts from Rust backend
listen("pipeline-event", (event) => {
  const ev = event.payload;
  if (!ev || !ev.type) return;

  if (ev.type === "stream_token") {
    if (ev.is_reasoning) {
      $("thinking-log-view").textContent += ev.delta;
    } else if (ev.chapter_number == null) {
      $("synopsis-editor").value += ev.delta;
      updateSynopsisCharCount();
    } else {
      const box = $("draft-stream-view");
      box.textContent += ev.delta;
      box.scrollTop = box.scrollHeight;
    }

    if (state.fullAutoActive && !ev.is_reasoning) {
      const prev = $("full-auto-stream-preview");
      prev.classList.remove("hidden");
      const next = prev.textContent + ev.delta;
      prev.textContent = next.length > 260 ? next.slice(-260) : next;
      prev.scrollTop = prev.scrollHeight;
    }
  } else if (ev.type === "stage_started") {
    if (state.fullAutoActive) {
      $("full-auto-headline").textContent = ev.message;
      appendAutoLog(ev.message);
      const step = mapStageToAutoStep(ev.stage);
      if (step) setAutoStepState(step, "active");
    }
  } else if (ev.type === "stage_completed") {
    if (state.fullAutoActive) {
      appendAutoLog(`단계 완료: ${ev.stage}`);
      const step = mapStageToAutoStep(ev.stage);
      if (step && (ev.stage === "synopsis" || ev.stage === "treatment" || ev.stage === "export")) {
        setAutoStepState(step, "done");
      }
      if (
        state.currentProjectDir &&
        (ev.stage === "synopsis" || ev.stage === "treatment" || ev.stage === "export")
      ) {
        loadSnapshot(state.currentProjectDir);
      }
    }
  } else if (ev.type === "beat_completed") {
    const row = document.createElement("div");
    row.className = "item-card";
    row.textContent = `${ev.chapter_number}편 비트 ${ev.beat_order} 완료 (${ev.char_count}/${ev.target_chars}자)`;
    $("beat-status-list").appendChild(row);
    if (state.fullAutoActive) {
      appendAutoLog(`${ev.chapter_number}편 비트 ${ev.beat_order} 완료 (${ev.char_count}/${ev.target_chars}자)`);
    }
  } else if (ev.type === "chapter_merged") {
    if (state.fullAutoActive) {
      appendAutoLog(`${ev.chapter_number}편 초안 병합 완료 (${ev.total_chars}자)`);
      if (state.currentProjectDir) loadSnapshot(state.currentProjectDir);
    }
  } else if (ev.type === "overlap_audit_result") {
    if (state.fullAutoActive) {
      appendAutoLog(`중복 감사 (${ev.check_mode} ${ev.chapter_range}편): 발견 ${ev.findings_count}건`);
    }
  } else if (ev.type === "proofread_patch_evaluated") {
    if (state.fullAutoActive) {
      appendAutoLog(`${ev.chapter_number}편 퇴고 완료 (적용 ${ev.applied_count}건, 보존율 ${ev.retention_ratio.toFixed(2)})`);
    }
  } else if (ev.type === "repetition_warning") {
    showToast(`반복 감지 (${ev.chapter_number}편-${ev.beat_order}): 재시도 ${ev.retry_attempt}회`, true);
    if (state.fullAutoActive) {
      appendAutoLog(`반복 감지 (${ev.chapter_number}편-${ev.beat_order}): ${ev.reason}`);
    }
  } else if (ev.type === "continuation_triggered") {
    showToast(`자동 이어쓰기 (${ev.chapter_number}편-${ev.beat_order}): ${ev.reason}`);
  } else if (ev.type === "error") {
    if (state.fullAutoActive) {
      appendAutoLog(`오류 [${ev.stage}]: ${ev.message}`);
    }
  }
});

function escapeHtml(str) {
  return String(str ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

refreshProjects();
