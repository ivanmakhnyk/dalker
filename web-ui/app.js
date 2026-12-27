// Dalker web client: login, WebRTC viewer, input capture, clipboard sync, settings,
// file transfer.
// Pointer coordinates are always sent normalized to 0..1 of the remote screen;
// the agent alone converts them to host pixels.
"use strict";

const $ = (id) => document.getElementById(id);
// Strings in the viewer's language (i18n.js, loaded first).
const tr = I18N.t;
const video = $("screen");
const stage = $("stage");
const toolbar = $("toolbar");
const notch = $("notch");
const statusEl = $("status");

let pc = null;
let slotRetryTimer = null;
let slotRetries = 0;
let dc = null;
let statsTimer = null;
let lockTimer = null;
let info = {};
let state = "idle";
// What the status says, as a string key and its parameters, so it can be shown again in
// another language.
let statusKey = "viewer.status.disconnected";
let statusParams = {};
let lastRtt = null;
let hostEncoder = null; // the host's last "encoder" message: { name, hardware }
// Which monitor the picture on the screen shows. Pointer input carries its generation, so the
// host drops input aimed at a monitor it no longer streams.
const frameGenerations = new FrameGenerations();
let displayedGeneration = null;
const shownGeneration = () => displayedGeneration;
let confirmation = null;

function updateMonitorInput() {
  const next = frameGenerations.current(performance.now());
  if (next !== displayedGeneration) {
    cancelTouches();
    displayedGeneration = next;
  }
  const pending = frameGenerations.pendingConfirmation();
  if (pending === confirmation) return;
  confirmation = pending;
  $("confirm-monitor")?.remove();
  if (!pending) return;
  // A new button per announcement prevents a press started on an older prompt
  // from acknowledging a different monitor on release.
  const button = document.createElement("button");
  button.id = "confirm-monitor";
  button.textContent = tr("viewer.monitor.confirm");
  button.addEventListener("pointerdown", e => e.stopPropagation());
  button.addEventListener("click", () => {
    frameGenerations.confirm(pending);
    updateMonitorInput();
    stage.focus({ preventScroll: true });
  });
  stage.append(button);
}

function resetMonitorInput() {
  frameGenerations.reset();
  updateMonitorInput();
}
let hintTimer = null;
let hintFadeTimer = null;
// Why the host ended the session: the reason of its "session_end" message, until the
// channel closes.
let endReason = null;
let recoverTimer = null;
let recoverTries = 0;
let connectedAt = 0;
// Bumped by disconnect(): a connect() still waiting for the host's info gives up.
let connectSeq = 0;
let quickDrops = 0;

// ---------------------------------------------------------------- UI helpers

const isTouchDevice = () => window.matchMedia("(pointer: coarse), (hover: none)").matches;

function showHint(fullscreen = !!document.fullscreenElement) {
  if (isTouchDevice()) { hideHint(); return; }
  clearTimeout(hintTimer);
  clearTimeout(hintFadeTimer);
  const el = $("hint");
  $("hint-esc").hidden = !fullscreen;
  el.hidden = false;
  el.classList.add("visible");
  hintTimer = setTimeout(() => {
    el.classList.remove("visible");
    hintFadeTimer = setTimeout(() => {
      el.hidden = true;
    }, 500);
  }, 4000);
}

function hideHint() {
  clearTimeout(hintTimer);
  clearTimeout(hintFadeTimer);
  const el = $("hint");
  el.classList.remove("visible");
  el.hidden = true;
  $("hint-esc").hidden = true;
}

function setStatus(key, cls, params = {}) {
  const wasConnected = state === "connected";
  state = cls;
  statusKey = key;
  statusParams = params;
  const text = tr(key, params);
  // Connected, the pill shows the round trip once it is measured; otherwise the state.
  statusEl.textContent = cls === "connected" && lastRtt !== null ? tr("viewer.status.ms", { n: I18N.number(lastRtt) }) : text;
  $("btn-status").className = `pill ${cls}`;
  notch.className = cls;
  $("pop-status").querySelector(".status-mark").setAttribute("class", `status-mark ${cls}`);
  $("s-status").textContent = text;
  const live = cls === "connected" || cls === "connecting";
  $("btn-connect").hidden = live;
  $("btn-disconnect").hidden = !live;
  $("btn-fullscreen").hidden = cls !== "connected";
  updateSessionGroup();
  applyAutoHide();
  updateKeysCapabilities();
  if (cls !== "connected") {
    closePopover("pop-keys"); closePopover("pop-clip"); closePopover("pop-settings"); closePopover("pop-files");
    closeTouchKeyboard();
    resetZoom();
    hideTouchCursor();
  }
  if (cls === "connected") {
    if (!wasConnected) showHint();
  } else {
    hideHint();
    showLocked(false);
  }
}

// Hosts that can't stream their lock screen (GNOME: the border is off there) report
// "locked"; say so instead of showing a frozen picture. Clicks and keys still go through.
// Windows streams its lock and sign-in screens and never reports "locked".
function showLocked(locked) {
  const was = !$("locked").hidden;
  $("locked").hidden = !locked;
  stage.classList.toggle("locked", locked);
  // Keys must reach the host now, without a click on a picture that isn't there.
  if (locked && !was) focusStageUnlessTyping();
}

// A click on a withheld lock screen also sends a lone Ctrl press, which wakes it without
// typing anything. (The Windows agent does this itself for clicks on its lock screen.)
function wakeLockScreen() {
  if (!stage.classList.contains("locked")) return;
  send({ type: "key", code: "ControlLeft", down: true });
  send({ type: "key", code: "ControlLeft", down: false });
}

// Gives the remote screen keyboard focus unless the user is busy elsewhere on the page
// (login dialog, text fields, the toolbar).
function focusStageUnlessTyping() {
  const a = document.activeElement;
  if (a && a !== document.body && a !== stage && (a.closest("dialog, #toolbar") || /^(INPUT|TEXTAREA|SELECT)$/.test(a.tagName))) return;
  stage.focus({ preventScroll: true });
}

async function pollLocked() {
  try {
    const now = await api("/api/info");
    showLocked(!!now.locked && !!dc && dc.readyState === "open");
    if (JSON.stringify([now.monitors, now.monitor]) !== JSON.stringify([info.monitors, info.monitor])) {
      info.monitors = now.monitors;
      info.monitor = now.monitor;
      renderMonitors();
    }
  } catch (_) { /* transient; the connection state covers real failures */ }
}

