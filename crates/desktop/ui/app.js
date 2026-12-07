import {
  applyI18n,
  formatChapterStatus,
  formatPatchCategory,
  formatPatchStatus,
  formatProjectStage,
  t,
} from "./i18n.js";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const state = {
  lang: "en",
  settings: null,
  defaults: null,
  genres: [],
  selectedGenreId: "general_fiction",
  profiles: [],
  selectedProfileId: "medium",
  editingNewProfile: false,
  detectedModels: [],
  llmVerified: false,
  lastProbe: null,
  latestUpdateCheck: null,
  workspaceDir: "./projects",
  currentProjectDir: "",
  snapshot: null,
  running: false,
  fullAutoActive: false,
  pendingCreateInput: null,
  skippedReviewSubsteps: { overlap: false, proofread: false },
};

const AUTO_STEPS = ["identity", "synopsis", "treatment", "drafting", "review", "export"];
const STAGE_KEYS = [
  "stage_1_setup",
  "stage_2_synopsis",
  "stage_3_treatment",
  "stage_4_drafting",
  "stage_5_review",
  "stage_6_export",
];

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

function formatLlmError(err) {
  const raw = String(err ?? "");
  if (raw.includes("로딩된 모델이 없습니다") || raw.includes("No loaded model found")) {
    return tr("err_no_loaded_model");
  }
  return raw;
}

function syncProjectActionButtons() {
  const noProj = !state.currentProjectDir;
  $("btn-open-project-folder").disabled = noProj;
  $("btn-open-project-folder-card").disabled = noProj;
  $("btn-resume-full-auto").disabled = state.running || noProj;
}

function syncModelLockAndCreateButton() {
  const allowEdit = Boolean(state.settings?.allow_edit_detected_model_info);
  const verified = state.llmVerified && Boolean(state.lastProbe);

  $("btn-create-project").disabled = state.running || !verified;

  if (!verified) {
    $("init-model").readOnly = false;
    $("init-model").classList.remove("input-locked");
    $("init-ctx-limit").readOnly = false;
    $("init-ctx-limit").classList.remove("input-locked");
    $("btn-detect-ctx").disabled = state.running;
    $("init-profile").disabled = false;
    $("init-profile").classList.remove("input-locked");
    $("model-lock-hint").textContent = tr("model_lock_hint_unverified");
    return;
  }

  const probe = state.lastProbe;
  const paramLabel =
    probe.parameter_billions != null ? `${probe.parameter_billions}B` : tr("param_unknown");
  const paramSrc =
    probe.parameter_source === "api_reported" ? tr("param_src_api") : tr("param_src_id");

  $("init-model").readOnly = !allowEdit;
  $("init-model").classList.toggle("input-locked", !allowEdit);
  $("init-ctx-limit").readOnly = !allowEdit;
  $("init-ctx-limit").classList.toggle("input-locked", !allowEdit);
  $("btn-detect-ctx").disabled = state.running || !allowEdit;

  if (!allowEdit && probe.ambiguous_profile_match) {
    renderInitProfileDropdown(probe.matching_profile_ids);
    $("init-profile").disabled = false;
    $("init-profile").classList.remove("input-locked");
    $("model-lock-hint").textContent = tr("model_lock_hint_ambiguous", {
      param: paramLabel,
      param_src: paramSrc,
    });
  } else if (!allowEdit) {
    renderInitProfileDropdown(null);
    $("init-profile").value = probe.selected_profile_id;
    $("init-profile").disabled = true;
    $("init-profile").classList.add("input-locked");
    $("model-lock-hint").textContent = tr("model_lock_hint_locked", {
      param: paramLabel,
      param_src: paramSrc,
    });
  } else {
    renderInitProfileDropdown(null);
    $("init-profile").disabled = false;
    $("init-profile").classList.remove("input-locked");
    $("model-lock-hint").textContent = tr("model_lock_hint_unlocked", {
      param: paramLabel,
      param_src: paramSrc,
    });
  }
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
    } else if (btn.id === "btn-create-project") {
      btn.disabled = flag || !state.llmVerified;
    } else {
      btn.disabled = flag;
    }
  });
  $("synopsis-editor").readOnly = flag;
  $("btn-close-auto-panel").disabled = flag;
  syncProjectActionButtons();
  syncModelLockAndCreateButton();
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
  const unit = tr("unit_chars");
  $("synopsis-char-count").textContent = `${len.toLocaleString()}${unit}`;
}

$("synopsis-editor").addEventListener("input", updateSynopsisCharCount);

function applyLanguage(lang) {
  state.lang = lang === "ko" ? "ko" : "en";
  applyI18n(state.lang);
  renderGenreDropdown();
  renderGenresList();
  renderProfilesList();
  renderInitProfileDropdown(
    !state.settings?.allow_edit_detected_model_info && state.lastProbe?.ambiguous_profile_match
      ? state.lastProbe.matching_profile_ids
      : null,
  );
  updateInitGlossarySummary();
  updateSynopsisCharCount();
  syncModelLockAndCreateButton();
  if (state.llmVerified && state.lastProbe) {
    $("create-verify-hint").textContent = tr("create_verified_hint", {
      model: state.lastProbe.selected_model,
    });
    $("health-pill").textContent = tr("health_ok", {
      count: state.lastProbe.available_models.length,
    });
  }
  if (!state.running) {
    $("active-task-indicator").textContent = tr("idle_badge");
  }
  if (state.snapshot) {
    renderSnapshot(state.snapshot);
  }
}

