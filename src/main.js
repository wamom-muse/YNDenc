const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const { getCurrentWebview } = window.__TAURI__.webview;

const $ = (id) => document.getElementById(id);
const AUDIO_EXT = ["wav", "flac", "aac", "mp3", "m4a", "ogg", "opus", "aiff"];
let level = "omakase";
let lastOutput = null;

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

async function describeInput() {
  const path = $("input-path").value.trim();
  const info = $("input-info");
  if (!path) { info.hidden = true; return; }
  try {
    const p = await invoke("probe", { path });
    let text = `${p.width}x${p.height} / ${p.fps.toFixed(3)}fps${p.is_vfr ? " (VFR→CFR化)" : ""} / ${p.duration_secs.toFixed(1)}秒 / ${p.video_codec}`;
    text += p.has_audio
      ? `\n音声: ${p.audio_codec} ${p.audio_sample_rate}Hz ${p.audio_channels}ch`
      : "\n音声: なし";
    if ($("audio-path").value.trim()) text += `\n差し替え音声: ${$("audio-path").value.trim()}`;
    info.textContent = text;
    info.hidden = false;
  } catch (e) {
    info.textContent = `解析できません: ${e}`;
    info.hidden = false;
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
      },
    });
    const kind = a.kind === "short" ? "ショート投稿できます" : "通常投稿になります";
    let html = `<span class="kind">投稿区分: ${kind}</span>`;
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

$("input-path").addEventListener("change", () => { describeInput(); refreshAssessment(); });
$("audio-path").addEventListener("change", () => { describeInput(); refreshAssessment(); });
document.querySelectorAll("select, input").forEach((el) =>
  el.addEventListener("change", refreshAssessment));

document.querySelectorAll("#level button").forEach((btn) => {
  btn.addEventListener("click", () => {
    level = btn.dataset.level;
    document.querySelectorAll("#level button").forEach((b) => b.classList.toggle("active", b === btn));
    $("kodawari-fields").hidden = level === "omakase";
    $("detailed-fields").hidden = level !== "detailed";
    refreshAssessment();
  });
});

function numOrNull(id) {
  const v = $(id).value.trim();
  return v === "" ? null : Number(v);
}

function collectSettings() {
  const settings = {
    preset: "omakase", max_height: null, keep_original_resolution: false,
    post_target: "auto", target_fps: null, keep_60fps: true,
    crf: null, max_video_bitrate_kbps: null, audio_bitrate_kbps: null,
    unify_sample_rate_48k: false, two_pass: false, audio_offset_ms: 0,
    hardware: "none", hdr_tonemap: true, custom_args: [],
  };
  if (level !== "omakase") {
    settings.preset = $("preset").value;
    settings.post_target = $("post-target").value;
    settings.max_height = numOrNull("max-height");
    settings.keep_60fps = $("keep-60").checked;
    settings.hardware = $("hardware").value;
  }
  if (level === "detailed") {
    settings.crf = numOrNull("crf");
    settings.max_video_bitrate_kbps = numOrNull("max-bitrate");
    settings.audio_bitrate_kbps = numOrNull("audio-kbps");
    settings.audio_offset_ms = Number($("offset-ms").value || 0);
    settings.two_pass = $("two-pass").checked;
    settings.keep_original_resolution = $("keep-resolution").checked;
    settings.custom_args = $("custom-args").value.trim().split(/\s+/).filter(Boolean);
  }
  return settings;
}

function setRunning(running) {
  $("start").disabled = running;
  $("cancel").hidden = !running;
  $("progress-area").hidden = !running;
  if (running) { $("done-area").hidden = true; showError(""); }
}

$("start").addEventListener("click", async () => {
  const input = $("input-path").value.trim();
  if (!input) { showError("動画ファイルをドロップするか、パスを入力してください"); return; }
  setRunning(true);
  $("bar-fill").style.width = "0%";
  $("progress-text").textContent = "開始中…";
  try {
    lastOutput = await invoke("start_encode", {
      request: {
        input,
        external_audio: $("audio-path").value.trim() || null,
        output: $("output-path").value.trim() || null,
        settings: collectSettings(),
      },
    });
    log(`出力先: ${lastOutput}`);
  } catch (e) {
    setRunning(false);
    showError(String(e));
  }
});

$("cancel").addEventListener("click", () => invoke("cancel_encode"));

listen("encode-progress", (event) => {
  const { percent, speed, eta_secs, pass } = event.payload;
  $("bar-fill").style.width = `${percent.toFixed(1)}%`;
  let text = `${percent.toFixed(1)}%`;
  if (pass) text = `パス${pass}/2 ${text}`;
  if (speed) text += ` / x${speed.toFixed(2)}`;
  if (eta_secs != null) text += ` / 残り約${Math.ceil(eta_secs)}秒`;
  $("progress-text").textContent = text;
});
listen("encode-log", (event) => log(event.payload));
listen("encode-done", (event) => {
  setRunning(false);
  lastOutput = event.payload.output;
  $("done-text").textContent =
    `完了: ${lastOutput} (${event.payload.width}x${event.payload.height}, ${event.payload.duration_secs.toFixed(1)}秒)`;
  $("done-area").hidden = false;
});
listen("encode-error", (event) => { setRunning(false); showError(String(event.payload)); });
listen("encode-cancelled", () => { setRunning(false); showError("キャンセルしました（不完全な出力は削除済み）"); });

$("open-folder").addEventListener("click", () => {
  if (!lastOutput) return;
  const dir = lastOutput.replace(/[\\/][^\\/]*$/, "") || ".";
  invoke("open_path", { path: dir });
});
$("play").addEventListener("click", () => lastOutput && invoke("open_path", { path: lastOutput }));
$("again").addEventListener("click", () => window.scrollTo({ top: 0, behavior: "smooth" }));

(async () => {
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
