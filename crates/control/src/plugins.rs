//! The plugin inventory: `plugins.list`.
//!
//! Read-only. It reports the bundled first-party plugins that are loaded and every installed
//! community plugin with its enabled flag, together with the global community switch.
//! Installing, enabling and removing plugins is deliberately not part of the control protocol:
//! those are user actions in the editor and the CLI (`animathio-cli plugins ...`).

use animathio_plugin_api::{InspectorParam, PluginKind};
use animathio_plugin_host::{CommunityStore, PluginHost};
use serde::{Deserialize, Serialize};

/// Where a plugin comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginSource {
    /// Shipped with `AniMathIO` or supplied through `ANIMATHIO_PLUGIN_DIR`; always enabled.
    Bundled,
    /// Installed in the per-user folder; runs only when the user enabled it.
    Community,
}

/// One plugin in the inventory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    /// Plugin id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Plugin version.
    pub version: String,
    /// Description from the manifest.
    pub description: String,
    /// Plugin kinds (`clip-source`, `effect`, ...).
    pub kinds: Vec<String>,
    /// Bundled or community.
    pub source: PluginSource,
    /// Whether the plugin is enabled (bundled plugins always are).
    pub enabled: bool,
    /// Whether the plugin is loaded into the running host right now.
    pub loaded: bool,
}

/// The answer of `plugins.list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginsListing {
    /// The global community plugins switch.
    pub community_enabled: bool,
    /// Plugins sorted by id.
    pub plugins: Vec<PluginInfo>,
}

/// Build the inventory from the loaded `host` and the community `store`.
#[must_use]
pub fn plugins_listing(
    host: Option<&PluginHost>,
    store: Option<&CommunityStore>,
) -> PluginsListing {
    let mut plugins = Vec::new();
    if let Some(host) = host {
        for id in host.loaded_plugin_ids() {
            let Some(plugin) = host.get_plugin(&id) else {
                continue;
            };
            let community = host.is_community_plugin(&id);
            let manifest = &plugin.manifest;
            plugins.push(PluginInfo {
                id: id.clone(),
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                description: manifest.description.clone(),
                kinds: manifest
                    .kinds
                    .iter()
                    .map(|k| k.as_str().to_owned())
                    .collect(),
                source: if community {
                    PluginSource::Community
                } else {
                    PluginSource::Bundled
                },
                enabled: true,
                loaded: true,
            });
        }
    }
    let mut community_enabled = false;
    if let Some(store) = store {
        community_enabled = store.settings().enabled;
        for installed in store.list().0 {
            if let Some(known) = plugins.iter_mut().find(|p| p.id == installed.id) {
                // Loaded community plugin: keep the loaded entry, record the flag.
                if known.source == PluginSource::Community {
                    known.enabled = installed.enabled;
                }
                continue;
            }
            plugins.push(PluginInfo {
                id: installed.id,
                name: installed.name,
                version: installed.version,
                description: installed.description,
                kinds: installed.kinds,
                source: PluginSource::Community,
                enabled: installed.enabled,
                loaded: false,
            });
        }
    }
    plugins.sort_by(|a, b| a.id.cmp(&b.id));
    PluginsListing {
        community_enabled,
        plugins,
    }
}

/// One typed field of a math-panel object kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MathObjectFieldInfo {
    /// Field key passed in `fields` when adding a math object.
    pub id: String,
    /// Human-readable label with units.
    pub label: String,
    /// True for finite numeric fields; false for text/expression fields.
    pub numeric: bool,
    /// Default value when omitted.
    pub default: String,
}

/// One typed object kind from the Math panel (`add_math_object`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MathObjectKindInfo {
    /// Kind identifier (`latex`, `text`, `point`, ...).
    pub kind: crate::MathObjectKind,
    /// Display name.
    pub label: String,
    /// Default hex color (`#RRGGBB`).
    pub default_color: String,
    /// Editable fields for this kind.
    pub fields: Vec<MathObjectFieldInfo>,
}