// -----------------------------------------------------------------------------
// OS File Explorer Folder Shortcuts
// -----------------------------------------------------------------------------

async function openProjectFolder() {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  try {
    const opened = await invoke("open_project_folder", {
      projectDir: state.currentProjectDir,
    });
    showToast(tr("toast_folder_opened", { path: opened }));
  } catch (err) {
    showToast(`${err}`, true);
  }
}

$("btn-open-project-folder").addEventListener("click", openProjectFolder);
$("btn-open-project-folder-card").addEventListener("click", openProjectFolder);

$("btn-open-genres-folder").addEventListener("click", async () => {
  try {
    const opened = await invoke("open_genres_folder");
    showToast(tr("toast_folder_opened", { path: opened }));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-open-glossaries-folder").addEventListener("click", async () => {
  try {
    const opened = await invoke("open_glossaries_folder", {
      genreId: state.selectedGenreId || null,
    });
    showToast(tr("toast_folder_opened", { path: opened }));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-open-profiles-folder").addEventListener("click", async () => {
  try {
    const opened = await invoke("open_model_profiles_folder");
    showToast(tr("toast_folder_opened", { path: opened }));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

// -----------------------------------------------------------------------------
// Model Profiles Manager & JSON/YAML Sharing
// -----------------------------------------------------------------------------

function defaultStageConfigs(safeTokens = 2200) {
  const base = Math.max(256, Number(safeTokens) || 2200);
  return {
    stage_1_setup: {
      enable_thinking: false,
      think_budget_ratio: 0.3,
      max_tokens: 512,
      temperature: 0.2,
      top_p: 0.85,
    },
    stage_2_synopsis: {
      enable_thinking: false,
      think_budget_ratio: 0.3,
      max_tokens: Math.max(base, 1800),
      temperature: 0.55,
      top_p: 0.9,
    },
    stage_3_treatment: {
      enable_thinking: false,
      think_budget_ratio: 0.3,
      max_tokens: Math.max(base, 2048),
      temperature: 0.55,
      top_p: 0.9,
    },
    stage_4_drafting: {
      enable_thinking: false,
      think_budget_ratio: 0.3,
      max_tokens: base,
      temperature: 0.78,
      top_p: 0.92,
    },
    stage_5_review: {
      enable_thinking: false,
      think_budget_ratio: 0.3,
      max_tokens: Math.min(base, 2048),
      temperature: 0.15,
      top_p: 0.82,
    },
    stage_6_export: {
      enable_thinking: false,
      think_budget_ratio: 0.3,
      max_tokens: 1024,
      temperature: 0.2,
      top_p: 0.85,
    },
  };
}

function renderInitProfileDropdown(filterIds = null) {
  const sel = $("init-profile");
  if (!sel) return;
  const prev = sel.value || state.selectedProfileId || "medium";
  const source = filterIds
    ? state.profiles.filter((p) => filterIds.includes(p.id))
    : state.profiles;
  if (!source.length) return;
  sel.innerHTML = "";
  for (const p of source) {
    const opt = document.createElement("option");
    opt.value = p.id;
    opt.textContent = `${p.name} (${p.min_param_b}~${p.max_param_b}B)`;
    if (p.id === prev) opt.selected = true;
    sel.appendChild(opt);
  }
  if (![...sel.options].some((o) => o.selected) && sel.options.length > 0) {
    sel.options[0].selected = true;
  }
}

function renderProfilesList() {
  const box = $("profiles-list");
  if (!box) return;
  box.innerHTML = "";
  for (const p of state.profiles) {
    const card = document.createElement("div");
    card.className = `item-card ${
      !state.editingNewProfile && p.id === state.selectedProfileId ? "profile-item-active" : ""
    }`;
    card.style.cursor = "pointer";
    const typeLabel = p.builtin ? tr("profile_type_builtin") : tr("profile_type_custom");
    const sc = p.stage_configs || defaultStageConfigs(p.safe_output_tokens);
    const thinkCount = STAGE_KEYS.filter((k) => sc[k]?.enable_thinking).length;
    card.innerHTML = `
      <div class="row-between">
        <strong>${escapeHtml(p.name)}</strong>
        <span class="pill">${escapeHtml(typeLabel)}</span>
      </div>
      <div class="muted">${escapeHtml(p.id)} · ${p.min_param_b}~${p.max_param_b}B · Think ${thinkCount}/6</div>`;
    card.addEventListener("click", () => selectProfileForEditor(p.id));
    box.appendChild(card);
  }
}

function fillStageTable(stageConfigs) {
  const sc = stageConfigs || defaultStageConfigs(Number($("profile-safe-tokens").value) || 2200);
  STAGE_KEYS.forEach((key, idx) => {
    const num = idx + 1;
    const cfg = sc[key] || defaultStageConfigs()[key];
    $(`stage-${num}-think`).checked = Boolean(cfg.enable_thinking);
    $(`stage-${num}-ratio`).value = cfg.think_budget_ratio ?? 0.3;
    $(`stage-${num}-max-tokens`).value = cfg.max_tokens ?? 1024;
    $(`stage-${num}-temp`).value = cfg.temperature ?? 0.5;
    $(`stage-${num}-top-p`).value = cfg.top_p ?? 0.9;
  });
}

function collectStageTable() {
  const out = {};
  STAGE_KEYS.forEach((key, idx) => {
    const num = idx + 1;
    out[key] = {
      enable_thinking: $(`stage-${num}-think`).checked,
      think_budget_ratio: Number($(`stage-${num}-ratio`).value),
      max_tokens: Number($(`stage-${num}-max-tokens`).value),
      temperature: Number($(`stage-${num}-temp`).value),
      top_p: Number($(`stage-${num}-top-p`).value),
    };
  });
  return out;
}

function selectProfileForEditor(profileId) {
  const p = state.profiles.find((x) => x.id === profileId);
  if (!p) return;
  state.editingNewProfile = false;
  state.selectedProfileId = p.id;
  renderProfilesList();

  $("profile-name-input").value = p.name;
  $("profile-id-input").value = p.id;
  $("profile-id-input").readOnly = true;
  $("profile-type-input").value = p.builtin
    ? tr("profile_type_builtin")
    : tr("profile_type_custom");
  $("profile-min-b").value = p.min_param_b;
  $("profile-max-b").value = p.max_param_b;
  $("profile-safe-tokens").value = p.safe_output_tokens;
  $("profile-beat-chars").value = p.target_chars_per_beat;
  $("profile-batch-size").value = p.treatment_batch_size;
  $("profile-proof-chunk").value = p.proofread_chunk_chars;
  $("profile-rolling-tail").value = p.rolling_tail_chars;
  $("profile-tier2-window").value = p.summary_tier2_window;
  fillStageTable(p.stage_configs);

  $("btn-reset-profile").disabled = !p.builtin;
  $("btn-delete-profile").disabled = p.builtin;
}

async function loadModelProfiles() {
  try {
    state.profiles = await invoke("list_model_profiles");
    renderInitProfileDropdown(null);
    renderProfilesList();
    const initial =
      state.profiles.find((p) => p.id === state.selectedProfileId) || state.profiles[0];
    if (initial && !state.editingNewProfile) {
      selectProfileForEditor(initial.id);
    }
  } catch (err) {
    showToast(`Failed to load model profiles: ${err}`, true);
  }
}

$("btn-manage-profiles").addEventListener("click", () => {
  const id = $("init-profile").value || state.selectedProfileId;
  if (id) selectProfileForEditor(id);
  switchTab("profiles");
});

$("btn-new-profile").addEventListener("click", () => {
  state.editingNewProfile = true;
  renderProfilesList();
  $("profile-name-input").value = "";
  $("profile-id-input").value = "";
  $("profile-id-input").readOnly = false;
  $("profile-type-input").value = tr("profile_type_custom");
  $("profile-min-b").value = 20;
  $("profile-max-b").value = 35;
  $("profile-safe-tokens").value = 2200;
  $("profile-beat-chars").value = 1150;
  $("profile-batch-size").value = 5;
  $("profile-proof-chunk").value = 1300;
  $("profile-rolling-tail").value = 650;
  $("profile-tier2-window").value = 4;
  fillStageTable(defaultStageConfigs(2200));
  $("btn-reset-profile").disabled = true;
  $("btn-delete-profile").disabled = true;
  $("profile-name-input").focus();
});

$("profile-editor-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const name = $("profile-name-input").value.trim();
  const id = $("profile-id-input").value.trim();
  const existing = state.profiles.find((p) => p.id === id);

  if (state.editingNewProfile) {
    const dup = state.profiles.some(
      (p) => p.name.trim().toLowerCase() === name.toLowerCase(),
    );
    if (dup) {
      showToast(tr("toast_profile_dup_name", { name }), true);
      return;
    }
  }

  const payload = {
    id,
    name,
    builtin: state.editingNewProfile ? false : Boolean(existing?.builtin),
    min_param_b: Number($("profile-min-b").value),
    max_param_b: Number($("profile-max-b").value),
    tier: state.editingNewProfile ? "custom" : existing?.tier || "custom",
    safe_output_tokens: Number($("profile-safe-tokens").value),
    target_chars_per_beat: Number($("profile-beat-chars").value),
    treatment_batch_size: Number($("profile-batch-size").value),
    proofread_chunk_chars: Number($("profile-proof-chunk").value),
    rolling_tail_chars: Number($("profile-rolling-tail").value),
    summary_tier2_window: Number($("profile-tier2-window").value),
    stage_configs: collectStageTable(),
  };

  try {
    const saved = state.editingNewProfile
      ? await invoke("create_model_profile", { profile: payload })
      : await invoke("update_model_profile", {
          profile: payload,
          activeProjectDir: state.currentProjectDir || null,
        });
    state.editingNewProfile = false;
    state.selectedProfileId = saved.id;
    await loadModelProfiles();
    selectProfileForEditor(saved.id);
    if (state.llmVerified && state.lastProbe?.parameter_billions != null) {
      await probeLlmEnvironment(true);
    }
    showToast(tr("toast_profile_saved"));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-reset-profile").addEventListener("click", async () => {
  const id = $("profile-id-input").value.trim();
  if (!id) return;
  try {
    const restored = await invoke("reset_builtin_model_profile", { id });
    await loadModelProfiles();
    selectProfileForEditor(restored.id);
    showToast(tr("toast_profile_reset"));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-delete-profile").addEventListener("click", async () => {
  const id = $("profile-id-input").value.trim();
  if (!id) return;
  try {
    await invoke("delete_model_profile", { id });
    state.selectedProfileId = "medium";
    await loadModelProfiles();
    showToast(tr("toast_profile_deleted"));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-export-profiles").addEventListener("click", async () => {
  const format = $("profile-share-format").value;
  const scope = $("profile-share-scope").value;
  const profileId = scope === "selected" ? state.selectedProfileId : null;
  try {
    const res = await invoke("export_model_profiles", { profileId, format });
    $("profile-share-output").textContent = `${res.file_path}\n\n${res.content}`;
    if (navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(res.content).catch(() => {});
    }
    showToast(tr("toast_profile_exported", { path: res.file_path }));
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-import-profiles-file").addEventListener("click", () => {
  $("profile-import-file-input").click();
});

async function handleImportProfiles(content, formatHint = null) {
  try {
    const imported = await invoke("import_model_profiles", { content, formatHint });
    await loadModelProfiles();
    if (imported.length > 0) {
      selectProfileForEditor(imported[0].id);
    }
    showToast(tr("toast_profile_imported", { count: imported.length }));
  } catch (err) {
    showToast(`${err}`, true);
  }
}

$("profile-import-file-input").addEventListener("change", async (e) => {
  const file = e.target.files?.[0];
  if (!file) return;
  const text = await file.text();
  const ext = file.name.toLowerCase().endsWith(".json") ? "json" : "yaml";
  $("profile-import-text").value = text;
  await handleImportProfiles(text, ext);
  e.target.value = "";
});

$("btn-import-profiles-text").addEventListener("click", async () => {
  const text = $("profile-import-text").value;
  await handleImportProfiles(text, null);
});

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
    $("setting-allow-edit-model").checked = Boolean(settings.allow_edit_detected_model_info);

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
    allow_edit_detected_model_info: $("setting-allow-edit-model").checked,
  };
  try {
    const saved = await invoke("save_app_settings", { settings: payload });
    state.settings = saved;
    state.workspaceDir = saved.default_workspace_dir;
    $("workspace-dir-input").value = saved.default_workspace_dir;
    applyLanguage(saved.language);
    syncModelLockAndCreateButton();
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

function openRestartConfirmModal(newVersion) {
  $("restart-modal-desc").textContent = tr("restart_modal_prompt", {
    new_version: newVersion,
  });
  $("btn-restart-confirm").disabled = false;
  $("btn-restart-cancel").disabled = false;
  $("restart-confirm-modal").classList.remove("hidden");
  $("btn-restart-confirm").focus();
}

$("btn-restart-cancel").addEventListener("click", () => {
  $("restart-confirm-modal").classList.add("hidden");
});

$("btn-restart-confirm").addEventListener("click", async () => {
  $("btn-restart-confirm").disabled = true;
  $("btn-restart-cancel").disabled = true;
  showToast(tr("toast_restarting"));
  try {
    await invoke("restart_app");
  } catch (err) {
    $("btn-restart-confirm").disabled = false;
    $("btn-restart-cancel").disabled = false;
    showToast(`${err}`, true);
  }
});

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
    if (res.updated || res.restart_required) {
      openRestartConfirmModal(res.new_version);
    }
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
        `${tr("log_files_prefix")}: ${summary.files.join(", ")}\n\n${summary.latest_tail || ""}`;
    }
  } catch (err) {
    $("error-log-preview").textContent = `${err}`;
  }
}

$("btn-refresh-logs").addEventListener("click", refreshErrorLogs);

// -----------------------------------------------------------------------------
// Context Limit Auto-Detection, Environment Probe & Locking
// -----------------------------------------------------------------------------

async function detectContextForCurrentModel(silent = false) {
  const provider = $("init-provider").value;
  const baseUrl = $("init-base-url").value.trim();
  const model = $("init-model").value.trim();
  const fallback = Number($("init-ctx-limit").value) || 24576;
  if (!baseUrl) return;
  if (!model) {
    if (!silent) showToast(tr("err_no_loaded_model"), true);
    return;
  }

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
    if (!silent) showToast(formatLlmError(err), true);
  }
}

$("btn-detect-ctx").addEventListener("click", () => detectContextForCurrentModel(false));
$("init-model").addEventListener("change", () => {
  if (state.llmVerified && state.settings?.allow_edit_detected_model_info) {
    detectContextForCurrentModel(true);
  }
});

function invalidateLlmVerification() {
  if (state.llmVerified || state.lastProbe) {
    state.llmVerified = false;
    state.lastProbe = null;
    $("health-pill").textContent = tr("health_unchecked");
    $("health-pill").className = "pill pill-neutral";
    $("create-verify-hint").textContent = tr("create_verify_hint");
    syncModelLockAndCreateButton();
  }
}

$("init-provider").addEventListener("change", () => {
  const proto = $("init-provider").value;
  const curUrl = $("init-base-url").value.trim();
  if (proto === "ollama" && curUrl.includes(":1234")) {
    $("init-base-url").value = "http://127.0.0.1:11434";
  } else if (proto === "open_ai_compat" && curUrl.includes(":11434")) {
    $("init-base-url").value = "http://127.0.0.1:1234/v1";
  }
  invalidateLlmVerification();
});
$("init-base-url").addEventListener("input", invalidateLlmVerification);

async function probeLlmEnvironment(silent = false) {
  const provider = $("init-provider").value;
  const baseUrl = $("init-base-url").value.trim();
  const allowEdit = Boolean(state.settings?.allow_edit_detected_model_info);
  const preferredModel = allowEdit ? ($("init-model").value.trim() || null) : null;
  const userFallbackCtx = Number($("init-ctx-limit").value) || 24576;

  const pill = $("health-pill");
  pill.textContent = tr("health_checking");
  pill.className = "pill";

  try {
    const probe = await invoke("probe_llm_environment", {
      provider,
      baseUrl,
      preferredModel,
      userFallbackCtx,
      apiKey: null,
    });
    state.detectedModels = probe.models || [];
    state.llmVerified = true;
    state.lastProbe = probe;

    const dl = $("detected-models-list");
    if (dl) {
      dl.innerHTML = "";
      for (const id of probe.available_models || []) {
        const opt = document.createElement("option");
        opt.value = id;
        dl.appendChild(opt);
      }
    }

    $("init-model").value = probe.selected_model;
    $("init-ctx-limit").value = probe.context_limit;
    $("ctx-source-hint").textContent =
      probe.context_limit_source === "api_detected"
        ? tr("ctx_hint_api", { ctx: probe.context_limit })
        : tr("ctx_hint_fallback", { ctx: probe.context_limit });

    pill.textContent = tr("health_ok", { count: probe.available_models.length });
    pill.className = "pill pill-ok";
    $("create-verify-hint").textContent = tr("create_verified_hint", {
      model: probe.selected_model,
    });

    syncModelLockAndCreateButton();
    if (!silent) {
      showToast(tr("toast_llm_ok", { models: probe.available_models.join(", ") }));
    }
  } catch (err) {
    const friendly = formatLlmError(err);
    state.llmVerified = false;
    state.lastProbe = null;
    pill.textContent = tr("health_err");
    pill.className = "pill pill-err";
    $("create-verify-hint").textContent = tr("create_failed_hint", { reason: friendly });
    syncModelLockAndCreateButton();
    if (!silent) showToast(friendly, true);
  }
}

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
    pill.textContent = tr("health_ok", { count: h.available_models.length });
    pill.className = "pill pill-ok";
    showToast(tr("toast_llm_ok", { models: h.available_models.join(", ") }));
  } catch (err) {
    pill.textContent = tr("health_err");
    pill.className = "pill pill-err";
    showToast(formatLlmError(err), true);
  }
}

// -----------------------------------------------------------------------------
// Full-Auto Panel, Stage Range & Project Lifecycle
// -----------------------------------------------------------------------------

function bindStageRangeSync(startId, endId) {
  const startEl = $(startId);
  const endEl = $(endId);
  if (!startEl || !endEl) return;
  startEl.addEventListener("change", () => {
    if (Number(startEl.value) > Number(endEl.value)) {
      endEl.value = startEl.value;
    }
  });
  endEl.addEventListener("change", () => {
    if (Number(endEl.value) < Number(startEl.value)) {
      startEl.value = endEl.value;
    }
  });
}

bindStageRangeSync("modal-auto-start", "modal-auto-end");
bindStageRangeSync("resume-auto-start", "resume-auto-end");

function readAutoOptions(prefix) {
  return {
    start_stage: Number($(`${prefix}-start`).value) || 1,
    end_stage: Number($(`${prefix}-end`).value) || 6,
    include_overlap_audit: $(`${prefix}-audit`).checked,
    include_proofread: $(`${prefix}-proofread`).checked,
    export_txt: $(`${prefix}-export`).checked,
  };
}

function resetAutoPanel(headlineText = null) {
  state.skippedReviewSubsteps = { overlap: false, proofread: false };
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
      const stageLabel = formatProjectStage(state.lang, p.current_stage);
      card.innerHTML = `<strong>${escapeHtml(p.title)}</strong> <span class="muted">(${escapeHtml(p.slug)})</span><br/>
        <span class="muted">${escapeHtml(stageLabel)}${genreTag} | ${p.target_chapters}${escapeHtml(tr("unit_episodes"))} | ${escapeHtml(p.llm_model)}</span>`;
      card.style.cursor = "pointer";
      card.addEventListener("click", () => loadSnapshot(p.project_dir));
      box.appendChild(card);
    }
  } catch (err) {
    showToast(`Failed to list projects: ${err}`, true);
  }
}

