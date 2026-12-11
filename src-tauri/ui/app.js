// Ollama Monitor — front end. No framework: events from the Rust core re-render the views.
// Data arrives as a `snapshot` event (2 Hz) holding everything the dashboard needs;
// history and settings are fetched on demand via commands.

const TAU = window.__TAURI__;
const invoke = TAU.core.invoke;
const listen = TAU.event.listen;

const $ = (sel) => document.querySelector(sel);

let current = null;          // latest Snapshot
let activeView = "dashboard";
let historyRange = "24h";
let historyData = null;
let sessionsData = null;
let lastHistoryKey = "";

// ---------- formatting ----------

const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

function fmtBytes(b) {
  if (b == null) return "—";
  const f = b;
  if (f >= 1e9) return (f / 1e9).toFixed(1) + " GB";
  if (f >= 1e6) return (f / 1e6).toFixed(0) + " MB";
  if (f >= 1e3) return (f / 1e3).toFixed(0) + " KB";
  return f + " B";
}

function fmtTok(n) {
  if (n >= 1e9) return (n / 1e9).toFixed(2) + "G";
  if (n >= 1e6) return (n / 1e6).toFixed(2) + "M";
  if (n >= 1e3) return (n / 1e3).toFixed(1) + "k";
  return String(n);
}

function fmtMoney(usd) {
  if (!isFinite(usd)) return "—";
  if (usd >= 1000) return "$" + usd.toFixed(0);
  if (usd >= 100) return "$" + usd.toFixed(2);
  return "$" + usd.toFixed(4);
}

function fmtTime(iso) {
  const d = new Date(iso);
  return d.toLocaleTimeString([], { hour12: false });
}

function fmtAgo(iso, nowIso) {
  const secs = (new Date(nowIso) - new Date(iso)) / 1000;
  if (secs < 0) return "now";
  if (secs < 60) return Math.max(0, Math.floor(secs)) + "s ago";
  if (secs < 3600) return Math.floor(secs / 60) + "m ago";
  if (secs < 86400) return Math.floor(secs / 3600) + "h " + Math.floor((secs % 3600) / 60) + "m ago";
  return Math.floor(secs / 86400) + "d ago";
}

function fmtIn(iso, nowIso) {
  const secs = (new Date(iso) - new Date(nowIso)) / 1000;
  if (secs <= 0) return "now";
  if (secs < 60) return Math.floor(secs) + "s";
  if (secs < 3600) return Math.floor(secs / 60) + "m";
  if (secs < 86400) return Math.floor(secs / 3600) + "h " + Math.floor((secs % 3600) / 60) + "m";
  return Math.floor(secs / 86400) + "d";
}

function fmtUptime(startedIso, nowIso) {
  const s = (new Date(nowIso) - new Date(startedIso)) / 1000;
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60);
  return h > 0 ? `${h}h ${m}m` : `${m}m`;
}

function fmtTps(v) { return v > 0 ? v.toFixed(1) : "—"; }
function fmtTtft(v) { return v > 0 ? (v < 1 ? Math.round(v * 1000) + "ms" : v.toFixed(2) + "s") : "—"; }

// ---------- rendering ----------

function render() {
  if (!current) return;
  renderHeader();
  if (activeView === "dashboard") renderDashboard();
  if (activeView === "models") renderModels();
  if (activeView === "history") renderHistoryView();
}

function renderHeader() {
  const s = current;
  const chip = $("#header-status");
  chip.className = "chip " + (s.serverStatus === "reachable" ? "ok" : s.serverStatus === "unreachable" ? "bad" : "warn");
  chip.textContent = s.serverStatus === "reachable"
    ? `● ollama v${s.version ?? "?"}`
    : s.serverStatus === "unreachable" ? "● unreachable" : "● unknown";

  let info = `proxy ${s.proxyListen} · up ${fmtUptime(s.sessionStartedAt, s.now)}`;
  info += ` · lifetime ${fmtTok(s.lifetime.totalRequests)} req / ${fmtTok(s.lifetime.totalPromptTokens + s.lifetime.totalGenTokens)} tok`;
  $("#header-info").textContent = info;
  chip.title = s.serverError ? `error: ${s.serverError}` : `${s.baseUrl}`;
  $("#header-clock").textContent = new Date(s.now).toLocaleString([], { hour12: false });

  const paused = $("#paused-chip");
  paused.classList.toggle("hidden", !s.paused);
  $("#pause-btn").textContent = s.paused ? "Resume" : "Pause";
}