// Paths are relative to the page, so the client also works behind a reverse proxy that serves
// it under a prefix (https://host/dalker/).
async function api(path, body) {
  path = path.replace(/^\//, "");
  const opts = body === undefined
    ? { credentials: "same-origin" }
    : { method: "POST", credentials: "same-origin", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
  const r = await fetch(path, opts);
  const data = await r.json().catch(() => ({}));
  if (!r.ok) {
    const err = new Error(data.error || `HTTP ${r.status}`);
    err.status = r.status;
    throw err;
  }
  return data;
}

// ---------------------------------------------------------------- toolbar

const POPOVERS = { "pop-status": "btn-status", "pop-monitor": "btn-monitor", "pop-keys": "btn-keys", "pop-clip": "btn-clip", "pop-settings": "btn-settings", "pop-files": "btn-files" };

function closePopover(id) {
  $(id).hidden = true;
  $(POPOVERS[id]).setAttribute("aria-expanded", "false");
}
function closePopovers() { Object.keys(POPOVERS).forEach(closePopover); }
function togglePopover(id) {
  const open = $(id).hidden;
  closePopovers();
  $(id).hidden = !open;
  $(POPOVERS[id]).setAttribute("aria-expanded", String(open));
}

$("btn-status").addEventListener("click", () => togglePopover("pop-status"));
$("btn-keys").addEventListener("click", () => togglePopover("pop-keys"));
$("btn-monitor").addEventListener("click", () => { togglePopover("pop-monitor"); renderMonitors(); });

// ---------------------------------------------------------------- monitors
//
// A host with several monitors streams one at a time, the same one to every viewer; the host's
// info lists them (`monitors`) and names the one streamed (`monitor`). Polled with the lock
// state, so a switch made by another viewer or an AI agent shows here too.

function renderMonitors() {
  const monitors = Array.isArray(info.monitors) ? info.monitors : [];
  // The monitor is everyone's: someone signed in to watch can't change it.
  $("btn-monitor").hidden = monitors.length < 2 || viewOnly();
  if (monitors.length < 2 && !$("pop-monitor").hidden) closePopover("pop-monitor");
  const list = $("monitor-list");
  list.replaceChildren();
  for (const m of monitors) {
    const b = document.createElement("button");
    b.type = "button";
    b.dataset.id = m.id;
    b.setAttribute("role", "radio");
    b.setAttribute("aria-checked", String(m.id === info.monitor));
    const name = document.createElement("span");
    name.textContent = m.id === "all" ? tr("viewer.monitor.all") : (m.name || m.id);
    const size = document.createElement("kbd");
    size.textContent = `${m.width}×${m.height}` + (m.primary ? ` · ${tr("viewer.monitor.primary")}` : "");
    b.append(name, size);
    list.append(b);
  }
}

function noteMonitor(error) {
  const note = $("monitor-note");
  note.classList.toggle("error", !!error);
  note.textContent = error ? tr("viewer.monitor.failed", { error }) : tr("viewer.monitor.note");
}

$("monitor-list").addEventListener("click", async (e) => {
  const b = e.target.closest("button");
  if (!b || b.getAttribute("aria-checked") === "true") return;
  try {
    await api("/api/monitor", { id: b.dataset.id });
    info.monitor = b.dataset.id;
    noteMonitor(null);
    renderMonitors();
    closePopovers();
    stage.focus({ preventScroll: true });
  } catch (err) {
    if (err.status === 401) { disconnect(); showLogin(tr("viewer.login.expired")); return; }
    noteMonitor(err.message);
  }
});
$("btn-clip").addEventListener("click", () => { togglePopover("pop-clip"); renderClip(); });
$("btn-settings").addEventListener("click", () => { togglePopover("pop-settings"); renderSettings(); });

// The group of session buttons shows while connected. The AI agents button sits in it too but
// also shows while disconnected, when the host's MCP server is on: then it is the only one.
function updateSessionGroup() {
  const connected = state === "connected";
  const group = $("group-keys");
  group.classList.toggle("disconnected", !connected);
  group.hidden = !connected && $("btn-ai").hidden;
}

// AI agents: the host's settings page, MCP tokens only (the server decides what may change).
const aiPanel = $("ai-panel");
$("btn-ai").addEventListener("click", () => {
  closePopovers();
  $("ai-frame").src = "settings.html?embed=1";
  aiPanel.hidden = false;
});
// The AI agents button shows only while the host's MCP server is on (it is turned on and off
// on the host, in Dalker Settings).
let mcpTimer = 0;
async function watchMcp() {
  clearTimeout(mcpTimer);
  let on = false;
  try {
    const s = await api("/api/settings");
    on = !s.blocked && s.mcp && s.mcp.enabled;
  } catch (err) {
    if (err.status === 401) return;
  }
  $("btn-ai").hidden = !on;
  updateSessionGroup();
  if (!on && !aiPanel.hidden) closeAiPanel();
  mcpTimer = setTimeout(watchMcp, 10000);
}
function closeAiPanel() {
  aiPanel.hidden = true;
  $("ai-frame").src = "about:blank";
  stage.focus({ preventScroll: true });
}
$("ai-close").addEventListener("click", closeAiPanel);
aiPanel.addEventListener("pointerdown", (e) => { if (e.target === aiPanel) closeAiPanel(); });
aiPanel.addEventListener("keydown", (e) => { if (e.key === "Escape") closeAiPanel(); });
// A click anywhere else closes the popovers.
document.addEventListener("pointerdown", (e) => {
  if (!toolbar.contains(e.target)) closePopovers();
}, true);
toolbar.addEventListener("keydown", (e) => {
  if (e.key === "Escape") { closePopovers(); stage.focus({ preventScroll: true }); }
});

// Collapse into a tab at the top edge, and back.
function collapseToolbar() {
  closePopovers();
  pointerNear = false;
  toolbar.hidden = true;
  notch.hidden = false;
}
function showToolbar() {
  autoHidden = false;
  notch.hidden = true;
  toolbar.hidden = false;
  clampToolbar();
  scheduleAutoHide();
}
$("btn-collapse").addEventListener("click", () => {
  clearTimeout(autoHideTimer);
  autoHidden = false;
  collapseToolbar();
  stage.focus({ preventScroll: true });
});
notch.addEventListener("click", showToolbar);

// Drag the toolbar by its grip; double-click the grip to put it back at top center.
const grip = $("grip");
let drag = null;
grip.addEventListener("pointerdown", (e) => {
  if (e.button !== 0) return;
  e.preventDefault();
  const t = toolbar.getBoundingClientRect();
  drag = { dx: e.clientX - t.left, dy: e.clientY - t.top };
  grip.setPointerCapture(e.pointerId);
  toolbar.classList.add("dragging");
});
grip.addEventListener("pointermove", (e) => {
  if (!drag) return;
  const s = stage.getBoundingClientRect();
  placeToolbar(e.clientX - drag.dx - s.left, e.clientY - drag.dy - s.top);
});
const endDrag = () => { drag = null; toolbar.classList.remove("dragging"); };
grip.addEventListener("pointerup", endDrag);
grip.addEventListener("pointercancel", endDrag);
grip.addEventListener("dblclick", () => {
  toolbar.classList.remove("moved");
  toolbar.style.left = toolbar.style.top = "";
});

// Keeps the bar (not its popovers) inside the stage.
function placeToolbar(x, y) {
  const s = stage.getBoundingClientRect();
  const b = toolbar.querySelector(".bar").getBoundingClientRect();
  const tw = toolbar.getBoundingClientRect().width;
  const barLeft = (tw - b.width) / 2;
  x = Math.min(Math.max(x, -barLeft), s.width - barLeft - b.width);
  y = Math.min(Math.max(y, 0), s.height - b.height);
  toolbar.classList.add("moved");
  toolbar.style.left = `${x}px`;
  toolbar.style.top = `${y}px`;
}
function clampToolbar() {
  if (!toolbar.classList.contains("moved") || toolbar.hidden) return;
  placeToolbar(parseFloat(toolbar.style.left) || 0, parseFloat(toolbar.style.top) || 0);
}
window.addEventListener("resize", clampToolbar);
document.addEventListener("fullscreenchange", () => requestAnimationFrame(clampToolbar));

// ---------------------------------------------------------------- view only
//
// The host can set a second, view-only password. Signed in with it, the viewer watches: the
// host ignores its input, clipboard and files, so the controls for them are hidden.

function viewOnly() { return !!(info && info.view_only); }

function renderViewOnly() {
  const on = viewOnly();
  document.body.classList.toggle("view-only", on);
  $("view-only").hidden = !on;
  for (const id of ["btn-clip", "btn-keys", "btn-kbd"]) $(id).hidden = on;
  if (on) $("btn-ai").hidden = true;
}

// ---------------------------------------------------------------- auth

function showLogin(message = "") {
  $("login-error").textContent = message;
  closePopovers();
  if (!$("login").open) $("login").showModal();
  $("login-password").focus();
}

// The host's access password is the only credential: there is no user name.
$("login-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const password = $("login-password").value;
  const go = e.target.querySelector(".login-go");
  $("login-error").textContent = "";
  $("login-form").querySelector(".pw-field").classList.remove("bad");
  go.disabled = true;
  try {
    await api("/api/login", { password });
    $("login-password").value = "";
    $("login").close();
    await start();
  } catch (err) {
    $("login-error").textContent = err.status === 401 ? tr("viewer.login.wrong")
      : err.status === 503 ? tr("viewer.login.noPassword") : err.message;
    $("login-form").querySelector(".pw-field").classList.add("bad");
    $("login-password").select();
  } finally {
    go.disabled = false;
  }
});

$("login-show").addEventListener("click", () => {
  const field = $("login-password");
  const show = field.type === "password";
  field.type = show ? "text" : "password";
  $("login-show").setAttribute("aria-pressed", String(show));
  $("login-show").title = $("login-show").ariaLabel = tr(show ? "viewer.login.hide" : "viewer.login.show");
  field.focus();
});
// Login is mandatory: don't let Esc dismiss the dialog.
$("login").addEventListener("cancel", (e) => e.preventDefault());

// ---------------------------------------------------------------- WebRTC

function waitIceComplete(peer, timeoutMs = 3000) {
  if (peer.iceGatheringState === "complete") return Promise.resolve();
  return new Promise((resolve) => {
    const done = () => { clearTimeout(t); peer.removeEventListener("icegatheringstatechange", check); resolve(); };
    const check = () => { if (peer.iceGatheringState === "complete") done(); };
    const t = setTimeout(done, timeoutMs);
    peer.addEventListener("icegatheringstatechange", check);
  });
}

async function connect() {
  clearTimeout(slotRetryTimer);
  disconnect();
  connectedAt = 0;
  setStatus("viewer.status.connecting", "connecting");
  // The host can turn STUN on or off, or change its servers, at any time: ask for them before
  // every connection instead of using the list from when the page opened. If that fails, use
  // none (this network only) rather than servers the host may have turned off.
  const seq = connectSeq;
  let iceServers = [];
  try {
    info = await api("/api/info");
    iceServers = info.ice_servers || [];
  } catch (err) {
    if (seq !== connectSeq) return;
    if (err.status === 401) { disconnect(); showLogin(tr("viewer.login.expired")); return; }
  }
  if (seq !== connectSeq) return;
  pc = new RTCPeerConnection({ iceServers: iceServers.map((u) => ({ urls: u })) });
  const transceiver = pc.addTransceiver("video", { direction: "recvonly" });
  // Ask for minimal buffering: this is an interactive stream.
  try { transceiver.receiver.jitterBufferTarget = 0; } catch (_) {}
  try { transceiver.receiver.playoutDelayHint = 0; } catch (_) {}

  dc = pc.createDataChannel("control", { ordered: true });
  dc.onopen = () => { connectedAt = Date.now(); setStatus("viewer.status.connected", "connected"); sendStreamSettings(); };
  dc.onmessage = (ev) => onHostMessage(ev.data);
  // The host ended the session (or the channel died): close everything, see above, and say why.
  dc.onclose = () => { const reason = endReason; disconnect(); sessionEnded(reason); };
  openFilesChannel();

  pc.ontrack = (ev) => {
    resetMonitorInput();
    video.srcObject = ev.streams[0] || new MediaStream([ev.track]);
    video.play().catch(() => {});
  };
  pc.onconnectionstatechange = () => {
    const s = pc && pc.connectionState;
    // Close a dead connection for good: left open, the browser keeps sending to the host's
    // media port, which breaks the next viewer behind a single-peer forward (QEMU user net).
    if (s === "failed") {
      const reason = endReason;
      const wasConnected = connectedAt > 0;
      disconnect();
      if (wasConnected) sessionEnded(reason);
      else setStatus("viewer.status.failed", "error");
    }
    // The network dropped out; WebRTC recovers by itself if it comes back soon.
    else if (s === "disconnected") setStatus("viewer.status.networkLost", "connecting");
    else if (s === "connected" && dc && dc.readyState === "open") setStatus("viewer.status.connected", "connected");
    else if (s === "closed") setStatus("viewer.status.disconnected", "idle");
  };

  // A second connect() replaces `pc` while this one awaits; never apply this offer's
  // answer to that newer connection, which would fail with a confusing SDP error.
  const peer = pc;
  try {
    await peer.setLocalDescription(await peer.createOffer());
    await waitIceComplete(peer);
    const answer = await api("/api/offer", { sdp: peer.localDescription.sdp });
    if (pc !== peer) { peer.close(); return; }
    await peer.setRemoteDescription({ type: "answer", sdp: answer.sdp });
    slotRetries = 0;
    statsTimer = setInterval(updateStats, 1000);
    lockTimer = setInterval(pollLocked, 1000);
  } catch (err) {
    if (pc !== peer) return;
    if (err.status === 401) { disconnect(); showLogin(tr("viewer.login.expired")); return; }
    // Viewer slots can still be held by a connection that is closing; they free up within
    // about 20 s, so wait and try again instead of showing a dead end.
    if (err.status === 400 && /too many viewers/i.test(err.message) && slotRetries < 6) {
      slotRetries++;
      setStatus("viewer.status.waitingSlot", "connecting", { try: slotRetries, max: 6 });
      if (pc) { pc.close(); pc = null; }
      slotRetryTimer = setTimeout(connect, 5000);
      return;
    }
    setStatus("viewer.status.error", "error", { message: err.message });
  }
}

function disconnect() {
  connectSeq++;
  clearTimeout(recoverTimer);
  recoverTimer = null;
  endReason = null;
  releaseAll();
  clearInterval(statsTimer);
  statsTimer = null;
  clearInterval(lockTimer);
  lockTimer = null;
  showLocked(false);
  if (dc) { dc.onclose = null; dc.onmessage = null; dc.close(); dc = null; }
  applied = null;
  resetClip();
  closeFilesChannel();
  if (pc) { pc.onconnectionstatechange = null; pc.close(); pc = null; }
  video.srcObject = null;
  resetStats();
  setStatus("viewer.status.disconnected", "idle");
}

// ---------------------------------------------------------------- why the session ended

// After the session ended (`reason` is what the host said, if anything): tell the viewer why,
// and reconnect by itself when the host or the network comes back.
function sessionEnded(reason) {
  if (reason === "password_changed") {
    setStatus("viewer.status.passwordChanged", "idle");
    showLogin(tr("viewer.login.passwordChanged"));
    return;
  }
  if (reason === "host_disconnected") {
    setStatus("viewer.status.hostDisconnected", "error");
    return;
  }
  if (reason === "signed_out" || reason === "session_expired") {
    setStatus("viewer.status.signedOut", "idle");
    showLogin(tr(reason === "signed_out" ? "viewer.login.signedOut" : "viewer.login.signInExpired"));
    return;
  }
  if (reason === "web_off") {
    setStatus("viewer.status.webOff", "error");
    return;
  }
  // Without a reason the stream or the network broke. Don't keep reconnecting to a host that
  // drops every new stream at once.
  quickDrops = Date.now() - connectedAt < 30000 ? quickDrops + 1 : 0;
  connectedAt = 0;
  if (quickDrops >= 3) {
    quickDrops = 0;
    setStatus("viewer.status.keepsDropping", "error");
    return;
  }
  recoverTries = 0;
  recover(reason === "host_shutdown" ? "viewer.status.hostRestarting" : "viewer.status.connectionLost", reason);
}

// Waits for the host to answer again (about two minutes at most), then connects. A host that
// answers but no longer knows this browser (it restarted, or the login expired) asks to sign in.
const RECOVER_TRIES = 40;
function recover(key, reason) {
  clearTimeout(recoverTimer);
  setStatus(key, "connecting");
  recoverTimer = setTimeout(async () => {
    recoverTimer = null;
    try {
      info = await api("/api/info");
    } catch (err) {
      if (state !== "connecting") return; // the viewer pressed Disconnect meanwhile
      if (err.status === 401) {
        setStatus("viewer.status.signedOut", "idle");
        showLogin(tr(reason === "host_shutdown" ? "viewer.login.hostRestarted" : "viewer.login.sessionEnded"));
        return;
      }
      if (++recoverTries < RECOVER_TRIES) { recover(key, reason); return; }
      setStatus("viewer.status.unreachable", "error");
      return;
    }
    if (state === "connecting") connect();
  }, recoverTries ? 3000 : 500);
}

// ---------------------------------------------------------------- stats

const ROUTES = { host: "viewer.route.lan", srflx: "viewer.route.nat", prflx: "viewer.route.nat", relay: "viewer.route.relay" };
let last = { bytes: 0, ts: 0, lost: 0, recv: 0 };

function resetStats() {
  last = { bytes: 0, ts: 0, lost: 0, recv: 0 };
  lastRtt = null;
  hostEncoder = null;
  resetMonitorInput();
  for (const id of ["s-res", "s-fps", "s-bitrate", "s-rtt", "s-loss", "s-codec", "s-encoder", "s-route"]) {
    $(id).textContent = "–";
    $(id).className = "";
  }
  $("quality").hidden = true;
}

// Which H.264 encoder the host streams with (the GPU's or OpenH264), as the host reports it.
function renderEncoder() {
  $("s-encoder").textContent = hostEncoder
    ? tr(hostEncoder.hardware ? "viewer.stats.encoderHardware" : "viewer.stats.encoderSoftware", { name: hostEncoder.name })
    : "–";
}

async function updateStats() {
  if (!pc) return;
  renderEncoder();
  const report = await pc.getStats();
  let inbound = null, pair = null, selectedPairId = null;
  report.forEach((s) => {
    if (s.type === "inbound-rtp" && s.kind === "video") inbound = s;
    if (s.type === "transport" && s.selectedCandidatePairId) selectedPairId = s.selectedCandidatePairId;
  });
  if (selectedPairId) pair = report.get(selectedPairId);
  if (!pair) report.forEach((s) => { if (s.type === "candidate-pair" && s.state === "succeeded" && s.nominated) pair = s; });

  const rtt = pair && pair.currentRoundTripTime !== undefined ? pair.currentRoundTripTime * 1000 : null;
  lastRtt = rtt;
  let lossPct = null;
  if (inbound) {
    const { framesPerSecond: fps = 0, bytesReceived: bytes = 0, timestamp: ts, frameWidth: w = 0, frameHeight: h = 0 } = inbound;
    const lost = inbound.packetsLost || 0, recv = inbound.packetsReceived || 0;
    const kbps = last.ts && ts > last.ts ? ((bytes - last.bytes) * 8) / (ts - last.ts) : 0;
    const dLost = Math.max(0, lost - last.lost), dRecv = Math.max(0, recv - last.recv);
    if (last.ts) lossPct = dLost + dRecv > 0 ? (dLost * 100) / (dLost + dRecv) : 0;
    last = { bytes, ts, lost, recv };

    $("s-res").textContent = w && h ? `${w}×${h}` : "–";
    $("s-fps").textContent = tr("viewer.stats.fpsValue", { n: I18N.number(fps) });
    $("s-bitrate").textContent = tr("viewer.stats.mbitValue", { n: I18N.number(kbps / 1000, 1, 1) });
    if (lossPct !== null) {
      const small = document.createElement("small");
      small.textContent = `(${tr("viewer.stats.lossTotal", { n: I18N.number(lost) })})`;
      $("s-loss").replaceChildren(`${I18N.number(lossPct, 1, 1)}% `, small);
      $("s-loss").className = lossPct < 1 ? "good" : "";
    }
    const codec = inbound.codecId && report.get(inbound.codecId);
    if (codec && codec.mimeType) $("s-codec").textContent = codec.mimeType.replace(/^video\//i, "");
  }
  $("s-rtt").textContent = rtt !== null ? tr("viewer.status.ms", { n: I18N.number(rtt) }) : "–";
  $("s-rtt").className = rtt !== null && rtt < 50 ? "good" : "";
  const remote = pair && pair.remoteCandidateId && report.get(pair.remoteCandidateId);
  const local = pair && pair.localCandidateId && report.get(pair.localCandidateId);
  const types = [remote, local].filter(Boolean).map((c) => c.candidateType);
  const route = types.includes("relay") ? "relay" : types.find((t) => t !== "host") || types[0];
  $("s-route").textContent = ROUTES[route] ? tr(ROUTES[route]) : "–";
  $("s-route").className = "route";

  // A rough verdict from the measured round trip and packet loss.
  if (rtt !== null) {
    const loss = lossPct || 0;
    const q = rtt < 50 && loss < 1 ? "good" : rtt < 150 && loss < 5 ? "fair" : "poor";
    $("quality").textContent = tr(`viewer.quality.${q}`);
    $("quality").className = `badge ${q}`;
    $("quality").hidden = false;
  }
  if (state === "connected") setStatus(statusKey, state, statusParams);
}

// ---------------------------------------------------------------- session controls

$("btn-connect").addEventListener("click", () => { slotRetries = 0; connect(); });
$("btn-disconnect").addEventListener("click", () => { clearTimeout(slotRetryTimer); slotRetries = 0; quickDrops = 0; disconnect(); });
// Each item names its catalog keys: `name` for the label and `tip` for the tooltip. `label` is
// shown as is (a key combination or a product name), and `kbd` is either a combination or,
// with `hint`, a catalog key.
const KEY_FOLDERS = [
  {
    os: "windows",
    label: "Windows",
    items: [
      { label: "Ctrl + Alt + Del", hint: "viewer.keys.secure", action: "secure_attention", tip: "viewer.keys.cadTitle", pinned: true },
      { name: "viewer.keys.lock", kbd: "Win + L", combo: "MetaLeft KeyL", tip: "viewer.keys.lockTitle", pinned: true },
      { name: "viewer.keys.winKey", kbd: "Win", combo: "MetaLeft", tip: "viewer.keys.winKeyTitle", pinned: true },
      { label: "Alt + Tab", hint: "viewer.keys.switch", combo: "AltLeft Tab", tip: "viewer.keys.altTabTitle", pinned: true },
      { name: "viewer.keys.taskManager", kbd: "Ctrl+Shift+Esc", combo: "ControlLeft ShiftLeft Escape", tip: "viewer.keys.taskManagerTitle", pinned: true },
      { name: "viewer.keys.taskView", kbd: "Win + Tab", combo: "MetaLeft Tab", tip: "viewer.keys.taskViewTitle" },
      { name: "viewer.keys.run", kbd: "Win + R", combo: "MetaLeft KeyR", tip: "viewer.keys.runTitle" },
      { name: "viewer.keys.desktop", kbd: "Win + D", combo: "MetaLeft KeyD", tip: "viewer.keys.desktopTitle" },
    ],
  },
  {
    os: "macos",
    label: "macOS",
    items: [
      { name: "viewer.keys.lockScreen", kbd: "⌃ + ⌘ + Q", combo: "ControlLeft MetaLeft KeyQ", tip: "viewer.keys.lockScreenTitle", pinned: true },
      { name: "viewer.keys.cmdKey", kbd: "⌘", combo: "MetaLeft", tip: "viewer.keys.cmdKeyTitle", pinned: true },
      { name: "viewer.keys.appSwitcher", kbd: "⌘ + Tab", combo: "MetaLeft Tab", tip: "viewer.keys.appSwitcherTitle", pinned: true },
      { label: "Spotlight", kbd: "⌘ + Space", combo: "MetaLeft Space", tip: "viewer.keys.spotlightTitle", pinned: true },
      { name: "viewer.keys.forceQuit", kbd: "⌘ + ⌥ + Esc", combo: "MetaLeft AltLeft Escape", tip: "viewer.keys.forceQuitTitle", pinned: true },
      { name: "viewer.keys.optionKey", kbd: "⌥", combo: "AltLeft", tip: "viewer.keys.optionKeyTitle" },
      { name: "viewer.keys.controlKey", kbd: "⌃", combo: "ControlLeft", tip: "viewer.keys.controlKeyTitle" },
      { label: "Mission Control", kbd: "⌃ + ↑", combo: "ControlLeft ArrowUp", tip: "viewer.keys.missionControlTitle" },
      { name: "viewer.keys.quitApp", kbd: "⌘ + Q", combo: "MetaLeft KeyQ", tip: "viewer.keys.quitAppTitle" },
      { name: "viewer.keys.closeWindow", kbd: "⌘ + W", combo: "MetaLeft KeyW", tip: "viewer.keys.closeWindowTitle" },
      { name: "viewer.keys.screenshot", kbd: "⌘ + ⇧ + 4", combo: "MetaLeft ShiftLeft Digit4", tip: "viewer.keys.screenshotTitle" },
    ],
  },
  {
    os: "linux",
    label: "Linux",
    items: [
      { label: "Ctrl + Alt + Del", hint: "viewer.keys.system", action: "secure_attention", tip: "viewer.keys.cadTitleLinux", pinned: true },
      { name: "viewer.keys.lock", kbd: "Super + L", combo: "MetaLeft KeyL", tip: "viewer.keys.lockTitleLinux", pinned: true },
      { name: "viewer.keys.superKey", kbd: "Super", combo: "MetaLeft", tip: "viewer.keys.superKeyTitle", pinned: true },
      { label: "Alt + Tab", hint: "viewer.keys.switch", combo: "AltLeft Tab", tip: "viewer.keys.altTabTitle", pinned: true },
      { name: "viewer.keys.terminal", kbd: "Ctrl+Alt+T", combo: "ControlLeft AltLeft KeyT", tip: "viewer.keys.terminalTitle", pinned: true },
      { name: "viewer.keys.runCommand", kbd: "Alt + F2", combo: "AltLeft F2", tip: "viewer.keys.runCommandTitle" },
      { name: "viewer.keys.workspaceLeft", kbd: "Ctrl+Alt+←", combo: "ControlLeft AltLeft ArrowLeft", tip: "viewer.keys.workspaceLeftTitle" },
      { name: "viewer.keys.workspaceRight", kbd: "Ctrl+Alt+→", combo: "ControlLeft AltLeft ArrowRight", tip: "viewer.keys.workspaceRightTitle" },
    ],
  },
];

function createKeyButton(item) {
  const b = document.createElement("button");
  if (item.action) b.dataset.action = item.action;
  if (item.combo) b.dataset.combo = item.combo;
  if (item.tip) b.title = tr(item.tip);
  const label = document.createElement("span");
  label.textContent = item.name ? tr(item.name) : item.label;
  const kbd = document.createElement("kbd");
  kbd.textContent = item.hint ? tr(item.hint) : item.kbd;
  b.append(label, kbd);
  return b;
}

function updateKeysCapabilities() {
  const cadSupported = !!info && ["windows", "linux"].includes(info.os);
  document.querySelectorAll('#pop-keys [data-action="secure_attention"]').forEach((b) => {
    b.disabled = !cadSupported;
    if (!cadSupported && info) b.title = tr("viewer.keys.cadUnsupported");
  });
}

function renderKeysMenu() {
  const list = $("keys-list");
  list.replaceChildren();
  const hostOs = info?.os;
  const activeFolder = KEY_FOLDERS.find((f) => f.os === hostOs) || KEY_FOLDERS[0];

  for (const item of activeFolder.items.filter((i) => i.pinned)) {
    list.append(createKeyButton(item));
  }
  list.append(createKeyButton({ label: "Esc", hint: "viewer.keys.cancel", combo: "Escape", tip: "viewer.keys.escTitle" }));

  const sep = document.createElement("div");
  sep.className = "key-sep";
  list.append(sep);

  for (const folder of KEY_FOLDERS) {
    const details = document.createElement("details");
    details.className = "key-folder";
    const summary = document.createElement("summary");
    const title = document.createElement("span");
    title.className = "key-folder-label";
    title.textContent = folder.label;
    summary.append(title);
    if (folder.os === hostOs) {
      const badge = document.createElement("span");
      badge.className = "key-badge";
      badge.textContent = tr("viewer.keys.current");
      summary.append(badge);
    }
    const body = document.createElement("div");
    body.className = "key-folder-body";
    for (const item of folder.items) body.append(createKeyButton(item));
    details.append(summary, body);
    list.append(details);
  }
  updateKeysCapabilities();
}

renderKeysMenu();

// Key combinations the local OS or browser would catch before reaching the host.
$("keys-list").addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b || b.disabled) return;
  closePopovers();
  if (b.dataset.action === "secure_attention") {
    if (!dc || dc.readyState !== "open") {
      setStatus("viewer.status.cadNotSent", "error");
      return;
    }
    send({ type: "secure_attention" });
    stage.focus({ preventScroll: true });
    return;
  }
  if (b.dataset.combo) {
    const codes = b.dataset.combo.split(" ");
    codes.forEach((code) => send({ type: "key", code, down: true }));
    codes.slice().reverse().forEach((code) => send({ type: "key", code, down: false }));
    stage.focus({ preventScroll: true });
  }
});
$("btn-fullscreen").addEventListener("click", async () => {
  if (document.fullscreenElement) { await document.exitFullscreen().catch(() => {}); return; }
  await stage.requestFullscreen().catch(() => {});
  // Lets Esc, Alt+Tab-like combos etc. reach the host where supported.
  if (navigator.keyboard && navigator.keyboard.lock) navigator.keyboard.lock().catch(() => {});
  stage.focus();
});
document.addEventListener("fullscreenchange", () => {
  const full = !!document.fullscreenElement;
  $("btn-fullscreen").title = tr(full ? "viewer.btn.exitFullscreen" : "viewer.btn.fullscreen");
  if (!full && navigator.keyboard && navigator.keyboard.unlock) navigator.keyboard.unlock();
  if (full && state === "connected") showHint(true);
});

