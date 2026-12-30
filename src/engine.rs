//! Pure smart-sweep engine: entity classification, whitelist protection and hotspot planning.

use std::collections::{BTreeMap, BTreeSet};

use sunrise_plugin_sdk::tags::MobCategory;

use crate::config::{ClearLagConfig, normalize_key, normalize_tag_key};

pub const CLEARLAG_PREFIX: &str = "[ClearLag]";

/// Effective item and mob cluster thresholds for one sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thresholds {
    pub item: usize,
    pub entity: usize,
}

impl Thresholds {
    #[must_use]
    pub fn from_config(config: &ClearLagConfig) -> Self {
        Self {
            item: config.chunk_item_threshold,
            entity: config.chunk_entity_threshold,
        }
    }
}

/// TPS-triggered adaptive thresholds derived from host tick timing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdaptiveThresholds {
    pub tps: Option<f64>,
    pub base: Thresholds,
    pub effective: Thresholds,
    pub triggered: bool,
}

/// Tightens cluster thresholds when the host reports TPS below the configured trigger.
#[must_use]
pub fn adaptive_thresholds(
    config: &ClearLagConfig,
    average_tick_nanos: Option<u64>,
) -> AdaptiveThresholds {
    let base = Thresholds::from_config(config);
    let tps = average_tick_nanos
        .filter(|nanos| *nanos > 0)
        .map(|nanos| 1_000_000_000.0 / nanos as f64);
    let Some(tps) = tps else {
        return AdaptiveThresholds {
            tps: None,
            base,
            effective: base,
            triggered: false,
        };
    };
    if !config.adaptive_thresholds || tps >= config.adaptive_tps_threshold {
        return AdaptiveThresholds {
            tps: Some(tps),
            base,
            effective: base,
            triggered: false,
        };
    }
    let ratio = (tps / config.adaptive_tps_threshold).clamp(config.adaptive_min_factor, 1.0);
    let scaled = |value: usize| -> usize {
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let scaled = (value as f64 * ratio).round() as usize;
        scaled.max(1)
    };
    AdaptiveThresholds {
        tps: Some(tps),
        base,
        effective: Thresholds {
            item: scaled(base.item),
            entity: scaled(base.entity),
        },
        triggered: true,
    }
}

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
    pub item_tags: Vec<String>,
    pub named: bool,
    pub tamed: bool,
    pub owner_uuid: Option<String>,
    pub scoreboard_tags: Vec<String>,
    pub mob_category: Option<MobCategory>,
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
            item_tags: Vec::new(),
            named: false,
            tamed: false,
            owner_uuid: None,
            scoreboard_tags: Vec::new(),
            mob_category: None,
        }
    }

    #[must_use]
    pub fn with_item_key(mut self, item_key: impl Into<String>) -> Self {
        self.item_key = Some(normalize_key(&item_key.into()));
        self
    }

    #[must_use]
    pub fn with_dropped_item(self, item_key: impl Into<String>) -> Self {
        self.with_item_key(item_key)
    }

    #[must_use]
    pub fn with_item_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.item_tags = tags
            .into_iter()
            .map(|tag| normalize_tag_key(tag.as_ref()))
            .filter(|tag| !tag.is_empty() && tag != "minecraft:")
            .collect();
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
    pub fn with_owner_uuid(mut self, owner_uuid: impl Into<String>) -> Self {
        self.owner_uuid = Some(owner_uuid.into());
        self
    }

    #[must_use]
    pub fn with_scoreboard_tag(mut self, tag: impl Into<String>) -> Self {
        self.scoreboard_tags.push(tag.into());
        self
    }

    #[must_use]
    pub fn with_scoreboard_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.scoreboard_tags = tags.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub const fn with_mob_category(mut self, category: MobCategory) -> Self {
        self.mob_category = Some(category);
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

    /// Uses the host registry `MobCategory` when provided, otherwise falls back to the
    /// conservative vanilla-only mob classification.
    #[must_use]
    pub fn is_mob(&self) -> bool {
        if self.is_item() {
            return false;
        }
        if let Some(category) = self.mob_category {
            return category.is_mob() && !is_technical_kind(&self.kind);
        }
        let kind = normalize_key(&self.kind);
        kind.starts_with("minecraft:") && !is_technical_kind(&kind)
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
        if info.is_item() {
            return false;
        }
        if info.mob_category.is_some() {
            return info.is_mob();
        }
        if info.is_mob() {
            return true;
        }
        let kind = normalize_key(&info.kind);
        !kind.starts_with("minecraft:") && self.config.clearable_modded_contains(&kind)
    }

    /// Applies the configured whitelist, named/tamed/owned/tagged protection and player guard.
    #[must_use]
    pub fn is_protected(&self, info: &EntityInfo) -> bool {
        if self
            .config
            .is_exempt(&info.world, info.chunk_x, info.chunk_z)
        {
            return true;
        }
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
        if info.is_item()
            && info
                .item_tags
                .iter()
                .any(|tag| self.config.protected_item_tag_contains(tag))
        {
            return true;
        }
        if self.config.protect_named_entities && info.named {
            return true;
        }
        if self.config.protect_tamed_pets && (info.tamed || info.owner_uuid.is_some()) {
            return true;
        }
        if self.config.protect_scoreboard_tagged && !info.scoreboard_tags.is_empty() {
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

    fn is_hotspot(&self, stats: &ChunkStats, target: SweepTarget, thresholds: Thresholds) -> bool {
        match target {
            SweepTarget::Items => stats.items >= thresholds.item,
            SweepTarget::Mobs => stats.mobs >= thresholds.entity,
            SweepTarget::All => stats.items >= thresholds.item || stats.mobs >= thresholds.entity,
        }
    }

    #[must_use]
    pub fn hotspot_chunks(&self, target: SweepTarget, smart: bool) -> BTreeSet<ChunkKey> {
        self.hotspot_chunks_with_thresholds(target, smart, Thresholds::from_config(&self.config))
    }

    #[must_use]
    pub fn hotspot_chunks_with_thresholds(
        &self,
        target: SweepTarget,
        smart: bool,
        thresholds: Thresholds,
    ) -> BTreeSet<ChunkKey> {
        let chunks = self.chunk_stats();
        if smart {
            chunks
                .iter()
                .filter(|(_, stats)| self.is_hotspot(stats, target, thresholds))
                .map(|(key, _)| key.clone())
                .collect()
        } else {
            chunks.keys().cloned().collect()
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_with_thresholds(Thresholds::from_config(&self.config))
    }

    #[must_use]
    pub fn snapshot_with_thresholds(&self, thresholds: Thresholds) -> Snapshot {
        let chunks_map = self.chunk_stats();
        let mut chunks: Vec<ChunkStats> = chunks_map.values().cloned().collect();
        let mut hotspots: Vec<ChunkStats> = chunks
            .iter()
            .filter(|stats| self.is_hotspot(stats, SweepTarget::All, thresholds))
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
        self.plan_with_budget_at(target, smart, budget, Thresholds::from_config(&self.config))
    }

    #[must_use]
    pub fn plan_with_budget_at(
        &self,
        target: SweepTarget,
        smart: bool,
        budget: usize,
        thresholds: Thresholds,
    ) -> SweepPlan {
        let chunks = self.chunk_stats();
        let item_hotspots: BTreeSet<ChunkKey> = if smart {
            chunks
                .iter()
                .filter(|(_, stats)| stats.items >= thresholds.item)
                .map(|(key, _)| key.clone())
                .collect()
        } else {
            BTreeSet::new()
        };
        let mob_hotspots: BTreeSet<ChunkKey> = if smart {
            chunks
                .iter()
                .filter(|(_, stats)| stats.mobs >= thresholds.entity)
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

    #[test]
    fn protects_owned_tagged_and_tag_filtered_dropped_items() {
        let mut engine = ClearLagEngine::new(ClearLagConfig {
            protected_item_tags: vec!["#minecraft:swords".to_owned()],
            ..ClearLagConfig::default()
        });
        let owned = info(1, "minecraft:wolf", 0, 0).with_owner_uuid("player-uuid");
        let tagged = info(2, "minecraft:zombie", 0, 0)
            .with_scoreboard_tag("arena_mob")
            .with_scoreboard_tag("keep");
        let dropped = info(3, "minecraft:item", 0, 0)
            .with_dropped_item("minecraft:diamond_sword")
            .with_item_tags(["minecraft:swords", "minecraft:weapons"]);
        let plain = info(4, "minecraft:item", 0, 0)
            .with_dropped_item("minecraft:dirt")
            .with_item_tags(["minecraft:flowers"]);

        assert!(engine.is_protected(&owned));
        assert!(engine.is_protected(&tagged));
        assert!(engine.is_protected(&dropped));
        assert!(!engine.is_protected(&plain));

        engine.refresh(vec![owned, tagged.clone(), dropped, plain]);
        let plan = engine.plan_with_budget(SweepTarget::All, false, 16);
        assert_eq!(
            plan.entities
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![4]
        );
        assert_eq!(plan.protected_skipped, 3);

        let untagged_engine = ClearLagEngine::new(ClearLagConfig {
            protect_scoreboard_tagged: false,
            ..ClearLagConfig::default()
        });
        assert!(!untagged_engine.is_protected(&tagged));
    }

    #[test]
    fn registry_mob_category_filters_entities() {
        let engine = ClearLagEngine::new(ClearLagConfig::default());
        let hostile = info(1, "modded:monster", 0, 0).with_mob_category(MobCategory::Hostile);
        let tamable = info(2, "minecraft:wolf", 0, 0).with_mob_category(MobCategory::Tamable);
        let technical_override =
            info(3, "minecraft:zombie", 0, 0).with_mob_category(MobCategory::Other);
        assert!(engine.is_mob(&hostile));
        assert!(engine.is_mob(&tamable));
        assert!(!engine.is_mob(&technical_override));

        let contraption = info(4, "create:contraption", 0, 0);
        assert!(!engine.is_mob(&contraption));
        let item = info(5, "minecraft:item", 0, 0)
            .with_item_key("minecraft:dirt")
            .with_mob_category(MobCategory::Other);
        assert!(!engine.is_mob(&item));
    }

    #[test]
    fn adaptive_thresholds_tighten_only_when_tps_drops() {
        let config = ClearLagConfig {
            chunk_item_threshold: 64,
            chunk_entity_threshold: 32,
            adaptive_tps_threshold: 20.0,
            adaptive_min_factor: 0.5,
            ..ClearLagConfig::default()
        };
        let healthy = adaptive_thresholds(&config, Some(50_000_000));
        assert!(!healthy.triggered);
        assert_eq!(healthy.effective, healthy.base);
        assert_eq!(healthy.tps, Some(20.0));

        let lagging = adaptive_thresholds(&config, Some(100_000_000));
        assert!(lagging.triggered);
        assert_eq!(lagging.tps, Some(10.0));
        assert_eq!(
            lagging.effective,
            Thresholds {
                item: 32,
                entity: 16
            }
        );

        let disabled = adaptive_thresholds(
            &ClearLagConfig {
                adaptive_thresholds: false,
                ..config.clone()
            },
            Some(100_000_000),
        );
        assert!(!disabled.triggered);
        assert_eq!(disabled.effective, disabled.base);

        let unknown = adaptive_thresholds(&config, None);
        assert!(!unknown.triggered);
        assert_eq!(unknown.effective, unknown.base);
    }

    #[test]
    fn adaptive_threshold_changes_smart_hotspot_planning() {
        let mut engine = ClearLagEngine::new(ClearLagConfig {
            chunk_item_threshold: 4,
            adaptive_tps_threshold: 20.0,
            adaptive_min_factor: 0.5,
            ..ClearLagConfig::default()
        });
        engine.refresh(
            (1..=2)
                .map(|id| info(id, "minecraft:item", 0, 0).with_item_key("minecraft:dirt"))
                .collect(),
        );
        let base = Thresholds::from_config(engine.config());
        assert!(
            engine
                .plan_with_budget_at(SweepTarget::Items, true, 16, base)
                .entities
                .is_empty()
        );
        let tightened = adaptive_thresholds(engine.config(), Some(100_000_000)).effective;
        assert_eq!(tightened.item, 2);
        let plan = engine.plan_with_budget_at(SweepTarget::Items, true, 16, tightened);
        assert_eq!(plan.entities.len(), 2);
    }
}
