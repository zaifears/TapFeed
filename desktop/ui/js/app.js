import { initI18n, setLanguage, t, apply, languageList, languageCode, intlLocale } from "./i18n.js";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const appWindow = window.__TAURI__.window.getCurrentWindow();
const dialog = window.__TAURI__.dialog;

const $ = (id) => document.getElementById(id);
const el = (tag, cls, text) => {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text != null) n.textContent = text;
  return n;
};

const state = {
  view: "boot",
  connected: false,
  device: null,
  quality: "HD",
  dates: new Set(),
  month: new Date(),
  selected: null,
  clips: [],
  filter: "all",
  downloads: [],
  pendingPlay: null,
  status: { ready: false },
  lastPlayerError: null,
  seeking: false,
  dialogOpen: false,
  problems: [],
  // clip start -> data URL, null if the camera has none
  thumbs: new Map(),
};

// ---------------------------------------------------------------- helpers
const pad = (n) => String(n).padStart(2, "0");
const isoDate = (d) => `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
const fromIso = (s) => {
  const [y, m, d] = s.split("-").map(Number);
  return new Date(y, m - 1, d);
};
const fmtClock = (unix) => {
  const d = new Date(unix * 1000);
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
};
const fmtLen = (sec) => {
  sec = Math.max(0, Math.round(sec || 0));
  const h = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60), s = sec % 60;
  return h ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
};
const fmtDay = (d, opts = { weekday: "long", day: "numeric", month: "long" }) =>
  new Intl.DateTimeFormat(intlLocale(), opts).format(d);
const fileName = (p) => (p || "").split(/[\\/]/).pop();

function errorText(code) {
  const known = t(`errors.${code}.title`) !== `errors.${code}.title`;
  const key = known ? code : "ERR_UNKNOWN";
  const steps = t(`errors.${key}.steps`);
  return {
    code,
    title: t(`errors.${key}.title`),
    explanation: t(`errors.${key}.explanation`),
    steps: Array.isArray(steps) ? steps : [],
  };
}

const asError = (e) => (e && typeof e === "object" && e.code ? e : { code: "ERR_UNKNOWN", message: String(e) });

// ---------------------------------------------------------------- problems
function loadProblems() {
  try {
    state.problems = JSON.parse(localStorage.getItem("problems") || "[]");
  } catch {
    state.problems = [];
  }
}

function addProblem(code, technical, context) {
  const entry = { code, technical: technical || "", context, at: Date.now() };
  state.problems.unshift(entry);
  state.problems = state.problems.slice(0, 50);
  localStorage.setItem("problems", JSON.stringify(state.problems));
  invoke("log_line", { line: `problem ${code} (${context}): ${technical || ""}` }).catch(() => {});
  localStorage.setItem("problemsSeen", localStorage.getItem("problemsSeen") || "0");
  renderProblemCount();
  if (state.view === "problems") renderProblems();
}

function renderProblemCount() {
  const seen = Number(localStorage.getItem("problemsSeen") || 0);
  const unseen = state.problems.filter((p) => p.at > seen).length;
  const badge = $("problemCount");
  badge.hidden = unseen === 0;
  badge.textContent = unseen;
}

function renderProblems() {
  localStorage.setItem("problemsSeen", String(Date.now()));
  renderProblemCount();
  const list = $("problemList");
  list.replaceChildren();
  $("problemsEmpty").hidden = state.problems.length > 0;
  $("btnClearProblems").disabled = state.problems.length === 0;
  for (const p of state.problems) {
    const info = errorText(p.code);
    const li = el("li", "problem");
    const when = new Date(p.at);
    li.append(el("p", "problem-when", new Intl.DateTimeFormat(intlLocale(), { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }).format(when)));
    const body = el("div", "problem-body");
    body.append(el("h2", null, info.title), el("p", null, info.explanation));
    if (info.steps.length) {
      body.append(el("p", "problem-label", t("problems.whatToDo")));
      const ol = el("ol", "steps");
      info.steps.forEach((s) => ol.append(el("li", null, s)));
      body.append(ol);
    }
    const details = el("details", "tech");
    const tech = `${t("problems.code", { code: p.code })}\n${when.toISOString()}\n${p.context}\n${p.technical}`.trim();
    details.append(el("summary", null, t("problems.technical")), el("pre", null, tech));
    const copy = el("button", "btn btn--quiet", t("problems.copy"));
    copy.type = "button";
    copy.addEventListener("click", async () => {
      await navigator.clipboard.writeText(tech).catch(() => {});
      copy.textContent = t("problems.copied");
      setTimeout(() => (copy.textContent = t("problems.copy")), 1500);
    });
    details.append(copy);
    body.append(details);
    li.append(body);
    list.append(li);
  }
}

// ---------------------------------------------------------------- toasts
function toast(text, kind) {
  const n = el("div", `toast${kind ? ` toast--${kind}` : ""}`, text);
  $("toasts").append(n);
  setTimeout(() => n.remove(), 4500);
}

// ---------------------------------------------------------------- views
const VIEWS = ["login", "camera", "downloads", "problems", "settings", "about"];
function setView(view) {
  if (!VIEWS.includes(view)) view = state.connected ? "camera" : "login";
  if (!state.connected && (view === "camera" || view === "downloads")) view = "login";
  if (state.connected && view === "login") view = "camera";
  state.view = view;
  document.body.dataset.view = view;
  document.querySelectorAll("[data-view-link]").forEach((a) => {
    if (a.dataset.viewLink === view) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  });
  if (location.hash.slice(1) !== view && view !== "boot") history.replaceState(null, "", `#${view}`);
  if (view === "problems") renderProblems();
  if (view === "settings") renderSettings();
  if (view === "about") renderAbout();
  if (view === "downloads") renderDownloads();
  if (view === "camera") requestAnimationFrame(syncRect);
  else if (state.talk !== "off") stopTalk();
  updateVideoVisibility();
}

function showShell(connected) {
  document.querySelectorAll("[data-auth]").forEach((a) => {
    a.hidden = a.dataset.auth === (connected ? "out" : "in");
  });
  $("btnSignOut").hidden = !connected;
  $("deviceName").textContent = connected && state.device ? deviceLabel() : "";
}

function deviceLabel() {
  const d = state.device;
  const name = d.alias || d.model || "";
  return name ? `${name}, ${d.host}` : t("camera.host", { host: d.host });
}

window.addEventListener("hashchange", () => {
  const v = location.hash.slice(1);
  if (v && v !== state.view) setView(v);
});
document.querySelectorAll("[data-view-link]").forEach((a) =>
  a.addEventListener("click", (e) => {
    e.preventDefault();
    setView(a.dataset.viewLink);
  }),
);

// ---------------------------------------------------------------- video window
let lastRect = "";
function syncRect() {
  if (state.view !== "camera") return;
  const box = $("video").getBoundingClientRect();
  const s = window.devicePixelRatio || 1;
  const inset = 2; // keep the 2px frame visible around the picture
  const rect = {
    x: Math.round((box.left + inset) * s),
    y: Math.round((box.top + inset) * s),
    w: Math.max(1, Math.round((box.width - inset * 2) * s)),
    h: Math.max(1, Math.round((box.height - inset * 2) * s)),
  };
  const key = JSON.stringify(rect);
  if (key === lastRect) return;
  lastRect = key;
  invoke("set_video_rect", rect).catch((e) => {
    const err = asError(e);
    if (state.lastPlayerError !== err.code) {
      state.lastPlayerError = err.code;
      addProblem(err.code, err.message, "player");
    }
  });
}
new ResizeObserver(syncRect).observe($("video"));
window.addEventListener("resize", syncRect);

// A small window shows the picture or the recordings (see setNarrowList).
const narrowWindow = matchMedia("(max-width: 54rem)");
const listInPlace = () => narrowWindow.matches && document.body.classList.contains("narrow-list");
let videoShown = null;
function updateVideoVisibility() {
  const st = state.status;
  const show =
    state.view === "camera" && !state.dialogOpen && !listInPlace() &&
    !state.pendingPlay && !state.openingClip &&
    st.ready && st.mode !== "none" && st.state === "playing" && !st.error;
  $("video").classList.toggle("is-playing", show);
  if (show !== videoShown) {
    videoShown = show;
    invoke("set_video_visible", { visible: show }).catch(() => {});
    if (show) {
      lastRect = "";
      syncRect();
    }
  }
}

// ---------------------------------------------------------------- sign in
// Stands in for a saved password so the box looks filled. The real password
// never reaches the page: it stays in Windows Credential Manager and the app
// reads it at sign-in when the box still holds this filler.
const SAVED = "⁣".repeat(8);
const revealButton = (id) => document.querySelector(`[data-reveal="${id}"]`);
const isSaved = (id) => $(id).value === SAVED;
// What to send: the typed password, or "" for "use the one saved on this PC".
const typedPassword = (id) => (isSaved(id) ? "" : $(id).value);

function markSaved(id, saved) {
  const input = $(id);
  input.value = saved ? SAVED : "";
  input.type = "password";
  input.placeholder = "";
  input.title = saved ? t("login.savedPassword") : "";
  const reveal = revealButton(id);
  reveal.textContent = t("login.show");
  reveal.hidden = saved; // nothing to show: the filler is not the password
}

for (const id of ["password", "cloudPassword"]) {
  // Clicking in selects the filler, so typing replaces it.
  $(id).addEventListener("focus", () => {
    if (isSaved(id)) $(id).select();
  });
  // Editing the filler (say one backspace) leaves no part of it behind.
  $(id).addEventListener("input", () => {
    const input = $(id);
    if (input.value.includes("⁣")) input.value = input.value.replaceAll("⁣", "");
    input.title = "";
    revealButton(id).hidden = false;
  });
}

async function fillSavedLogin() {
  const s = await invoke("saved_login").catch(() => ({}));
  $("host").value = s.host || "";
  $("username").value = s.username || "";
  markSaved("password", !!s.hasPassword);
  markSaved("cloudPassword", !!s.hasCloudPassword);
  $("remember").checked = !!s.remember;
  if (s.hasCloudPassword) $("cloudToggle").checked = true;
  $("cloudField").hidden = !$("cloudToggle").checked;
}

$("cloudToggle").addEventListener("change", () => {
  $("cloudField").hidden = !$("cloudToggle").checked;
});
document.querySelectorAll("[data-reveal]").forEach((b) =>
  b.addEventListener("click", () => {
    const input = $(b.dataset.reveal);
    const show = input.type === "password";
    input.type = show ? "text" : "password";
    b.textContent = t(show ? "login.hide" : "login.show");
  }),
);

function hideLoginError() {
  $("loginError").hidden = true;
  $("loginHelp").hidden = false;
}

function showLoginError(err) {
  $("loginHelp").hidden = true;
  const info = errorText(err.code);
  $("loginErrorTitle").textContent = info.title;
  $("loginErrorText").textContent = info.explanation;
  const ol = $("loginErrorSteps");
  ol.replaceChildren(...info.steps.map((s) => el("li", null, s)));
  $("loginError").hidden = false;
}

