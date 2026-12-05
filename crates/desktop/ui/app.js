import { applyI18n, t } from "./i18n.js";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const state = {
  lang: "en",
  settings: null,
  defaults: null,
  genres: [],
  selectedGenreId: "general_fiction",
  detectedModels: [],
  latestUpdateCheck: null,
  workspaceDir: "./projects",
  currentProjectDir: "",
  snapshot: null,
  running: false,
  fullAutoActive: false,
  pendingCreateInput: null,
};

const AUTO_STEPS = ["identity", "synopsis", "treatment", "drafting", "review", "export"];

const $ = (id) => document.getElementById(id);

function tr(key, vars = {}) {
  return t(state.lang, key, vars);
}

function showToast(msg, isError = false) {
  const bar = $("toast-bar");
  bar.textContent = msg;
  bar.classList.remove("hidden", "error");
  if (isError) bar.classList.add("error");
  setTimeout(() => bar.classList.add("hidden"), 6000);
}

function setRunning(flag, label = null) {
  state.running = flag;
  const badge = $("active-task-indicator");
  badge.textContent = flag ? label || tr("auto_status_running") : tr("idle_badge");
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
  if (tabName === "settings") {
    refreshErrorLogs();
  }
}

document.querySelectorAll(".nav-btn").forEach((btn) => {
  btn.addEventListener("click", () => switchTab(btn.dataset.tab));
});

function updateSynopsisCharCount() {
  const len = $("synopsis-editor").value.length;
  const unit = state.lang === "ko" ? "자" : " chars";
  $("synopsis-char-count").textContent = `${len.toLocaleString()}${unit}`;
}

$("synopsis-editor").addEventListener("input", updateSynopsisCharCount);

function applyLanguage(lang) {
  state.lang = lang === "ko" ? "ko" : "en";
  applyI18n(state.lang);
  renderGenreDropdown();
  renderGenresList();
  updateInitGlossarySummary();
  updateSynopsisCharCount();
  if (!state.running) {
    $("active-task-indicator").textContent = tr("idle_badge");
  }
  if (state.snapshot) {
    renderSnapshot(state.snapshot);
  }
}

// -----------------------------------------------------------------------------
// Genre Profiles & Glossaries
// -----------------------------------------------------------------------------

function genreDisplayName(g) {
  if (!g) return "";
  return state.lang === "ko" ? `${g.name_ko} (${g.name_en})` : `${g.name_en} (${g.name_ko})`;
}

async function loadGenres() {
  try {
    state.genres = await invoke("list_genres");
    renderGenreDropdown();
    renderGenresList();
    const initial =
      state.genres.find((g) => g.id === state.selectedGenreId) || state.genres[0];
    if (initial) {
      await selectInitGenre(initial.id, !$("init-system").value.trim());
      await selectGenreForEditor(initial.id);
    }
  } catch (err) {
    showToast(`Failed to load genres: ${err}`, true);
  }
}

function renderGenreDropdown() {
  const sel = $("init-genre");
  if (!sel) return;
  const prev = sel.value || state.selectedGenreId;
  sel.innerHTML = "";
  for (const g of state.genres) {
    const opt = document.createElement("option");
    opt.value = g.id;
    opt.textContent = genreDisplayName(g);
    if (g.id === prev) opt.selected = true;
    sel.appendChild(opt);
  }
}

async function selectInitGenre(genreId, overwritePrompt = true) {
  const g = state.genres.find((x) => x.id === genreId);
  if (!g) return;
  state.selectedGenreId = g.id;
  if (overwritePrompt || !$("init-system").value.trim()) {
    $("init-system").value = g.system_prompt;
  }
  await updateInitGlossarySummary();
}

