//! Atomic media and PNG image-sequence placement from bounded reads and one probe.
use crate::{
    AssetInfo, ControlError, MediaAddSequenceParams, media_type_of, read_bounded,
    validate_existing_file,
};
use animathio_core::{
    Asset, AssetId, Clip, ClipId, ClipKind, Command, ParamValue, Project, TICKS_PER_SECOND, Time,
    TimeRange, Track, TrackId,
};
use animathio_media::MediaBackend;
use std::{
    ffi::OsStr,
    io::ErrorKind,
    path::{Component, Path},
    sync::Arc,
};

const MAX_SOURCE_METADATA_BYTES: usize = 4096;
const SEQUENCE_MEDIA_TYPE: &str = "video/x-animathio-sequence";

/// Probe video and audio once. A video must probe (its audio companion depends on
/// it); an audio file the prober cannot read keeps the default length.
fn probe(
    kind: &ClipKind,
    name: &str,
    bytes: &[u8],
) -> Result<Option<animathio_media::MediaInfo>, ControlError> {
    let probe = || {
        animathio_media::FilmCraftBackend::new()
            .probe_bytes(name, Arc::from(bytes))
            .map_err(|e| ControlError::Other(e.to_string()))
    };
    Ok(match kind {
        ClipKind::Video(_) => Some(probe()?),
        ClipKind::Audio(_) => probe().ok(),
        _ => None,
    })
}

fn validate_metadata_value(field: &str, value: &str) -> Result<(), ControlError> {
    if value.trim().is_empty() || value.contains('\0') || value.len() > MAX_SOURCE_METADATA_BYTES {
        return Err(ControlError::Other(format!(
            "invalid {field}: must be non-empty, <= {MAX_SOURCE_METADATA_BYTES} bytes and contain no NUL"
        )));
    }
    Ok(())
}

fn apply_source_metadata(
    clip: &mut Clip,
    source_script: Option<&str>,
    source_hash: Option<&str>,
) -> Result<(), ControlError> {
    if let Some(script) = source_script {
        validate_metadata_value("source_script", script)?;
        clip.params.insert(
            "source_script".into(),
            ParamValue::String(script.to_owned()),
        );
    }
    if let Some(hash) = source_hash {
        validate_metadata_value("source_hash", hash)?;
        clip.params
            .insert("source_hash".into(), ParamValue::String(hash.to_owned()));
    }
    Ok(())
}

fn next_id_base(project: &Project) -> Result<u64, ControlError> {
    project
        .tracks()
        .iter()
        .flat_map(|t| std::iter::once(t.id().0).chain(t.clips().keys().map(|id| id.0)))
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .filter(|id| *id <= u64::MAX - 3)
        .ok_or_else(|| ControlError::Other("id space exhausted".into()))
}

#[allow(clippy::type_complexity)]
/// Prepare an import without mutating the project or retaining asset bytes.
pub fn prepare_media_import(
    project: &Project,
    path: &Path,
) -> Result<(AssetId, Vec<u8>, Command, serde_json::Value), ControlError> {
    prepare_media_import_with_source(project, path, None, None)
}

