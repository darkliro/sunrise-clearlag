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

#[derive(Clone, Debug, PartialEq, Eq)]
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

    /// Conservative default: only known vanilla `minecraft:` mobs count as mobs; modded entities
    /// stay protected unless explicitly listed in `clearable_modded_mobs`.
    #[must_use]
    pub fn is_mob(&self) -> bool {
        let kind = normalize_key(&self.kind);
        kind.starts_with("minecraft:") && !self.is_item() && !is_technical_kind(&kind)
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
    pub deferred: usize,
    pub chunks_affected: usize,
}

impl SweepReport {
    #[must_use]
    pub const fn removed_total(&self) -> usize {
        self.removed_items + self.removed_mobs
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepPlan {
    pub entities: Vec<EntityInfo>,
    pub protected_skipped: usize,
    pub deferred: usize,
}

#[derive(Clone, Debug, Default)]
struct ChunkIndex {
    ids: BTreeSet<u64>,
    items: usize,
    mobs: usize,
    protected: usize,
}

pub struct ClearLagEngine {
    config: ClearLagConfig,
    tracked: BTreeMap<u64, EntityInfo>,
    chunks: BTreeMap<ChunkKey, ChunkIndex>,
}

impl ClearLagEngine {
    #[must_use]
    pub fn new(config: ClearLagConfig) -> Self {
        Self {
            config: config.normalized(),
            tracked: BTreeMap::new(),
            chunks: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn config(&self) -> &ClearLagConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: ClearLagConfig) {
        self.config = config.normalized();
        self.rebuild_index();
    }

    #[must_use]
    pub fn tracked_count(&self) -> usize {
        self.tracked.len()
    }

    pub fn observe_spawn(&mut self, info: EntityInfo) {
        if let Some(previous) = self.tracked.get(&info.id) {
            let previous = previous.clone();
            self.unindex(&previous);
        }
        self.index(&info);
        self.tracked.insert(info.id, info);
    }

    pub fn observe_death(&mut self, id: u64) {
        if let Some(info) = self.tracked.remove(&id) {
            self.unindex(&info);
        }
    }

    pub fn forget_chunk(&mut self, world: &str, chunk_x: i32, chunk_z: i32) {
        let key = ChunkKey {
            world: world.trim().to_ascii_lowercase(),
            x: chunk_x,
            z: chunk_z,
        };
        if let Some(index) = self.chunks.remove(&key) {
            for id in index.ids {
                self.tracked.remove(&id);
            }
        }
    }

    /// Replaces the tracked set with an authoritative scan of the loaded worlds.
    pub fn refresh(&mut self, infos: Vec<EntityInfo>) {
        self.tracked = infos.into_iter().map(|info| (info.id, info)).collect();
        self.rebuild_index();
    }

    #[must_use]
    pub fn is_mob(&self, info: &EntityInfo) -> bool {
        if info.is_mob() {
            return true;
        }
        if info.is_item() {
            return false;
        }
        let kind = normalize_key(&info.kind);
        !kind.starts_with("minecraft:") && self.config.clearable_modded_contains(&kind)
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

    fn rebuild_index(&mut self) {
        self.chunks.clear();
        let tracked = std::mem::take(&mut self.tracked);
        for (id, info) in tracked {
            self.index(&info);
            self.tracked.insert(id, info);
        }
    }

    fn index(&mut self, info: &EntityInfo) {
        let key = info.chunk_key();
        let item = info.is_item();
        let mob = self.is_mob(info);
        let protected = self.is_protected(info);
        let index = self.chunks.entry(key).or_default();
        index.ids.insert(info.id);
        if item {
            index.items += 1;
        } else if mob {
            index.mobs += 1;
        }
        if protected {
            index.protected += 1;
        }
    }

    fn unindex(&mut self, info: &EntityInfo) {
        let key = info.chunk_key();
        let item = info.is_item();
        let mob = self.is_mob(info);
        let protected = self.is_protected(info);
        let mut remove_chunk = false;
        if let Some(index) = self.chunks.get_mut(&key)
            && index.ids.remove(&info.id)
        {
            if item {
                index.items = index.items.saturating_sub(1);
            } else if mob {
                index.mobs = index.mobs.saturating_sub(1);
            }
            if protected {
                index.protected = index.protected.saturating_sub(1);
            }
            if index.ids.is_empty() {
                remove_chunk = true;
            }
        }
        if remove_chunk {
            self.chunks.remove(&key);
        }
    }

    fn chunk_stats(&self) -> BTreeMap<ChunkKey, ChunkStats> {
        self.chunks
            .iter()
            .map(|(key, index)| {
                (
                    key.clone(),
                    ChunkStats {
                        world: key.world.clone(),
                        x: key.x,
                        z: key.z,
                        items: index.items,
                        mobs: index.mobs,
                        entities: index.ids.len(),
                        protected: index.protected,
                    },
                )
            })
            .collect()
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
        for index in self.chunks.values() {
            total_items += index.items;
            total_mobs += index.mobs;
            protected_entities += index.protected;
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

    /// Computes the removal plan with an explicit removal budget.
    /// Smart sweeps decouple item and mob hotspots: an item-only hotspot never sweeps mobs and a
    /// mob-only hotspot never sweeps dropped items.
    #[must_use]
    pub fn plan_with_budget(&self, target: SweepTarget, smart: bool, budget: usize) -> SweepPlan {
        let chunks = self.chunk_stats();
        let item_hotspots: BTreeSet<ChunkKey> = if smart {
            chunks
                .iter()
                .filter(|(_, stats)| stats.items >= self.config.chunk_item_threshold)
                .map(|(key, _)| key.clone())
                .collect()
        } else {
            BTreeSet::new()
        };
        let mob_hotspots: BTreeSet<ChunkKey> = if smart {
            chunks
                .iter()
                .filter(|(_, stats)| stats.mobs >= self.config.chunk_entity_threshold)
                .map(|(key, _)| key.clone())
                .collect()
        } else {
            BTreeSet::new()
        };

        let mut plan = SweepPlan::default();
        for info in self.tracked.values() {
            let item = info.is_item();
            let mob = self.is_mob(info);
            let targeted = match target {
                SweepTarget::Items => item,
                SweepTarget::Mobs => mob,
                SweepTarget::All => item || mob,
            };
            if !targeted {
                continue;
            }
            if smart {
                let key = info.chunk_key();
                let hotspot = if item {
                    item_hotspots.contains(&key)
                } else {
                    mob_hotspots.contains(&key)
                };
                if !hotspot {
                    continue;
                }
            }
            if self.is_protected(info) {
                plan.protected_skipped += 1;
                continue;
            }
            if plan.entities.len() >= budget {
                plan.deferred += 1;
                continue;
            }
            plan.entities.push(info.clone());
        }
        plan
    }

    /// Convenience wrapper for callers that only need the per-sweep budgeted plan.
    #[must_use]
    pub fn plan(&self, target: SweepTarget, smart: bool) -> (Vec<EntityInfo>, usize) {
        let plan = self.plan_with_budget(target, smart, self.config.max_removals_per_tick);
        (plan.entities, plan.protected_skipped)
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
    fn modded_entities_are_protected_unless_explicitly_clearable() {
        let engine = ClearLagEngine::new(ClearLagConfig::default());
        let contraption = info(1, "create:contraption", 0, 0);
        let seat = info(2, "create:seat", 0, 0);
        let train = info(3, "create:train", 0, 0);
        let modded_mob = info(4, "gregtech:monster", 0, 0);
        for entity in [&contraption, &seat, &train, &modded_mob] {
            assert!(!entity.is_mob());
            assert!(!engine.is_mob(entity));
            assert!(!engine.is_protected(entity));
        }

        let mut configured = ClearLagEngine::new(ClearLagConfig {
            clearable_modded_mobs: vec!["gregtech:*".to_owned()],
            ..ClearLagConfig::default()
        });
        configured.refresh(vec![
            contraption.clone(),
            seat.clone(),
            train.clone(),
            modded_mob.clone(),
        ]);
        assert!(configured.is_mob(&modded_mob));
        assert!(!configured.is_mob(&contraption));
        let (plan, _) = configured.plan(SweepTarget::All, false);
        assert_eq!(
            plan.iter().map(|entity| entity.id).collect::<Vec<_>>(),
            vec![4]
        );
    }

    #[test]
    fn gregtech_wildcard_whitelist_protects_modded_items_and_mobs() {
        let mut engine = ClearLagEngine::new(ClearLagConfig {
            clearable_modded_mobs: vec!["gregtech:*".to_owned()],
            whitelist: vec!["gregtech:*".to_owned()],
            ..ClearLagConfig::default()
        });
        engine.refresh(vec![
            info(1, "gregtech:monster", 0, 0),
            info(2, "minecraft:item", 0, 0).with_item_key("gregtech:ore"),
            info(3, "create:contraption", 0, 0),
        ]);
        assert!(engine.is_protected(&info(1, "gregtech:monster", 0, 0)));
        assert!(
            engine.is_protected(&info(2, "minecraft:item", 0, 0).with_item_key("gregtech:ore"))
        );
        assert!(!engine.is_protected(&info(3, "create:contraption", 0, 0)));
        let (plan, skipped) = engine.plan(SweepTarget::All, false);
        assert!(plan.is_empty());
        assert_eq!(skipped, 2);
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
    fn smart_plan_decouples_item_and_mob_hotspots() {
        let config = ClearLagConfig {
            chunk_item_threshold: 2,
            chunk_entity_threshold: 2,
            ..ClearLagConfig::default()
        };
        let mut engine = ClearLagEngine::new(config);
        engine.refresh(vec![
            info(1, "minecraft:item", 0, 0).with_item_key("minecraft:dirt"),
            info(2, "minecraft:item", 0, 0).with_item_key("minecraft:dirt"),
            info(3, "minecraft:zombie", 0, 0),
            info(4, "minecraft:item", 1, 0).with_item_key("minecraft:dirt"),
            info(5, "minecraft:zombie", 1, 0),
            info(6, "minecraft:zombie", 1, 0),
        ]);

        let plan = engine.plan_with_budget(SweepTarget::All, true, 128);
        let mut ids = plan
            .entities
            .iter()
            .map(|entity| entity.id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 5, 6]);
        assert_eq!(plan.protected_skipped, 0);
    }

    #[test]
    fn plan_respects_removal_budget_and_reports_deferred() {
        let config = ClearLagConfig {
            max_removals_per_tick: 2,
            ..ClearLagConfig::default()
        };
        let mut engine = ClearLagEngine::new(config);
        engine.refresh(
            (1..=5)
                .map(|id| info(id, "minecraft:item", 0, 0).with_item_key("minecraft:dirt"))
                .collect(),
        );
        let plan = engine.plan_with_budget(SweepTarget::All, false, 2);
        assert_eq!(
            plan.entities
                .iter()
                .map(|entity| entity.id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(plan.deferred, 3);

        let (default_plan, _) = engine.plan(SweepTarget::All, false);
        assert_eq!(default_plan.len(), 2);
        engine.observe_death(1);
        engine.observe_death(2);
        let plan = engine.plan_with_budget(SweepTarget::All, false, 2);
        assert_eq!(
            plan.entities
                .iter()
                .map(|entity| entity.id)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert_eq!(plan.deferred, 1);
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
        assert_eq!(engine.snapshot().chunks.len(), 0);
    }
}
