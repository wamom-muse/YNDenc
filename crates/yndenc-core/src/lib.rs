//! YNDenc core engine, shared by the GUI (Tauri) and the CLI.
//!
//! Pipeline: `ffprobe` input analysis -> preset resolution ->
//! `ffmpeg` argument building -> spawn + progress parsing.
//! Processes are always launched with an argument array, never through a
//! shell, so paths with Japanese characters, spaces or emoji are safe.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// NicoNico upload size ceiling used for the automatic bitrate cap (MB).
pub const SIZE_LIMIT_MB: f64 = 6000.0;

// ---------------------------------------------------------------- probe ---

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProbeInfo {
    pub width: u32,
    pub height: u32,
    /// Average frame rate of the video stream.
    pub fps: f64,
    /// True when avg_frame_rate and r_frame_rate disagree (VFR input).
    pub is_vfr: bool,
    pub duration_secs: f64,
    pub video_codec: String,
    pub color_space: Option<String>,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    /// Sample aspect ratio (1.0 when square/unknown). Output is always 1:1.
    #[serde(default = "default_sar")]
    pub sample_aspect_ratio: f64,
    /// ffprobe field_order ("progressive", "tt", "bb", ...).
    #[serde(default)]
    pub field_order: Option<String>,
    pub has_audio: bool,
    pub audio_codec: Option<String>,
    pub audio_sample_rate: Option<u32>,
    pub audio_channels: Option<u32>,
}

impl ProbeInfo {
    pub fn is_interlaced(&self) -> bool {
        matches!(self.field_order.as_deref(), Some("tt" | "bb" | "tb" | "bt"))
    }
    pub fn is_hdr(&self) -> bool {
        matches!(
            self.color_transfer.as_deref(),
            Some("smpte2084") | Some("arib-std-b67")
        )
    }
}

fn default_sar() -> f64 {
    1.0
}

fn parse_rate(s: &str) -> Option<f64> {
    let (num, den) = s.split_once('/')?;
    let num: f64 = num.parse().ok()?;
    let den: f64 = den.parse().ok()?;
    if den == 0.0 || num == 0.0 {
        None
    } else {
        Some(num / den)
    }
}

/// Parse the JSON emitted by
/// `ffprobe -show_streams -show_format -of json <input>`.
pub fn parse_probe_json(json: &str) -> Result<ProbeInfo, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("ffprobe JSON parse error: {e}"))?;
    let streams = v["streams"]
        .as_array()
        .ok_or("ffprobe output has no streams")?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .ok_or("no video stream found")?;
    let audio = streams.iter().find(|s| s["codec_type"] == "audio");

    let avg_fps = video["avg_frame_rate"]
        .as_str()
        .and_then(parse_rate)
        .unwrap_or(0.0);
    let r_fps = video["r_frame_rate"]
        .as_str()
        .and_then(parse_rate)
        .unwrap_or(avg_fps);
    let fps = if avg_fps > 0.0 { avg_fps } else { r_fps };
    let is_vfr = fps > 0.0 && r_fps > 0.0 && (r_fps - fps).abs() / fps > 0.01;

    let duration_secs = v["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| {
            video["duration"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
        })
        .unwrap_or(0.0);

    let opt_str = |s: &serde_json::Value, key: &str| {
        s[key]
            .as_str()
            .filter(|x| !x.is_empty() && *x != "unknown")
            .map(str::to_owned)
    };

    Ok(ProbeInfo {
        width: video["width"].as_u64().unwrap_or(0) as u32,
        height: video["height"].as_u64().unwrap_or(0) as u32,
        fps,
        is_vfr,
        duration_secs,
        video_codec: video["codec_name"].as_str().unwrap_or("").to_owned(),
        color_space: opt_str(video, "color_space"),
        color_transfer: opt_str(video, "color_transfer"),
        color_primaries: opt_str(video, "color_primaries"),
        sample_aspect_ratio: video["sample_aspect_ratio"]
            .as_str()
            .and_then(parse_rate)
            .unwrap_or(1.0),
        field_order: opt_str(video, "field_order"),
        has_audio: audio.is_some(),
        audio_codec: audio.and_then(|a| opt_str(a, "codec_name")),
        audio_sample_rate: audio
            .and_then(|a| a["sample_rate"].as_str())
            .and_then(|s| s.parse().ok()),
        audio_channels: audio.and_then(|a| a["channels"].as_u64()).map(|c| c as u32),
    })
}

// ------------------------------------------------------------- settings ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    #[default]
    Omakase,
    Quality,
    Size,
    Audio,
}