#[allow(clippy::type_complexity)]
/// Prepare an import with optional source script provenance metadata (`source_script`, `source_hash`).
pub fn prepare_media_import_with_source(
    project: &Project,
    path: &Path,
    source_script: Option<&str>,
    source_hash: Option<&str>,
) -> Result<(AssetId, Vec<u8>, Command, serde_json::Value), ControlError> {
    let canonical = validate_existing_file(path)?;
    let bytes = read_bounded(&canonical, animathio_format::Limits::default().asset_bytes)?;
    let name = canonical
        .file_name()
        .ok_or_else(|| ControlError::Other("media path has no filename".into()))?
        .to_string_lossy()
        .into_owned();
    let info = AssetInfo {
        id: AssetId::of(&bytes),
        media_type: media_type_of(&name).to_owned(),
        name,
    };
    let asset_id = info.id.clone();
    let kind = match info.media_type.as_str() {
        t if t.starts_with("image/") => ClipKind::Image(info.id.clone()),
        t if t.starts_with("video/") => ClipKind::Video(info.id.clone()),
        t if t.starts_with("audio/") => ClipKind::Audio(info.id.clone()),
        _ => return Err(ControlError::Other("unsupported media type".into())),
    };
    let base = next_id_base(project)?;
    let track_id = TrackId(base);
    let clip_id = ClipId(base + 1);
    // Video and audio are probed once: the clip takes the media's own length.
    let probed = probe(&kind, &info.name, &bytes)?;
    let length = match &probed {
        Some(media) if media.duration.0 > 0 => media.duration,
        _ if project.duration().0 > 0 => project.duration(),
        _ => Time(TICKS_PER_SECOND * 3),
    };
    let mut clip = Clip::new(
        clip_id,
        kind,
        TimeRange::new(Time(0), length).map_err(|e| ControlError::Other(e.to_string()))?,
    );
    if matches!(clip.kind, ClipKind::Audio(_)) {
        clip.params.insert("gain".into(), 1.0.into());
        clip.params.insert("muted".into(), 0.0.into());
    }
    apply_source_metadata(&mut clip, source_script, source_hash)?;
    let mut commands = Vec::new();
    // Placing a file that is already in the project reuses its asset.
    if !project.assets().contains_key(&info.id) {
        commands.push(Command::AddAsset {
            id: info.id.clone(),
            asset: Asset {
                name: info.name.clone(),
                media_type: info.media_type.clone(),
            },
        });
    }
    commands.extend([
        Command::AddTrack {
            track: Track::new(track_id, info.name.clone()),
            index: project.tracks().len(),
        },
        Command::AddClip {
            track: track_id,
            clip: clip.clone(),
        },
    ]);
    if matches!(clip.kind, ClipKind::Video(_))
        && probed.as_ref().is_some_and(|media| !media.audio.is_empty())
    {
        let audio_track = TrackId(base + 2);
        let mut audio = Clip::new(ClipId(base + 3), ClipKind::Audio(info.id), clip.range);
        audio.link_group = Some(clip_id);
        audio.params.insert("gain".into(), 1.0.into());
        audio.params.insert("muted".into(), 0.0.into());
        commands.extend([
            Command::SetClipLink {
                id: clip_id,
                group: Some(clip_id),
            },
            Command::AddTrack {
                track: Track::new(audio_track, "Audio"),
                index: project.tracks().len() + 1,
            },
            Command::AddClip {
                track: audio_track,
                clip: audio,
            },
        ]);
    }
    Ok((
        asset_id,
        bytes,
        Command::Batch { commands },
        serde_json::json!({"track_id": track_id.0, "clip_id": clip_id.0}),
    ))
}

#[derive(Debug)]
struct SequencePattern {
    prefix: String,
    width: usize,
    suffix: String,
    inferred_start: Option<u64>,
}

impl SequencePattern {
    fn parse(pattern: &str) -> Result<Self, ControlError> {
        if pattern.is_empty()
            || pattern.len() > 255
            || pattern.contains('\0')
            || pattern.contains('/')
            || pattern.contains('\\')
            || pattern.contains("..")
        {
            return Err(ControlError::InvalidPath(format!(
                "sequence pattern must be a plain PNG filename pattern: {pattern:?}"
            )));
        }
        let mut components = Path::new(pattern).components();
        if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
            return Err(ControlError::InvalidPath(format!(
                "sequence pattern must be a single filename: {pattern:?}"
            )));
        }
        if pattern.len() <= 4 || !pattern[pattern.len() - 4..].eq_ignore_ascii_case(".png") {
            return Err(ControlError::InvalidPath(format!(
                "sequence pattern must end with .png: {pattern:?}"
            )));
        }
        let stem = &pattern[..pattern.len() - 4];
        let ext = &pattern[pattern.len() - 4..];

