//! Content-addressed on-disk store for assets too large to hold in memory.
//!
//! PNG sequences (`AMSEQ001`) are streamed here when a project is loaded with an
//! [`AssetCache`] or a sequence is imported, then read frame by frame on demand. Each entry
//! is a file named by its BLAKE3 hash, written to a temporary file in the same directory
//! while hashing and only then renamed into place, so an entry is always complete and
//! matches its name. Readers keep their own handle open: the project file can be saved
//! (atomically replaced), moved or deleted while frames are read, because frames never come
//! from the project file. Entries untouched for [`MAX_AGE`] are pruned when a cache opens.
//!
//! An existing entry is re-hashed before it is reused and replaced when it no longer matches
//! its name, so a cache file changed on disk heals on the next load; saves re-hash what they
//! copy out of the cache (see [`write_verified`]), so a changed entry can never be written
//! into a project. Stores refuse to run the disk down to less than [`MIN_FREE_BYTES`] (or 5%
//! of the file system) where the free space can be read (Unix).

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use animathio_core::{AssetBytes, AssetHasher, AssetId, AssetSource};

use crate::{Error, invalid};

/// Entries not used for this long are removed when a cache opens (30 days).
pub const MAX_AGE: Duration = Duration::from_hours(30 * 24);
/// Unfinished temporary files older than this are removed when a cache opens.
const STALE_TEMP: Duration = Duration::from_hours(24);
const TEMP_PREFIX: &str = ".tmp-";
const COPY_CHUNK: usize = 1 << 20;
/// Free space a store must leave on the cache's file system (or 5% of it, if larger).
pub const MIN_FREE_BYTES: u64 = 1024 * 1024 * 1024;

/// A directory of verified, content-addressed asset files.
#[derive(Clone, Debug)]
pub struct AssetCache {
    dir: PathBuf,
}

impl AssetCache {
    /// Open (creating if needed) the cache in `dir` and prune old entries and leftovers.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, Error> {
        let dir = dir.into();
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            // A symlink, FIFO or file in its place must not redirect or block the cache.
            Ok(_) => return Err(invalid("asset cache path is not a directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(&dir)?,
            Err(error) => return Err(error.into()),
        }
        let cache = Self { dir };
        cache.prune(SystemTime::now());
        Ok(cache)
    }

    /// The cache directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Stream at most `limit` bytes from `reader` into the cache and return them as a
    /// disk-backed asset. With `expected`, the bytes must hash to it (an archive entry or a
    /// project's `assets/<hash>` file); a mismatch fails and leaves nothing behind.
    pub fn store(
        &self,
        reader: impl Read,
        limit: u64,
        expected: Option<&AssetId>,
    ) -> Result<AssetBytes, Error> {
        self.store_tracked(reader, limit, expected)
            .map(|stored| stored.bytes)
    }

    /// [`Self::store`], also reporting whether this call created the entry (and so may
    /// remove it again with [`Self::discard`] when the surrounding load fails).
    pub fn store_tracked(
        &self,
        reader: impl Read,
        limit: u64,
        expected: Option<&AssetId>,
    ) -> Result<Stored, Error> {
        let mut reader = reader.take(limit.saturating_add(1));
        // A verified existing entry only needs the source hashed, not written again.
        // An unreadable or non-regular entry counts as missing: the rename below replaces it.
        if let Some(id) = expected
            && let Some(existing) = self.get(id).ok().flatten()
            && entry_matches(&existing, id)
        {
            let mut hasher = AssetHasher::default();
            let len = copy_hashing(&mut reader, &mut io::sink(), &mut hasher)?;
            check_len(len, limit)?;
            if hasher.finish() != *id || existing.len() != len {
                return Err(invalid("asset hash mismatch"));
            }
            return Ok(Stored {
                bytes: existing,
                created: false,
            });
        }
        // Missing, or changed on disk: write it again (a changed entry is replaced).
        self.write_entry(
            |out| {
                let len = io::copy(&mut reader, out)?;
                check_len(len, limit)
            },
            expected,
        )
    }