function renderDashboard() {
  const s = current;
  renderFeed(s);
  renderRolling(s);
  renderCost(s);
  renderHardware(s);
  renderPerModel(s);
}

function renderFeed(s) {
  const body = $("#feed-body");
  const active = s.active ?? [];
  const parts = [];
  if (active.length) parts.push(`${s.feed.length} rows · ${active.length} in flight`);
  else if (s.feed.length) parts.push(`${s.feed.length} rows`);
  $("#feed-count").textContent = parts.join("");

  if (!s.feed.length && !active.length) {
    body.innerHTML = `<tr><td colspan="8" class="muted">No requests yet — point a client at ${esc(s.proxyListen)}</td></tr>`;
    return;
  }

  // Rows for requests still running, above the completed ones. Tokens are a streamed-chunk
  // count while in flight; live tok/s is measured from the first byte, so it excludes the
  // prefill the way a completed record's does.
  const live = active.map((r) => {
    const ttft = r.firstByteSec == null ? "…" : fmtTtft(r.firstByteSec);
    const decodeSecs = r.firstByteSec == null ? 0 : r.elapsedSec - r.firstByteSec;
    const tps = decodeSecs > 0.2 && r.genTokens > 1 ? `<span class="approx">~</span>${fmtTps(r.genTokens / decodeSecs)}` : "—";
    return `<tr class="active-row" title="${esc(r.path)} — still streaming">
      <td class="mono">${fmtTime(r.startedAt)}</td>
      <td title="${esc(r.modelId ?? "")}">${esc(r.modelId ?? "?")}</td>
      <td class="num">—</td>
      <td class="num"><span class="approx">~</span>${fmtTok(r.genTokens)}</td>
      <td class="num">${tps}</td>
      <td class="num">${ttft}</td>
      <td class="num">${r.elapsedSec.toFixed(1)}s<span class="approx">…</span></td>
      <td class="streaming"><span class="dot"></span>streaming</td>
    </tr>`;
  });

  const rows = s.feed.map((r) => {
    if (r.kind === "failed") {
      return `<tr class="failed-row" title="${esc(r.path ?? "")}">
        <td class="mono">${fmtTime(r.at)}</td>
        <td>${esc(r.modelId ?? "?")}</td>
        <td class="num">—</td><td class="num">—</td><td class="num">—</td><td class="num">—</td><td class="num">—</td>
        <td>${esc(r.stopReason)}</td>
      </tr>`;
    }
    const approx = r.approx ? `<span class="approx" title="estimated: the stream ended without a usage chunk">~</span>` : "";
    return `<tr>
      <td class="mono">${fmtTime(r.at)}</td>
      <td title="${esc(r.modelId)}">${esc(r.modelId)}</td>
      <td class="num">${fmtTok(r.promptTokens)}</td>
      <td class="num">${approx}${fmtTok(r.genTokens)}</td>
      <td class="num">${r.approx ? "~" : ""}${fmtTps(r.tokensPerSec)}</td>
      <td class="num">${fmtTtft(r.ttftSec)}</td>
      <td class="num">${r.totalTimeSec.toFixed(2)}s</td>
      <td>${esc(r.stopReason)}</td>
    </tr>`;
  }).join("");
  body.innerHTML = live.join("") + rows;
}
function renderRolling(s) {
  const w = s.windows;
  const rows = [
    ["requests", (x) => String(x.requestCount)],
    ["prompt tok", (x) => fmtTok(x.promptTokens)],
    ["gen tok", (x) => fmtTok(x.genTokens)],
    ["mean tok/s", (x) => fmtTps(x.meanTps)],
    ["p95 tok/s", (x) => fmtTps(x.p95Tps)],
    ["mean TTFT", (x) => fmtTtft(x.meanTtftSec)],
  ];
  const cols = [w.oneMinute, w.fiveMinute, w.fifteenMinute, w.session];
  $("#rolling-body").innerHTML = rows.map(([label, get]) =>
    `<tr><td class="muted">${label}</td>${cols.map((c) => `<td class="num">${get(c)}</td>`).join("")}</tr>`
  ).join("");
}