// ---------------------------------------------------------------- input

let lastInputAt = Date.now(); // for "Prevent host sleep"
const INPUT_TYPES = new Set(["mouse_move", "mouse_button", "wheel", "key", "text"]);
if (video.requestVideoFrameCallback) {
  const onFrame = (_, frame) => {
    frameGenerations.present(frame.rtpTimestamp, performance.now());
    updateMonitorInput();
    video.requestVideoFrameCallback(onFrame);
  };
  video.requestVideoFrameCallback(onFrame);
}
const POINTER_TYPES = new Set(["mouse_move", "mouse_button", "wheel"]);
function send(msg) {
  if (!dc || dc.readyState !== "open") return;
  // Signed in to watch: only this viewer's own stream settings go to the host.
  if (viewOnly() && msg.type !== "settings") return;
  if (POINTER_TYPES.has(msg.type)) {
    if (msg.generation === undefined) msg = { ...msg, generation: shownGeneration() };
    if (msg.generation === null) return; // no picture to point at yet
  }
  dc.send(JSON.stringify(msg));
  if (INPUT_TYPES.has(msg.type)) lastInputAt = Date.now();
}

function releaseAll() {
  heldKeys.clear();
  heldMods.clear();
  textKeys.clear();
  send({ type: "release_all" });
}

const viewport = $("viewport");
const touchCursor = $("touch-cursor");
const zoomResetBtn = $("zoom-reset");
const kbdInput = $("kbd-input");
const touchKeysBar = $("touch-keys");
const btnKbd = $("btn-kbd");

let zoom = 1;
let panX = 0;
let panY = 0;
let cursor = { x: 0.5, y: 0.5 };
let touchCursorShown = false;

// Maps a client position to 0..1 of the *video content*, accounting for the
// letterboxing introduced by object-fit: contain (and any active CSS zoom/pan).
function videoContentBox() {
  const r = video.getBoundingClientRect();
  const vw = video.videoWidth || r.width;
  const vh = video.videoHeight || r.height;
  const scale = Math.min(r.width / vw, r.height / vh);
  const cw = vw * scale, ch = vh * scale;
  const ox = r.left + (r.width - cw) / 2;
  const oy = r.top + (r.height - ch) / 2;
  return { ox, oy, cw, ch };
}