$("loginForm").addEventListener("submit", async (e) => {
  e.preventDefault();
  const host = $("host").value.trim();
  const username = $("username").value.trim();
  const password = typedPassword("password");
  for (const id of ["host", "username", "password"]) $(id).removeAttribute("aria-invalid");
  const missing = [["host", host], ["username", username], ["password", password || (isSaved("password") ? "saved" : "")]].filter(([, v]) => !v);
  if (missing.length) {
    missing.forEach(([id]) => $(id).setAttribute("aria-invalid", "true"));
    showLoginError({ code: "ERR_INPUT" });
    $(missing[0][0]).focus();
    return;
  }
  const cloud = $("cloudToggle").checked ? typedPassword("cloudPassword") : "";
  const btn = $("btnConnect");
  btn.classList.add("is-loading");
  btn.disabled = true;
  btn.querySelector("[data-i18n]").textContent = t("login.connecting");
  hideLoginError();
  const stage = $("connectStage");
  stage.textContent = t("login.checking");
  const stageTimer = setTimeout(() => (stage.textContent = t("login.signingIn")), 2600);
  try {
    const info = await invoke("connect", {
      host, username, password, cloudPassword: $("cloudToggle").checked ? cloud : null, remember: $("remember").checked,
    });
    state.connected = true;
    state.device = {
      ...info,
      host,
      twoWayAudio: !!info.two_way_audio,
      liveSupported: info.liveSupported !== false,
      isHub: !!info.is_hub,
      children: Array.isArray(info.children) ? info.children : [],
    };
    renderHubPicker();
    // Do not keep typed passwords in the page once signed in.
    $("password").value = "";
    $("cloudPassword").value = "";
    if (info.warning) addProblem(info.warning, "", "sign-in");
    showShell(true);
    setView("camera");
    startCamera();
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "sign-in");
    showLoginError(err);
  } finally {
    clearTimeout(stageTimer);
    stage.textContent = "";
    btn.classList.remove("is-loading");
    btn.disabled = false;
    btn.querySelector("[data-i18n]").textContent = t("login.connect");
  }
});

$("btnTest").addEventListener("click", async () => {
  const btn = $("btnTest");
  const out = $("testResult");
  const host = $("host").value.trim();
  out.classList.remove("is-ok", "is-bad");
  if (!host) {
    $("host").setAttribute("aria-invalid", "true");
    $("host").focus();
    return;
  }
  btn.classList.add("is-loading");
  btn.disabled = true;
  out.textContent = t("login.testing");
  try {
    const r = await invoke("test_camera", { host });
    const msg = r.control && r.video ? "testOk" : r.control ? "testNoVideo" : r.video ? "testNoControl" : "testNone";
    out.textContent = t(`login.${msg}`);
    out.classList.add(msg === "testOk" ? "is-ok" : "is-bad");
    $("host").toggleAttribute("aria-invalid", msg === "testNone");
  } catch (e) {
    const err = asError(e);
    out.textContent = t(err.code === "ERR_BAD_HOST" ? "login.testBadHost" : "login.testNone");
    out.classList.add("is-bad");
  } finally {
    btn.classList.remove("is-loading");
    btn.disabled = false;
  }
});
for (const id of ["host", "username"]) {
  $(id).addEventListener("change", () => {
    // A saved password belongs to one camera and user only.
    if (isSaved("password")) markSaved("password", false);
    if (isSaved("cloudPassword")) markSaved("cloudPassword", false);
  });
}
$("host").addEventListener("input", () => {
  $("testResult").textContent = "";
  $("testResult").classList.remove("is-ok", "is-bad");
  $("host").removeAttribute("aria-invalid");
});

$("btnSignOut").addEventListener("click", async () => {
  await invoke("disconnect").catch(() => {});
  await signedOut();
});

$("btnRestartCamera").addEventListener("click", async () => {
  const btn = $("btnRestartCamera");
  const yes = await dialog.ask(t("settings.restartConfirm"), {
    title: t("settings.restart"), kind: "warning", okLabel: t("settings.restart"), cancelLabel: t("common.cancel"),
  }).catch(() => false);
  if (!yes) return;
  btn.disabled = true;
  try {
    stopTalk(false);
    await invoke("reboot_camera");
    await signedOut();
    toast(t("settings.restarting"));
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "camera restart");
    toast(errorText(err.code).title, "error");
  } finally {
    btn.disabled = false;
  }
});

async function signedOut() {
  stopTalk(false);
  state.connected = false;
  state.device = null;
  state.clips = [];
  state.dates = new Set();
  state.thumbs.clear();
  state.pendingPlay = null;
  state.openingClip = null;
  state.privacy = { supported: false, enabled: false };
  renderPrivacy();
  state.alarm = { supported: false, active: false };
  renderAlarm();
  state.camControls = null;
  state.camDrawerOpen = false;
  renderCamControls();
  $("hubCameraSelect").hidden = true;
  $("hubCameraSelect").replaceChildren();
  $("sdBar").hidden = true;
  showShell(false);
  await fillSavedLogin();
  setView("login");
}

// ---------------------------------------------------------------- camera
// ---------------------------------------------------------------- pan / tilt
// Shown only when the camera reports a motor; each press is one small step and
// the camera's firmware stops at its own limits.
const STEP = 10;
const MOVES = { left: [-STEP, 0], right: [STEP, 0], up: [0, STEP], down: [0, -STEP] };
state.ptz = { panTilt: false, presetsSupported: false, presets: [] };
let moving = false;

async function loadPtz() {
  state.ptz = { panTilt: false, presetsSupported: false, presets: [] };
  try {
    state.ptz = await invoke("ptz_info");
  } catch (e) {
    const err = asError(e);
    invoke("log_line", { line: `pan/tilt check failed: ${err.code} ${err.message}` }).catch(() => {});
  }
  renderPtz();
  renderTalk();
}

function renderPtz() {
  const live = state.status.mode === "live";
  $("ptz").hidden = !(state.ptz.panTilt && live);
  const sel = $("presetSelect");
  const presets = state.ptz.presets || [];
  const canPresets = !!(state.ptz.presetsSupported || presets.length);
  sel.hidden = !(state.ptz.panTilt && live && presets.length);
  $("btnManagePresets").hidden = !(state.ptz.panTilt && live && canPresets);
  const first = el("option", null, t("ptz.presets"));
  first.value = "";
  sel.replaceChildren(first, ...presets.map((p) => {
    const o = el("option", null, p.name);
    o.value = p.id;
    return o;
  }));
}

function renderPresetDialogList() {
  const presets = state.ptz.presets || [];
  const list = $("presetList");
  $("presetEmpty").hidden = presets.length > 0;
  list.replaceChildren(...presets.map((p) => {
    const li = el("li", "preset-item");
    li.append(el("span", "preset-item-name", p.name));
    const del = el("button", "btn btn--quiet", t("ptz.deletePreset"));
    del.type = "button";
    del.addEventListener("click", async () => {
      del.disabled = true;
      try {
        const res = await invoke("ptz_delete_preset", { id: p.id });
        state.ptz.presets = res.presets || [];
        renderPtz();
        renderPresetDialogList();
        toast(t("ptz.presetDeleted"));
      } catch (e) {
        const err = asError(e);
        addProblem(err.code, err.message, "saved positions");
        toast(t("ptz.presetFailed"), "error");
        del.disabled = false;
      }
    });
    li.append(del);
    return li;
  }));
}

function openPresetDialog() {
  const dlg = $("presetDialog");
  $("presetNameInput").value = "";
  renderPresetDialogList();
  state.dialogOpen = true;
  updateVideoVisibility();
  dlg.showModal();
  $("presetNameInput").focus();
}

$("btnManagePresets").addEventListener("click", openPresetDialog);
$("btnClosePresets").addEventListener("click", () => $("presetDialog").close());
$("presetDialog").addEventListener("close", () => {
  state.dialogOpen = false;
  updateVideoVisibility();
});
$("presetSaveForm").addEventListener("submit", async (e) => {
  e.preventDefault();
  const input = $("presetNameInput");
  const name = input.value.trim();
  if (!name) {
    input.focus();
    return;
  }
  const btn = $("btnSavePreset");
  btn.disabled = true;
  try {
    const res = await invoke("ptz_save_preset", { name });
    state.ptz.presets = res.presets || [];
    input.value = "";
    renderPtz();
    renderPresetDialogList();
    toast(t("ptz.presetSaved"));
  } catch (errObj) {
    const err = asError(errObj);
    addProblem(err.code, err.message, "saved positions");
    toast(t("ptz.presetFailed"), "error");
  } finally {
    btn.disabled = false;
  }
});

async function ptzCall(cmd, args) {
  if (moving) return;
  moving = true;
  $("ptz").classList.add("is-moving");
  $("ptz").querySelectorAll("button").forEach((b) => (b.disabled = true));
  $("presetSelect").disabled = true;
  try {
    await invoke(cmd, args);
  } catch (e) {
    const err = asError(e);
    if (err.code === "ERR_PTZ_MOVE") toast(t("ptz.edge"));
    else if (err.code !== "ERR_PTZ_BUSY") {
      addProblem(err.code, err.message, "pan and tilt");
      toast(errorText(err.code).title, "error");
    }
  } finally {
    moving = false;
    $("ptz").classList.remove("is-moving");
    $("ptz").querySelectorAll("button").forEach((b) => (b.disabled = false));
    $("presetSelect").disabled = false;
  }
}

$("ptz").querySelectorAll("[data-move]").forEach((b) =>
  b.addEventListener("click", () => {
    const [dx, dy] = MOVES[b.dataset.move];
    ptzCall("ptz_move", { dx, dy });
  }),
);
$("presetSelect").addEventListener("change", (e) => {
  const id = e.target.value;
  e.target.value = "";
  if (id) ptzCall("ptz_goto", { id });
});
window.addEventListener("keydown", (e) => {
  if (state.view !== "camera" || $("ptz").hidden || e.target.closest("input, select, textarea")) return;
  const key = { ArrowLeft: "left", ArrowRight: "right", ArrowUp: "up", ArrowDown: "down" }[e.key];
  if (!key || e.target.closest(".days")) return;
  e.preventDefault();
  const [dx, dy] = MOVES[key];
  ptzCall("ptz_move", { dx, dy });
});

// ---------------------------------------------------------------- two-way audio
// Shown only when the camera reported a speaker at login.
state.talk = "off"; // "off" | "starting" | "on"
state.micId = "";
let talkStream = null;
let talkCtx = null;
let talkNode = null;
let talkSrc = null;
let talkSink = null;

function bytesToBase64(bytes) {
  let s = "";
  for (let i = 0; i < bytes.length; i++) s += String.fromCharCode(bytes[i]);
  return btoa(s);
}

