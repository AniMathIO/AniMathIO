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
//! into a project. Entries are opened without following links and without blocking on
//! FIFOs, and their type is checked on the opened handle.
//!
//! Writing a new or repaired entry first reserves its size (see [`AssetCache::reserve`]):
//! the reservation fails when less than [`MIN_FREE_BYTES`] (or 5% of the file system) would
//! stay free after every reservation this process holds in the directory. Other processes
//! are not counted, and Windows has no free-space reading, so there a full disk fails the
//! write instead. A store can be cancelled (see [`AssetCache::with_cancel`]); it then stops
//! copying and publishes nothing.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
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
const CANCELLED: &str = "asset cache store cancelled";

/// Bytes reserved by stores still writing, per cache directory, in this process.
static RESERVED: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

/// A directory of verified, content-addressed asset files.
#[derive(Clone, Debug)]
pub struct AssetCache {
    dir: PathBuf,
    cancel: Option<Arc<AtomicBool>>,
    free_space: Option<(u64, u64)>,
}

impl AssetCache {
    /// Open (creating if needed) the cache in `dir` and prune old entries and leftovers.
    /// Fails, so callers can fall back to memory at once, when `dir` is not a directory
    /// (a symlink, FIFO or file is refused) or cannot be written.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, Error> {
        let dir = dir.into();
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            // A symlink, FIFO or file in its place must not redirect or block the cache.
            Ok(_) => return Err(invalid("asset cache path is not a directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(&dir)?,
            Err(error) => return Err(error.into()),
        }
        // An existing but read-only directory fails here rather than at the first store.
        drop(
            tempfile::Builder::new()
                .prefix(TEMP_PREFIX)
                .tempfile_in(&dir)?,
        );
        let cache = Self {
            dir,
            cancel: None,
            free_space: None,
        };
        cache.prune(SystemTime::now());
        Ok(cache)
    }

    /// The same cache, with stores that stop with an error once `cancel` is set: checked
    /// while copying and again before an entry is published, so a cancelled store leaves
    /// nothing behind (an editor drops an open that a later open superseded).
    #[must_use]
    pub fn with_cancel(&self, cancel: Arc<AtomicBool>) -> Self {
        Self {
            cancel: Some(cancel),
            ..self.clone()
        }
    }

    /// Test hook: treat the file system as having `available` of `total` bytes free, less
    /// whatever the cache directory holds at the time of each check (entries and staged or
    /// temporary files), as a real file system would show.
    #[doc(hidden)]
    #[must_use]
    pub fn with_free_space(&self, available: u64, total: u64) -> Self {
        Self {
            free_space: Some((available, total)),
            ..self.clone()
        }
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
        self.store_tracked(reader, limit, expected, None)
            .map(|stored| stored.bytes)
    }

    /// [`Self::store`], also reporting whether this call created the entry (and so may
    /// remove it again with [`Self::discard`] when the surrounding load fails). `size`, when
    /// known, is reserved (see [`Self::reserve`]) before a new or repaired entry is written;
    /// reusing a verified entry needs no space and reserves nothing.
    pub fn store_tracked(
        &self,
        reader: impl Read,
        limit: u64,
        expected: Option<&AssetId>,
        size: Option<u64>,
    ) -> Result<Stored, Error> {
        let mut reader = Cancellable {
            inner: reader.take(limit.saturating_add(1)),
            cancel: self.cancel.as_deref(),
        };
        // A verified existing entry only needs the source hashed, not written again.
        // An unreadable or non-regular entry counts as missing: the rename below replaces it.
        if let Some(id) = expected
            && let Some(existing) = self.get(id).ok().flatten()
            && self.entry_matches(&existing, id, &mut |_| {})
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
        self.store_reader(reader, limit, expected, size, &mut |_| {})
    }

