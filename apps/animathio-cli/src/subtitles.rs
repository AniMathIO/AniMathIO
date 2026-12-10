//! CLI subtitle import, export and restyling.
use super::{
    Result, load,
    markers::{SaveArgs, save},
    parse_time,
};
use animathio_control::{
    CaptionPosition, CaptionStyleParams, SubtitleExportParams, SubtitleImportParams,
    SubtitleStyleParams, apply_caption_style, caption_styles, export_subtitles, import_subtitles,
    parse_caption_color,
};
use animathio_core::{History, Time, TrackId};
use clap::{Args, Subcommand};
use serde_json::json;
use std::path::PathBuf;

#[derive(Args)]
pub(crate) struct SubtitlesArgs {
    /// Input project archive or project.json.
    project: PathBuf,
    #[command(subcommand)]
    action: SubtitlesAction,
}

#[derive(Subcommand)]
enum SubtitlesAction {
    /// Add an SRT/WebVTT file as caption clips, saving atomically to the input unless
    /// --output is given.
    Import {
        /// `.srt` or `.vtt` file to read.
        input: PathBuf,
        /// Shift every cue by this many seconds; may be negative (e.g. `-0.5`).
        #[arg(long, value_parser = parse_offset, allow_negative_numbers = true)]
        offset: Option<Time>,
        #[command(flatten)]
        look: CaptionLook,
        #[command(flatten)]
        save: SaveArgs,
    },
    /// Write a subtitle track as SRT or `WebVTT`, to stdout or --output.
    Export {
        /// `srt` (default) or `vtt`; a `.vtt`/`.srt` --output extension also selects it.
        #[arg(long, default_value = "srt")]
        format: String,
        /// Numeric id of the track holding the text clips; defaults to the first
        /// `Subtitles*` track.
        #[arg(long)]
        track: Option<u64>,
        /// Write here instead of printing.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Replace an existing output file.
        #[arg(long)]
        overwrite: bool,
    },
    /// Restyle the caption clips of one or every `Subtitles*` track, as one undo step.
    Style {
        /// Numeric id of the track to restyle; defaults to every `Subtitles*` track
        /// with captions.
        #[arg(long)]
        track: Option<u64>,
        #[command(flatten)]
        look: CaptionLook,
        #[command(flatten)]
        save: SaveArgs,
    },
}

/// Caption look flags shared by `import` and `style`, matching `transcribe`.
#[derive(Args)]
struct CaptionLook {
    /// Caption style: `classic`, `word-highlight`, `karaoke`, `pop`, `one-word` or
    /// `bold-outline`.
    #[arg(long, default_value = "classic")]
    style: String,
    /// Caption placement: `top`, `middle` or `bottom` (style default when omitted).
    #[arg(long)]
    position: Option<String>,
    /// Accent color of the active word, `#RRGGBB[AA]`.
    #[arg(long)]
    accent: Option<String>,
    /// Words per line for the caption style (0 fits the box width).
    #[arg(long)]
    max_words: Option<u32>,
}

impl CaptionLook {
    fn params(&self) -> Result<CaptionStyleParams> {
        if !caption_styles().iter().any(|s| s.id == self.style) {
            return Err(format!(
                "unknown caption style `{}` (one of: {})",
                self.style,
                caption_styles()
                    .iter()
                    .map(|s| s.id)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .into());
        }
        Ok(CaptionStyleParams {
            style: self.style.clone(),
            position: self
                .position
                .as_deref()
                .map(CaptionPosition::parse)
                .transpose()?,
            accent: self
                .accent
                .as_deref()
                .map(parse_caption_color)
                .transpose()?,
            max_words: self.max_words,
            ..CaptionStyleParams::default()
        })
    }
}

/// Signed variant of the shared time parser: `-0.5` shifts cues half a second earlier.
fn parse_offset(value: &str) -> std::result::Result<Time, String> {
    let (sign, rest) = match value.strip_prefix('-') {
        Some(rest) => (-1_i64, rest),
        None => (1, value),
    };
    let magnitude = parse_time(rest)?;
    Ok(Time(sign * magnitude.0))
}

pub(crate) fn run(args: SubtitlesArgs) -> Result<()> {
    match args.action {
        SubtitlesAction::Import {
            input,
            offset,
            look,
            save: save_args,
        } => {
            let mut bundle = load(&args.project)?;
            let result = import_subtitles(
                &mut bundle.project,
                &mut History::default(),
                &SubtitleImportParams {
                    path: input,
                    offset: offset.unwrap_or(Time(0)),
                    style: look.params()?,
                },
            )?;
            save(&args.project, &save_args, &bundle)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "track": result.added.as_ref().map(|a| a.track_id.0),
                    "background_track": result.added.as_ref().and_then(|a| a.background_track_id).map(|id| id.0),
                    "first_clip": result.added.as_ref().map(|a| a.first_clip.0),
                    "cues": result.cues.len(),
                }))?
            );
        }
        SubtitlesAction::Export {
            format,
            track,
            output,
            overwrite,
        } => {
            let bundle = load(&args.project)?;
            let result = export_subtitles(
                &bundle.project,
                &SubtitleExportParams {
                    format,
                    output,
                    track: track.map(TrackId),
                    overwrite,
                },
            )?;
            if let Some(text) = result.text {
                print!("{text}");
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "format": result.format,
                        "track": result.track.0,
                        "cues": result.cues,
                        "path": result.path,
                    }))?
                );
            }
        }
        SubtitlesAction::Style {
            track,
            look,
            save: save_args,
        } => {
            let mut bundle = load(&args.project)?;
            let result = apply_caption_style(
                &mut bundle.project,
                &mut History::default(),
                &SubtitleStyleParams {
                    track: track.map(TrackId),
                    style: look.params()?,
                },
            )?;
            save(&args.project, &save_args, &bundle)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "style": result.style,
                    "captions": result.captions,
                }))?
            );
        }
    }
    Ok(())
}