async function updateInitGlossarySummary() {
  const pill = $("init-glossary-summary");
  if (!pill) return;
  const genreId = $("init-genre")?.value || state.selectedGenreId;
  if (!genreId) {
    pill.textContent = tr("glossary_summary_none");
    return;
  }
  try {
    const dto = await invoke("get_genre_glossary", { id: genreId });
    pill.textContent =
      dto.entry_count > 0
        ? tr("glossary_summary_count", { count: dto.entry_count })
        : tr("glossary_summary_none");
  } catch (_) {
    pill.textContent = tr("glossary_summary_none");
  }
}

function renderGenresList() {
  const box = $("genres-list");
  if (!box) return;
  box.innerHTML = "";
  for (const g of state.genres) {
    const card = document.createElement("div");
    card.className = `item-card ${g.id === state.selectedGenreId ? "genre-item-active" : ""}`;
    card.style.cursor = "pointer";
    const typeLabel = g.builtin ? tr("genre_type_builtin") : tr("genre_type_custom");
    card.innerHTML = `
      <div class="row-between">
        <strong>${escapeHtml(genreDisplayName(g))}</strong>
        <span class="pill">${escapeHtml(typeLabel)}</span>
      </div>
      <div class="muted">${escapeHtml(g.description || g.id)}</div>`;
    card.addEventListener("click", () => selectGenreForEditor(g.id));
    box.appendChild(card);
  }
}

async function selectGenreForEditor(genreId) {
  const g = state.genres.find((x) => x.id === genreId);
  if (!g) return;
  state.selectedGenreId = g.id;
  renderGenresList();

  $("genre-id-input").value = g.id;
  $("genre-id-input").readOnly = true;
  $("genre-type-input").value = g.builtin ? tr("genre_type_builtin") : tr("genre_type_custom");
  $("genre-name-en-input").value = g.name_en;
  $("genre-name-ko-input").value = g.name_ko;
  $("genre-desc-input").value = g.description || "";
  $("genre-prompt-input").value = g.system_prompt;
  $("btn-reset-genre").disabled = !g.builtin;
  $("btn-delete-genre").disabled = g.builtin;

  try {
    const dto = await invoke("get_genre_glossary", { id: g.id });
    $("genre-glossary-input").value = dto.content || "";
    $("genre-glossary-path").textContent = dto.file_path || "";
  } catch (_) {
    $("genre-glossary-input").value = "";
    $("genre-glossary-path").textContent = g.glossary_file || "";
  }
}

$("init-genre").addEventListener("change", (e) => {
  selectInitGenre(e.target.value, true);
});

$("btn-manage-genres").addEventListener("click", () => {
  const id = $("init-genre").value;
  if (id) selectGenreForEditor(id);
  switchTab("genres");
});

$("btn-new-genre").addEventListener("click", () => {
  $("genre-id-input").value = "";
  $("genre-id-input").readOnly = false;
  $("genre-type-input").value = tr("genre_type_custom");
  $("genre-name-en-input").value = "";
  $("genre-name-ko-input").value = "";
  $("genre-desc-input").value = "";
  $("genre-prompt-input").value = "";
  $("genre-glossary-input").value = "# term: definition\n";
  $("genre-glossary-path").textContent = "";
  $("btn-reset-genre").disabled = true;
  $("btn-delete-genre").disabled = true;
  $("genre-id-input").focus();
});

