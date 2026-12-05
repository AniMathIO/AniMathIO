//! Find what a renderer wrote: a numbered PNG sequence, a single image or a video.
//!
//! Renderers name their output differently (Blender `frame_0001.png`, manim
//! `images/<module>/<Scene>0000.png`, manim movies under `videos/<module>/<quality>/`),
//! so the bridge scans the run's own empty output directory instead of predicting paths.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;

/// Directory levels below the output root that are scanned.
const MAX_DEPTH: usize = 8;
/// Directory entries visited before the scan gives up.
const MAX_ENTRIES: usize = 200_000;
/// Video containers the editor imports with alpha (`ProRes` 4444 `.mov`, VP9 `.webm`) or without.
const VIDEO_EXTENSIONS: [&str; 4] = ["mov", "webm", "mp4", "mkv"];
/// manim keeps per-animation pieces here; they are never the final output.
const PARTIAL_DIR: &str = "partial_movie_files";

/// A contiguous numbered PNG sequence in one directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PngSequence {
    /// Directory holding the frames.
    pub directory: PathBuf,
    /// `add_media_sequence` pattern, e.g. `frame_%04d.png` or `Scene%d.png`.
    pub pattern: String,
    /// First frame number.
    pub start_number: u64,
    /// Number of frames.
    pub frames: u64,
    /// Path of the first frame.
    pub first_frame: PathBuf,
    /// Path of the last frame.
    pub last_frame: PathBuf,
}

/// What a render produced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RenderOutput {
    /// Two or more numbered PNG frames.
    Sequence(PngSequence),
    /// One image (a single-frame render).
    Image {
        /// The image file.
        path: PathBuf,
    },
    /// One video file.
    Video {
        /// The video file.
        path: PathBuf,
    },
}

impl RenderOutput {
    /// The file to show with `view_frame`, when there is one.
    #[must_use]
    pub fn preview_frame(&self) -> Option<&Path> {
        match self {
            Self::Sequence(sequence) => Some(&sequence.first_frame),
            Self::Image { path } => Some(path),
            Self::Video { .. } => None,
        }
    }
}

/// Find the render output under `root`: the longest numbered PNG sequence, else a
/// single PNG, else exactly one video file.
pub fn find_output(root: &Path) -> Result<RenderOutput, String> {
    let files = list_files(root)?;
    let mut groups: BTreeMap<(PathBuf, String, String), Vec<(String, PathBuf)>> = BTreeMap::new();
    let mut loose_pngs = Vec::new();
    let mut videos = Vec::new();
    for path in files {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((stem, ext)) = name.rsplit_once('.') else {
            continue;
        };
        if ext.eq_ignore_ascii_case("png") {
            match split_number(stem) {
                Some((prefix, digits)) if usable_prefix(prefix) => {
                    let dir = path.parent().unwrap_or(root).to_path_buf();
                    groups
                        .entry((dir, prefix.to_owned(), ext.to_owned()))
                        .or_default()
                        .push((digits.to_owned(), path.clone()));
                }
                _ => loose_pngs.push(path.clone()),
            }
        } else if VIDEO_EXTENSIONS.iter().any(|v| ext.eq_ignore_ascii_case(v))
            && !path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new(PARTIAL_DIR))
        {
            videos.push(path.clone());
        }
    }

    // The largest group wins; ties go to the first key (BTreeMap order), so the choice is stable.
    let best = groups
        .into_iter()
        .fold(None::<(_, Vec<_>)>, |best, (key, frames)| match best {
            Some((_, ref kept)) if kept.len() >= frames.len() => best,
            _ => Some((key, frames)),
        });
    if let Some(((directory, prefix, ext), mut frames)) = best {
        if frames.len() == 1 {
            let (_, path) = frames.remove(0);
            return Ok(RenderOutput::Image { path });
        }
        return sequence(directory, &prefix, &ext, frames).map(RenderOutput::Sequence);
    }
    if let [path] = loose_pngs.as_slice() {
        return Ok(RenderOutput::Image { path: path.clone() });
    }
    match videos.as_slice() {
        [path] => Ok(RenderOutput::Video { path: path.clone() }),
        [] if loose_pngs.is_empty() => Err(format!(
            "the renderer wrote no PNG frames or video under {}",
            root.display()
        )),
        [] => Err(format!(
            "found {} unnumbered PNG files under {} and no numbered sequence",
            loose_pngs.len(),
            root.display()
        )),
        many => Err(format!(
            "found {} video files under {}; render one scene per call",
            many.len(),
            root.display()
        )),
    }
}