function normalize(clientX, clientY) {
  const { ox, oy, cw, ch } = videoContentBox();
  const clamp = (v) => Math.min(1, Math.max(0, v));
  return { x: clamp((clientX - ox) / (cw || 1)), y: clamp((clientY - oy) / (ch || 1)) };
}

function clampPan() {
  const vp = viewport.getBoundingClientRect();
  const minX = Math.min(0, vp.width * (1 - zoom));
  const minY = Math.min(0, vp.height * (1 - zoom));
  panX = Math.min(0, Math.max(minX, panX));
  panY = Math.min(0, Math.max(minY, panY));
}

function applyZoom() {
  if (zoom <= 1.01) {
    zoom = 1;
    panX = 0;
    panY = 0;
    video.style.transform = "";
    zoomResetBtn.hidden = true;
  } else {
    clampPan();
    video.style.transform = `translate(${panX}px, ${panY}px) scale(${zoom})`;
    zoomResetBtn.textContent = tr("viewer.zoom.reset", { zoom: zoom.toFixed(1) });
    zoomResetBtn.hidden = false;
  }
  updateTouchCursor();
}

function resetZoom() {
  zoom = 1;
  panX = 0;
  panY = 0;
  video.style.transform = "";
  zoomResetBtn.hidden = true;
  updateTouchCursor();
}
zoomResetBtn.addEventListener("click", resetZoom);

function updateTouchCursor(show = touchCursorShown) {
  touchCursorShown = show;
  const visible = show && state === "connected" && prefs.touchMode === "touchpad";
  touchCursor.hidden = !visible;
  if (!visible) return;
  const vp = viewport.getBoundingClientRect();
  const { ox, oy, cw, ch } = videoContentBox();
  touchCursor.style.left = `${ox - vp.left + cursor.x * cw}px`;
  touchCursor.style.top = `${oy - vp.top + cursor.y * ch}px`;
}

function hideTouchCursor() {
  touchCursorShown = false;
  touchCursor.hidden = true;
}

const BUTTONS = ["left", "middle", "right", "back", "forward"];

// Coalesce pointer moves to one message per animation frame.
let pendingMove = null;
function flushMove() {
  if (pendingMove) send({ type: "mouse_move", ...pendingMove });
  pendingMove = null;
}
function queueMove(pos) {
  cursor = pos;
  if (!pendingMove) requestAnimationFrame(flushMove);
  // The monitor pointed at is the one on the screen now, not when the message goes out.
  pendingMove = { ...pos, generation: shownGeneration() };
}

// Touch gesture state (separated from mouse/pen so desktop behavior is untouched).
const touches = new Map();
let touchGesture = null;
let twoFinger = null;
let longPressTimer = null;
let lastTapAt = 0;

function clearLongPress() {
  clearTimeout(longPressTimer);
  longPressTimer = null;
}

// A touch sequence, including the second tap of a drag, belongs to one screen.
function cancelTouches() {
  clearLongPress();
  touches.clear();
  touchGesture = null;
  twoFinger = null;
  lastTapAt = 0;
  pendingMove = null;
  hideTouchCursor();
}

function startLongPress(posFn) {
  clearLongPress();
  longPressTimer = setTimeout(() => {
    if (!touchGesture || touchGesture.moved || touches.size !== 1) return;
    touchGesture.longPressed = true;
    const pos = posFn();
    cursor = pos;
    send({ type: "mouse_move", ...pos });
    send({ type: "mouse_button", button: "right", down: true, ...pos });
    send({ type: "mouse_button", button: "right", down: false, ...pos });
  }, 480);
}

function touchPairInfo() {
  const [a, b] = [...touches.values()];
  const mid = { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 };
  const dist = Math.hypot(b.x - a.x, b.y - a.y) || 1;
  return { mid, dist };
}

function onTouchDown(e) {
  e.preventDefault();
  if (shownGeneration() === null) return;
  focusStageUnlessTyping();
  wakeLockScreen();
  try { video.setPointerCapture(e.pointerId); } catch (_) {}
  touches.set(e.pointerId, {
    id: e.pointerId,
    x: e.clientX,
    y: e.clientY,
    startX: e.clientX,
    startY: e.clientY,
    lastX: e.clientX,
    lastY: e.clientY,
  });

  if (touches.size === 1) {
    twoFinger = null;
    touchGesture = {
      mode: "one",
      moved: false,
      longPressed: false,
      downSent: false,
      dragging: false,
      tapDragPending: prefs.touchMode === "touchpad" && (Date.now() - lastTapAt < 280),
    };
    if (prefs.touchMode === "touchpad") updateTouchCursor(true);
    startLongPress(() => prefs.touchMode === "touchpad" ? cursor : normalize(e.clientX, e.clientY));
  } else if (touches.size === 2) {
    clearLongPress();
    if (touchGesture && (touchGesture.downSent || touchGesture.dragging)) {
      flushMove();
      send({ type: "mouse_button", button: "left", down: false, ...cursor });
    }
    touchGesture = null;
    const { mid, dist } = touchPairInfo();
    twoFinger = {
      startDist: dist,
      startMid: mid,
      prevMid: mid,
      startZoom: zoom,
      startPanX: panX,
      startPanY: panY,
      mode: null,
    };
  }
}

function onTouchMove(e) {
  const t = touches.get(e.pointerId);
  if (!t) return;
  t.x = e.clientX;
  t.y = e.clientY;

  if (touches.size === 2 && twoFinger) {
    const { mid, dist } = touchPairInfo();
    if (!twoFinger.mode) {
      const distDelta = Math.abs(dist - twoFinger.startDist);
      const scaleRatio = Math.abs(dist / twoFinger.startDist - 1);
      const midDelta = Math.hypot(mid.x - twoFinger.startMid.x, mid.y - twoFinger.startMid.y);
      if (distDelta > 18 && scaleRatio > 0.12 && distDelta >= midDelta * 0.8) twoFinger.mode = "pinch";
      else if (midDelta > 12 && distDelta <= 14) twoFinger.mode = "scroll";
    }
    if (twoFinger.mode === "pinch" && prefs.view !== "actual") {
      const vp = viewport.getBoundingClientRect();
      const newZoom = Math.min(5, Math.max(1, twoFinger.startZoom * (dist / twoFinger.startDist)));
      const cx = (twoFinger.startMid.x - vp.left - twoFinger.startPanX) / twoFinger.startZoom;
      const cy = (twoFinger.startMid.y - vp.top - twoFinger.startPanY) / twoFinger.startZoom;
      zoom = newZoom;
      panX = (mid.x - vp.left) - cx * zoom;
      panY = (mid.y - vp.top) - cy * zoom;
      applyZoom();
    } else if (twoFinger.mode === "scroll") {
      const dir = prefs.invertWheel ? -1 : 1;
      const dx = (twoFinger.prevMid.x - mid.x) * 2.5 * dir;
      const dy = (twoFinger.prevMid.y - mid.y) * 2.5 * dir;
      if (dx !== 0 || dy !== 0) send({ type: "wheel", dx, dy });
    }
    twoFinger.prevMid = mid;
    return;
  }

  if (touches.size !== 1 || !touchGesture || touchGesture.mode !== "one") return;
  const dx = e.clientX - t.lastX;
  const dy = e.clientY - t.lastY;
  t.lastX = e.clientX;
  t.lastY = e.clientY;

  if (!touchGesture.moved && Math.hypot(e.clientX - t.startX, e.clientY - t.startY) > 7) {
    touchGesture.moved = true;
    clearLongPress();
    if (prefs.touchMode === "direct") {
      const p0 = normalize(t.startX, t.startY);
      cursor = p0;
      send({ type: "mouse_move", ...p0 });
      send({ type: "mouse_button", button: "left", down: true, ...p0 });
      touchGesture.downSent = true;
    } else if (touchGesture.tapDragPending) {
      send({ type: "mouse_button", button: "left", down: true, ...cursor });
      touchGesture.dragging = true;
    }
  }

  if (!touchGesture.moved || touchGesture.longPressed) return;

  if (prefs.touchMode === "touchpad") {
    const { cw, ch } = videoContentBox();
    const gain = 1.35;
    const clamp = (v) => Math.min(1, Math.max(0, v));
    const next = {
      x: clamp(cursor.x + (dx * gain) / (cw || 1)),
      y: clamp(cursor.y + (dy * gain) / (ch || 1)),
    };
    queueMove(next);
    updateTouchCursor(true);
  } else {
    queueMove(normalize(e.clientX, e.clientY));
  }
}

function onTouchUp(e, cancelled = false) {
  if (!touches.delete(e.pointerId)) return;
  clearLongPress();
  if (!cancelled && touchGesture && touchGesture.mode === "one" && !touchGesture.longPressed) {
    if (touchGesture.dragging || touchGesture.downSent) {
      flushMove();
      send({ type: "mouse_button", button: "left", down: false, ...cursor });
    } else if (!touchGesture.moved) {
      if (prefs.touchMode === "direct") cursor = normalize(e.clientX, e.clientY);
      send({ type: "mouse_move", ...cursor });
      send({ type: "mouse_button", button: "left", down: true, ...cursor });
      send({ type: "mouse_button", button: "left", down: false, ...cursor });
      if (prefs.touchMode === "touchpad") {
        lastTapAt = Date.now();
        updateTouchCursor(true);
      }
    }
  }
  if (touches.size < 2) twoFinger = null;
  if (touches.size === 0) touchGesture = null;
}

video.addEventListener("pointermove", (e) => {
  if (e.pointerType === "touch") { onTouchMove(e); return; }
  hideTouchCursor();
  queueMove(normalize(e.clientX, e.clientY));
});
video.addEventListener("pointerdown", (e) => {
  if (e.pointerType === "touch") { onTouchDown(e); return; }
  e.preventDefault();
  stage.focus();
  wakeLockScreen();
  video.setPointerCapture(e.pointerId);
  const button = BUTTONS[e.button];
  if (!button) return;
  pendingMove = null;
  const pos = normalize(e.clientX, e.clientY);
  cursor = pos;
  send({ type: "mouse_button", button, down: true, ...pos });
});
video.addEventListener("pointerup", (e) => {
  if (e.pointerType === "touch") { e.preventDefault(); onTouchUp(e, false); return; }
  e.preventDefault();
  const button = BUTTONS[e.button];
  if (!button) return;
  flushMove();
  const pos = normalize(e.clientX, e.clientY);
  cursor = pos;
  send({ type: "mouse_button", button, down: false, ...pos });
});
video.addEventListener("pointercancel", (e) => {
  if (e.pointerType === "touch") onTouchUp(e, true);
});
video.addEventListener("contextmenu", (e) => e.preventDefault());
// Clicks next to the picture (letterbox, the locked notice) still mean "control the host";
// clicks on the toolbar don't.
stage.addEventListener("pointerdown", (e) => {
  if (aiPanel.contains(e.target)) return;
  if (!toolbar.contains(e.target) && !notch.contains(e.target)) copyPendingHostText();
  if (e.target === video || toolbar.contains(e.target) || notch.contains(e.target)) return;
  stage.focus({ preventScroll: true });
  wakeLockScreen();
});
video.addEventListener("wheel", (e) => {
  e.preventDefault();
  // Normalize to "120 per notch" units: lines ≈ 40px, pages ≈ 800px.
  const k = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 800 : 1;
  const dir = prefs.invertWheel ? -1 : 1;
  send({ type: "wheel", dx: e.deltaX * k * dir, dy: e.deltaY * k * dir });
}, { passive: false });

// ---------------------------------------------------------------- on-screen touch keyboard

const stickyMods = new Set();
let touchKbdOpen = false;
let kbdComposing = false;

function positionTouchKeys() {
  if (!touchKbdOpen) return;
  const vv = window.visualViewport;
  if (!vv) { touchKeysBar.style.bottom = ""; return; }
  const covered = Math.max(0, window.innerHeight - vv.height - vv.offsetTop);
  touchKeysBar.style.bottom = `${covered + 12}px`;
}

function clearStickyMods() {
  if (!stickyMods.size) return;
  stickyMods.clear();
  for (const b of touchKeysBar.querySelectorAll("button[data-mod]")) {
    b.setAttribute("aria-pressed", "false");
  }
}

function sendTouchKey(code) {
  for (const m of stickyMods) send({ type: "key", code: m, down: true });
  send({ type: "key", code, down: true });
  send({ type: "key", code, down: false });
  for (const m of [...stickyMods].reverse()) send({ type: "key", code: m, down: false });
  clearStickyMods();
}

function charToCode(ch) {
  if (/^[a-zA-Z]$/.test(ch)) return `Key${ch.toUpperCase()}`;
  if (/^[0-9]$/.test(ch)) return `Digit${ch}`;
  if (ch === " ") return "Space";
  return null;
}

function sendTouchText(text) {
  if (!text) return;
  if (stickyMods.size > 0 && text.length === 1) {
    const code = charToCode(text);
    if (code) { sendTouchKey(code); return; }
  }
  send({ type: "text", text });
}

function resetKbdInput() {
  // Keep a leading space so Backspace on Android/iOS always has something to delete.
  kbdInput.value = " ";
  try { kbdInput.setSelectionRange(1, 1); } catch (_) {}
}

