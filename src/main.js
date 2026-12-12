const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const { getCurrentWebview } = window.__TAURI__.webview;

const $ = (id) => document.getElementById(id);
const AUDIO_EXT = ["wav", "flac", "aac", "mp3", "m4a", "ogg", "opus", "aiff"];
const IMAGE_EXT = ["png", "jpg", "jpeg", "webp", "bmp"];
let level = "omakase";
let material = "auto";
let themeId = "yandere";
let themes = {};
let uiMode = "wizard";
let wizardStep = 1;
let lastOutput = null;
let running = false;

function log(line) {
  const el = $("log");
  el.textContent += line + "\n";
  el.scrollTop = el.scrollHeight;
}
function showError(msg) {
  const el = $("error");
  el.textContent = msg;
  el.hidden = !msg;
}
function ext(path) {
  return (path.split(".").pop() || "").toLowerCase();
}
function themeMessage(key) {
  const msg = themes[themeId]?.messages?.[key] || "";
  if (msg) $("theme-message").textContent = msg;
  return msg;
}
function selectedTargets() {
  return [...document.querySelectorAll("#targets input:checked")].map((el) => el.value);
}

// ------------------------------------------------------------ wizard UI ---
function applyUiMode() {
  const wizard = uiMode === "wizard";
  $("step-indicator").hidden = !wizard;
  $("wizard-nav").hidden = !wizard;
  document.querySelectorAll("section[data-step]").forEach((sec) => {
    sec.hidden = wizard && Number(sec.dataset.step) !== wizardStep;
  });
  document.querySelectorAll("#step-indicator li").forEach((li) => {
    li.classList.toggle("active", Number(li.dataset.step) === wizardStep);
  });
  $("wizard-back").disabled = wizardStep === 1;
  $("wizard-next").hidden = wizardStep >= 3;
  $("log-details").open = !wizard;
}
function gotoStep(step) {
  wizardStep = Math.min(4, Math.max(1, step));
  applyUiMode();
}
document.querySelectorAll("#ui-mode button").forEach((btn) => {
  btn.addEventListener("click", () => {
    uiMode = btn.dataset.mode;
    document.querySelectorAll("#ui-mode button").forEach((b) =>
      b.classList.toggle("active", b === btn));
    applyUiMode();
  });
});
$("wizard-back").addEventListener("click", () => gotoStep(wizardStep - 1));
$("wizard-next").addEventListener("click", () => {
  if (wizardStep === 1 && !$("input-path").value.trim()) {
    showError("まず素材をドロップしてください");
    return;
  }
  showError("");
  gotoStep(wizardStep + 1);
});

