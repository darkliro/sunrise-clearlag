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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClearLagConfig {
    pub enabled: bool,
    pub sweep_interval_seconds: u64,
    pub warning_seconds: Vec<u64>,
    pub chunk_item_threshold: usize,
    pub chunk_entity_threshold: usize,
    pub protect_named_entities: bool,
    pub protect_tamed_pets: bool,
    pub protect_scoreboard_tagged: bool,
    pub protected_item_tags: Vec<String>,
    pub hotspot_limit: usize,
    pub broadcast_events: bool,
    pub max_removals_per_tick: usize,
    pub adaptive_thresholds: bool,
    pub adaptive_tps_threshold: f64,
    pub adaptive_min_factor: f64,
    pub clearable_modded_mobs: Vec<String>,
    pub whitelist: Vec<String>,
    #[serde(default)]
    pub exempt_worlds: Vec<String>,
    #[serde(default)]
    pub exempt_regions: Vec<String>,
    #[serde(default = "default_emergency_tps_threshold")]
    pub emergency_tps_threshold: f64,
    #[serde(default = "default_emergency_cooldown_seconds")]
    pub emergency_cooldown_seconds: u64,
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
            protect_scoreboard_tagged: true,
            protected_item_tags: Vec::new(),
            hotspot_limit: 5,
            broadcast_events: true,
            max_removals_per_tick: 128,
            adaptive_thresholds: true,
            adaptive_tps_threshold: 18.0,
            adaptive_min_factor: 0.5,
            clearable_modded_mobs: Vec::new(),
            whitelist: DEFAULT_WHITELIST
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
            exempt_worlds: Vec::new(),
            exempt_regions: Vec::new(),
            emergency_tps_threshold: default_emergency_tps_threshold(),
            emergency_cooldown_seconds: default_emergency_cooldown_seconds(),
        }
    }
}

fn default_emergency_tps_threshold() -> f64 {
    15.0
}

fn default_emergency_cooldown_seconds() -> u64 {
    30
}

