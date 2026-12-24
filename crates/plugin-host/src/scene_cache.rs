//! Cache of vector scenes returned by plugins, bounded by entries and by memory.

use std::mem::size_of;
use std::num::NonZeroUsize;

use animathio_core::{PathVerb, VectorElement, VectorScene};
use lru::LruCache;

/// Most scenes one host keeps.
const SCENE_CACHE_ENTRIES: usize = 512;
/// Most memory the kept scenes of one host may use, apart from the newest scene, which is
/// always kept (a guest cannot return more than its own memory limit allows).
const SCENE_CACHE_BYTES: usize = 128 * 1024 * 1024;

/// Least-recently-used vector scenes within an entry and a byte budget.
pub(crate) struct SceneCache {
    entries: LruCache<[u8; 32], VectorScene>,
    bytes: usize,
    max_bytes: usize,
}

impl SceneCache {
    pub(crate) fn new() -> Self {
        Self::with_budget(SCENE_CACHE_BYTES)
    }

    fn with_budget(max_bytes: usize) -> Self {
        Self {
            entries: LruCache::new(NonZeroUsize::new(SCENE_CACHE_ENTRIES).expect("positive")),
            bytes: 0,
            max_bytes,
        }
    }

    pub(crate) fn get(&mut self, key: &[u8; 32]) -> Option<&VectorScene> {
        self.entries.get(key)
    }

    pub(crate) fn contains(&self, key: &[u8; 32]) -> bool {
        self.entries.contains(key)
    }

    /// Keep `scene`, dropping the least recently used ones past the budget.
    pub(crate) fn put(&mut self, key: [u8; 32], scene: VectorScene) {
        self.bytes += scene_bytes(&scene);
        if let Some((_, old)) = self.entries.push(key, scene) {
            self.bytes -= scene_bytes(&old);
        }
        while self.bytes > self.max_bytes && self.entries.len() > 1 {
            if let Some((_, old)) = self.entries.pop_lru() {
                self.bytes -= scene_bytes(&old);
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

/// Memory a scene holds.
fn scene_bytes(scene: &VectorScene) -> usize {
    let elements: usize = scene
        .elements
        .iter()
        .map(|element| match element {
            VectorElement::FillPath { path, .. } | VectorElement::StrokePath { path, .. } => {
                path.len() * size_of::<PathVerb>()
            }
            VectorElement::TextRun(text) => text.text.len(),
        })
        .sum();
    elements + scene.elements.len() * size_of::<VectorElement>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use animathio_core::Color;

    fn scene(verbs: usize) -> VectorScene {
        VectorScene {
            elements: vec![VectorElement::FillPath {
                path: vec![PathVerb::Close; verbs],
                color: Color::rgb(0, 0, 0),
            }],
            ..VectorScene::default()
        }
    }

    #[test]
    fn large_scenes_are_dropped_past_the_memory_budget() {
        let one = scene_bytes(&scene(1_000));
        let mut cache = SceneCache::with_budget(3 * one);
        for key in 0..10 {
            cache.put([key; 32], scene(1_000));
            assert!(cache.bytes <= 3 * one, "{} bytes", cache.bytes);
        }
        assert_eq!(cache.entries.len(), 3);
        assert!(cache.contains(&[9; 32]) && !cache.contains(&[6; 32]));

        // Replacing a scene does not count it twice.
        cache.put([9; 32], scene(1_000));
        assert_eq!((cache.entries.len(), cache.bytes), (3, 3 * one));

        // The newest scene stays even when it is over the budget alone, so the caller that
        // just rendered it finds it.
        cache.put([10; 32], scene(10_000));
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.get(&[10; 32]).is_some());

        cache.clear();
        assert_eq!((cache.entries.len(), cache.bytes), (0, 0));
    }
}
