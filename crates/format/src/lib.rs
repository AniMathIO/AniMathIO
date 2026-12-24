//! Versioned project JSON and content-addressed `.amio` ZIP containers.
//! Stream APIs support custom storage; save helpers atomically replace filesystem targets.
mod legacy;

use animathio_core::{AssetBytes, AssetId, AssetMap, Project};

mod cache;
pub use cache::{
    AssetCache, MAX_AGE as ASSET_CACHE_MAX_AGE, MIN_FREE_BYTES as ASSET_CACHE_MIN_FREE_BYTES,
    Reservation as AssetCacheReservation, Stored as StoredAsset,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{Read, Seek, Write},
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

/// Current project schema. Future migrations advance one version at a time.
pub const SCHEMA_VERSION: u32 = 8;

/// Persistence errors, including malformed or unsupported project data.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Reader/writer failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// ZIP container failure.
    #[error(transparent)]
    Zip(#[from] zip::result::ZipError),
    /// JSON syntax or data-model error.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Domain validation failure.
    #[error(transparent)]
    Model(#[from] animathio_core::Error),
    /// Unsupported schema or invalid archive structure.
    #[error("{0}")]
    Invalid(String),
}
fn invalid(message: &str) -> Error {
    Error::Invalid(message.to_owned())
}

#[derive(Serialize)]
struct Document {
    format: String,
    #[serde(rename = "schemaVersion")]
    schema_version: u32,
    #[serde(flatten)]
    project: Project,
}

/// Resource limits for loading. Applications may adjust for their media corpus.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum uncompressed project.json bytes.
    pub project_bytes: u64,
    /// Maximum uncompressed bytes per asset held in memory.
    pub asset_bytes: u64,
    /// Maximum cumulative uncompressed bytes held in memory.
    pub total_bytes: u64,
    /// Maximum bytes of one PNG sequence (`AMSEQ001`) streamed to an [`AssetCache`]. These
    /// stay on disk, so they count against neither `asset_bytes` nor `total_bytes`.
    pub sequence_bytes: u64,
    /// Maximum number of distinct indexed ZIP entry names.
    pub entries: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            project_bytes: 16 * 1024 * 1024,
            asset_bytes: 1024 * 1024 * 1024,
            total_bytes: 4 * 1024 * 1024 * 1024,
            sequence_bytes: MAX_SEQUENCE_BYTES,
            entries: 10_000,
        }
    }
}

/// Magic bytes of a PNG sequence container (`animathio_media`'s `AMSEQ001`).
const SEQUENCE_MAGIC: &[u8; 8] = b"AMSEQ001";
/// Default [`Limits::sequence_bytes`]: 64 GiB, room for thousands of lossless 4K frames.
pub const MAX_SEQUENCE_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// Write validated human-readable project.json, including format and schemaVersion.
pub fn write_json(writer: impl Write, project: &Project) -> Result<(), Error> {
    project.validate()?;
    let document = Document {
        format: "animathio".to_owned(),
        schema_version: SCHEMA_VERSION,
        project: project.clone(),
    };
    serde_json::to_writer_pretty(writer, &document)?;
    Ok(())
}

/// Read current or older (schema 1-7) projects, migrating builtin clip sources and builtin
/// effects to their plugin equivalents automatically.
pub fn read_json(reader: impl Read) -> Result<Project, Error> {
    read_json_with_migration(reader, |_, _| {
        Err(invalid("no migration registered for this schema"))
    })
}

/// Additional migration hook for versions without a built-in migration.
/// Transform version N JSON into N+1 JSON, updating schemaVersion. The built-in
/// schema-1 migration always runs automatically. All migration steps precede
/// domain deserialization and validation; future versions are rejected.
pub fn read_json_with_migration(
    reader: impl Read,
    step: impl FnMut(u32, Value) -> Result<Value, Error>,
) -> Result<Project, Error> {
    let bytes = read_limited(reader, Limits::default().project_bytes)?;
    decode_json(serde_json::from_slice(&bytes)?, step)
}