/// Parses `<world>:<min_x>,<min_z>,<max_x>,<max_z>` in chunk coordinates.
#[must_use]
pub fn parse_exempt_region(raw: &str) -> Option<(String, i32, i32, i32, i32)> {
    let (world, coords) = raw.trim().split_once(':')?;
    let world = world.trim().to_ascii_lowercase();
    if world.is_empty() || world.chars().any(char::is_control) {
        return None;
    }
    let mut parts = coords.split(',');
    let a = parts.next()?.trim().parse::<i32>().ok()?;
    let b = parts.next()?.trim().parse::<i32>().ok()?;
    let c = parts.next()?.trim().parse::<i32>().ok()?;
    let d = parts.next()?.trim().parse::<i32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((world, a.min(c), b.min(d), a.max(c), b.max(d)))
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

/// Normalizes a registry tag key, accepting an optional leading `#`.
#[must_use]
pub fn normalize_tag_key(raw: &str) -> String {
    normalize_key(raw.trim().trim_start_matches('#'))
}

fn normalized_list(entries: Vec<String>) -> Vec<String> {
    let mut normalized: Vec<String> = entries
        .iter()
        .map(|id| normalize_key(id))
        .filter(|id| !id.is_empty() && id != "minecraft:")
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

fn normalized_tag_list(entries: Vec<String>) -> Vec<String> {
    let mut normalized: Vec<String> = entries
        .iter()
        .map(|id| normalize_tag_key(id))
        .filter(|id| !id.is_empty() && id != "minecraft:")
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

fn list_contains(entries: &[String], id: &str) -> bool {
    let key = normalize_key(id);
    if entries.binary_search(&key).is_ok() {
        return true;
    }
    let Some((namespace, _)) = key.split_once(':') else {
        return false;
    };
    let wildcard = format!("{namespace}:*");
    entries.binary_search(&wildcard).is_ok()
}

impl ClearLagConfig {
    /// Clamps numeric fields and canonicalizes the whitelist and modded-mob lists.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.sweep_interval_seconds = self.sweep_interval_seconds.max(1);
        self.chunk_item_threshold = self.chunk_item_threshold.max(1);
        self.chunk_entity_threshold = self.chunk_entity_threshold.max(1);
        self.hotspot_limit = self.hotspot_limit.max(1);
        self.max_removals_per_tick = self.max_removals_per_tick.max(1);
        self.warning_seconds.retain(|seconds| *seconds > 0);
        self.warning_seconds.sort_unstable_by(|a, b| b.cmp(a));
        self.warning_seconds.dedup();
        if !self.adaptive_tps_threshold.is_finite() || self.adaptive_tps_threshold <= 0.0 {
            self.adaptive_tps_threshold = 18.0;
        }
        self.adaptive_tps_threshold = self.adaptive_tps_threshold.clamp(1.0, 20.0);
        if !self.adaptive_min_factor.is_finite() || self.adaptive_min_factor <= 0.0 {
            self.adaptive_min_factor = 0.5;
        }
        self.adaptive_min_factor = self.adaptive_min_factor.clamp(0.1, 1.0);
        self.protected_item_tags = normalized_tag_list(self.protected_item_tags);
        self.whitelist = normalized_list(self.whitelist);
        self.clearable_modded_mobs = normalized_list(self.clearable_modded_mobs);
        let mut worlds: Vec<String> = self
            .exempt_worlds
            .into_iter()
            .map(|world| world.trim().to_ascii_lowercase())
            .filter(|world| !world.is_empty() && !world.chars().any(char::is_control))
            .collect();
        worlds.sort();
        worlds.dedup();
        self.exempt_worlds = worlds;
        let mut regions: Vec<String> = self
            .exempt_regions
            .iter()
            .filter_map(|raw| parse_exempt_region(raw))
            .map(|(world, min_x, min_z, max_x, max_z)| {
                format!("{world}:{min_x},{min_z},{max_x},{max_z}")
            })
            .collect();
        regions.sort();
        regions.dedup();
        self.exempt_regions = regions;
        if !self.emergency_tps_threshold.is_finite() || self.emergency_tps_threshold <= 0.0 {
            self.emergency_tps_threshold = default_emergency_tps_threshold();
        }
        self.emergency_tps_threshold = self.emergency_tps_threshold.clamp(1.0, 20.0);
        self.emergency_cooldown_seconds = self.emergency_cooldown_seconds.max(1);
        self
    }

    #[must_use]
    pub fn is_exempt(&self, world: &str, chunk_x: i32, chunk_z: i32) -> bool {
        let world = world.trim().to_ascii_lowercase();
        if self.exempt_worlds.iter().any(|entry| entry == &world) {
            return true;
        }
        self.exempt_regions.iter().any(|raw| {
            parse_exempt_region(raw).is_some_and(|(rw, min_x, min_z, max_x, max_z)| {
                rw == world
                    && (min_x..=max_x).contains(&chunk_x)
                    && (min_z..=max_z).contains(&chunk_z)
            })
        })
    }

    #[must_use]
    pub fn whitelist_contains(&self, id: &str) -> bool {
        list_contains(&self.whitelist, id)
    }

    #[must_use]
    pub fn clearable_modded_contains(&self, id: &str) -> bool {
        list_contains(&self.clearable_modded_mobs, id)
    }

    #[must_use]
    pub fn protected_item_tag_contains(&self, tag: &str) -> bool {
        list_contains(&self.protected_item_tags, &normalize_tag_key(tag))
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
        assert_eq!(config.max_removals_per_tick, 128);
        assert!(config.clearable_modded_mobs.is_empty());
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
            max_removals_per_tick: 0,
            clearable_modded_mobs: vec![" GREGTECH:* ".to_owned(), "gregtech:*".to_owned()],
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
        assert_eq!(config.max_removals_per_tick, 1);
        assert_eq!(config.clearable_modded_mobs, vec!["gregtech:*".to_owned()]);
        assert_eq!(
            config.whitelist,
            vec!["custom:thing".to_owned(), "minecraft:diamond".to_owned()]
        );
        Ok(())
    }

    #[test]
    fn namespace_wildcards_match_whole_namespace() {
        let config = ClearLagConfig {
            whitelist: vec!["gregtech:*".to_owned(), "minecraft:diamond".to_owned()],
            clearable_modded_mobs: vec!["create:*".to_owned()],
            ..ClearLagConfig::default()
        }
        .normalized();
        assert!(config.whitelist_contains("gregtech:ore"));
        assert!(config.whitelist_contains("GREGTECH:INGOT"));
        assert!(config.whitelist_contains("gregtech:*"));
        assert!(config.whitelist_contains("minecraft:diamond"));
        assert!(!config.whitelist_contains("minecraft:stone"));
        assert!(!config.whitelist_contains("create:contraption"));
        assert!(config.clearable_modded_contains("create:zombie"));
        assert!(!config.clearable_modded_contains("gregtech:monster"));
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
    fn adaptive_fields_and_protected_tags_are_normalized() {
        let config = ClearLagConfig {
            adaptive_tps_threshold: 0.0,
            adaptive_min_factor: -3.0,
            protected_item_tags: vec![
                " #Minecraft:Swords ".to_owned(),
                "minecraft:swords".to_owned(),
                "axes".to_owned(),
            ],
            ..ClearLagConfig::default()
        }
        .normalized();
        assert_eq!(config.adaptive_tps_threshold, 18.0);
        assert_eq!(config.adaptive_min_factor, 0.5);
        assert_eq!(
            config.protected_item_tags,
            vec!["minecraft:axes".to_owned(), "minecraft:swords".to_owned()]
        );
        assert!(config.protected_item_tag_contains("minecraft:swords"));
        assert!(config.protected_item_tag_contains("#minecraft:axes"));

        let clamped = ClearLagConfig {
            adaptive_tps_threshold: 99.0,
            adaptive_min_factor: 5.0,
            ..ClearLagConfig::default()
        }
        .normalized();
        assert_eq!(clamped.adaptive_tps_threshold, 20.0);
        assert_eq!(clamped.adaptive_min_factor, 1.0);
    }

    #[test]
    fn malformed_config_reports_config_error() {
        let store = MemoryConfigStore::new();
        let result = store.save_raw(CONFIG_PATH, "sweep_interval_seconds = \"oops\"");
        assert!(result.is_ok());
        assert!(matches!(load_config(&store), Err(SdkError::ConfigError(_))));
    }
}