$("genre-editor-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const existing = state.genres.find((g) => g.id === $("genre-id-input").value.trim());
  const payload = {
    id: $("genre-id-input").value.trim(),
    name_en: $("genre-name-en-input").value.trim(),
    name_ko: $("genre-name-ko-input").value.trim(),
    description: $("genre-desc-input").value.trim(),
    system_prompt: $("genre-prompt-input").value.trim(),
    glossary_file: existing ? existing.glossary_file : "",
    builtin: existing ? existing.builtin : false,
  };
  try {
    const saved = await invoke("save_genre", { profile: payload });
    await invoke("save_genre_glossary", {
      id: saved.id,
      content: $("genre-glossary-input").value,
    });
    state.selectedGenreId = saved.id;
    await loadGenres();
    $("init-genre").value = saved.id;
    await selectInitGenre(saved.id, true);
    showToast(tr("toast_genre_saved"));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-reset-genre").addEventListener("click", async () => {
  const id = $("genre-id-input").value.trim();
  if (!id) return;
  try {
    await invoke("reset_builtin_genre", { id });
    await loadGenres();
    await selectGenreForEditor(id);
    if ($("init-genre").value === id) {
      await selectInitGenre(id, true);
    }
    showToast(tr("toast_genre_reset"));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-delete-genre").addEventListener("click", async () => {
  const id = $("genre-id-input").value.trim();
  if (!id) return;
  try {
    await invoke("delete_genre", { id });
    state.selectedGenreId = "general_fiction";
    await loadGenres();
    showToast(tr("toast_genre_deleted"));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

// -----------------------------------------------------------------------------
// App Settings, GitHub Release Updater & Error Logs
// -----------------------------------------------------------------------------

async function loadAppDefaultsAndSettings() {
  try {
    state.defaults = await invoke("get_app_defaults");
    if (state.defaults?.app_version) {
      $("setting-current-version").value = `v${state.defaults.app_version}`;
    }
  } catch (_) {
    // non-fatal
  }

  try {
    const settings = await invoke("get_app_settings");
    state.settings = settings;
    state.workspaceDir = settings.default_workspace_dir || "./projects";
    $("workspace-dir-input").value = state.workspaceDir;

    $("setting-language").value = settings.language || "en";
    $("setting-workspace-dir").value = settings.default_workspace_dir || "./projects";
    $("setting-retry-count").value = settings.ai_retry_count ?? 3;
    $("setting-retry-backoff").value = settings.ai_retry_backoff_ms ?? 1500;
    $("setting-github-repo").value = settings.github_repo || "Othkkartho/NarratideProject";
    $("setting-auto-check").checked = Boolean(settings.auto_check_updates);

    applyLanguage(settings.language || "en");

    if (settings.auto_check_updates) {
      checkForUpdates(true);
    }
  } catch (err) {
    applyLanguage("en");
    showToast(`Failed to load settings: ${err}`, true);
  }
}

$("app-settings-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const payload = {
    language: $("setting-language").value,
    ai_retry_count: Number($("setting-retry-count").value),
    ai_retry_backoff_ms: Number($("setting-retry-backoff").value),
    github_repo: $("setting-github-repo").value.trim(),
    default_workspace_dir: $("setting-workspace-dir").value.trim() || "./projects",
    auto_check_updates: $("setting-auto-check").checked,
  };
  try {
    const saved = await invoke("save_app_settings", { settings: payload });
    state.settings = saved;
    state.workspaceDir = saved.default_workspace_dir;
    $("workspace-dir-input").value = saved.default_workspace_dir;
    applyLanguage(saved.language);
    showToast(tr("toast_settings_saved"));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

async function checkForUpdates(silentIfUpToDate = false) {
  const repo = $("setting-github-repo").value.trim();
  if (!silentIfUpToDate) {
    showToast(tr("toast_update_checking"));
  }
  try {
    const res = await invoke("check_app_update", { githubRepo: repo || null });
    state.latestUpdateCheck = res;
    if (res.update_available) {
      if (res.asset_download_url) {
        $("btn-apply-update").disabled = false;
        $("update-status-box").textContent = `${tr("update_available_msg", {
          latest: res.latest_version,
          current: res.current_version,
          asset: res.asset_name || "",
        })}\n\n${res.release_notes || ""}`;
      } else {
        $("btn-apply-update").disabled = true;
        $("update-status-box").textContent = `${tr("update_no_asset", {
          latest: res.latest_version,
        })}\n${res.release_url || ""}`;
      }
      if (silentIfUpToDate) {
        showToast(
          tr("update_available_msg", {
            latest: res.latest_version,
            current: res.current_version,
            asset: res.asset_name || "",
          }),
        );
      }
    } else {
      $("btn-apply-update").disabled = true;
      $("update-status-box").textContent = tr("update_up_to_date", {
        version: res.current_version,
      });
    }
  } catch (err) {
    $("btn-apply-update").disabled = true;
    $("update-status-box").textContent = `${err}`;
    if (!silentIfUpToDate) {
      showToast(`${err}`, true);
    }
  }
}

$("btn-check-update").addEventListener("click", () => checkForUpdates(false));

$("btn-apply-update").addEventListener("click", async () => {
  if (!state.latestUpdateCheck || !state.latestUpdateCheck.update_available) return;
  $("btn-apply-update").disabled = true;
  showToast(tr("toast_update_applying"));
  try {
    const res = await invoke("apply_app_update", { check: state.latestUpdateCheck });
    $("update-status-box").textContent = `${tr("update_installed_msg", {
      new_version: res.new_version,
    })}\n${(res.installed_files || []).join("\n")}`;
    showToast(tr("update_installed_msg", { new_version: res.new_version }));
  } catch (err) {
    $("btn-apply-update").disabled = false;
    $("update-status-box").textContent = `${err}`;
    showToast(`${err}`, true);
  }
});

async function refreshErrorLogs() {
  try {
    const summary = await invoke("list_error_logs");
    $("error-log-dir").textContent = summary.log_dir || "./log";
    if (!summary.files || !summary.files.length) {
      $("error-log-preview").textContent = tr("log_empty");
    } else {
      $("error-log-preview").textContent =
        `Files: ${summary.files.join(", ")}\n\n${summary.latest_tail || ""}`;
    }
  } catch (err) {
    $("error-log-preview").textContent = `${err}`;
  }
}

$("btn-refresh-logs").addEventListener("click", refreshErrorLogs);

// -----------------------------------------------------------------------------
// Context Limit Auto-Detection & Doctor
// -----------------------------------------------------------------------------

async function detectContextForCurrentModel(silent = false) {
  const provider = $("init-provider").value;
  const baseUrl = $("init-base-url").value.trim();
  const model = $("init-model").value.trim();
  const fallback = Number($("init-ctx-limit").value) || 24576;
  if (!baseUrl || !model) return;

  try {
    const res = await invoke("resolve_model_context_limit", {
      provider,
      baseUrl,
      model,
      userFallback: fallback,
      apiKey: null,
    });
    if (res.source === "api_detected") {
      $("init-ctx-limit").value = res.context_limit;
      $("ctx-source-hint").textContent = tr("ctx_hint_api", { ctx: res.context_limit });
    } else {
      $("ctx-source-hint").textContent = tr("ctx_hint_fallback", { ctx: res.context_limit });
    }
  } catch (err) {
    $("ctx-source-hint").textContent = tr("ctx_hint_fallback", { ctx: fallback });
    if (!silent) showToast(`${err}`, true);
  }
}

$("btn-detect-ctx").addEventListener("click", () => detectContextForCurrentModel(false));
$("init-model").addEventListener("change", () => detectContextForCurrentModel(true));

async function runDoctor(provider, baseUrl) {
  const pill = $("health-pill");
  pill.textContent = tr("health_checking");
  pill.className = "pill";
  try {
    const h = await invoke("check_llm_health", {
      provider,
      baseUrl,
      apiKey: null,
    });
    state.detectedModels = h.models || [];
    const dl = $("detected-models-list");
    if (dl) {
      dl.innerHTML = "";
      for (const id of h.available_models || []) {
        const opt = document.createElement("option");
        opt.value = id;
        dl.appendChild(opt);
      }
    }

    pill.textContent = tr("health_ok", { count: h.available_models.length });
    pill.className = "pill pill-ok";
    if (h.available_models.length && $("init-model")) {
      $("init-model").value = h.available_models[0];
      await detectContextForCurrentModel(true);
    }
    showToast(`LLM OK: ${h.available_models.join(", ")}`);
  } catch (err) {
    pill.textContent = tr("health_err");
    pill.className = "pill pill-err";
    showToast(`LLM Error: ${err}`, true);
  }
}

// -----------------------------------------------------------------------------
// Full-Auto Panel & Project Lifecycle
// -----------------------------------------------------------------------------

function resetAutoPanel(headlineText = null) {
  $("full-auto-panel").classList.remove("hidden");
  $("full-auto-status").textContent = tr("auto_status_running");
  $("full-auto-status").className = "pill pill-ok";
  $("full-auto-headline").textContent = headlineText || tr("auto_waiting_headline");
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
  const stamp = new Date().toLocaleTimeString(state.lang === "ko" ? "ko-KR" : "en-US", {
    hour12: false,
  });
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
    sel.innerHTML = `<option value="">${escapeHtml(tr("select_project_opt"))}</option>`;
    box.innerHTML = "";
    if (!items.length) {
      box.innerHTML = `<div class="muted">${escapeHtml(tr("no_projects_in_ws"))}</div>`;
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
      const genreTag = p.genre ? ` | ${escapeHtml(p.genre)}` : "";
      card.innerHTML = `<strong>${escapeHtml(p.title)}</strong> <span class="muted">(${escapeHtml(p.slug)})</span><br/>
        <span class="muted">${escapeHtml(p.current_stage)}${genreTag} | ${p.target_chapters} eps | ${escapeHtml(p.llm_model)}</span>`;
      card.style.cursor = "pointer";
      card.addEventListener("click", () => loadSnapshot(p.project_dir));
      box.appendChild(card);
    }
  } catch (err) {
    showToast(`Failed to list projects: ${err}`, true);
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
    showToast(`Failed to load project: ${err}`, true);
  }
}

function renderSnapshot(snap) {
  const p = snap.project;
  $("header-project-title").textContent = `${p.title} (${p.slug})`;
  $("header-project-meta").textContent =
    `${p.current_stage} | ${p.genre || "-"} | ${p.target_chapters} eps (${p.chapter_min_chars}~${p.chapter_max_chars}) | ${p.llm_model} (ctx ${p.context_limit}, ko_ratio ${p.ko_tokens_per_char.toFixed(2)})`;

  const draftedCount = snap.chapters.filter((c) => c.draft_char_count > 0).length;
  const revisedCount = snap.chapters.filter((c) => c.revised_char_count > 0).length;
  $("project-overview-box").innerHTML = `
    <div class="item-card">
      <div><strong>Stage:</strong> ${escapeHtml(p.current_stage)} | <strong>Genre:</strong> ${escapeHtml(p.genre || "-")} | <strong>POV:</strong> ${escapeHtml(p.pov || "-")}</div>
      <div><strong>Treatments:</strong> ${snap.chapters.length}/${p.target_chapters} | <strong>Drafted:</strong> ${draftedCount} | <strong>Proofread:</strong> ${revisedCount}</div>
    </div>`;

  $("synopsis-editor").value = snap.synopsis_file_text || p.synopsis_text || "";
  updateSynopsisCharCount();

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
    opt1.textContent = `#${ch.chapter_number} - ${ch.title} [${ch.status}]`;
    draftSel.appendChild(opt1);
    proofSel.appendChild(opt1.cloneNode(true));

    const card = document.createElement("div");
    card.className = "item-card";
    card.innerHTML = `<strong>#${ch.chapter_number}. ${escapeHtml(ch.title)}</strong> <span class="pill">${escapeHtml(ch.status)}</span>
      <div class="muted">Draft ${ch.draft_char_count} / Revised ${ch.revised_char_count} (Target ${ch.target_chars})</div>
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
    box.innerHTML = `<div class="muted">${escapeHtml(tr("no_patches"))}</div>`;
    return;
  }
  box.innerHTML = "";
  for (const p of patches) {
    const div = document.createElement("div");
    div.className = "item-card";
    const isRejected = p.status === "REJECTED_GUARDRAIL";
    div.innerHTML = `
      <div><strong>[P${p.paragraph_index}] ${escapeHtml(p.category)}</strong>
      <span class="pill ${isRejected ? "pill-err" : "pill-ok"}">${escapeHtml(p.status)} (${p.similarity_ratio.toFixed(2)})</span></div>
      <div class="muted">Original: ${escapeHtml(p.original_span)}</div>
      <div>Revised: ${escapeHtml(p.revised_span)}</div>
      <div class="muted">${escapeHtml(p.reason)}</div>`;
    if (isRejected) {
      const btn = document.createElement("button");
      btn.className = "btn-secondary btn-sm";
      btn.style.marginTop = "6px";
      btn.textContent = tr("btn_override_patch");
      btn.addEventListener("click", async () => {
        try {
          await invoke("override_revision_patch", {
            projectDir: state.currentProjectDir,
            chapterNumber,
            patchId: p.id,
            apply: true,
          });
          showToast(`Patch #${p.id} applied`);
          await loadSnapshot(state.currentProjectDir);
        } catch (err) {
          showToast(`Patch apply failed: ${err}`, true);
        }
      });
      div.appendChild(btn);
    }
    box.appendChild(div);
  }
}