        if let Some(pct) = stem.find('%') {
            if stem[pct + 1..].contains('%') {
                return Err(ControlError::InvalidPath(
                    "sequence pattern may contain only one %d placeholder".into(),
                ));
            }
            let after = &stem[pct + 1..];
            let Some(d_pos) = after.find('d') else {
                return Err(ControlError::InvalidPath(
                    "sequence pattern % placeholder must be %d or %0Nd".into(),
                ));
            };
            let spec = &after[..d_pos];
            let digits = spec.strip_prefix('0').unwrap_or(spec);
            let width = if digits.is_empty() {
                0
            } else {
                let w: usize = digits.parse().map_err(|_| {
                    ControlError::InvalidPath("invalid width in % placeholder".into())
                })?;
                if !(1..=18).contains(&w) {
                    return Err(ControlError::InvalidPath(
                        "sequence pattern digit width must be 1..=18".into(),
                    ));
                }
                w
            };
            return Ok(Self {
                prefix: stem[..pct].to_owned(),
                width,
                suffix: format!("{}{ext}", &after[d_pos + 1..]),
                inferred_start: None,
            });
        }

        if let Some(hash_start) = stem.find('#') {
            let run = stem[hash_start..]
                .bytes()
                .take_while(|&b| b == b'#')
                .count();
            if stem[hash_start + run..].contains('#') || !(1..=18).contains(&run) {
                return Err(ControlError::InvalidPath(
                    "sequence pattern # placeholder must be one contiguous run of 1..=18 '#'s"
                        .into(),
                ));
            }
            return Ok(Self {
                prefix: stem[..hash_start].to_owned(),
                width: run,
                suffix: format!("{}{ext}", &stem[hash_start + run..]),
                inferred_start: None,
            });
        }

        let Some(end_minus_one) = stem.rfind(|c: char| c.is_ascii_digit()) else {
            return Err(ControlError::InvalidPath(
                "sequence pattern must contain %0Nd, ###, or frame digits".into(),
            ));
        };
        let end = end_minus_one + 1;
        let start = stem[..end]
            .trim_end_matches(|c: char| c.is_ascii_digit())
            .len();
        let digits = &stem[start..end];
        if digits.len() > 18 {
            return Err(ControlError::InvalidPath(
                "sequence pattern digit run exceeds 18 digits".into(),
            ));
        }
        let number = digits
            .parse::<u64>()
            .map_err(|_| ControlError::InvalidPath("invalid frame number in pattern".into()))?;
        Ok(Self {
            prefix: stem[..start].to_owned(),
            width: digits.len(),
            suffix: format!("{}{ext}", &stem[end..]),
            inferred_start: Some(number),
        })
    }

    fn format(&self, number: u64) -> Result<String, ControlError> {
        let name = if self.width == 0 {
            format!("{}{number}{}", self.prefix, self.suffix)
        } else {
            format!(
                "{}{number:0width$}{}",
                self.prefix,
                self.suffix,
                width = self.width
            )
        };
        if Path::new(&name).file_name() != Some(OsStr::new(&name)) {
            return Err(ControlError::InvalidPath(
                "formatted sequence frame is not a plain filename".into(),
            ));
        }
        Ok(name)
    }
}

fn validate_sequence_dir(directory: &Path) -> Result<std::path::PathBuf, ControlError> {
    let canonical = directory
        .canonicalize()
        .map_err(|e| ControlError::InvalidPath(format!("{}: {e}", directory.display())))?;
    if !canonical.is_dir() {
        return Err(ControlError::InvalidPath(format!(
            "not a directory: {}",
            directory.display()
        )));
    }
    Ok(canonical)
}

fn frame_inside_dir(
    dir: &Path,
    filename: &str,
) -> Result<Option<std::path::PathBuf>, ControlError> {
    let candidate = dir.join(filename);
    match std::fs::symlink_metadata(&candidate) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ControlError::Io(e)),
        Ok(_) => {}
    }
    let canonical = candidate
        .canonicalize()
        .map_err(|e| ControlError::InvalidPath(format!("{}: {e}", candidate.display())))?;
    if canonical.parent() != Some(dir) || !canonical.is_file() {
        return Err(ControlError::InvalidPath(format!(
            "sequence frame resolves outside chosen directory {}: {}",
            dir.display(),
            candidate.display()
        )));
    }
    Ok(Some(canonical))
}

