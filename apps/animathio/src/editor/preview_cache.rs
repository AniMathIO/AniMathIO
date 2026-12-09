//! Bounded in-memory LRU cache of recently rendered preview frames.
//!
//! Entries are keyed by a cryptographic digest of the evaluated [`Scene`] and
//! target pixel dimensions, and invalidated whenever the render worker's
//! asset/backend/plugin epoch advances.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::Arc;

use animathio_core::{ClipId, Scene};
use gpui::RenderImage;
use sha2::{Digest, Sha256};

const MAX_CACHE_BYTES: usize = 256 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 64;

struct Sha256Writer<'a>(&'a mut Sha256);

impl Write for Sha256Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Compute a collision-resistant cache key for `(scene, size)`.
pub(super) fn scene_key(scene: &Scene, size: (u32, u32)) -> Option<[u8; 32]> {
    let mut hasher = Sha256::new();
    hasher.update(size.0.to_le_bytes());
    hasher.update(size.1.to_le_bytes());
    serde_json::to_writer(Sha256Writer(&mut hasher), scene).ok()?;
    Some(hasher.finalize().into())
}

/// Byte footprint of an uncompressed RGBA/BGRA preview frame.
pub(super) fn frame_bytes(size: (u32, u32)) -> usize {
    (size.0 as usize)
        .saturating_mul(size.1 as usize)
        .saturating_mul(4)
}

#[derive(Clone)]
pub(super) struct CachedFrame {
    pub image: Arc<RenderImage>,
    pub failed_effect_clips: BTreeSet<ClipId>,
    pub effect_error: Option<String>,
    pub bytes: usize,
}

/// Byte- and count-bounded LRU cache of rendered preview frames.
pub(super) struct PreviewCache {
    epoch: u64,
    clock: u64,
    total_bytes: usize,
    max_bytes: usize,
    max_entries: usize,
    entries: BTreeMap<[u8; 32], (u64, CachedFrame)>,
}

impl Default for PreviewCache {
    fn default() -> Self {
        Self::with_limits(MAX_CACHE_BYTES, MAX_CACHE_ENTRIES)
    }
}

impl PreviewCache {
    fn with_limits(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            epoch: 0,
            clock: 0,
            total_bytes: 0,
            max_bytes,
            max_entries: max_entries.max(1),
            entries: BTreeMap::new(),
        }
    }

    /// Drop all entries if `epoch` has advanced, returning their images for safe retirement.
    pub(super) fn sync_epoch(&mut self, epoch: u64) -> Vec<Arc<RenderImage>> {
        if self.epoch == epoch {
            return Vec::new();
        }
        self.epoch = epoch;
        self.total_bytes = 0;
        std::mem::take(&mut self.entries)
            .into_values()
            .map(|(_, entry)| entry.image)
            .collect()
    }

    pub(super) fn get(&mut self, key: &[u8; 32]) -> Option<CachedFrame> {
        self.clock += 1;
        let clock = self.clock;
        let (stamp, frame) = self.entries.get_mut(key)?;
        *stamp = clock;
        Some(frame.clone())
    }

    pub(super) fn contains_image(&self, image: &Arc<RenderImage>) -> bool {
        self.entries
            .values()
            .any(|(_, entry)| Arc::ptr_eq(&entry.image, image))
    }

    /// Insert `frame` under `key`, returning any evicted images for retirement.
    pub(super) fn insert(&mut self, key: [u8; 32], frame: CachedFrame) -> Vec<Arc<RenderImage>> {
        if frame.bytes == 0 || frame.bytes > self.max_bytes {
            return Vec::new();
        }
        let mut evicted = Vec::new();
        if let Some((_, previous)) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.bytes);
            if !Arc::ptr_eq(&previous.image, &frame.image) {
                evicted.push(previous.image);
            }
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.total_bytes + frame.bytes > self.max_bytes)
        {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (stamp, _))| *stamp)
                .map(|(k, _)| *k);
            let Some(oldest) = oldest else {
                break;
            };
            if let Some((_, removed)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                evicted.push(removed.image);
            }
        }
        self.clock += 1;
        self.total_bytes += frame.bytes;
        self.entries.insert(key, (self.clock, frame));
        evicted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_image(fill: u8) -> Arc<RenderImage> {
        let rgba = image::RgbaImage::from_raw(4, 4, vec![fill; 4 * 4 * 4]).expect("valid image");
        Arc::new(RenderImage::new([image::Frame::new(rgba)]))
    }

    fn key(tag: u8) -> [u8; 32] {
        [tag; 32]
    }

    #[test]
    fn evicts_least_recently_used_within_byte_budget() {
        let mut cache = PreviewCache::with_limits(128, 10);
        let a = test_image(1);
        let b = test_image(2);
        let c = test_image(3);

        assert_eq!(
            cache
                .insert(
                    key(1),
                    CachedFrame {
                        image: a.clone(),
                        failed_effect_clips: BTreeSet::new(),
                        effect_error: None,
                        bytes: 64,
                    },
                )
                .len(),
            0
        );
        assert_eq!(
            cache
                .insert(
                    key(2),
                    CachedFrame {
                        image: b.clone(),
                        failed_effect_clips: BTreeSet::new(),
                        effect_error: None,
                        bytes: 64,
                    },
                )
                .len(),
            0
        );
        // Touching key(1) makes key(2) the oldest entry.
        assert!(cache.get(&key(1)).is_some());

        let evicted = cache.insert(
            key(3),
            CachedFrame {
                image: c.clone(),
                failed_effect_clips: BTreeSet::new(),
                effect_error: None,
                bytes: 64,
            },
        );
        assert_eq!(evicted.len(), 1);
        assert!(Arc::ptr_eq(&evicted[0], &b));
        assert!(cache.contains_image(&a));
        assert!(!cache.contains_image(&b));
        assert!(cache.contains_image(&c));
    }

    #[test]
    fn sync_epoch_drops_entries_only_when_epoch_changes() {
        let mut cache = PreviewCache::default();
        let img = test_image(7);
        cache.insert(
            key(9),
            CachedFrame {
                image: img.clone(),
                failed_effect_clips: BTreeSet::new(),
                effect_error: None,
                bytes: 64,
            },
        );
        assert_eq!(cache.sync_epoch(0).len(), 0);
        assert!(cache.get(&key(9)).is_some());

        let retired = cache.sync_epoch(1);
        assert_eq!(retired.len(), 1);
        assert!(Arc::ptr_eq(&retired[0], &img));
        assert!(cache.get(&key(9)).is_none());
    }
}
