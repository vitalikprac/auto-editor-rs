use anyhow::{bail, Context, Result};
use auto_editor::{
    exports::{export_timeline, json, ExportFormat},
    expr::EditExpr,
    frame_peak_envelope,
    labels::Action,
    margin::Margin,
    rational::Timebase,
    render::{RenderEngine, RenderOptions},
    timeline::{Chunk, Timeline},
};
use clap::Parser;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const AUDIO_SAMPLE_RATE: u32 = 48_000;

#[derive(Parser, Debug)]
#[command(
    name = "auto-editor",
    about = "High-performance, pure Rust port of Auto-Editor — effort-free video and audio editing.",
    version
)]
pub struct Cli {
    /// Path to the video or audio file to edit, or a v1 timeline JSON to render
    #[arg(required = true)]
    pub input: PathBuf,

    /// Output media or project file path
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// The method or boolean expression used to detect cuts (e.g. 'audio:0.04', 'audio:-19dB', 'audio:-23LUFS', 'vad:0.5', '(or audio:0.04 motion:0.02)')
    #[arg(long, default_value = "audio:0.04")]
    pub edit: String,

    /// Start of the clip to analyze/render, in seconds from the start of the input
    #[arg(long)]
    pub start: Option<f64>,

    /// End of the clip to analyze/render, in seconds from the start of the input
    #[arg(long)]
    pub end: Option<f64>,

    /// Padding before and after speech/motion (e.g. '0.2s', '0.2s,1.5s', '0.2' seconds or '6' frames)
    #[arg(long, default_value = "0.2s")]
    pub margin: String,

    /// Minimum cut (silence) duration before cutting (shorter gaps are bridged, e.g. '0.2s')
    #[arg(long, default_value = "0.2s")]
    pub min_cut_length: String,

    /// Minimum active clip duration to keep (shorter bursts like coughs/clicks are pruned, e.g. '0.1s')
    #[arg(long, default_value = "0.1s")]
    pub min_clip_length: String,

    /// Export to a timeline format: 'premiere', 'resolve', 'final-cut-pro', 'shotcut', 'kdenlive', 'otio', 'clip-sequence', 'csv', 'json', 'v1'
    #[arg(long)]
    pub export: Option<String>,

    /// Export to Adobe Premiere Pro XML
    #[arg(long)]
    pub premiere: bool,

    /// Export to DaVinci Resolve XML
    #[arg(long)]
    pub resolve: bool,

    /// Export to Final Cut Pro XML (FCPXML)
    #[arg(long)]
    pub final_cut_pro: bool,

    /// Export to Shotcut MLT XML
    #[arg(long)]
    pub shotcut: bool,

    /// Export to Kdenlive XML
    #[arg(long)]
    pub kdenlive: bool,

    /// Export to OpenTimelineIO (.otio)
    #[arg(long)]
    pub otio: bool,

    /// Export to JSON timeline
    #[arg(long)]
    pub json: bool,

    /// Speed multiplier for silent/inactive sections (cut = 99999.0)
    #[arg(long, default_value = "99999.0")]
    pub silent_speed: f64,

    /// Speed multiplier for active sections (normal = 1.0)
    #[arg(long, default_value = "1.0")]
    pub video_speed: f64,

    /// Action when active: 'keep', 'cut', or 'speed:N'
    #[arg(long, default_value = "keep")]
    pub when_active: String,

    /// Action when inactive: 'cut', 'keep', or 'speed:N'
    #[arg(long, default_value = "cut")]
    pub when_inactive: String,

    /// Manually override video timebase / frame rate (e.g. 30.0, 60.0, 24.0)
    #[arg(long)]
    pub timebase: Option<f64>,

    /// Print summary statistics and timeline preview without rendering
    #[arg(long)]
    pub preview: bool,

    /// Print machine-readable JSON statistics
    #[arg(long)]
    pub stats: bool,

    /// Print the generated FFmpeg command without executing it
    #[arg(long)]
    pub dry_run: bool,

    /// Do not open the output file after rendering (accepted for compatibility)
    #[arg(long)]
    pub no_open: bool,
}

fn parse_duration_frames(spec: &str, tb: &Timebase) -> Result<usize> {
    let m = Margin::parse(spec, tb)
        .map_err(|e| anyhow::anyhow!("Invalid duration '{}': {}", spec, e))?;
    Ok(m.start_frames.max(0) as usize)
}

fn parse_rate(rate: &str) -> Option<Timebase> {
    let (numer, denom) = rate.split_once('/')?;
    let numer = numer.parse::<i64>().ok()?;
    let denom = denom.parse::<i64>().ok()?;
    if numer <= 0 || denom <= 0 {
        return None;
    }
    Some(Timebase::new(numer, denom))
}