    /// Use the verified cache copy of a stored archive sequence when possible. The
    /// archive entry has already been checked for the sequence magic and bounded size.
    pub(crate) fn load_sequence(
        &self,
        reader: impl Read,
        id: &AssetId,
        size: u64,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Stored, Error> {
        self.check_cancelled()?;
        progress(0);
        if let Some(existing) = self.get(id).ok().flatten()
            && existing.len() == size
        {
            if self.entry_matches(&existing, id, progress) {
                self.check_cancelled()?;
                return Ok(Stored {
                    bytes: existing,
                    created: false,
                });
            }
            self.check_cancelled()?;
            progress(0);
        }

        let reader = Cancellable {
            inner: reader.take(size.saturating_add(1)),
            cancel: self.cancel.as_deref(),
        };
        self.store_reader(reader, size, Some(id), Some(size), progress)
    }

    fn store_reader(
        &self,
        mut reader: impl Read,
        limit: u64,
        expected: Option<&AssetId>,
        size: Option<u64>,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Stored, Error> {
        let _reservation = size.map(|size| self.reserve(size)).transpose()?;
        self.write_entry(
            |out| {
                let len = io::copy(&mut reader, out)?;
                check_len(len, limit)
            },
            expected,
            progress,
        )
    }

    /// Write an asset through `write` into the cache, hashing as it goes, and return it as a
    /// disk-backed asset named by its hash. The caller reserves the space it needs.
    pub fn store_with<E: Into<Error>>(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<(), E>,
    ) -> Result<AssetBytes, Error> {
        self.write_entry(write, None, &mut |_| {})
            .map(|stored| stored.bytes)
    }

    /// Reserve `bytes` of the cache's file system for a store until the returned
    /// [`Reservation`] is dropped. Fails with a clear message unless they fit while leaving
    /// [`MIN_FREE_BYTES`] (or 5% of the file system) free beyond every other reservation in
    /// this directory in this process. Always succeeds where the free space cannot be read.
    pub fn reserve(&self, bytes: u64) -> Result<Reservation, Error> {
        let mut reservation = Reservation {
            cache: self.clone(),
            bytes: 0,
        };
        reservation.grow(bytes)?;
        Ok(reservation)
    }

    fn add_reserved(&self, bytes: u64) -> Result<(), Error> {
        let mut reserved = RESERVED.lock().unwrap_or_else(PoisonError::into_inner);
        let held = reserved.get(&self.dir).copied().unwrap_or(0);
        let wanted = held.saturating_add(bytes);
        let space = match self.free_space {
            // Simulated: the file system shrinks as files appear in the cache directory.
            Some((available, total)) => {
                Some((available.saturating_sub(dir_usage(&self.dir)), total))
            }
            None => free_space(&self.dir),
        };
        if let Some((available, total)) = space {
            let floor = MIN_FREE_BYTES.max(total / 20);
            if available.saturating_sub(wanted) < floor {
                return Err(Error::Invalid(format!(
                    "not enough disk space for the asset cache in {}: {} MiB needed, {} MiB \
                     free, {} MiB must stay free",
                    self.dir.display(),
                    wanted.div_ceil(1 << 20),
                    available >> 20,
                    floor >> 20
                )));
            }
        }
        reserved.insert(self.dir.clone(), wanted);
        Ok(())
    }

    fn release(&self, bytes: u64) {
        let mut reserved = RESERVED.lock().unwrap_or_else(PoisonError::into_inner);
        let left = reserved
            .get(&self.dir)
            .copied()
            .unwrap_or(0)
            .saturating_sub(bytes);
        if left == 0 {
            reserved.remove(&self.dir);
        } else {
            reserved.insert(self.dir.clone(), left);
        }
    }

    /// A temporary file in the cache directory for data staged before a store: removed on
    /// drop, pruned like any abandoned temporary file, and (unlike an unnamed one) visible
    /// in the directory, so the space it takes shows up where the cache's space is checked.
    pub fn temp_file(&self) -> io::Result<tempfile::NamedTempFile> {
        tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(&self.dir)
    }

    /// Remove entries a failed load created (see [`Stored::created`]). Best effort; open
    /// readers keep working on Unix. A cancelled load (see [`Self::with_cancel`]) keeps
    /// them: they are complete and verified, and the load that superseded it may already be
    /// reading them.
    pub fn discard(&self, ids: &[AssetId]) {
        if self
            .cancel
            .as_deref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
        {
            return;
        }
        for id in ids {
            self.remove(id);
        }
    }

    fn check_cancelled(&self) -> Result<(), Error> {
        check_cancel(self.cancel.as_deref()).map_err(Error::from)
    }

    fn write_entry<E: Into<Error>>(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<(), E>,
        expected: Option<&AssetId>,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Stored, Error> {
        let mut temporary = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(&self.dir)?;
        let mut hashing = HashingWriter {
            inner: BufWriter::new(temporary.as_file_mut()),
            hasher: AssetHasher::default(),
            len: 0,
            cancel: self.cancel.as_deref(),
            progress,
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
        // Last check before publication: a cancelled store leaves nothing behind.
        self.check_cancelled()?;
        let path = self.path(&id);
        match temporary.persist_noclobber(&path) {
            // Read from the verified handle itself: reopening by path could find an entry
            // that was removed or replaced in between.
            Ok(file) => Ok(Stored {
                bytes: AssetBytes::from_source(Arc::new(CachedFile { id, len, file })),
                created: true,
            }),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                // Another writer stored the same content first, or the entry changed on disk:
                // keep it only if it still matches, else replace it with the verified copy.
                if let Some(existing) = self.get(&id).ok().flatten()
                    && self.entry_matches(&existing, &id, &mut |_| {})
                {
                    return Ok(Stored {
                        bytes: existing,
                        created: false,
                    });
                }
                self.check_cancelled()?;
                Ok(replace_entry(error.file, &path, id, len))
            }
            Err(error) => Err(error.error.into()),
        }
    }

    /// Whether a cache entry still hashes to its name (it may have been changed on disk).
    /// A cancelled check reports a mismatch; the store that follows then stops too.
    fn entry_matches(
        &self,
        bytes: &AssetBytes,
        id: &AssetId,
        progress: &mut dyn FnMut(u64),
    ) -> bool {
        let mut hashing = HashingWriter {
            inner: io::sink(),
            hasher: AssetHasher::default(),
            len: 0,
            cancel: self.cancel.as_deref(),
            progress,
        };
        bytes.write_to(&mut hashing).is_ok()
            && hashing.len == bytes.len()
            && hashing.hasher.finish() == *id
    }

    /// The stored entry for `id`, if present, opened for reading.
    pub(crate) fn get(&self, id: &AssetId) -> Result<Option<AssetBytes>, Error> {
        let file = match open_entry(&self.path(id)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // The type is checked on the opened handle, so nothing swapped in after a path check
        // can be read.
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(invalid("cached asset is not a regular file"));
        }
        // Record a use on the opened file so pruning keeps it. Best effort.
        let _ = file.set_modified(SystemTime::now());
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

/// Space held for a store by [`AssetCache::reserve`], released on drop.
#[derive(Debug)]
pub struct Reservation {
    cache: AssetCache,
    bytes: u64,
}

impl Reservation {
    /// Reserve `bytes` more (a store whose size grows as it is staged), with the same check
    /// as [`AssetCache::reserve`].
    pub fn grow(&mut self, bytes: u64) -> Result<(), Error> {
        self.cache.add_reserved(bytes)?;
        self.bytes = self.bytes.saturating_add(bytes);
        Ok(())
    }

    /// Record that `bytes` of the reservation are now on disk: the file system's free space
    /// already shows them, so holding them too would count them twice.
    pub fn written(&mut self, bytes: u64) {
        let bytes = bytes.min(self.bytes);
        self.cache.release(bytes);
        self.bytes -= bytes;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.cache.release(self.bytes);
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

/// Replace a changed entry with the verified temporary copy and read from that copy. The
/// standard rename replaces a destination that is still open where the system allows it
/// (POSIX rename semantics, including current Windows); where it cannot, the copy stays
/// under its temporary name (pruned once unused) and a later load repairs the entry.
fn replace_entry(temporary: tempfile::NamedTempFile, path: &Path, id: AssetId, len: u64) -> Stored {
    let (file, temp_path) = temporary.into_parts();
    let _ = fs::rename(&temp_path, path);
    // Renamed or not, the path must not be deleted while the handle below reads it.
    let _ = temp_path.keep();
    Stored {
        bytes: AssetBytes::from_source(Arc::new(CachedFile { id, len, file })),
        created: false,
    }
}

/// Open a cache entry for reading without following a symlink or reparse point and without
/// blocking on a FIFO.
fn open_entry(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        options.custom_flags(flags.bits().cast_signed());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const GENERIC_READ: u32 = 0x8000_0000;
        // Needed to record the use (the modification time) on this handle.
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .access_mode(GENERIC_READ | FILE_WRITE_ATTRIBUTES);
    }
    options.open(path)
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
        cancel: None,
        progress: &mut |_| {},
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

/// Bytes in the regular files directly in `dir`, for the simulated free space. Each file is
/// queried by path: a directory listing can report a stale size for a file still being
/// written (Windows).
fn dir_usage(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| fs::metadata(entry.path()).ok())
        .filter(fs::Metadata::is_file)
        .map(|metadata| metadata.len())
        .sum()
}

fn check_cancel(cancel: Option<&AtomicBool>) -> io::Result<()> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return Err(io::Error::other(CANCELLED));
    }
    Ok(())
}

/// A reader that fails once its store is cancelled.
struct Cancellable<'a, R> {
    inner: R,
    cancel: Option<&'a AtomicBool>,
}

impl<R: Read> Read for Cancellable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_cancel(self.cancel)?;
        self.inner.read(buf)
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

struct HashingWriter<'a, W: Write> {
    inner: W,
    hasher: AssetHasher,
    len: u64,
    cancel: Option<&'a AtomicBool>,
    progress: &'a mut dyn FnMut(u64),
}
impl<W: Write> Write for HashingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        check_cancel(self.cancel)?;
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        (self.progress)(self.len);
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
        let store = || {
            cache
                .store_tracked(&b"payload"[..], 100, Some(&id), Some(7))
                .unwrap()
        };
        assert!(store().created);
        assert!(!store().created);
        // A changed entry is repaired, not reported as created by this store.
        fs::write(dir.path().join(id.as_str()), b"PAYLOAD").unwrap();
        let repaired = store();
        assert!(!repaired.created);
        assert!(repaired.bytes.has_id(&id));
        assert_eq!(fs::read(dir.path().join(id.as_str())).unwrap(), b"payload");
        // Closed first: Windows keeps a deleted file that is still open visible.
        drop(repaired);
        cache.discard(std::slice::from_ref(&id));
        assert!(cache.get(&id).unwrap().is_none());
    }

