//! Command lines for the external renderers. Arguments are built as a vector and
//! passed without a shell, so paths with spaces or quotes need no escaping.

use std::{ffi::OsString, path::Path};

use animathio_core::FrameRate;

/// Frames Blender renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlenderFrames {
    /// The scene's own frame range.
    Scene,
    /// An inclusive range.
    Range {
        /// First frame.
        start: i64,
        /// Last frame.
        end: i64,
    },
    /// One still frame.
    Single(i64),
}

/// One `blender -b` render.
#[derive(Clone, Debug)]
pub struct BlenderJob<'a> {
    /// `.blend` file to open; `None` starts from the factory scene.
    pub blend_file: Option<&'a Path>,
    /// Python script run after loading (builds or edits the scene).
    pub script: Option<&'a Path>,
    /// Empty directory the frames are written to.
    pub output_dir: &'a Path,
    /// Frames to render.
    pub frames: BlenderFrames,
    /// Render with a transparent film and RGBA PNGs.
    pub transparent: bool,
    /// Allow Python embedded in the `.blend` (drivers, startup scripts) to run.
    pub enable_autoexec: bool,
}

/// Python the bridge runs after the user's script: force PNG (RGBA when transparent)
/// and report the frame rate and resolution on a marker line.
fn blender_setup(transparent: bool) -> String {
    let alpha = if transparent {
        "s.render.film_transparent = True; s.render.image_settings.color_mode = 'RGBA'; "
    } else {
        ""
    };
    format!(
        "import bpy; s = bpy.context.scene; s.render.image_settings.file_format = 'PNG'; {alpha}\
         r = s.render; p = r.resolution_percentage / 100.0; \
         print('ANIMATHIO_BRIDGE fps=%d/%r size=%dx%d' % (r.fps, r.fps_base, \
         int(r.resolution_x * p), int(r.resolution_y * p)), flush=True)"
    )
}

/// Arguments for `blender` (order matters: Blender applies them left to right).
#[must_use]
pub fn blender_args(job: &BlenderJob<'_>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["-b".into()];
    if let Some(blend) = job.blend_file {
        args.push(blend.into());
    } else {
        args.push("--factory-startup".into());
    }
    args.push(if job.enable_autoexec {
        "--enable-autoexec".into()
    } else {
        "--disable-autoexec".into()
    });
    args.extend(["--python-exit-code".into(), "1".into()]);
    if let Some(script) = job.script {
        args.extend(["--python".into(), script.into()]);
    }
    args.extend([
        "--python-expr".into(),
        blender_setup(job.transparent).into(),
    ]);
    let mut output = job.output_dir.as_os_str().to_owned();
    output.push(std::path::MAIN_SEPARATOR_STR);
    output.push("frame_####");
    args.extend([
        "-o".into(),
        output,
        "-F".into(),
        "PNG".into(),
        "-x".into(),
        "1".into(),
    ]);
    match job.frames {
        BlenderFrames::Scene => args.push("-a".into()),
        BlenderFrames::Range { start, end } => args.extend([
            "-s".into(),
            start.to_string().into(),
            "-e".into(),
            end.to_string().into(),
            "-a".into(),
        ]),
        BlenderFrames::Single(frame) => args.extend(["-f".into(), frame.to_string().into()]),
    }
    args
}

/// Scene facts the setup code printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderScene {
    /// Scene frame rate (`fps / fps_base`).
    pub frame_rate: FrameRate,
    /// Output width in pixels.
    pub width: u32,
    /// Output height in pixels.
    pub height: u32,
}

/// Parse the `fps=<fps>/<fps_base> size=<w>x<h>` marker.
#[must_use]
pub fn parse_blender_marker(markers: &[String]) -> Option<BlenderScene> {
    let line = markers.iter().rev().find(|m| m.starts_with("fps="))?;
    let mut fps = None;
    let mut size = None;
    for field in line.split_whitespace() {
        if let Some(value) = field.strip_prefix("fps=") {
            let (num, base) = value.split_once('/')?;
            fps = Some((num.parse::<u32>().ok()?, base.parse::<f64>().ok()?));
        } else if let Some(value) = field.strip_prefix("size=") {
            let (w, h) = value.split_once('x')?;
            size = Some((w.parse().ok()?, h.parse().ok()?));
        }
    }
    let (fps, base) = fps?;
    let (width, height) = size?;
    Some(BlenderScene {
        frame_rate: blender_frame_rate(fps, base)?,
        width,
        height,
    })
}

/// Blender's `fps / fps_base` as a rational: exact for whole rates and the NTSC
/// `1.001` base, otherwise rounded to a millihertz.
#[must_use]
pub fn blender_frame_rate(fps: u32, base: f64) -> Option<FrameRate> {
    if !base.is_finite() || base <= 0.0 {
        return None;
    }
    if (base - 1.0).abs() < 1e-9 {
        return FrameRate::new(fps, 1).ok();
    }
    if (base - 1.001).abs() < 1e-6 {
        return FrameRate::new(fps.checked_mul(1000)?, 1001).ok();
    }
    let millihertz = (f64::from(fps) / base * 1000.0).round();
    if !(1.0..=f64::from(u32::MAX)).contains(&millihertz) {
        return None;
    }
    // Bounded by the range check above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let num = millihertz as u32;
    // `FrameRate::new` reduces the fraction.
    FrameRate::new(num, 1000).ok()
}

/// manim output formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManimFormat {
    /// Numbered PNG frames (imported as a sequence).
    Png,
    /// `QuickTime`; with `--transparent` this is `ProRes` 4444 with alpha.
    Mov,
    /// `WebM`; with `--transparent` this is VP9 with alpha.
    Webm,
}