function renderCost(s) {
  const body = $("#cost-body");
  body.innerHTML = s.cost.map((c) =>
    `<tr><td>${esc(c.model)}</td><td class="num">${fmtMoney(c.inputUsd)}</td><td class="num">${fmtMoney(c.outputUsd)}</td><td class="num">${fmtMoney(c.totalUsd)}</td></tr>`
  ).join("");
  const w = s.windows.session;
  $("#cost-basis").textContent = `(prompt=${w.promptTokens} tok / gen=${w.genTokens} tok)`;
}

function renderHardware(s) {
  const h = s.hardware;
  const bar = (pct, blue) => `<div class="bar"><div class="${blue ? "blue" : ""}" style="width:${Math.min(100, Math.max(0, pct))}%"></div></div>`;
  const rows = [
    ["system cpu", `${h.systemCpuPercent.toFixed(1)}%`, bar(h.systemCpuPercent)],
    ["memory", `${fmtBytes(h.systemMemUsedBytes)}/${fmtBytes(h.systemMemTotalBytes)}`,
      bar((h.systemMemUsedBytes / Math.max(1, h.systemMemTotalBytes)) * 100, true)],
    ["ollama procs", `${h.ollamaProcessCount} · cpu ${h.ollamaCpuPercent.toFixed(1)}% · ${fmtBytes(h.ollamaRssBytes)}`, null],
    ["gpu", h.gpuUtilPct != null ? `${h.gpuUtilPct.toFixed(1)}%` : "n/a", h.gpuUtilPct != null ? bar(h.gpuUtilPct) : null],
    ["gpu memory", h.gpuMemUsedBytes != null ? fmtBytes(h.gpuMemUsedBytes) : "n/a", null],
  ];
  if (h.gpuPowerW != null) rows.push(["gpu power", `${h.gpuPowerW.toFixed(1)} W`, null]);
  if (h.cpuPowerW != null) rows.push(["cpu power", `${h.cpuPowerW.toFixed(1)} W`, null]);
  if (h.sysPowerW != null) rows.push(["chip power", `${h.sysPowerW.toFixed(1)} W`, null]);
  if (h.gpuTempC != null || h.cpuTempC != null) {
    const parts = [];
    if (h.cpuTempC != null) parts.push(`cpu ${Math.round(h.cpuTempC)}\u00b0C`);
    if (h.gpuTempC != null) parts.push(`gpu ${Math.round(h.gpuTempC)}\u00b0C`);
    rows.push(["temps", parts.join(" \u00b7 "), null]);
  }
  rows.push(["neural engine", h.anePowerMw != null ? `${Math.round(h.anePowerMw)} mW` : "n/a", null]);
  $("#hw-gpu-name").textContent = h.gpuName ?? "";
  $("#hardware-body").innerHTML = rows.map(([label, value, barHtml]) =>
    `<div class="hw-row"><span class="hw-label">${label}</span>${barHtml ?? ""}<span class="hw-value mono">${value}</span></div>`
  ).join("");
}

function renderPerModel(s) {
  const body = $("#per-model-body");
  if (!s.perModel.length) {
    body.innerHTML = `<tr><td colspan="7" class="muted">No requests in this session yet.</td></tr>`;
    return;
  }
  body.innerHTML = s.perModel.map((m) =>
    `<tr><td>${esc(m.modelId)}</td><td class="num">${m.requestCount}</td><td class="num">${fmtTok(m.promptTokens)}</td><td class="num">${fmtTok(m.genTokens)}</td><td class="num">${fmtTps(m.meanTps)}</td><td class="num">${fmtTps(m.p95Tps)}</td><td class="num">${fmtTtft(m.meanTtftSec)}</td></tr>`
  ).join("");
}

