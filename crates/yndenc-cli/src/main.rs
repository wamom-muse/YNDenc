//! yandenc-cli: tdenc-style CLI. Drop a video (and optionally an audio file
//! to swap in) on it, or pass paths as arguments; questions are skipped and
//! `user_setting.toml` (next to the working directory, or `--config`) applies.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use yndenc_core::{
    apply_user_setting_toml, assess_post, build_ffmpeg_args, check_binaries,
    cleanup_partial_output, default_output_path, is_audio_path, probe_file, resolve, spawn_encode,
    EncodeSettings, HardwareEncoder, PostKind, PostTarget, Preset, ProgressParser,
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
      --hw <name>         ハードウェアエンコード: nvenc | qsv | amf
      --2pass             2パスエンコード
      --config <path>     user_setting.toml の場所
      --dry-run           ffmpegコマンドを表示するだけ
  -h, --help              このヘルプ
";

struct Cli {
    input: PathBuf,
    external_audio: Option<PathBuf>,
    output: Option<PathBuf>,
    settings: EncodeSettings,
    dry_run: bool,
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
            _ if arg.starts_with('-') => return Err(format!("不明なオプション: {arg}")),
            _ => positional.push(PathBuf::from(arg)),
        }
        i += 1;
    }

    if positional.is_empty() {
        return Err("動画ファイルを指定してください".into());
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
    Ok(Some(Cli {
        input,
        external_audio,
        output,
        settings,
        dry_run,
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

fn run(cli: Cli) -> Result<(), String> {
    let binaries = check_binaries();
    if binaries.ffmpeg.is_none() || binaries.ffprobe.is_none() {
        return Err(
            "ffmpeg / ffprobe が見つかりません。PATHに置くか、実行ファイルと同じフォルダに配置してください"
                .into(),
        );
    }
    if !cli.input.is_file() {
        return Err(format!("入力ファイルがありません: {}", cli.input.display()));
    }
    let output = cli
        .output
        .clone()
        .unwrap_or_else(|| default_output_path(&cli.input));
    if output == cli.input {
        return Err("出力先が入力と同じです".into());
    }

    let probe = probe_file(&cli.input)?;
    let plan = resolve(&probe, &cli.settings, cli.external_audio.is_some());
    let assessment = assess_post(&probe, &cli.settings, cli.external_audio.is_some());
    eprintln!(
        "投稿区分: {} / サーバー生成: 映像{} 音声{}kbps",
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
        "入力: {}x{} {:.3}fps{} {:.1}秒 / 出力: {}x{} {}fps CRF{} 音声{}kbps{} -> {}",
        probe.width,
        probe.height,
        probe.fps,
        if probe.is_vfr { " (VFR→CFR化)" } else { "" },
        probe.duration_secs,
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

    let passlog = output.with_extension("yndenc-passlog");
    let passes: Vec<Option<(u8, &Path)>> = if cli.settings.two_pass {
        vec![Some((1, &passlog)), Some((2, &passlog))]
    } else {
        vec![None]
    };
    for pass in passes {
        let args = build_ffmpeg_args(
            &cli.input,
            cli.external_audio.as_deref(),
            &output,
            &probe,
            &cli.settings,
            pass,
        );
        if cli.dry_run {
            println!("ffmpeg {}", shell_join(&args));
            continue;
        }
        let label = match pass {
            Some((n, _)) => format!("パス{n}/2"),
            None => "エンコード中".to_owned(),
        };
        if let Err(e) = run_pass(&args, probe.duration_secs, &label) {
            cleanup_partial_output(&output);
            return Err(e);
        }
    }
    if cli.settings.two_pass {
        for suffix in ["-0.log", "-0.log.mbtree"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", passlog.display()));
        }
    }
    if !cli.dry_run {
        // Verify the result is a playable MP4 before declaring success.
        let out_probe = probe_file(&output)?;
        eprintln!(
            "完了: {} ({}x{}, {:.1}秒)",
            output.display(),
            out_probe.width,
            out_probe.height,
            out_probe.duration_secs
        );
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
