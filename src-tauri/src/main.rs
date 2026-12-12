// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Deserialize;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, State};
use yndenc_core::{
    assess_post, build_ffmpeg_args, check_binaries, cleanup_partial_output, default_output_path,
    probe_file, spawn_encode, BinaryStatus, EncodeSettings, PostAssessment, ProbeInfo,
    ProgressParser,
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
    settings: EncodeSettings,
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
    let probe = probe_file(&PathBuf::from(&request.input))?;
    Ok(assess_post(
        &probe,
        &request.settings,
        request.external_audio.is_some(),
    ))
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

#[tauri::command]
fn cancel_encode(state: State<'_, EncodeState>) {
    state.cancelled.store(true, Ordering::SeqCst);
    if let Some(child) = state.child.lock().unwrap().as_mut() {
        let _ = child.kill();
    }
}

/// Start encoding on a background thread. Progress arrives as
/// `encode-progress` events, log lines as `encode-log`, and exactly one of
/// `encode-done` / `encode-error` / `encode-cancelled` at the end.
#[tauri::command]
fn start_encode(
    app: AppHandle,
    state: State<'_, EncodeState>,
    request: EncodeRequest,
) -> Result<String, String> {
    if state.running.swap(true, Ordering::SeqCst) {
        return Err("すでにエンコード中です".into());
    }
    state.cancelled.store(false, Ordering::SeqCst);

    let input = PathBuf::from(&request.input);
    let external_audio = request.external_audio.as_ref().map(PathBuf::from);
    let output = request
        .output
        .as_ref()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default_output_path(&input));
    if output == input {
        state.running.store(false, Ordering::SeqCst);
        return Err("出力先が入力と同じです".into());
    }
    let probe = match probe_file(&input) {
        Ok(p) => p,
        Err(e) => {
            state.running.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };

    let child_slot = state.child.clone();
    let cancelled = state.cancelled.clone();
    let running = state.running.clone();
    let output_for_thread = output.clone();
    std::thread::spawn(move || {
        let settings = request.settings;
        let passlog = output_for_thread.with_extension("yndenc-passlog");
        let passes: Vec<Option<(u8, PathBuf)>> = if settings.two_pass {
            vec![Some((1, passlog.clone())), Some((2, passlog.clone()))]
        } else {
            vec![None]
        };
        let total_passes = passes.len() as f64;
        let mut result: Result<(), String> = Ok(());

        'passes: for pass in &passes {
            if cancelled.load(Ordering::SeqCst) {
                result = Err("cancelled".into());
                break;
            }
            let args = build_ffmpeg_args(
                &input,
                external_audio.as_deref(),
                &output_for_thread,
                &probe,
                &settings,
                pass.as_ref().map(|(n, p)| (*n, p.as_path())),
            );
            let mut child = match spawn_encode(&args) {
                Ok(c) => c,
                Err(e) => {
                    result = Err(format!("ffmpeg を起動できません: {e}"));
                    break;
                }
            };
            let stderr = child.stderr.take().expect("stderr piped");
            *child_slot.lock().unwrap() = Some(child);

            let mut parser = ProgressParser::new();
            let pass_index = pass.as_ref().map(|(n, _)| n - 1).unwrap_or(0) as f64;
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if let Some(p) = parser.feed_line(&line) {
                    let percent = (pass_index + p.percent(probe.duration_secs) / 100.0)
                        / total_passes
                        * 100.0;
                    let _ = app.emit(
                        "encode-progress",
                        serde_json::json!({
                            "percent": percent,
                            "speed": p.speed,
                            "eta_secs": p.eta_secs(probe.duration_secs),
                            "pass": pass.as_ref().map(|(n, _)| *n),
                        }),
                    );
                } else if !line.contains('=') && !line.trim().is_empty() {
                    let _ = app.emit("encode-log", line);
                }
            }
            let status = child_slot.lock().unwrap().take().map(|mut c| c.wait());
            match status {
                Some(Ok(s)) if s.success() => {}
                _ if cancelled.load(Ordering::SeqCst) => {
                    result = Err("cancelled".into());
                    break 'passes;
                }
                Some(Ok(s)) => {
                    result = Err(format!("ffmpeg が異常終了しました ({s})"));
                    break 'passes;
                }
                Some(Err(e)) => {
                    result = Err(e.to_string());
                    break 'passes;
                }
                None => {
                    result = Err("ffmpeg プロセスを見失いました".into());
                    break 'passes;
                }
            }
        }

        if settings.two_pass {
            for suffix in ["-0.log", "-0.log.mbtree"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", passlog.display()));
            }
        }
        running.store(false, Ordering::SeqCst);
        match result {
            Ok(()) => match probe_file(&output_for_thread) {
                Ok(out) => {
                    let _ = app.emit(
                        "encode-done",
                        serde_json::json!({
                            "output": output_for_thread.to_string_lossy(),
                            "width": out.width,
                            "height": out.height,
                            "duration_secs": out.duration_secs,
                        }),
                    );
                }
                Err(e) => {
                    cleanup_partial_output(&output_for_thread);
                    let _ = app.emit("encode-error", format!("出力の検証に失敗: {e}"));
                }
            },
            Err(e) if e == "cancelled" => {
                cleanup_partial_output(&output_for_thread);
                let _ = app.emit("encode-cancelled", ());
            }
            Err(e) => {
                cleanup_partial_output(&output_for_thread);
                let _ = app.emit("encode-error", e);
            }
        }
    });

    Ok(output.to_string_lossy().into_owned())
}

fn main() {
    tauri::Builder::default()
        .manage(EncodeState::default())
        .invoke_handler(tauri::generate_handler![
            binaries,
            probe,
            assess,
            default_output,
            open_path,
            start_encode,
            cancel_encode
        ])
        .run(tauri::generate_context!())
        .expect("error while running YNDenc");
}