impl Preset {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "omakase" | "auto" => Some(Self::Omakase),
            "quality" => Some(Self::Quality),
            "size" => Some(Self::Size),
            "audio" => Some(Self::Audio),
            _ => None,
        }
    }
    fn default_crf(self) -> u8 {
        match self {
            Self::Quality => 16,
            Self::Size => 23,
            Self::Omakase | Self::Audio => 18,
        }
    }
    fn default_audio_kbps(self) -> u32 {
        match self {
            Self::Audio => 320,
            // Official recommendation is 192kbps; size preset only raises CRF.
            Self::Size => 192,
            _ => 192,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HardwareEncoder {
    #[default]
    None,
    Nvenc,
    Qsv,
    Amf,
}

impl HardwareEncoder {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "none" | "cpu" | "x264" => Some(Self::None),
            "nvenc" => Some(Self::Nvenc),
            "qsv" => Some(Self::Qsv),
            "amf" => Some(Self::Amf),
            _ => None,
        }
    }
}

/// Where the result is meant to be posted. `Short` pads to a 9:16 canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PostTarget {
    #[default]
    Auto,
    Normal,
    Short,
}

impl PostTarget {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "normal" => Some(Self::Normal),
            "short" => Some(Self::Short),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EncodeSettings {
    pub preset: Preset,
    /// Cap the short side (720 = 720p tier, either orientation; never upscales).
    /// `None` fits the official recommended box: 1920x1080 / 1080x1920.
    pub max_height: Option<u32>,
    /// Keep the source resolution even above the recommended box
    /// (upload limit is 4096x2160 / 2160x4096).
    pub keep_original_resolution: bool,
    pub post_target: PostTarget,
    /// Explicit output fps. `None` derives it from the input.
    pub target_fps: Option<f64>,
    /// Keep up to 60fps; when false, anything above 30fps becomes 30fps.
    pub keep_60fps: bool,
    pub crf: Option<u8>,
    pub max_video_bitrate_kbps: Option<u32>,
    pub audio_bitrate_kbps: Option<u32>,
    /// Force 48kHz even for 44.1kHz input.
    pub unify_sample_rate_48k: bool,
    pub two_pass: bool,
    /// Audio delay in milliseconds (positive = audio later).
    pub audio_offset_ms: i64,
    pub hardware: HardwareEncoder,
    /// Tone-map HDR input to BT.709 SDR (needs an ffmpeg built with zscale).
    pub hdr_tonemap: bool,
    /// Extra ffmpeg arguments appended before the output (detailed mode).
    pub custom_args: Vec<String>,
}

impl Default for EncodeSettings {
    fn default() -> Self {
        Self {
            preset: Preset::Omakase,
            max_height: None,
            keep_original_resolution: false,
            post_target: PostTarget::Auto,
            target_fps: None,
            keep_60fps: true,
            crf: None,
            max_video_bitrate_kbps: None,
            audio_bitrate_kbps: None,
            unify_sample_rate_48k: false,
            two_pass: false,
            audio_offset_ms: 0,
            hardware: HardwareEncoder::None,
            hdr_tonemap: true,
            custom_args: Vec::new(),
        }
    }
}

/// Apply a minimal `user_setting.toml` (flat `key = value` lines only).
/// Unknown keys are ignored so the file can grow without breaking old builds.
pub fn apply_user_setting_toml(settings: &mut EncodeSettings, text: &str) {
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim_matches('\'');
        match key {
            "preset" => {
                if let Some(p) = Preset::parse(value) {
                    settings.preset = p;
                }
            }
            "max_height" => settings.max_height = value.parse().ok(),
            "keep_original_resolution" => settings.keep_original_resolution = value == "true",
            "post_target" => {
                if let Some(t) = PostTarget::parse(value) {
                    settings.post_target = t;
                }
            }
            "target_fps" => settings.target_fps = value.parse().ok(),
            "keep_60fps" => settings.keep_60fps = value == "true",
            "crf" => settings.crf = value.parse().ok(),
            "max_video_bitrate_kbps" => settings.max_video_bitrate_kbps = value.parse().ok(),
            "audio_bitrate_kbps" => settings.audio_bitrate_kbps = value.parse().ok(),
            "unify_sample_rate_48k" => settings.unify_sample_rate_48k = value == "true",
            "two_pass" => settings.two_pass = value == "true",
            "audio_offset_ms" => settings.audio_offset_ms = value.parse().unwrap_or(0),
            "hardware" => {
                if let Some(h) = HardwareEncoder::parse(value) {
                    settings.hardware = h;
                }
            }
            _ => {}
        }
    }
}

// -------------------------------------------------------------- resolve ---

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResolvedPlan {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub gop: u32,
    pub crf: u8,
    /// `-maxrate` cap in kbps, from the user and/or the 6GB ceiling.
    pub video_bitrate_cap_kbps: Option<u32>,
    pub audio_bitrate_kbps: u32,
    pub sample_rate: u32,
    pub video_filter: String,
}