function renderTalk() {
  const live = state.status.mode === "live";
  const supported = !!state.device?.twoWayAudio;
  if (!live && state.talk !== "off") {
    stopTalk();
    return;
  }
  const btn = $("btnTalk");
  btn.hidden = !(supported && live);
  btn.classList.toggle("is-starting", state.talk === "starting");
  btn.classList.toggle("is-talking", state.talk === "on");
  btn.setAttribute("aria-pressed", String(state.talk === "on"));
  btn.disabled = state.talk === "starting";
  const textKey = state.talk === "starting" ? "talk.connecting" : state.talk === "on" ? "talk.talking" : "talk.start";
  $("talkLabel").textContent = t(textKey);
  const tip = t(state.talk === "on" ? "talk.stop" : "talk.start");
  btn.setAttribute("aria-label", tip);
  btn.title = tip;
  $("talkPlate").hidden = !(supported && live && state.talk === "on");
}

function releaseMic() {
  if (talkNode) {
    talkNode.port.onmessage = null;
    try { talkNode.disconnect(); } catch {}
    talkNode = null;
  }
  if (talkSrc) {
    try { talkSrc.disconnect(); } catch {}
    talkSrc = null;
  }
  if (talkSink) {
    try { talkSink.disconnect(); } catch {}
    talkSink = null;
  }
  if (talkStream) {
    talkStream.getTracks().forEach((tr) => tr.stop());
    talkStream = null;
  }
  if (talkCtx) {
    talkCtx.close().catch(() => {});
    talkCtx = null;
  }
}

async function startTalk() {
  if (state.talk !== "off" || !state.device?.twoWayAudio) return;
  state.talk = "starting";
  renderTalk();
  try {
    if (!navigator.mediaDevices?.getUserMedia) {
      throw { code: "ERR_MIC_UNAVAILABLE", message: "getUserMedia is not available" };
    }
    const audioBase = { echoCancellation: true, noiseSuppression: true, autoGainControl: true, channelCount: 1 };
    try {
      try {
        talkStream = await navigator.mediaDevices.getUserMedia({
          audio: state.micId ? { ...audioBase, deviceId: { exact: state.micId } } : audioBase,
        });
      } catch (firstErr) {
        // Saved mic was unplugged or renamed: fall back to the system default.
        if (state.micId && (firstErr?.name === "OverconstrainedError" || firstErr?.name === "NotFoundError")) {
          talkStream = await navigator.mediaDevices.getUserMedia({ audio: audioBase });
        } else {
          throw firstErr;
        }
      }
      const micLabel = talkStream.getAudioTracks()[0]?.label || "unknown";
      invoke("log_line", { line: `two-way audio mic: ${micLabel}` }).catch(() => {});
    } catch (micErr) {
      const name = micErr?.name || "";
      if (name === "NotAllowedError" || name === "PermissionDeniedError" || name === "SecurityError") {
        throw { code: "ERR_MIC_DENIED", message: String(micErr) };
      }
      throw { code: "ERR_MIC_UNAVAILABLE", message: String(micErr) };
    }
    talkCtx = new AudioContext();
    if (talkCtx.state === "suspended") await talkCtx.resume();
    await talkCtx.audioWorklet.addModule("js/talk-worklet.js");
    talkSrc = talkCtx.createMediaStreamSource(talkStream);
    talkNode = new AudioWorkletNode(talkCtx, "tapfeed-talk");
    // Chromium/WebView2 only pulls an AudioWorkletNode when connected to destination.
    talkSink = talkCtx.createGain();
    talkSink.gain.value = 0;
    talkSrc.connect(talkNode);
    talkNode.connect(talkSink);
    talkSink.connect(talkCtx.destination);

    await invoke("talk_start");
    if (state.talk !== "starting") {
      releaseMic();
      invoke("talk_stop").catch(() => {});
      return;
    }
    talkNode.port.onmessage = (e) => {
      if (state.talk !== "on") return;
      const chunk = e.data;
      if (chunk instanceof Uint8Array && chunk.length) {
        invoke("talk_audio", { data: bytesToBase64(chunk) }).catch(() => {});
      }
    };
    state.talk = "on";
    renderTalk();
  } catch (e) {
    releaseMic();
    state.talk = "off";
    renderTalk();
    const err = asError(e);
    addProblem(err.code, err.message, "two-way audio");
    toast(errorText(err.code).title, "error");
  }
}

function stopTalk(notifyHelper = true) {
  const wasActive = state.talk !== "off";
  releaseMic();
  state.talk = "off";
  renderTalk();
  if (wasActive && notifyHelper) {
    invoke("talk_stop").catch(() => {});
  }
}

function onTalkDropped(ev) {
  if (state.talk === "off") return;
  releaseMic();
  state.talk = "off";
  renderTalk();
  const code = ev?.code || "ERR_TALK_FAILED";
  addProblem(code, ev?.message || "", "two-way audio");
  toast(errorText(code).title, "error");
}

$("btnTalk").addEventListener("click", () => {
  if (state.talk === "on") stopTalk();
  else if (state.talk === "off") startTalk();
});

// ---------------------------------------------------------------- privacy mode
state.privacy = { supported: false, enabled: false };
let privacyBusy = false;

async function loadPrivacy() {
  state.privacy = { supported: false, enabled: false };
  try {
    const info = await invoke("privacy_info");
    state.privacy = { supported: !!info?.supported, enabled: !!info?.enabled };
  } catch (e) {
    const err = asError(e);
    invoke("log_line", { line: `privacy check failed: ${err.code} ${err.message}` }).catch(() => {});
  }
  renderPrivacy();
}

function renderPrivacy() {
  const btn = $("btnPrivacy");
  btn.hidden = !state.privacy.supported;
  btn.setAttribute("aria-pressed", String(!!state.privacy.enabled));
  btn.disabled = privacyBusy;
  $("privacyLabel").textContent = t(state.privacy.enabled ? "privacy.on" : "privacy.off");
}

async function setPrivacy(enabled) {
  if (privacyBusy || !state.privacy.supported) return;
  privacyBusy = true;
  renderPrivacy();
  try {
    if (enabled) {
      stopTalk();
      if (state.status.mode === "live") {
        await invoke("player_control", { action: "stop" }).catch(() => {});
      }
    }
    await invoke("set_privacy", { enabled });
    state.privacy.enabled = enabled;
    renderPrivacy();
    renderPlayer(state.status);
    if (!enabled && state.status.mode !== "clip" && state.device?.liveSupported !== false) {
      startLive();
    }
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "privacy mode");
    toast(t("privacy.failed"), "error");
  } finally {
    privacyBusy = false;
    renderPrivacy();
  }
}

$("btnPrivacy").addEventListener("click", () => setPrivacy(!state.privacy.enabled));

// ---------------------------------------------------------------- manual siren
state.alarm = { supported: false, active: false };
let alarmBusy = false;

async function loadAlarm() {
  state.alarm = { supported: false, active: false };
  try {
    const info = await invoke("alarm_info");
    state.alarm = { supported: !!info?.supported, active: false };
  } catch {
    state.alarm = { supported: false, active: false };
  }
  renderAlarm();
}

function renderAlarm() {
  const btn = $("btnSiren");
  btn.hidden = !state.alarm.supported;
  btn.setAttribute("aria-pressed", String(!!state.alarm.active));
  btn.disabled = alarmBusy;
  $("sirenLabel").textContent = t(state.alarm.active ? "alarm.stop" : "alarm.start");
}

async function toggleAlarm() {
  if (alarmBusy || !state.alarm.supported) return;
  const next = !state.alarm.active;
  if (next) {
    state.dialogOpen = true;
    updateVideoVisibility();
    const yes = await dialog.ask(t("alarm.confirmStart"), {
      title: t("alarm.toggle"), kind: "warning", okLabel: t("alarm.start"), cancelLabel: t("common.cancel"),
    }).catch(() => false);
    state.dialogOpen = false;
    updateVideoVisibility();
    if (!yes) return;
  }
  alarmBusy = true;
  renderAlarm();
  try {
    await invoke("set_alarm", { active: next });
    state.alarm.active = next;
    toast(t(next ? "alarm.started" : "alarm.stopped"));
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "manual siren");
    toast(t("alarm.failed"), "error");
  } finally {
    alarmBusy = false;
    renderAlarm();
  }
}

$("btnSiren").addEventListener("click", toggleAlarm);

// ---------------------------------------------------------------- quick camera controls
state.camControls = null;
state.camDrawerOpen = false;

async function loadCamControls() {
  state.camControls = null;
  try {
    state.camControls = await invoke("camera_controls");
  } catch (e) {
    const err = asError(e);
    invoke("log_line", { line: `camera controls check failed: ${err.code} ${err.message}` }).catch(() => {});
  }
  renderCamControls();
}

function renderCamControls() {
  const c = state.camControls;
  const any = !!(c && (c.led?.supported || c.nightVision?.supported || c.flip?.supported || c.speaker?.supported || c.microphone?.supported));
  const btn = $("btnCamControls");
  btn.hidden = !any;
  if (!any) state.camDrawerOpen = false;
  btn.setAttribute("aria-expanded", String(state.camDrawerOpen));
  $("camDrawer").hidden = !(any && state.camDrawerOpen);
  if (!c) return;

  $("ctrlLedWrap").hidden = !c.led?.supported;
  $("ctrlLed").checked = !!c.led?.enabled;

  $("ctrlFlipWrap").hidden = !c.flip?.supported;
  $("ctrlFlip").checked = !!c.flip?.enabled;

  $("ctrlNvWrap").hidden = !c.nightVision?.supported;
  document.querySelectorAll("#ctrlNv [data-nv]").forEach((b) => {
    b.setAttribute("aria-checked", String(b.dataset.nv === c.nightVision?.mode));
  });

  $("ctrlSpeakerWrap").hidden = !c.speaker?.supported;
  if (c.speaker?.supported) {
    $("ctrlSpeaker").value = String(c.speaker.volume);
    $("ctrlSpeakerVal").textContent = `${c.speaker.volume}%`;
  }

  $("ctrlMicWrap").hidden = !c.microphone?.supported;
  if (c.microphone?.supported) {
    $("ctrlMic").value = String(c.microphone.volume);
    $("ctrlMicVal").textContent = `${c.microphone.volume}%`;
    $("ctrlMicMute").checked = !!c.microphone.mute;
  }
}

async function applyCamControl(control, value, onOk, onFail) {
  try {
    await invoke("set_camera_control", { control, value });
    onOk?.();
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "camera controls");
    toast(t("camControls.failed"), "error");
    onFail?.();
  }
}

$("btnCamControls").addEventListener("click", () => {
  state.camDrawerOpen = !state.camDrawerOpen;
  renderCamControls();
});

// ---------------------------------------------------------------- hub child cameras
function renderHubPicker() {
  const sel = $("hubCameraSelect");
  const children = state.device?.isHub ? state.device.children || [] : [];
  sel.hidden = children.length === 0;
  if (!children.length) {
    sel.replaceChildren();
    return;
  }
  sel.replaceChildren(...children.map((c) => {
    const label = c.alias || c.model || c.id;
    const o = el("option", null, label);
    o.value = c.id;
    return o;
  }));
  if (state.device.child_id) sel.value = state.device.child_id;
}