function openTouchKeyboard() {
  if (state !== "connected") return;
  closePopovers();
  touchKbdOpen = true;
  touchKeysBar.hidden = false;
  btnKbd.setAttribute("aria-pressed", "true");
  resetKbdInput();
  kbdInput.focus({ preventScroll: true });
  positionTouchKeys();
}

function closeTouchKeyboard() {
  if (!touchKbdOpen && touchKeysBar.hidden) return;
  touchKbdOpen = false;
  touchKeysBar.hidden = true;
  touchKeysBar.style.bottom = "";
  btnKbd.setAttribute("aria-pressed", "false");
  clearStickyMods();
  if (document.activeElement === kbdInput) kbdInput.blur();
}

btnKbd.addEventListener("click", () => {
  if (touchKbdOpen) closeTouchKeyboard();
  else openTouchKeyboard();
});

touchKeysBar.addEventListener("pointerdown", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  e.preventDefault(); // Keep focus on #kbd-input so the soft keyboard stays open.
  if (b.id === "touch-keys-close") { closeTouchKeyboard(); return; }
  if (b.dataset.mod) {
    const mod = b.dataset.mod;
    const on = !stickyMods.has(mod);
    if (on) stickyMods.add(mod);
    else stickyMods.delete(mod);
    b.setAttribute("aria-pressed", String(on));
    return;
  }
  if (b.dataset.key) sendTouchKey(b.dataset.key);
});

const KBD_NAV_KEYS = new Set([
  "Escape", "Tab", "Backspace", "Enter", "Delete", "Home", "End",
  "PageUp", "PageDown", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown",
]);

kbdInput.addEventListener("keydown", (e) => {
  if (e.isComposing || kbdComposing) return;
  const code = KBD_NAV_KEYS.has(e.code) ? e.code : KBD_NAV_KEYS.has(e.key) ? e.key : null;
  if (!code) return;
  e.preventDefault();
  sendTouchKey(code);
});

kbdInput.addEventListener("compositionstart", () => { kbdComposing = true; });
kbdInput.addEventListener("compositionend", (e) => {
  kbdComposing = false;
  if (e.data) sendTouchText(e.data);
  resetKbdInput();
});

kbdInput.addEventListener("beforeinput", (e) => {
  if (kbdComposing || e.isComposing) return;
  if (e.inputType === "insertText" && e.data) {
    e.preventDefault();
    sendTouchText(e.data);
  } else if (e.inputType === "insertLineBreak" || e.inputType === "insertParagraph") {
    e.preventDefault();
    sendTouchKey("Enter");
  } else if (e.inputType === "deleteContentBackward") {
    e.preventDefault();
    sendTouchKey("Backspace");
  }
});

kbdInput.addEventListener("input", () => {
  if (kbdComposing) return;
  const val = kbdInput.value;
  if (val.length > 1) {
    const text = val.startsWith(" ") ? val.slice(1) : val;
    if (text) sendTouchText(text);
  } else if (val.length === 0) {
    sendTouchKey("Backspace");
  }
  resetKbdInput();
});

if (window.visualViewport) {
  window.visualViewport.addEventListener("resize", positionTouchKeys);
  window.visualViewport.addEventListener("scroll", positionTouchKeys);
}

// Keyboard goes to the host only while the remote screen itself has focus, not the toolbar.
// Only keys pressed here are released here: a toolbar button that hands focus back on
// Enter must not leave the host a stray key-up.
const forHost = (e) => e.target === stage;
const heldKeys = new Set();
stage.addEventListener("keydown", (e) => {
  if (!forHost(e) || e.isComposing) return;
  copyPendingHostText();
  if (prefs.keyboard === "text" && textKeyDown(e)) return;
  if (!e.code) { typeKeyWithoutCode(e); return; }
  if (e.repeat && e.code.startsWith("Shift")) { e.preventDefault(); return; }
  heldKeys.add(e.code);
  // A paste shortcut: let the browser fire its paste event (that is how a page gets the
  // clipboard without asking), send that text to the host, then the key. See onPaste.
  if (!e.repeat && isPasteKey(e) && syncsClipboard()) { holdPasteKey(e.code); return; }
  e.preventDefault();
  send({ type: "key", code: e.code, down: true });
});
// Some keyboards (IME, dead keys, some mobile keyboards) send no physical code. There is no
// key to press on the host, so type the character itself when there is one.
function typeKeyWithoutCode(e) {
  if ([...e.key].length !== 1 || e.ctrlKey || e.metaKey) return;
  e.preventDefault();
  send({ type: "text", text: e.key });
}
stage.addEventListener("keyup", (e) => {
  if (!forHost(e)) return;
  if (textKeyUp(e)) { e.preventDefault(); return; }
  if (!heldKeys.delete(e.code)) return;
  e.preventDefault();
  if (pasteHold && pasteHold.code === e.code) { pasteHold.released = true; return; }
  send({ type: "key", code: e.code, down: false });
});
// "Direct text" keyboard mode (prefs.keyboard === "text"): a key that types a character in
// this computer's layout sends that character ({"type":"text"}), which the host types as
// Unicode whatever its own layout is. Everything else (Enter, arrows, F-keys, Space, the
// numpad, and any key with Ctrl, Alt or Win/Cmd held) goes as a physical key, as in
// Hardware mode. Modifiers wait until a physical key needs them, so Shift or AltGr
// held for a character never reaches the host; one pressed and released alone is sent then.
// Caps Lock stays here. The host types each character with a key of its own layout where it
// has one, and as a Unicode character where it hasn't.
const MODIFIERS = new Set(["ShiftLeft", "ShiftRight", "ControlLeft", "ControlRight", "AltLeft", "AltRight", "MetaLeft", "MetaRight"]);
const isMac = /Mac|iPhone|iPad/.test(navigator.platform || "");
const heldMods = new Map(); // code → { sent, used }
const textKeys = new Set(); // keys whose press was sent as text: their key-up is dropped

function typesText(e) {
  if ([...e.key].length !== 1 || e.code === "Space" || e.code.startsWith("Numpad")) return false;
  // AltGr (Ctrl+Alt on Windows) and the Mac's Option are how layouts reach more characters.
  const altGr = e.getModifierState("AltGraph");
  if (e.metaKey || (e.ctrlKey && !altGr)) return false;
  return !e.altKey || altGr || isMac;
}

function flushMods() {
  for (const [code, m] of heldMods) {
    if (!m.sent) { m.sent = true; send({ type: "key", code, down: true }); }
  }
}

// True when the key was handled here.
function textKeyDown(e) {
  if (MODIFIERS.has(e.code)) {
    e.preventDefault();
    if (!heldMods.has(e.code)) heldMods.set(e.code, { sent: false, used: false });
    return true;
  }
  // The first half of a dead-key accent: the next key brings the accented character.
  // Caps Lock already shows in the characters this computer types; on the host it would
  // flip them again.
  if (e.key === "Dead" || e.code === "CapsLock") { e.preventDefault(); textKeys.add(e.code); return true; }
  if (typesText(e)) {
    e.preventDefault();
    heldMods.forEach((m) => { m.used = true; });
    textKeys.add(e.code);
    send({ type: "text", text: e.key });
    return true;
  }
  flushMods();
  heldMods.forEach((m) => { m.used = true; });
  return false;
}

function textKeyUp(e) {
  if (textKeys.delete(e.code)) return true;
  const m = heldMods.get(e.code);
  if (!m) return false;
  heldMods.delete(e.code);
  if (m.sent) send({ type: "key", code: e.code, down: false });
  // Pressed and released alone (the Windows key, Alt for a menu): send it now.
  else if (!m.used) { send({ type: "key", code: e.code, down: true }); send({ type: "key", code: e.code, down: false }); }
  return true;
}

// Never leave keys stuck on the host when the browser loses focus.
stage.addEventListener("blur", releaseAll);
window.addEventListener("blur", releaseAll);
document.addEventListener("visibilitychange", () => { if (document.hidden) releaseAll(); });


// ---------------------------------------------------------------- clipboard
//
// Text only, both ways, over the control channel ({"type":"clipboard","text":..,"more":..},
// split into parts like the host does).
// * Host → here: the host sends its text whenever it changes. It goes onto this computer's
//   clipboard with the async Clipboard API (HTTPS or localhost only) or, failing that, a
//   copy command, which browsers allow only right after a click or key press: the text then
//   waits (amber dot) and is copied at the next click or key on the remote screen.
// * Here → host: Ctrl+V (Cmd+V, Shift+Insert) on the remote screen lets the browser's own
//   paste event deliver the local clipboard, which works on plain HTTP too and asks
//   nothing; that text is put on the host's clipboard before the key is sent. Where the
//   browser already allows reading the clipboard, it is also sent when this page gets focus,
//   so the host's own paste menus have it as well.

const CHUNK = 8 * 1024; // characters per message; matches the agent
const MAX_CLIP = 1024 * 1024; // bytes, the agent ignores bigger texts
const AUTO_KEY = "dalker.clipboard.auto";
const secureClipboard = window.isSecureContext && !!(navigator.clipboard && navigator.clipboard.writeText);
const clip = {
  available: null,   // null until the host says
  reason: "",
  auto: true,
  hostText: null,    // last text the host sent
  synced: null,      // text both sides are known to have
  pending: null,     // host text not on this computer's clipboard yet
  incoming: "",
  lastRead: null,
};
try { clip.auto = localStorage.getItem(AUTO_KEY) !== "off"; } catch (_) {}
$("clip-auto").checked = clip.auto;
$("clip-read").hidden = !(window.isSecureContext && navigator.clipboard && navigator.clipboard.readText);

const normalizeEol = (t) => t.replace(/\r\n?/g, "\n");
const syncsClipboard = () => clip.auto && clip.available === true && !!dc && dc.readyState === "open";

function onHostMessage(data) {
  let msg;
  try { msg = JSON.parse(data); } catch (_) { return; }
  if (msg.type === "clipboard_status") {
    clip.available = !!msg.available;
    clip.reason = msg.reason || "";
    renderClip();
  } else if (msg.type === "settings_applied") {
    applied = msg;
    // The host's limits can change while connected (Dalker Settings on the host). The choices
    // here are shares of them, so ask again for the same shares of the new limits.
    const h = hostStream();
    if (h && msg.max_fps && (h.max_fps !== msg.max_fps || h.max_bitrate_kbps !== msg.max_bitrate_kbps)) {
      Object.assign(h, { max_fps: msg.max_fps, max_bitrate_kbps: msg.max_bitrate_kbps, max_downscale: msg.max_downscale });
      sendStreamSettings();
    }
    renderSettings();
  } else if (msg.type === "monitor_frame") {
    frameGenerations.announce(msg.generation, msg.rtp, performance.now());
    updateMonitorInput();
  } else if (msg.type === "encoder") {
    hostEncoder = { name: String(msg.name || ""), hardware: !!msg.hardware };
    renderEncoder();
  } else if (msg.type === "session_end") {
    // The host is about to close the session; the channel closes next (see sessionEnded).
    endReason = msg.reason || "";
  } else if (msg.type === "clipboard") {
    clip.incoming += msg.text || "";
    if (msg.more) return;
    const text = normalizeEol(clip.incoming);
    clip.incoming = "";
    onHostText(text);
  }
}

function onHostText(text) {
  clip.hostText = text;
  if (document.activeElement !== $("clip-text")) $("clip-text").value = text;
  if (text === clip.synced || !clip.auto) { renderClip(); return; }
  clip.pending = text;
  renderClip();
  copyPendingHostText();
}

// Puts pending host text on this computer's clipboard, if the browser lets us right now.
function copyPendingHostText() {
  const text = clip.pending;
  if (text === null || !clip.auto) return;
  if (copyWithCommand(text)) { copied(text); return; }
  if (secureClipboard && document.hasFocus()) {
    navigator.clipboard.writeText(text).then(() => { if (clip.pending === text) copied(text); }, () => {});
  }
}

function copied(text) {
  clip.pending = null;
  clip.synced = text;
  renderClip(true);
}

// document.execCommand("copy") works on plain HTTP, but only shortly after a user gesture.
let copyText = null;
document.addEventListener("copy", (e) => {
  if (copyText === null) return;
  e.clipboardData.setData("text/plain", copyText);
  e.preventDefault();
});
function copyWithCommand(text) {
  if (navigator.userActivation && !navigator.userActivation.isActive) return false;
  copyText = text;
  let ok = false;
  try { ok = document.execCommand("copy"); } catch (_) {}
  copyText = null;
  return ok;
}

// Sends this computer's text to the host's clipboard. Returns false when it wasn't sent.
function sendClipboard(text) {
  text = normalizeEol(text);
  if (!dc || dc.readyState !== "open" || clip.available !== true) return false;
  if (new Blob([text]).size > MAX_CLIP) {
    flashNote(tr("viewer.clip.tooLarge"));
    return false;
  }
  const parts = Array.from(text);
  if (parts.length === 0) {
    send({ type: "clipboard", text: "", more: false });
  } else {
    for (let i = 0; i < parts.length; i += CHUNK) {
      send({ type: "clipboard", text: parts.slice(i, i + CHUNK).join(""), more: i + CHUNK < parts.length });
    }
  }
  clip.synced = text;
  clip.pending = null;
  renderClip(true);
  return true;
}

