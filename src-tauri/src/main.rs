// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Deserialize;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};
use yndenc_core::{
    assess_post, build_ffmpeg_args, build_still_image_args, builtin_themes, check_binaries,
    cleanup_partial_output, default_output_path, effective_duration, is_image_path, mux_decision,
    platform_output_path, platform_warnings, presets_from_json, presets_to_json, probe_duration,
    probe_file, settings_for_platform, spawn_encode, upsert_preset, BinaryStatus, EncodeSettings,
    MyPreset, Platform, PostAssessment, ProbeInfo, ProgressParser, Theme,
};

#[derive(Default)]
struct EncodeState {
    child: Arc<Mutex<Option<Child>>>,
    cancelled: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
}

#[derive(Debug, Deserialize)]
struct EncodeRequest {
    input: String,
    external_audio: Option<String>,
    output: Option<String>,
    /// 書き出し先フォルダ（設定画面）。指定時はこの中へ出力する。
    #[serde(default)]
    output_dir: Option<String>,
    settings: EncodeSettings,
    #[serde(default)]
    targets: Vec<Platform>,
}

#[tauri::command]
fn binaries() -> BinaryStatus {
    check_binaries()
}

#[tauri::command]
fn probe(path: String) -> Result<ProbeInfo, String> {
    probe_file(&PathBuf::from(path))
}

/// Predict short vs normal posting + server tiers for the current settings.
#[tauri::command]
fn assess(request: EncodeRequest) -> Result<PostAssessment, String> {
    let input = PathBuf::from(&request.input);
    let mut probe = probe_file(&input)?;
    if is_image_path(&input) {
        if let Some(audio) = &request.external_audio {
            probe.duration_secs = probe_duration(&PathBuf::from(audio))?;
        }
        // Still image output is a 1920x1080 (or 9:16) canvas.
        probe.width = 1920;
        probe.height = 1080;
    }
    Ok(assess_post(
        &probe,
        &request.settings,
        request.external_audio.is_some(),
    ))
}

#[tauri::command]
fn themes() -> Vec<Theme> {
    builtin_themes()
}

fn presets_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("presets.json"))
}

#[tauri::command]
fn list_presets(app: AppHandle) -> Result<Vec<MyPreset>, String> {
    let path = presets_path(&app)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => presets_from_json(&text),
        Err(_) => Ok(Vec::new()),
    }
}

#[tauri::command]
fn save_preset(app: AppHandle, preset: MyPreset) -> Result<Vec<MyPreset>, String> {
    let path = presets_path(&app)?;
    let mut presets = list_presets(app)?;
    upsert_preset(&mut presets, preset);
    std::fs::write(&path, presets_to_json(&presets)?).map_err(|e| e.to_string())?;
    Ok(presets)
}

#[tauri::command]
fn delete_preset(app: AppHandle, name: String) -> Result<Vec<MyPreset>, String> {
    let path = presets_path(&app)?;
    let mut presets = list_presets(app)?;
    presets.retain(|p| p.name != name);
    std::fs::write(&path, presets_to_json(&presets)?).map_err(|e| e.to_string())?;
    Ok(presets)
}

#[tauri::command]
fn default_output(input: String) -> String {
    default_output_path(&PathBuf::from(input))
        .to_string_lossy()
        .into_owned()
}

/// Open a file or folder with the OS default handler (output folder / player).
#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(&path);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(&path);
        c
    };
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(&path);
        c
    };
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// Best-effort desktop notification on completion.
#[tauri::command]
fn notify(title: String, body: String) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("osascript")
        .args([
            "-e",
            &format!("display notification {:?} with title {:?}", body, title),
        ])
        .spawn();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let _ = std::process::Command::new("notify-send")
        .args([&title, &body])
        .spawn();
    #[cfg(target_os = "windows")]
    let _ = (title, body); // frontend falls back to the in-app message
}