$("hubCameraSelect").addEventListener("change", async (e) => {
  const childId = e.target.value;
  if (!childId || !state.device?.isHub || childId === state.device.child_id) return;
  const sel = e.target;
  sel.disabled = true;
  stopTalk(false);
  try {
    const info = await invoke("select_child", { childId });
    state.device = {
      ...state.device,
      ...info,
      twoWayAudio: !!info.two_way_audio,
      liveSupported: info.liveSupported !== false,
    };
    state.clips = [];
    state.dates = new Set();
    state.thumbs.clear();
    showShell(true);
    await startCamera();
  } catch (errObj) {
    const err = asError(errObj);
    addProblem(err.code, err.message, "hub camera");
    toast(t("hub.switchFailed"), "error");
    if (state.device?.child_id) sel.value = state.device.child_id;
  } finally {
    sel.disabled = false;
  }
});
$("ctrlLed").addEventListener("change", (e) => {
  const next = e.target.checked;
  applyCamControl("led", next, () => { state.camControls.led.enabled = next; }, () => { e.target.checked = !next; });
});
$("ctrlFlip").addEventListener("change", (e) => {
  const next = e.target.checked;
  applyCamControl("flip", next, () => { state.camControls.flip.enabled = next; }, () => { e.target.checked = !next; });
});
document.querySelectorAll("#ctrlNv [data-nv]").forEach((b) =>
  b.addEventListener("click", () => {
    const prev = state.camControls?.nightVision?.mode;
    const next = b.dataset.nv;
    if (prev === next) return;
    state.camControls.nightVision.mode = next;
    renderCamControls();
    applyCamControl("night_vision", next, null, () => {
      state.camControls.nightVision.mode = prev;
      renderCamControls();
    });
  }),
);
$("ctrlSpeaker").addEventListener("input", (e) => {
  $("ctrlSpeakerVal").textContent = `${e.target.value}%`;
});
$("ctrlSpeaker").addEventListener("change", (e) => {
  const prev = state.camControls.speaker.volume;
  const next = Number(e.target.value);
  applyCamControl("speaker_volume", next, () => { state.camControls.speaker.volume = next; }, () => {
    e.target.value = String(prev);
    $("ctrlSpeakerVal").textContent = `${prev}%`;
  });
});
$("ctrlMic").addEventListener("input", (e) => {
  $("ctrlMicVal").textContent = `${e.target.value}%`;
});
$("ctrlMic").addEventListener("change", (e) => {
  const prev = state.camControls.microphone.volume;
  const next = Number(e.target.value);
  applyCamControl("mic_volume", next, () => { state.camControls.microphone.volume = next; }, () => {
    e.target.value = String(prev);
    $("ctrlMicVal").textContent = `${prev}%`;
  });
});
$("ctrlMicMute").addEventListener("change", (e) => {
  const next = e.target.checked;
  applyCamControl("mic_mute", next, () => { state.camControls.microphone.mute = next; }, () => { e.target.checked = !next; });
});

async function startCamera() {
  const today = new Date();
  state.month = new Date(today.getFullYear(), today.getMonth(), 1);
  state.selected = isoDate(today);
  renderCalendar();
  loadDates();
  loadClips();
  loadSdInfo();
  loadPtz();
  loadAlarm();
  loadCamControls();
  await Promise.all([waitForPlayer(), loadPrivacy()]);
  if (!state.privacy.enabled && state.device?.liveSupported !== false) {
    startLive();
  } else {
    renderPlayer(state.status);
  }
}

async function waitForPlayer() {
  for (let i = 0; i < 100 && !state.status.ready && !state.status.failed; i++) {
    await new Promise((r) => setTimeout(r, 100));
  }
}

async function startLive() {
  state.pendingPlay = null;
  state.openingClip = null;
  playSeq++;
  updateClipStates();
  if (state.privacy.enabled || state.device?.liveSupported === false) {
    renderPlayer(state.status);
    return;
  }
  try {
    await invoke("start_live", { quality: state.quality });
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "live view");
  }
}

$("btnStartLive").addEventListener("click", () => {
  const st = state.status;
  if (state.privacy.enabled && st.mode !== "clip") setPrivacy(false);
  else if (st.mode === "clip" && st.error && st.path) invoke("play_file", { path: st.path }).catch(() => {});
  else startLive();
});
$("btnBackLive").addEventListener("click", startLive);

document.querySelectorAll("#quality [data-quality]").forEach((b) =>
  b.addEventListener("click", () => {
    state.quality = b.dataset.quality;
    renderQuality();
    startLive();
  }),
);
function renderQuality() {
  document.querySelectorAll("#quality [data-quality]").forEach((b) =>
    b.setAttribute("aria-checked", String(b.dataset.quality === state.quality)),
  );
}

$("btnPlayPause").addEventListener("click", () => {
  if (state.status.mode === "none") startLive();
  else invoke("player_control", { action: "pause" }).catch(() => {});
});
$("btnStop").addEventListener("click", () => {
  if (state.pendingPlay) {
    invoke("cancel_download", { key: state.pendingPlay, kind: "view" }).catch(() => {});
    state.pendingPlay = null;
  }
  invoke("player_control", { action: "stop" }).catch(() => {});
});
$("btnBack10").addEventListener("click", () => invoke("player_control", { action: "seek", value: "-10" }).catch(() => {}));
$("btnFwd10").addEventListener("click", () => invoke("player_control", { action: "seek", value: "10" }).catch(() => {}));
$("btnMute").addEventListener("click", () => invoke("player_control", { action: "mute" }).catch(() => {}));
$("volume").addEventListener("input", (e) => invoke("player_control", { action: "volume", value: e.target.value }).catch(() => {}));
$("seek").addEventListener("input", (e) => {
  state.seeking = true;
  // mpv cannot seek past what is on disk yet.
  const part = downloadedPart(state.status);
  const max = Math.max(0, Math.floor(part * 1000) - 20);
  if (part < 1 && e.target.value > max) e.target.value = max;
});
$("seek").addEventListener("change", (e) => {
  const d = clipLength(state.status);
  invoke("player_control", { action: "seek_to", value: String((e.target.value / 1000) * d) }).catch(() => {});
  state.seeking = false;
});

// The latest watch download of the clip waiting to play, if any.
function pendingView() {
  if (!state.pendingPlay) return null;
  const latest = state.downloads.filter((d) => d.kind === "view" && d.key === state.pendingPlay).pop();
  return latest && isActive(latest) ? latest : { state: "queued", progress: 0 };
}

function downloadedPart(st) {
  const d = state.downloads.find((x) => x.path === st.path && x.state === "downloading");
  return d ? d.progress : 1;
}

async function setFullscreen(on) {
  await appWindow.setFullscreen(on).catch(() => {});
  document.body.classList.toggle("is-fullscreen", on);
  invoke("player_control", { action: "fullscreen", value: on ? "on" : "off" }).catch(() => {});
  if (on) wakeControls();
  else {
    clearTimeout(idleTimer);
    document.body.classList.remove("controls-hidden");
  }
  $("btnFullscreen").setAttribute("aria-label", t(on ? "camera.exitFullscreen" : "camera.fullscreen"));
  $("btnFullscreen").title = t(on ? "camera.exitFullscreen" : "camera.fullscreen");
  lastRect = "";
  requestAnimationFrame(() => requestAnimationFrame(syncRect));
}
$("btnExternal").addEventListener("click", () => {
  const path = state.status.path;
  if (!path) return;
  invoke("player_control", { action: "pause" }).catch(() => {});
  invoke("open_external", { path }).catch((e) => toast(errorText(asError(e).code).title, "error"));
});
$("btnSnapshot").addEventListener("click", async () => {
  try {
    const path = await invoke("take_screenshot");
    toast(t("camera.screenshotSaved", { name: fileName(path) }));
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "screenshot");
    toast(errorText(err.code).title, "error");
  }
});
$("btnFullscreen").addEventListener("click", () => setFullscreen(!document.body.classList.contains("is-fullscreen")));

// Calendar and recordings can be hidden for a bigger picture without going full screen.
// Remembered between runs.
function setSideCollapsed(on) {
  document.body.classList.toggle("side-collapsed", on);
  const key = on ? "camera.showSide" : "camera.hideSide";
  const label = t(key);
  // Kept in step so a language change labels it right too.
  $("btnSide").dataset.i18nAttr = `aria-label:${key};title:${key}`;
  $("btnSide").setAttribute("aria-expanded", String(!on));
  $("btnSide").setAttribute("aria-label", label);
  $("btnSide").title = label;
  localStorage.setItem("sideCollapsed", on ? "1" : "0");
  lastRect = "";
  requestAnimationFrame(() => requestAnimationFrame(syncRect));
}

// A small window has no room for both: the toggle swaps the picture for the recordings.
function setNarrowList(on) {
  document.body.classList.toggle("narrow-list", on);
  if (narrowWindow.matches) {
    const key = on ? "camera.showPicture" : "camera.showSide";
    $("btnSide").dataset.i18nAttr = `aria-label:${key};title:${key}`;
    $("btnSide").setAttribute("aria-label", t(key));
    $("btnSide").title = t(key);
    $("btnSide").setAttribute("aria-expanded", String(on));
  } else {
    setSideCollapsed(document.body.classList.contains("side-collapsed"));
  }
  updateVideoVisibility();
  lastRect = "";
  requestAnimationFrame(() => requestAnimationFrame(syncRect));
}
$("btnSide").addEventListener("click", () => {
  if (narrowWindow.matches) setNarrowList(!document.body.classList.contains("narrow-list"));
  else setSideCollapsed(!document.body.classList.contains("side-collapsed"));
});
narrowWindow.addEventListener("change", () => setNarrowList(false));
setSideCollapsed(localStorage.getItem("sideCollapsed") === "1");
setNarrowList(false);
window.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && document.body.classList.contains("is-fullscreen")) setFullscreen(false);
  if (state.view === "camera" && e.key === " " && !e.target.closest("input, button, select, textarea")) {
    e.preventDefault();
    $("btnPlayPause").click();
  }
});
$("video").addEventListener("dblclick", () => setFullscreen(!document.body.classList.contains("is-fullscreen")));

// ---------------------------------------------------------------- full screen controls
// In full screen the controls go after a few idle seconds and come back on any pointer
// move, click or key. The picture is a native window the page never hears from, so
// moves and double-clicks over it come from the player as "video_input".
const IDLE_MS = 2500;
let idleTimer = 0;
const isFullscreen = () => document.body.classList.contains("is-fullscreen");

function setControlsHidden(on) {
  if (document.body.classList.contains("controls-hidden") === on) return;
  document.body.classList.toggle("controls-hidden", on);
  lastRect = "";
  requestAnimationFrame(syncRect);
}

// Stay while the pointer is on them, a keyboard user is in them, or nothing is playing.
function hideIfIdle() {
  const c = $("controls");
  const busy = c.matches(":hover") || c.querySelector(":focus-visible") || state.status.mode === "none" || state.status.state !== "playing";
  if (busy) idleTimer = setTimeout(hideIfIdle, IDLE_MS);
  else setControlsHidden(true);
}