fn decode_json(
    mut value: Value,
    mut step: impl FnMut(u32, Value) -> Result<Value, Error>,
) -> Result<Project, Error> {
    loop {
        let version = value
            .get("schemaVersion")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| invalid("missing or invalid schemaVersion"))?;
        if version > SCHEMA_VERSION {
            return Err(invalid("project schema is newer than supported"));
        }
        if version == SCHEMA_VERSION {
            break;
        }
        value = if version == 1 {
            legacy::migrate(value)?
        } else if version == 2 {
            legacy::migrate_effects(value)?
        } else if version == 3 {
            legacy::migrate_audio_effects(value)
        } else if version == 4 {
            legacy::migrate_markers(value)
        } else if version == 5 {
            legacy::migrate_fit(value)?
        } else if version == 6 {
            value["schemaVersion"] = Value::from(7);
            value // serde defaults supply the identity source clock.
        } else if version == 7 {
            legacy::migrate_pitch(value)
        } else {
            step(version, value)?
        };
        if value.get("schemaVersion").and_then(Value::as_u64) != Some(u64::from(version) + 1) {
            return Err(invalid("migration must advance exactly one schema version"));
        }
    }
    if value.get("format").and_then(Value::as_str) != Some("animathio") {
        return Err(invalid("unrecognized project format"));
    }
    // Deserialize the project directly. serde's flattened buffering would lose
    // JSON's numeric-map-key adapter for ClipId keys inside Track::clips.
    Ok(serde_json::from_value(value)?)
}

/// Fully loaded archive. Runtime media resources are created elsewhere.
#[derive(Clone, Debug, PartialEq)]
pub struct Bundle {
    /// Validated project model.
    pub project: Project,
    /// Deduplicated content bytes, keyed by verified BLAKE3 hash.
    pub assets: AssetMap,
}

/// Refuse to add `new` assets that would make the project's media too large for `limits`,
/// so that whatever is saved can be read again with the same limits. Only bytes held in
/// memory count, and media the project already references is free.
pub fn check_media_room<'a>(
    project: &Project,
    assets: &AssetMap,
    new: impl IntoIterator<Item = (&'a AssetId, &'a AssetBytes)>,
    limits: Limits,
) -> Result<(), Error> {
    let added: BTreeMap<_, _> = new
        .into_iter()
        .filter(|(id, _)| !project.assets().contains_key(*id))
        .map(|(id, bytes)| (id, in_memory_len(bytes)))
        .collect();
    let added = added.values().sum::<u64>();
    if added <= media_room(project, assets, limits) {
        return Ok(());
    }
    let mib = |bytes: u64| bytes.div_ceil(1024 * 1024);
    Err(Error::Invalid(format!(
        "the project would hold {} MiB of media, over the {} MiB limit for one project",
        mib(added + referenced_len(project, assets)),
        media_limit(limits) / (1024 * 1024),
    )))
}

/// How many more bytes of media `project` can hold and still be read with `limits`.
#[must_use]
pub fn media_room(project: &Project, assets: &AssetMap, limits: Limits) -> u64 {
    media_limit(limits).saturating_sub(referenced_len(project, assets))
}

/// `total_bytes` covers `project.json` as well, so its share is kept free.
fn media_limit(limits: Limits) -> u64 {
    limits.total_bytes.saturating_sub(limits.project_bytes)
}

fn referenced_len(project: &Project, assets: &AssetMap) -> u64 {
    project
        .assets()
        .keys()
        .filter_map(|id| assets.get(id))
        .map(in_memory_len)
        .sum()
}

fn in_memory_len(bytes: &AssetBytes) -> u64 {
    bytes.in_memory().map_or(0, |bytes| bytes.len() as u64)
}

/// Write project.json and assets/<blake3>. Assets must exactly match project metadata.
/// No filesystem paths are extracted or followed by the container API.
pub fn write_amio<W: Write + Seek>(
    writer: W,
    project: &Project,
    assets: &AssetMap,
) -> Result<W, Error> {
    project.validate()?;
    check_assets(project, assets)?;
    write_entries(writer, project, assets.iter())
}