function renderModels() {
  if (!current) return;
  const filter = ($("#models-filter").value || "").toLowerCase();
  const models = current.models.filter((m) => m.id.toLowerCase().includes(filter));
  $("#models-count").textContent = `${models.length} of ${current.models.length}`;
  const body = $("#models-body");
  if (!models.length) {
    body.innerHTML = `<tr><td colspan="10" class="muted">No models${filter ? " matching filter" : ""}.</td></tr>`;
    return;
  }
  body.innerHTML = models.map((m) => {
    const stateCls = m.state === "loaded" ? "state-loaded" : m.state === "cloud" ? "state-cloud" : "state-not-loaded";
    const expires = m.expiresAt ? fmtIn(m.expiresAt, current.now) : "";
    return `<tr>
      <td>${m.recent ? `<span class="recent-mark" title="last request went here">▸</span>` : ""}</td>
      <td>${esc(m.id)}</td>
      <td>${esc(m.kind ?? "—")}</td>
      <td>${esc(m.format ?? "—")}</td>
      <td>${esc(m.quantization ?? "—")}</td>
      <td class="num">${m.maxContextLength ? fmtTok(m.maxContextLength) : "—"}</td>
      <td class="num">${fmtBytes(m.sizeBytes)}</td>
      <td class="num">${fmtBytes(m.vramBytes)}</td>
      <td class="muted">${m.expiresAt ? "in " + esc(expires) : "—"}</td>
      <td class="${stateCls}">${esc(m.state)}</td>
    </tr>`;
  }).join("");
}

// ---------- history ----------

async function loadHistory(force) {
  const key = historyRange;
  if (!force && key === lastHistoryKey && historyData) return;
  lastHistoryKey = key;
  try {
    historyData = await invoke("history", { range: historyRange });
    sessionsData = await invoke("sessions");
  } catch (err) {
    toast("history failed: " + err, true);
    return;
  }
  renderHistoryView();
}

function renderHistoryView() {
  if (activeView !== "history") return;
  if (historyData) {
    renderHistoryTotals(historyData);
    renderHistoryChart(historyData);
    renderHistoryModels(historyData);
  }
  if (sessionsData) renderSessions(sessionsData);
}

function renderHistoryTotals(r) {
  const t = r.totals;
  $("#history-totals").innerHTML = [
    [String(t.requests), "requests"],
    [fmtTok(t.promptTokens + t.genTokens), "tokens"],
    [fmtTps(t.meanTps), "mean tok/s"],
    [fmtTtft(t.meanTtftSec), "mean TTFT"],
  ].map(([v, l]) => `<div class="stat"><div class="stat-value">${v}</div><div class="stat-label">${l}</div></div>`).join("");
}