/// Build the sequence from one group, checking the numbering is contiguous and the
/// padding is consistent (fixed-width zero padding, or no padding at all).
fn sequence(
    directory: PathBuf,
    prefix: &str,
    ext: &str,
    mut frames: Vec<(String, PathBuf)>,
) -> Result<PngSequence, String> {
    let width = frames[0].0.len();
    let fixed = frames.iter().all(|(digits, _)| digits.len() == width);
    let padded = frames
        .iter()
        .any(|(digits, _)| digits.len() > 1 && digits.starts_with('0'));
    let pattern = if fixed {
        format!("{prefix}%0{width}d.{ext}")
    } else if !padded {
        format!("{prefix}%d.{ext}")
    } else {
        return Err(format!(
            "frames {prefix}*.{ext} in {} mix zero-padded and unpadded numbers",
            directory.display()
        ));
    };
    let mut numbered = Vec::with_capacity(frames.len());
    for (digits, path) in frames.drain(..) {
        let number: u64 = digits
            .parse()
            .map_err(|_| format!("frame number {digits:?} is out of range"))?;
        numbered.push((number, path));
    }
    numbered.sort_by_key(|(number, _)| *number);
    for pair in numbered.windows(2) {
        if pair[1].0 != pair[0].0 + 1 {
            return Err(format!(
                "frame numbering in {} has a gap after {} (next is {})",
                directory.display(),
                pair[0].0,
                pair[1].0
            ));
        }
    }
    let (start_number, first_frame) = numbered[0].clone();
    let last_frame = numbered[numbered.len() - 1].1.clone();
    Ok(PngSequence {
        directory,
        pattern,
        start_number,
        frames: numbered.len() as u64,
        first_frame,
        last_frame,
    })
}

/// Split `frame_0012` into (`frame_`, `0012`): the trailing ASCII digits (at most 18).
fn split_number(stem: &str) -> Option<(&str, &str)> {
    let digits = stem.bytes().rev().take_while(u8::is_ascii_digit).count();
    (1..=18)
        .contains(&digits)
        .then(|| stem.split_at(stem.len() - digits))
}

/// Prefixes the `add_media_sequence` pattern parser takes literally.
fn usable_prefix(prefix: &str) -> bool {
    !prefix.contains(['%', '#']) && !prefix.contains("..")
}

/// Every regular file under `root`, depth-first, without following symlinks.
fn list_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            visited += 1;
            if visited > MAX_ENTRIES {
                return Err(format!(
                    "{} holds more than {MAX_ENTRIES} entries",
                    root.display()
                ));
            }
            let file_type = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", entry.path().display()))?;
            if file_type.is_dir() && depth < MAX_DEPTH {
                stack.push((entry.path(), depth + 1));
            } else if file_type.is_file() {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(dir: &Path, name: &str) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"x").unwrap();
    }

    #[test]
    fn finds_blender_style_sequence() {
        let dir = tempfile::tempdir().unwrap();
        for n in 1..=3 {
            touch(dir.path(), &format!("frame_{n:04}.png"));
        }
        let RenderOutput::Sequence(seq) = find_output(dir.path()).unwrap() else {
            panic!("expected a sequence");
        };
        assert_eq!(seq.pattern, "frame_%04d.png");
        assert_eq!(seq.start_number, 1);
        assert_eq!(seq.frames, 3);
        assert_eq!(seq.directory, dir.path());
        assert!(seq.last_frame.ends_with("frame_0003.png"));
    }

    #[test]
    fn finds_manim_style_sequence_in_subdirectory() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..12 {
            touch(dir.path(), &format!("images/scene/Demo{n:04}.png"));
        }
        // A stray still from another scene must not win.
        touch(dir.path(), "images/scene/Other0000.png");
        let RenderOutput::Sequence(seq) = find_output(dir.path()).unwrap() else {
            panic!("expected a sequence");
        };
        assert_eq!(seq.pattern, "Demo%04d.png");
        assert_eq!(seq.start_number, 0);
        assert_eq!(seq.frames, 12);
        assert_eq!(seq.directory, dir.path().join("images/scene"));
    }

    #[test]
    fn unpadded_numbers_use_plain_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        for n in 8..=11 {
            touch(dir.path(), &format!("f{n}.png"));
        }
        let RenderOutput::Sequence(seq) = find_output(dir.path()).unwrap() else {
            panic!("expected a sequence");
        };
        assert_eq!(seq.pattern, "f%d.png");
        assert_eq!(seq.start_number, 8);
        assert_eq!(seq.frames, 4);
    }

    #[test]
    fn rejects_numbering_gaps() {
        let dir = tempfile::tempdir().unwrap();
        for n in [1, 2, 4] {
            touch(dir.path(), &format!("frame_{n:04}.png"));
        }
        let error = find_output(dir.path()).unwrap_err();
        assert!(error.contains("gap after 2"), "{error}");
    }

    #[test]
    fn single_frame_is_an_image() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "frame_0007.png");
        assert_eq!(
            find_output(dir.path()).unwrap(),
            RenderOutput::Image {
                path: dir.path().join("frame_0007.png")
            }
        );
    }

    #[test]
    fn finds_one_video_and_skips_partial_movies() {
        let dir = tempfile::tempdir().unwrap();
        touch(
            dir.path(),
            "videos/scene/480p15/partial_movie_files/Demo/a.mov",
        );
        touch(dir.path(), "videos/scene/480p15/Demo.mov");
        assert_eq!(
            find_output(dir.path()).unwrap(),
            RenderOutput::Video {
                path: dir.path().join("videos/scene/480p15/Demo.mov")
            }
        );
        touch(dir.path(), "videos/scene/480p15/Other.webm");
        assert!(
            find_output(dir.path())
                .unwrap_err()
                .contains("2 video files")
        );
    }

    #[test]
    fn empty_output_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "log.txt");
        assert!(
            find_output(dir.path())
                .unwrap_err()
                .contains("no PNG frames")
        );
    }
}