struct ProbeInfo {
    timebase: Timebase,
    audio_channels: u16,
}

fn probe_media(path: &Path) -> Result<ProbeInfo> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_entries",
            "stream=codec_type,channels,r_frame_rate,avg_frame_rate",
        ])
        .arg(path)
        .output()
        .with_context(|| format!("Failed to run ffprobe on {}", path.display()))?;
    if !output.status.success() {
        bail!(
            "ffprobe failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let probed: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse ffprobe output")?;
    let streams = probed.get("streams").and_then(|streams| streams.as_array());
    let video = streams.and_then(|streams| {
        streams
            .iter()
            .find(|stream| stream.get("codec_type").and_then(|t| t.as_str()) == Some("video"))
    });
    let timebase = {
        let avg = video
            .and_then(|video| video.get("avg_frame_rate"))
            .and_then(|rate| rate.as_str())
            .and_then(parse_rate);
        let raw = video
            .and_then(|video| video.get("r_frame_rate"))
            .and_then(|rate| rate.as_str())
            .and_then(parse_rate);
        match (avg, raw) {
            (Some(avg), Some(raw)) if avg.as_f64() >= raw.as_f64() => avg,
            (avg, raw) => avg.or(raw).unwrap_or_else(Timebase::fps_30),
        }
    };
    let audio_channels = streams
        .and_then(|streams| {
            streams
                .iter()
                .find(|stream| stream.get("codec_type").and_then(|t| t.as_str()) == Some("audio"))
        })
        .and_then(|audio| audio.get("channels"))
        .and_then(|channels| channels.as_u64())
        .unwrap_or(1)
        .clamp(1, u16::MAX as u64) as u16;
    Ok(ProbeInfo {
        timebase,
        audio_channels,
    })
}