async function loadSnapshot(projectDir) {
  if (!projectDir) {
    state.currentProjectDir = "";
    state.snapshot = null;
    syncProjectActionButtons();
    return;
  }
  try {
    const snap = await invoke("get_project_snapshot", { projectDir });
    state.currentProjectDir = projectDir;
    state.snapshot = snap;
    $("project-select").value = projectDir;
    syncProjectActionButtons();
    renderSnapshot(snap);
  } catch (err) {
    showToast(`${err}`, true);
  }
}

function renderSnapshot(snap) {
  const p = snap.project;
  const stageLabel = formatProjectStage(state.lang, p.current_stage);
  const epUnit = tr("unit_episodes");
  $("header-project-title").textContent = `${p.title} (${p.slug})`;
  $("header-project-meta").textContent =
    `${stageLabel} | ${p.genre || "-"} | ${p.target_chapters}${epUnit} (${p.chapter_min_chars}~${p.chapter_max_chars}) | ${p.llm_model} (ctx ${p.context_limit})`;

  const draftedCount = snap.chapters.filter((c) => c.draft_char_count > 0).length;
  const revisedCount = snap.chapters.filter((c) => c.revised_char_count > 0).length;
  $("project-overview-box").innerHTML = `
    <div class="item-card">
      <div><strong>${escapeHtml(tr("overview_stage"))}:</strong> ${escapeHtml(stageLabel)} | <strong>${escapeHtml(tr("overview_genre"))}:</strong> ${escapeHtml(p.genre || "-")} | <strong>${escapeHtml(tr("overview_pov"))}:</strong> ${escapeHtml(p.pov || "-")}</div>
      <div><strong>${escapeHtml(tr("overview_treatments"))}:</strong> ${snap.chapters.length}/${p.target_chapters} | <strong>${escapeHtml(tr("overview_drafted"))}:</strong> ${draftedCount} | <strong>${escapeHtml(tr("overview_proofread"))}:</strong> ${revisedCount}</div>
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
    const chStatus = formatChapterStatus(state.lang, ch.status);
    const opt1 = document.createElement("option");
    opt1.value = ch.chapter_number;
    opt1.textContent = `#${ch.chapter_number} - ${ch.title} [${chStatus}]`;
    draftSel.appendChild(opt1);
    proofSel.appendChild(opt1.cloneNode(true));

    const progressLine = tr("chapter_progress_line", {
      draft: ch.draft_char_count,
      revised: ch.revised_char_count,
      target: ch.target_chars,
    });
    const card = document.createElement("div");
    card.className = "item-card";
    card.innerHTML = `<strong>#${ch.chapter_number}. ${escapeHtml(ch.title)}</strong> <span class="pill">${escapeHtml(chStatus)}</span>
      <div class="muted">${escapeHtml(progressLine)}</div>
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
    const catLabel = formatPatchCategory(state.lang, p.category);
    const statLabel = formatPatchStatus(state.lang, p.status);
    div.innerHTML = `
      <div><strong>[P${p.paragraph_index}] ${escapeHtml(catLabel)}</strong>
      <span class="pill ${isRejected ? "pill-err" : "pill-ok"}">${escapeHtml(statLabel)} (${p.similarity_ratio.toFixed(2)})</span></div>
      <div class="muted">${escapeHtml(tr("patch_original_label"))}: ${escapeHtml(p.original_span)}</div>
      <div>${escapeHtml(tr("patch_revised_label"))}: ${escapeHtml(p.revised_span)}</div>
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
          showToast(tr("toast_patch_applied", { id: p.id }));
          await loadSnapshot(state.currentProjectDir);
        } catch (err) {
          showToast(`${err}`, true);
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
  const autoOpts = fullAuto ? readAutoOptions("modal-auto") : null;
  closeCreationModal();

  if (fullAuto) {
    state.fullAutoActive = true;
    resetAutoPanel(tr("auto_headline_stage1"));
    setAutoStepState("identity", "active");
    appendAutoLog(tr("auto_headline_stage1"));
    setRunning(true, `Full-Auto (${autoOpts.start_stage}→${autoOpts.end_stage})`);
  } else {
    setRunning(true, tr("badge_initializing"));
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

    showToast(tr("toast_created_project", { title: created.title, slug: created.slug }));
    await refreshProjects();
    await loadSnapshot(created.project_dir);

    if (!fullAuto) {
      switchTab("synopsis");
      return;
    }

    setAutoStepState("identity", "done");
    appendAutoLog(tr("toast_created_project", { title: created.title, slug: created.slug }));

    if (autoOpts.end_stage <= 1) {
      ["synopsis", "treatment", "drafting", "review", "export"].forEach((s) =>
        setAutoStepState(s, "skipped"),
      );
      $("full-auto-status").textContent = tr("auto_status_done");
      $("full-auto-status").className = "pill pill-ok";
      $("full-auto-headline").textContent = tr("toast_created_project", {
        title: created.title,
        slug: created.slug,
      });
      return;
    }

    await executeFullAuto(created.project_dir, autoOpts);
  } catch (err) {
    if (fullAuto) {
      setAutoStepState("identity", "error");
      $("full-auto-status").textContent = tr("auto_status_error");
      $("full-auto-status").className = "pill pill-err";
      appendAutoLog(`${err}`);
    }
    showToast(`${err}`, true);
  } finally {
    state.fullAutoActive = false;
    setRunning(false);
  }
}