const isPasteKey = (e) =>
  (e.code === "KeyV" && (e.ctrlKey || e.metaKey) && !e.altKey) || (e.code === "Insert" && e.shiftKey);

// The paste key waits for the browser's paste event (it follows the keydown at once), so
// the host gets the text before the key. Browsers that fire none still get the key.
let pasteHold = null;
function holdPasteKey(code) {
  releasePasteKey();
  pasteHold = { code, released: false, timer: setTimeout(releasePasteKey, 250) };
}
function releasePasteKey() {
  if (!pasteHold) return;
  const { code, released, timer } = pasteHold;
  clearTimeout(timer);
  pasteHold = null;
  send({ type: "key", code, down: true });
  if (released) send({ type: "key", code, down: false });
}
document.addEventListener("paste", (e) => {
  if (!pasteHold) return;
  e.preventDefault();
  const text = e.clipboardData && e.clipboardData.getData("text/plain");
  if (text) { clip.lastRead = normalizeEol(text); sendClipboard(text); }
  releasePasteKey();
}, true);

// Coming back to the page (after copying something elsewhere): send the new text if the
// browser already allows reading the clipboard. Never asks for that permission itself.
async function readOnFocus() {
  copyPendingHostText();
  // Text the host copied and this computer hasn't got yet is newer: keep it.
  if (clip.pending !== null) return;
  if (!syncsClipboard() || !window.isSecureContext || !navigator.clipboard || !navigator.clipboard.readText) return;
  try {
    const perm = await navigator.permissions.query({ name: "clipboard-read" });
    if (perm.state !== "granted") return;
    const text = normalizeEol(await navigator.clipboard.readText());
    // Only what changed here since the last look: don't undo a copy made on the host.
    if (text && text !== clip.lastRead && text !== clip.synced) sendClipboard(text);
    clip.lastRead = text;
  } catch (_) { /* not allowed or not supported (Firefox): Ctrl+V still works */ }
}
window.addEventListener("focus", readOnFocus);

function setClipAuto(on) {
  clip.auto = on;
  $("clip-auto").checked = $("set-clip").checked = on;
  try { localStorage.setItem(AUTO_KEY, clip.auto ? "on" : "off"); } catch (_) {}
  if (!clip.auto) clip.pending = null;
  renderClip();
}
$("clip-auto").addEventListener("change", (e) => setClipAuto(e.target.checked));
$("clip-send").addEventListener("click", () => {
  if (sendClipboard($("clip-text").value)) flashNote(tr("viewer.clip.sent"));
});
$("clip-copy").addEventListener("click", async () => {
  const text = $("clip-text").value;
  let ok = copyWithCommand(text);
  if (!ok && secureClipboard) ok = await navigator.clipboard.writeText(text).then(() => true, () => false);
  if (ok) { if (text === clip.pending) clip.pending = null; clip.synced = text; renderClip(true); flashNote(tr("viewer.clip.copied")); }
  else { $("clip-text").select(); flashNote(tr("viewer.clip.copyBlocked")); }
});
$("clip-read").addEventListener("click", async () => {
  try {
    const text = await navigator.clipboard.readText();
    $("clip-text").value = text;
    clip.lastRead = normalizeEol(text);
    if (sendClipboard(text)) flashNote(tr("viewer.clip.readSent"));
  } catch (_) {
    flashNote(tr("viewer.clip.readBlocked"));
  }
});

let noteTimer = null;
function flashNote(text) {
  clearTimeout(noteTimer);
  $("clip-note").textContent = text;
  noteTimer = setTimeout(() => { noteTimer = null; renderClip(); }, 4000);
}

function renderClip(flash = false) {
  const btn = $("btn-clip");
  let cls, badge, title, note;
  if (clip.available === false) {
    cls = "unavailable"; badge = tr("viewer.clip.badgeUnavailable");
    title = tr("viewer.clip.titleUnavailable");
    // The reason comes from the host, in English.
    note = clip.reason ? tr("viewer.clip.noteUnavailableWhy", { reason: clip.reason }) : tr("viewer.clip.noteUnavailable");
  } else if (clip.available === null) {
    cls = "off"; badge = "…"; title = tr("viewer.clip.title"); note = tr("viewer.clip.noteWaiting");
  } else if (!clip.auto) {
    cls = "off"; badge = tr("viewer.clip.badgeOff"); title = tr("viewer.clip.titleOff");
    note = tr("viewer.clip.noteOff");
  } else if (clip.pending !== null) {
    cls = "pending"; badge = tr("viewer.clip.badgeWaiting"); title = tr("viewer.clip.titlePending");
    note = tr("viewer.clip.notePending");
  } else {
    cls = "synced"; badge = tr("viewer.clip.badgeSynced"); title = tr("viewer.clip.titleSynced");
    note = tr("viewer.clip.noteSynced");
    if (!window.isSecureContext) note += " " + tr("viewer.clip.noteInsecure");
  }
  btn.className = `icon clip session-only ${cls}`;
  btn.title = title;
  $("clip-badge").textContent = badge;
  $("clip-badge").className = `badge ${{ synced: "good", pending: "fair", unavailable: "poor", off: "off" }[cls]}`;
  if (!noteTimer) $("clip-note").textContent = note;
  const live = clip.available === true;
  $("clip-send").disabled = !live;
  $("clip-read").disabled = !live;
  if (flash) {
    btn.classList.remove("flash");
    void btn.offsetWidth;
    btn.classList.add("flash");
  }
}

function resetClip() {
  if (pasteHold) { clearTimeout(pasteHold.timer); pasteHold = null; }
  Object.assign(clip, { available: null, reason: "", hostText: null, synced: null, pending: null, incoming: "" });
  renderClip();
}
renderClip();

// ---------------------------------------------------------------- settings
//
// Stream settings go to the host for this viewer only ({"type":"settings",...}); the host
// caps them at its own limits (info.stream) and answers with what it applied. They are
// relative to those limits (a share of the host's bitrate, a divisor of its resolution), so
// one saved choice suits every host. The view, keyboard mode and clipboard sync only change
// this browser.

const SETTINGS_KEY = "dalker.settings";
const DEFAULTS = { fps: 0, bw: 1, scale: 1, view: "fit", keyboard: "hardware", touchMode: "touchpad", invertWheel: false, keepAlive: false, keepAliveSec: 60, autoHide: false }; // fps 0 = the host's maximum
const AWAKE_CHOICES = [30, 60, 120, 300];
let prefs = { ...DEFAULTS };
let applied = null; // the host's last settings_applied
try { Object.assign(prefs, JSON.parse(localStorage.getItem(SETTINGS_KEY) || "{}")); } catch (_) {}

function savePrefs() {
  try { localStorage.setItem(SETTINGS_KEY, JSON.stringify(prefs)); } catch (_) {}
}

const hostStream = () => (info && info.stream) || null;
const mbit = (kbps) => `${+(kbps / 1000).toFixed(kbps < 1000 ? 2 : 1)}`;

function fpsChoices(max) {
  const list = [10, 15, 30, 60, 120].filter((v) => v < max);
  return [...list.slice(-3), max];
}

function streamRequest() {
  const h = hostStream();
  if (!h) return null;
  const req = { type: "settings" };
  if (prefs.fps) req.fps = Math.min(prefs.fps, h.max_fps);
  if (prefs.bw > 1) req.bitrate_kbps = Math.round(h.max_bitrate_kbps / prefs.bw);
  if (prefs.scale > 1) req.downscale = Math.min(prefs.scale, h.max_downscale || 1);
  return req;
}

function sendStreamSettings() {
  const req = streamRequest();
  if (req) send(req);
}

// A segmented control: options are [value, label, title?].
function renderSeg(id, options, current, onPick) {
  $(id).replaceChildren(...options.map(([value, label, title]) => {
    const b = document.createElement("button");
    b.type = "button";
    b.setAttribute("role", "radio");
    b.setAttribute("aria-checked", String(value === current));
    b.textContent = label;
    if (title) b.title = title;
    b.addEventListener("click", () => { onPick(value); savePrefs(); renderSettings(); });
    return b;
  }));
}

function renderSettings() {
  const h = hostStream();
  $("set-stream").hidden = !h;
  $("set-old").hidden = !!h;
  if (h) {
    const max = h.max_fps;
    const fps = prefs.fps && prefs.fps < max ? prefs.fps : max;
    $("set-fps-max").textContent = tr("viewer.set.fpsMax", { n: max });
    renderSeg("set-fps", fpsChoices(max).map((v) => [v, `${v}`, tr("viewer.set.fpsChoice", { n: v })]), fps,
      (v) => { prefs.fps = v >= max ? 0 : v; sendStreamSettings(); });
    renderSeg("set-bw", [1, 2, 4, 8].map((d) => [d, mbit(h.max_bitrate_kbps / d), tr("viewer.set.bwChoice", { n: mbit(h.max_bitrate_kbps / d) })]), prefs.bw,
      (v) => { prefs.bw = v; sendStreamSettings(); });
    const scales = [1, 2, 3].filter((d) => d <= (h.max_downscale || 1));
    renderSeg("set-scale", scales.map((d) => [d, `${Math.round(100 / d)}%`, d === 1 ? tr("viewer.set.scaleFull") : tr("viewer.set.scalePart", { n: d })]),
      Math.min(prefs.scale, scales[scales.length - 1]), (v) => { prefs.scale = v; sendStreamSettings(); });
  }
  renderSeg("set-view", [["fit", tr("viewer.set.fit")], ["actual", tr("viewer.set.actual"), tr("viewer.set.actualTitle")]], prefs.view,
    (v) => { prefs.view = v; applyView(); });
  renderSeg("set-touch", [
    ["touchpad", tr("viewer.set.touchpad"), tr("viewer.set.touchpadTitle")],
    ["direct", tr("viewer.set.touchDirect"), tr("viewer.set.touchDirectTitle")],
  ], prefs.touchMode, (v) => { prefs.touchMode = v; updateTouchCursor(v === "touchpad"); });
  renderKeyboardMode("set-kbd");
  $("set-clip").checked = clip.auto;
  $("set-wheel").checked = prefs.invertWheel;
  $("set-awake").checked = prefs.keepAlive;
  $("set-autohide").checked = prefs.autoHide;
  $("set-awake-row").hidden = !prefs.keepAlive;
  renderSeg("set-awake-sec", AWAKE_CHOICES.map((v) => [v, v < 60 ? tr("viewer.set.seconds", { n: v }) : tr("viewer.set.minutes", { n: v / 60 }), tr("viewer.set.awakeChoice", { n: v })]),
    prefs.keepAliveSec, (v) => { prefs.keepAliveSec = v; });

  const live = !!dc && dc.readyState === "open";
  const badge = $("set-badge");
  if (live && applied) {
    const p = { fps: applied.fps, mbit: mbit(applied.bitrate_kbps), n: applied.downscale };
    $("set-applied").textContent = tr(applied.downscale > 1 ? "viewer.set.appliedScaled" : "viewer.set.applied", p);
    badge.textContent = tr("viewer.set.appliedBadge"); badge.className = "badge good"; badge.hidden = false;
  } else {
    $("set-applied").textContent = live || !h ? "" : tr("viewer.set.whenConnected");
    badge.hidden = true;
  }
}

// "1:1 pixels": one stream pixel per device pixel, scrolling when larger than the window.
function applyView() {
  const actual = prefs.view === "actual" && video.videoWidth > 0;
  stage.classList.toggle("actual", actual);
  const dpr = window.devicePixelRatio || 1;
  video.style.width = actual ? `${video.videoWidth / dpr}px` : "";
  video.style.height = actual ? `${video.videoHeight / dpr}px` : "";
  if (actual) resetZoom();
  else applyZoom();
}
video.addEventListener("resize", applyView);
window.addEventListener("resize", applyView);

$("set-clip").addEventListener("change", (e) => setClipAuto(e.target.checked));
$("set-wheel").addEventListener("change", (e) => { prefs.invertWheel = e.target.checked; savePrefs(); });
$("set-awake").addEventListener("change", (e) => { prefs.keepAlive = e.target.checked; savePrefs(); renderSettings(); });
$("set-autohide").addEventListener("change", (e) => { prefs.autoHide = e.target.checked; savePrefs(); applyAutoHide(); });

// The keyboard mode is in Settings and in the keys menu.
function renderKeyboardMode(id) {
  renderSeg(id, [
    ["hardware", tr("viewer.set.hardware"), tr("viewer.set.hardwareTitle")],
    ["text", tr("viewer.set.text"), tr("viewer.set.textTitle")],
  ], prefs.keyboard, (v) => { prefs.keyboard = v; releaseAll(); renderKeyboardMode("keys-kbd"); });
}
renderKeyboardMode("keys-kbd");