function collectCreateInput() {
  const genreId = $("init-genre").value || "";
  const genreObj = state.genres.find((g) => g.id === genreId);
  const genreName = genreObj
    ? state.lang === "ko"
      ? genreObj.name_ko
      : genreObj.name_en
    : "";
  return {
    workspace_dir: $("workspace-dir-input").value.trim() || "./projects",
    slug: $("init-slug").value.trim(),
    title: $("init-title").value.trim(),
    genre_id: genreId,
    genre_name: genreName,
    glossary_text: null,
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
    resetAutoPanel("Stage 1: Initializing project & resolving title/slug...");
    setAutoStepState("identity", "active");
    appendAutoLog("Starting Full-Auto project creation");
    setRunning(true, "Full-Auto (1→6)");
  } else {
    setRunning(true, "Initializing...");
  }

  try {
    const created = await invoke("create_project", { input, apiKey: null });
    if (created.auto_generated_title || created.auto_generated_slug) {
      $("init-title").value = created.title;
      $("init-slug").value = created.slug;
    }
    $("init-ctx-limit").value = created.context_limit;
    $("ctx-source-hint").textContent =
      created.context_limit_source === "api_detected"
        ? tr("ctx_hint_api", { ctx: created.context_limit })
        : tr("ctx_hint_fallback", { ctx: created.context_limit });

    showToast(`Created: ${created.title} (${created.slug})`);
    await refreshProjects();
    await loadSnapshot(created.project_dir);

    if (!fullAuto) {
      switchTab("synopsis");
      return;
    }

    setAutoStepState("identity", "done");
    appendAutoLog(`Project created: ${created.title} (${created.slug})`);
    await executeFullAuto(created.project_dir);
  } catch (err) {
    if (fullAuto) {
      setAutoStepState("identity", "error");
      $("full-auto-status").textContent = tr("auto_status_error");
      $("full-auto-status").className = "pill pill-err";
      appendAutoLog(`Failed: ${err}`);
    }
    showToast(`Project creation failed: ${err}`, true);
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
  $("full-auto-headline").textContent = "Running Full-Auto pipeline (Stages 2 → 6)...";

  try {
    const res = await invoke("run_full_auto", {
      projectDir,
      apiKey: null,
    });
    setAutoStepState("export", "done");
    $("full-auto-status").textContent = tr("auto_status_done");
    $("full-auto-status").className = "pill pill-ok";
    $("full-auto-headline").textContent =
      `Full-Auto complete: ${res.title} (${res.chapters_drafted} drafted, ${res.chapters_proofread} proofread, ${res.exported_paths.length} exports)`;
    appendAutoLog(`Completed! Exports: ${res.exported_paths.join(", ")}`);
    if (res.exported_paths.length) {
      $("export-result-view").textContent = `Exported:\n${res.exported_paths.join("\n")}`;
    }
    showToast(`Full-Auto complete: ${res.title}`);
    await loadSnapshot(projectDir);
    await refreshProjects();
  } catch (err) {
    $("full-auto-status").textContent = tr("auto_status_error");
    $("full-auto-status").className = "pill pill-err";
    $("full-auto-headline").textContent = `Stopped: ${err}`;
    appendAutoLog(`Stopped/Error: ${err}`);
    showToast(`Full-Auto error: ${err}`, true);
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

  const titleLabel = input.title ? input.title : "(auto from topic)";
  const slugLabel = input.slug ? input.slug : "(auto)";
  $("modal-creation-summary").textContent =
    `${titleLabel} | ${slugLabel} | ${input.genre_name || "-"} | ${input.target_chapters} eps (${input.chapter_min_chars}~${input.chapter_max_chars})`;
  $("creation-mode-modal").classList.remove("hidden");
});

$("btn-mode-cancel").addEventListener("click", closeCreationModal);
$("btn-mode-manual").addEventListener("click", () => executeProjectCreation(false));
$("btn-mode-full-auto").addEventListener("click", () => executeProjectCreation(true));

$("btn-resume-full-auto").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  state.fullAutoActive = true;
  resetAutoPanel("Resuming Full-Auto...");
  setAutoStepState("identity", "done");
  appendAutoLog(`Resuming Full-Auto: ${state.currentProjectDir}`);
  setRunning(true, "Full-Auto (Resume)");
  try {
    await executeFullAuto(state.currentProjectDir);
  } finally {
    state.fullAutoActive = false;
    setRunning(false);
  }
});