async function executeFullAuto(projectDir, autoOpts) {
  $("synopsis-editor").value = "";
  $("draft-stream-view").textContent = "";
  $("thinking-log-view").textContent = "";
  $("beat-status-list").innerHTML = "";
  $("full-auto-headline").textContent = tr("auto_headline_running", {
    start: autoOpts.start_stage,
    end: autoOpts.end_stage,
  });

  try {
    const res = await invoke("run_full_auto", {
      projectDir,
      options: autoOpts,
      apiKey: null,
    });
    if (autoOpts.end_stage >= 6 && autoOpts.export_txt) {
      setAutoStepState("export", "done");
    }
    $("full-auto-status").textContent = tr("auto_status_done");
    $("full-auto-status").className = "pill pill-ok";
    $("full-auto-headline").textContent = tr("auto_headline_done", {
      title: res.title,
      drafted: res.chapters_drafted,
      proofread: res.chapters_proofread,
      exports: res.exported_paths.length,
    });
    if (res.exported_paths.length) {
      $("export-result-view").textContent = `${tr("exported_prefix")}:\n${res.exported_paths.join("\n")}`;
    }
    showToast(tr("toast_full_auto_done", { title: res.title }));
    await loadSnapshot(projectDir);
    await refreshProjects();
  } catch (err) {
    $("full-auto-status").textContent = tr("auto_status_error");
    $("full-auto-status").className = "pill pill-err";
    $("full-auto-headline").textContent = tr("auto_headline_stopped", { reason: err });
    appendAutoLog(`${err}`);
    showToast(`${err}`, true);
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

$("btn-probe-models").addEventListener("click", () => probeLlmEnvironment(false));

$("create-project-form").addEventListener("submit", (e) => {
  e.preventDefault();
  if (state.running) return;
  if (!state.llmVerified) {
    showToast(tr("toast_verify_llm_first"), true);
    return;
  }
  const input = collectCreateInput();
  state.pendingCreateInput = input;

  const titleLabel = input.title ? input.title : tr("ph_title");
  const slugLabel = input.slug ? input.slug : tr("ph_slug");
  $("modal-creation-summary").textContent =
    `${titleLabel} | ${slugLabel} | ${input.genre_name || "-"} | ${input.target_chapters}${tr("unit_episodes")} (${input.chapter_min_chars}~${input.chapter_max_chars})`;
  $("creation-mode-modal").classList.remove("hidden");
});

$("btn-mode-cancel").addEventListener("click", closeCreationModal);
$("btn-mode-manual").addEventListener("click", () => executeProjectCreation(false));
$("btn-mode-full-auto").addEventListener("click", () => executeProjectCreation(true));

$("btn-resume-full-auto").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  const autoOpts = readAutoOptions("resume-auto");
  state.fullAutoActive = true;
  resetAutoPanel(
    tr("auto_headline_resuming", {
      start: autoOpts.start_stage,
      end: autoOpts.end_stage,
    }),
  );
  setAutoStepState("identity", "done");
  appendAutoLog(
    tr("auto_headline_resuming", {
      start: autoOpts.start_stage,
      end: autoOpts.end_stage,
    }),
  );
  setRunning(true, `Full-Auto (${autoOpts.start_stage}→${autoOpts.end_stage})`);
  try {
    await executeFullAuto(state.currentProjectDir, autoOpts);
  } finally {
    state.fullAutoActive = false;
    setRunning(false);
  }
});