/// Write `project.json` and each `assets/<id>` entry as stored ZIP data, streaming
/// every payload from memory or from its disk-backed source (no per-asset copies).
fn write_entries<'a, W: Write + Seek>(
    writer: W,
    project: &Project,
    assets: impl Iterator<Item = (&'a AssetId, &'a AssetBytes)>,
) -> Result<W, Error> {
    let mut archive = ZipWriter::new(writer);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    archive.start_file("project.json", options)?;
    write_json(&mut archive, project)?;
    for (id, bytes) in assets {
        // Large entries need ZIP64 headers; a disk-backed sequence can exceed 4 GiB.
        let options = options.large_file(bytes.len() >= u64::from(u32::MAX));
        archive.start_file(format!("assets/{}", id.as_str()), options)?;
        // Disk-backed bytes are re-hashed on the way out: a cache file changed on disk fails
        // the save (the atomic writer then keeps the previous file).
        cache::write_verified(bytes, id, &mut archive)?;
    }
    Ok(archive.finish()?)
}

/// Bytes for the assets the project manifest still references (sharing, not
/// copying, each payload). Extra cached
/// bytes (for example the bytes of a removed asset kept so the edit can be
/// undone) are dropped, so every save path can hand its full cache to
/// [`save_amio`] without drifting from the container's strict manifest rule.
/// An asset that the manifest lists but whose bytes are missing still makes
/// [`save_amio`] fail. This filter does not replace model validation: writers
/// also reject native or typed references absent from the manifest.
#[must_use]
pub fn referenced_assets(project: &Project, assets: &AssetMap) -> AssetMap {
    assets
        .iter()
        .filter(|(id, _)| project.assets().contains_key(*id))
        .map(|(id, bytes)| (id.clone(), bytes.clone()))
        .collect()
}

/// Atomically replace a project only after validation and a durable temporary
/// write. Bytes not referenced by the project's manifest are ignored without
/// cloning the asset payloads, so callers may pass their full asset cache.
/// A symbolic link stays a link: its target is replaced.
pub fn save_amio(
    path: impl AsRef<std::path::Path>,
    project: &Project,
    assets: &AssetMap,
) -> Result<(), Error> {
    let path = link_target(path.as_ref())?;
    save_amio_assets(&path, &path, project, assets)
}

/// [`save_amio`] for a copy that sits beside the project `original` (an autosave): it gets
/// the permissions of `original`, so the copy of a private project is private, and a
/// symbolic link found at `path`, which the user did not choose, is replaced.
pub fn save_amio_copy(
    path: impl AsRef<std::path::Path>,
    original: impl AsRef<std::path::Path>,
    project: &Project,
    assets: &AssetMap,
) -> Result<(), Error> {
    save_amio_assets(path.as_ref(), original.as_ref(), project, assets)
}

/// Write `project.json` and referenced `assets/<id>` entries directly from slices,
/// streaming ZIP stored payloads without copying asset buffers in memory.
fn save_amio_assets(
    path: &std::path::Path,
    original: &std::path::Path,
    project: &Project,
    assets: &AssetMap,
) -> Result<(), Error> {
    project.validate()?;
    check_referenced_assets(project, assets)?;
    atomic_write(path, original, |file| {
        // `check_referenced_assets` proved every manifest id is present.
        write_entries(
            file,
            project,
            project
                .assets()
                .keys()
                .filter_map(|id| Some((id, assets.get(id)?))),
        )?;
        Ok(())
    })
}

/// Atomically replace a JSON project.
pub fn save_json(path: impl AsRef<std::path::Path>, project: &Project) -> Result<(), Error> {
    project.validate()?;
    let path = link_target(path.as_ref())?;
    atomic_write(&path, &path, |file| write_json(file, project))
}