impl ManimFormat {
    /// Parse `png`, `mov` or `webm`.
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "png" => Ok(Self::Png),
            "mov" => Ok(Self::Mov),
            "webm" => Ok(Self::Webm),
            other => Err(format!("format must be png, mov or webm, not {other:?}")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Mov => "mov",
            Self::Webm => "webm",
        }
    }
}

/// One `manim render` (Manim Community Edition).
#[derive(Clone, Debug)]
pub struct ManimJob<'a> {
    /// Scene script.
    pub script: &'a Path,
    /// Scene class name.
    pub scene: &'a str,
    /// Quality letter: `l`, `m`, `h`, `p` or `k`.
    pub quality: char,
    /// Output format.
    pub format: ManimFormat,
    /// Frame rate override.
    pub fps: Option<u32>,
    /// Empty directory used as `--media_dir`.
    pub output_dir: &'a Path,
}

/// Validate a manim quality letter.
pub fn manim_quality(text: &str) -> Result<char, String> {
    match text {
        "l" | "m" | "h" | "p" | "k" => Ok(text.chars().next().unwrap_or('m')),
        other => Err(format!("quality must be l, m, h, p or k, not {other:?}")),
    }
}

/// The frame rate a manim render uses: the override, else the quality preset's.
#[must_use]
pub fn manim_frame_rate(quality: char, fps: Option<u32>) -> u32 {
    fps.unwrap_or(match quality {
        'l' => 15,
        'm' => 30,
        _ => 60,
    })
}

/// Arguments for `manim`.
#[must_use]
pub fn manim_args(job: &ManimJob<'_>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "render".into(),
        "--transparent".into(),
        "--format".into(),
        job.format.as_str().into(),
        "-q".into(),
        job.quality.to_string().into(),
        "--media_dir".into(),
        job.output_dir.into(),
        "--progress_bar".into(),
        "none".into(),
    ];
    if let Some(fps) = job.fps {
        args.extend(["--fps".into(), fps.to_string().into()]);
    }
    args.extend([job.script.into(), job.scene.into()]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn blender_range_render_args() {
        let out = Path::new("/tmp/out dir");
        let args = strings(&blender_args(&BlenderJob {
            blend_file: Some(Path::new("/w/scene.blend")),
            script: Some(Path::new("/w/build.py")),
            output_dir: out,
            frames: BlenderFrames::Range { start: 1, end: 48 },
            transparent: true,
            enable_autoexec: false,
        }));
        assert_eq!(
            &args[..5],
            [
                "-b",
                "/w/scene.blend",
                "--disable-autoexec",
                "--python-exit-code",
                "1"
            ]
        );
        assert_eq!(&args[5..7], ["--python", "/w/build.py"]);
        assert_eq!(args[7], "--python-expr");
        assert!(args[8].contains("film_transparent = True"));
        assert!(args[8].contains("ANIMATHIO_BRIDGE fps="));
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            &args[9..],
            [
                "-o",
                &format!("/tmp/out dir{sep}frame_####"),
                "-F",
                "PNG",
                "-x",
                "1",
                "-s",
                "1",
                "-e",
                "48",
                "-a"
            ]
        );
    }

    #[test]
    fn blender_still_from_factory_scene() {
        let args = strings(&blender_args(&BlenderJob {
            blend_file: None,
            script: Some(Path::new("/w/build.py")),
            output_dir: Path::new("/o"),
            frames: BlenderFrames::Single(12),
            transparent: false,
            enable_autoexec: true,
        }));
        assert_eq!(&args[..3], ["-b", "--factory-startup", "--enable-autoexec"]);
        assert!(!args.iter().any(|a| a.contains("film_transparent")));
        assert_eq!(&args[args.len() - 2..], ["-f", "12"]);
    }

    #[test]
    fn blender_marker_parses_rates() {
        let scene = parse_blender_marker(&["fps=30/1.0 size=1920x1080".to_owned()]).unwrap();
        assert_eq!(scene.frame_rate, FrameRate::new(30, 1).unwrap());
        assert_eq!((scene.width, scene.height), (1920, 1080));
        let ntsc = parse_blender_marker(&["fps=30/1.001 size=640x360".to_owned()]).unwrap();
        assert_eq!(ntsc.frame_rate, FrameRate::new(30000, 1001).unwrap());
        assert_eq!(
            blender_frame_rate(25, 2.0).unwrap(),
            FrameRate::new(25, 2).unwrap()
        );
        assert!(parse_blender_marker(&["fps=x size=1x1".to_owned()]).is_none());
        assert!(blender_frame_rate(24, 0.0).is_none());
    }

    #[test]
    fn manim_args_and_rates() {
        let args = strings(&manim_args(&ManimJob {
            script: Path::new("/w/scene.py"),
            scene: "Demo",
            quality: 'l',
            format: ManimFormat::Png,
            fps: Some(24),
            output_dir: Path::new("/o"),
        }));
        assert_eq!(
            args,
            [
                "render",
                "--transparent",
                "--format",
                "png",
                "-q",
                "l",
                "--media_dir",
                "/o",
                "--progress_bar",
                "none",
                "--fps",
                "24",
                "/w/scene.py",
                "Demo"
            ]
        );
        assert_eq!(manim_frame_rate('l', None), 15);
        assert_eq!(manim_frame_rate('m', None), 30);
        assert_eq!(manim_frame_rate('k', None), 60);
        assert_eq!(manim_frame_rate('h', Some(24)), 24);
        assert!(manim_quality("x").is_err());
        assert!(ManimFormat::parse("gif").is_err());
    }
}