// "Prevent host sleep": after keepAliveSec without input from here, press F15 on the host,
// a key apps leave alone but that counts as activity, so the host doesn't lock or sleep.
setInterval(() => {
  if (!prefs.keepAlive || !dc || dc.readyState !== "open") return;
  if (Date.now() - lastInputAt < prefs.keepAliveSec * 1000 - 500) return;
  send({ type: "key", code: "F15", down: true });
  send({ type: "key", code: "F15", down: false });
}, 5000);
$("set-reset").addEventListener("click", () => {
  prefs = { ...DEFAULTS };
  savePrefs();
  applyView();
  sendStreamSettings();
  setClipAuto(true);
  applyAutoHide();
  renderSettings();
  renderKeyboardMode("keys-kbd");
});
$("set-done").addEventListener("click", () => { closePopover("pop-settings"); stage.focus({ preventScroll: true }); });

// "Auto-hide the toolbar": while connected, the toolbar folds into the notch after a few
// seconds without the pointer near it, and comes back when the pointer reaches the top edge of
// the screen (or leaves the page through it) or on a tap of the notch. It stays while a menu is
// open, while it has keyboard focus and while it is being dragged. Folding it away by hand
// keeps it folded until the notch is clicked.

const AUTO_HIDE_MS = 3000;
const NEAR_PX = 48; // how close counts as "near" the bar
const EDGE_PX = 6; // the strip along the top edge that brings it back
let autoHidden = false;
let autoHideTimer = 0;
let pointerNear = false;

function toolbarBusy() {
  return pointerNear || !!drag || toolbar.matches(":hover") || toolbar.contains(document.activeElement) ||
    Object.keys(POPOVERS).some((id) => !$(id).hidden);
}

function scheduleAutoHide() {
  clearTimeout(autoHideTimer);
  if (!prefs.autoHide || state !== "connected" || toolbar.hidden) return;
  autoHideTimer = setTimeout(() => {
    if (toolbarBusy()) { scheduleAutoHide(); return; }
    autoHidden = true;
    collapseToolbar();
  }, AUTO_HIDE_MS);
}

// Called when the setting or the connection changes.
function applyAutoHide() {
  if (prefs.autoHide && state === "connected") { scheduleAutoHide(); return; }
  clearTimeout(autoHideTimer);
  if (autoHidden) showToolbar();
}

function nearBar(x, y) {
  const r = toolbar.querySelector(".bar").getBoundingClientRect();
  const dx = Math.max(r.left - x, 0, x - r.right);
  const dy = Math.max(r.top - y, 0, y - r.bottom);
  return Math.hypot(dx, dy) <= NEAR_PX;
}

document.addEventListener("pointermove", (e) => {
  if (!prefs.autoHide) return;
  // A finger on the screen is controlling the host, not looking for the toolbar.
  if (e.pointerType === "touch") { pointerNear = false; return; }
  if (autoHidden) {
    if (e.clientY - stage.getBoundingClientRect().top <= EDGE_PX) showToolbar();
    return;
  }
  if (toolbar.hidden) return;
  pointerNear = nearBar(e.clientX, e.clientY);
  if (pointerNear) scheduleAutoHide();
}, true);
// A quick flick out of the window can skip the top strip; leaving through the top counts too.
document.documentElement.addEventListener("pointerleave", (e) => {
  pointerNear = false;
  if (prefs.autoHide && autoHidden && e.pointerType !== "touch" && e.clientY <= 0) showToolbar();
});
// Using the toolbar restarts the countdown.
toolbar.addEventListener("pointerdown", scheduleAutoHide);
toolbar.addEventListener("focusout", scheduleAutoHide);

// ---------------------------------------------------------------- file transfer
//
// A second DataChannel, "files" (protocol: the agent's files.rs). Uploads (drop files on
// the screen or in the panel, or pick them) go to the signed-in user's Downloads folder on
// the host under a free name, one file at a time. Downloads come from that user's home
// folder, browsed in the panel, and are saved through the browser when complete.

const FCHUNK = 60 * 1024;            // file bytes per message; matches the agent
const UP_WINDOW = 8 * 1024 * 1024;   // upload bytes sent but not yet written on the host
const BUF_HIGH = 1024 * 1024;        // channel buffer above which uploads wait
const READ_BLOCK = 16 * FCHUNK;      // bytes read from the local file at a time
let fdc = null;
const fileHost = { status: null, reason: "", user: "", home: "", downloads: "", cwd: "", listing: null, browsing: false, hidden: false };
let xfers = [];                      // newest first
let nextXferId = 1;
let xferTimer = null;
let wakers = [];

const fsend = (msg) => { if (fdc && fdc.readyState === "open") fdc.send(JSON.stringify(msg)); };
const filesReady = () => fileHost.status === "ready" && !!fdc && fdc.readyState === "open";
const activeXfers = () => xfers.filter((t) => t.state === "running" || t.state === "starting" || t.state === "queued");
const sep = () => (/^[A-Za-z]:\\/.test(fileHost.home) ? "\\" : "/");

function fmtBytes(n) {
  if (!(n >= 0)) return "–";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1000 && i < u.length - 1) { n /= 1000; i++; }
  return `${n >= 100 || i === 0 ? I18N.number(n) : I18N.number(n, 1, 1)} ${u[i]}`;
}
function fmtTime(s) {
  if (!isFinite(s) || s < 0) return "";
  s = Math.ceil(s);
  if (s < 60) return tr("viewer.files.leftSeconds", { s });
  const m = Math.floor(s / 60);
  if (m < 60) return tr("viewer.files.leftMinutes", { m, s: s % 60 });
  return tr("viewer.files.leftHours", { h: Math.floor(m / 60), m: m % 60 });
}

function openFilesChannel() {
  if (!info.files || viewOnly()) return;
  fdc = pc.createDataChannel("files", { ordered: true });
  fdc.binaryType = "arraybuffer";
  fdc.bufferedAmountLowThreshold = BUF_HIGH / 2;
  fdc.onmessage = (ev) => (typeof ev.data === "string" ? onFilesText(ev.data) : onFilesData(ev.data));
  fdc.onbufferedamountlow = wakeUploads;
  fdc.onclose = () => { fdc = null; fileHost.status = null; failActive(tr("viewer.files.closed")); renderFiles(); };
}

function closeFilesChannel() {
  if (fdc) { fdc.onclose = null; fdc.onmessage = null; fdc.close(); fdc = null; }
  fileHost.status = null;
  fileHost.listing = null;
  failActive(tr("viewer.files.disconnected"));
  renderFiles();
}

function onFilesText(data) {
  let m;
  try { m = JSON.parse(data); } catch (_) { return; }
  const t = m.id !== undefined ? xfers.find((x) => x.id === m.id) : null;
  switch (m.op) {
    case "ready":
      Object.assign(fileHost, { status: "ready", reason: "", user: m.user || "", home: m.home || "", downloads: m.downloads || "" });
      if (fileHost.browsing) listDir(fileHost.cwd);
      startNextUpload();
      break;
    case "unavailable":
      fileHost.status = "unavailable";
      // The host's reason is in English.
      fileHost.reason = m.reason || tr("viewer.files.unavailable");
      break;
    case "list":
      if (m.path !== fileHost.cwd) return;
      fileHost.listing = m.error ? { error: m.error } : { entries: m.entries || [] };
      renderBrowser();
      return;
    case "accepted":
      if (!t || t.state !== "starting") return;
      t.state = "running";
      t.hostName = m.name;
      t.mark = { at: performance.now(), done: 0 };
      if (t.dir === "down") { t.size = m.size; t.parts = []; }
      else pumpUpload(t);
      break;
    case "progress":
      if (t && t.dir === "up") { t.done = Math.max(t.done, m.bytes); wakeUploads(); }
      break;
    case "done":
      if (!t || t.state !== "running") return;
      if (t.dir === "up") { t.done = t.size; t.hostName = m.name || t.hostName; }
      else saveDownload(t);
      finish(t, "done");
      break;
    case "error":
      if (t && (t.state === "running" || t.state === "starting")) finish(t, "error", m.error);
      break;
  }
  renderFiles();
}

function onFilesData(buf) {
  if (buf.byteLength < 4) return;
  const id = new DataView(buf).getUint32(0);
  const t = xfers.find((x) => x.id === id);
  if (!t || t.dir !== "down" || t.state !== "running" || !t.parts) return;
  t.parts.push(new Uint8Array(buf, 4));
  t.done += buf.byteLength - 4;
}

function saveDownload(t) {
  const url = URL.createObjectURL(new Blob(t.parts));
  t.parts = null;
  t.done = t.size;
  const a = document.createElement("a");
  a.href = url;
  a.download = t.hostName || t.name;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 60000);
}

function finish(t, state, why = "") {
  t.state = state;
  t.error = why;
  t.paused = false;
  t.parts = null;
  wakeUploads();
  if (t.dir === "up") startNextUpload();
}

function failActive(why) {
  for (const t of xfers) {
    if (t.state === "running" || t.state === "starting" || t.state === "queued") finish(t, "error", why);
  }
}

// ---- uploads

function waitWake() { return new Promise((r) => { wakers.push(r); setTimeout(r, 250); }); }
function wakeUploads() { const w = wakers; wakers = []; w.forEach((f) => f()); }

function queueUploads(fileList) {
  for (const f of fileList) {
    xfers.unshift({ id: nextXferId++, dir: "up", name: f.name, file: f, size: f.size, done: 0, sent: 0, state: "queued", paused: false, speed: 0 });
  }
  startNextUpload();
  renderFiles();
}

// One upload at a time, oldest first.
function startNextUpload() {
  if (!filesReady() || xfers.some((t) => t.dir === "up" && (t.state === "running" || t.state === "starting"))) return;
  const next = xfers.filter((t) => t.dir === "up" && t.state === "queued").pop();
  if (!next) return;
  next.state = "starting";
  fsend({ op: "put", id: next.id, name: next.name, size: next.size });
}

async function pumpUpload(t) {
  if (t.pumping) return;
  t.pumping = true;
  let block = null; // { start, bytes }
  try {
    while (t.state === "running" && t.sent < t.size) {
      if (!fdc || fdc.readyState !== "open") return;
      if (t.paused || fdc.bufferedAmount > BUF_HIGH || t.sent - t.done > UP_WINDOW) { await waitWake(); continue; }
      if (!block || t.sent >= block.start + block.bytes.length) {
        const end = Math.min(t.sent + READ_BLOCK, t.size);
        try {
          block = { start: t.sent, bytes: new Uint8Array(await t.file.slice(t.sent, end).arrayBuffer()) };
        } catch (err) {
          fsend({ op: "cancel", id: t.id });
          finish(t, "error", I18N.t("viewer.files.cantRead", { error: err.message || err }));
          renderFiles();
          return;
        }
        continue;
      }
      const off = t.sent - block.start;
      const data = block.bytes.subarray(off, Math.min(off + FCHUNK, block.bytes.length));
      const msg = new Uint8Array(4 + data.length);
      new DataView(msg.buffer).setUint32(0, t.id);
      msg.set(data, 4);
      fdc.send(msg);
      t.sent += data.length;
    }
    if (t.state === "running" && t.sent >= t.size && !t.ended) {
      t.ended = true;
      fsend({ op: "end", id: t.id });
    }
  } finally {
    t.pumping = false;
  }
}

// ---- downloads

function startDownload(path, name, size) {
  if (!filesReady()) return;
  const t = { id: nextXferId++, dir: "down", name, path, size, done: 0, state: "starting", paused: false, speed: 0 };
  xfers.unshift(t);
  fsend({ op: "get", id: t.id, path });
  renderFiles();
}

// ---- controls

function pauseXfer(t) {
  if (t.state !== "running") return;
  t.paused = !t.paused;
  if (t.dir === "down") fsend({ op: t.paused ? "pause" : "resume", id: t.id });
  t.mark = { at: performance.now(), done: t.done };
  t.speed = 0;
  wakeUploads();
  if (t.dir === "up" && !t.paused) pumpUpload(t);
  renderFiles();
}

function cancelXfer(t) {
  if (t.state === "running" || t.state === "starting") fsend({ op: "cancel", id: t.id });
  if (t.state === "running" || t.state === "starting" || t.state === "queued") finish(t, "cancelled");
  renderFiles();
}

// ---- rendering

const ICONS = {
  pause: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="6" y="4" width="4" height="16"/><rect x="14" y="4" width="4" height="16"/></svg>',
  resume: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="6 4 20 12 6 20 6 4"/></svg>',
  cancel: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>',
  folder: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>',
  file: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>',
};

function xferMeta(x) {
  const where = tr(x.dir === "up" ? "viewer.files.uploading" : "viewer.files.downloading");
  switch (x.state) {
    case "queued": return [tr("viewer.files.waitingUpload"), tr("viewer.files.queued")];
    case "starting": return [tr(x.dir === "up" ? "viewer.files.startingUpload" : "viewer.files.startingDownload"), ""];
    case "done": return x.dir === "up"
      ? [tr("viewer.files.savedOnHost"), `Downloads${sep()}${x.hostName || x.name}`]
      : [tr("viewer.files.downloaded"), tr("viewer.files.savedByBrowser")];
    case "cancelled": return [tr("viewer.files.cancelled"), ""];
    case "error": return [tr("viewer.files.failed"), x.error || ""];
  }
  if (x.paused) return [tr("viewer.files.paused"), ""];
  const rest = x.speed > 0 ? fmtTime((x.size - x.done) / x.speed) : "";
  return [where, [x.speed > 0 ? tr("viewer.files.speed", { size: fmtBytes(x.speed) }) : "", rest].filter(Boolean).join(" • ")];
}

