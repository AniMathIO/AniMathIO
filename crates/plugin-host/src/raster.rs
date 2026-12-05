//! Raster-source plugins (API 1.4): clip sources that render RGBA8 frames.
//!
//! A raster-source plugin implements the `raster-source-plugin` world: `describe`, plus the
//! `raster-source` interface (`render-frame`). Like pixel effects, every call runs in a fresh
//! store whose memory and fuel scale with the requested pixel count, so a 4K frame gets a
//! larger sandbox than a thumbnail while both stay bounded. Frames are cached by component,
//! parameters, time and size in an LRU bounded by entries and bytes. A plugin that declares
//! the `asset-read` capability (API 1.5) also gets bounded reads of the assets its
//! parameters name; see [`crate::asset_read`].

use std::num::NonZeroUsize;
use std::sync::Arc;

use animathio_core::RasterFrame;
use animathio_typeset::TypesetEngine;
use lru::LruCache;
use wasmtime::component::{Component, ComponentExportIndex, Linker};
use wasmtime::{Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::WasiCtxBuilder;

use crate::asset_read::AssetGrant;
use crate::compat::{Bindings, Pre};
use crate::raster_world::exports::animathio::plugin::raster_source as wit;
use crate::{HostError, HostState, SandboxLimits, build_store, wit_types};

/// Fixed memory budget of a raster call before the per-pixel allowance.
const RASTER_BASE_MEMORY: usize = 64 * 1024 * 1024;
/// Memory allowance per requested pixel: the 4-byte output, its copy out of the guest and
/// room for a depth buffer and other working planes of a software 3D rasterizer.
const RASTER_MEMORY_PER_PIXEL: usize = 48;
/// Most frames retained by the raster cache.
pub(crate) const RASTER_CACHE_ENTRIES: usize = 64;
/// Bytes of RGBA8 pixels retained per host (64 MiB, two UHD 4K frames).
pub(crate) const RASTER_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// A loaded raster-source plugin: its pre-resolved imports.
#[derive(Clone)]
pub(crate) struct RasterPlugin {
    pre: Pre,
    /// Whether the package declared the `asset-read` capability (API 1.5).
    reads_assets: bool,
}

impl RasterPlugin {
    /// Describe `component` and check its `render-frame` export.
    pub(crate) fn register(
        linker: &Linker<HostState>,
        package: &animathio_plugin_api::PluginManifestToml,
        component: &Component,
        store: &mut Store<HostState>,
    ) -> Result<(Self, wit_types::Manifest), String> {
        let pre = Pre::new(
            linker
                .instantiate_pre(component)
                .map_err(|e| e.to_string())?,
            false,
        );
        let instance = pre.instantiate(&mut *store).map_err(|e| e.to_string())?;
        let manifest = instance
            .describe(&mut *store, false)
            .map_err(|e| e.to_string())?;
        crate::validate_manifest(package, &manifest).map_err(|e| e.to_string())?;
        // Check the signature up front so a malformed export fails loading, not rendering.
        let export = render_export(&instance, store).map_err(|e| e.to_string())?;
        typed_render(&instance, store, &export).map_err(|e| e.to_string())?;
        Ok((
            Self {
                pre,
                reads_assets: package.requests(animathio_plugin_api::ASSET_READ_CAPABILITY),
            },
            manifest,
        ))
    }

    /// The asset grant for a call with `params`, when the plugin may read assets.
    pub(crate) fn asset_grant(
        &self,
        params: &[wit_types::ParamEntry],
        assets: &animathio_core::AssetMap,
        limits: &SandboxLimits,
    ) -> Option<AssetGrant> {
        self.reads_assets
            .then(|| AssetGrant::new(params, assets, limits))
    }

    /// Run `render-frame` in a fresh store sized for `size`, then validate the frame.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render(
        &self,
        engine: &Engine,
        typeset: &Arc<TypesetEngine>,
        limits: SandboxLimits,
        params: &[wit_types::ParamEntry],
        time_ticks: i64,
        size: (u32, u32),
        assets: Option<AssetGrant>,
    ) -> Result<RasterFrame, HostError> {
        let pixels = u64::from(size.0) * u64::from(size.1);
        if pixels == 0 {
            return Err(HostError::InvalidOutput(
                "invalid-input: raster canvas is empty".into(),
            ));
        }
        if pixels > limits.max_raster_pixels as u64 {
            return Err(HostError::InvalidOutput(format!(
                "limit-exceeded: {}x{} exceeds {} raster pixels",
                size.0, size.1, limits.max_raster_pixels
            )));
        }
        // Bounded by max_raster_pixels, which fits in usize.
        let pixel_count = pixels as usize;
        let (mut store, memory) = raster_store(engine, typeset, limits, pixel_count);
        if let Some(mut grant) = assets {
            grant.set_initial_memory(memory);
            store.data_mut().asset_grant = Some(grant);
        }
        let instance = self
            .pre
            .instantiate(&mut store)
            .map_err(|e| HostError::Trapped(e.to_string()))?;
        let export =
            render_export(&instance, &mut store).map_err(|e| HostError::Trapped(e.to_string()))?;
        let func = typed_render(&instance, &mut store, &export)
            .map_err(|e| HostError::Trapped(e.to_string()))?;
        let wit_size = wit_types::Size {
            width: size.0,
            height: size.1,
        };
        let (result,) = func
            .call(&mut store, (params, time_ticks, wit_size))
            .map_err(|e| HostError::Trapped(e.to_string()))?;
        let frame =
            result.map_err(|e| HostError::InvalidOutput(format!("{}: {}", e.code, e.message)))?;
        validate_frame(frame, size)
    }
}