/// Schedule sleep/shutdown after a delay. Only invoked from an explicit
/// user choice in the UI (with confirmation).
#[tauri::command]
fn schedule_power_action(action: String, delay_secs: u64) -> Result<(), String> {
    if action != "sleep" && action != "shutdown" {
        return Err(format!("不明なアクション: {action}"));
    }
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(delay_secs));
        #[cfg(target_os = "macos")]
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                if action == "sleep" {
                    "tell application \"System Events\" to sleep"
                } else {
                    "tell application \"System Events\" to shut down"
                },
            ])
            .spawn();
        #[cfg(target_os = "windows")]
        let _ = std::process::Command::new(if action == "sleep" {
            "rundll32.exe"
        } else {
            "shutdown.exe"
        })
        .args(if action == "sleep" {
            vec!["powrprof.dll,SetSuspendState", "0,1,0"]
        } else {
            vec!["/s", "/t", "0"]
        })
        .spawn();
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        let _ = std::process::Command::new("systemctl")
            .arg(if action == "sleep" {
                "suspend"
            } else {
                "poweroff"
            })
            .spawn();
    });
    Ok(())
}

#[tauri::command]
fn cancel_encode(state: State<'_, EncodeState>) {
    state.cancelled.store(true, Ordering::SeqCst);
    if let Some(child) = state.child.lock().unwrap().as_mut() {
        let _ = child.kill();
    }
}

struct Job {
    app: AppHandle,
    child_slot: Arc<Mutex<Option<Child>>>,
    cancelled: Arc<AtomicBool>,
}

/// Encode one platform target. Returns the output path on success.
fn run_target(
    job: &Job,
    request: &EncodeRequest,
    input: &PathBuf,
    external_audio: &Option<PathBuf>,
    probe: &ProbeInfo,
    still_image: bool,
    platform: Platform,
    target_index: usize,
    target_count: usize,
) -> Result<PathBuf, String> {
    let settings = settings_for_platform(&request.settings, platform, probe);
    let mut output = if target_count == 1 {
        request
            .output
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_output_path(input))
    } else {
        platform_output_path(input, platform)
    };
    if let Some(dir) = request.output_dir.as_ref().filter(|s| !s.trim().is_empty()) {
        if let Some(name) = output.file_name() {
            output = PathBuf::from(dir).join(name);
        }
    }
    if &output == input {
        return Err("出力先が入力と同じです".into());
    }
    for warning in platform_warnings(platform, probe, &settings) {
        let _ = job.app.emit("encode-log", warning);
    }
    if !still_image {
        for reason in mux_decision(probe, &settings, platform).reasons {
            let _ = job
                .app
                .emit("encode-log", format!("[{}] {reason}", platform.label()));
        }
    }

    let duration = effective_duration(probe, &settings);
    let passlog = output.with_extension("yndenc-passlog");
    let passes: Vec<Option<(u8, PathBuf)>> = if settings.two_pass && !still_image {
        vec![Some((1, passlog.clone())), Some((2, passlog.clone()))]
    } else {
        vec![None]
    };
    let total_passes = passes.len() as f64;

    for pass in &passes {
        if job.cancelled.load(Ordering::SeqCst) {
            cleanup_partial_output(&output);
            return Err("cancelled".into());
        }
        let args = if still_image {
            let audio = external_audio
                .as_deref()
                .ok_or("静止画には音声ファイルが必要です")?;
            build_still_image_args(input, audio, &output, probe, &settings, platform)
        } else {
            build_ffmpeg_args(
                input,
                external_audio.as_deref(),
                &output,
                probe,
                &settings,
                platform,
                pass.as_ref().map(|(n, p)| (*n, p.as_path())),
            )
        };
        let mut child = spawn_encode(&args).map_err(|e| format!("ffmpeg を起動できません: {e}"))?;
        let stderr = child.stderr.take().expect("stderr piped");
        *job.child_slot.lock().unwrap() = Some(child);

        let mut parser = ProgressParser::new();
        let mut tail: Vec<String> = Vec::new();
        let pass_index = pass.as_ref().map(|(n, _)| n - 1).unwrap_or(0) as f64;
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if let Some(p) = parser.feed_line(&line) {
                let target_percent =
                    (pass_index + p.percent(duration) / 100.0) / total_passes * 100.0;
                let overall_percent =
                    (target_index as f64 + target_percent / 100.0) / target_count as f64 * 100.0;
                let _ = job.app.emit(
                    "encode-progress",
                    serde_json::json!({
                        "percent": overall_percent,
                        "target_percent": target_percent,
                        "target": platform.label(),
                        "speed": p.speed,
                        "eta_secs": p.eta_secs(duration),
                        "pass": pass.as_ref().map(|(n, _)| *n),
                    }),
                );
            } else if !line.contains('=') && !line.trim().is_empty() {
                tail.push(line.clone());
                if tail.len() > 8 {
                    tail.remove(0);
                }
                let _ = job.app.emit("encode-log", line);
            }
        }
        let status = job.child_slot.lock().unwrap().take().map(|mut c| c.wait());
        match status {
            Some(Ok(s)) if s.success() => {}
            _ if job.cancelled.load(Ordering::SeqCst) => {
                cleanup_partial_output(&output);
                return Err("cancelled".into());
            }
            Some(Ok(s)) => {
                cleanup_partial_output(&output);
                return Err(format!(
                    "ffmpeg が異常終了しました ({s})\n{}",
                    tail.join("\n")
                ));
            }
            Some(Err(e)) => {
                cleanup_partial_output(&output);
                return Err(e.to_string());
            }
            None => {
                cleanup_partial_output(&output);
                return Err("ffmpeg プロセスを見失いました".into());
            }
        }
    }
    if settings.two_pass {
        for suffix in ["-0.log", "-0.log.mbtree"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", passlog.display()));
        }
    }
    probe_file(&output).map_err(|e| {
        cleanup_partial_output(&output);
        format!("出力の検証に失敗: {e}")
    })?;
    Ok(output)
}