fn even(n: f64) -> u32 {
    let n = n.round() as i64;
    (n - n % 2).max(2) as u32
}

/// Official detailed FAQ: keep the source frame rate as CFR, at most 60fps;
/// above 60fps divide by an integer (100fps -> 50fps, 120fps -> 60fps).
/// So 29.97/59.94 stay as they are instead of snapping to 30/60.
fn resolve_fps(input_fps: f64, settings: &EncodeSettings) -> f64 {
    if let Some(f) = settings.target_fps {
        return f.clamp(1.0, 60.0);
    }
    let mut fps = if input_fps > 0.0 { input_fps } else { 30.0 };
    if !settings.keep_60fps && fps > 30.0 {
        return 30.0;
    }
    if fps > 60.0 {
        // Smallest integer divisor that lands at or under 60
        // (100 -> 50, 120 -> 60, 144 -> 48).
        fps /= (fps / 60.0).ceil();
    }
    (fps * 1000.0).round() / 1000.0
}

/// Bitrate ceiling (kbps) so video+audio stays under the 6GB limit.
pub fn size_limit_cap_kbps(duration_secs: f64, audio_kbps: u32) -> Option<u32> {
    if duration_secs <= 0.0 {
        return None;
    }
    // 1% headroom for container overhead.
    let total_kbps = SIZE_LIMIT_MB * 1000.0 * 8.0 * 0.99 / duration_secs;
    let video = total_kbps - audio_kbps as f64;
    if video < 100.0 {
        Some(100)
    } else if video > 50_000.0 {
        None // short video: the ceiling never binds
    } else {
        Some(video as u32)
    }
}

pub fn resolve(
    probe: &ProbeInfo,
    settings: &EncodeSettings,
    has_external_audio: bool,
) -> ResolvedPlan {
    // Display size: fold a non-square SAR into the width (output SAR is 1:1).
    let src_w = probe.width.max(2) as f64 * probe.sample_aspect_ratio.max(0.01);
    let src_h = probe.height.max(2) as f64;
    let short_canvas = settings.post_target == PostTarget::Short;
    let (width, height) = if short_canvas {
        // 9:16 canvas, up to 1080x1920, but never upscale the source.
        let fit = src_w.max(src_h * 9.0 / 16.0);
        let cw = settings
            .max_height
            .unwrap_or_else(|| (fit as u32).clamp(2, 1080))
            .clamp(2, 1080);
        (even(cw as f64), even(cw as f64 * 16.0 / 9.0))
    } else {
        let scale = if let Some(short_side) = settings.max_height {
            (short_side as f64 / src_w.min(src_h)).min(1.0)
        } else if settings.keep_original_resolution {
            1.0
        } else {
            // Official recommended box (upload limit is larger: 4096x2160).
            let (bw, bh) = if src_w >= src_h {
                (1920.0, 1080.0)
            } else {
                (1080.0, 1920.0)
            };
            (bw / src_w).min(bh / src_h).min(1.0)
        };
        (even(src_w * scale), even(src_h * scale))
    };

    let fps = resolve_fps(probe.fps, settings);
    let gop = ((fps * 5.0).round() as u32).max(1); // 5s, safely under the 10s limit
    let crf = settings
        .crf
        .unwrap_or_else(|| settings.preset.default_crf());
    let audio_bitrate_kbps = settings
        .audio_bitrate_kbps
        .unwrap_or_else(|| settings.preset.default_audio_kbps());

    let cap = [
        settings.max_video_bitrate_kbps,
        size_limit_cap_kbps(probe.duration_secs, audio_bitrate_kbps),
    ]
    .into_iter()
    .flatten()
    .min();

    let sample_rate = if has_external_audio || settings.unify_sample_rate_48k {
        48_000
    } else {
        match probe.audio_sample_rate {
            Some(rate) if rate > 48_000 => 48_000,
            Some(rate) if rate > 0 => rate,
            _ => 48_000,
        }
    };

    let mut filters = Vec::new();
    if probe.is_interlaced() {
        filters.push("yadif".to_owned()); // official: deliver progressive
    }
    filters.push(format!("fps={fps}"));
    if short_canvas {
        filters.push(format!(
            "scale={width}:{height}:flags=lanczos:force_original_aspect_ratio=decrease"
        ));
        filters.push(format!("pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"));
    } else if width != probe.width
        || height != probe.height
        || (probe.sample_aspect_ratio - 1.0).abs() > f64::EPSILON
    {
        filters.push(format!("scale={width}:{height}:flags=lanczos"));
    }
    filters.push("setsar=1".to_owned());
    if probe.is_hdr() && settings.hdr_tonemap {
        filters.push(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,\
             tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
                .replace(char::is_whitespace, ""),
        );
    } else {
        filters.push("format=yuv420p".to_owned());
    }

    ResolvedPlan {
        width,
        height,
        fps,
        gop,
        crf,
        video_bitrate_cap_kbps: cap,
        audio_bitrate_kbps,
        sample_rate,
        video_filter: filters.join(","),
    }
}