function wakeControls() {
  clearTimeout(idleTimer);
  if (!isFullscreen()) return;
  setControlsHidden(false);
  idleTimer = setTimeout(hideIfIdle, IDLE_MS);
}

let lastPointer = "";
window.addEventListener("mousemove", (e) => {
  // Layout changes can repeat a move at the same spot; only real movement counts.
  const at = `${e.screenX},${e.screenY}`;
  if (at === lastPointer) return;
  lastPointer = at;
  wakeControls();
});
for (const type of ["mousedown", "keydown", "wheel"]) window.addEventListener(type, wakeControls, { passive: true });

$("video").addEventListener("dblclick", () => setFullscreen(!isFullscreen()));
listen("video_input", (e) => {
  if (e.payload === "dblclick") setFullscreen(!isFullscreen());
  else wakeControls();
});

function playingClip(st) {
  if (st.mode !== "clip" || !st.path) return null;
  return state.clips.find((x) => x.file === st.path || x.cache === st.path) || state.downloads.find((d) => d.path === st.path) || null;
}

// A growing file has no final length yet.
function clipLength(st) {
  const c = playingClip(st);
  return c ? c.end - c.start : st.duration || 0;
}

// Detection types
const DETECTIONS = [
  { name: "person", list: [6], boxes: [4, 8] },
  { name: "vehicle", list: [8], boxes: [6] },
  { name: "pet", list: [9, 33], boxes: [5, 11] },
  { name: "motion", list: [2], boxes: [1, 2, 3] },
].map((d) => ({ ...d, color: `var(--color-det-${d.name})` }));
const listColor = (n) => DETECTIONS.find((d) => d.list.includes(n))?.color;
const boxKind = (n) => DETECTIONS.find((d) => d.boxes.includes(n));

function detectionMarks(spans, length) {
  if (!spans || !length) return "none";
  const stops = DETECTIONS.map(() => []);
  for (const s of spans.split(",")) {
    const m = /^(\d+):(\d+)-(\d+)$/.exec(s);
    const kind = m && boxKind(Number(m[1]));
    if (!kind) continue;
    const a = (m[2] / 1000 / length) * 100;
    const b = Math.max((m[3] / 1000 / length) * 100, a + 0.8);
    stops[DETECTIONS.indexOf(kind)].push(`transparent ${a}%, ${kind.color} ${a}% ${b}%, transparent ${b}%`);
  }
  const layers = stops.filter((x) => x.length).map((x) => `linear-gradient(to right, ${x.join(", ")})`);
  return layers.length ? layers.join(", ") : "none";
}

function boxStyle() {
  const style = {};
  const css = getComputedStyle(document.documentElement);
  for (const d of DETECTIONS) {
    const hex = css.getPropertyValue(`--color-det-${d.name}`).trim();
    const [r, g, b] = [1, 3, 5].map((i) => hex.slice(i, i + 2));
    for (const n of d.boxes) style[n] = [typeName(d.list[0]), `&H${b}${g}${r}&`];
  }
  return style;
}

// refresh for a clip that is still downloading, without blocking player polling
let detectionsAt = 0;
let detectionsBusy = false;
async function refreshDetections(st, now = false) {
  if (st.mode !== "clip" || !st.path) return;
  const pathChanged = !state.detections || state.detections.path !== st.path;
  if (!now && !pathChanged && (detectionsBusy || Date.now() - detectionsAt < 2000)) return;
  detectionsAt = Date.now();
  detectionsBusy = true;
  try {
    const style = state.showBoxes ? boxStyle() : null;
    const spans = await invoke("clip_detections", { path: st.path, style }).catch(() => "");
    state.detections = { path: st.path, spans };
    if (state.status && state.status.path === st.path) renderPlayer(state.status);
  } finally {
    detectionsBusy = false;
  }
}

let playingPath = null;
function renderPlayer(st = state.status) {
  if (!st) return;
  const controls = $("controls");
  const live = st.mode === "live";
  const clip = st.mode === "clip";
  const path = clip ? st.path : null;
  if (path !== playingPath) {
    playingPath = path;
    if (state.view === "camera") renderClips();
  }
  controls.classList.toggle("is-clip", clip);
  controls.classList.toggle("is-paused", !!st.paused || st.mode === "none");
  controls.classList.toggle("is-muted", !!st.muted);
  const pp = $("btnPlayPause");
  const ppLabel = t(st.paused || st.mode === "none" ? "camera.play" : "camera.pause");
  pp.setAttribute("aria-label", ppLabel);
  pp.title = ppLabel;
  const muteLabel = t(st.muted ? "camera.unmute" : "camera.mute");
  $("btnMute").setAttribute("aria-label", muteLabel);
  $("btnMute").title = muteLabel;
  for (const id of ["btnPlayPause", "btnStop", "btnMute", "volume", "btnFullscreen"]) $(id).disabled = !st.ready;
  $("btnStop").disabled = !st.ready || st.mode === "none";
  if (st.ready && document.activeElement !== $("volume") && st.volume != null) $("volume").value = Math.round(st.volume);

  $("livePlate").hidden = !(live && st.state === "playing" && !st.error);
  $("btnBackLive").hidden = !clip;
  const tip = $("clipTip");
  if (tip.hidden === clip) {
    tip.hidden = !clip;
    $("quality").hidden = clip;
    lastRect = "";
    requestAnimationFrame(syncRect);
  }
  renderPtz();
  renderTalk();
  $("btnSnapshot").disabled = !st.ready || st.mode === "none" || st.state !== "playing";
  if (clip && st.path) {
    const c = playingClip(st);
    $("playerTitle").textContent = c
      ? t("camera.clipTitle", { date: fmtDay(new Date(c.start * 1000), { day: "numeric", month: "short" }), time: fmtClock(c.start) })
      : fileName(st.path);
  } else {
    $("playerTitle").textContent = t("camera.liveTitle");
  }

  $("timeNow").textContent = live ? "" : fmtLen(st.position);
  const length = clipLength(st);
  $("timeTotal").textContent = fmtLen(length);
  if (clip && !state.seeking && length) $("seek").value = Math.round(((st.position || 0) / length) * 1000);
  $("seek").style.setProperty("--played", `${$("seek").value / 10}%`);
  $("seek").style.setProperty("--loaded", `${downloadedPart(st) * 100}%`);
  const det = state.detections;
  $("seek").style.setProperty("--marks", clip && det && det.path === st.path ? detectionMarks(det.spans, length) : "none");
  $("btnBoxes").setAttribute("aria-pressed", String(!!state.showBoxes));

  // Message shown in the video box whenever the picture is not
  const msg = $("videoMsgText");
  const detail = $("videoMsgDetail");
  const btn = $("btnStartLive");
  detail.hidden = true;
  btn.hidden = false;
  btn.textContent = t("camera.startLive");
  const pending = pendingView();
  let loading = false;
  if (!st.ready) {
    if (st.failed) {
      const info = errorText("ERR_PLAYER_START");
      msg.textContent = info.title;
      detail.textContent = info.explanation;
      detail.hidden = false;
    } else {
      msg.textContent = t("camera.playerStarting");
      loading = true;
    }
    btn.hidden = true;
  } else if (st.error) {
    const info = errorText(st.error);
    msg.textContent = info.title;
    detail.textContent = info.explanation;
    detail.hidden = false;
    btn.textContent = t("camera.retry");
  } else if (state.openingClip || pending) {
    // A clip was clicked and is either downloading or opening in mpv.
    if (pending && pending.state === "downloading") {
      msg.textContent = t("camera.loadingClip", { percent: Math.round(pending.progress * 100) });
    } else if (pending && state.downloads.some((d) => d.kind === "save" && isActive(d))) {
      msg.textContent = t("camera.waitingClip");
    } else {
      msg.textContent = t("camera.opening");
    }
    btn.hidden = true;
    loading = true;
  } else if (state.privacy.enabled && st.mode !== "clip") {
    msg.textContent = t("privacy.activeTitle");
    detail.textContent = t("privacy.activeDetail");
    detail.hidden = false;
    btn.textContent = t("privacy.turnOff");
  } else if (state.device?.liveSupported === false && st.mode !== "clip") {
    msg.textContent = t("hub.noLiveTitle");
    detail.textContent = t("hub.noLiveDetail");
    detail.hidden = false;
    btn.hidden = true;
  } else if (st.mode === "none") {
    msg.textContent = t(st.livePaused ? "camera.livePaused" : "camera.stopped");
  } else if (st.state !== "playing") {
    msg.textContent = t("camera.opening");
    btn.hidden = true;
    loading = true;
  }
  $("videoSpinner").hidden = !loading;

  // Playing, but the player has caught up with what has arrived so far.
  const part = downloadedPart(st);
  const behind = part < 1 && length > 0 && (st.position || 0) >= part * length - 1;
  $("buffering").hidden = !(clip && !st.paused && (st.buffering || behind));

  if (st.error && st.error !== state.lastPlayerError) {
    addProblem(st.error, st.detail, live ? "live view" : "playback");
  }
  state.lastPlayerError = st.error || null;
}

// The player is only asked for its state while signed in: 400 ms on the camera
// page, slower elsewhere, so the app sits idle on the other screens.
async function pollPlayer() {
  if (state.connected) {
    try {
      state.status = await invoke("player_status");
      renderPlayer(state.status);
      refreshDetections(state.status);
    } catch {
      /* keep polling */
    }
    updateVideoVisibility();
  }
  setTimeout(pollPlayer, !state.connected ? 1000 : state.view === "camera" ? 400 : 2000);
}

// ---------------------------------------------------------------- calendar
function renderCalendar() {
  const first = state.month;
  $("monthName").textContent = new Intl.DateTimeFormat(intlLocale(), { month: "long", year: "numeric" }).format(first);
  const weekStart = Number(t("calendar.weekStart")) || 0;
  const names = t("calendar.weekdays");
  const wd = $("weekdays");
  wd.replaceChildren();
  for (let i = 0; i < 7; i++) {
    // names are listed Monday first
    const idx = (weekStart + i + 6) % 7;
    wd.append(el("span", null, Array.isArray(names) ? names[idx] : ""));
  }
  const days = $("days");
  days.replaceChildren();
  const offset = (first.getDay() - weekStart + 7) % 7;
  const start = new Date(first.getFullYear(), first.getMonth(), 1 - offset);
  const lastOfMonth = new Date(first.getFullYear(), first.getMonth() + 1, 0);
  const cells = Math.ceil((offset + lastOfMonth.getDate()) / 7) * 7;
  const today = isoDate(new Date());
  const tpl = $("tplDay");
  for (let i = 0; i < cells; i++) {
    const d = new Date(start.getFullYear(), start.getMonth(), start.getDate() + i);
    const iso = isoDate(d);
    const b = tpl.content.firstElementChild.cloneNode(true);
    b.textContent = d.getDate();
    b.dataset.date = iso;
    const has = state.dates.has(iso);
    b.classList.toggle("is-other", d.getMonth() !== first.getMonth());
    b.classList.toggle("has-rec", has);
    if (iso === today) b.setAttribute("aria-current", "date");
    b.setAttribute("aria-selected", String(iso === state.selected));
    b.tabIndex = iso === state.selected ? 0 : -1;
    b.setAttribute("aria-label", t(has ? "calendar.dayLabelRec" : "calendar.dayLabel", { date: fmtDay(d, { weekday: "long", day: "numeric", month: "long", year: "numeric" }) }));
    b.addEventListener("click", () => selectDate(iso));
    days.append(b);
  }
  const latest = new Date(new Date().getFullYear(), new Date().getMonth(), 1);
  $("btnNextMonth").disabled = first >= latest;
}

