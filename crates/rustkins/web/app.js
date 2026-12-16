"use strict";

(() => {
  const DEFAULT_YAML = `stages:
  - name: Build
    steps:
      - sh: echo "Building $RUSTKINS_JOB build $RUSTKINS_BUILD_NUMBER"
  - name: Test
    steps:
      - sh: echo "All checks passed"
`;

  const REFRESH_MS = 1500;

  const state = {
    jobs: [],
    buildsByJob: new Map(),
    selectedJob: null,
    jobDetail: null,
    builds: [],
    selectedBuild: null,
    logText: "",
    logLoadedKey: null,
    jobSignature: "",
    sidebarSignature: "",
    ticking: false,
    pendingDelete: null,
    initialSelectionPending: true,
  };

  let view = null;
  let toastTimer = null;

  const els = {
    jobList: document.getElementById("job-list"),
    jobListEmpty: document.getElementById("job-list-empty"),
    newJobBtn: document.getElementById("new-job-btn"),
    main: document.getElementById("main"),
    version: document.getElementById("version"),
    health: document.getElementById("health"),
    healthText: document.getElementById("health-text"),
    jobDialog: document.getElementById("job-dialog"),
    jobForm: document.getElementById("job-form"),
    jobName: document.getElementById("job-name"),
    jobYaml: document.getElementById("job-yaml"),
    jobFormError: document.getElementById("job-form-error"),
    jobSubmit: document.getElementById("job-submit"),
    confirmDialog: document.getElementById("confirm-dialog"),
    confirmMessage: document.getElementById("confirm-message"),
    confirmDelete: document.getElementById("confirm-delete"),
    toast: document.getElementById("toast"),
  };

  // ---------- Helpers ----------

  function el(tag, props = {}, ...children) {
    const node = document.createElement(tag);
    for (const [key, value] of Object.entries(props)) {
      if (value === null || value === undefined || value === false) continue;
      if (key === "class") node.className = value;
      else if (key.startsWith("on") && typeof value === "function") {
        node.addEventListener(key.slice(2).toLowerCase(), value);
      } else if (value === true) {
        node.setAttribute(key, "");
      } else {
        node.setAttribute(key, String(value));
      }
    }
    for (const child of children.flat()) {
      if (child === null || child === undefined || child === false) continue;
      node.append(child.nodeType ? child : document.createTextNode(String(child)));
    }
    return node;
  }

  async function api(path, options = {}) {
    const { headers, ...rest } = options;
    const response = await fetch(path, {
      ...rest,
      headers: { accept: "application/json", ...(headers || {}) },
    });
    if (!response.ok) {
      let message = `${response.status} ${response.statusText}`;
      try {
        const data = await response.json();
        if (data && typeof data.error === "string" && data.error) message = data.error;
      } catch (_) {
        // The body is not JSON; keep the status text.
      }
      const error = new Error(message);
      error.status = response.status;
      throw error;
    }
    if (response.status === 204) return null;
    const type = response.headers.get("content-type") || "";
    if (type.includes("application/json")) return response.json();
    return response.text();
  }

  function statusLabel(status) {
    return { queued: "Queued", running: "Running", success: "Success", failed: "Failed" }[status] || status;
  }

  function statusPill(status) {
    return el("span", { class: `status status-${status}` }, statusLabel(status));
  }

  function formatTime(iso) {
    if (!iso) return "—";
    const date = new Date(iso);
    if (Number.isNaN(date.getTime())) return "—";
    return date.toLocaleString(undefined, {
      month: "short",
      day: "numeric",
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    });
  }

  function formatDuration(ms) {
    if (ms === null || ms === undefined) return "—";
    if (ms < 1000) return `${ms} ms`;
    const seconds = ms / 1000;
    if (seconds < 60) return `${seconds.toFixed(seconds < 10 ? 2 : 1)} s`;
    const minutes = Math.floor(seconds / 60);
    return `${minutes}m ${Math.round(seconds % 60)}s`;
  }

  function setHealth(ok, detail) {
    els.health.dataset.state = ok ? "ok" : "down";
    els.healthText.textContent = ok ? "API online" : "API offline";
    els.health.title = ok ? "The Rustkins API is reachable" : detail || "The Rustkins API is not reachable";
  }

  function showToast(message, kind = "info") {
    els.toast.textContent = message;
    els.toast.dataset.kind = kind;
    els.toast.hidden = false;
    window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(() => {
      els.toast.hidden = true;
    }, kind === "error" ? 6000 : 3000);
  }

  function showFormError(message) {
    if (!message) {
      els.jobFormError.hidden = true;
      els.jobFormError.textContent = "";
      return;
    }
    els.jobFormError.textContent = message;
    els.jobFormError.hidden = false;
  }

  function isActiveBuild(build) {
    return build.status === "queued" || build.status === "running";
  }

  // ---------- Sidebar ----------

  function renderSidebar() {
    const signature = JSON.stringify([
      state.selectedJob,
      state.jobs.map((job) => {
        const builds = state.buildsByJob.get(job.name) || [];
        const last = builds[builds.length - 1];
        return [job.name, job.description || null, job.stages, job.steps, last ? [last.number, last.status] : null];
      }),
    ]);
    if (signature === state.sidebarSignature) return;
    state.sidebarSignature = signature;

    els.jobList.replaceChildren();
    els.jobListEmpty.hidden = state.jobs.length > 0;

    for (const job of state.jobs) {
      const builds = state.buildsByJob.get(job.name) || [];
      const last = builds[builds.length - 1];
      const meta = last
        ? `#${last.number} · ${statusLabel(last.status)}`
        : `${job.stages} stage${job.stages === 1 ? "" : "s"} · ${job.steps} step${job.steps === 1 ? "" : "s"}`;
      els.jobList.append(
        el("li", {},
          el("button", {
            type: "button",
            class: `job-item${job.name === state.selectedJob ? " is-selected" : ""}`,
            title: job.description || job.name,
            "aria-current": job.name === state.selectedJob ? "page" : null,
            onclick: () => selectJob(job.name),
          },
            el("span", { class: `dot ${last ? `dot-${last.status}` : "dot-none"}`, "aria-hidden": "true" }),
            el("span", { class: "job-item-text" },
              el("span", { class: "job-item-name" }, job.name),
              el("span", { class: "job-item-meta" }, meta),
            ),
          ),
        ),
      );
    }
  }

  // ---------- Data loading ----------

  function parseHash() {
    const match = /^#\/job\/(.+)$/.exec(window.location.hash);
    if (!match) return null;
    try {
      return decodeURIComponent(match[1]);
    } catch (_) {
      return null;
    }
  }

  async function refreshJobs() {
    const jobs = await api("/api/jobs");
    const entries = await Promise.all(
      jobs.map(async (job) => {
        try {
          const builds = await api(`/api/jobs/${encodeURIComponent(job.name)}/builds`);
          return [job.name, builds];
        } catch (_) {
          return [job.name, state.buildsByJob.get(job.name) || []];
        }
      }),
    );
    state.jobs = jobs;
    state.buildsByJob = new Map(entries);
    if (state.selectedJob && !jobs.some((job) => job.name === state.selectedJob)) {
      clearSelection();
    }
    renderSidebar();
  }

  function setSelectedBuilds(builds) {
    const previousNumber = state.selectedBuild ? state.selectedBuild.number : null;
    state.builds = builds;
    let next = null;
    if (builds.length) {
      const keep = previousNumber !== null ? builds.find((build) => build.number === previousNumber) : null;
      next = keep || builds[builds.length - 1];
    }
    const nextNumber = next ? next.number : null;
    if (previousNumber !== nextNumber) {
      state.logText = "";
      state.logLoadedKey = null;
    }
    state.selectedBuild = next;
  }

  async function loadSelectedJob(name) {
    const encoded = encodeURIComponent(name);
    const [job, builds] = await Promise.all([
      api(`/api/jobs/${encoded}`),
      api(`/api/jobs/${encoded}/builds`),
    ]);
    if (state.selectedJob !== name) return;
    state.jobDetail = job;
    state.buildsByJob.set(name, builds);
    setSelectedBuilds(builds);
    renderSidebar();
    renderJobView();
    await refreshLog();
  }

  async function tick() {
    if (state.ticking) return;
    state.ticking = true;
    try {
      await refreshJobs();
      if (state.initialSelectionPending) {
        state.initialSelectionPending = false;
        const fromHash = parseHash();
        const initial = fromHash || (state.jobs.length ? state.jobs[0].name : null);
        if (initial) await selectJob(initial, { updateHash: !fromHash });
      }
      if (state.selectedJob && !state.jobDetail) {
        try {
          await loadSelectedJob(state.selectedJob);
        } catch (error) {
          if (error.status === 404) {
            const name = state.selectedJob;
            clearSelection();
            showToast(`Job “${name}” was not found`, "error");
            await refreshJobs().catch(() => {});
          } else {
            throw error;
          }
        }
      }
      if (state.selectedJob && state.jobDetail) {
        setSelectedBuilds(state.buildsByJob.get(state.selectedJob) || []);
        renderJobView();
        await refreshLog();
      } else {
        renderMain();
      }
      setHealth(true);
    } catch (error) {
      setHealth(false, error.message);
      if (!els.main.hasChildNodes()) renderMain();
    } finally {
      state.ticking = false;
    }
  }

  async function selectJob(name, { updateHash = true } = {}) {
    if (updateHash) {
      const target = `#/job/${encodeURIComponent(name)}`;
      if (window.location.hash !== target) {
        window.history.replaceState(null, "", target);
      }
    }
    state.selectedJob = name;
    state.jobDetail = null;
    state.builds = [];
    state.selectedBuild = null;
    state.logText = "";
    state.logLoadedKey = null;
    state.jobSignature = "";
    view = null;
    renderSidebar();
    renderMain();

    try {
      await loadSelectedJob(name);
    } catch (error) {
      if (state.selectedJob !== name) return;
      if (error.status === 404) {
        clearSelection();
        showToast(`Job “${name}” was not found`, "error");
        await refreshJobs().catch(() => {});
      } else {
        showToast(error.message, "error");
        renderMain();
      }
    }
  }

  function clearSelection() {
    state.selectedJob = null;
    state.jobDetail = null;
    state.builds = [];
    state.selectedBuild = null;
    state.logText = "";
    state.logLoadedKey = null;
    state.jobSignature = "";
    view = null;
    if (parseHash()) {
      window.history.replaceState(null, "", window.location.pathname + window.location.search);
    }
    renderMain();
  }

  // ---------- Main area ----------

  function renderMain() {
    if (!state.selectedJob) {
      view = null;
      renderEmptyState();
      return;
    }
    if (!state.jobDetail) {
      view = null;
      delete els.main.dataset.signature;
      els.main.replaceChildren(
        el("div", { class: "empty-state" }, el("p", {}, `Loading job “${state.selectedJob}”…`)),
      );
      return;
    }
    renderJobView();
  }

  function renderEmptyState() {
    const hasJobs = state.jobs.length > 0;
    const signature = `empty:${state.jobs.length}:${hasJobs}`;
    if (els.main.dataset.signature === signature) return;
    els.main.dataset.signature = signature;
    els.main.replaceChildren(
      el("div", { class: "empty-state" },
        el("div", { class: "empty-bars", "aria-hidden": "true" }, el("span"), el("span"), el("span")),
        el("h2", {}, hasJobs ? "Select a job" : "No jobs yet"),
        el("p", {}, hasJobs
          ? "Choose a job from the list to see its builds and console output."
          : "Create your first pipeline job to start running builds."),
        el("button", { type: "button", class: "btn btn-primary", onclick: openJobDialog }, "New job"),
      ),
    );
  }

  function createJobView(job) {
    const headerSlot = el("header", { class: "job-head" });
    const buildsSlot = el("section", { class: "card builds-card" });
    const pipelineSlot = el("section", { class: "card pipeline-card" });
    const logTitle = el("h3", { class: "console-title" }, "Console output");
    const liveBadge = el("span", { class: "live-badge", hidden: true });
    const logMeta = el("span", { class: "console-meta" });
    const logError = el("p", { class: "log-error", hidden: true });
    const logPre = el("pre", { class: "log-output is-empty", tabindex: "0", "aria-label": "Console output" });
    logPre.textContent = state.logText || "No console output yet.";
    const consoleCard = el("section", { class: "console-card" },
      el("header", { class: "console-head" }, logTitle, liveBadge, logMeta),
      logError,
      logPre,
    );
    delete els.main.dataset.signature;
    els.main.replaceChildren(
      el("div", { class: "job-view" }, headerSlot, buildsSlot, pipelineSlot, consoleCard),
    );
    view = {
      jobName: job.name,
      headerSlot,
      buildsSlot,
      pipelineSlot,
      logTitle,
      liveBadge,
      logMeta,
      logError,
      logPre,
      logKey: null,
    };
    state.jobSignature = "";
  }

  function renderJobView() {
    if (!state.selectedJob || !state.jobDetail) {
      renderMain();
      return;
    }
    const job = state.jobDetail;
    if (!view || view.jobName !== job.name) createJobView(job);
    updateJobView(job);
    renderLog();
  }

  function updateJobView(job) {
    const signature = JSON.stringify({
      name: job.name,
      description: job.description || null,
      pipeline: job.pipeline,
      builds: state.builds,
      selected: state.selectedBuild ? state.selectedBuild.number : null,
    });
    if (signature === state.jobSignature) return;
    state.jobSignature = signature;

    const stageCount = job.pipeline.stages.length;
    const stepCount = job.pipeline.stages.reduce((count, stage) => count + stage.steps.length, 0);
    const busy = state.builds.some(isActiveBuild);

    view.headerSlot.replaceChildren(
      el("div", { class: "job-head-main" },
        el("div", { class: "job-title-row" },
          el("h2", { class: "job-title" }, job.name),
          busy ? el("span", { class: "busy-note" }, "build in progress") : null,
        ),
        job.description ? el("p", { class: "job-desc" }, job.description) : null,
        el("div", { class: "job-facts" },
          el("span", { class: "fact" }, el("strong", {}, String(stageCount)), ` stage${stageCount === 1 ? "" : "s"}`),
          el("span", { class: "fact" }, el("strong", {}, String(stepCount)), ` step${stepCount === 1 ? "" : "s"}`),
          el("span", { class: "fact" }, el("strong", {}, String(state.builds.length)), ` build${state.builds.length === 1 ? "" : "s"}`),
        ),
      ),
      el("div", { class: "job-actions" },
        el("button", { type: "button", class: "btn btn-primary", onclick: () => triggerBuild(job.name) }, "Build now"),
        el("button", { type: "button", class: "btn btn-danger", onclick: () => askDeleteJob(job.name) }, "Delete"),
      ),
    );

    const rows = [...state.builds].reverse().map(buildRow);
    view.buildsSlot.replaceChildren(
      el("header", { class: "card-head" },
        el("h3", {}, "Builds"),
        el("span", { class: "card-hint" }, state.builds.length ? "Select a build to read its log" : ""),
      ),
      state.builds.length
        ? el("div", { class: "table-wrap" },
            el("table", { class: "builds-table" },
              el("thead", {},
                el("tr", {},
                  el("th", {}, "Build"),
                  el("th", {}, "Status"),
                  el("th", {}, "Started"),
                  el("th", {}, "Duration"),
                  el("th", {}, el("span", { class: "sr-only" }, "Actions")),
                ),
              ),
              el("tbody", {}, rows),
            ),
          )
        : el("p", { class: "card-empty" }, "No builds yet. Select “Build now” to queue the first build."),
    );

    view.pipelineSlot.replaceChildren(
      el("header", { class: "card-head" }, el("h3", {}, "Pipeline")),
      el("div", { class: "stage-list" },
        job.pipeline.stages.map((stage, stageIndex) =>
          el("article", { class: "stage" },
            el("h4", { class: "stage-name" },
              el("span", { class: "stage-index" }, String(stageIndex + 1).padStart(2, "0")),
              stage.name,
            ),
            el("ol", { class: "step-list" },
              stage.steps.map((step) =>
                el("li", { class: "step" },
                  el("div", { class: "step-label" }, step.name || "Shell step"),
                  el("code", { class: "step-cmd" }, step.sh),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }

  function buildRow(build) {
    const isSelected = state.selectedBuild !== null && state.selectedBuild.number === build.number;
    return el("tr", { class: isSelected ? "is-selected" : "" },
      el("td", {}, el("span", { class: "build-number" }, `#${build.number}`)),
      el("td", {},
        statusPill(build.status),
        build.error ? el("div", { class: "build-error", title: build.error }, build.error) : null,
      ),
      el("td", { class: "mono muted" }, build.started_at ? formatTime(build.started_at) : "Waiting"),
      el("td", { class: "mono muted" }, formatDuration(build.duration_ms)),
      el("td", { class: "cell-actions" },
        el("button", {
          type: "button",
          class: "btn btn-small btn-ghost",
          "aria-pressed": isSelected ? "true" : "false",
          onclick: () => selectBuild(build.number),
        }, isSelected ? "Viewing" : "View log"),
      ),
    );
  }

  async function selectBuild(number) {
    const build = state.builds.find((item) => item.number === number);
    if (!build) return;
    if (state.selectedBuild && state.selectedBuild.number === number) return;
    state.selectedBuild = build;
    state.logText = "";
    state.logLoadedKey = null;
    state.jobSignature = "";
    renderJobView();
    await refreshLog();
  }

  // ---------- Console log ----------

  function renderLog() {
    if (!view) return;
    const build = state.selectedBuild;
    if (!build) {
      view.logTitle.textContent = "Console output";
      view.liveBadge.hidden = true;
      view.logMeta.textContent = "";
      view.logError.hidden = true;
      view.logError.textContent = "";
      view.logPre.classList.add("is-empty");
      view.logPre.textContent = "No build selected.";
      view.logKey = null;
      return;
    }

    const active = isActiveBuild(build);
    view.logTitle.textContent = `Console output — #${build.number}`;
    view.liveBadge.hidden = !active;
    view.liveBadge.dataset.status = build.status;
    view.liveBadge.textContent = build.status === "queued" ? "Queued" : "Live";
    view.logMeta.textContent = active ? "Updates automatically" : `Finished · ${statusLabel(build.status)}`;

    if (build.error) {
      view.logError.hidden = false;
      view.logError.textContent = build.error;
    } else {
      view.logError.hidden = true;
      view.logError.textContent = "";
    }

    const pre = view.logPre;
    const key = `${build.job}#${build.number}`;
    const keyChanged = view.logKey !== key;
    const nearBottom = pre.scrollHeight - pre.scrollTop - pre.clientHeight < 48;
    let text = state.logText;
    if (!text) {
      if (build.status === "queued") text = "Waiting in the build queue…";
      else if (build.status === "running") text = "Waiting for console output…";
      else text = "No console output.";
    }
    if (pre.textContent !== text) pre.textContent = text;
    pre.classList.toggle("is-empty", !state.logText);

    if (keyChanged) {
      view.logKey = key;
      pre.scrollTop = pre.scrollHeight;
    } else if (nearBottom) {
      pre.scrollTop = pre.scrollHeight;
    }
  }

  async function refreshLog() {
    const name = state.selectedJob;
    const build = state.selectedBuild;
    if (!name || !build) {
      renderLog();
      return;
    }
    const key = `${name}#${build.number}`;
    const finished = !isActiveBuild(build);
    if (finished && state.logLoadedKey === key) {
      renderLog();
      return;
    }

    let text;
    try {
      const response = await fetch(`/api/jobs/${encodeURIComponent(name)}/builds/${build.number}/log`, {
        headers: { accept: "text/plain" },
      });
      if (response.status === 404) {
        text = "";
      } else if (!response.ok) {
        return;
      } else {
        text = await response.text();
      }
    } catch (_) {
      return;
    }
    if (state.selectedJob !== name || !state.selectedBuild || state.selectedBuild.number !== build.number) return;
    state.logText = text;
    if (finished) state.logLoadedKey = key;
    renderLog();
  }

  // ---------- Actions ----------

  async function triggerBuild(name) {
    try {
      const build = await api(`/api/jobs/${encodeURIComponent(name)}/builds`, { method: "POST" });
      showToast(`Build #${build.number} queued`);
      if (state.selectedJob !== name) {
        await selectJob(name);
        return;
      }
      state.selectedBuild = build;
      state.logText = "";
      state.logLoadedKey = null;
      state.jobSignature = "";
      await tick();
    } catch (error) {
      showToast(error.message, "error");
    }
  }

  function openJobDialog() {
    els.jobForm.reset();
    els.jobName.value = "";
    els.jobYaml.value = DEFAULT_YAML;
    showFormError("");
    els.jobDialog.showModal();
    window.setTimeout(() => els.jobName.focus(), 0);
  }

  async function submitJobForm(event) {
    event.preventDefault();
    const name = els.jobName.value.trim();
    const yaml = els.jobYaml.value;
    if (!name) {
      showFormError("Enter a job name.");
      return;
    }
    if (!yaml.trim()) {
      showFormError("Enter a pipeline in YAML.");
      return;
    }
    showFormError("");
    els.jobSubmit.disabled = true;
    els.jobSubmit.textContent = "Creating…";
    try {
      const job = await api(`/api/jobs/yaml?name=${encodeURIComponent(name)}`, {
        method: "POST",
        headers: { "content-type": "application/yaml" },
        body: yaml,
      });
      els.jobDialog.close();
      showToast(`Job “${job.name}” created`);
      await refreshJobs();
      await selectJob(job.name);
    } catch (error) {
      showFormError(error.message);
    } finally {
      els.jobSubmit.disabled = false;
      els.jobSubmit.textContent = "Create job";
    }
  }

  function askDeleteJob(name) {
    state.pendingDelete = name;
    els.confirmMessage.textContent = `Delete “${name}” and all of its builds, logs and workspaces? This cannot be undone.`;
    els.confirmDelete.disabled = false;
    els.confirmDelete.textContent = "Delete job";
    els.confirmDialog.showModal();
  }

  async function confirmDeleteJob() {
    const name = state.pendingDelete;
    if (!name) return;
    els.confirmDelete.disabled = true;
    els.confirmDelete.textContent = "Deleting…";
    try {
      await api(`/api/jobs/${encodeURIComponent(name)}`, { method: "DELETE" });
      els.confirmDialog.close();
      showToast(`Job “${name}” deleted`);
      if (state.selectedJob === name) clearSelection();
      state.buildsByJob.delete(name);
      await refreshJobs();
    } catch (error) {
      els.confirmDialog.close();
      showToast(error.message, "error");
    } finally {
      state.pendingDelete = null;
      els.confirmDelete.disabled = false;
      els.confirmDelete.textContent = "Delete job";
    }
  }

  // ---------- Wiring ----------

  function wireDialogs() {
    for (const dialog of [els.jobDialog, els.confirmDialog]) {
      for (const button of dialog.querySelectorAll("[data-close-dialog]")) {
        button.addEventListener("click", () => dialog.close());
      }
      dialog.addEventListener("click", (event) => {
        if (event.target === dialog) dialog.close();
      });
    }
    els.jobForm.addEventListener("submit", submitJobForm);
    els.confirmDelete.addEventListener("click", confirmDeleteJob);
    els.newJobBtn.addEventListener("click", openJobDialog);
    window.addEventListener("hashchange", onHashChange);
  }

  function onHashChange() {
    const name = parseHash();
    if (name) {
      if (name !== state.selectedJob) selectJob(name, { updateHash: false });
    } else if (state.selectedJob) {
      clearSelection();
      renderSidebar();
    }
  }

  async function init() {
    wireDialogs();
    try {
      const version = await api("/api/version");
      els.version.textContent = `v${version.version}`;
    } catch (_) {
      // The health indicator reports the outage.
    }
    await tick();
    window.setInterval(tick, REFRESH_MS);
  }

  init();
})();