// ----------------------------------------------------------- assessment ---

/// Official limits (qa.nicovideo.jp/faq/show/5685 and /21908).
pub const SHORT_MAX_DURATION_SECS: f64 = 180.0;
pub const MAX_DURATION_SECS: f64 = 6.0 * 3600.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostKind {
    Short,
    Normal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostAssessment {
    /// How the finished file will be postable.
    pub kind: PostKind,
    /// True when it also satisfies the short restrictions.
    pub short_eligible: bool,
    /// Human-readable reasons / hints (Japanese, shown as-is in the UI).
    pub reasons: Vec<String>,
    pub warnings: Vec<String>,
    /// Server-generated video tiers, e.g. ["1080p", "720p", ...].
    pub video_tiers: Vec<String>,
    /// Highest server-generated audio tier in kbps.
    pub audio_tier_kbps: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub output_fps: f64,
}

/// Predict short vs normal posting and the server encode tiers for the
/// planned output, per the official FAQ.
pub fn assess_post(
    probe: &ProbeInfo,
    settings: &EncodeSettings,
    has_external_audio: bool,
) -> PostAssessment {
    let plan = resolve(probe, settings, has_external_audio);
    let (w, h) = (plan.width, plan.height);
    let portrait_or_square = h >= w;
    let within_180 = probe.duration_secs <= SHORT_MAX_DURATION_SECS;
    let short_eligible = portrait_or_square && within_180 && w <= 2160 && h <= 4096;

    let mut reasons = Vec::new();
    let mut warnings = Vec::new();
    let kind = match settings.post_target {
        PostTarget::Short => {
            reasons.push("9:16にパディングしてショート投稿用にします".into());
            if !within_180 {
                warnings.push(format!(
                    "{:.0}秒あるため、180秒以下のショート制限を超えます（通常投稿になります）",
                    probe.duration_secs
                ));
                PostKind::Normal
            } else {
                PostKind::Short
            }
        }
        PostTarget::Normal => {
            reasons.push("通常投稿として出力します".into());
            if short_eligible {
                reasons.push("ショート投稿もできる条件です".into());
            }
            PostKind::Normal
        }
        PostTarget::Auto => {
            if short_eligible {
                reasons.push("縦長（または正方形）で180秒以内なので、ショート投稿できます".into());
                PostKind::Short
            } else {
                if !portrait_or_square {
                    reasons.push("横長なので通常投稿になります".into());
                }
                if !within_180 {
                    reasons.push(format!(
                        "{:.0}秒あるため、180秒以下のショート制限を超えています",
                        probe.duration_secs
                    ));
                }
                PostKind::Normal
            }
        }
    };
    if probe.duration_secs > MAX_DURATION_SECS {
        warnings.push("6時間を超えているため、そのままでは投稿できません".into());
    }
    if plan.audio_bitrate_kbps < 192 {
        warnings.push(format!(
            "音声{}kbpsは推奨192kbps未満です（サーバー音質も下がります）",
            plan.audio_bitrate_kbps
        ));
    }
    if probe.fps > 60.0 && settings.target_fps.is_none() && settings.keep_60fps {
        reasons.push(format!(
            "{:.0}fpsは公式推奨に従い整数で割って{:.3}fpsにします",
            probe.fps, plan.fps
        ));
    }

    // Server video tiers: thresholds differ by orientation.
    let tiers: [(&str, u32, u32); 3] = if portrait_or_square {
        [
            ("1080p", 1080, 1920),
            ("720p", 720, 1280),
            ("480p", 480, 854),
        ]
    } else {
        [
            ("1080p", 1920, 1080),
            ("720p", 1280, 720),
            ("480p", 854, 480),
        ]
    };
    let mut video_tiers: Vec<String> = tiers
        .into_iter()
        .filter(|(_, tw, th)| w >= *tw || h >= *th)
        .map(|(name, _, _)| name.to_owned())
        .collect();
    video_tiers.push("360p".into());
    video_tiers.push("144p".into());

    // Server audio tier from the planned AAC output. (576kbps needs a
    // 88.2/96kHz submission, which the detailed FAQ tells us not to make:
    // sample rate max 48kHz. So 320kbps is the practical ceiling here.)
    let audio_tier_kbps = if plan.audio_bitrate_kbps >= 256 {
        320
    } else if plan.audio_bitrate_kbps >= 192 {
        192
    } else if plan.audio_bitrate_kbps >= 128 {
        128
    } else {
        64
    };

    PostAssessment {
        kind,
        short_eligible,
        reasons,
        warnings,
        video_tiers,
        audio_tier_kbps,
        output_width: w,
        output_height: h,
        output_fps: plan.fps,
    }
}

// -------------------------------------------------------------- command ---

/// Build the ffmpeg argument array. `pass` is `Some((1|2, passlog_prefix))`
/// for two-pass encodes; pass 1 writes to the null muxer without audio.
pub fn build_ffmpeg_args(
    input: &Path,
    external_audio: Option<&Path>,
    output: &Path,
    probe: &ProbeInfo,
    settings: &EncodeSettings,
    pass: Option<(u8, &Path)>,
) -> Vec<String> {
    let plan = resolve(probe, settings, external_audio.is_some());
    let mut a: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-nostats".into(),
        "-progress".into(),
        "pipe:2".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
    ];
    if let Some(audio) = external_audio {
        if settings.audio_offset_ms != 0 {
            a.push("-itsoffset".into());
            a.push(format!("{:.3}", settings.audio_offset_ms as f64 / 1000.0));
        }
        a.push("-i".into());
        a.push(audio.to_string_lossy().into_owned());
    }

    a.extend(["-map".into(), "0:v:0".into()]);
    let want_audio =
        pass.map(|(p, _)| p) != Some(1) && (external_audio.is_some() || probe.has_audio);
    if want_audio {
        a.extend([
            "-map".into(),
            if external_audio.is_some() {
                "1:a:0".into()
            } else {
                "0:a:0".into()
            },
        ]);
    }

    a.extend(["-vf".into(), plan.video_filter.clone()]);

    match settings.hardware {
        HardwareEncoder::None => {
            a.extend(["-c:v".into(), "libx264".into()]);
            a.extend([
                "-preset".into(),
                if settings.preset == Preset::Quality {
                    "slow".into()
                } else {
                    "medium".into()
                },
            ]);
            a.extend(["-crf".into(), plan.crf.to_string()]);
            a.extend(["-coder".into(), "1".into()]); // CABAC (official)
            a.extend(["-flags".into(), "+cgop".into()]); // closed GOP
        }
        HardwareEncoder::Nvenc => {
            a.extend(["-c:v".into(), "h264_nvenc".into()]);
            a.extend(["-preset".into(), "p5".into(), "-rc".into(), "vbr".into()]);
            a.extend(["-cq".into(), plan.crf.to_string()]);
        }
        HardwareEncoder::Qsv => {
            a.extend(["-c:v".into(), "h264_qsv".into()]);
            a.extend(["-global_quality".into(), plan.crf.to_string()]);
        }
        HardwareEncoder::Amf => {
            a.extend(["-c:v".into(), "h264_amf".into()]);
            a.extend([
                "-quality".into(),
                "quality".into(),
                "-rc".into(),
                "cqp".into(),
                "-qp_i".into(),
                plan.crf.to_string(),
                "-qp_p".into(),
                plan.crf.to_string(),
            ]);
        }
    }
    a.extend(["-profile:v".into(), "high".into()]);
    a.extend(["-pix_fmt".into(), "yuv420p".into()]);
    a.extend(["-r".into(), plan.fps.to_string()]);
    a.extend(["-g".into(), plan.gop.to_string()]);
    a.extend(["-keyint_min".into(), plan.gop.to_string()]);
    a.extend(["-sc_threshold".into(), "0".into()]);
    if let Some(cap) = plan.video_bitrate_cap_kbps {
        a.extend(["-maxrate".into(), format!("{cap}k")]);
        a.extend(["-bufsize".into(), format!("{}k", cap * 2)]);
    }
    // Tag BT.709 limited range so players/NicoNico don't guess wrong.
    a.extend(["-color_primaries".into(), "bt709".into()]);
    a.extend(["-color_trc".into(), "bt709".into()]);
    a.extend(["-colorspace".into(), "bt709".into()]);
    a.extend(["-color_range".into(), "tv".into()]);

    if want_audio {
        // Official: video and audio must be the same length. Pad short
        // audio with silence and trim everything to the video duration.
        let mut audio_filters: Vec<String> = Vec::new();
        if external_audio.is_none() && settings.audio_offset_ms > 0 {
            audio_filters.push(format!("adelay={0}|{0}", settings.audio_offset_ms));
        } else if external_audio.is_none() && settings.audio_offset_ms < 0 {
            audio_filters.push(format!(
                "atrim=start={:.3},asetpts=PTS-STARTPTS",
                -settings.audio_offset_ms as f64 / 1000.0
            ));
        }
        if probe.duration_secs > 0.0 {
            audio_filters.push("apad".to_owned());
        }
        if !audio_filters.is_empty() {
            a.extend(["-af".into(), audio_filters.join(",")]);
        }
        a.extend(["-c:a".into(), "aac".into()]);
        a.extend(["-profile:a".into(), "aac_low".into()]);
        a.extend(["-b:a".into(), format!("{}k", plan.audio_bitrate_kbps)]);
        a.extend(["-ar".into(), plan.sample_rate.to_string()]);
        a.extend(["-ac".into(), "2".into()]);
    } else {
        a.push("-an".into());
    }

    if let Some((pass_no, passlog)) = pass {
        a.extend(["-pass".into(), pass_no.to_string()]);
        a.extend([
            "-passlogfile".into(),
            passlog.to_string_lossy().into_owned(),
        ]);
    }

    if probe.duration_secs > 0.0 && pass.map(|(p, _)| p) != Some(1) {
        a.extend(["-t".into(), format!("{:.3}", probe.duration_secs)]);
    }
    a.extend(settings.custom_args.iter().cloned());

    if pass.map(|(p, _)| p) == Some(1) {
        a.extend(["-f".into(), "null".into(), null_sink().into()]);
    } else {
        a.extend(["-movflags".into(), "+faststart".into()]);
        a.push(output.to_string_lossy().into_owned());
    }
    a
}