fn resolve_start_number(
    dir: &Path,
    parsed: &SequencePattern,
    explicit: Option<u64>,
) -> Result<u64, ControlError> {
    if let Some(n) = explicit {
        return Ok(n);
    }
    if let Some(n) = parsed.inferred_start {
        return Ok(n);
    }
    Ok(u64::from(
        frame_inside_dir(dir, &parsed.format(0)?)?.is_none(),
    ))
}

fn read_sequence_frames(
    dir: &Path,
    parsed: &SequencePattern,
    start: u64,
    pattern: &str,
) -> Result<Vec<Vec<u8>>, ControlError> {
    let mut remaining_bytes = animathio_media::limits::MAX_SEQUENCE_BYTES;
    let mut raw_frames: Vec<Vec<u8>> = Vec::new();
    for offset in 0_u64.. {
        let number = start
            .checked_add(offset)
            .ok_or_else(|| ControlError::Other("sequence frame number overflow".into()))?;
        let filename = parsed.format(number)?;
        let Some(canonical) = frame_inside_dir(dir, &filename)? else {
            break;
        };
        if raw_frames.len() >= animathio_media::limits::MAX_SEQUENCE_FRAMES {
            return Err(ControlError::Other(format!(
                "sequence exceeds maximum of {} frames",
                animathio_media::limits::MAX_SEQUENCE_FRAMES
            )));
        }
        let max_read = remaining_bytes.min(animathio_media::limits::MAX_SEQUENCE_FRAME_BYTES);
        let bytes = read_bounded(&canonical, max_read as u64)?;
        remaining_bytes = remaining_bytes
            .checked_sub(bytes.len())
            .ok_or_else(|| ControlError::Other("PNG sequence exceeds maximum size".into()))?;
        raw_frames.push(bytes);
    }

    if raw_frames.is_empty() {
        return Err(ControlError::InvalidPath(format!(
            "no PNG frames found in {} matching {:?} starting at {start}",
            dir.display(),
            pattern
        )));
    }
    Ok(raw_frames)
}

