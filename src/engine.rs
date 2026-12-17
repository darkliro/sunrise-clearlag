//! Pure smart-sweep engine: entity classification, whitelist protection and hotspot planning.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::{ClearLagConfig, normalize_key};

pub const CLEARLAG_PREFIX: &str = "[ClearLag]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepTarget {
    Items,
    Mobs,
    All,
}

impl SweepTarget {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "items" | "item" => Some(Self::Items),
            "mobs" | "mob" | "entities" | "entity" => Some(Self::Mobs),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Items => "items",
            Self::Mobs => "mobs",
            Self::All => "all",
        }
    }

    #[must_use]
    pub fn matches(self, info: &EntityInfo) -> bool {
        match self {
            Self::Items => info.is_item(),
            Self::Mobs => info.is_mob(),
            Self::All => info.is_item() || info.is_mob(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChunkKey {
    pub world: String,
    pub x: i32,
    pub z: i32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EntityInfo {
    pub id: u64,
    pub kind: String,
    pub world: String,
    pub chunk_x: i32,
    pub chunk_z: i32,
    pub item_key: Option<String>,
    pub named: bool,
    pub tamed: bool,
}

impl EntityInfo {
    #[must_use]
    pub fn new(
        id: u64,
        kind: impl Into<String>,
        world: impl Into<String>,
        chunk_x: i32,
        chunk_z: i32,
    ) -> Self {
        Self {
            id,
            kind: normalize_key(&kind.into()),
            world: world.into().trim().to_ascii_lowercase(),
            chunk_x,
            chunk_z,
            item_key: None,
            named: false,
            tamed: false,
        }
    }

    #[must_use]
    pub fn with_item_key(mut self, item_key: impl Into<String>) -> Self {
        self.item_key = Some(normalize_key(&item_key.into()));
        self
    }

    #[must_use]
    pub const fn with_named(mut self, named: bool) -> Self {
        self.named = named;
        self
    }

    #[must_use]
    pub const fn with_tamed(mut self, tamed: bool) -> Self {
        self.tamed = tamed;
        self
    }

    #[must_use]
    pub fn chunk_key(&self) -> ChunkKey {
        ChunkKey {
            world: self.world.clone(),
            x: self.chunk_x,
            z: self.chunk_z,
        }
    }

    #[must_use]
    pub fn is_item(&self) -> bool {
        normalize_key(&self.kind) == "minecraft:item"
    }

    #[must_use]
    pub fn is_mob(&self) -> bool {
        !self.is_item() && !is_technical_kind(&self.kind)
    }
}

/// Technical, projectile, vehicle and display entities are never counted as mobs.
#[must_use]
pub fn is_technical_kind(kind: &str) -> bool {
    let normalized = normalize_key(kind);
    let key = normalized.strip_prefix("minecraft:").unwrap_or(&normalized);
    matches!(
        key,
        "player"
            | "armor_stand"
            | "item_frame"
            | "glow_item_frame"
            | "painting"
            | "leash_knot"
            | "end_crystal"
            | "experience_orb"
            | "lightning_bolt"
            | "area_effect_cloud"
            | "marker"
            | "interaction"
            | "display"
            | "text_display"
            | "block_display"
            | "item_display"
            | "falling_block"
            | "fishing_bobber"
            | "evoker_fangs"
            | "eye_of_ender"
            | "firework_rocket"
            | "tnt"
            | "wind_charge"
            | "breeze_wind_charge"
            | "dragon_fireball"
            | "wither_skull"
            | "shulker_bullet"
            | "llama_spit"
            | "arrow"
            | "spectral_arrow"
            | "snowball"
            | "egg"
            | "ender_pearl"
            | "experience_bottle"
            | "potion"
            | "trident"
    ) || key.ends_with("_arrow")
        || key.ends_with("_boat")
        || key.ends_with("_chest_boat")
        || key.ends_with("_minecart")
        || key.ends_with("_fireball")
        || key.ends_with("_projectile")
        || key.ends_with("_potion")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkStats {
    pub world: String,
    pub x: i32,
    pub z: i32,
    pub items: usize,
    pub mobs: usize,
    pub entities: usize,
    pub protected: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub total_items: usize,
    pub total_mobs: usize,
    pub total_entities: usize,
    pub protected_entities: usize,
    pub chunks: Vec<ChunkStats>,
    pub hotspots: Vec<ChunkStats>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepReport {
    pub target: SweepTarget,
    pub smart: bool,
    pub scanned: usize,
    pub removed_items: usize,
    pub removed_mobs: usize,
    pub protected_skipped: usize,
    pub chunks_affected: usize,
}

impl SweepReport {
    #[must_use]
    pub const fn removed_total(&self) -> usize {
        self.removed_items + self.removed_mobs
    }
}

pub struct ClearLagEngine {
    config: ClearLagConfig,
    tracked: BTreeMap<u64, EntityInfo>,
}

impl ClearLagEngine {
    #[must_use]
    pub fn new(config: ClearLagConfig) -> Self {
        Self {
            config: config.normalized(),
            tracked: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn config(&self) -> &ClearLagConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: ClearLagConfig) {
        self.config = config.normalized();
    }

    #[must_use]
    pub fn tracked_count(&self) -> usize {
        self.tracked.len()
    }

    pub fn observe_spawn(&mut self, info: EntityInfo) {
        self.tracked.insert(info.id, info);
    }

    pub fn observe_death(&mut self, id: u64) {
        self.tracked.remove(&id);
    }

    pub fn forget_chunk(&mut self, world: &str, chunk_x: i32, chunk_z: i32) {
        let world = world.trim().to_ascii_lowercase();
        self.tracked.retain(|_, info| {
            !(info.world == world && info.chunk_x == chunk_x && info.chunk_z == chunk_z)
        });
    }

    /// Replaces the tracked set with an authoritative scan of the loaded worlds.
    pub fn refresh(&mut self, infos: Vec<EntityInfo>) {
        self.tracked = infos.into_iter().map(|info| (info.id, info)).collect();
    }

    /// Applies the configured whitelist, named/tamed protection and player guard.
    #[must_use]
    pub fn is_protected(&self, info: &EntityInfo) -> bool {
        let kind = normalize_key(&info.kind);
        if kind == "minecraft:player" {
            return true;
        }
        if self.config.whitelist_contains(&kind) {
            return true;
        }
        if info.is_item()
            && let Some(item_key) = &info.item_key
            && self.config.whitelist_contains(item_key)
        {
            return true;
        }
        if self.config.protect_named_entities && info.named {
            return true;
        }
        if self.config.protect_tamed_pets && info.tamed {
            return true;
        }
        false
    }

    fn chunk_stats(&self) -> BTreeMap<ChunkKey, ChunkStats> {
        let mut chunks: BTreeMap<ChunkKey, ChunkStats> = BTreeMap::new();
        for info in self.tracked.values() {
            let key = info.chunk_key();
            let stats = chunks.entry(key).or_insert_with(|| ChunkStats {
                world: info.world.clone(),
                x: info.chunk_x,
                z: info.chunk_z,
                ..ChunkStats::default()
            });
            stats.entities += 1;
            if info.is_item() {
                stats.items += 1;
            } else if info.is_mob() {
                stats.mobs += 1;
            }
            if self.is_protected(info) {
                stats.protected += 1;
            }
        }
        chunks
    }

    fn is_hotspot(&self, stats: &ChunkStats, target: SweepTarget) -> bool {
        match target {
            SweepTarget::Items => stats.items >= self.config.chunk_item_threshold,
            SweepTarget::Mobs => stats.mobs >= self.config.chunk_entity_threshold,
            SweepTarget::All => {
                stats.items >= self.config.chunk_item_threshold
                    || stats.mobs >= self.config.chunk_entity_threshold
            }
        }
    }

    #[must_use]
    pub fn hotspot_chunks(&self, target: SweepTarget, smart: bool) -> BTreeSet<ChunkKey> {
        let chunks = self.chunk_stats();
        if smart {
            chunks
                .iter()
                .filter(|(_, stats)| self.is_hotspot(stats, target))
                .map(|(key, _)| key.clone())
                .collect()
        } else {
            chunks.keys().cloned().collect()
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let chunks_map = self.chunk_stats();
        let mut chunks: Vec<ChunkStats> = chunks_map.values().cloned().collect();
        let mut hotspots: Vec<ChunkStats> = chunks
            .iter()
            .filter(|stats| self.is_hotspot(stats, SweepTarget::All))
            .cloned()
            .collect();
        hotspots.sort_by(|a, b| {
            (b.items + b.mobs)
                .cmp(&(a.items + a.mobs))
                .then_with(|| b.items.cmp(&a.items))
                .then_with(|| a.world.cmp(&b.world))
                .then_with(|| a.x.cmp(&b.x))
                .then_with(|| a.z.cmp(&b.z))
        });
        hotspots.truncate(self.config.hotspot_limit);
        chunks.sort_by(|a, b| {
            a.world
                .cmp(&b.world)
                .then_with(|| a.x.cmp(&b.x))
                .then_with(|| a.z.cmp(&b.z))
        });

        let mut total_items = 0;
        let mut total_mobs = 0;
        let mut protected_entities = 0;
        for info in self.tracked.values() {
            if info.is_item() {
                total_items += 1;
            } else if info.is_mob() {
                total_mobs += 1;
            }
            if self.is_protected(info) {
                protected_entities += 1;
            }
        }
        Snapshot {
            total_items,
            total_mobs,
            total_entities: self.tracked.len(),
            protected_entities,
            chunks,
            hotspots,
        }
    }

    /// Computes the removal plan. Smart plans only touch hotspot chunks; manual plans touch all
    /// loaded tracked entities matching `target`.
    #[must_use]
    pub fn plan(&self, target: SweepTarget, smart: bool) -> (Vec<EntityInfo>, usize) {
        let hotspot_chunks = self.hotspot_chunks(target, smart);
        let mut plan = Vec::new();
        let mut protected_skipped = 0;
        for info in self.tracked.values() {
            if !target.matches(info) {
                continue;
            }
            if smart && !hotspot_chunks.contains(&info.chunk_key()) {
                continue;
            }
            if self.is_protected(info) {
                protected_skipped += 1;
                continue;
            }
            plan.push(info.clone());
        }
        (plan, protected_skipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: u64, kind: &str, chunk_x: i32, chunk_z: i32) -> EntityInfo {
        EntityInfo::new(id, kind, "overworld", chunk_x, chunk_z)
    }

    #[test]
    fn whitelist_and_special_protections_apply() {
        let engine = ClearLagEngine::new(ClearLagConfig::default());
        assert!(engine.is_protected(&info(1, "minecraft:villager", 0, 0)));
        assert!(engine.is_protected(&info(2, "minecraft:player", 0, 0)));
        assert!(engine.is_protected(&info(3, "minecraft:zombie", 0, 0).with_named(true)));
        assert!(engine.is_protected(&info(4, "minecraft:wolf", 0, 0).with_tamed(true)));
        assert!(
            engine.is_protected(
                &info(5, "minecraft:item", 0, 0).with_item_key("minecraft:nether_star")
            )
        );
        assert!(engine.is_protected(&info(6, "minecraft:item", 0, 0).with_item_key("shulker_box")));
        assert!(!engine.is_protected(&info(7, "minecraft:zombie", 0, 0)));
        assert!(!engine.is_protected(&info(8, "minecraft:item", 0, 0).with_item_key("dirt")));
    }

    #[test]
    fn technical_entities_are_not_mobs() {
        assert!(!info(1, "minecraft:armor_stand", 0, 0).is_mob());
        assert!(!info(2, "minecraft:arrow", 0, 0).is_mob());
        assert!(!info(3, "minecraft:oak_boat", 0, 0).is_mob());
        assert!(!info(4, "minecraft:item", 0, 0).is_mob());
        assert!(info(4, "minecraft:item", 0, 0).is_item());
        assert!(info(5, "minecraft:zombie", 0, 0).is_mob());
        assert!(info(6, "minecraft:sheep", 0, 0).is_mob());
    }

    #[test]
    fn snapshot_aggregates_counts_and_hotspots() {
        let config = ClearLagConfig {
            chunk_item_threshold: 2,
            chunk_entity_threshold: 2,
            ..ClearLagConfig::default()
        };
        let mut engine = ClearLagEngine::new(config);
        let mut entities = vec![
            info(1, "minecraft:item", 0, 0).with_item_key("minecraft:cobblestone"),
            info(2, "minecraft:item", 0, 0).with_item_key("minecraft:cobblestone"),
            info(3, "minecraft:item", 0, 0).with_item_key("minecraft:nether_star"),
            info(4, "minecraft:zombie", 0, 0),
            info(5, "minecraft:zombie", 1, 0),
            info(6, "minecraft:armor_stand", 1, 0),
        ];
        entities.push(info(7, "minecraft:villager", 2, 2));
        engine.refresh(entities);

        let snapshot = engine.snapshot();
        assert_eq!(snapshot.total_items, 3);
        assert_eq!(snapshot.total_mobs, 3);
        assert_eq!(snapshot.total_entities, 7);
        assert_eq!(snapshot.protected_entities, 3);
        assert_eq!(snapshot.chunks.len(), 3);
        assert_eq!(snapshot.hotspots.len(), 1);
        assert_eq!(snapshot.hotspots[0].x, 0);
        assert_eq!(snapshot.hotspots[0].z, 0);
        assert_eq!(snapshot.hotspots[0].items, 3);
        assert_eq!(snapshot.hotspots[0].mobs, 1);
    }

    #[test]
    fn smart_plan_targets_only_hotspot_chunks_and_respects_whitelist() {
        let config = ClearLagConfig {
            chunk_item_threshold: 2,
            ..ClearLagConfig::default()
        };
        let mut engine = ClearLagEngine::new(config);
        engine.refresh(vec![
            info(1, "minecraft:item", 0, 0).with_item_key("minecraft:dirt"),
            info(2, "minecraft:item", 0, 0).with_item_key("minecraft:dirt"),
            info(3, "minecraft:item", 0, 0).with_item_key("minecraft:nether_star"),
            info(4, "minecraft:item", 1, 0).with_item_key("minecraft:dirt"),
            info(5, "minecraft:zombie", 0, 0),
        ]);

        let (smart, skipped) = engine.plan(SweepTarget::Items, true);
        assert_eq!(smart.iter().map(|e| e.id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(skipped, 1);

        let (manual, manual_skipped) = engine.plan(SweepTarget::Items, false);
        assert_eq!(
            manual.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert_eq!(manual_skipped, 1);

        let (mobs, _) = engine.plan(SweepTarget::Mobs, true);
        assert!(mobs.is_empty());
        let (all, _) = engine.plan(SweepTarget::All, false);
        assert_eq!(
            all.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![1, 2, 4, 5]
        );
    }

    #[test]
    fn events_update_tracker_and_forget_chunks() {
        let mut engine = ClearLagEngine::new(ClearLagConfig::default());
        engine.observe_spawn(info(1, "minecraft:zombie", 2, 3));
        engine.observe_spawn(info(2, "minecraft:zombie", 2, 4));
        assert_eq!(engine.tracked_count(), 2);
        engine.observe_death(1);
        assert_eq!(engine.tracked_count(), 1);
        engine.forget_chunk("OVERWORLD", 2, 4);
        assert_eq!(engine.tracked_count(), 0);
    }
}
