//! CLI cut sync to detected beats or markers.
use super::{
    Result, load,
    markers::{SaveArgs, save, seconds},
    parse_time,
};
use animathio_control::{
    BeatDetectParams, BeatSelection, SourceLimits, SyncCutsParams, SyncMode, SyncSource,
    analyze_beats, apply_sync_cuts,
};
use animathio_core::{ClipId, History, Time, TrackId};
use clap::{Args, ValueEnum};
use serde_json::json;
use std::path::PathBuf;

#[derive(Clone, Copy, ValueEnum)]
enum SourceArg {
    Beats,
    Markers,
    Both,
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Snap,
    Split,
}

#[derive(Args)]
pub(crate) struct SyncCutsArgs {
    /// Input project archive or project.json.
    project: PathBuf,
    /// Clip whose cut points (or span) are edited; repeatable. Linked companions follow.
    #[arg(long = "clip", required = true)]
    clips: Vec<u64>,
    /// Targets to sync to: beats from the audio, markers, or both.
    #[arg(long, default_value = "beats", value_enum)]
    source: SourceArg,
    /// Snap cut points to the nearest target, or split the clips at the targets.
    #[arg(long, default_value = "snap", value_enum)]
    mode: ModeArg,
    /// Furthest a cut point may move in snap mode (seconds or Nticks).
    #[arg(long, default_value = "0.25", value_parser = parse_time)]
    max_shift: Time,
    /// Shortest segment split mode may create (seconds or Nticks).
    #[arg(long, default_value = "0.1", value_parser = parse_time)]
    min_segment: Time,
    /// Edit on the exact target times instead of rounding edits to the frame grid.
    #[arg(long)]
    no_frame_align: bool,
    /// Use every Nth beat (beats sources only).
    #[arg(long, default_value = "1")]
    every: u32,
    /// Use only downbeats (beats sources only).
    #[arg(long)]
    downbeats_only: bool,
    /// Analyze this clip's audio, including linked video audio.
    #[arg(long, conflicts_with = "analyze_track")]
    analyze_clip: Option<u64>,
    /// Analyze this track's audio mix.
    #[arg(long)]
    analyze_track: Option<u64>,
    /// Slowest tempo considered, in beats per minute.
    #[arg(long, default_value = "60")]
    min_bpm: f64,
    /// Fastest tempo considered, in beats per minute.
    #[arg(long, default_value = "200")]
    max_bpm: f64,
    /// Force this tempo instead of estimating it.
    #[arg(long)]
    bpm: Option<f64>,
    /// Beats per bar, used to pick downbeats.
    #[arg(long, default_value = "4")]
    beats_per_bar: u32,
    #[command(flatten)]
    save: SaveArgs,
}

pub(crate) fn run(args: &SyncCutsArgs) -> Result<()> {
    let mut bundle = load(&args.project)?;
    let detect = BeatDetectParams {
        clip: args.analyze_clip.map(ClipId),
        track: args.analyze_track.map(TrackId),
        min_bpm: args.min_bpm,
        max_bpm: args.max_bpm,
        bpm: args.bpm,
        beats_per_bar: args.beats_per_bar,
        ..BeatDetectParams::default()
    };
    let source = match args.source {
        SourceArg::Beats => SyncSource::Beats,
        SourceArg::Markers => SyncSource::Markers,
        SourceArg::Both => SyncSource::Both,
    };
    let detection = source
        .needs_beats()
        .then(|| analyze_beats(&bundle.project, &bundle.assets, &detect))
        .transpose()?;
    let params = SyncCutsParams {
        clips: args.clips.iter().map(|id| ClipId(*id)).collect(),
        source,
        mode: match args.mode {
            ModeArg::Snap => SyncMode::Snap,
            ModeArg::Split => SyncMode::Split,
        },
        max_shift: args.max_shift,
        min_segment: args.min_segment,
        frame_align: !args.no_frame_align,
        selection: BeatSelection {
            every: args.every,
            downbeats_only: args.downbeats_only,
        },
        detect,
    };
    // Snap edits may extend a clip past its source; probe the real media durations.
    let mut limits = SourceLimits::new();
    limits.probe_missing(&bundle.project, &bundle.assets);
    let result = apply_sync_cuts(
        &mut bundle.project,
        &mut History::default(),
        detection.as_ref(),
        &params,
        &limits,
    )?;
    save(&args.project, &args.save, &bundle)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "bpm": result.bpm,
            "shifted": result.shifted.iter().map(|s| json!({
                "track": s.track.0,
                "left_clip": s.left.map(|c| c.0),
                "right_clip": s.right.map(|c| c.0),
                "from": s.from.0,
                "from_seconds": seconds(s.from),
                "to": s.to.0,
                "to_seconds": seconds(s.to),
            })).collect::<Vec<_>>(),
            "splits": result.splits.iter().map(|t| json!({
                "time": t.0,
                "seconds": seconds(*t),
            })).collect::<Vec<_>>(),
            "unchanged": result.unchanged,
            "skipped": result.skipped,
        }))?
    );
    Ok(())
}