$("btn-run-synopsis").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  $("synopsis-editor").value = "";
  updateSynopsisCharCount();
  setRunning(true, "Generating Synopsis");
  try {
    await invoke("run_synopsis", { projectDir: state.currentProjectDir, apiKey: null });
    showToast("Synopsis generated");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`Synopsis error: ${err}`, true);
  } finally {
    setRunning(false);
  }
});

$("btn-save-sync-synopsis").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  try {
    await invoke("save_and_sync_synopsis", {
      projectDir: state.currentProjectDir,
      synopsisText: $("synopsis-editor").value,
      apiKey: null,
    });
    showToast("Synopsis saved");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`Save failed: ${err}`, true);
  }
});

$("btn-run-treatment").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  setRunning(true, "Generating Treatments");
  try {
    await invoke("run_treatments", { projectDir: state.currentProjectDir, apiKey: null });
    showToast("Arc treatments generated");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`Treatment failed: ${err}`, true);
  } finally {
    setRunning(false);
  }
});

$("btn-toggle-yaml").addEventListener("click", () => {
  $("yaml-import-box").classList.toggle("hidden");
});

$("btn-submit-yaml").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  try {
    await invoke("import_yaml_treatment", {
      projectDir: state.currentProjectDir,
      yamlContent: $("yaml-input").value,
    });
    showToast("YAML treatments imported");
    $("yaml-import-box").classList.add("hidden");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`YAML import failed: ${err}`, true);
  }
});