$("btn-run-synopsis").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  $("synopsis-editor").value = "";
  updateSynopsisCharCount();
  setRunning(true, tr("badge_synopsis"));
  try {
    await invoke("run_synopsis", { projectDir: state.currentProjectDir, apiKey: null });
    showToast(tr("toast_synopsis_generated"));
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`${err}`, true);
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
    showToast(tr("toast_synopsis_saved"));
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`${err}`, true);
  }
});

$("btn-run-treatment").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  setRunning(true, tr("badge_treatments"));
  try {
    await invoke("run_treatments", { projectDir: state.currentProjectDir, apiKey: null });
    showToast(tr("toast_treatments_generated"));
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`${err}`, true);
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
    showToast(tr("toast_yaml_imported"));
    $("yaml-import-box").classList.add("hidden");
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`${err}`, true);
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
  setRunning(
    true,
    chapterNumber
      ? tr("badge_drafting_one", { ch: chapterNumber })
      : tr("badge_drafting_all"),
  );
  try {
    await invoke("run_draft", {
      projectDir: state.currentProjectDir,
      chapterNumber,
      apiKey: null,
    });
    showToast(tr("toast_drafting_done"));
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`${err}`, true);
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
  showToast(tr("toast_cancel_sent"));
});

$("btn-run-overlap").addEventListener("click", async () => {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  setRunning(true, tr("badge_overlap"));
  try {
    const res = await invoke("run_overlap_audit", {
      projectDir: state.currentProjectDir,
      mode: $("audit-mode-select").value,
      windowSize: Number($("audit-window-input").value),
      useLlm: $("chk-audit-llm").checked,
      apiKey: null,
    });
    $("overlap-report-view").textContent = res.report_text;
    showToast(`${res.total_findings} findings / ${res.foreign_script_hits} foreign`);
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`${err}`, true);
  } finally {
    setRunning(false);
  }
});