// ------------------------------------------------------------- settings ---
function numOrNull(id) {
  const v = $(id).value.trim();
  return v === "" ? null : Number(v);
}
function parseTimecode(s) {
  s = s.trim();
  if (!s) return null;
  const parts = s.split(":").map(Number);
  if (parts.some(Number.isNaN)) return null;
  return parts.reduce((acc, n) => acc * 60 + n, 0);
}
function collectSettings() {
  const settings = {
    preset: "omakase", max_height: null, keep_original_resolution: false,
    post_target: "auto", target_fps: null, keep_60fps: true,
    crf: null, max_video_bitrate_kbps: null, audio_bitrate_kbps: null,
    unify_sample_rate_48k: false, two_pass: false, audio_offset_ms: 0,
    hardware: "none", hdr_tonemap: true, custom_args: [],
    material, mux_mode: "auto_mux", trim_start_secs: null, trim_end_secs: null,
    loudnorm: false, still_fit: "pad", gop_seconds: 5, b_frames: null,
    size_limit_mb: 6000,
  };
  if (level !== "omakase") {
    settings.preset = $("preset").value;
    settings.post_target = $("post-target").value;
    settings.max_height = numOrNull("max-height");
    settings.keep_60fps = $("keep-60").checked;
    settings.loudnorm = $("loudnorm").checked;
    settings.mux_mode = $("mux-mode").value;
    settings.still_fit = $("still-fit").value;
    settings.hardware = $("hardware").value;
  }
  if (level === "detailed") {
    settings.crf = numOrNull("crf");
    settings.max_video_bitrate_kbps = numOrNull("max-bitrate");
    settings.audio_bitrate_kbps = numOrNull("audio-kbps");
    settings.audio_offset_ms = Number($("offset-ms").value || 0);
    settings.trim_start_secs = parseTimecode($("trim-start").value);
    settings.trim_end_secs = parseTimecode($("trim-end").value);
    settings.two_pass = $("two-pass").checked;
    settings.keep_original_resolution = $("keep-resolution").checked;
    settings.custom_args = $("custom-args").value.trim().split(/\s+/).filter(Boolean);
  }
  return settings;
}
function applySettings(settings, targets, theme) {
  material = settings.material || "auto";
  document.querySelectorAll("#material button").forEach((b) =>
    b.classList.toggle("active", b.dataset.material === material));
  if (targets?.length) {
    document.querySelectorAll("#targets input").forEach((el) => {
      el.checked = targets.includes(el.value);
    });
  }
  if (theme) setTheme(theme);
  // Surface non-default values by switching to the detailed level.
  level = "detailed";
  document.querySelectorAll("#level button").forEach((b) =>
    b.classList.toggle("active", b.dataset.level === level));
  $("kodawari-fields").hidden = false;
  $("detailed-fields").hidden = false;
  $("preset").value = settings.preset || "omakase";
  $("post-target").value = settings.post_target || "auto";
  $("max-height").value = settings.max_height ?? "";
  $("keep-60").checked = settings.keep_60fps !== false;
  $("loudnorm").checked = !!settings.loudnorm;
  $("mux-mode").value = settings.mux_mode || "auto_mux";
  $("still-fit").value = settings.still_fit || "pad";
  $("hardware").value = settings.hardware || "none";
  $("crf").value = settings.crf ?? "";
  $("max-bitrate").value = settings.max_video_bitrate_kbps ?? "";
  $("audio-kbps").value = settings.audio_bitrate_kbps ?? "";
  $("offset-ms").value = settings.audio_offset_ms || 0;
  $("two-pass").checked = !!settings.two_pass;
  $("keep-resolution").checked = !!settings.keep_original_resolution;
  $("custom-args").value = (settings.custom_args || []).join(" ");
  refreshAssessment();
}
function setTheme(id) {
  themeId = id;
  document.querySelectorAll("#theme button").forEach((b) =>
    b.classList.toggle("active", b.dataset.theme === id));
  themeMessage(running ? "encoding" : "idle_ready");
}
document.querySelectorAll("#theme button").forEach((btn) =>
  btn.addEventListener("click", () => setTheme(btn.dataset.theme)));
document.querySelectorAll("#material button").forEach((btn) =>
  btn.addEventListener("click", () => {
    material = btn.dataset.material;
    document.querySelectorAll("#material button").forEach((b) =>
      b.classList.toggle("active", b === btn));
  }));
document.querySelectorAll("#level button").forEach((btn) => {
  btn.addEventListener("click", () => {
    level = btn.dataset.level;
    document.querySelectorAll("#level button").forEach((b) =>
      b.classList.toggle("active", b === btn));
    $("kodawari-fields").hidden = level === "omakase";
    $("detailed-fields").hidden = level !== "detailed";
    refreshAssessment();
  });
});