fn decode_audio_pcm(path: &Path, start: f64, end: Option<f64>) -> Result<Vec<f32>> {
    let mut command = Command::new("ffmpeg");
    command.args(["-v", "error"]);
    if start > 0.0 {
        command.arg("-ss").arg(format!("{start:.6}"));
    }
    if let Some(end) = end {
        command.arg("-to").arg(format!("{end:.6}"));
    }
    let output = command
        .arg("-i")
        .arg(path)
        .args([
            "-vn",
            "-ar",
            "48000",
            "-f",
            "f32le",
            "-acodec",
            "pcm_f32le",
            "pipe:1",
        ])
        .output()
        .with_context(|| format!("Failed to run ffmpeg on {}", path.display()))?;
    if !output.status.success() {
        bail!(
            "ffmpeg failed to decode audio from {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if output.stdout.is_empty() {
        bail!("No audio stream decoded from {}", path.display());
    }
    Ok(output
        .stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect())
}

#[derive(Deserialize)]
struct V1TimelineJson {
    source: String,
    #[serde(default)]
    timebase: Option<String>,
    #[serde(default)]
    start: Option<f64>,
    chunks: Vec<(i64, i64, f64)>,
}

fn is_v1_json_input(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn load_timeline_from_json(path: &Path, timebase_override: Option<f64>) -> Result<(Timeline, f64)> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Failed to read timeline JSON {}", path.display()))?;
    let doc: V1TimelineJson = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse v1 timeline JSON {}", path.display()))?;
    let timebase = if let Some(fps) = timebase_override {
        Timebase::new((fps * 1000.0).round() as i64, 1000)
    } else if let Some(timebase) = doc.timebase.as_deref().and_then(parse_rate) {
        timebase
    } else {
        probe_media(Path::new(&doc.source))?.timebase
    };
    let total_frames = doc
        .chunks
        .iter()
        .map(|(_, end_frame, _)| *end_frame)
        .max()
        .unwrap_or(0);
    let chunks = doc
        .chunks
        .iter()
        .map(|(start_frame, end_frame, speed)| Chunk::new(*start_frame, *end_frame, *speed))
        .collect();
    let start = doc.start.unwrap_or(0.0).max(0.0);
    Ok((Timeline::new(doc.source, timebase, total_frames, chunks), start))
}

fn default_output_path(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let ext = input
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4");
    PathBuf::from(format!("{}_ALTERED.{}", stem, ext))
}

fn render_timeline(
    timeline: &Timeline,
    cli: &Cli,
    input_start: f64,
    input_end: Option<f64>,
) -> Result<()> {
    let out_media = cli
        .output
        .clone()
        .unwrap_or_else(|| default_output_path(&cli.input));
    let render_opts = RenderOptions {
        output_path: out_media.clone(),
        input_start,
        input_end,
        ..RenderOptions::default()
    };
    let cmd = RenderEngine::build_ffmpeg_render_command(timeline, &render_opts)?;
    if cli.dry_run {
        println!("  Dry-run FFmpeg Command:");
        println!("    {}", cmd.join(" "));
        return Ok(());
    }
    println!("  Rendering output with FFmpeg to: {}", out_media.display());
    RenderEngine::run_ffmpeg(&cmd)?;
    println!("  ✓ Rendered video to: {}", out_media.display());
    Ok(())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();

    if !cli.input.exists() {
        bail!("Input file does not exist: {}", cli.input.display());
    }

    // A v1 timeline JSON is rendered directly by FFmpeg.
    if is_v1_json_input(&cli.input) {
        let (timeline, input_start) = load_timeline_from_json(&cli.input, cli.timebase)?;
        let input_end = if timeline.total_frames > 0 {
            Some(input_start + timeline.timebase.frames_to_seconds(timeline.total_frames))
        } else {
            None
        };
        return render_timeline(&timeline, &cli, input_start, input_end);
    }

    let clip_start = cli.start.unwrap_or(0.0).max(0.0);
    let clip_end = cli.end;
    if let Some(end) = clip_end {
        if end <= clip_start {
            bail!("--end ({end}) must be greater than --start ({clip_start})");
        }
    }

    // Determine timebase from the source video, or honor an explicit override
    let probe = probe_media(&cli.input)?;
    let tb = if let Some(fps) = cli.timebase {
        Timebase::new((fps * 1000.0).round() as i64, 1000)
    } else {
        probe.timebase
    };

    // Parse edit expression
    let edit_expr =
        EditExpr::parse(&cli.edit).map_err(|e| anyhow::anyhow!("Failed to parse --edit: {}", e))?;

    // Parse margin
    let margin = Margin::parse(&cli.margin, &tb)
        .map_err(|e| anyhow::anyhow!("Failed to parse --margin: {}", e))?;

    // Determine active and inactive actions, honoring --video-speed and --silent-speed
    let active_action = if cli.when_active == "keep" && (cli.video_speed - 1.0).abs() > 1e-6 {
        if cli.video_speed >= 99999.0 || cli.video_speed <= 0.0 {
            Action::Cut
        } else {
            Action::Speed(cli.video_speed)
        }
    } else {
        Action::parse(&cli.when_active)
            .map_err(|e| anyhow::anyhow!("Invalid --when-active: {}", e))?
    };

    let inactive_action = if cli.when_inactive == "cut" && (cli.silent_speed - 99999.0).abs() > 1e-3
    {
        if cli.silent_speed >= 99999.0 || cli.silent_speed <= 0.0 {
            Action::Cut
        } else {
            Action::Speed(cli.silent_speed)
        }
    } else {
        Action::parse(&cli.when_inactive)
            .map_err(|e| anyhow::anyhow!("Invalid --when-inactive: {}", e))?
    };

    // Decode the clip window audio with FFmpeg and evaluate per-frame peak loudness
    let pcm = decode_audio_pcm(&cli.input, clip_start, clip_end)?;
    let peak_envelope = frame_peak_envelope(&pcm, AUDIO_SAMPLE_RATE, probe.audio_channels, &tb);
    if peak_envelope.is_empty() {
        bail!("No audio frames to analyze in {}", cli.input.display());
    }
    let active_frames: Vec<bool> = peak_envelope
        .iter()
        .map(|&peak| edit_expr.evaluate(&[peak], 0.0))
        .collect();

    // Apply margins, then upstream-compatible smoothing (min cut / min clip)
    let mut expanded = margin.apply(&active_frames);
    let min_cut = parse_duration_frames(&cli.min_cut_length, &tb)?;
    let min_clip = parse_duration_frames(&cli.min_clip_length, &tb)?;
    Margin::smoothing(&mut expanded, min_cut, min_clip);

    // Map expanded bools to actions
    let actions: Vec<Action> = expanded
        .iter()
        .map(|&act| if act { active_action } else { inactive_action })
        .collect();

    let source_path = fs::canonicalize(&cli.input).unwrap_or_else(|_| cli.input.clone());
    let timeline = Timeline::from_actions(source_path.to_string_lossy().to_string(), tb, &actions);

    let stats = timeline.stats();

    if cli.stats {
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }

    println!("\n  🎬 Auto-Editor (Rust Edition)");
    println!("  ──────────────────────────────────────────");
    println!("  Input:             {}", cli.input.display());
    println!(
        "  Original Duration: {:.2}s ({} frames)",
        stats.original_duration_sec, stats.original_frames
    );
    println!(
        "  Edited Duration:   {:.2}s ({} frames)",
        stats.edited_duration_sec, stats.edited_frames
    );
    println!(
        "  Time Saved:        {:.2}s ({:.1}%)",
        stats.time_saved_sec, stats.percent_saved
    );
    println!("  Cuts:              {}", stats.cuts_count);
    println!("  Kept Chunks:       {}", timeline.kept_chunks().len());
    println!("  ──────────────────────────────────────────\n");

    if cli.preview {
        println!("  Preview of first 5 kept chunks:");
        for (i, chunk) in timeline.kept_chunks().iter().take(5).enumerate() {
            println!(
                "    [{}] Frames {}..{} ({:.2}s..{:.2}s) @ {:.1}x",
                i + 1,
                chunk.start_frame,
                chunk.end_frame,
                tb.frames_to_seconds(chunk.start_frame),
                tb.frames_to_seconds(chunk.end_frame),
                chunk.speed
            );
        }
        return Ok(());
    }

    // Determine export format
    let export_format = if cli.premiere {
        Some(ExportFormat::Premiere)
    } else if cli.resolve {
        Some(ExportFormat::Resolve)
    } else if cli.final_cut_pro {
        Some(ExportFormat::FinalCutPro)
    } else if cli.shotcut {
        Some(ExportFormat::Shotcut)
    } else if cli.kdenlive {
        Some(ExportFormat::Kdenlive)
    } else if cli.otio {
        Some(ExportFormat::Otio)
    } else if cli.json {
        Some(ExportFormat::Json)
    } else if let Some(exp) = &cli.export {
        Some(ExportFormat::parse(exp)?)
    } else {
        None
    };

    if let Some(fmt) = export_format {
        let rendered = if fmt == ExportFormat::V1 {
            json::export_v1(&timeline, clip_start)?
        } else {
            export_timeline(&timeline, fmt)?
        };
        let out_path = cli.output.unwrap_or_else(|| {
            let mut p = cli.input.clone();
            p.set_extension(fmt.default_extension());
            p
        });

        fs::write(&out_path, rendered)
            .with_context(|| format!("Failed to write export to {}", out_path.display()))?;

        println!("  ✓ Exported {:?} project to: {}", fmt, out_path.display());
        return Ok(());
    }

    render_timeline(&timeline, &cli, clip_start, clip_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_flags_otio_and_speed_and_min_lengths() {
        let cli = Cli::try_parse_from([
            "auto-editor",
            "podcast.wav",
            "--edit",
            "(and audio:-23LUFS vad:0.5)",
            "--margin",
            "0.2s,0.5s",
            "--min-cut-length",
            "0.3s",
            "--min-clip-length",
            "0.1s",
            "--start",
            "10",
            "--end",
            "20",
            "--silent-speed",
            "2.0",
            "--video-speed",
            "1.25",
            "--no-open",
            "--otio",
        ])
        .unwrap();

        assert!(cli.otio);
        assert!(cli.no_open);
        assert_eq!(cli.start, Some(10.0));
        assert_eq!(cli.end, Some(20.0));
        assert_eq!(cli.silent_speed, 2.0);
        assert_eq!(cli.video_speed, 1.25);
        assert_eq!(cli.min_cut_length, "0.3s");
        assert_eq!(cli.min_clip_length, "0.1s");
    }

    #[test]
    fn test_parse_rate() {
        let tb = parse_rate("30000/1001").unwrap();
        assert!((tb.as_f64() - 29.97).abs() < 0.01);
        assert!(parse_rate("0/0").is_none());
        assert!(parse_rate("garbage").is_none());
    }

    #[test]
    fn test_load_v1_timeline_json() {
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("timeline.json");
        fs::write(
            &json_path,
            r#"{"version":"1","source":"/tmp/in.mp4","timebase":"30000/1001","start":12.5,"chunks":[[0,90,1.0],[90,150,99999.0]]}"#,
        )
        .unwrap();

        let (timeline, start) = load_timeline_from_json(&json_path, None).unwrap();
        assert_eq!(timeline.source_path, "/tmp/in.mp4");
        assert_eq!(timeline.total_frames, 150);
        assert_eq!(timeline.chunks.len(), 2);
        assert_eq!(timeline.chunks[1].speed, 99999.0);
        assert!((timeline.timebase.as_f64() - 29.97).abs() < 0.01);
        assert!((start - 12.5).abs() < 1e-9);
    }
}