/// Atomically replace one `assets/<id>` file of a JSON project directory, streaming a
/// disk-backed asset. A crash mid-save leaves either the old or the new file, never a
/// short mix.
pub fn save_asset(path: impl AsRef<std::path::Path>, bytes: &AssetBytes) -> Result<(), Error> {
    atomic_write(path.as_ref(), path.as_ref(), |file| {
        let mut writer = std::io::BufWriter::new(file);
        cache::write_verified(bytes, &bytes.id(), &mut writer)?;
        writer.flush()?;
        Ok(())
    })
}

/// Replace `path` once `write` succeeded and the bytes are on disk. The file gets the
/// permissions of `like` (`path` itself keeps them). Without that file a new project gets what
/// the umask allows, and a copy stays private to its owner.
fn atomic_write(
    path: &std::path::Path,
    like: &std::path::Path,
    write: impl FnOnce(&mut std::fs::File) -> Result<(), Error>,
) -> Result<(), Error> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut temporary = temporary_in(parent, like, like == path)?;
    write(temporary.as_file_mut())?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|e| e.error)?;
    // Persist the directory entry as well as the file contents on Unix. Best
    // effort: the rename already succeeded, and some filesystems reject
    // directory fsync, which must not turn a completed save into an error.
    #[cfg(unix)]
    if let Ok(directory) = std::fs::File::open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// The file `path` names once symbolic links are followed. It need not exist.
fn link_target(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let mut path = path.to_path_buf();
    // The limit Linux uses; a longer chain is a loop.
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&path) else {
            return Ok(path);
        };
        path = path.parent().map_or(target.clone(), |p| p.join(&target));
    }
    Err(std::io::Error::other("too many symbolic links"))
}

/// A temporary file in `parent` with the permissions of `like`. If that does not exist, it is
/// `public` as far as the umask allows, else private to its owner like any temporary file.
#[cfg_attr(not(unix), allow(unused_variables))]
fn temporary_in(
    parent: &std::path::Path,
    like: &std::path::Path,
    public: bool,
) -> std::io::Result<tempfile::NamedTempFile> {
    #[cfg(unix)]
    {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};
        let Ok(existing) = std::fs::metadata(like) else {
            if !public {
                return tempfile::NamedTempFile::new_in(parent);
            }
            return tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o666))
                .tempfile_in(parent);
        };
        let temporary = tempfile::NamedTempFile::new_in(parent)?;
        let mode = existing.permissions().mode() & 0o777;
        // Best effort: a filesystem without permissions must not make a save fail.
        let _ = temporary
            .as_file()
            .set_permissions(Permissions::from_mode(mode));
        Ok(temporary)
    }
    #[cfg(not(unix))]
    tempfile::NamedTempFile::new_in(parent)
}

/// Load an archive with conservative, configurable in-memory resource limits.
/// Unknown entries, missing media and hash mismatches are rejected.
/// Duplicate ZIP names follow the ZIP library's last-entry-wins semantics.
/// Every asset is held in memory; see [`read_amio_cached`] for disk-backed sequences.
pub fn read_amio<R: Read + Seek>(reader: R, limits: Limits) -> Result<Bundle, Error> {
    read_amio_inner(reader, limits, None, &mut |_, _| {})
}

/// [`read_amio`], streaming each PNG sequence entry into `cache` (verified against its
/// hash, up to [`Limits::sequence_bytes`]) instead of memory. A verified cache hit skips
/// the archive copy of that sequence. Frames are read from the cache on demand, so the
/// archive itself can be saved over, moved or deleted.
pub fn read_amio_cached<R: Read + Seek>(
    reader: R,
    limits: Limits,
    cache: &AssetCache,
) -> Result<Bundle, Error> {
    read_amio_cached_with_progress(reader, limits, cache, |_, _| {})
}

/// [`read_amio_cached`] with progress in bytes hashed and total bytes for the current
/// sequence. Progress starts at zero for each sequence and restarts if a bad cache
/// entry must be repaired from the archive.
pub fn read_amio_cached_with_progress<R: Read + Seek>(
    reader: R,
    limits: Limits,
    cache: &AssetCache,
    mut progress: impl FnMut(u64, u64),
) -> Result<Bundle, Error> {
    read_amio_inner(reader, limits, Some(cache), &mut progress)
}