// ------------------------------------------------------------ input info ---
async function describeInput() {
  const path = $("input-path").value.trim();
  const info = $("input-info");
  if (!path) { info.hidden = true; return; }
  themeMessage("analyzing");
  try {
    const p = await invoke("probe", { path });
    let text;
    if (IMAGE_EXT.includes(ext(path))) {
      text = `静止画 ${p.width}x${p.height}（音声と合わせて楽曲動画にします）`;
    } else {
      text = `${p.width}x${p.height} / ${p.fps.toFixed(3)}fps${p.is_vfr ? " (VFR→CFR化)" : ""} / ${p.duration_secs.toFixed(1)}秒 / ${p.video_codec}`;
      text += p.has_audio
        ? `\n音声: ${p.audio_codec} ${p.audio_sample_rate}Hz ${p.audio_channels}ch`
        : "\n音声: なし";
    }
    if ($("audio-path").value.trim()) text += `\n音声ファイル: ${$("audio-path").value.trim()}`;
    info.textContent = text;
    info.hidden = false;
  } catch (e) {
    info.textContent = `解析できません: ${e}`;
    info.hidden = false;
  }
}
async function refreshAssessment() {
  const input = $("input-path").value.trim();
  const el = $("assessment");
  if (!input) { el.hidden = true; return; }
  try {
    const a = await invoke("assess", {
      request: {
        input,
        external_audio: $("audio-path").value.trim() || null,
        output: null,
        settings: collectSettings(),
        targets: selectedTargets(),
      },
    });
    const kind = a.kind === "short" ? "ショート投稿できます" : "通常投稿になります";
    let html = `<span class="kind">ニコニコ投稿区分: ${kind}</span>`;
    html += `\n出力: ${a.output_width}x${a.output_height} / ${a.output_fps}fps`;
    html += `\nサーバー生成: 映像 ${a.video_tiers.join("/")} ・ 音声 ${a.audio_tier_kbps}kbps`;
    for (const r of a.reasons) html += `\n- ${r}`;
    for (const w of a.warnings) html += `\n<span class="warn">警告: ${w}</span>`;
    el.innerHTML = html;
    el.hidden = false;
  } catch (_) {
    el.hidden = true;
  }
}
function acceptPaths(paths) {
  for (const path of paths) {
    if (AUDIO_EXT.includes(ext(path))) $("audio-path").value = path;
    else $("input-path").value = path;
  }
  describeInput();
  refreshAssessment();
}
getCurrentWebview().onDragDropEvent((event) => {
  const zone = $("drop-zone");
  if (event.payload.type === "over") zone.classList.add("over");
  else if (event.payload.type === "drop") {
    zone.classList.remove("over");
    acceptPaths(event.payload.paths);
  } else zone.classList.remove("over");
});
$("input-path").addEventListener("change", () => { describeInput(); refreshAssessment(); });
$("audio-path").addEventListener("change", () => { describeInput(); refreshAssessment(); });
document.querySelectorAll("select, input").forEach((el) =>
  el.addEventListener("change", refreshAssessment));

// --------------------------------------------------------------- presets ---
async function refreshPresets() {
  try {
    const presets = await invoke("list_presets");
    const select = $("my-presets");
    select.innerHTML = '<option value="">（保存済みプリセット）</option>';
    for (const p of presets) {
      const opt = document.createElement("option");
      opt.value = p.name;
      opt.textContent = p.name;
      select.appendChild(opt);
    }
  } catch (e) { log(`プリセット一覧の取得に失敗: ${e}`); }
}
$("save-preset").addEventListener("click", async () => {
  const name = $("preset-name").value.trim();
  if (!name) { showError("プリセット名を入力してください"); return; }
  try {
    await invoke("save_preset", {
      preset: { name, targets: selectedTargets(), settings: collectSettings(), theme: themeId },
    });
    await refreshPresets();
    $("my-presets").value = name;
    log(`プリセット「${name}」を保存しました`);
  } catch (e) { showError(String(e)); }
});
$("load-preset").addEventListener("click", async () => {
  const name = $("my-presets").value;
  if (!name) return;
  const presets = await invoke("list_presets");
  const preset = presets.find((p) => p.name === name);
  if (preset) applySettings(preset.settings, preset.targets, preset.theme);
});
$("delete-preset").addEventListener("click", async () => {
  const name = $("my-presets").value;
  if (!name) return;
  await invoke("delete_preset", { name });
  await refreshPresets();
});

// ---------------------------------------------------------------- encode ---
function setRunning(value) {
  running = value;
  $("start").disabled = value;
  $("cancel").hidden = !value;
  $("progress-area").hidden = !value;
  if (value) { $("done-area").hidden = true; showError(""); }
}
function completionSound() {
  try {
    const ctx = new AudioContext();
    const notes = themeId === "yandere" ? [880, 660, 990] : themeId === "tsundere" ? [660, 880] : [880];
    notes.forEach((freq, i) => {
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      osc.frequency.value = freq;
      gain.gain.setValueAtTime(0.08, ctx.currentTime + i * 0.18);
      gain.gain.exponentialRampToValueAtTime(0.001, ctx.currentTime + i * 0.18 + 0.16);
      osc.connect(gain).connect(ctx.destination);
      osc.start(ctx.currentTime + i * 0.18);
      osc.stop(ctx.currentTime + i * 0.18 + 0.17);
    });
  } catch (_) { /* sound is optional */ }
}