$("chk-show-thinking").addEventListener("change", (e) => {
  $("thinking-log-view").classList.toggle("hidden", !e.target.checked);
});

async function triggerDraft(chapterNumber) {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  $("draft-stream-view").textContent = "";
  $("thinking-log-view").textContent = "";
  $("beat-status-list").innerHTML = "";
  setRunning(true, chapterNumber ? `Drafting #${chapterNumber}` : "Drafting All");
  try {
    await invoke("run_draft", {
      projectDir: state.currentProjectDir,
      chapterNumber,
      apiKey: null,
    });
    showToast("Drafting completed");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`Drafting error: ${err}`, true);
    await loadSnapshot(state.currentProjectDir);
  } finally {
    setRunning(false);
  }
}

$("btn-draft-one").addEventListener("click", () => {
  const ch = Number($("draft-chapter-select").value);
  if (!ch) return showToast(tr("toast_select_chapter"), true);
  triggerDraft(ch);
});

$("btn-draft-all").addEventListener("click", () => triggerDraft(null));

$("btn-cancel-task").addEventListener("click", async () => {
  await invoke("cancel_active_task");
  showToast("Cancellation signal sent (completed beats remain saved in SQLite)");
});

$("btn-run-overlap").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  setRunning(true, "Overlap Audit");
  try {
    const res = await invoke("run_overlap_audit", {
      projectDir: state.currentProjectDir,
      mode: $("audit-mode-select").value,
      windowSize: Number($("audit-window-input").value),
      useLlm: $("chk-audit-llm").checked,
      apiKey: null,
    });
    $("overlap-report-view").textContent = res.report_text;
    showToast(`Overlap audit done (findings: ${res.total_findings}, foreign: ${res.foreign_script_hits})`);
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`Overlap audit failed: ${err}`, true);
  } finally {
    setRunning(false);
  }
});

