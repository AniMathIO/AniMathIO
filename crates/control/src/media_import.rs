//! Atomic media and PNG image-sequence placement from bounded reads and one probe.
use crate::{
    AssetInfo, ControlError, MediaAddSequenceParams, audio_only_media_type, media_type_of,
    path::read_bounded_into, read_bounded_canonical, validate_existing_file,
};
use animathio_core::{
    Asset, AssetBytes, AssetId, AssetMap, Clip, ClipId, ClipKind, Command, ParamValue, Project,
    TICKS_PER_SECOND, Time, TimeRange, Track, TrackId,
};
use animathio_format::AssetCache;
use animathio_media::{MediaBackend, SequenceMetadata, SequencePacker};
use std::{
    ffi::OsStr,
    fs::File,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[cfg(windows)]
mod windows;

const MAX_SOURCE_METADATA_BYTES: usize = 4096;
const SEQUENCE_MEDIA_TYPE: &str = "video/x-animathio-sequence";

/// What the import needs to know about a video or audio file.
struct Probed {
    duration: Time,
    has_picture: bool,
    has_sound: bool,
}

/// Probe video and audio once. A file that cannot be decoded is refused, because a project
/// with it could not be exported.
fn probe(kind: &ClipKind, name: &str, bytes: &Arc<[u8]>) -> Result<Option<Probed>, ControlError> {
    let refused =
        |e: &dyn std::fmt::Display| ControlError::Other(format!("cannot decode {name}: {e}"));
    let probed = animathio_media::FilmCraftBackend::new()
        .probe_bytes(name, Arc::clone(bytes))
        .map(|info| Probed {
            duration: info.duration,
            has_picture: info.video.is_some(),
            has_sound: !info.audio.is_empty(),
        });
    Ok(match (kind, probed) {
        (ClipKind::Video(_), probed) => Some(probed.map_err(|e| refused(&e))?),
        (ClipKind::Audio(_), Ok(probed)) => Some(probed),
        // The prober's limits also guard its video demuxers; the streaming decoder that
        // playback and export fall back to takes longer files.
        (ClipKind::Audio(_), Err(_)) => {
            let source = animathio_audio::SymphoniaSource::from_bytes(Arc::clone(bytes))
                .map_err(|e| refused(&e))?;
            let info = source.info();
            let ticks = i128::from(info.frames) * i128::from(TICKS_PER_SECOND)
                / i128::from(info.rate.max(1));
            Some(Probed {
                duration: Time(i64::try_from(ticks).unwrap_or(i64::MAX)),
                has_picture: false,
                has_sound: true,
            })
        }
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

/// Refuse media that would make the project too large to open again (see
/// [`animathio_format::check_media_room`]). Call it before the import's command runs.
pub fn check_media_room(
    project: &Project,
    assets: &AssetMap,
    id: &AssetId,
    bytes: &AssetBytes,
) -> Result<(), ControlError> {
    Ok(animathio_format::check_media_room(
        project,
        assets,
        [(id, bytes)],
        animathio_format::Limits::default(),
    )?)
}

#[allow(clippy::type_complexity)]
/// Prepare an import without mutating the project or retaining asset bytes.
pub fn prepare_media_import(
    project: &Project,
    path: &Path,
) -> Result<(AssetId, AssetBytes, Command, serde_json::Value), ControlError> {
    prepare_media_import_with_source(project, path, None, None)
}

#[allow(clippy::type_complexity)]
/// Prepare an import with optional source script provenance metadata (`source_script`, `source_hash`).
pub fn prepare_media_import_with_source(
    project: &Project,
    path: &Path,
    source_script: Option<&str>,
    source_hash: Option<&str>,
) -> Result<(AssetId, AssetBytes, Command, serde_json::Value), ControlError> {
    let canonical = validate_existing_file(path)?;
    // Shared once, right after the read: the probe, the caller's asset map and any
    // decoders all hold this one allocation.
    let bytes: Arc<[u8]> =
        read_bounded_canonical(&canonical, animathio_format::Limits::default().asset_bytes)?.into();
    let name = canonical
        .file_name()
        .ok_or_else(|| ControlError::Other("media path has no filename".into()))?
        .to_string_lossy()
        .into_owned();
    let mut info = AssetInfo {
        id: AssetId::of(&bytes),
        media_type: media_type_of(&name).to_owned(),
        name,
    };
    let asset_id = info.id.clone();
    let mut kind = match info.media_type.as_str() {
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
    // A video container without a picture is an audio file: as a video clip it would have
    // nothing to show and stop the export.
    if matches!(kind, ClipKind::Video(_)) && probed.as_ref().is_some_and(|p| !p.has_picture) {
        audio_only_media_type(&info.media_type).clone_into(&mut info.media_type);
        kind = ClipKind::Audio(info.id.clone());
    }
    let length = match &probed {
        Some(probed) if probed.duration.0 > 0 => probed.duration,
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
    if matches!(clip.kind, ClipKind::Video(_)) && probed.is_some_and(|p| p.has_sound) {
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
        bytes.into(),
        Command::Batch { commands },
        serde_json::json!({"track_id": track_id.0, "clip_id": clip_id.0}),
    ))
}

/// Split a single-filename `.png` pattern into its stem and extension. The suffix is
/// matched through [`Path::extension`] and split only at a checked char boundary, so
/// a multi-byte name such as `éabc` is an `InvalidPath`, never a slicing panic.
fn split_png_pattern(pattern: &str) -> Result<(&str, &str), ControlError> {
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
    let is_png = Path::new(pattern)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    is_png
        .then(|| pattern.len().checked_sub(4))
        .flatten()
        .filter(|&i| i > 0 && pattern.is_char_boundary(i))
        .map(|i| pattern.split_at(i))
        .ok_or_else(|| {
            ControlError::InvalidPath(format!("sequence pattern must end with .png: {pattern:?}"))
        })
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
        let (stem, ext) = split_png_pattern(pattern)?;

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

    fn match_number(&self, name: &str) -> Option<u64> {
        let mid = name
            .strip_prefix(&self.prefix)?
            .strip_suffix(&self.suffix)?;
        if mid.is_empty() || !mid.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let number = mid.parse::<u64>().ok()?;
        (self.format(number).ok().as_deref() == Some(name)).then_some(number)
    }
}

struct SequenceDir {
    path: PathBuf,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
    /// The held directory, opened without write or delete sharing.
    #[cfg(windows)]
    dir_id: same_file::Handle,
}

impl SequenceDir {
    fn open(directory: &Path) -> Result<Self, ControlError> {
        let canonical = directory
            .canonicalize()
            .map_err(|e| ControlError::InvalidPath(format!("{}: {e}", directory.display())))?;
        if !canonical.is_dir() {
            return Err(ControlError::InvalidPath(format!(
                "not a directory: {}",
                directory.display()
            )));
        }
        #[cfg(unix)]
        let fd = {
            use rustix::fs::{FileType, Mode, OFlags, fstat, open};
            let fd = open(
                &canonical,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|e| ControlError::InvalidPath(format!("{}: {e}", directory.display())))?;
            let st = fstat(&fd).map_err(std::io::Error::from)?;
            if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                return Err(ControlError::InvalidPath(format!(
                    "not a directory: {}",
                    directory.display()
                )));
            }
            fd
        };
        #[cfg(windows)]
        let (canonical, dir_id) = windows::open_directory(&canonical)?;
        #[cfg(not(any(unix, windows)))]
        return Err(ControlError::InvalidPath(
            "confined sequence open is unsupported on this platform".into(),
        ));

        Ok(Self {
            path: canonical,
            #[cfg(unix)]
            fd,
            #[cfg(windows)]
            dir_id,
        })
    }

    fn open_frame(&self, filename: &str) -> Result<Option<File>, ControlError> {
        #[cfg(unix)]
        {
            use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
            use rustix::io::Errno;
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
            match openat(&self.fd, filename, flags, Mode::empty()) {
                Err(Errno::NOENT) => Ok(None),
                Err(Errno::LOOP | Errno::MLINK) => Err(ControlError::InvalidPath(format!(
                    "sequence frame symlink refuses to open (may resolve outside chosen directory {}): {filename}",
                    self.path.display()
                ))),
                Err(e) => Err(ControlError::Io(e.into())),
                Ok(fd) => {
                    let st = fstat(&fd).map_err(std::io::Error::from)?;
                    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                        return Err(ControlError::InvalidPath(format!(
                            "not a regular file: {filename}"
                        )));
                    }
                    Ok(Some(File::from(fd)))
                }
            }
        }
        #[cfg(windows)]
        {
            windows::open_frame(&self.path, &self.dir_id, filename)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = filename;
            Err(ControlError::InvalidPath(
                "confined sequence open is unsupported on this platform".into(),
            ))
        }
    }

    fn detect_gap(
        &self,
        parsed: &SequencePattern,
        missing_number: u64,
        missing_name: &str,
    ) -> Result<(), ControlError> {
        let mut earliest: Option<(u64, String)> = None;
        for entry in std::fs::read_dir(&self.path)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(found) = parsed.match_number(&name)
                && found > missing_number
                && earliest.as_ref().is_none_or(|(best, _)| found < *best)
            {
                earliest = Some((found, name));
            }
        }
        if let Some((_, found_name)) = earliest {
            return Err(ControlError::InvalidPath(format!(
                "missing sequence frame {missing_name} before {found_name} in {} (numbering gap)",
                self.path.display()
            )));
        }
        Ok(())
    }
}

fn resolve_start_number(
    dir: &SequenceDir,
    parsed: &SequencePattern,
    explicit: Option<u64>,
) -> Result<u64, ControlError> {
    if let Some(n) = explicit {
        return Ok(n);
    }
    if let Some(n) = parsed.inferred_start {
        return Ok(n);
    }
    Ok(u64::from(dir.open_frame(&parsed.format(0)?)?.is_none()))
}

fn pack_sequence_frames(
    dir: &SequenceDir,
    parsed: &SequencePattern,
    start: u64,
    pattern: &str,
    frame_rate: animathio_core::FrameRate,
    cache: Option<&AssetCache>,
) -> Result<(AssetBytes, SequenceMetadata), ControlError> {
    // With a cache, frames stage beside it (the system temp dir may be RAM-backed) in a
    // named file, so the space they take is seen by the cache's free-space check, and the
    // container may use the disk-backed limit; without one it must fit in memory.
    let named_staging = cache.map(AssetCache::temp_file).transpose()?;
    let (staging, max_bytes) = match &named_staging {
        Some(named) => (
            named.as_file().try_clone()?,
            animathio_media::limits::MAX_SEQUENCE_BYTES,
        ),
        None => (
            tempfile::tempfile()?,
            animathio_media::limits::MAX_IN_MEMORY_SEQUENCE_BYTES as u64,
        ),
    };
    let mut packer = SequencePacker::with_max_bytes(frame_rate, staging, max_bytes)
        .map_err(|e| ControlError::Other(e.to_string()))?;
    let mut frame_buf = Vec::new();
    let mut count = 0_usize;
    // Covers what is about to be written (each frame, then the packed entry) until it is on
    // disk, so concurrent imports and loads in this process cannot all pass the same
    // free-space check. Staged frames are released once written: the free space then shows
    // them, and holding them as well would count them twice.
    let mut staged_on_disk = 0_u64;
    let mut reservation = cache
        .map(|cache| cache.reserve(0))
        .transpose()
        .map_err(|e| ControlError::Other(e.to_string()))?;

    for offset in 0_u64.. {
        let number = start
            .checked_add(offset)
            .ok_or_else(|| ControlError::Other("sequence frame number overflow".into()))?;
        let filename = parsed.format(number)?;
        let Some(file) = dir.open_frame(&filename)? else {
            if count > 0 {
                dir.detect_gap(parsed, number, &filename)?;
            }
            break;
        };
        if count >= animathio_media::limits::MAX_SEQUENCE_FRAMES {
            return Err(ControlError::Other(format!(
                "sequence exceeds maximum of {} frames",
                animathio_media::limits::MAX_SEQUENCE_FRAMES
            )));
        }
        let per_frame_limit = animathio_media::limits::MAX_SEQUENCE_FRAME_BYTES as u64;
        read_bounded_into(file, &filename, per_frame_limit, &mut frame_buf, |limit| {
            format!("sequence frame {filename} exceeds per-frame limit of {limit} bytes")
        })?;
        if let Some(reservation) = &mut reservation {
            // The staged frames and then the packed entry each take the sequence's size.
            reservation
                .grow(frame_buf.len() as u64)
                .map_err(|e| ControlError::Other(e.to_string()))?;
        }
        packer.push_frame(&frame_buf).map_err(|e| {
            if cache.is_none() {
                ControlError::Other(format!(
                    "{e} (image sequences over {} MiB need the asset cache, which is \
                     unavailable)",
                    animathio_media::limits::MAX_IN_MEMORY_SEQUENCE_BYTES >> 20
                ))
            } else {
                ControlError::Other(e.to_string())
            }
        })?;
        if let (Some(reservation), Some(named)) = (&mut reservation, &named_staging) {
            // Release only what has reached the staging file: the free space shows it from
            // now on. Bytes still in the packer's write buffer stay reserved, so the check
            // before the packed entry charges every staged byte exactly once.
            let on_disk = named.as_file().metadata()?.len();
            reservation.written(on_disk.saturating_sub(staged_on_disk));
            staged_on_disk = staged_on_disk.max(on_disk);
        }
        count += 1;
    }

    if count == 0 {
        return Err(ControlError::InvalidPath(format!(
            "no PNG frames found in {} matching {:?} starting at {start}",
            dir.path.display(),
            pattern
        )));
    }
    drop(frame_buf);
    let other = |e: animathio_media::MediaError| ControlError::Other(e.to_string());
    // Streamed into the cache while hashing: never held in memory.
    if let Some(cache) = cache {
        if let Some(reservation) = &mut reservation {
            reservation
                .grow(packer.container_len())
                .map_err(|e| ControlError::Other(e.to_string()))?;
        }
        let mut metadata = None;
        let bytes = cache.store_with(|out| {
            metadata = Some(
                packer
                    .finish_to(out)
                    .map_err(|e| std::io::Error::other(e.to_string()))?,
            );
            Ok::<_, std::io::Error>(())
        });
        let bytes = bytes?;
        return Ok((
            bytes,
            metadata.ok_or_else(|| ControlError::Other("sequence not packed".into()))?,
        ));
    }
    // The only in-memory conversion, done where the container is packed (off the UI thread
    // in the editor); callers store the returned handle as is.
    let (bytes, metadata) = packer.finish().map_err(other)?;
    Ok((bytes.into(), metadata))
}

#[allow(clippy::type_complexity)]
/// Import a bounded numbered PNG sequence from one directory as a single [`ClipKind::Video`]
/// backed by [`animathio_media::MediaKind::Sequence`].
pub fn prepare_sequence_import(
    project: &Project,
    params: &MediaAddSequenceParams,
) -> Result<(AssetId, AssetBytes, Command, serde_json::Value), ControlError> {
    prepare_sequence_import_cached(project, params, None)
}

#[allow(clippy::type_complexity)]
/// [`prepare_sequence_import`], streaming the packed container into `cache` (up to
/// [`animathio_media::limits::MAX_SEQUENCE_BYTES`]) so it is never held in memory. Without
/// a cache the container is packed in memory (up to
/// [`animathio_media::limits::MAX_IN_MEMORY_SEQUENCE_BYTES`]).
pub fn prepare_sequence_import_cached(
    project: &Project,
    params: &MediaAddSequenceParams,
    cache: Option<&AssetCache>,
) -> Result<(AssetId, AssetBytes, Command, serde_json::Value), ControlError> {
    let dir = SequenceDir::open(&params.directory)?;
    let parsed = SequencePattern::parse(&params.pattern)?;
    let start = resolve_start_number(&dir, &parsed, params.start_number)?;
    let frame_rate = params.frame_rate.unwrap_or_else(|| project.frame_rate());
    let (seq_bytes, summary) =
        pack_sequence_frames(&dir, &parsed, start, &params.pattern, frame_rate, cache)?;
    let asset_id = seq_bytes.id();
    let asset_name = params.pattern.clone();
    let has_alpha = summary.has_alpha;
    let length = summary.duration;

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
            "frames": summary.frames,
            "duration": length.0,
            "has_alpha": has_alpha,
            "frame_rate": summary.frame_rate,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::split_png_pattern;
    use crate::{Call, ControlError, ControlHandler, HeadlessHandler, MediaAddSequenceParams};
    use animathio_core::{ClipId, ClipKind, FrameRate, ParamValue, TICKS_PER_SECOND};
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
            Some(&animathio_core::AssetBytes::from(bytes))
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

    /// #565: a `.mp4` or `.webm` without a picture is an audio clip, not an empty video clip.
    #[test]
    fn a_video_container_without_a_picture_becomes_an_audio_clip() {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../audio/tests/fixtures");
        let dir = tempfile::tempdir().unwrap();
        for (fixture, name, media_type) in [
            ("opus_stereo.mp4", "voice.mp4", "audio/mp4"),
            ("opus_stereo.mka", "voice.webm", "audio/webm"),
            ("opus_stereo.mka", "voice.mkv", "audio/x-matroska"),
        ] {
            let path = dir.path().join(name);
            std::fs::copy(fixtures.join(fixture), &path).unwrap();
            let mut handler = HeadlessHandler::new();
            handler
                .handle(Call::MediaAdd {
                    path,
                    source_script: None,
                    source_hash: None,
                })
                .unwrap();
            let project = handler.project();
            let asset = project.assets().values().next().unwrap();
            assert_eq!(asset.media_type, media_type);
            assert_eq!(project.tracks().len(), 1, "{name}: no companion track");
            let clips = project.tracks()[0].clips();
            assert_eq!(clips.len(), 1);
            let clip = clips.values().next().unwrap();
            assert!(matches!(clip.kind, ClipKind::Audio(_)), "{name}");
            assert!(clip.params.contains_key("gain"));
            assert_eq!(clip.link_group, None);
            assert!(
                clip.range.end.0 > TICKS_PER_SECOND / 2,
                "{name}: probed length"
            );
        }
    }

    #[test]
    fn undecodable_media_is_refused_by_name_without_an_asset_or_edit() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["broken.mp4", "broken.wav"] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"invalid media").unwrap();
            let mut handler = HeadlessHandler::new();
            let before = handler.project_get().unwrap();
            let error = handler
                .handle(Call::MediaAdd {
                    path,
                    source_script: None,
                    source_hash: None,
                })
                .unwrap_err();
            assert!(error.to_string().contains(name), "{error}");
            assert!(handler.assets().is_empty());
            assert_eq!(before, handler.project_get().unwrap());
            assert!(!handler.history_undo().unwrap());
        }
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
            .probe_asset("seq", &bytes)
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
            "éabc",
            ".png",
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

        // Valid Unicode stem works cleanly.
        write_png(&dir.path().join("café_0001.png"), [10, 20, 30, 255]);
        let mut unicode_handler = HeadlessHandler::new();
        let ok = unicode_handler
            .handle(Call::MediaAddSequence {
                params: MediaAddSequenceParams {
                    directory: dir.path().to_path_buf(),
                    pattern: "café_%04d.png".into(),
                    start_number: Some(1),
                    frame_rate: None,
                    source_script: None,
                    source_hash: None,
                },
            })
            .unwrap();
        assert_eq!(ok["frames"], 1);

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

            // Non-regular files (FIFOs) are rejected without blocking.
            let fifo_dir = tempfile::tempdir().unwrap();
            write_png(&fifo_dir.path().join("frame_0001.png"), [255, 0, 0, 255]);
            rustix::fs::mknodat(
                rustix::fs::CWD,
                fifo_dir.path().join("frame_0002.png"),
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
                0,
            )
            .unwrap();
            let fifo_err = handler
                .handle(Call::MediaAddSequence {
                    params: MediaAddSequenceParams {
                        directory: fifo_dir.path().to_path_buf(),
                        pattern: "frame_%04d.png".into(),
                        start_number: Some(1),
                        frame_rate: None,
                        source_script: None,
                        source_hash: None,
                    },
                })
                .unwrap_err();
            assert!(fifo_err.to_string().contains("regular file"), "{fifo_err}");
        }
        assert!(handler.assets().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn sequence_import_rejects_a_frame_directory_junction() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write_png(&dir.path().join("frame_0001.png"), [255, 0, 0, 255]);
        let junction = dir.path().join("frame_0002.png");
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");

        let mut handler = HeadlessHandler::new();
        let result = handler.handle(Call::MediaAddSequence {
            params: MediaAddSequenceParams {
                directory: dir.path().to_path_buf(),
                pattern: "frame_%04d.png".into(),
                start_number: Some(1),
                frame_rate: None,
                source_script: None,
                source_hash: None,
            },
        });
        std::fs::remove_dir(junction).unwrap();
        let err = result.unwrap_err();
        assert!(
            matches!(&err, ControlError::InvalidPath(msg) if msg.contains("frame is a link") && msg.contains("frame_0002.png")),
            "{err}"
        );
        assert_eq!(handler.project().tracks(), []);
        assert!(handler.assets().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn sequence_import_rejects_a_frame_file_symlink() {
        let dir = tempfile::tempdir().unwrap();
        write_png(&dir.path().join("frame_0001.png"), [255, 0, 0, 255]);
        // A normal open of an in-directory target would pass the final-path check.
        let target = dir.path().join("target.png");
        write_png(&target, [0, 255, 0, 255]);
        let link = dir.path().join("frame_0002.png");
        if !super::windows::try_create_test_symlink(&target, &link) {
            return;
        }

        let mut handler = HeadlessHandler::new();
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
        assert!(
            matches!(&err, ControlError::InvalidPath(msg) if msg.contains("frame is a link") && msg.contains("frame_0002.png")),
            "{err}"
        );
        assert_eq!(handler.project().tracks(), []);
        assert!(handler.assets().is_empty());
    }

    #[test]
    fn sequence_import_rejects_numbering_gaps() {
        let dir = tempfile::tempdir().unwrap();
        write_png(&dir.path().join("frame_0001.png"), [255, 0, 0, 255]);
        write_png(&dir.path().join("frame_0002.png"), [0, 255, 0, 255]);
        write_png(&dir.path().join("frame_0004.png"), [0, 0, 255, 255]);

        let mut handler = HeadlessHandler::new();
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
        let msg = err.to_string();
        assert!(
            msg.contains("frame_0003.png") && msg.contains("frame_0004.png"),
            "{msg}"
        );
        assert!(handler.assets().is_empty());
    }

    #[test]
    fn png_suffix_check_never_slices_inside_a_char() {
        for bad in ["éabc", "abcé", "é", ".png", "frame.pnG.txt"] {
            assert!(
                matches!(split_png_pattern(bad), Err(ControlError::InvalidPath(_))),
                "{bad}"
            );
        }
        assert_eq!(split_png_pattern("é_%04d.png").unwrap(), ("é_%04d", ".png"));
        assert_eq!(split_png_pattern("f_####.PNG").unwrap(), ("f_####", ".PNG"));
    }
}