$("start").addEventListener("click", async () => {
  const input = $("input-path").value.trim();
  if (!input) { showError("素材をドロップするか、パスを入力してください"); gotoStep(1); return; }
  const targets = selectedTargets();
  if (!targets.length) { showError("投稿先を1つ以上選んでください"); gotoStep(2); return; }
  const after = $("after-action").value;
  if (after && !confirm(`完了の60秒後にPCを${after === "sleep" ? "スリープ" : "シャットダウン"}します。よろしいですか？`)) return;
  setRunning(true);
  gotoStep(3);
  themeMessage(targets.length > 1 ? "multi_target_start" : "encoding");
  $("bar-fill").style.width = "0%";
  $("progress-text").textContent = "開始中…";
  $("results").innerHTML = "";
  try {
    await invoke("start_encode", {
      request: {
        input,
        external_audio: $("audio-path").value.trim() || null,
        output: $("output-path").value.trim() || null,
        settings: collectSettings(),
        targets,
      },
    });
  } catch (e) {
    setRunning(false);
    showError(String(e));
  }
});
$("cancel").addEventListener("click", () => invoke("cancel_encode"));

listen("encode-progress", (event) => {
  const { percent, target, speed, eta_secs, pass } = event.payload;
  $("bar-fill").style.width = `${percent.toFixed(1)}%`;
  let text = `[${target}] ${percent.toFixed(1)}%`;
  if (pass) text += ` パス${pass}/2`;
  if (speed) text += ` / x${speed.toFixed(2)}`;
  if (eta_secs != null) text += ` / 残り約${Math.ceil(eta_secs)}秒`;
  $("progress-text").textContent = text;
});
listen("encode-log", (event) => log(event.payload));
listen("encode-target-done", (event) => {
  lastOutput = event.payload.output;
  log(`[${event.payload.target}] 完了: ${event.payload.output}`);
});
listen("encode-target-error", (event) => {
  log(`[${event.payload.target}] 失敗: ${event.payload.error}`);
});
listen("encode-all-done", async (event) => {
  setRunning(false);
  const results = event.payload.results;
  const okCount = results.filter((r) => r.ok).length;
  $("done-text").textContent = themeMessage(
    okCount === results.length ? "encoding_done" : "error_recovered");
  $("results").innerHTML = results.map((r) =>
    `<li>${r.ok ? "OK" : "失敗"} [${r.target}] ${r.ok ? r.output : r.error}</li>`).join("");
  const firstOk = results.find((r) => r.ok);
  if (firstOk) lastOutput = firstOk.output;
  $("done-area").hidden = false;
  gotoStep(4);
  completionSound();
  invoke("notify", { title: "YNDenc", body: `エンコード完了 (${okCount}/${results.length})` });
  const after = $("after-action").value;
  if (after && okCount > 0) {
    log(`60秒後に${after}します`);
    invoke("schedule_power_action", { action: after, delaySecs: 60 });
  }
});
listen("encode-cancelled", () => {
  setRunning(false);
  themeMessage("cancelled");
  showError("キャンセルしました（不完全な出力は削除済み）");
});

$("open-folder").addEventListener("click", () => {
  if (!lastOutput) return;
  const dir = lastOutput.replace(/[\\/][^\\/]*$/, "") || ".";
  invoke("open_path", { path: dir });
});
$("play").addEventListener("click", () => lastOutput && invoke("open_path", { path: lastOutput }));
$("again").addEventListener("click", () => gotoStep(2));

// ------------------------------------------------------------------ init ---
(async () => {
  applyUiMode();
  try {
    const list = await invoke("themes");
    for (const t of list) themes[t.id] = t;
    themeMessage("idle_ready");
  } catch (_) { /* themes are decorative */ }
  refreshPresets();
  try {
    const b = await invoke("binaries");
    $("binary-status").textContent = b.ffmpeg && b.ffprobe
      ? b.ffmpeg
      : "ffmpeg / ffprobe が見つかりません。PATHに置くか、アプリと同じフォルダに配置してください";
    if (!b.ffmpeg || !b.ffprobe) $("start").disabled = true;
  } catch (e) {
    $("binary-status").textContent = `確認に失敗: ${e}`;
  }
})();
