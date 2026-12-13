//! yandenc-cli: tdenc-style CLI. Drop a video (and optionally an audio file
//! to swap in) on it, or pass paths as arguments; questions are skipped and
//! `user_setting.toml` (next to the working directory, or `--config`) applies.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use yndenc_core::{
    apply_user_setting_toml, assess_post, build_ffmpeg_args, build_still_image_args,
    check_binaries, cleanup_partial_output, default_output_path, effective_duration, is_audio_path,
    is_image_path, mux_decision, parse_timecode, platform_output_path, platform_warnings,
    presets_from_json, presets_to_json, probe_duration, probe_file, resolve, settings_for_platform,
    spawn_encode, theme_by_id, upsert_preset, EncodeSettings, HardwareEncoder, MaterialType,
    MuxMode, MyPreset, Platform, PostKind, PostTarget, Preset, ProgressParser, StillFit,
};

const USAGE: &str = "\
YNDenc CLI - ニコニコ動画向けエンコーダー（つんでれんこ思想の現代版）

使い方:
  yandenc-cli <動画ファイル> [音声ファイル] [オプション]
  動画と音声（WAV/FLAC/AAC等）を同時に渡すと音声差し替えになります。

オプション:
  -o, --output <path>     出力先（既定: <名前>_yndenc.mp4）
      --preset <name>     omakase | quality | size | audio
      --height <px>       解像度上限・短辺（例: 720。既定は推奨1920x1080/1080x1920に収める）
      --keep-resolution   推奨解像度を超えても元の解像度のまま
      --short             ショート投稿用に9:16へパディング（180秒以下）
      --normal            通常投稿として出力
      --fps <fps>         出力fps（上限60）
      --30fps             60fps素材を30fpsに落とす
      --crf <0-51>        CRF値
      --max-bitrate <kbps> 映像ビットレート上限
      --audio-kbps <kbps> 音声ビットレート（既定192、音質優先320）
      --offset-ms <ms>    音ズレ補正（正で音声を遅らせる）
      --hw <name>         ハードウェアエンコード: nvenc | qsv | amf | videotoolbox
      --2pass             2パスエンコード
      --config <path>     user_setting.toml の場所
      --targets <list>    出力先をカンマ区切り（nico,yt,x。既定nico）
      --material <name>   anime | live | auto（素材タイプ）
      --mux <mode>        auto | copy | reencode（無劣化MUX）
      --trim <start-end>  切り抜き区間（例: 0:10-0:40、-1:00、0:30-）
      --loudnorm          ラウドネスを-14 LUFS前後に調整
      --still-fit <mode>  静止画の整形: pad | crop
      --theme <name>      yandere | tsundere | normal（口調）
      --interactive       対話モードで質問に答えて実行
      --save-preset <名前> 現在の設定を yndenc-presets.json に保存
      --load-preset <名前> 保存したプリセットを読み込む
      --after <action>    完了後: sleep | shutdown（60秒後に実行）
      --dry-run           ffmpegコマンドを表示するだけ
  -h, --help              このヘルプ
";

struct Cli {
    input: PathBuf,
    external_audio: Option<PathBuf>,
    output: Option<PathBuf>,
    settings: EncodeSettings,
    dry_run: bool,
    targets: Vec<Platform>,
    theme: String,
    interactive: bool,
    save_preset: Option<String>,
    after: Option<String>,
}