/// Accept a plugin's frame only if it fits the requested canvas and its buffer holds
/// exactly `width * height` RGBA8 pixels; anything else is the plugin's error.
fn validate_frame(frame: wit::RasterFrame, size: (u32, u32)) -> Result<RasterFrame, HostError> {
    if u64::from(frame.width) * u64::from(frame.height) > u64::from(size.0) * u64::from(size.1) {
        return Err(HostError::InvalidOutput(format!(
            "raster frame {}x{} has more pixels than the {}x{} canvas",
            frame.width, frame.height, size.0, size.1
        )));
    }
    RasterFrame::new(frame.width, frame.height, frame.pixels)
        .map_err(|e| HostError::InvalidOutput(e.to_string()))
}

fn render_export(
    instance: &Bindings,
    store: &mut Store<HostState>,
) -> wasmtime::Result<ComponentExportIndex> {
    instance.export(store, "raster-source", "render-frame")
}

/// Typed `render-frame` export.
type RenderFunc<'a> = wasmtime::component::TypedFunc<
    (&'a [wit_types::ParamEntry], i64, wit_types::Size),
    (Result<wit::RasterFrame, wit_types::Diagnostic>,),
>;

fn typed_render<'a>(
    instance: &Bindings,
    store: &mut Store<HostState>,
    export: &ComponentExportIndex,
) -> wasmtime::Result<RenderFunc<'a>> {
    instance.instance.get_typed_func(store, export)
}

/// A store for one call over `pixels` requested pixels: 64 MiB plus 48 bytes per pixel of
/// memory (capped by `raster_memory_bytes`) and `raster_fuel_per_pixel` fuel per pixel on
/// top of the base budget. Also returns the memory ceiling.
fn raster_store(
    engine: &Engine,
    typeset: &Arc<TypesetEngine>,
    limits: SandboxLimits,
    pixels: usize,
) -> (Store<HostState>, usize) {
    let memory = RASTER_MEMORY_PER_PIXEL
        .saturating_mul(pixels)
        .saturating_add(RASTER_BASE_MEMORY)
        .min(limits.raster_memory_bytes);
    let fuel = limits
        .fuel_per_call
        .saturating_add(limits.raster_fuel_per_pixel.saturating_mul(pixels as u64));
    let store = build_store(
        engine,
        WasiCtxBuilder::new().build(),
        Vec::new(),
        Arc::clone(typeset),
        raster_limiter(memory, limits.max_table_elements),
        (fuel, limits.raster_epoch_deadline_ticks),
        limits,
    );
    (store, memory)
}