function selectDate(iso) {
  state.selected = iso;
  const d = fromIso(iso);
  if (d.getMonth() !== state.month.getMonth() || d.getFullYear() !== state.month.getFullYear()) {
    state.month = new Date(d.getFullYear(), d.getMonth(), 1);
  }
  renderCalendar();
  $("days").querySelector(`[data-date="${iso}"]`)?.focus();
  loadClips();
}

$("days").addEventListener("keydown", (e) => {
  const moves = { ArrowLeft: -1, ArrowRight: 1, ArrowUp: -7, ArrowDown: 7 };
  if (!(e.key in moves) || !state.selected) return;
  e.preventDefault();
  const d = fromIso(state.selected);
  d.setDate(d.getDate() + moves[e.key]);
  if (d > new Date()) return;
  selectDate(isoDate(d));
});
$("btnPrevMonth").addEventListener("click", () => {
  state.month = new Date(state.month.getFullYear(), state.month.getMonth() - 1, 1);
  renderCalendar();
});
$("btnNextMonth").addEventListener("click", () => {
  state.month = new Date(state.month.getFullYear(), state.month.getMonth() + 1, 1);
  renderCalendar();
});
$("btnRefresh").addEventListener("click", () => {
  loadDates();
  loadClips();
  loadSdInfo();
});

async function loadSdInfo() {
  const bar = $("sdBar");
  try {
    const info = await invoke("sd_info");
    if (!info || !info.supported) {
      bar.hidden = true;
      return;
    }
    const statusKey = info.status || "unknown";
    const statusLabel = t(`calendar.sdStatus.${statusKey}`);
    const isWarn = statusKey !== "normal";
    let label = t("calendar.sdCard");
    if (info.usedGb != null && info.totalGb != null) {
      label = t("calendar.sdUsage", { used: info.usedGb.toFixed(1), total: info.totalGb.toFixed(1) });
    } else if (info.percent != null) {
      label = t("calendar.sdUsagePercent", { percent: Math.round(info.percent) });
    }
    $("sdText").textContent = label;
    $("sdStatus").textContent = statusLabel.startsWith("calendar.sdStatus.") ? statusKey : statusLabel;
    const pct = info.percent != null ? Math.max(0, Math.min(100, info.percent)) : 0;
    $("sdFill").style.setProperty("--p", String(pct / 100));
    $("sdProgress").setAttribute("aria-valuenow", String(Math.round(pct)));
    bar.classList.toggle("is-warn", isWarn || pct >= 95);
    bar.hidden = false;
  } catch {
    bar.hidden = true;
  }
}

async function loadDates() {
  const calState = $("calState");
  calState.hidden = false;
  calState.classList.remove("is-error");
  calState.textContent = t("calendar.loading");
  $("btnRefresh").disabled = true;
  try {
    const dates = await invoke("recording_dates");
    state.dates = new Set(dates);
    calState.hidden = true;
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "recording days");
    calState.classList.add("is-error");
    calState.textContent = errorText(err.code).title;
  } finally {
    $("btnRefresh").disabled = false;
    renderCalendar();
  }
}

// ---------------------------------------------------------------- the board
let clipsRequest = 0;
async function loadClips() {
  const req = ++clipsRequest;
  const date = state.selected;
  $("clipsTitle").textContent = fmtDay(fromIso(date));
  $("clipsCount").textContent = "";
  setClipsState(null);
  const list = $("clipList");
  list.replaceChildren(...Array.from({ length: 5 }, () => el("li", "skeleton")));
  list.setAttribute("aria-busy", "true");
  try {
    const clips = await invoke("list_recordings", { date });
    if (req !== clipsRequest) return;
    state.clips = clips;
    renderClips();
  } catch (e) {
    if (req !== clipsRequest) return;
    const err = asError(e);
    addProblem(err.code, err.message, "recordings");
    state.clips = [];
    list.replaceChildren();
    const info = errorText(err.code);
    setClipsState(info.title, info.explanation, true);
  } finally {
    list.removeAttribute("aria-busy");
  }
}

function setClipsState(text, hint, isError) {
  const box = $("clipsState");
  box.hidden = !text;
  box.classList.toggle("is-error", !!isError);
  $("clipsStateText").textContent = text || "";
  $("clipsStateHint").textContent = hint || "";
  $("btnClipsRetry").hidden = !isError;
}
$("btnClipsRetry").addEventListener("click", loadClips);

state.newestFirst = localStorage.getItem("clipsNewestFirst") !== "false";
$("btnSort").addEventListener("click", () => {
  state.newestFirst = !state.newestFirst;
  localStorage.setItem("clipsNewestFirst", String(state.newestFirst));
  renderClips();
});

const isActive = (d) => d.state === "queued" || d.state === "downloading";
const saves = () => state.downloads.filter((d) => d.kind === "save");

function clipSave(c) {
  return saves().filter((d) => d.key === c.key).pop() || null;
}

function clipJob(c) {
  return state.downloads.find((d) => d.key === c.key && isActive(d)) || null;
}

const PAW = '<circle cx="5" cy="8" r="2"/><circle cx="9" cy="5" r="2"/><circle cx="13" cy="5" r="2"/><circle cx="16" cy="9" r="2"/><path d="M10.5 9c-3 0-5.5 4.5-5.5 6.5C5 17 6.5 17.5 8 17s1.5-.5 2.5-.5 1.5.5 2.5.5 3-.5 3-2c0-2-2.5-6-5.5-6z"/>';
const ICONS = {
  2: '<circle cx="12.5" cy="3.5" r="2"/><path d="M6 9l3-2.5h3.5l2 3 2.5.5M11.5 6.5L9.5 12l-4 1.5-2 3.5M9.5 12l3 2.5-.5 4" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>',
  6: '<circle cx="10" cy="5" r="3"/><path d="M4 18c0-4 2.6-7 6-7s6 3 6 7z"/>',
  8: '<path d="M5.5 5h9l2 5H18a1 1 0 011 1v4h-2a2 2 0 01-4 0H7a2 2 0 01-4 0H1v-4a1 1 0 011-1h1.5zm1.3 2l-1 3h8.4l-1-3z"/>',
  9: PAW,
  33: PAW,
};
const OTHER_ICON = '<circle cx="10" cy="10" r="4"/>';
const DOWNLOAD_ICON = '<path d="M9 3h2v8l3-3 1.4 1.4L10 14.8 4.6 9.4 6 8l3 3zM4 16h12v2H4z"/>';
const CHECK_ICON = '<path d="M8 13.2l-3.6-3.6L3 11l5 5 9-9-1.4-1.4z"/>';
const svg = (paths) => {
  const s = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  s.setAttribute("viewBox", "0 0 20 20");
  s.setAttribute("aria-hidden", "true");
  s.innerHTML = paths;
  return s;
};

function typeName(n) {
  const name = t(`clips.types.${n}`);
  return name === `clips.types.${n}` ? t("clips.detection") : name;
}

const clipTypes = (c) => (c.types || []).filter((n) => n !== 1);

function clipKind(c) {
  const types = clipTypes(c);
  if (!types.length) return t(c.motion ? "clips.motion" : "clips.continuous");
  return [...new Set(types.map(typeName))].join(", ");
}

// Motion is left out: every detection has it.
function renderFilter() {
  const counts = new Map();
  for (const c of state.clips) for (const n of new Set(clipTypes(c))) counts.set(n, (counts.get(n) || 0) + 1);
  counts.delete(2);
  const typed = state.clips.some((c) => clipTypes(c).length);
  const options = [["all", t("clips.all")]];
  for (const [n, count] of [...counts].sort((a, b) => a[0] - b[0])) options.push([String(n), `${typeName(n)} ${count}`]);
  // Cameras without a detection list.
  if (!typed && state.clips.some((c) => c.motion) && state.clips.some((c) => !c.motion)) options.push(["motion", t("clips.motion")]);
  if (!options.some(([v]) => v === state.filter)) state.filter = "all";
  $("clipFilter").replaceChildren(...options.map(([value, label]) => {
    const b = el("button", null, label);
    b.type = "button";
    b.setAttribute("role", "radio");
    b.setAttribute("aria-checked", String(value === state.filter));
    b.addEventListener("click", () => {
      state.filter = value;
      renderClips();
    });
    return b;
  }));
  $("clipFilter").hidden = options.length < 2;
}

function clipShown(c) {
  if (state.filter === "all") return true;
  if (state.filter === "motion") return c.motion;
  return clipTypes(c).includes(Number(state.filter));
}

// ---------------------------------------------------------------- thumbnails
// Only for clips in view, a few per call.
const thumbWanted = new Set();
let thumbBusy = false;
const thumbObserver = new IntersectionObserver((entries) => {
  for (const e of entries) {
    if (!e.isIntersecting) continue;
    thumbWanted.add(Number(e.target.dataset.start));
    thumbObserver.unobserve(e.target);
  }
  loadThumbs();
}, { root: $("clipList"), rootMargin: "200px" });

function applyThumb(start, url) {
  state.thumbs.set(start, url);
  if (!url) return;
  document.querySelectorAll(`img.clip-img[data-start="${start}"]`).forEach((img) => {
    if (img.src !== url) img.src = url;
  });
}

async function loadThumbs() {
  // The camera serves one recording stream at a time.
  // Wait for the whole queue: each fetch would hold the next download back.
  const downloading = state.downloads.some(isActive);
  if (thumbBusy || !thumbWanted.size || !state.connected || downloading) return;
  thumbBusy = true;
  const starts = [...thumbWanted].slice(0, 12);
  starts.forEach((s) => thumbWanted.delete(s));
  try {
    const got = await invoke("clip_thumbnails", { starts });
    for (const s of starts) {
      // Missing key: camera busy, asked again on the next render.
      if (!(s in got)) continue;
      applyThumb(s, got[s]);
    }
  } catch (e) {
    const err = asError(e);
    invoke("log_line", { line: `thumbnails failed: ${err.code} ${err.message}` }).catch(() => {});
  } finally {
    thumbBusy = false;
  }
  loadThumbs();
}