fn parse_args(args: &[String]) -> Result<Option<Cli>, String> {
    let mut settings = EncodeSettings::default();
    // user_setting.toml: explicit --config wins, else ./user_setting.toml.
    let config = args
        .windows(2)
        .find(|w| w[0] == "--config")
        .map(|w| PathBuf::from(&w[1]))
        .or_else(|| {
            let p = PathBuf::from("user_setting.toml");
            p.is_file().then_some(p)
        });
    if let Some(path) = config {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("設定ファイルを読めません {}: {e}", path.display()))?;
        apply_user_setting_toml(&mut settings, &text);
    }

    let mut positional: Vec<PathBuf> = Vec::new();
    let mut output = None;
    let mut dry_run = false;
    let mut targets: Vec<Platform> = Vec::new();
    let mut theme = "yandere".to_owned();
    let mut interactive = false;
    let mut save_preset: Option<String> = None;
    let mut after: Option<String> = None;
    let mut i = 0;
    let next = |i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| format!("{flag} に値が必要です"))
    };
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "-o" | "--output" => output = Some(PathBuf::from(next(&mut i, arg)?)),
            "--preset" => {
                let v = next(&mut i, arg)?;
                settings.preset =
                    Preset::parse(&v).ok_or_else(|| format!("不明なプリセット: {v}"))?;
            }
            "--height" => {
                settings.max_height = Some(
                    next(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--height は数値で指定してください")?,
                )
            }
            "--fps" => {
                settings.target_fps = Some(
                    next(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--fps は数値で指定してください")?,
                )
            }
            "--30fps" => settings.keep_60fps = false,
            "--keep-resolution" => settings.keep_original_resolution = true,
            "--short" => settings.post_target = PostTarget::Short,
            "--normal" => settings.post_target = PostTarget::Normal,
            "--crf" => {
                settings.crf = Some(
                    next(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--crf は0-51で指定してください")?,
                )
            }
            "--max-bitrate" => {
                settings.max_video_bitrate_kbps = Some(
                    next(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--max-bitrate はkbpsの数値で指定してください")?,
                )
            }
            "--audio-kbps" => {
                settings.audio_bitrate_kbps = Some(
                    next(&mut i, arg)?
                        .parse()
                        .map_err(|_| "--audio-kbps はkbpsの数値で指定してください")?,
                )
            }
            "--offset-ms" => {
                settings.audio_offset_ms = next(&mut i, arg)?
                    .parse()
                    .map_err(|_| "--offset-ms はミリ秒の数値で指定してください")?
            }
            "--hw" => {
                let v = next(&mut i, arg)?;
                settings.hardware = HardwareEncoder::parse(&v)
                    .ok_or_else(|| format!("不明なハードウェアエンコーダー: {v}"))?;
            }
            "--2pass" => settings.two_pass = true,
            "--config" => {
                let _ = next(&mut i, arg)?;
            }
            "--dry-run" => dry_run = true,
            "--targets" => {
                let v = next(&mut i, arg)?;
                for name in v.split(',') {
                    targets.push(
                        Platform::parse(name.trim())
                            .ok_or_else(|| format!("不明なターゲット: {name}"))?,
                    );
                }
            }
            "--material" => {
                let v = next(&mut i, arg)?;
                settings.material =
                    MaterialType::parse(&v).ok_or_else(|| format!("不明な素材タイプ: {v}"))?;
            }
            "--mux" => {
                let v = next(&mut i, arg)?;
                settings.mux_mode =
                    MuxMode::parse(&v).ok_or_else(|| format!("不明なMUXモード: {v}"))?;
            }
            "--trim" => {
                let v = next(&mut i, arg)?;
                let (start, end) = v
                    .split_once('-')
                    .ok_or("--trim は 開始-終了 の形式で指定してください")?;
                settings.trim_start_secs = if start.is_empty() {
                    None
                } else {
                    Some(parse_timecode(start).ok_or("開始時間の形式が不正です")?)
                };
                settings.trim_end_secs = if end.is_empty() {
                    None
                } else {
                    Some(parse_timecode(end).ok_or("終了時間の形式が不正です")?)
                };
            }
            "--loudnorm" => settings.loudnorm = true,
            "--still-fit" => {
                settings.still_fit = match next(&mut i, arg)?.as_str() {
                    "pad" => StillFit::Pad,
                    "crop" => StillFit::Crop,
                    other => return Err(format!("不明な静止画整形: {other}")),
                };
            }
            "--theme" => theme = next(&mut i, arg)?,
            "--interactive" => interactive = true,
            "--save-preset" => save_preset = Some(next(&mut i, arg)?),
            "--load-preset" => {
                let name = next(&mut i, arg)?;
                let text = std::fs::read_to_string("yndenc-presets.json")
                    .map_err(|e| format!("yndenc-presets.json を読めません: {e}"))?;
                let presets = presets_from_json(&text)?;
                let preset = presets
                    .into_iter()
                    .find(|p| p.name == name)
                    .ok_or_else(|| format!("プリセットがありません: {name}"))?;
                settings = preset.settings;
                targets = preset.targets;
                theme = preset.theme;
            }
            "--after" => {
                let v = next(&mut i, arg)?;
                if v != "sleep" && v != "shutdown" {
                    return Err(format!("不明な完了後アクション: {v}"));
                }
                after = Some(v);
            }
            _ if arg.starts_with('-') => return Err(format!("不明なオプション: {arg}")),
            _ => positional.push(PathBuf::from(arg)),
        }
        i += 1;
    }

    if positional.is_empty() && !interactive {
        return Err("動画ファイルを指定してください".into());
    }
    if positional.is_empty() {
        positional.push(PathBuf::new());
    }
    // The audio file may come first or second (drag & drop order varies).
    let (input, external_audio) = match positional.len() {
        1 => (positional.remove(0), None),
        2 => {
            let (a, b) = (positional.remove(0), positional.remove(0));
            if is_audio_path(&a) && !is_audio_path(&b) {
                (b, Some(a))
            } else {
                (a, Some(b))
            }
        }
        _ => return Err("渡せるのは動画1つと音声1つまでです".into()),
    };
    if targets.is_empty() {
        targets.push(Platform::Niconico);
    }
    Ok(Some(Cli {
        input,
        external_audio,
        output,
        settings,
        dry_run,
        targets,
        theme,
        interactive,
        save_preset,
        after,
    }))
}

fn run_pass(args: &[String], duration_secs: f64, label: &str) -> Result<(), String> {
    let mut child = spawn_encode(args).map_err(|e| format!("ffmpeg を起動できません: {e}"))?;
    let stderr = child.stderr.take().expect("stderr piped");
    let mut parser = ProgressParser::new();
    let mut last_log = String::new();
    for line in BufReader::new(stderr).lines() {
        let Ok(line) = line else { break };
        if let Some(p) = parser.feed_line(&line) {
            let eta = p
                .eta_secs(duration_secs)
                .map(|s| format!(" 残り約{}秒", s.ceil() as u64))
                .unwrap_or_default();
            let speed = p.speed.map(|s| format!(" x{s:.2}")).unwrap_or_default();
            eprint!("\r{label} {:5.1}%{speed}{eta}   ", p.percent(duration_secs));
            let _ = std::io::stderr().flush();
        } else if !line.contains('=') && !line.trim().is_empty() {
            last_log = line;
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    eprintln!();
    if status.success() {
        Ok(())
    } else {
        Err(format!("ffmpeg が異常終了しました: {last_log}"))
    }
}

fn prompt(label: &str) -> String {
    eprint!("{label}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_owned()
}

/// Interactive CUI (spec 1.2): tdenc-style questions on the terminal.
fn run_interactive(cli: &mut Cli) {
    let theme = theme_by_id(&cli.theme);
    eprintln!("{}", theme.message("idle_ready"));
    if cli.input.as_os_str().is_empty() {
        cli.input = PathBuf::from(prompt("動画ファイルのパス: "));
    }
    if cli.external_audio.is_none() {
        let audio = prompt("差し替え音声のパス（なければEnter）: ");
        if !audio.is_empty() {
            cli.external_audio = Some(PathBuf::from(audio));
        }
    }
    let targets =
        prompt("投稿先 [1=ニコニコ 2=YouTube 3=X、複数はカンマ区切り、Enterでニコニコ]: ");
    if !targets.is_empty() {
        cli.targets = targets
            .split(',')
            .filter_map(|t| match t.trim() {
                "1" => Some(Platform::Niconico),
                "2" => Some(Platform::Youtube),
                "3" => Some(Platform::X),
                other => Platform::parse(other),
            })
            .collect();
        if cli.targets.is_empty() {
            cli.targets.push(Platform::Niconico);
        }
    }
    match prompt("素材タイプ [1=アニメ・MMD 2=実写・ゲーム Enter=おまかせ]: ").as_str()
    {
        "1" => cli.settings.material = MaterialType::AnimeMmd,
        "2" => cli.settings.material = MaterialType::LiveGame,
        _ => {}
    }
    match prompt("仕上がり [1=おまかせ 2=画質優先 3=容量優先 4=音質優先]: ").as_str()
    {
        "2" => cli.settings.preset = Preset::Quality,
        "3" => cli.settings.preset = Preset::Size,
        "4" => cli.settings.preset = Preset::Audio,
        _ => {}
    }
    if prompt("ラウドネス調整をしますか？ [y/N]: ").eq_ignore_ascii_case("y") {
        cli.settings.loudnorm = true;
    }
}

fn run_one_target(
    cli: &Cli,
    platform: Platform,
    probe: &yndenc_core::ProbeInfo,
    still_image: bool,
) -> Result<PathBuf, String> {
    let settings = settings_for_platform(&cli.settings, platform, probe);
    let output = if cli.targets.len() == 1 {
        cli.output
            .clone()
            .unwrap_or_else(|| default_output_path(&cli.input))
    } else {
        platform_output_path(&cli.input, platform)
    };
    if output == cli.input {
        return Err("出力先が入力と同じです".into());
    }
    for warning in platform_warnings(platform, probe, &settings) {
        eprintln!("  警告: {warning}");
    }
    if !still_image {
        let mux = mux_decision(probe, &settings, platform);
        for reason in &mux.reasons {
            eprintln!("  [{}] {reason}", platform.label());
        }
    }
    let plan = resolve(probe, &settings, cli.external_audio.is_some());
    eprintln!(
        "[{}] 出力: {}x{} {}fps CRF{} 音声{}kbps{} -> {}",
        platform.label(),
        plan.width,
        plan.height,
        plan.fps,
        plan.crf,
        plan.audio_bitrate_kbps,
        plan.video_bitrate_cap_kbps
            .map(|c| format!(" 映像上限{c}kbps"))
            .unwrap_or_default(),
        output.display(),
    );

    let duration = effective_duration(probe, &settings);
    let passlog = output.with_extension("yndenc-passlog");
    let passes: Vec<Option<(u8, &Path)>> = if settings.two_pass && !still_image {
        vec![Some((1, &passlog)), Some((2, &passlog))]
    } else {
        vec![None]
    };
    for pass in passes {
        let args = if still_image {
            let audio = cli
                .external_audio
                .as_deref()
                .ok_or("静止画には音声ファイルが必要です")?;
            build_still_image_args(&cli.input, audio, &output, probe, &settings, platform)
        } else {
            build_ffmpeg_args(
                &cli.input,
                cli.external_audio.as_deref(),
                &output,
                probe,
                &settings,
                platform,
                pass,
            )
        };
        if cli.dry_run {
            println!("ffmpeg {}", shell_join(&args));
            continue;
        }
        let label = match pass {
            Some((n, _)) => format!("[{}] パス{n}/2", platform.label()),
            None => format!("[{}] エンコード中", platform.label()),
        };
        if let Err(e) = run_pass(&args, duration, &label) {
            cleanup_partial_output(&output);
            return Err(e);
        }
    }
    if settings.two_pass {
        for suffix in ["-0.log", "-0.log.mbtree"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", passlog.display()));
        }
    }
    if !cli.dry_run {
        let out_probe = probe_file(&output)?;
        eprintln!(
            "[{}] 完了: {} ({}x{}, {:.1}秒)",
            platform.label(),
            output.display(),
            out_probe.width,
            out_probe.height,
            out_probe.duration_secs
        );
    }
    Ok(output)
}

fn run_after_action(action: &str) {
    eprintln!("60秒後に{action}します（Ctrl+Cで中止できます）");
    std::thread::sleep(std::time::Duration::from_secs(60));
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
}

fn run(mut cli: Cli) -> Result<(), String> {
    let binaries = check_binaries();
    if binaries.ffmpeg.is_none() || binaries.ffprobe.is_none() {
        return Err(
            "ffmpeg / ffprobe が見つかりません。PATHに置くか、実行ファイルと同じフォルダに配置してください"
                .into(),
        );
    }
    if cli.interactive {
        run_interactive(&mut cli);
    }
    if !cli.input.is_file() {
        return Err(format!("入力ファイルがありません: {}", cli.input.display()));
    }
    let theme = theme_by_id(&cli.theme);
    eprintln!("{}", theme.message("analyzing"));

    let still_image = is_image_path(&cli.input);
    let mut probe = probe_file(&cli.input)?;
    if still_image {
        let audio = cli
            .external_audio
            .as_ref()
            .ok_or("静止画には音声ファイルも一緒に渡してください")?;
        probe.duration_secs = probe_duration(audio)?;
        eprintln!(
            "静止画＋音声: {}x{} / 音声{:.1}秒",
            probe.width, probe.height, probe.duration_secs
        );
    } else {
        let assessment = assess_post(&probe, &cli.settings, cli.external_audio.is_some());
        eprintln!(
            "投稿区分（ニコニコ）: {} / サーバー生成: 映像{} 音声{}kbps",
            match assessment.kind {
                PostKind::Short => "ショート投稿できます",
                PostKind::Normal => "通常投稿になります",
            },
            assessment.video_tiers.join("/"),
            assessment.audio_tier_kbps,
        );
        for reason in &assessment.reasons {
            eprintln!("  - {reason}");
        }
        for warning in &assessment.warnings {
            eprintln!("  警告: {warning}");
        }
        eprintln!(
            "入力: {}x{} {:.3}fps{} {:.1}秒",
            probe.width,
            probe.height,
            probe.fps,
            if probe.is_vfr { " (VFR→CFR化)" } else { "" },
            probe.duration_secs,
        );
    }

    if let Some(name) = &cli.save_preset {
        let mut presets = std::fs::read_to_string("yndenc-presets.json")
            .ok()
            .and_then(|t| presets_from_json(&t).ok())
            .unwrap_or_default();
        upsert_preset(
            &mut presets,
            MyPreset {
                name: name.clone(),
                targets: cli.targets.clone(),
                settings: cli.settings.clone(),
                theme: cli.theme.clone(),
            },
        );
        std::fs::write("yndenc-presets.json", presets_to_json(&presets)?)
            .map_err(|e| format!("プリセットを保存できません: {e}"))?;
        eprintln!("プリセット「{name}」を保存しました");
    }

    if cli.targets.len() > 1 {
        eprintln!("{}", theme.message("multi_target_start"));
    }
    // Continue with the remaining targets even if one fails (spec 2.3).
    let mut results: Vec<(Platform, Result<PathBuf, String>)> = Vec::new();
    for platform in &cli.targets {
        results.push((
            *platform,
            run_one_target(&cli, *platform, &probe, still_image),
        ));
    }
    let mut failed = false;
    for (platform, result) in &results {
        match result {
            Ok(path) => eprintln!("[{}] OK: {}", platform.label(), path.display()),
            Err(e) => {
                failed = true;
                eprintln!("[{}] 失敗: {e}", platform.label());
            }
        }
    }
    if failed {
        eprintln!("{}", theme.message("error_recovered"));
        return Err("一部のターゲットで失敗しました".into());
    }
    eprintln!("{}", theme.message("encoding_done"));
    if let Some(action) = &cli.after {
        if !cli.dry_run {
            run_after_action(action);
        }
    }
    Ok(())
}

fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.chars().any(|c| c.is_whitespace() || "\"'".contains(c)) {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(None) => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Some(cli)) => match run(cli) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("エラー: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("エラー: {e}\n\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}