    /// Write an asset through `write` into the cache, hashing as it goes, and return it as a
    /// disk-backed asset named by its hash.
    pub fn store_with<E: Into<Error>>(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<(), E>,
    ) -> Result<AssetBytes, Error> {
        self.write_entry(write, None).map(|stored| stored.bytes)
    }

    /// Fail with a clear message unless `bytes` more can be written to the cache's file
    /// system while leaving [`MIN_FREE_BYTES`] (or 5% of it) free. Always passes where the
    /// free space cannot be read.
    pub fn ensure_space(&self, bytes: u64) -> Result<(), Error> {
        let Some((available, total)) = free_space(&self.dir) else {
            return Ok(());
        };
        let reserve = MIN_FREE_BYTES.max(total / 20);
        if available.saturating_sub(bytes) < reserve {
            return Err(Error::Invalid(format!(
                "not enough disk space for the asset cache in {}: {} MiB needed, {} MiB free, \
                 {} MiB must stay free",
                self.dir.display(),
                bytes.div_ceil(1 << 20),
                available >> 20,
                reserve >> 20
            )));
        }
        Ok(())
    }

    /// Remove entries a failed load created (see [`Stored::created`]). Best effort; open
    /// readers keep working on Unix.
    pub fn discard(&self, ids: &[AssetId]) {
        for id in ids {
            self.remove(id);
        }
    }

    fn write_entry<E: Into<Error>>(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<(), E>,
        expected: Option<&AssetId>,
    ) -> Result<Stored, Error> {
        let mut temporary = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(&self.dir)?;
        let mut hashing = HashingWriter {
            inner: BufWriter::new(temporary.as_file_mut()),
            hasher: AssetHasher::default(),
            len: 0,
        };
        write(&mut hashing).map_err(Into::into)?;
        hashing.inner.flush()?;
        let (id, len) = (hashing.hasher.finish(), hashing.len);
        drop(hashing);
        if expected.is_some_and(|expected| *expected != id) {
            // The temporary file is removed on drop; nothing is published.
            return Err(invalid("asset hash mismatch"));
        }
        temporary.as_file().sync_all()?;
        let path = self.path(&id);
        let created = match temporary.persist_noclobber(&path) {
            Ok(_) => true,
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                // Another writer stored the same content first, or the entry changed on disk:
                // keep it only if it still matches, else replace it with the verified copy.
                if !self
                    .get(&id)
                    .ok()
                    .flatten()
                    .is_some_and(|existing| entry_matches(&existing, &id))
                {
                    error.file.persist(&path).map_err(|e| e.error)?;
                }
                false
            }
            Err(error) => return Err(error.error.into()),
        };
        let bytes = self
            .get(&id)?
            .filter(|bytes| bytes.len() == len)
            .ok_or_else(|| invalid("cached asset length mismatch"))?;
        Ok(Stored { bytes, created })
    }

    /// The stored entry for `id`, if present, opened for reading.
    pub fn get(&self, id: &AssetId) -> Result<Option<AssetBytes>, Error> {
        let path = self.path(id);
        // Checked without following links before opening: a symlink must not redirect the
        // read and a FIFO must not block it.
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(invalid("cached asset is not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(invalid("cached asset is not a regular file"));
        }
        touch(&path);
        Ok(Some(AssetBytes::from_source(Arc::new(CachedFile {
            id: id.clone(),
            len: metadata.len(),
            file,
        }))))
    }

    /// Remove the entry for `id`. Best effort; open readers keep working on Unix.
    pub(crate) fn remove(&self, id: &AssetId) {
        let _ = fs::remove_file(self.path(id));
    }

    fn path(&self, id: &AssetId) -> PathBuf {
        self.dir.join(id.as_str())
    }

    /// Remove entries untouched for [`MAX_AGE`] and abandoned temporary files. Best effort:
    /// a file still open elsewhere may refuse removal (Windows) and is kept.
    fn prune(&self, now: SystemTime) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let max_age = if name.starts_with(TEMP_PREFIX) {
                STALE_TEMP
            } else if AssetId::try_from(name.into_owned()).is_ok() {
                MAX_AGE
            } else {
                continue;
            };
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > max_age);
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// The outcome of [`AssetCache::store_tracked`].
#[derive(Debug)]
pub struct Stored {
    /// The disk-backed asset.
    pub bytes: AssetBytes,
    /// Whether this store published the entry (rather than reusing or repairing one).
    pub created: bool,
}