/// Read one asset (a JSON project's `assets/<id>` file of `len` bytes, when known) and
/// verify it hashes to `id`. With a cache, a PNG sequence is streamed there instead of into
/// memory (reserving `len` bytes of disk if it has to be written); ids of entries this call
/// created are pushed to `created`, so a caller whose load fails can
/// [`AssetCache::discard`] them.
pub fn read_asset(
    reader: impl Read,
    id: &AssetId,
    len: Option<u64>,
    limits: Limits,
    cache: Option<&AssetCache>,
    created: &mut Vec<AssetId>,
) -> Result<AssetBytes, Error> {
    let (prefix, reader) = peek_magic(reader)?;
    let sequence = prefix.as_slice() == SEQUENCE_MAGIC;
    if let Some(cache) = cache
        && sequence
    {
        if len.is_some_and(|len| len > limits.sequence_bytes) {
            return Err(invalid("archive byte limit exceeded"));
        }
        // Space is reserved only if the entry has to be written (not for a verified hit).
        let stored = cache.store_tracked(reader, limits.sequence_bytes, Some(id), len)?;
        if stored.created {
            created.push(id.clone());
        }
        return Ok(stored.bytes);
    }
    if sequence && len.is_some_and(|len| len > limits.asset_bytes) {
        return Err(sequence_needs_cache(limits));
    }
    let bytes = read_limited(reader, limits.asset_bytes)?;
    if AssetId::of(&bytes) != *id {
        return Err(invalid("asset hash mismatch"));
    }
    Ok(bytes.into())
}

/// A PNG sequence larger than the in-memory limit, read without an asset cache.
fn sequence_needs_cache(limits: Limits) -> Error {
    Error::Invalid(format!(
        "image sequence exceeds the {} MiB in-memory limit; larger sequences need the asset \
         cache, which is unavailable",
        limits.asset_bytes >> 20
    ))
}

/// Read up to the first 8 bytes and return them with a reader that replays them.
fn peek_magic<R: Read>(mut reader: R) -> Result<(Vec<u8>, impl Read), Error> {
    let mut prefix = Vec::with_capacity(SEQUENCE_MAGIC.len());
    (&mut reader)
        .take(SEQUENCE_MAGIC.len() as u64)
        .read_to_end(&mut prefix)?;
    Ok((prefix.clone(), std::io::Cursor::new(prefix).chain(reader)))
}