#[allow(clippy::type_complexity)]
/// Import a bounded numbered PNG sequence from one directory as a single [`ClipKind::Video`]
/// backed by [`animathio_media::MediaKind::Sequence`].
pub fn prepare_sequence_import(
    project: &Project,
    params: &MediaAddSequenceParams,
) -> Result<(AssetId, Vec<u8>, Command, serde_json::Value), ControlError> {
    let dir = validate_sequence_dir(&params.directory)?;
    let parsed = SequencePattern::parse(&params.pattern)?;
    let start = resolve_start_number(&dir, &parsed, params.start_number)?;
    let raw_frames = read_sequence_frames(&dir, &parsed, start, &params.pattern)?;

    let frame_rate = params.frame_rate.unwrap_or_else(|| project.frame_rate());
    let frame_slices: Vec<&[u8]> = raw_frames.iter().map(Vec::as_slice).collect();
    let seq_bytes = animathio_media::encode_png_sequence(&frame_slices, frame_rate)
        .map_err(|e| ControlError::Other(e.to_string()))?;
    let asset_id = AssetId::of(&seq_bytes);
    let asset_name = params.pattern.clone();
    let probed = animathio_media::FilmCraftBackend::new()
        .probe_bytes(&asset_name, Arc::from(seq_bytes.as_slice()))
        .map_err(|e| ControlError::Other(e.to_string()))?;
    if probed.kind != animathio_media::MediaKind::Sequence {
        return Err(ControlError::Other("probed asset is not a sequence".into()));
    }
    let has_alpha = probed.video.as_ref().is_some_and(|v| v.has_alpha);
    let length = probed.duration;

    let base = next_id_base(project)?;
    let track_id = TrackId(base);
    let clip_id = ClipId(base + 1);
    let mut clip = Clip::new(
        clip_id,
        ClipKind::Video(asset_id.clone()),
        TimeRange::new(Time(0), length).map_err(|e| ControlError::Other(e.to_string()))?,
    );
    apply_source_metadata(
        &mut clip,
        params.source_script.as_deref(),
        params.source_hash.as_deref(),
    )?;

    let mut commands = Vec::new();
    if !project.assets().contains_key(&asset_id) {
        commands.push(Command::AddAsset {
            id: asset_id.clone(),
            asset: Asset {
                name: asset_name.clone(),
                media_type: SEQUENCE_MEDIA_TYPE.to_owned(),
            },
        });
    }
    commands.extend([
        Command::AddTrack {
            track: Track::new(track_id, asset_name),
            index: project.tracks().len(),
        },
        Command::AddClip {
            track: track_id,
            clip,
        },
    ]);

    Ok((
        asset_id.clone(),
        seq_bytes,
        Command::Batch { commands },
        serde_json::json!({
            "track_id": track_id.0,
            "clip_id": clip_id.0,
            "asset_id": asset_id.as_str(),
            "frames": raw_frames.len(),
            "duration": length.0,
            "has_alpha": has_alpha,
            "frame_rate": frame_rate,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use crate::{Call, ControlHandler, HeadlessHandler, MediaAddSequenceParams};
    use animathio_core::{ClipId, FrameRate, ParamValue};
    use animathio_media::{MediaBackend, MediaKind};

    fn write_png(path: &std::path::Path, rgba: [u8; 4]) {
        image::RgbaImage::from_pixel(4, 4, image::Rgba(rgba))
            .save(path)
            .unwrap();
    }

    #[test]
    fn video_import_uses_verified_bytes_and_is_one_undo_step() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../media/tests/fixtures/sample.mp4");
        let bytes = std::fs::read(&path).unwrap();
        let mut handler = HeadlessHandler::new();
        handler
            .handle(Call::MediaAdd {
                path,
                source_script: None,
                source_hash: None,
            })
            .unwrap();
        assert_eq!(
            handler.assets().get(&animathio_core::AssetId::of(&bytes)),
            Some(&bytes)
        );
        assert_ne!(handler.project().tracks(), []);
        assert!(handler.history_undo().unwrap());
        assert_eq!(handler.project().tracks(), []);
        assert!(!handler.history_undo().unwrap());
    }

    #[test]
    fn placing_the_same_file_twice_reuses_its_asset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]))
            .save(&path)
            .unwrap();
        let mut handler = HeadlessHandler::new();
        handler
            .handle(Call::MediaAdd {
                path: path.clone(),
                source_script: None,
                source_hash: None,
            })
            .unwrap();
        let once = handler.project().clone();
        let assets = handler.assets().clone();
        handler
            .handle(Call::MediaAdd {
                path,
                source_script: None,
                source_hash: None,
            })
            .unwrap();
        assert_eq!(handler.project().assets().len(), 1);
        assert_eq!(handler.project().tracks().len(), 2);
        assert_eq!(handler.assets(), &assets);
        // Undoing the second placement keeps the first one and its asset.
        assert!(handler.history_undo().unwrap());
        assert_eq!(handler.project(), &once);
    }

    #[test]
    fn video_clip_takes_the_probed_media_length() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../media/tests/fixtures/sample.mp4");
        let bytes = std::fs::read(&path).unwrap();
        let expected = {
            animathio_media::FilmCraftBackend::new()
                .probe_bytes("sample.mp4", bytes.into())
                .unwrap()
                .duration
        };
        let mut handler = HeadlessHandler::new();
        handler
            .handle(Call::MediaAdd {
                path,
                source_script: None,
                source_hash: None,
            })
            .unwrap();
        let clip = handler.project().tracks()[0]
            .clips()
            .values()
            .next()
            .unwrap()
            .clone();
        assert_eq!(clip.range.end, expected);
    }

    #[test]
    fn failed_video_probe_retains_no_asset_or_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.mp4");
        std::fs::write(&path, b"invalid video").unwrap();
        let mut handler = HeadlessHandler::new();
        let before = handler.project_get().unwrap();
        assert!(
            handler
                .handle(Call::MediaAdd {
                    path,
                    source_script: None,
                    source_hash: None,
                })
                .is_err()
        );
        assert!(handler.assets().is_empty());
        assert_eq!(before, handler.project_get().unwrap());
        assert!(!handler.history_undo().unwrap());
    }

    #[test]
    fn sequence_import_sets_media_kind_source_metadata_and_undoes() {
        let dir = tempfile::tempdir().unwrap();
        write_png(&dir.path().join("frame_0001.png"), [255, 0, 0, 255]);
        write_png(&dir.path().join("frame_0002.png"), [0, 255, 0, 128]);
        write_png(&dir.path().join("frame_0003.png"), [0, 0, 255, 0]);

        let mut handler = HeadlessHandler::new();
        let fps = FrameRate::new(24, 1).unwrap();
        let res = handler
            .handle(Call::MediaAddSequence {
                params: MediaAddSequenceParams {
                    directory: dir.path().to_path_buf(),
                    pattern: "frame_%04d.png".into(),
                    start_number: Some(1),
                    frame_rate: Some(fps),
                    source_script: Some("scenes/cube.py".into()),
                    source_hash: Some("deadbeef".into()),
                },
            })
            .unwrap();
        assert_eq!(res["frames"], 3);
        assert_eq!(res["has_alpha"], true);

        let clip_id = ClipId(res["clip_id"].as_u64().unwrap());
        let clip = &handler.project().tracks()[0].clips()[&clip_id];
        assert_eq!(
            clip.params.get("source_script"),
            Some(&ParamValue::String("scenes/cube.py".into()))
        );
        assert_eq!(
            clip.params.get("source_hash"),
            Some(&ParamValue::String("deadbeef".into()))
        );
        let animathio_core::ClipKind::Video(asset_id) = &clip.kind else {
            panic!("expected video clip");
        };
        let bytes = handler.assets().get(asset_id).unwrap().clone();
        let info = animathio_media::FilmCraftBackend::new()
            .probe_bytes("seq", bytes.into())
            .unwrap();
        assert_eq!(info.kind, MediaKind::Sequence);
        assert_eq!(info.video.unwrap().frame_rate, fps);

        assert!(handler.history_undo().unwrap());
        assert_eq!(handler.project().tracks(), []);
    }

    #[test]
    fn sequence_import_rejects_traversal_patterns_and_outside_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret_png = outside.path().join("secret.png");
        write_png(&secret_png, [1, 2, 3, 255]);
        write_png(&dir.path().join("frame_0001.png"), [255, 0, 0, 255]);

        let mut handler = HeadlessHandler::new();
        for bad_pattern in [
            "../frame_%04d.png",
            "sub/frame_%04d.png",
            "frame_%04d.jpg",
            "frame_%s.png",
            "frame_%04d_%04d.png",
            "frame.png",
        ] {
            let err = handler
                .handle(Call::MediaAddSequence {
                    params: MediaAddSequenceParams {
                        directory: dir.path().to_path_buf(),
                        pattern: bad_pattern.into(),
                        start_number: Some(1),
                        frame_rate: None,
                        source_script: None,
                        source_hash: None,
                    },
                })
                .unwrap_err();
            assert!(!err.to_string().is_empty(), "{bad_pattern}");
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret_png, dir.path().join("frame_0002.png")).unwrap();
            let err = handler
                .handle(Call::MediaAddSequence {
                    params: MediaAddSequenceParams {
                        directory: dir.path().to_path_buf(),
                        pattern: "frame_%04d.png".into(),
                        start_number: Some(1),
                        frame_rate: None,
                        source_script: None,
                        source_hash: None,
                    },
                })
                .unwrap_err();
            assert!(err.to_string().contains("outside"), "{err}");
        }
        assert!(handler.assets().is_empty());
    }
}
