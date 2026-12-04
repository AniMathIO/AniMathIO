//! Encoded asset bytes: shared in memory, or a verified source read on demand.
use crate::AssetId;
use std::{fmt, io, sync::Arc};

/// Random-access source of one asset's verified bytes kept outside memory, such as a
/// disk-backed PNG sequence in the asset cache. Implementations live outside the core
/// (`animathio_format::AssetCache`); the core only reads through this trait.
pub trait AssetSource: Send + Sync + fmt::Debug {
    /// Content hash of the bytes, verified when the source was opened.
    fn id(&self) -> &AssetId;
    /// Length in bytes.
    fn len(&self) -> u64;
    /// Whether the source holds no bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fill `buf` with the bytes at `offset..offset + buf.len()`. Fails, without reading
    /// past the end, when the range is outside the source or the read comes up short.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

/// Incremental content hash, for streaming an asset without holding it: the same
/// BLAKE3 hash as [`AssetId::of`] over all bytes passed to [`Self::update`].
#[derive(Clone, Debug, Default)]
pub struct AssetHasher(blake3::Hasher);
impl AssetHasher {
    /// Hash `bytes` as the next part of the asset.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    /// The id of everything hashed so far.
    #[must_use]
    pub fn finish(&self) -> AssetId {
        AssetId::from_hash(&self.0.finalize())
    }
}

#[derive(Clone)]
enum Repr {
    Memory(Arc<[u8]>),
    Source(Arc<dyn AssetSource>),
}

/// Encoded bytes of one asset, shared rather than copied. The project, the editor,
/// preview, export and the control server all hold clones of one handle, so a large
/// asset lives in memory once, or (for a disk-backed sequence) not at all.
#[derive(Clone)]
pub struct AssetBytes(Repr);

/// Chunk size used when streaming a source out (see [`AssetBytes::write_to`]).
const STREAM_CHUNK: usize = 1 << 20;

impl AssetBytes {
    /// Wrap a source whose content hash the caller has verified.
    #[must_use]
    pub fn from_source(source: Arc<dyn AssetSource>) -> Self {
        Self(Repr::Source(source))
    }

    /// The bytes, when they are held in memory.
    #[must_use]
    pub fn in_memory(&self) -> Option<&Arc<[u8]>> {
        match &self.0 {
            Repr::Memory(bytes) => Some(bytes),
            Repr::Source(_) => None,
        }
    }

    /// The on-demand source, when the bytes are not held in memory.
    #[must_use]
    pub fn source(&self) -> Option<&Arc<dyn AssetSource>> {
        match &self.0 {
            Repr::Memory(_) => None,
            Repr::Source(source) => Some(source),
        }
    }

