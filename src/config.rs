//! Persistent plugin configuration loaded through the SDK `ConfigStore`.

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};

pub const CONFIG_PATH: &str = "clearlag.toml";

pub const DEFAULT_WHITELIST: &[&str] = &[
    "minecraft:nether_star",
    "minecraft:shulker_box",
    "minecraft:villager",
    "minecraft:wandering_trader",
    "minecraft:armor_stand",
    "minecraft:item_frame",
    "minecraft:glow_item_frame",
    "minecraft:painting",
    "minecraft:ender_dragon",
    "minecraft:wither",
    "minecraft:player",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClearLagConfig {
    pub enabled: bool,
    pub sweep_interval_seconds: u64,
    pub warning_seconds: Vec<u64>,
    pub chunk_item_threshold: usize,
    pub chunk_entity_threshold: usize,
    pub protect_named_entities: bool,
    pub protect_tamed_pets: bool,
    pub hotspot_limit: usize,
    pub broadcast_events: bool,
    pub whitelist: Vec<String>,
}

impl Default for ClearLagConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sweep_interval_seconds: 300,
            warning_seconds: vec![60, 10],
            chunk_item_threshold: 64,
            chunk_entity_threshold: 32,
            protect_named_entities: true,
            protect_tamed_pets: true,
            hotspot_limit: 5,
            broadcast_events: true,
            whitelist: DEFAULT_WHITELIST
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
        }
    }
}

/// Lowercases a namespaced identifier and supplies the `minecraft:` namespace when omitted.
#[must_use]
pub fn normalize_key(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.contains(':') {
        trimmed
    } else {
        format!("minecraft:{trimmed}")
    }
}

impl ClearLagConfig {
    /// Clamps numeric fields and canonicalizes the whitelist.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.sweep_interval_seconds = self.sweep_interval_seconds.max(1);
        self.chunk_item_threshold = self.chunk_item_threshold.max(1);
        self.chunk_entity_threshold = self.chunk_entity_threshold.max(1);
        self.hotspot_limit = self.hotspot_limit.max(1);
        self.warning_seconds.retain(|seconds| *seconds > 0);
        self.warning_seconds.sort_unstable_by(|a, b| b.cmp(a));
        self.warning_seconds.dedup();
        self.whitelist = self
            .whitelist
            .iter()
            .map(|id| normalize_key(id))
            .filter(|id| !id.is_empty() && id != "minecraft:")
            .collect();
        self.whitelist.sort();
        self.whitelist.dedup();
        self
    }

    #[must_use]
    pub fn whitelist_contains(&self, id: &str) -> bool {
        let key = normalize_key(id);
        self.whitelist.binary_search(&key).is_ok()
    }
}

/// Loads `clearlag.toml` from the plugin-scoped store, returning defaults when absent.
pub fn load_config(store: &dyn ConfigStore) -> SdkResult<ClearLagConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<ClearLagConfig>(&raw)
            .map(ClearLagConfig::normalized)
            .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}"))),
        None => Ok(ClearLagConfig::default().normalized()),
    }
}

/// Serializes and stores the configuration atomically through `ConfigStore`.
pub fn save_config(store: &dyn ConfigStore, config: &ClearLagConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sunrise_plugin_sdk::config::MemoryConfigStore;

    #[test]
    fn defaults_are_normalized_and_whitelist_sorted() {
        let config = ClearLagConfig::default().normalized();
        assert!(config.enabled);
        assert_eq!(config.sweep_interval_seconds, 300);
        assert_eq!(config.warning_seconds, vec![60, 10]);
        assert!(config.whitelist_contains("nether_star"));
        assert!(config.whitelist_contains("minecraft:shulker_box"));
        assert!(config.whitelist.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn normalize_clamps_and_dedups_fields() -> SdkResult<()> {
        let config = ClearLagConfig {
            sweep_interval_seconds: 0,
            warning_seconds: vec![10, 0, 60, 10],
            chunk_item_threshold: 0,
            chunk_entity_threshold: 0,
            hotspot_limit: 0,
            whitelist: vec![
                " DIAMOND ".to_owned(),
                "minecraft:diamond".to_owned(),
                "custom:Thing".to_owned(),
            ],
            ..ClearLagConfig::default()
        }
        .normalized();
        assert_eq!(config.sweep_interval_seconds, 1);
        assert_eq!(config.warning_seconds, vec![60, 10]);
        assert_eq!(config.chunk_item_threshold, 1);
        assert_eq!(config.chunk_entity_threshold, 1);
        assert_eq!(config.hotspot_limit, 1);
        assert_eq!(
            config.whitelist,
            vec!["custom:thing".to_owned(), "minecraft:diamond".to_owned()]
        );
        Ok(())
    }

    #[test]
    fn load_and_save_round_trip_through_config_store() -> SdkResult<()> {
        let store = MemoryConfigStore::new();
        let loaded = load_config(&store)?;
        assert_eq!(loaded, ClearLagConfig::default().normalized());

        let custom = ClearLagConfig {
            sweep_interval_seconds: 45,
            warning_seconds: vec![15, 5],
            chunk_item_threshold: 12,
            whitelist: vec!["minecraft:diamond".to_owned()],
            ..ClearLagConfig::default()
        };
        save_config(&store, &custom)?;
        let reloaded = load_config(&store)?;
        assert_eq!(reloaded.sweep_interval_seconds, 45);
        assert_eq!(reloaded.warning_seconds, vec![15, 5]);
        assert_eq!(reloaded.chunk_item_threshold, 12);
        assert!(reloaded.whitelist_contains("diamond"));
        Ok(())
    }

    #[test]
    fn malformed_config_reports_config_error() {
        let store = MemoryConfigStore::new();
        let result = store.save_raw(CONFIG_PATH, "sweep_interval_seconds = \"oops\"");
        assert!(result.is_ok());
        assert!(matches!(load_config(&store), Err(SdkError::ConfigError(_))));
    }
}