/// Whether a cache entry still hashes to its name (it may have been changed on disk).
fn entry_matches(bytes: &AssetBytes, id: &AssetId) -> bool {
    let mut hashing = HashingWriter {
        inner: io::sink(),
        hasher: AssetHasher::default(),
        len: 0,
    };
    bytes.write_to(&mut hashing).is_ok()
        && hashing.len == bytes.len()
        && hashing.hasher.finish() == *id
}

/// Stream `bytes` into `writer`. A disk-backed asset is re-hashed on the way and must still
/// match `id`, so a cache file changed on disk fails the save instead of being written into
/// the project (callers write to a temporary file, so the previous file is kept).
pub(crate) fn write_verified(
    bytes: &AssetBytes,
    id: &AssetId,
    writer: &mut dyn Write,
) -> Result<(), Error> {
    if bytes.in_memory().is_some() {
        bytes.write_to(writer)?;
        return Ok(());
    }
    let mut hashing = HashingWriter {
        inner: writer,
        hasher: AssetHasher::default(),
        len: 0,
    };
    bytes.write_to(&mut hashing)?;
    if hashing.len != bytes.len() || hashing.hasher.finish() != *id {
        return Err(Error::Invalid(format!(
            "asset {} changed in the asset cache; nothing was saved and the previous file is \
             kept. Reopen the project to repair the cache, then save again",
            id.as_str()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn free_space(dir: &Path) -> Option<(u64, u64)> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    let block = stat.f_frsize;
    Some((
        stat.f_bavail.saturating_mul(block),
        stat.f_blocks.saturating_mul(block),
    ))
}

#[cfg(not(unix))]
fn free_space(_dir: &Path) -> Option<(u64, u64)> {
    None
}

/// Record a use so pruning keeps the entry. Best effort.
fn touch(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn check_len(len: u64, limit: u64) -> io::Result<()> {
    if len > limit {
        return Err(io::Error::other(format!(
            "asset exceeds the {limit} byte limit"
        )));
    }
    Ok(())
}

fn copy_hashing(
    reader: &mut impl Read,
    writer: &mut impl Write,
    hasher: &mut AssetHasher,
) -> io::Result<u64> {
    let mut buffer = vec![0_u8; COPY_CHUNK];
    let mut total = 0_u64;
    loop {
        let n = match reader.read(&mut buffer) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hasher.update(&buffer[..n]);
        writer.write_all(&buffer[..n])?;
        total += n as u64;
    }
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: AssetHasher,
    len: u64,
}
impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// An open cache entry. The handle stays valid if the entry is pruned or replaced; a file
/// truncated underneath it fails reads instead of returning short data.
#[derive(Debug)]
struct CachedFile {
    id: AssetId,
    len: u64,
    file: File,
}

impl AssetSource for CachedFile {
    fn id(&self) -> &AssetId {
        &self.id
    }
    fn len(&self) -> u64 {
        self.len
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past the end of a cached asset",
            ));
        }
        read_exact_at(&self.file, offset, buf)
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "cached asset is shorter than recorded",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_verifies_dedupes_and_survives_removal() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AssetCache::open(dir.path()).unwrap();
        let data: Vec<u8> = (0..=255).cycle().take(3 * COPY_CHUNK + 11).collect();
        let id = AssetId::of(&data);
        let stored = cache.store(&data[..], u64::MAX, Some(&id)).unwrap();
        assert!(stored.source().is_some() && stored.has_id(&id));
        assert_eq!(stored, AssetBytes::from(data.clone()));
        // Storing again only verifies the source.
        let again = cache.store(&data[..], u64::MAX, Some(&id)).unwrap();
        assert_eq!(again.len(), data.len() as u64);
        // Wrong content for an id, or more than the limit, fails and stores nothing new.
        let other = AssetId::of(b"other");
        assert!(cache.store(&data[..], u64::MAX, Some(&other)).is_err());
        assert!(cache.store(&data[..], 10, None).is_err());
        assert!(cache.get(&other).unwrap().is_none());
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [id.as_str()]);
        // Removing the entry (a prune, or another process) leaves open readers working on
        // Unix, where the handle keeps the file alive.
        #[cfg(unix)]
        {
            fs::remove_file(dir.path().join(id.as_str())).unwrap();
            let mut out = Vec::new();
            stored.write_to(&mut out).unwrap();
            assert_eq!(out, data);
        }
    }

    #[test]
    fn stores_report_only_entries_they_publish() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AssetCache::open(dir.path()).unwrap();
        let id = AssetId::of(b"payload");
        assert!(
            cache
                .store_tracked(&b"payload"[..], 100, Some(&id))
                .unwrap()
                .created
        );
        assert!(
            !cache
                .store_tracked(&b"payload"[..], 100, Some(&id))
                .unwrap()
                .created
        );
        // A changed entry is repaired, not reported as created by this store.
        fs::write(dir.path().join(id.as_str()), b"PAYLOAD").unwrap();
        let repaired = cache
            .store_tracked(&b"payload"[..], 100, Some(&id))
            .unwrap();
        assert!(!repaired.created);
        assert_eq!(fs::read(dir.path().join(id.as_str())).unwrap(), b"payload");
        // Closed first: Windows keeps a deleted file that is still open visible.
        drop(repaired);
        cache.discard(std::slice::from_ref(&id));
        assert!(cache.get(&id).unwrap().is_none());
    }

    #[test]
    fn space_checks_refuse_what_cannot_fit() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AssetCache::open(dir.path()).unwrap();
        cache.ensure_space(0).unwrap();
        #[cfg(unix)]
        {
            let error = cache.ensure_space(u64::MAX).unwrap_err();
            assert!(
                error.to_string().contains("not enough disk space"),
                "{error}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_and_fifos_are_neither_followed_nor_opened() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        fs::write(&target, b"payload").unwrap();
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&target, &linked).unwrap();
        assert!(AssetCache::open(&linked).is_err());

        let cache = AssetCache::open(dir.path().join("cache")).unwrap();
        let id = AssetId::of(b"payload");
        let entry = cache.dir().join(id.as_str());
        std::os::unix::fs::symlink(&target, &entry).unwrap();
        assert!(cache.get(&id).is_err());
        // Storing replaces the link with a verified file and leaves its target alone.
        let stored = cache.store(&b"payload"[..], 100, Some(&id)).unwrap();
        assert!(stored.has_id(&id));
        assert!(fs::symlink_metadata(&entry).unwrap().is_file());

        let fifo_id = AssetId::of(b"fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            cache.dir().join(fifo_id.as_str()),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        // Would block forever if opened.
        assert!(cache.get(&fifo_id).is_err());
    }

    #[test]
    fn truncated_entries_fail_reads_instead_of_returning_short_data() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AssetCache::open(dir.path()).unwrap();
        let stored = cache.store(&[7_u8; 4096][..], u64::MAX, None).unwrap();
        let path = dir.path().join(stored.id().as_str());
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(100)
            .unwrap();
        let mut buf = [0_u8; 16];
        stored.read_exact_at(0, &mut buf).unwrap();
        assert!(stored.read_exact_at(4000, &mut buf).is_err());
    }

    #[test]
    fn prune_removes_only_old_entries_and_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AssetCache::open(dir.path()).unwrap();
        let kept = cache.store(&b"kept"[..], 100, None).unwrap();
        fs::write(dir.path().join(".tmp-abandoned"), b"x").unwrap();
        fs::write(dir.path().join("not-an-asset"), b"x").unwrap();
        cache.prune(SystemTime::now() + STALE_TEMP + Duration::from_secs(60));
        assert!(cache.get(&kept.id()).unwrap().is_some());
        assert!(!dir.path().join(".tmp-abandoned").exists());
        assert!(dir.path().join("not-an-asset").exists());
        cache.prune(SystemTime::now() + MAX_AGE + Duration::from_secs(60));
        assert!(cache.get(&kept.id()).unwrap().is_none());
    }
}