    /// Length in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        match &self.0 {
            Repr::Memory(bytes) => bytes.len() as u64,
            Repr::Source(source) => source.len(),
        }
    }

    /// Whether there are no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Content hash: computed for in-memory bytes, the verified id of a source.
    #[must_use]
    pub fn id(&self) -> AssetId {
        match &self.0 {
            Repr::Memory(bytes) => AssetId::of(bytes),
            Repr::Source(source) => source.id().clone(),
        }
    }

    /// Whether these bytes hash to `id`.
    #[must_use]
    pub fn has_id(&self, id: &AssetId) -> bool {
        match &self.0 {
            Repr::Memory(bytes) => AssetId::of(bytes) == *id,
            Repr::Source(source) => source.id() == id,
        }
    }

    /// Fill `buf` from `offset`, bounds-checked against [`Self::len`].
    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        match &self.0 {
            Repr::Memory(bytes) => {
                let range = usize::try_from(offset)
                    .ok()
                    .and_then(|start| Some(start..start.checked_add(buf.len())?))
                    .filter(|range| range.end <= bytes.len())
                    .ok_or_else(|| out_of_range(offset, buf.len(), bytes.len() as u64))?;
                buf.copy_from_slice(&bytes[range]);
                Ok(())
            }
            Repr::Source(source) => {
                let end = offset.checked_add(buf.len() as u64);
                if end.is_none_or(|end| end > source.len()) {
                    return Err(out_of_range(offset, buf.len(), source.len()));
                }
                source.read_exact_at(offset, buf)
            }
        }
    }

    /// Stream every byte into `writer`; a source is copied in bounded chunks, never
    /// loaded whole.
    pub fn write_to(&self, writer: &mut dyn io::Write) -> io::Result<()> {
        match &self.0 {
            Repr::Memory(bytes) => writer.write_all(bytes),
            Repr::Source(source) => {
                let len = source.len();
                let mut buffer =
                    vec![0_u8; STREAM_CHUNK.min(usize::try_from(len).unwrap_or(STREAM_CHUNK))];
                let mut offset = 0_u64;
                while offset < len {
                    let n = usize::try_from(len - offset)
                        .map_or(buffer.len(), |rest| rest.min(buffer.len()));
                    source.read_exact_at(offset, &mut buffer[..n])?;
                    writer.write_all(&buffer[..n])?;
                    offset += n as u64;
                }
                Ok(())
            }
        }
    }

    /// Whether both handles share one allocation or one source.
    #[must_use]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        match (&a.0, &b.0) {
            (Repr::Memory(a), Repr::Memory(b)) => Arc::ptr_eq(a, b),
            (Repr::Source(a), Repr::Source(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

fn out_of_range(offset: u64, len: usize, total: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!("asset range {offset}+{len} is outside its {total} bytes"),
    )
}

impl From<Arc<[u8]>> for AssetBytes {
    fn from(bytes: Arc<[u8]>) -> Self {
        Self(Repr::Memory(bytes))
    }
}
impl From<Vec<u8>> for AssetBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Repr::Memory(bytes.into()))
    }
}
impl From<&[u8]> for AssetBytes {
    fn from(bytes: &[u8]) -> Self {
        Self(Repr::Memory(bytes.into()))
    }
}
impl<const N: usize> From<&[u8; N]> for AssetBytes {
    fn from(bytes: &[u8; N]) -> Self {
        Self(Repr::Memory(bytes.as_slice().into()))
    }
}

/// Equal content: byte comparison in memory, otherwise by content hash.
impl PartialEq for AssetBytes {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Memory(a), Repr::Memory(b)) => a == b,
            _ => self.len() == other.len() && self.id() == other.id(),
        }
    }
}
impl Eq for AssetBytes {}

/// Length and kind only; asset payloads can be gigabytes.
impl fmt::Debug for AssetBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Repr::Memory(bytes) => write!(f, "AssetBytes::Memory({} bytes)", bytes.len()),
            Repr::Source(source) => write!(
                f,
                "AssetBytes::Source({}, {} bytes)",
                source.id().as_str(),
                source.len()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Fake(AssetId, Vec<u8>);
    impl AssetSource for Fake {
        fn id(&self) -> &AssetId {
            &self.0
        }
        fn len(&self) -> u64 {
            self.1.len() as u64
        }
        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let start = usize::try_from(offset).unwrap();
            buf.copy_from_slice(&self.1[start..start + buf.len()]);
            Ok(())
        }
    }

    #[test]
    fn memory_and_source_agree_and_bounds_are_checked() {
        let data: Vec<u8> = (0..=255).cycle().take(3 * STREAM_CHUNK + 7).collect();
        let id = AssetId::of(&data);
        let memory = AssetBytes::from(data.clone());
        let source = AssetBytes::from_source(Arc::new(Fake(id.clone(), data.clone())));
        assert_eq!(memory, source);
        assert!(memory.has_id(&id) && source.has_id(&id));
        for bytes in [&memory, &source] {
            let mut buf = [0_u8; 4];
            bytes.read_exact_at(5, &mut buf).unwrap();
            assert_eq!(buf, [5, 6, 7, 8]);
            let len = bytes.len();
            assert!(bytes.read_exact_at(len - 3, &mut buf).is_err());
            assert!(bytes.read_exact_at(u64::MAX, &mut buf).is_err());
            let mut out = Vec::new();
            bytes.write_to(&mut out).unwrap();
            assert_eq!(out, data);
        }
        assert!(AssetBytes::ptr_eq(&source, &source.clone()));
        assert!(!AssetBytes::ptr_eq(&memory, &source));
        assert!(format!("{source:?}").contains(id.as_str()));
        let mut hasher = AssetHasher::default();
        for chunk in data.chunks(1000) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finish(), id);
    }
}