/// Store limits of a raster call with a `memory` byte ceiling.
pub(crate) fn raster_limiter(memory: usize, max_table_elements: usize) -> StoreLimits {
    StoreLimitsBuilder::new()
        .memory_size(memory)
        .table_elements(max_table_elements)
        .instances(8)
        .memories(1)
        .tables(2)
        .trap_on_grow_failure(true)
        .build()
}

/// LRU of rendered frames, bounded by entry count and by retained pixel bytes.
pub(crate) struct RasterCache {
    entries: LruCache<[u8; 32], RasterFrame>,
    bytes: usize,
    max_bytes: usize,
}

impl RasterCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: LruCache::new(NonZeroUsize::new(max_entries.max(1)).expect("positive")),
            bytes: 0,
            max_bytes,
        }
    }

    /// A cached frame; cloning shares its pixels.
    pub(crate) fn get(&mut self, key: &[u8; 32]) -> Option<RasterFrame> {
        self.entries.get(key).cloned()
    }

    /// Retain `frame`, evicting least recently used frames past the byte budget. A frame
    /// larger than the whole budget is not retained.
    pub(crate) fn put(&mut self, key: [u8; 32], frame: RasterFrame) {
        let size = frame.pixels().len();
        if size > self.max_bytes {
            if let Some(old) = self.entries.pop(&key) {
                self.forget(&old);
            }
            return;
        }
        self.bytes += size;
        if let Some((_, old)) = self.entries.push(key, frame) {
            self.forget(&old);
        }
        while self.bytes > self.max_bytes {
            match self.entries.pop_lru() {
                Some((_, old)) => self.forget(&old),
                None => break,
            }
        }
    }

    fn forget(&mut self, frame: &RasterFrame) {
        self.bytes -= frame.pixels().len();
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32) -> RasterFrame {
        RasterFrame::new(width, 1, vec![0; width as usize * 4]).unwrap()
    }

    fn plugin_frame(width: u32, height: u32, bytes: usize) -> wit::RasterFrame {
        wit::RasterFrame {
            width,
            height,
            pixels: vec![0; bytes],
        }
    }

    /// A plugin frame of the wrong size is rejected as invalid output (which scene
    /// resolution turns into an error clip), never drawn.
    #[test]
    fn wrong_size_plugin_frames_are_invalid_output() {
        let ok = validate_frame(plugin_frame(4, 2, 32), (4, 2)).unwrap();
        assert_eq!(ok.size(), (4, 2));
        for (frame, canvas) in [
            // More pixels than the canvas.
            (plugin_frame(8, 2, 64), (4, 2)),
            // Buffer shorter and longer than width * height * 4.
            (plugin_frame(4, 2, 31), (4, 2)),
            (plugin_frame(4, 2, 36), (4, 2)),
            // Empty.
            (plugin_frame(0, 2, 0), (4, 2)),
        ] {
            let error = validate_frame(frame, canvas).unwrap_err();
            assert!(matches!(error, HostError::InvalidOutput(_)), "{error}");
        }
    }

    #[test]
    fn cache_is_bounded_by_entries_and_bytes() {
        let mut cache = RasterCache::new(3, 40);
        cache.put([1; 32], frame(4));
        cache.put([2; 32], frame(4));
        assert_eq!((cache.len(), cache.bytes()), (2, 32));
        // Replacing a key keeps one entry and its new size.
        cache.put([2; 32], frame(2));
        assert_eq!((cache.len(), cache.bytes()), (2, 24));
        // Past the byte budget the least recently used frame goes first.
        assert!(cache.get(&[1; 32]).is_some());
        cache.put([3; 32], frame(5));
        assert!(cache.get(&[2; 32]).is_none());
        assert_eq!((cache.len(), cache.bytes()), (2, 36));
        // Past the entry budget too.
        cache.put([4; 32], frame(1));
        cache.put([5; 32], frame(1));
        assert_eq!(cache.len(), 3);
        assert!(cache.bytes() <= 40);
        // A frame larger than the budget is not retained and drops a stale entry.
        cache.put([4; 32], frame(11));
        assert!(cache.get(&[4; 32]).is_none());
        cache.clear();
        assert_eq!((cache.len(), cache.bytes()), (0, 0));
    }
}