fn null_sink() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

/// Default output path: `<stem>_yndenc.mp4` next to the input.
pub fn default_output_path(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    input.with_file_name(format!("{stem}_yndenc.mp4"))
}

pub fn is_audio_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("wav" | "flac" | "aac" | "mp3" | "m4a" | "ogg" | "opus" | "aiff")
    )
}

pub fn is_video_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("mp4" | "mkv" | "avi" | "mov" | "webm" | "m4v" | "ts" | "wmv" | "flv")
    )
}

// ------------------------------------------------------------- progress ---

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Progress {
    pub out_time_ms: u64,
    pub speed: Option<f64>,
    pub fps: Option<f64>,
    pub bitrate_kbps: Option<f64>,
    pub done: bool,
}

impl Progress {
    pub fn percent(&self, duration_secs: f64) -> f64 {
        if duration_secs <= 0.0 {
            return 0.0;
        }
        (self.out_time_ms as f64 / 1000.0 / duration_secs * 100.0).clamp(0.0, 100.0)
    }
    /// Estimated seconds remaining, from the encode speed multiplier.
    pub fn eta_secs(&self, duration_secs: f64) -> Option<f64> {
        let speed = self.speed.filter(|s| *s > 0.0)?;
        let done = self.out_time_ms as f64 / 1000.0;
        Some(((duration_secs - done).max(0.0)) / speed)
    }
}

