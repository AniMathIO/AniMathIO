//! Content-addressed on-disk store for assets too large to hold in memory.
//!
//! PNG sequences (`AMSEQ001`) are streamed here when a project is loaded with an
//! [`AssetCache`] or a sequence is imported, then read frame by frame on demand. Each entry
//! is a file named by its BLAKE3 hash, written to a temporary file in the same directory
//! while hashing and only then renamed into place, so an entry is always complete and
//! matches its name. Readers keep their own handle open: the project file can be saved
//! (atomically replaced), moved or deleted while frames are read, because frames never come
//! from the project file. Entries untouched for [`MAX_AGE`] are pruned when a cache opens.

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

/// A directory of verified, content-addressed asset files.
#[derive(Clone, Debug)]
pub struct AssetCache {
    dir: PathBuf,
}

impl AssetCache {
    /// Open (creating if needed) the cache in `dir` and prune old entries and leftovers.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, Error> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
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
        let mut reader = reader.take(limit.saturating_add(1));
        // An existing entry for the expected id only needs the source hashed, not written.
        if let Some(id) = expected
            && let Some(existing) = self.get(id)?
        {
            let mut hasher = AssetHasher::default();
            let len = copy_hashing(&mut reader, &mut io::sink(), &mut hasher)?;
            check_len(len, limit)?;
            if hasher.finish() != *id {
                return Err(invalid("asset hash mismatch"));
            }
            if existing.len() != len {
                return Err(invalid("cached asset length mismatch"));
            }
            return Ok(existing);
        }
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
        self.write_entry(write, None)
    }

    fn write_entry<E: Into<Error>>(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<(), E>,
        expected: Option<&AssetId>,
    ) -> Result<AssetBytes, Error> {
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
        match temporary.persist_noclobber(&path) {
            Ok(_) => {}
            // Another writer stored the same content first; theirs is equally verified.
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error.into()),
        }
        self.get(&id)?
            .filter(|bytes| bytes.len() == len)
            .ok_or_else(|| invalid("cached asset length mismatch"))
    }

    /// The stored entry for `id`, if present, opened for reading.
    pub fn get(&self, id: &AssetId) -> Result<Option<AssetBytes>, Error> {
        let path = self.path(id);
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