function renderXfers() {
  const list = $("xfer-list");
  const seen = new Set();
  for (const t of xfers) {
    seen.add(String(t.id));
    let el = list.querySelector(`[data-id="${t.id}"]`);
    if (!el) {
      el = document.createElement("div");
      el.dataset.id = t.id;
      el.innerHTML = `<div class="xfer-top"><span class="xdot"></span><span class="xname"></span><span class="xbtns"></span></div>
        <div class="xmeta"><span class="xdir"></span><span class="xinfo"></span></div>
        <div class="xprog"><span class="xbytes"></span><span class="pct"></span></div>
        <div class="xbar"><i></i></div>`;
      el.querySelector(".xname").textContent = t.name;
      el.querySelector(".xname").title = t.name;
    }
    const active = t.state === "running" || t.state === "starting" || t.state === "queued";
    el.className = `xfer ${t.dir} ${t.state}${t.paused ? " paused" : ""}`;
    const [dir, more] = xferMeta(t);
    el.querySelector(".xdir").textContent = dir;
    el.querySelector(".xinfo").textContent = more ? ` • ${more}` : "";
    el.querySelector(".xmeta").title = more || "";
    const pct = t.size > 0 ? Math.min(100, (100 * t.done) / t.size) : t.state === "done" ? 100 : 0;
    el.querySelector(".xbytes").textContent = `${fmtBytes(t.done)} / ${fmtBytes(t.size)}`;
    el.querySelector(".pct").textContent = `${Math.floor(pct)}%`;
    el.querySelector(".xbar i").style.width = `${pct}%`;
    // Rebuild the buttons only when they change, so a click in progress isn't lost.
    const want = active ? (t.state === "running" ? (t.paused ? "resume" : "pause") + " cancel" : "cancel") : "remove";
    const btns = el.querySelector(".xbtns");
    if (btns.dataset.want !== want) {
      btns.dataset.want = want;
      btns.innerHTML = want.split(" ").map((a) => {
        const title = tr({ pause: "viewer.files.pause", resume: "viewer.files.resume", cancel: "viewer.files.cancel", remove: "viewer.files.remove" }[a]);
        return `<button type="button" class="${a === "remove" ? "cancel" : a}" data-act="${a}" title="${title}" aria-label="${title}">${ICONS[a === "remove" ? "cancel" : a]}</button>`;
      }).join("");
    }
    list.appendChild(el); // keeps the order (newest first)
  }
  for (const el of [...list.children]) if (!seen.has(el.dataset.id)) el.remove();
}

function renderFiles() {
  const active = activeXfers();
  $("btn-files").classList.toggle("active", active.length > 0);
  $("btn-files").title = active.length ? tr("viewer.files.buttonActive", { n: active.length }) : tr("viewer.files.button");
  const badge = $("files-badge");
  badge.hidden = active.length === 0;
  badge.textContent = tr("viewer.files.active", { n: active.length });
  const note = $("files-note");
  const usable = filesReady();
  if (fileHost.status === "unavailable") { note.hidden = false; note.className = "note warn"; note.textContent = fileHost.reason; }
  else if (!usable && dc && dc.readyState === "open" && fileHost.status === null && info.files) { note.hidden = false; note.className = "note"; note.textContent = tr("viewer.files.connecting"); }
  else note.hidden = true;
  $("dropzone").classList.toggle("disabled", !usable);
  $("drop-dest").textContent = fileHost.downloads ? tr("viewer.files.dropDestPath", { path: fileHost.downloads }) : tr("viewer.files.dropDest");
  $("drop-overlay-dest").textContent = fileHost.downloads ? tr("viewer.files.overlayDestPath", { path: fileHost.downloads }) : tr("viewer.files.overlayDest");
  $("fb-toggle").disabled = !usable;
  $("fb-toggle-label").textContent = tr(fileHost.browsing ? "viewer.files.hideBrowse" : "viewer.files.browse");
  $("fb").hidden = !fileHost.browsing || !usable;
  $("xfer-clear").hidden = !xfers.some((t) => !["running", "starting", "queued"].includes(t.state));
  renderXfers();
  if (active.length && !xferTimer) xferTimer = setInterval(tickXfers, 500);
  if (!active.length && xferTimer) { clearInterval(xferTimer); xferTimer = null; }
}

// Speeds and time left, smoothed.
function tickXfers() {
  const now = performance.now();
  for (const t of xfers) {
    if (t.state !== "running" || t.paused || !t.mark) continue;
    const dt = (now - t.mark.at) / 1000;
    if (dt < 0.4) continue;
    const inst = Math.max(0, (t.done - t.mark.done) / dt);
    t.speed = t.speed ? 0.7 * t.speed + 0.3 * inst : inst;
    t.mark = { at: now, done: t.done };
  }
  renderFiles();
}

// ---- host file browser

function listDir(path) {
  fileHost.cwd = path;
  fileHost.listing = null;
  renderBrowser();
  fsend({ op: "list", path });
}

function renderBrowser() {
  const parts = fileHost.cwd ? fileHost.cwd.split("/") : [];
  const crumbs = $("fb-crumbs");
  crumbs.textContent = "";
  const crumb = (label, path) => {
    const b = document.createElement("button");
    b.type = "button";
    b.textContent = label;
    b.title = label;
    b.addEventListener("click", () => listDir(path));
    crumbs.appendChild(b);
  };
  crumb(fileHost.user ? tr("viewer.files.userHome", { user: fileHost.user }) : tr("viewer.files.home"), "");
  parts.forEach((p, i) => {
    crumbs.appendChild(document.createTextNode("/"));
    crumb(p, parts.slice(0, i + 1).join("/"));
  });
  $("fb-up").disabled = parts.length === 0;
  const list = $("fb-list");
  list.textContent = "";
  const l = fileHost.listing;
  const msg = (text, cls = "empty") => { const d = document.createElement("div"); d.className = cls; d.textContent = text; list.appendChild(d); };
  if (!l) return msg(tr("viewer.files.loading"));
  if (l.error) return msg(l.error, "empty err");
  const shown = l.entries.filter((e) => fileHost.hidden || !e.hidden);
  if (!shown.length) return msg(tr("viewer.files.empty"));
  for (const e of shown) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = e.dir ? "dir" : "file";
    b.setAttribute("role", "listitem");
    b.innerHTML = `${e.dir ? ICONS.folder : ICONS.file}<span class="fname"></span><span class="fsize"></span>`;
    b.querySelector(".fname").textContent = e.name;
    b.querySelector(".fsize").textContent = e.dir ? "" : fmtBytes(e.size);
    const path = fileHost.cwd ? `${fileHost.cwd}/${e.name}` : e.name;
    b.title = e.dir ? tr("viewer.files.open", { name: e.name }) : tr("viewer.files.download", { name: e.name, size: fmtBytes(e.size) });
    b.addEventListener("click", () => (e.dir ? listDir(path) : startDownload(path, e.name, e.size)));
    list.appendChild(b);
  }
}

// ---- wiring

$("btn-files").addEventListener("click", () => {
  togglePopover("pop-files");
  // Someone may have signed in on the host since it said "unavailable".
  if (fileHost.status !== "ready") fsend({ op: "hello" });
  renderFiles();
});
$("xfer-list").addEventListener("click", (e) => {
  const b = e.target.closest("button[data-act]");
  if (!b) return;
  const t = xfers.find((x) => String(x.id) === b.closest("[data-id]").dataset.id);
  if (!t) return;
  if (b.dataset.act === "cancel") cancelXfer(t);
  else if (b.dataset.act === "remove") { xfers = xfers.filter((x) => x !== t); renderFiles(); }
  else pauseXfer(t);
});
$("xfer-clear").addEventListener("click", () => {
  xfers = xfers.filter((t) => ["running", "starting", "queued"].includes(t.state));
  renderFiles();
});
$("fb-toggle").addEventListener("click", () => {
  fileHost.browsing = !fileHost.browsing;
  if (fileHost.browsing) listDir(fileHost.cwd);
  renderFiles();
});
$("fb-up").addEventListener("click", () => listDir(fileHost.cwd.split("/").slice(0, -1).join("/")));
$("fb-hidden").addEventListener("change", (e) => { fileHost.hidden = e.target.checked; renderBrowser(); });
$("file-input").addEventListener("change", (e) => {
  if (e.target.files.length) queueUploads([...e.target.files]);
  e.target.value = "";
});
$("dropzone").addEventListener("keydown", (e) => {
  if (e.key === "Enter" || e.key === " ") { e.preventDefault(); $("file-input").click(); }
});

// Files dropped on the panel or anywhere on the remote screen. Folders can't be sent.
const hasFiles = (e) => !!e.dataTransfer && [...e.dataTransfer.types].includes("Files");
function droppedFiles(e) {
  const out = [];
  const items = [...(e.dataTransfer.items || [])];
  [...e.dataTransfer.files].forEach((f, i) => {
    const entry = items[i] && items[i].webkitGetAsEntry ? items[i].webkitGetAsEntry() : null;
    if (entry && entry.isDirectory) {
      xfers.unshift({ id: nextXferId++, dir: "up", name: f.name, size: 0, done: 0, state: "error", error: tr("viewer.files.folderNotSent") });
    } else out.push(f);
  });
  return out;
}
let dragDepth = 0;
const overlay = $("drop-overlay");
// Without this the browser would open a file dropped anywhere on the page.
document.addEventListener("dragover", (e) => { if (hasFiles(e)) e.preventDefault(); });
document.addEventListener("drop", (e) => { if (hasFiles(e)) e.preventDefault(); });
stage.addEventListener("dragenter", (e) => {
  if (!hasFiles(e) || !filesReady()) return;
  dragDepth++;
  if (!$("pop-files").contains(e.target)) overlay.hidden = false;
});
stage.addEventListener("dragover", (e) => {
  if (!hasFiles(e)) return;
  e.preventDefault();
  e.dataTransfer.dropEffect = filesReady() ? "copy" : "none";
  const inPanel = $("pop-files").contains(e.target);
  $("dropzone").classList.toggle("over", inPanel);
  overlay.hidden = inPanel || !filesReady();
});
stage.addEventListener("dragleave", () => {
  dragDepth = Math.max(0, dragDepth - 1);
  if (!dragDepth) { overlay.hidden = true; $("dropzone").classList.remove("over"); }
});
stage.addEventListener("drop", (e) => {
  if (!hasFiles(e)) return;
  e.preventDefault();
  dragDepth = 0;
  overlay.hidden = true;
  $("dropzone").classList.remove("over");
  if (!filesReady()) return;
  const list = droppedFiles(e);
  if ($("pop-files").hidden) togglePopover("pop-files");
  if (list.length) queueUploads(list);
  else renderFiles();
});

// Leaving the page would drop transfers in progress.
window.addEventListener("beforeunload", (e) => {
  if (activeXfers().length) { e.preventDefault(); e.returnValue = ""; }
});

// ---------------------------------------------------------------- boot

async function start() {
  try {
    info = await api("/api/info");
  } catch (err) {
    if (err.status === 401) { showLogin(); return; }
    setStatus("viewer.status.error", "error", { message: err.message });
    return;
  }
  $("pop-host").textContent = info.hostname || "Dalker";
  $("s-system").textContent = [info.os, info.capture].filter(Boolean).join(" · ") || "–";
  $("s-version").textContent = info.version ? `Dalker ${info.version}` : "–";
  renderKeysMenu();
  renderMonitors();
  $("set-version").textContent = info.version ? `v${info.version}` : "";
  renderViewOnly();
  $("btn-files").hidden = !info.files || viewOnly();
  renderSettings();
  if (!viewOnly()) watchMcp();
  document.title = info.hostname ? `${info.hostname} — Dalker` : "Dalker";
  await connect();
}

// ---------------------------------------------------------------- language
//
// Chosen in Settings and kept in this browser; "auto" follows the browser's languages. Text set
// by this script is drawn again in the new language.

function renderLanguagePicker() {
  const select = $("set-lang");
  const auto = new Option(tr("language.autoBrowser"), "auto");
  select.replaceChildren(auto, ...I18N.languages().map((l) => new Option(l.name, l.code)));
  select.value = I18N.choice();
}
$("set-lang").addEventListener("change", (e) => { I18N.setChoice(e.target.value); });
I18N.onChange(() => {
  renderLanguagePicker();
  setStatus(statusKey, state, statusParams);
  if (state !== "connected") hideHint();
  renderClip();
  renderSettings();
  renderKeyboardMode("keys-kbd");
  renderFiles();
  if (fileHost.browsing) renderBrowser();
  $("btn-fullscreen").title = tr(document.fullscreenElement ? "viewer.btn.exitFullscreen" : "viewer.btn.fullscreen");
  renderKeysMenu();
  renderMonitors();
});
renderLanguagePicker();

setStatus("viewer.status.disconnected", "idle");
start();