async function triggerProofread(chapterNumber) {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  setRunning(true, "Proofreading");
  try {
    await invoke("run_proofread", {
      projectDir: state.currentProjectDir,
      chapterNumber,
      minRetention: Number($("proof-retention-input").value),
      apiKey: null,
    });
    showToast("Proofreading completed");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`Proofread failed: ${err}`, true);
  } finally {
    setRunning(false);
  }
}

$("btn-run-proofread-one").addEventListener("click", () => {
  const ch = Number($("proof-chapter-select").value);
  if (!ch) return showToast(tr("toast_select_chapter"), true);
  triggerProofread(ch);
});

$("btn-run-proofread-all").addEventListener("click", () => triggerProofread(null));

$("btn-run-export").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  try {
    const paths = await invoke("run_export", {
      projectDir: state.currentProjectDir,
      format: $("export-format-select").value,
    });
    $("export-result-view").textContent = `Exported:\n${paths.join("\n")}`;
    showToast("Manuscript exported");
  } catch (err) {
    showToast(`Export failed: ${err}`, true);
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
      appendAutoLog(`Stage completed: ${ev.stage}`);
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
    row.textContent = `#${ev.chapter_number} Beat ${ev.beat_order} (${ev.char_count}/${ev.target_chars})`;
    $("beat-status-list").appendChild(row);
    if (state.fullAutoActive) {
      appendAutoLog(`#${ev.chapter_number} Beat ${ev.beat_order} (${ev.char_count}/${ev.target_chars})`);
    }
  } else if (ev.type === "chapter_merged") {
    if (state.fullAutoActive) {
      appendAutoLog(`#${ev.chapter_number} Draft merged (${ev.total_chars})`);
      if (state.currentProjectDir) loadSnapshot(state.currentProjectDir);
    }
  } else if (ev.type === "overlap_audit_result") {
    if (state.fullAutoActive) {
      appendAutoLog(`Overlap audit (${ev.check_mode} ${ev.chapter_range}): ${ev.findings_count} findings`);
    }
  } else if (ev.type === "proofread_patch_evaluated") {
    if (state.fullAutoActive) {
      appendAutoLog(`#${ev.chapter_number} Proofread (applied ${ev.applied_count}, retention ${ev.retention_ratio.toFixed(2)})`);
    }
  } else if (ev.type === "repetition_warning") {
    showToast(`Repetition warning (#${ev.chapter_number}-${ev.beat_order}): retry ${ev.retry_attempt}`, true);
    if (state.fullAutoActive) {
      appendAutoLog(`Repetition (#${ev.chapter_number}-${ev.beat_order}): ${ev.reason}`);
    }
  } else if (ev.type === "continuation_triggered") {
    showToast(`Auto continuation (#${ev.chapter_number}-${ev.beat_order}): ${ev.reason}`);
  } else if (ev.type === "error") {
    if (state.fullAutoActive) {
      appendAutoLog(`Error [${ev.stage}]: ${ev.message}`);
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

async function initApp() {
  await loadAppDefaultsAndSettings();
  await loadGenres();
  await refreshProjects();
}

initApp();
