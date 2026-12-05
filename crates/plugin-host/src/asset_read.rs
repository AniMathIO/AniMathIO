//! Opt-in, bounded reads of project assets (API 1.5 `asset-read`).
//!
//! A raster-source plugin that declares the `asset-read` capability may call `read-asset`
//! during `render-frame`. The host grants each call only the assets that an `asset-ref`
//! parameter of that call names, so a plugin sees exactly the files the user picked for the
//! clip. Per-asset, per-call byte and per-call read caps apply. Every byte read adds fuel
//! and memory headroom to the running call, so parsing a model gets a budget that scales
//! with its size while the canvas-scaled budget stays the floor.

use std::collections::BTreeMap;

use animathio_core::{AssetBytes, AssetId, AssetMap};
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, StoreContextMut};

use crate::{HostState, SandboxLimits, diagnostic, wit_types};

/// The interface name the host links. Wasmtime's semver matching also satisfies later
/// 1.x patch imports of the same interface.
const INTERFACE: &str = "animathio:plugin/asset-read@1.5.0";
/// Import-name prefix shared by every version of the interface.
const IMPORT_PREFIX: &str = "animathio:plugin/asset-read@";
/// Memory headroom added per byte read: the bytes in guest memory plus a parsed copy.
const MEMORY_PER_BYTE: usize = 2;

/// Assets and remaining budget for `read-asset` during one raster call.
pub(crate) struct AssetGrant {
    /// Every asset id an `asset-ref` parameter of the call names, with its bytes when the
    /// project holds them.
    assets: BTreeMap<String, Option<AssetBytes>>,
    max_file: u64,
    remaining_bytes: u64,
    remaining_reads: usize,
    fuel_per_byte: u64,
    /// The call's current memory ceiling, raised as assets are read.
    memory: usize,
    memory_cap: usize,
    max_table_elements: usize,
}

impl AssetGrant {
    /// Grant the assets named by the `asset-ref` values in `params`, looked up in `assets`.
    pub(crate) fn new(
        params: &[wit_types::ParamEntry],
        assets: &AssetMap,
        limits: &SandboxLimits,
    ) -> Self {
        let mut granted = BTreeMap::new();
        for entry in params {
            let wit_types::ParamValue::AssetRef(id) = &entry.value else {
                continue;
            };
            let bytes = AssetId::try_from(id.clone())
                .ok()
                .and_then(|id| assets.get(&id).cloned());
            if !id.is_empty() {
                granted.insert(id.clone(), bytes);
            }
        }
        Self {
            assets: granted,
            max_file: limits.max_asset_read_bytes,
            remaining_bytes: limits.max_asset_read_total_bytes,
            remaining_reads: limits.max_asset_reads,
            fuel_per_byte: limits.asset_read_fuel_per_byte,
            memory: 0,
            memory_cap: limits.raster_memory_bytes,
            max_table_elements: limits.max_table_elements,
        }
    }

    /// Record the memory ceiling the call's store starts with.
    pub(crate) fn set_initial_memory(&mut self, memory: usize) {
        self.memory = memory;
    }

    /// Mix which granted assets the project holds into a frame cache key. Asset ids are
    /// content hashes and already part of the parameters, so only presence can change the
    /// frame: a plugin may draw a placeholder for a missing asset, and that frame must not
    /// be served once the asset arrives.
    pub(crate) fn cache_key(&self, key: [u8; 32]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        hasher.update(b"asset-read");
        for (id, bytes) in &self.assets {
            hasher.update(id.as_bytes());
            hasher.update(&[u8::from(bytes.is_some())]);
        }
        *hasher.finalize().as_bytes()
    }

    /// Read one asset, charging the call's read budget.
    fn read(&mut self, id: &str) -> Result<Vec<u8>, wit_types::Diagnostic> {
        if self.remaining_reads == 0 {
            return Err(diagnostic("limit-exceeded", "too many read-asset calls"));
        }
        self.remaining_reads -= 1;
        let Some(entry) = self.assets.get(id) else {
            return Err(diagnostic(
                "invalid-input",
                format!(
                    "asset {:?} is not named by an asset-ref parameter of this call",
                    crate::truncate_utf8(id, 80)
                ),
            ));
        };
        let Some(bytes) = entry else {
            return Err(diagnostic(
                "invalid-input",
                format!("asset {id} is not in the project"),
            ));
        };
        let len = bytes.len();
        if len > self.max_file {
            return Err(diagnostic(
                "limit-exceeded",
                format!("asset {id} is {len} bytes (maximum {})", self.max_file),
            ));
        }
        if len > self.remaining_bytes {
            return Err(diagnostic(
                "limit-exceeded",
                "asset reads exceed the per-call byte budget",
            ));
        }
        // Bounded by max_file above, which the host chose to fit in memory.
        let mut buffer = vec![0; usize::try_from(len).unwrap_or(usize::MAX)];
        match bytes.in_memory() {
            Some(shared) => buffer.copy_from_slice(shared),
            None => bytes.read_exact_at(0, &mut buffer).map_err(|error| {
                diagnostic(
                    "service-failed",
                    format!("asset {id} could not be read: {error}"),
                )
            })?,
        }
        self.remaining_bytes -= len;
        self.memory = self
            .memory
            .saturating_add(buffer.len().saturating_mul(MEMORY_PER_BYTE))
            .min(self.memory_cap);
        Ok(buffer)
    }
}