function clipThumb(c, dl) {
  const box = el("span", "clip-thumb");
  // The camera keeps an image only for detection recordings.
  if (c.motion) {
    const img = el("img", "clip-img");
    img.alt = "";
    img.dataset.start = c.start;
    const url = state.thumbs.get(c.start);
    if (url) img.src = url;
    else if (url === undefined) thumbObserver.observe(img);
    box.append(img);
  }
  box.append(el("span", "clip-len num", fmtLen(c.end - c.start)));
  if (c.file) {
    const done = el("span", "clip-done");
    done.title = t("clips.downloaded");
    done.append(svg(CHECK_ICON));
    box.append(done);
  } else if (dl) {
    const bar = el("span", "clip-progress");
    bar.style.setProperty("--p", String(dl.progress || 0));
    box.append(bar);
  }
  return box;
}

function renderClips() {
  thumbObserver.disconnect();
  renderFilter();
  const sort = $("btnSort");
  sort.setAttribute("aria-pressed", String(state.newestFirst));
  sort.classList.toggle("is-reversed", !state.newestFirst);
  sort.title = t(state.newestFirst ? "clips.newestFirst" : "clips.oldestFirst");

  const list = $("clipList");
  const shown = state.clips.filter(clipShown);
  if (state.newestFirst) shown.reverse();
  const n = state.clips.length;
  $("clipsCount").textContent = n ? (n === 1 ? t("clips.countOne") : t("clips.count", { n })) : "";
  if (!n) setClipsState(t("clips.empty"), t("clips.emptyHint"));
  else if (!shown.length) setClipsState(t("clips.emptyFilter"));
  else setClipsState(null);

  const current = state.status.mode === "clip" ? state.status.path : null;
  const loadingKey = state.openingClip || state.pendingPlay;
  list.replaceChildren(
    ...shown.map((c) => {
      const li = el("li", "clip");
      li.dataset.key = c.key;
      const dl = clipSave(c);
      const job = clipJob(c);
      const isLoading = loadingKey === c.key;
      if (isLoading || (current && [c.file, c.cache, job?.path].includes(current))) li.classList.add("is-current");
      if (isLoading) li.classList.add("is-loading");
      const start = fmtClock(c.start);
      const length = fmtLen(c.end - c.start);

      const main = el("button", "clip-main");
      main.type = "button";
      main.title = t("clips.until", { time: fmtClock(c.end), length });
      main.setAttribute("aria-label", `${t("clips.playClip", { time: start })}, ${clipKind(c)}, ${length}`);
      main.addEventListener("click", () => playClip(c));
      const icons = el("span", "clip-icons");
      const types = clipTypes(c);
      for (const n of types) {
        const i = el("span", "clip-icon");
        i.title = typeName(n);
        if (listColor(n)) i.style.color = listColor(n);
        i.append(svg(ICONS[n] || OTHER_ICON));
        icons.append(i);
      }
      if (!types.length) icons.append(el("span", "clip-kind", clipKind(c)));
      const info = el("span", "clip-info");
      info.append(el("span", "clip-time", start), icons);
      main.append(clipThumb(c, job), info);

      const actions = el("div", "clip-actions");
      fillClipActions(actions, c, dl, start);
      li.append(main, actions);
      return li;
    }),
  );
}

function fillClipActions(actions, c, dl, start) {
  const busy = dl && isActive(dl);
  const sig = busy
    ? `busy:${dl.state}:${Math.round(dl.progress * 100)}`
    : c.file
      ? "done"
      : dl && dl.state === "failed"
        ? "failed"
        : "idle";
  if (actions.dataset.sig === sig) return;
  actions.dataset.sig = sig;
  actions.replaceChildren();
  if (busy) {
    actions.append(el("span", "clip-state num", dl.state === "queued" ? t("clips.queued") : t("clips.downloading", { percent: Math.round(dl.progress * 100) })));
  } else if (!c.file) {
    const failed = dl && dl.state === "failed";
    const get = el("button", `icon-btn${failed ? " icon-btn--failed" : ""}`);
    get.type = "button";
    const label = failed ? `${t("clips.failed")}, ${t("clips.retry")}` : t("clips.downloadClip", { time: start });
    get.setAttribute("aria-label", label);
    get.title = failed ? label : t("clips.download");
    get.append(svg(DOWNLOAD_ICON));
    get.addEventListener("click", () => queueDownload(c));
    actions.append(get);
  }
}

// Update clip rows in-place on download progress so buttons are never destroyed mid-click.
function updateClipStates() {
  const list = $("clipList");
  const rows = list.querySelectorAll("li.clip[data-key]");
  if (!rows.length) {
    if (state.clips.length) renderClips();
    return;
  }
  const byKey = new Map(state.clips.map((c) => [c.key, c]));
  const current = state.status.mode === "clip" ? state.status.path : null;
  const loadingKey = state.openingClip || state.pendingPlay;
  for (const li of rows) {
    const c = byKey.get(li.dataset.key);
    if (!c) continue;
    const dl = clipSave(c);
    const job = clipJob(c);
    const isLoading = loadingKey === c.key;
    li.classList.toggle("is-current", isLoading || !!(current && [c.file, c.cache, job?.path].includes(current)));
    li.classList.toggle("is-loading", isLoading);
    const thumb = li.querySelector(".clip-thumb");
    if (thumb) {
      let prog = thumb.querySelector(".clip-progress");
      if (job && isActive(job)) {
        if (!prog) {
          prog = el("span", "clip-progress");
          thumb.append(prog);
        }
        prog.style.setProperty("--p", String(job.progress));
      } else if (prog) {
        prog.remove();
      }
      if (c.file && !thumb.querySelector(".clip-done")) {
        const done = el("span", "clip-done");
        done.title = t("clips.downloaded");
        done.append(svg(CHECK_ICON));
        thumb.append(done);
      }
    }
    const actions = li.querySelector(".clip-actions");
    if (actions) fillClipActions(actions, c, dl, fmtClock(c.start));
  }
}

async function queueDownload(c) {
  try {
    await invoke("queue_download", { start: c.start, end: c.end });
  } catch (e) {
    const err = asError(e);
    addProblem(err.code, err.message, "download");
    toast(errorText(err.code).title, "error");
  }
}

let playSeq = 0;
async function playClip(c) {
  if (listInPlace()) setNarrowList(false); // picked from the list: back to the picture
  const seq = ++playSeq;
  state.openingClip = c.key;
  state.pendingPlay = c.key;
  updateVideoVisibility();
  renderPlayer(state.status);
  updateClipStates();
  try {
    if (c.file) {
      await invoke("play_file", { path: c.file });
      if (seq === playSeq) {
        state.pendingPlay = null;
        state.openingClip = null;
      }
      return;
    }
    const v = await invoke("view_clip", { start: c.start, end: c.end });
    if (seq !== playSeq) return;
    if (v.ready) {
      c.cache = v.path;
      await invoke("play_file", { path: v.path });
      if (seq === playSeq) {
        state.pendingPlay = null;
        state.openingClip = null;
      }
    } else {
      // Stop the previous clip so its audio does not keep playing while the new one loads.
      if (state.status.mode !== "none") {
        invoke("player_control", { action: "stop" }).catch(() => {});
      }
      state.openingClip = null;
      toast(t("clips.downloadToPlay"));
    }
  } catch (e) {
    if (seq === playSeq) {
      state.pendingPlay = null;
      state.openingClip = null;
    }
    const err = asError(e);
    addProblem(err.code, err.message, "playback");
    toast(errorText(err.code).title, "error");
  } finally {
    updateVideoVisibility();
    renderPlayer(state.status);
    updateClipStates();
  }
}

// ---------------------------------------------------------------- downloads
function openDownloadedClip(key, path, growing = false) {
  state.openingClip = key;
  state.pendingPlay = null;
  updateVideoVisibility();
  renderPlayer(state.status);
  invoke("play_file", growing ? { path, growing: true } : { path })
    .catch((e) => {
      const err = asError(e);
      addProblem(err.code, err.message, "playback");
      toast(errorText(err.code).title, "error");
    })
    .finally(() => {
      if (state.openingClip === key) state.openingClip = null;
      updateVideoVisibility();
      renderPlayer(state.status);
      updateClipStates();
    });
}

function onDownloads(list) {
  const id = (d) => `${d.kind}:${d.key}`;
  const before = new Map(state.downloads.map((d) => [id(d), d.state]));
  state.downloads = list;
  const latestPending = state.pendingPlay
    ? list.filter((d) => d.kind === "view" && d.key === state.pendingPlay).pop()
    : null;
  if (latestPending) {
    if (latestPending.state === "downloading" && latestPending.progress > 0) {
      openDownloadedClip(latestPending.key, latestPending.path, true);
    } else if (latestPending.state === "done") {
      openDownloadedClip(latestPending.key, latestPending.path, false);
    } else if (latestPending.state === "failed" || latestPending.state === "cancelled") {
      state.pendingPlay = null;
    }
  }
  for (const d of list) {
    const was = before.get(id(d));
    if (was === d.state) continue;
    if (d.state === "done" && was) {
      const c = state.clips.find((x) => x.key === d.key);
      if (d.kind === "save") {
        toast(t("downloads.finishedToast", { name: fileName(d.path) }));
        if (c) c.file = d.path;
      } else if (c) c.cache = d.path;
    } else if (d.state === "failed" && was) {
      addProblem(d.error?.code || "ERR_DOWNLOAD_FAILED", d.error?.message, "download");
      toast(errorText(d.error?.code || "ERR_DOWNLOAD_FAILED").title, "error");
    }
  }
  const active = saves().filter(isActive).length;
  $("dlCount").hidden = active === 0;
  $("dlCount").textContent = active;
  if (state.view === "camera") {
    updateClipStates();
    if (state.pendingPlay || state.openingClip) {
      updateVideoVisibility();
      renderPlayer(state.status);
    }
  }
  if (state.view === "downloads") renderDownloads();
  loadThumbs();
}

async function renderDownloads() {
  const folder = await invoke("output_dir").catch(() => "");
  $("dlFolder").textContent = folder;
  const rows = $("dlRows");
  const list = saves().reverse();
  $("dlTable").hidden = list.length === 0;
  $("dlEmpty").hidden = list.length > 0;
  $("btnClearFinished").disabled = !list.some((d) => !["queued", "downloading"].includes(d.state));
  rows.replaceChildren(
    ...list.map((d) => {
      const tr = el("tr");
      const name = el("td");
      const box = el("div", "dl-name");
      box.append(
        el("span", "dl-when", `${fmtDay(new Date(d.start * 1000), { day: "numeric", month: "short" })} ${fmtClock(d.start)}`),
        el("span", "dl-file", fileName(d.path)),
      );
      name.append(box);

      const status = el("td");
      const sbox = el("div", `dl-status${d.state === "failed" ? " dl-status--failed" : d.state === "done" ? " dl-status--done" : ""}`);
      const pct = Math.round((d.progress || 0) * 100);
      const label =
        d.state === "downloading" ? t("downloads.downloading", { percent: pct })
        : d.state === "failed" ? `${t("downloads.failed")}: ${errorText(d.error?.code || "ERR_DOWNLOAD_FAILED").title}`
        : t(`downloads.${d.state}`);
      sbox.append(el("span", "num", label));
      if (d.state === "downloading" || d.state === "queued") {
        const bar = el("div", "bar");
        const fill = el("span");
        fill.style.setProperty("--p", String(d.progress || 0));
        bar.append(fill);
        sbox.append(bar);
      }
      status.append(sbox);

      const act = el("td");
      const add = (label, cls, fn) => {
        const b = el("button", `btn ${cls}`, label);
        b.type = "button";
        b.addEventListener("click", fn);
        act.append(b);
      };
      if (d.state === "queued" || d.state === "downloading") add(t("downloads.cancel"), "btn--outline", () => invoke("cancel_download", { key: d.key }));
      if (d.state === "done") {
        add(t("downloads.play"), "btn--outline", () => {
          setView("camera");
          invoke("play_file", { path: d.path }).catch((e) => toast(errorText(asError(e).code).title, "error"));
        });
        add(t("downloads.showFile"), "btn--quiet", () => invoke("reveal_path", { path: d.path }));
      }
      if (d.state === "failed" || d.state === "cancelled") add(t("downloads.retry"), "btn--outline", () => queueDownload(d));
      tr.append(name, status, act);
      return tr;
    }),
  );
}