/// Start encoding all selected targets sequentially on a background thread.
/// A failed target does not stop the rest (spec 2.3). Events:
/// `encode-progress`, `encode-log`, `encode-target-done`,
/// `encode-target-error`, and finally `encode-all-done` (or
/// `encode-cancelled`).
#[tauri::command]
fn start_encode(
    app: AppHandle,
    state: State<'_, EncodeState>,
    request: EncodeRequest,
) -> Result<(), String> {
    if state.running.swap(true, Ordering::SeqCst) {
        return Err("すでにエンコード中です".into());
    }
    state.cancelled.store(false, Ordering::SeqCst);

    let input = PathBuf::from(&request.input);
    let external_audio = request.external_audio.as_ref().map(PathBuf::from);
    let still_image = is_image_path(&input);
    let mut probe = match probe_file(&input) {
        Ok(p) => p,
        Err(e) => {
            state.running.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    if still_image {
        match &external_audio {
            Some(audio) => match probe_duration(audio) {
                Ok(duration) => probe.duration_secs = duration,
                Err(e) => {
                    state.running.store(false, Ordering::SeqCst);
                    return Err(e);
                }
            },
            None => {
                state.running.store(false, Ordering::SeqCst);
                return Err("静止画には音声ファイルも一緒にドロップしてください".into());
            }
        }
    }
    let targets = if request.targets.is_empty() {
        vec![Platform::Niconico]
    } else {
        request.targets.clone()
    };

    let job = Job {
        app: app.clone(),
        child_slot: state.child.clone(),
        cancelled: state.cancelled.clone(),
    };
    let running = state.running.clone();
    std::thread::spawn(move || {
        let mut results = Vec::new();
        let mut cancelled = false;
        for (index, platform) in targets.iter().enumerate() {
            if job.cancelled.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }
            match run_target(
                &job,
                &request,
                &input,
                &external_audio,
                &probe,
                still_image,
                *platform,
                index,
                targets.len(),
            ) {
                Ok(output) => {
                    let _ = job.app.emit(
                        "encode-target-done",
                        serde_json::json!({
                            "target": platform.label(),
                            "output": output.to_string_lossy(),
                        }),
                    );
                    results.push(serde_json::json!({
                        "target": platform.label(),
                        "ok": true,
                        "output": output.to_string_lossy(),
                    }));
                }
                Err(e) if e == "cancelled" => {
                    cancelled = true;
                    break;
                }
                Err(e) => {
                    let _ = job.app.emit(
                        "encode-target-error",
                        serde_json::json!({ "target": platform.label(), "error": e }),
                    );
                    results.push(serde_json::json!({
                        "target": platform.label(),
                        "ok": false,
                        "error": e,
                    }));
                }
            }
        }
        running.store(false, Ordering::SeqCst);
        if cancelled {
            let _ = job.app.emit("encode-cancelled", ());
        } else {
            let _ = job
                .app
                .emit("encode-all-done", serde_json::json!({ "results": results }));
        }
    });
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .manage(EncodeState::default())
        .invoke_handler(tauri::generate_handler![
            binaries,
            probe,
            assess,
            themes,
            list_presets,
            save_preset,
            delete_preset,
            default_output,
            open_path,
            notify,
            schedule_power_action,
            start_encode,
            cancel_encode
        ])
        .run(tauri::generate_context!())
        .expect("error while running YNDenc");
}