/// Link `read-asset` for every store. Without a grant (any call but a raster render of a
/// plugin that declared the capability) every read fails with `invalid-input`.
pub(crate) fn add_to_linker(linker: &mut Linker<HostState>) -> wasmtime::Result<()> {
    linker.instance(INTERFACE)?.func_wrap(
        "read-asset",
        |mut store: StoreContextMut<'_, HostState>, (id,): (String,)| {
            let state = store.data_mut();
            let Some(grant) = state.asset_grant.as_mut() else {
                return Ok((Err(diagnostic(
                    "invalid-input",
                    "no assets are granted to this call",
                )),));
            };
            let result = grant.read(&id);
            if let Ok(bytes) = &result {
                let fuel = grant.fuel_per_byte.saturating_mul(bytes.len() as u64);
                let limiter = crate::raster::raster_limiter(grant.memory, grant.max_table_elements);
                state.limiter = limiter;
                let remaining = store.get_fuel()?;
                store.set_fuel(remaining.saturating_add(fuel))?;
            }
            Ok((result,))
        },
    )
}

/// Whether `component` imports any version of the `asset-read` interface.
pub(crate) fn imports_asset_read(component: &Component, engine: &Engine) -> bool {
    component
        .component_type()
        .imports(engine)
        .any(|(name, _)| name.starts_with(IMPORT_PREFIX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> wit_types::ParamEntry {
        wit_types::ParamEntry {
            id: "model".into(),
            value: wit_types::ParamValue::AssetRef(id.into()),
        }
    }

    fn grant(assets: &AssetMap, ids: &[&str], limits: SandboxLimits) -> AssetGrant {
        let params: Vec<_> = ids.iter().map(|id| entry(id)).collect();
        AssetGrant::new(&params, assets, &limits)
    }

    #[test]
    fn reads_only_named_assets_within_caps() {
        let small = b"small asset".to_vec();
        let big = vec![7_u8; 64];
        let other = b"not referenced".to_vec();
        let mut assets = AssetMap::new();
        for bytes in [&small, &big, &other] {
            assets.insert(AssetId::of(bytes), bytes.clone().into());
        }
        let (small_id, big_id, other_id) = (
            AssetId::of(&small).as_str().to_owned(),
            AssetId::of(&big).as_str().to_owned(),
            AssetId::of(&other).as_str().to_owned(),
        );
        let missing_id = AssetId::of(b"missing").as_str().to_owned();
        let limits = SandboxLimits {
            max_asset_read_bytes: 32,
            max_asset_read_total_bytes: 40,
            max_asset_reads: 5,
            ..SandboxLimits::default()
        };
        let mut grant = grant(&assets, &[&small_id, &big_id, &missing_id], limits);
        grant.set_initial_memory(1000);

        assert_eq!(grant.read(&small_id).unwrap(), small);
        assert_eq!(grant.memory, 1000 + 2 * small.len());
        // Larger than the per-asset cap.
        assert_eq!(grant.read(&big_id).unwrap_err().code, "limit-exceeded");
        // In the project but not named by a parameter, or named but not in the project.
        assert_eq!(grant.read(&other_id).unwrap_err().code, "invalid-input");
        assert_eq!(grant.read(&missing_id).unwrap_err().code, "invalid-input");
        // Second read of the same asset passes the per-call byte budget (11 + 11 <= 40).
        assert_eq!(grant.read(&small_id).unwrap(), small);
        // Read count is exhausted after five calls, failed ones included.
        assert_eq!(grant.read(&small_id).unwrap_err().code, "limit-exceeded");

        let mut tight = self::grant(
            &assets,
            &[&small_id],
            SandboxLimits {
                max_asset_read_total_bytes: 15,
                ..SandboxLimits::default()
            },
        );
        tight.read(&small_id).unwrap();
        assert_eq!(tight.read(&small_id).unwrap_err().code, "limit-exceeded");
    }

    #[test]
    fn memory_headroom_is_capped() {
        let bytes = vec![1_u8; 100];
        let mut assets = AssetMap::new();
        assets.insert(AssetId::of(&bytes), bytes.clone().into());
        let id = AssetId::of(&bytes).as_str().to_owned();
        let mut grant = grant(
            &assets,
            &[&id],
            SandboxLimits {
                raster_memory_bytes: 150,
                ..SandboxLimits::default()
            },
        );
        grant.set_initial_memory(100);
        grant.read(&id).unwrap();
        assert_eq!(grant.memory, 150);
    }

    #[test]
    fn cache_key_tracks_asset_presence() {
        let bytes = b"model".to_vec();
        let id = AssetId::of(&bytes).as_str().to_owned();
        let mut assets = AssetMap::new();
        let absent = grant(&assets, &[&id], SandboxLimits::default()).cache_key([0; 32]);
        assets.insert(AssetId::of(&bytes), bytes.into());
        let present = grant(&assets, &[&id], SandboxLimits::default()).cache_key([0; 32]);
        assert_ne!(absent, present);
        assert_eq!(
            present,
            grant(&assets, &[&id], SandboxLimits::default()).cache_key([0; 32])
        );
    }
}