function renderHistoryChart(r) {
  const buckets = r.buckets;
  const host = $("#history-chart");
  $("#history-chart-title").textContent =
    { "24h": "Last 24 hours", "7d": "Last 7 days", "30d": "Last 30 days" }[historyRange];
  if (!buckets.length) {
    host.innerHTML = `<div class="muted" style="padding:20px">No requests in this range.</div>`;
    return;
  }

  // Time axis from the range start so gaps show as empty space.
  const rangeSecs = { "24h": 86400, "7d": 7 * 86400, "30d": 30 * 86400 }[historyRange];
  const end = buckets[buckets.length - 1].startSecs + rangeSecs / buckets.length;
  const start = end - rangeSecs;
  const W = 1000, H = 220, padL = 46, padR = 44, padT = 14, padB = 24;
  const iw = W - padL - padR, ih = H - padT - padB;
  const x = (secs) => padL + ((secs - start) / rangeSecs) * iw;

  const maxTok = Math.max(1, ...buckets.map((b) => b.promptTokens + b.genTokens));
  const maxTps = Math.max(1, ...buckets.map((b) => b.meanTps));
  const bw = Math.max(2, (iw / (rangeSecs / (buckets[0] && buckets[1] ? buckets[1].startSecs - buckets[0].startSecs : rangeSecs / buckets.length))) * 0.7);

  const bars = buckets.map((b) => {
    const total = b.promptTokens + b.genTokens;
    const hGen = (b.genTokens / maxTok) * ih;
    const hPrompt = (b.promptTokens / maxTok) * ih;
    const bx = x(b.startSecs);
    const label = `${new Date(b.startSecs * 1000).toLocaleString([], { hour12: false })}\nrequests: ${b.requests}\nprompt: ${b.promptTokens}\ngen: ${b.genTokens}\nmean tok/s: ${b.meanTps.toFixed(1)}`;
    return `<g>
      <rect x="${bx - bw / 2}" y="${padT + ih - hPrompt}" width="${bw}" height="${hPrompt}" fill="var(--bar-blue)" opacity="0.55"><title>${esc(label)}</title></rect>
      <rect x="${bx - bw / 2}" y="${padT + ih - hPrompt - hGen}" width="${bw}" height="${hGen}" fill="var(--bar-fill)"><title>${esc(label)}</title></rect>
    </g>`;
  }).join("");

  const pts = buckets.map((b) => `${x(b.startSecs).toFixed(1)},${(padT + ih - (b.meanTps / maxTps) * ih).toFixed(1)}`);
  const line = pts.length > 1 ? `<polyline points="${pts.join(" ")}" fill="none" stroke="var(--accent)" stroke-width="1.5" opacity="0.9"/>` : "";

  const fmtT = (secs) => new Date(secs * 1000).toLocaleString([], { hour12: false, month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
  const axis = `<line x1="${padL}" y1="${padT + ih}" x2="${padL + iw}" y2="${padT + ih}" stroke="var(--card-border)"/>
    <line x1="${padL}" y1="${padT}" x2="${padL}" y2="${padT + ih}" stroke="var(--card-border)"/>
    <text x="${padL}" y="${padT + ih + 14}" font-size="10" fill="var(--muted)" text-anchor="start">${esc(fmtT(start))}</text>
    <text x="${padL + iw / 2}" y="${padT + ih + 14}" font-size="10" fill="var(--muted)" text-anchor="middle">${esc(fmtT((start + end) / 2))}</text>
    <text x="${padL + iw}" y="${padT + ih + 14}" font-size="10" fill="var(--muted)" text-anchor="end">${esc(fmtT(end))}</text>
    <text x="${padL - 6}" y="${padT + 4}" font-size="10" fill="var(--muted)" text-anchor="end">${fmtTok(maxTok)}</text>
    <text x="${padL + iw + 6}" y="${padT + 4}" font-size="10" fill="var(--accent)" text-anchor="start">${maxTps.toFixed(1)} t/s</text>`;

  host.innerHTML = `<svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="none">${axis}${bars}${line}</svg>`;
}

function renderHistoryModels(r) {
  const body = $("#history-models-body");
  if (!r.models.length) {
    body.innerHTML = `<tr><td colspan="6" class="muted">No requests in this range.</td></tr>`;
    return;
  }
  body.innerHTML = r.models.map((m) =>
    `<tr><td>${esc(m.modelId)}</td><td class="num">${m.requests}</td><td class="num">${fmtTok(m.promptTokens)}</td><td class="num">${fmtTok(m.genTokens)}</td><td class="num">${fmtTps(m.meanTps)}</td><td class="num">${fmtTps(m.p95Tps)}</td></tr>`
  ).join("");
}

function renderSessions(rows) {
  const body = $("#sessions-body");
  if (!rows.length) {
    body.innerHTML = `<tr><td colspan="6" class="muted">No sessions recorded yet.</td></tr>`;
    return;
  }
  body.innerHTML = rows.map((s) => {
    const ended = s.endedAt
      ? new Date(s.endedAt).toLocaleString([], { hour12: false, month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" })
      : "— running —";
    return `<tr><td class="mono">${s.id}</td><td>${new Date(s.startedAt).toLocaleString([], { hour12: false, month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" })}</td><td class="muted">${ended}</td><td class="num">${s.requests}</td><td class="num">${fmtTok(s.promptTokens)}</td><td class="num">${fmtTok(s.genTokens)}</td></tr>`;
  }).join("");
}

// ---------- settings ----------

async function loadSettings() {
  const s = await invoke("get_settings");
  $("#set-ollama-url").value = s.ollamaUrl;
  $("#set-proxy-listen").value = s.proxyListen;
  $("#set-launch").checked = s.launchAtLogin;
  $("#set-notify").checked = s.notifyOnFailure;
  const paths = await invoke("get_paths");
  $("#settings-paths").innerHTML =
    `database: ${esc(paths.dbFile)}<br>log: ${esc(paths.logFile)}<br>config (pricing overrides): ${esc(paths.configFile)}`;
}

async function saveSettings() {
  const settings = {
    ollamaUrl: $("#set-ollama-url").value.trim(),
    proxyListen: $("#set-proxy-listen").value.trim(),
    launchAtLogin: $("#set-launch").checked,
    notifyOnFailure: $("#set-notify").checked,
  };
  try {
    await invoke("apply_settings", { settings });
    toast("Settings saved" + ((settings.ollamaUrl !== current?.baseUrl || settings.proxyListen !== current?.proxyListen) ? " — proxy restarted" : ""));
  } catch (err) {
    toast("save failed: " + err, true);
  }
}

// ---------- chrome ----------

function showError(text) {
  $("#error-text").textContent = text;
  $("#error-banner").classList.remove("hidden");
}

function hideError() {
  $("#error-banner").classList.add("hidden");
}

let toastTimer = null;
function toast(text, isError) {
  const el = $("#toast");
  el.textContent = text;
  el.classList.toggle("error", !!isError);
  el.classList.remove("hidden");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.add("hidden"), 4000);
}

function switchView(name) {
  activeView = name;
  document.querySelectorAll(".view-btn").forEach((b) => b.classList.toggle("active", b.dataset.view === name));
  document.querySelectorAll(".view").forEach((v) => v.classList.add("hidden"));
  $("#view-" + name).classList.remove("hidden");
  if (name === "history") loadHistory();
  render();
}

// ---------- wiring ----------

document.querySelectorAll(".view-btn").forEach((b) =>
  b.addEventListener("click", () => switchView(b.dataset.view))
);
$("#pause-btn").addEventListener("click", () => {
  if (!current) return;
  invoke("set_paused", { paused: !current.paused });
});
$("#reset-btn").addEventListener("click", () => invoke("reset_session"));
$("#retry-btn").addEventListener("click", async () => {
  $("#retry-btn").disabled = true;
  try {
    await invoke("retry_start");
  } catch (err) {
    toast(String(err), true);
  }
  $("#retry-btn").disabled = false;
});
$("#export-btn").addEventListener("click", async () => {
  try {
    const res = await invoke("export_csv");
    toast(`Exported ${res.rows} rows to ${res.path}`);
  } catch (err) {
    if (err !== "cancelled") toast("export failed: " + err, true);
  }
});
$("#history-refresh-btn").addEventListener("click", () => loadHistory(true));
document.querySelectorAll("#history-range .seg-btn").forEach((b) =>
  b.addEventListener("click", () => {
    document.querySelectorAll("#history-range .seg-btn").forEach((x) => x.classList.toggle("active", x === b));
    historyRange = b.dataset.range;
    loadHistory(true);
  })
);
$("#models-filter").addEventListener("input", renderModels);
$("#save-settings-btn").addEventListener("click", saveSettings);

listen("snapshot", (e) => {
  current = e.payload;
  hideError();
  render();
});
listen("service-error", (e) => showError(e.payload.error));

// First paint: pull a snapshot directly in case the event subscription raced the pump.
invoke("snapshot")
  .then((s) => { if (!current) { current = s; hideError(); render(); } loadSettings(); })
  .catch((err) => showError(String(err)));