fn read_amio_inner<R: Read + Seek>(
    reader: R,
    limits: Limits,
    cache: Option<&AssetCache>,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Bundle, Error> {
    let mut created = Vec::new();
    let result = read_amio_entries(reader, limits, cache, &mut created, progress);
    if result.is_err()
        && let Some(cache) = cache
    {
        // A failed load leaves no new cache entries behind.
        cache.discard(&created);
    }
    result
}

fn read_amio_entries<R: Read + Seek>(
    mut reader: R,
    limits: Limits,
    cache: Option<&AssetCache>,
    created: &mut Vec<AssetId>,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Bundle, Error> {
    // No entry can hold more than the archive itself; bounds preallocation for forged sizes.
    let archive_len = reader.seek(std::io::SeekFrom::End(0))?;
    reader.seek(std::io::SeekFrom::Start(0))?;
    // Bytes streamed to the cache, bounded by the archive's own size so overlapping or
    // forged entries cannot write more to disk than the archive occupies.
    let mut cached = 0_u64;
    let mut archive = ZipArchive::new(reader)?;
    if archive.len() > limits.entries {
        return Err(invalid("archive entry limit exceeded"));
    }
    let mut project_json = None;
    let mut assets = BTreeMap::new();
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name()?.into_owned();
        let declared = entry.size();
        if name == "project.json" {
            let limit = limits.project_bytes.min(limits.total_bytes - total);
            if declared > limit {
                return Err(invalid("archive byte limit exceeded"));
            }
            let bytes = read_limited(&mut entry, limit)?;
            total += u64::try_from(bytes.len()).map_err(|_| invalid("archive size overflow"))?;
            if project_json.replace(bytes).is_some() {
                return Err(invalid("duplicate project.json"));
            }
        } else if let Some(hash) = name.strip_prefix("assets/") {
            let id = AssetId::try_from(hash.to_owned())?;
            let stored = entry.compression() == zip::CompressionMethod::Stored;
            // A stored entry's size is its payload's: the headers must agree and the
            // archive must be large enough to hold it before anything is preallocated or
            // written, so a tiny forged archive cannot commit memory or disk.
            if stored && (declared != entry.compressed_size() || declared > archive_len) {
                return Err(invalid("asset entry size does not match the archive"));
            }
            let (prefix, reader) = peek_magic(&mut entry)?;
            let bytes = if let Some(cache) = cache
                && stored
                && prefix.as_slice() == SEQUENCE_MAGIC
            {
                cached = cached
                    .checked_add(declared)
                    .filter(|&n| declared <= limits.sequence_bytes && n <= archive_len)
                    .ok_or_else(|| invalid("archive byte limit exceeded"))?;
                // The verified cache copy is the payload the project will use. Only
                // read and verify the archive copy when creating or repairing the entry.
                let stored = cache.load_sequence(reader, &id, declared, &mut |completed| {
                    progress(completed, declared);
                })?;
                if stored.created {
                    created.push(id.clone());
                }
                stored.bytes
            } else {
                if cache.is_none()
                    && prefix.as_slice() == SEQUENCE_MAGIC
                    && declared > limits.asset_bytes
                {
                    return Err(sequence_needs_cache(limits));
                }
                if declared > limits.asset_bytes || declared > limits.total_bytes - total {
                    return Err(invalid("archive byte limit exceeded"));
                }
                let bytes: std::sync::Arc<[u8]> = if stored {
                    read_shared(reader, declared)?
                } else {
                    // Compressed entries (never written by AniMathIO) grow with the data.
                    read_limited(reader, limits.asset_bytes.min(limits.total_bytes - total))?.into()
                };
                total += bytes.len() as u64;
                if AssetId::of(&bytes) != id {
                    return Err(invalid("asset hash mismatch"));
                }
                bytes.into()
            };
            if assets.insert(id, bytes).is_some() {
                return Err(invalid("duplicate asset"));
            }
        } else {
            return Err(invalid("unknown archive entry"));
        }
    }
    let json = project_json.ok_or_else(|| invalid("project.json missing"))?;
    let project = decode_json(serde_json::from_slice(&json)?, |_, _| {
        Err(invalid("no migration registered for this schema"))
    })?;
    check_assets(&project, &assets)?;
    Ok(Bundle { project, assets })
}

fn check_assets(project: &Project, assets: &AssetMap) -> Result<(), Error> {
    if !project.assets().keys().eq(assets.keys()) {
        return Err(invalid("asset manifest does not match container"));
    }
    for (id, bytes) in assets {
        if !bytes.has_id(id) {
            return Err(invalid("asset hash mismatch"));
        }
    }
    Ok(())
}

fn check_referenced_assets(project: &Project, assets: &AssetMap) -> Result<(), Error> {
    for id in project.assets().keys() {
        let Some(bytes) = assets.get(id) else {
            return Err(invalid("asset manifest does not match container"));
        };
        if !bytes.has_id(id) {
            return Err(invalid("asset hash mismatch"));
        }
    }
    Ok(())
}
/// Read exactly `len` bytes (an entry's declared size, already checked against the
/// limits) straight into one shared allocation, so loading a large asset never holds
/// a `Vec` and its `Arc` copy at once. A short entry, or one longer than declared,
/// is rejected.
fn read_shared(mut reader: impl Read, len: u64) -> Result<std::sync::Arc<[u8]>, Error> {
    let len = usize::try_from(len).map_err(|_| invalid("archive size overflow"))?;
    // `repeat_n` is exact-size, so the `Arc` is allocated once at its final length.
    let mut bytes: std::sync::Arc<[u8]> = std::iter::repeat_n(0_u8, len).collect();
    let buffer = std::sync::Arc::get_mut(&mut bytes).ok_or_else(|| invalid("shared buffer"))?;
    reader.read_exact(buffer)?;
    if reader.read(&mut [0_u8])? != 0 {
        return Err(invalid("uncompressed byte limit exceeded"));
    }
    Ok(bytes)
}

fn read_limited(reader: impl Read, limit: u64) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        return Err(invalid("uncompressed byte limit exceeded"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod atomic_tests {
    use super::*;

    #[test]
    fn failed_write_preserves_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.amio");
        std::fs::write(&path, b"original").unwrap();
        let result = atomic_write(&path, &path, |file| {
            file.write_all(b"partial ZIP")?;
            Err(std::io::Error::other("simulated disk full").into())
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"original");
    }

    #[cfg(unix)]
    #[test]
    fn saving_keeps_permissions_and_symbolic_links() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = tempfile::tempdir().unwrap();
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let save = |path: &std::path::Path| {
            save_amio(path, &Project::default(), &AssetMap::new()).unwrap();
        };

        // A new file gets what the umask allows, like any file the user creates.
        let path = dir.path().join("project.amio");
        let plain = dir.path().join("plain");
        std::fs::write(&plain, b"").unwrap();
        save(&path);
        assert_eq!(mode(&path), mode(&plain));

        // An existing one keeps its own, whether wider or narrower.
        for permissions in [0o664, 0o640, 0o600] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(permissions)).unwrap();
            save(&path);
            assert_eq!(mode(&path), permissions);
        }

        // The autosave of a private project is private.
        let copy = dir.path().join("project.amio.autosave");
        save_amio_copy(&copy, &path, &Project::default(), &AssetMap::new()).unwrap();
        assert_eq!(mode(&copy), 0o600);
        // It replaces a link in its place instead of writing where that leads.
        std::fs::remove_file(&copy).unwrap();
        symlink(&plain, &copy).unwrap();
        save_amio_copy(&copy, &path, &Project::default(), &AssetMap::new()).unwrap();
        assert!(!copy.is_symlink());
        assert_eq!(std::fs::read(&plain).unwrap(), b"");
        // Also when the project itself is gone.
        save_amio_copy(
            &copy,
            dir.path().join("gone.amio"),
            &Project::default(),
            &AssetMap::new(),
        )
        .unwrap();
        assert_eq!(mode(&copy), 0o600);

        // A link stays a link and its target gets the bytes, also through a second link.
        std::fs::create_dir(dir.path().join("synced")).unwrap();
        let target = dir.path().join("synced/real.amio");
        std::fs::write(&target, b"old").unwrap();
        symlink("synced/real.amio", dir.path().join("link.amio")).unwrap();
        symlink(dir.path().join("link.amio"), dir.path().join("link2.amio")).unwrap();
        for link in ["link.amio", "link2.amio"] {
            std::fs::write(&target, b"old").unwrap();
            save(&dir.path().join(link));
            assert!(dir.path().join(link).is_symlink());
            assert_ne!(std::fs::read(&target).unwrap(), b"old");
        }
        let looped = dir.path().join("loop.amio");
        symlink("loop.amio", &looped).unwrap();
        assert!(save_amio(&looped, &Project::default(), &AssetMap::new()).is_err());
    }

    #[test]
    fn missing_asset_preserves_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.amio");
        std::fs::write(&path, b"original").unwrap();
        let mut bundle = animathio_core::Project::default();
        animathio_core::Command::AddAsset {
            id: AssetId::of(b"missing"),
            asset: animathio_core::Asset {
                name: "missing".into(),
                media_type: "image/png".into(),
            },
        }
        .apply(&mut bundle)
        .unwrap();
        let assets = BTreeMap::new();
        assert!(save_amio(&path, &bundle, &assets).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"original");
    }
}