async function triggerProofread(chapterNumber) {
  if (!state.currentProjectDir) return showToast(tr("toast_select_project"), true);
  setRunning(true, tr("badge_proofread"));
  try {
    await invoke("run_proofread", {
      projectDir: state.currentProjectDir,
      chapterNumber,
      minRetention: Number($("proof-retention-input").value),
      apiKey: null,
    });
    showToast(tr("toast_proofread_done"));
    await loadSnapshot(state.currentProjectDir);
  } catch (err) {
    showToast(`${err}`, true);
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
    $("export-result-view").textContent = `${tr("exported_prefix")}:\n${paths.join("\n")}`;
    showToast(tr("toast_export_done"));
  } catch (err) {
    showToast(`${err}`, true);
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
      appendAutoLog(tr("auto_log_stage_completed", { stage: ev.stage }));
      const step = mapStageToAutoStep(ev.stage);
      if (
        step &&
        (ev.stage === "synopsis" ||
          ev.stage === "treatment" ||
          ev.stage === "overlap_audit" ||
          ev.stage.startsWith("proofread") ||
          ev.stage === "export")
      ) {
        setAutoStepState(step, "done");
      }
      if (
        state.currentProjectDir &&
        (ev.stage === "synopsis" || ev.stage === "treatment" || ev.stage === "export")
      ) {
        loadSnapshot(state.currentProjectDir);
      }
    }
  } else if (ev.type === "stage_skipped") {
    if (state.fullAutoActive) {
      appendAutoLog(tr("auto_log_stage_skipped", { stage: ev.stage, reason: ev.reason }));
      if (ev.stage === "overlap_audit") state.skippedReviewSubsteps.overlap = true;
      if (ev.stage === "proofread") state.skippedReviewSubsteps.proofread = true;
      const step = mapStageToAutoStep(ev.stage);
      if (step === "review") {
        if (state.skippedReviewSubsteps.overlap && state.skippedReviewSubsteps.proofread) {
          setAutoStepState("review", "skipped");
        }
      } else if (step) {
        setAutoStepState(step, "skipped");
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
      appendAutoLog(`#${ev.chapter_number} (${ev.total_chars}${tr("unit_chars")})`);
      if (state.currentProjectDir) loadSnapshot(state.currentProjectDir);
    }
  } else if (ev.type === "overlap_audit_result") {
    if (state.fullAutoActive) {
      appendAutoLog(`5A (${ev.check_mode} ${ev.chapter_range}): ${ev.findings_count}`);
    }
  } else if (ev.type === "proofread_patch_evaluated") {
    if (state.fullAutoActive) {
      appendAutoLog(`#${ev.chapter_number} 5B (${ev.applied_count}, ${ev.retention_ratio.toFixed(2)})`);
    }
  } else if (ev.type === "repetition_warning") {
    const targetLabel =
      ev.chapter_number === 0
        ? tr("nav_synopsis")
        : `#${ev.chapter_number}-${ev.beat_order}`;
    showToast(`${targetLabel} retry ${ev.retry_attempt}: ${ev.reason}`, true);
    if (state.fullAutoActive) {
      appendAutoLog(`Repetition (${targetLabel}): ${ev.reason}`);
    }
  } else if (ev.type === "continuation_triggered") {
    showToast(`#${ev.chapter_number}-${ev.beat_order}: ${ev.reason}`);
  } else if (ev.type === "error") {
    if (state.fullAutoActive) {
      appendAutoLog(`[${ev.stage}] ${ev.message}`);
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
  await loadModelProfiles();
  await loadGenres();
  await refreshProjects();
  syncProjectActionButtons();
  syncModelLockAndCreateButton();
}

initApp();