/// One loaded element plugin (`clip-source` or `raster-source`) and its parameter schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ElementPluginInfo {
    /// Plugin identifier (e.g. `org.animathio.math-3d`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Plugin manifest description.
    pub description: String,
    /// Execution kinds (`clip-source` or `raster-source`).
    pub kinds: Vec<String>,
    /// Inspector parameter schema exposed by the plugin.
    pub params: Vec<InspectorParam>,
}

/// Answer of `elements.list`: typed math objects plus loaded element plugins.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ElementKindsListing {
    /// Typed object kinds from the Math panel (`add_math_object`).
    pub math_objects: Vec<MathObjectKindInfo>,
    /// Loaded `clip-source` and `raster-source` plugins with their parameter schemas.
    pub plugins: Vec<ElementPluginInfo>,
}

/// Build the library element inventory from `host`.
#[must_use]
pub fn element_kinds_listing(host: Option<&PluginHost>) -> ElementKindsListing {
    let math_objects = crate::MathObjectKind::ALL
        .into_iter()
        .map(|kind| {
            let draft = crate::MathObjectDraft::new(kind);
            let fields = draft
                .specs()
                .into_iter()
                .map(|field| MathObjectFieldInfo {
                    id: field.id.to_owned(),
                    label: field.label.to_owned(),
                    numeric: field.numeric,
                    default: field.default.to_owned(),
                })
                .collect();
            MathObjectKindInfo {
                kind,
                label: kind.label().to_owned(),
                default_color: draft.color,
                fields,
            }
        })
        .collect();
    let mut plugins = Vec::new();
    if let Some(host) = host {
        for id in host.loaded_plugin_ids() {
            let Some(plugin) = host.get_plugin(&id) else {
                continue;
            };
            if !plugin
                .manifest
                .kinds
                .iter()
                .any(|k| matches!(k, PluginKind::ClipSource | PluginKind::RasterSource))
            {
                continue;
            }
            plugins.push(ElementPluginInfo {
                id,
                name: plugin.manifest.name.clone(),
                description: plugin.manifest.description.clone(),
                kinds: plugin
                    .manifest
                    .kinds
                    .iter()
                    .map(|k| k.as_str().to_owned())
                    .collect(),
                params: plugin.inspector_schema.params.clone(),
            });
        }
    }
    plugins.sort_by(|a, b| a.id.cmp(&b.id));
    ElementKindsListing {
        math_objects,
        plugins,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &[u8] = include_bytes!("../../plugin-host/tests/fixtures/hello-1.0.0.amplugin");

    #[test]
    fn listing_reports_installed_community_plugins_and_the_switch() {
        let root = tempfile::tempdir().unwrap();
        let store = CommunityStore::new(
            root.path().join("plugins"),
            root.path().join("community-plugins.json"),
        );
        let empty = plugins_listing(None, Some(&store));
        assert!(!empty.community_enabled && empty.plugins.is_empty());

        store.install_bytes(HELLO, None, false).unwrap();
        let listing = plugins_listing(None, Some(&store));
        let [plugin] = listing.plugins.as_slice() else {
            panic!("one plugin: {listing:?}");
        };
        assert_eq!(plugin.id, "com.example.hello");
        assert_eq!(plugin.source, PluginSource::Community);
        assert!(!plugin.enabled && !plugin.loaded);

        store.set_plugin_enabled("com.example.hello", true).unwrap();
        store.set_enabled(true).unwrap();
        let mut host = PluginHost::new(root.path().join("cache")).unwrap();
        host.sync_community_plugins(&store);
        let listing = plugins_listing(Some(&host), Some(&store));
        assert!(listing.community_enabled);
        assert!(listing.plugins[0].enabled && listing.plugins[0].loaded);
        assert_eq!(listing.plugins[0].source, PluginSource::Community);
    }
}