$("btnClearFinished").addEventListener("click", () => invoke("clear_finished_downloads"));
for (const id of ["btnOpenFolder", "btnOpenFolder2"]) {
  $(id).addEventListener("click", async () => invoke("reveal_path", { path: await invoke("output_dir") }));
}
for (const id of ["btnChangeFolder", "btnChangeFolder2"]) {
  $(id).addEventListener("click", async () => {
    state.dialogOpen = true;
    updateVideoVisibility();
    try {
      const picked = await dialog.open({ directory: true, defaultPath: await invoke("output_dir") });
      if (picked) {
        await invoke("set_output_dir", { path: picked });
        if (state.view === "settings") renderSettings();
        if (state.view === "downloads") renderDownloads();
        if (state.connected) loadClips();
      }
    } catch (e) {
      const err = asError(e);
      addProblem(err.code, err.message, "downloads folder");
      toast(errorText(err.code).title, "error");
    } finally {
      state.dialogOpen = false;
      updateVideoVisibility();
    }
  });
}

// ---------------------------------------------------------------- problems page
$("btnOpenLogs").addEventListener("click", async () => {
  const info = await invoke("app_info");
  invoke("reveal_path", { path: info.logsDir });
});
$("btnClearProblems").addEventListener("click", () => {
  state.problems = [];
  localStorage.setItem("problems", "[]");
  renderProblems();
});

// ---------------------------------------------------------------- settings
function renderLanguageControls() {
  const langs = languageList();
  const cur = languageCode();
  for (const id of ["language", "loginLanguage"]) {
    const sel = $(id);
    if (!sel) continue;
    sel.replaceChildren(...langs.map((l) => {
      const o = el("option", null, l.name);
      o.value = l.code;
      return o;
    }));
    sel.value = cur;
  }
  const translated = t("settings.language");
  const label = cur !== "en" && translated && translated !== "Language"
    ? `${translated} / Language`
    : "Language";
  if ($("sLangLabel")) $("sLangLabel").textContent = label;
  if ($("loginLangLabel")) $("loginLangLabel").textContent = label;
}

async function renderSettings() {
  const cfg = await invoke("settings_get").catch(() => ({}));
  renderLanguageControls();
  state.micId = cfg.talk_mic_id || "";
  renderMicPicker();
  $("sFolder").textContent = await invoke("output_dir").catch(() => "");
  $("checkUpdates").checked = cfg.check_updates !== false;
  renderCacheSize(await invoke("cache_size").catch(() => 0));
}

function renderCacheSize(bytes) {
  const mb = new Intl.NumberFormat(intlLocale(), { style: "unit", unit: "megabyte", maximumFractionDigits: 0 });
  $("cacheSize").textContent = t("settings.cacheUsed", { size: mb.format(bytes / 1048576) });
}

$("btnClearCache").addEventListener("click", async () => {
  renderCacheSize(await invoke("clear_cache").catch(() => 0));
  state.thumbs.clear();
  state.clips.forEach((c) => (c.cache = null));
  if (state.connected) renderClips();
});

async function renderAbout() {
  const info = await invoke("app_info").catch(() => ({}));
  const na = t("common.notAvailable");
  $("vApp").textContent = info.version || na;
  $("vPytapo").textContent = info.pytapo || na;
  $("vMpv").textContent = info.libmpv || na;
}

async function renderMicPicker(requestAccess = false) {
  const sel = $("micDevice");
  const def = el("option", null, t("settings.microphoneDefault"));
  def.value = "";
  const opts = [def];
  try {
    if (navigator.mediaDevices?.enumerateDevices) {
      let list = (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === "audioinput");
      const hidden = list.length === 0 || list.every((d) => !d.deviceId || !d.label);
      if (hidden && navigator.mediaDevices.getUserMedia) {
        let shouldAsk = requestAccess;
        if (!shouldAsk && navigator.permissions?.query) {
          try {
            const p = await navigator.permissions.query({ name: "microphone" });
            shouldAsk = p.state === "granted";
          } catch {}
        }
        if (shouldAsk) {
          try {
            const tmp = await navigator.mediaDevices.getUserMedia({ audio: true });
            tmp.getTracks().forEach((tr) => tr.stop());
            list = (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === "audioinput");
          } catch {}
        }
      }
      let idx = 1;
      for (const d of list) {
        if (!d.deviceId || d.deviceId === "default" || d.deviceId === "communications") continue;
        const o = el("option", null, d.label || `${t("settings.microphone")} ${idx++}`);
        o.value = d.deviceId;
        opts.push(o);
      }
    }
  } catch {}
  sel.replaceChildren(...opts);
  sel.value = opts.some((o) => o.value === state.micId) ? state.micId : "";
}

$("btnRefreshMics").addEventListener("click", () => renderMicPicker(true));

$("micDevice").addEventListener("change", (e) => {
  state.micId = e.target.value;
  invoke("settings_set", { patch: { talk_mic_id: state.micId } }).catch(() => {});
});

async function onLanguageChange(next) {
  const code = await setLanguage(next);
  await invoke("settings_set", { patch: { language: code } }).catch(() => {});
  renderLanguageControls();
  document.querySelectorAll("[data-reveal]").forEach((b) => {
    const input = $(b.dataset.reveal);
    if (input) b.textContent = t(input.type === "text" ? "login.hide" : "login.show");
  });
  renderCalendar();
  if (state.connected) {
    renderFilter();
    renderClips();
  }
  renderSettings();
  renderQuality();
  renderPtz();
  renderTalk();
  renderDownloads();
  renderProblems();
  showShell(state.connected);
  if (state.selected) $("clipsTitle").textContent = fmtDay(fromIso(state.selected));
  if (state.status) {
    renderPlayer(state.status);
    refreshDetections(state.status, true);
  }
}
$("language").addEventListener("change", (e) => onLanguageChange(e.target.value));
$("loginLanguage").addEventListener("change", (e) => onLanguageChange(e.target.value));
$("btnLocales").addEventListener("click", () => invoke("open_locales_folder"));
$("btnBoxes").addEventListener("click", () => {
  state.showBoxes = !state.showBoxes;
  invoke("settings_set", { patch: { show_detection_boxes: state.showBoxes } }).catch(() => {});
  if (state.status) refreshDetections(state.status, true).then(() => renderPlayer(state.status));
});
$("checkUpdates").addEventListener("change", (e) => invoke("settings_set", { patch: { check_updates: e.target.checked } }));
$("btnDataFolder").addEventListener("click", async () => {
  const info = await invoke("app_info");
  invoke("reveal_path", { path: info.dataDir });
});
document.querySelectorAll("[data-link]").forEach((b) => b.addEventListener("click", () => invoke("open_link", { url: b.dataset.link })));

$("btnCheckNow").addEventListener("click", async () => {
  const btn = $("btnCheckNow");
  const out = $("updateStatus");
  btn.classList.add("is-loading");
  btn.disabled = true;
  out.textContent = t("settings.checking");
  try {
    const rel = await invoke("check_update", { manual: true });
    if (rel && rel.newer) {
      out.textContent = t("settings.updateFound", { version: rel.version });
      openUpdate(rel);
    } else out.textContent = t("settings.upToDate");
  } catch {
    out.textContent = t("settings.checkFailed");
  } finally {
    btn.classList.remove("is-loading");
    btn.disabled = false;
  }
});

// ---------------------------------------------------------------- update dialog
let pendingRelease = null;
function openUpdate(rel) {
  pendingRelease = rel;
  $("updTitle").textContent = t("update.title", { version: rel.version });
  $("updName").textContent = rel.name && rel.name !== `v${rel.version}` ? rel.name : "";
  $("updName").hidden = !$("updName").textContent;
  invoke("app_info").then((i) => ($("updBody").textContent = t("update.body", { current: i.version })));
  state.dialogOpen = true;
  updateVideoVisibility();
  $("updateDialog").showModal();
}
$("updateDialog").addEventListener("close", () => {
  state.dialogOpen = false;
  updateVideoVisibility();
});
$("btnUpdDownload").addEventListener("click", () => {
  if (pendingRelease) invoke("open_link", { url: pendingRelease.url });
  $("updateDialog").close();
});
$("btnUpdLater").addEventListener("click", () => $("updateDialog").close());
$("btnUpdSkip").addEventListener("click", () => {
  if (pendingRelease) invoke("settings_set", { patch: { skipped_version: pendingRelease.version } });
  $("updateDialog").close();
});

// ---------------------------------------------------------------- boot
async function boot() {
  const cfg = await invoke("settings_get").catch(() => ({}));
  await initI18n(cfg.language || "en");
  apply(document);
  renderLanguageControls();
  state.quality = cfg.live_stream_quality === "SD" ? "SD" : "HD";
  state.micId = cfg.talk_mic_id || "";
  state.showBoxes = cfg.show_detection_boxes !== false;
  renderQuality();
  loadProblems();
  renderProblemCount();
  await fillSavedLogin();
  showShell(false);
  const start = location.hash.slice(1);
  setView(["settings", "about", "problems"].includes(start) ? start : "login");
  await appWindow.show().catch(() => {});
  (state.dialogOpen ? null : $(($("host").value && $("username").value && $("password").value) ? "btnConnect" : "host"))?.focus();
  listen("downloads", (e) => onDownloads(e.payload));
  listen("talk_stopped", (e) => onTalkDropped(e.payload));
  listen("thumbnail", (e) => {
    const { start, url } = e.payload || {};
    if (start != null) applyThumb(Number(start), url ?? null);
  });
  invoke("downloads").then(onDownloads).catch(() => {});
  pollPlayer();
  setTimeout(async () => {
    const rel = await invoke("check_update", { manual: false }).catch(() => null);
    if (rel && rel.newer) openUpdate(rel);
  }, 2500);
}

boot().catch((e) => {
  invoke("log_line", { line: `boot failed: ${e}` }).catch(() => {});
  appWindow.show().catch(() => {});
});
