const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const state = {
  workspaceDir: "./projects",
  currentProjectDir: "",
  snapshot: null,
  running: false,
};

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

  $("project-overview-box").innerHTML = `
    <div class="item-card">
      <div><strong>장르:</strong> ${escapeHtml(p.genre || "-")} | <strong>시점:</strong> ${escapeHtml(p.pov || "-")}</div>
      <div><strong>등록 회차:</strong> ${snap.chapters.length}편 | <strong>인물:</strong> ${snap.characters.length}명 | <strong>복선:</strong> ${snap.plot_threads.length}건</div>
    </div>`;

  // Synopsis tab
  $("synopsis-editor").value = snap.synopsis_file_text || p.synopsis_text || "";
  $("story-bible-meta").innerHTML = `
    <div class="item-card"><strong>문체:</strong> ${escapeHtml(p.style_guide || "-")}<br/><strong>세계관:</strong> ${escapeHtml(p.worldbuilding || "-")}</div>`;

  const charBox = $("characters-list");
  charBox.innerHTML = snap.characters.length
    ? snap.characters
        .map(
          (c) =>
            `<div class="item-card"><strong>${escapeHtml(c.name)}</strong> (${escapeHtml(c.role)})<br/><span class="muted">${escapeHtml(c.static_profile)}</span><br/><code>${escapeHtml(c.dynamic_state_json)}</code></div>`
        )
        .join("")
    : '<div class="muted">추출된 인물이 없습니다.</div>';

  const threadBox = $("plot-threads-list");
  threadBox.innerHTML = snap.plot_threads.length
    ? snap.plot_threads
        .map(
          (t) =>
            `<div class="item-card"><strong>[${escapeHtml(t.status)}] ${escapeHtml(t.title)}</strong><br/><span class="muted">${escapeHtml(t.description)}</span></div>`
        )
        .join("")
    : '<div class="muted">추출된 복선이 없습니다.</div>';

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

$("create-project-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  try {
    const projectDir = await invoke("create_project", {
      input: {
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
      },
    });
    showToast(`프로젝트 생성 완료: ${projectDir}`);
    await refreshProjects();
    await loadSnapshot(projectDir);
    switchTab("synopsis");
  } catch (err) {
    showToast(`프로젝트 생성 실패: ${err}`, true);
  }
});

$("btn-run-synopsis").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  $("synopsis-editor").value = "";
  setRunning(true, "시놉시스 생성 중");
  try {
    await invoke("run_synopsis", { projectDir: state.currentProjectDir, apiKey: null });
    showToast("시놉시스 생성 및 스토리 바이블 추출 완료");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`시놉시스 오류: ${err}`, true);
  } finally {
    setRunning(false);
  }
});

$("btn-save-sync-synopsis").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast("먼저 프로젝트를 선택하세요.", true);
  setRunning(true, "시놉시스 동기화 중");
  try {
    await invoke("save_and_sync_synopsis", {
      projectDir: state.currentProjectDir,
      synopsisText: $("synopsis-editor").value,
      apiKey: null,
    });
    showToast("시놉시스 저장 및 DB 재동기화 완료");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`동기화 실패: ${err}`, true);
  } finally {
    setRunning(false);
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
    } else {
      const box = $("draft-stream-view");
      box.textContent += ev.delta;
      box.scrollTop = box.scrollHeight;
    }
  } else if (ev.type === "beat_completed") {
    const row = document.createElement("div");
    row.className = "item-card";
    row.textContent = `${ev.chapter_number}편 비트 ${ev.beat_order} 완료 (${ev.char_count}/${ev.target_chars}자)`;
    $("beat-status-list").appendChild(row);
  } else if (ev.type === "repetition_warning") {
    showToast(`반복 감지 (${ev.chapter_number}편-${ev.beat_order}): 재시도 ${ev.retry_attempt}회`, true);
  } else if (ev.type === "continuation_triggered") {
    showToast(`자동 이어쓰기 (${ev.chapter_number}편-${ev.beat_order}): ${ev.reason}`);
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