    /// #413 review: a warm hit needs no space; only a new or repaired entry is reserved.
    #[test]
    fn only_written_entries_need_free_space() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AssetCache::open(dir.path()).unwrap();
        let data = vec![5_u8; 4096];
        let id = AssetId::of(&data);
        // 1 GiB + 4 KiB free of 1 GiB total: exactly room for one 4 KiB entry.
        let tight = cache.with_free_space(MIN_FREE_BYTES + 4096, MIN_FREE_BYTES);
        let error = tight
            .store_tracked(&data[..], u64::MAX, Some(&id), Some(4097))
            .unwrap_err();
        assert!(
            error.to_string().contains("not enough disk space"),
            "{error}"
        );
        assert!(
            cache.get(&id).unwrap().is_none(),
            "a cold miss writes nothing"
        );
        tight
            .store_tracked(&data[..], u64::MAX, Some(&id), Some(4096))
            .unwrap();
        // With no room at all, the warm hit still succeeds.
        let full = cache.with_free_space(0, MIN_FREE_BYTES);
        full.store_tracked(&data[..], u64::MAX, Some(&id), Some(4096))
            .unwrap();
        let other = vec![6_u8; 4096];
        assert!(
            full.store_tracked(&other[..], u64::MAX, Some(&AssetId::of(&other)), Some(4096))
                .is_err()
        );
    }

    /// Two stores in one process cannot both pass the same free-space check.
    #[test]
    fn concurrent_reservations_share_one_budget() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AssetCache::open(dir.path())
            .unwrap()
            .with_free_space(MIN_FREE_BYTES + 100, MIN_FREE_BYTES);
        let mut first = cache.reserve(60).unwrap();
        assert!(
            cache.reserve(60).is_err(),
            "the second writer exceeds the budget"
        );
        let second = cache.reserve(40).unwrap();
        assert!(first.grow(1).is_err());
        drop(second);
        first.grow(40).unwrap();
        drop(first);
        drop(cache.reserve(100).unwrap());
        // Other directories keep their own budget.
        let elsewhere = tempfile::tempdir().unwrap();
        let other = AssetCache::open(elsewhere.path())
            .unwrap()
            .with_free_space(MIN_FREE_BYTES + 100, MIN_FREE_BYTES);
        let _held = cache.reserve(100).unwrap();
        other.reserve(100).unwrap();
    }

    /// A reader that sets `cancel` after the first chunk it returns.
    struct CancelAfterFirstRead<'a> {
        data: &'a [u8],
        cancel: Arc<AtomicBool>,
    }

    impl Read for CancelAfterFirstRead<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let take = buf.len().min(1024);
            let n = self.data.read(&mut buf[..take])?;
            self.cancel.store(true, Ordering::Relaxed);
            Ok(n)
        }
    }

    #[test]
    fn cancelled_stores_stop_mid_copy_and_publish_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cache = AssetCache::open(dir.path())
            .unwrap()
            .with_cancel(Arc::clone(&cancel));
        let data = vec![9_u8; 64 * 1024];
        let reader = CancelAfterFirstRead {
            data: &data,
            cancel: Arc::clone(&cancel),
        };
        let error = cache
            .store_tracked(reader, u64::MAX, Some(&AssetId::of(&data)), Some(64 * 1024))
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        // Cancelled after the last byte is written: still not published.
        let late = Arc::new(AtomicBool::new(false));
        let error = AssetCache::open(dir.path())
            .unwrap()
            .with_cancel(Arc::clone(&late))
            .store_with(|out| {
                out.write_all(&data)?;
                late.store(true, Ordering::Relaxed);
                Ok::<_, io::Error>(())
            })
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        // The reservation was released with the failed store.
        assert!(!RESERVED.lock().unwrap().contains_key(dir.path()));
    }

    /// #418 review: entries a cancelled load published are complete and verified, and the
    /// load that superseded it may be reading them, so its cleanup keeps them.
    #[test]
    fn cancelled_loads_keep_what_they_published() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cache = AssetCache::open(dir.path())
            .unwrap()
            .with_cancel(Arc::clone(&cancel));
        let id = AssetId::of(b"kept");
        let stored = cache
            .store_tracked(&b"kept"[..], 100, Some(&id), Some(4))
            .unwrap();
        assert!(stored.created);
        cancel.store(true, Ordering::Relaxed);
        cache.discard(std::slice::from_ref(&id));
        assert!(cache.path(&id).exists());
        // Closed first: Windows keeps a deleted file that is still open visible.
        drop(stored);
        AssetCache::open(dir.path())
            .unwrap()
            .discard(std::slice::from_ref(&id));
        assert!(
            !cache.path(&id).exists(),
            "a failed, uncancelled load cleans up"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_cache_directories_fail_to_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        // Root ignores the mode; the check only means something for other users.
        if fs::File::create(locked.join("probe")).is_err() {
            assert!(AssetCache::open(&locked).is_err());
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_are_neither_followed_nor_opened() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        assert!(AssetCache::open(&linked).is_err(), "a link to a directory");

        let target = dir.path().join("elsewhere");
        fs::write(&target, b"payload").unwrap();
        let cache = AssetCache::open(dir.path().join("cache")).unwrap();
        let id = AssetId::of(b"payload");
        let entry = cache.dir().join(id.as_str());
        std::os::unix::fs::symlink(&target, &entry).unwrap();
        assert!(cache.get(&id).is_err());
        // Storing replaces the link with a verified file and leaves its target alone.
        let stored = cache.store(&b"payload"[..], 100, Some(&id)).unwrap();
        assert!(stored.has_id(&id));
        assert!(fs::symlink_metadata(&entry).unwrap().is_file());
        assert_eq!(fs::read(&target).unwrap(), b"payload");
    }

    // rustix has no `mknodat` on Apple platforms; CI tests run on Linux and Windows.
    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_entries_are_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AssetCache::open(dir.path()).unwrap();
        let fifo_id = AssetId::of(b"fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            cache.dir().join(fifo_id.as_str()),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        // Would block forever if opened without O_NONBLOCK.
        assert!(cache.get(&fifo_id).is_err());
        let stored = cache.store(&b"fifo"[..], 100, Some(&fifo_id)).unwrap();
        assert!(stored.has_id(&fifo_id));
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