/// Stateful parser for ffmpeg `-progress` key=value blocks on stderr.
#[derive(Default)]
pub struct ProgressParser {
    current: Progress,
}

impl ProgressParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one stderr line. Returns a snapshot at each `progress=` line;
    /// non-progress lines (log output) return `None`.
    pub fn feed_line(&mut self, line: &str) -> Option<Progress> {
        let (key, value) = line.trim().split_once('=')?;
        match key {
            // ffmpeg reports microseconds here despite the name.
            "out_time_ms" | "out_time_us" => {
                if let Ok(us) = value.parse::<u64>() {
                    self.current.out_time_ms = us / 1000;
                }
                None
            }
            "speed" => {
                self.current.speed = value.trim_end_matches('x').parse().ok();
                None
            }
            "fps" => {
                self.current.fps = value.parse().ok();
                None
            }
            "bitrate" => {
                self.current.bitrate_kbps = value.trim_end_matches("kbits/s").parse().ok();
                None
            }
            "progress" => {
                self.current.done = value == "end";
                Some(self.current.clone())
            }
            _ => None,
        }
    }
}

// -------------------------------------------------------------- process ---

/// Locate ffmpeg/ffprobe: `$FFMPEG_PATH`/`$FFPROBE_PATH`, then next to the
/// current executable (bundled layout), then PATH.
pub fn find_binary(name: &str) -> PathBuf {
    let env_key = format!("{}_PATH", name.to_ascii_uppercase());
    if let Ok(p) = std::env::var(&env_key) {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [dir.join(name), dir.join(format!("{name}.exe"))] {
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from(name)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryStatus {
    pub ffmpeg: Option<String>,
    pub ffprobe: Option<String>,
}

fn binary_version(name: &str) -> Option<String> {
    let out = Command::new(find_binary(name))
        .arg("-version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(str::to_owned)
}

pub fn check_binaries() -> BinaryStatus {
    BinaryStatus {
        ffmpeg: binary_version("ffmpeg"),
        ffprobe: binary_version("ffprobe"),
    }
}

pub fn probe_file(path: &Path) -> Result<ProbeInfo, String> {
    let out = Command::new(find_binary("ffprobe"))
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("ffprobe を起動できません: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe が失敗しました: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_probe_json(&String::from_utf8_lossy(&out.stdout))
}

/// Spawn ffmpeg with piped stderr (progress + log). The caller reads stderr,
/// feeds lines to [`ProgressParser`], and may kill the child to cancel.
pub fn spawn_encode(args: &[String]) -> io::Result<Child> {
    Command::new(find_binary("ffmpeg"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
}

/// Remove a partial output after a failed/cancelled encode.
pub fn cleanup_partial_output(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> ProbeInfo {
        ProbeInfo {
            width: 1920,
            height: 1080,
            fps: 59.94,
            is_vfr: false,
            duration_secs: 240.0,
            video_codec: "h264".into(),
            color_space: Some("bt709".into()),
            color_transfer: Some("bt709".into()),
            color_primaries: Some("bt709".into()),
            sample_aspect_ratio: 1.0,
            field_order: Some("progressive".into()),
            has_audio: true,
            audio_codec: Some("aac".into()),
            audio_sample_rate: Some(48_000),
            audio_channels: Some(2),
        }
    }

    #[test]
    fn parses_ffprobe_json_and_detects_vfr() {
        let json = r#"{"streams":[
          {"codec_type":"video","codec_name":"h264","width":1280,"height":720,
           "avg_frame_rate":"30000/1001","r_frame_rate":"60/1",
           "color_space":"bt709","color_transfer":"bt709"},
          {"codec_type":"audio","codec_name":"aac","sample_rate":"44100","channels":2}],
          "format":{"duration":"123.45"}}"#;
        let p = parse_probe_json(json).unwrap();
        assert_eq!((p.width, p.height), (1280, 720));
        assert!((p.fps - 29.97).abs() < 0.01);
        assert!(p.is_vfr);
        assert_eq!(p.duration_secs, 123.45);
        assert_eq!(p.audio_sample_rate, Some(44_100));
    }

    #[test]
    fn fps_keeps_source_rate_and_integer_divides_above_60() {
        let mut p = probe();
        // Official detailed FAQ: same rate as the source, divide above 60.
        for (input, expected) in [
            (120.0, 60.0),
            (100.0, 50.0),
            (144.0, 48.0),
            (59.94, 59.94),
            (29.97, 29.97),
            (24.0, 24.0),
        ] {
            p.fps = input;
            assert_eq!(
                resolve(&p, &EncodeSettings::default(), false).fps,
                expected,
                "input {input}"
            );
        }
        p.fps = 59.94;
        let s = EncodeSettings {
            keep_60fps: false,
            ..Default::default()
        };
        assert_eq!(resolve(&p, &s, false).fps, 30.0);
    }

    #[test]
    fn resolution_fits_official_recommended_box() {
        let mut p = probe();
        p.width = 3840;
        p.height = 2160;
        let plan = resolve(&p, &EncodeSettings::default(), false);
        assert_eq!((plan.width, plan.height), (1920, 1080));
        p.width = 2160;
        p.height = 3840;
        let plan = resolve(&p, &EncodeSettings::default(), false);
        assert_eq!((plan.width, plan.height), (1080, 1920));
        // Explicit opt-out keeps 4K (still inside the upload limit).
        let s = EncodeSettings {
            keep_original_resolution: true,
            ..Default::default()
        };
        let plan = resolve(&p, &s, false);
        assert_eq!((plan.width, plan.height), (2160, 3840));
    }

    #[test]
    fn short_canvas_pads_to_9_16() {
        let s = EncodeSettings {
            post_target: PostTarget::Short,
            ..Default::default()
        };
        let plan = resolve(&probe(), &s, false); // 1920x1080 landscape
        assert_eq!((plan.width, plan.height), (1080, 1920));
        assert!(plan.video_filter.contains("pad=1080:1920"));
        assert!(plan.video_filter.contains("setsar=1"));
    }

    #[test]
    fn assessment_classifies_short_vs_normal() {
        let mut p = probe(); // 1920x1080, 240s
        let a = assess_post(&p, &EncodeSettings::default(), false);
        assert_eq!(a.kind, PostKind::Normal);
        assert!(!a.short_eligible);
        assert_eq!(a.video_tiers[0], "1080p");
        assert_eq!(a.audio_tier_kbps, 192);

        p.width = 1080;
        p.height = 1920;
        p.duration_secs = 60.0;
        let a = assess_post(&p, &EncodeSettings::default(), false);
        assert_eq!(a.kind, PostKind::Short);
        assert!(a.short_eligible);

        // Portrait but too long: normal, with the reason spelled out.
        p.duration_secs = 300.0;
        let a = assess_post(&p, &EncodeSettings::default(), false);
        assert_eq!(a.kind, PostKind::Normal);
        assert!(a.reasons.iter().any(|r| r.contains("180秒")));

        // Forcing short on a long video warns instead of pretending.
        let s = EncodeSettings {
            post_target: PostTarget::Short,
            ..Default::default()
        };
        let a = assess_post(&p, &s, false);
        assert_eq!(a.kind, PostKind::Normal);
        assert!(!a.warnings.is_empty());
    }

    #[test]
    fn downscale_keeps_aspect_and_even_dims() {
        let s = EncodeSettings {
            max_height: Some(720),
            ..Default::default()
        };
        let plan = resolve(&probe(), &s, false);
        assert_eq!((plan.width, plan.height), (1280, 720));
        assert_eq!(plan.gop, 300); // 60fps * 5s
    }

    #[test]
    fn six_gb_cap_only_binds_on_long_videos() {
        assert_eq!(size_limit_cap_kbps(240.0, 192), None);
        // 2 hours: 6000MB*8*0.99/7200s ≈ 6600kbps total.
        let cap = size_limit_cap_kbps(7200.0, 192).unwrap();
        assert!((6300..6450).contains(&cap), "cap={cap}");
    }

    #[test]
    fn command_has_niconico_basics() {
        let args = build_ffmpeg_args(
            Path::new("入力 動画.mp4"),
            None,
            Path::new("out.mp4"),
            &probe(),
            &EncodeSettings::default(),
            None,
        );
        let joined = args.join(" ");
        for needle in [
            "libx264",
            "-profile:v high",
            "yuv420p",
            "-g 300",
            "+cgop",
            "aac_low",
            "192k",
            "+faststart",
            "bt709",
        ] {
            assert!(joined.contains(needle), "missing {needle}: {joined}");
        }
        // Path stays a single argument (no shell splitting).
        assert!(args.iter().any(|a| a == "入力 動画.mp4"));
    }

    #[test]
    fn external_audio_is_mapped_with_offset() {
        let s = EncodeSettings {
            audio_offset_ms: 250,
            ..Default::default()
        };
        let args = build_ffmpeg_args(
            Path::new("in.mp4"),
            Some(Path::new("voice.wav")),
            Path::new("out.mp4"),
            &probe(),
            &s,
            None,
        );
        let joined = args.join(" ");
        assert!(joined.contains("-itsoffset 0.250"));
        assert!(joined.contains("-map 1:a:0"));
        assert!(joined.contains("-ar 48000"));
    }

    #[test]
    fn hdr_input_gets_tonemap_filter() {
        let mut p = probe();
        p.color_transfer = Some("smpte2084".into());
        let plan = resolve(&p, &EncodeSettings::default(), false);
        assert!(plan.video_filter.contains("tonemap=hable"));
        assert!(plan.video_filter.ends_with("format=yuv420p"));
    }

    #[test]
    fn progress_parser_reads_blocks() {
        let mut parser = ProgressParser::new();
        assert!(parser.feed_line("frame=120").is_none());
        assert!(parser.feed_line("fps=60.0").is_none());
        assert!(parser.feed_line("bitrate=12000.5kbits/s").is_none());
        assert!(parser.feed_line("out_time_ms=2000000").is_none());
        assert!(parser.feed_line("speed=1.5x").is_none());
        let snap = parser.feed_line("progress=continue").unwrap();
        assert_eq!(snap.out_time_ms, 2000);
        assert_eq!(snap.speed, Some(1.5));
        assert!((snap.percent(10.0) - 20.0).abs() < f64::EPSILON);
        assert!((snap.eta_secs(10.0).unwrap() - 8.0 / 1.5).abs() < 0.001);
        let end = parser.feed_line("progress=end").unwrap();
        assert!(end.done);
    }

    #[test]
    fn user_setting_toml_applies_known_keys() {
        let mut s = EncodeSettings::default();
        apply_user_setting_toml(
            &mut s,
            "# comment\npreset = \"quality\"\ncrf = 15\nmax_height = 720\nunknown = 1\n",
        );
        assert_eq!(s.preset, Preset::Quality);
        assert_eq!(s.crf, Some(15));
        assert_eq!(s.max_height, Some(720));
    }
}
