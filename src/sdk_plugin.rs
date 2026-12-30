//! Sunrise SDK binding: live entity scanning, service export, commands and Folia scheduling.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::entity::EntityId;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::entity::EntityPickupItemEvent;
use sunrise_plugin_sdk::events::{
    ChunkUnloadEvent, EntityDeathEvent, EntityLeaveLevelEvent, EntitySpawnEvent,
};
use sunrise_plugin_sdk::identity::WorldId;
use sunrise_plugin_sdk::item::MaterialId;
use sunrise_plugin_sdk::pdc::{NamespacedKey, PdcValue};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{
    MessageSink, Plugin, PluginContext, SdkError, SdkResult, ServerContext,
};
use sunrise_plugin_sdk::server_metrics::{ServerMetricsHost, TickStats, WorldCensus};
use sunrise_plugin_sdk::tags::RegistryLookup;

use crate::ClearLagPlugin;
use crate::config::{
    CONFIG_PATH, ClearLagConfig, load_config, normalize_key, normalize_tag_key, save_config,
};
use crate::engine::{
    AdaptiveThresholds, CLEARLAG_PREFIX, ClearLagEngine, EntityInfo, Snapshot, SweepReport,
    SweepTarget, adaptive_thresholds,
};
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-clearlag";
pub const COMMAND_NAME: &str = "clearlag";
pub const COMMAND_ALIAS: &str = "lagg";
pub const PERMISSION_NODE: &str = "clearlag.admin";

const TICKS_PER_SECOND: u64 = 20;
const STATE_FILE: &str = "clearlag-state.json";
const STATE_VERSION: u32 = 1;

#[must_use]
pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

/// Latest host telemetry pulled from the SDK `ServerMetricsHost` seam.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostMetrics {
    pub tick_stats: Option<TickStats>,
    pub world_census: WorldCensus,
}

impl HostMetrics {
    /// Snapshots tick timing and world census from a host metrics provider.
    pub fn from_host(host: &mut dyn ServerMetricsHost) -> Self {
        let tick_stats = host.tick_stats();
        let tick_stats = (tick_stats.sample_count > 0).then_some(tick_stats);
        Self {
            tick_stats,
            world_census: host.world_census(),
        }
    }

    /// Reads telemetry from the server context when the host exposes it.
    pub fn from_server(server: &mut dyn ServerContext) -> Self {
        match server.server_metrics_host() {
            Some(host) => Self::from_host(host),
            None => Self::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServiceStatus {
    pub config: ClearLagConfig,
    pub next_sweep_seconds: u64,
    pub sweeps_performed: u64,
    pub total_removed: u64,
    pub tracked_entities: usize,
    pub last_report: Option<SweepReport>,
    pub host_metrics: HostMetrics,
    pub effective_thresholds: AdaptiveThresholds,
    pub emergency_sweeps: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredReport {
    target: String,
    smart: bool,
    scanned: usize,
    removed_items: usize,
    removed_mobs: usize,
    protected_skipped: usize,
    deferred: usize,
    chunks_affected: usize,
}

impl From<&SweepReport> for StoredReport {
    fn from(report: &SweepReport) -> Self {
        Self {
            target: report.target.as_str().to_owned(),
            smart: report.smart,
            scanned: report.scanned,
            removed_items: report.removed_items,
            removed_mobs: report.removed_mobs,
            protected_skipped: report.protected_skipped,
            deferred: report.deferred,
            chunks_affected: report.chunks_affected,
        }
    }
}

impl From<&StoredReport> for SweepReport {
    fn from(report: &StoredReport) -> Self {
        Self {
            target: SweepTarget::parse(&report.target).unwrap_or(SweepTarget::All),
            smart: report.smart,
            scanned: report.scanned,
            removed_items: report.removed_items,
            removed_mobs: report.removed_mobs,
            protected_skipped: report.protected_skipped,
            deferred: report.deferred,
            chunks_affected: report.chunks_affected,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    sweeps_performed: u64,
    #[serde(default)]
    total_removed: u64,
    #[serde(default)]
    emergency_sweeps: u64,
    #[serde(default)]
    last_report: Option<StoredReport>,
}

struct ServiceState {
    engine: ClearLagEngine,
    remaining_seconds: u64,
    warned: BTreeSet<u64>,
    sweeps_performed: u64,
    total_removed: u64,
    emergency_sweeps: u64,
    emergency_cooldown_seconds: u64,
    last_report: Option<SweepReport>,
    metrics: HostMetrics,
}

/// Thread-safe cleanup service exported through `ServiceRegistry`.
pub struct ClearLagService {
    inner: Mutex<ServiceState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
}

impl ClearLagService {
    #[must_use]
    pub fn new(config: ClearLagConfig) -> Self {
        let config = config.normalized();
        let remaining_seconds = config.sweep_interval_seconds;
        Self {
            inner: Mutex::new(ServiceState {
                engine: ClearLagEngine::new(config),
                remaining_seconds,
                warned: BTreeSet::new(),
                sweeps_performed: 0,
                total_removed: 0,
                emergency_sweeps: 0,
                emergency_cooldown_seconds: 0,
                last_report: None,
                metrics: HostMetrics::default(),
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, ServiceState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn config(&self) -> ClearLagConfig {
        self.lock_state().engine.config().clone()
    }

    pub fn replace_config(&self, config: ClearLagConfig) {
        let config = config.normalized();
        let interval = config.sweep_interval_seconds;
        let mut state = self.lock_state();
        state.engine.set_config(config);
        state.remaining_seconds = interval;
        state.warned.clear();
    }

    #[must_use]
    pub fn status(&self) -> ServiceStatus {
        let state = self.lock_state();
        let effective_thresholds = adaptive_thresholds(
            state.engine.config(),
            state
                .metrics
                .tick_stats
                .as_ref()
                .map(|stats| stats.average_nanos),
        );
        ServiceStatus {
            config: state.engine.config().clone(),
            next_sweep_seconds: state.remaining_seconds,
            sweeps_performed: state.sweeps_performed,
            total_removed: state.total_removed,
            tracked_entities: state.engine.tracked_count(),
            last_report: state.last_report.clone(),
            host_metrics: state.metrics.clone(),
            effective_thresholds,
            emergency_sweeps: state.emergency_sweeps,
        }
    }

    #[must_use]
    pub fn host_metrics(&self) -> HostMetrics {
        self.lock_state().metrics.clone()
    }

    /// Replaces cached host telemetry; used by tests and embedders without a host seam.
    pub fn apply_host_metrics(&self, metrics: HostMetrics) {
        self.lock_state().metrics = metrics;
    }

    /// Pulls fresh telemetry from the host metrics seam when available.
    pub fn refresh_host_metrics(&self, server: &mut dyn ServerContext) -> HostMetrics {
        let metrics = HostMetrics::from_server(server);
        self.lock_state().metrics = metrics.clone();
        metrics
    }

    #[must_use]
    pub fn effective_thresholds(&self) -> AdaptiveThresholds {
        let state = self.lock_state();
        adaptive_thresholds(
            state.engine.config(),
            state
                .metrics
                .tick_stats
                .as_ref()
                .map(|stats| stats.average_nanos),
        )
    }

    pub fn observe_spawn(&self, info: EntityInfo) {
        self.lock_state().engine.observe_spawn(info);
    }

    pub fn observe_death(&self, id: u64) {
        self.lock_state().engine.observe_death(id);
    }

    pub fn forget_chunk(&self, world: &str, chunk_x: i32, chunk_z: i32) {
        self.lock_state()
            .engine
            .forget_chunk(world, chunk_x, chunk_z);
    }

    pub fn whitelist_add(&self, raw: &str) -> SdkResult<bool> {
        let normalized = validated_key(raw)?;
        let mut state = self.lock_state();
        let mut config = state.engine.config().clone();
        match config.whitelist.binary_search(&normalized) {
            Ok(_) => Ok(false),
            Err(index) => {
                config.whitelist.insert(index, normalized);
                state.engine.set_config(config);
                Ok(true)
            }
        }
    }

    pub fn whitelist_remove(&self, raw: &str) -> SdkResult<bool> {
        let normalized = validated_key(raw)?;
        let mut state = self.lock_state();
        let mut config = state.engine.config().clone();
        match config.whitelist.binary_search(&normalized) {
            Ok(index) => {
                config.whitelist.remove(index);
                state.engine.set_config(config);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    #[must_use]
    pub fn whitelist_list(&self) -> Vec<String> {
        self.lock_state().engine.config().whitelist.clone()
    }

    pub fn reload(&self, store: &dyn ConfigStore) -> SdkResult<ClearLagConfig> {
        let config = load_config(store)?;
        self.replace_config(config.clone());
        Ok(config)
    }

    pub fn persist(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        let config = self.config();
        save_config(store, &config)
    }

    /// Sets the confined plugin data directory used for cleanup history.
    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    fn state_snapshot(&self) -> Option<(PathBuf, StoredState)> {
        let dir = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let state = self.lock_state();
        let snapshot = StoredState {
            version: STATE_VERSION,
            sweeps_performed: state.sweeps_performed,
            total_removed: state.total_removed,
            emergency_sweeps: state.emergency_sweeps,
            last_report: state.last_report.as_ref().map(StoredReport::from),
        };
        Some((dir, snapshot))
    }

    /// Loads persisted cleanup counters and last sweep report after restart.
    pub fn load_state(&self) -> Result<bool, String> {
        let Some(dir) = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Ok(false);
        };
        let path = confined_read_path(&dir, Path::new(STATE_FILE))
            .map_err(|err| format!("resolve {STATE_FILE}: {err}"))?;
        if !path.exists() {
            return Ok(false);
        }
        let bytes =
            std::fs::read(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
        let stored: StoredState =
            serde_json::from_slice(&bytes).map_err(|err| format!("parse {STATE_FILE}: {err}"))?;
        if stored.version != STATE_VERSION {
            return Err(format!(
                "unsupported {STATE_FILE} version {} (expected {STATE_VERSION})",
                stored.version
            ));
        }
        let mut state = self.lock_state();
        state.sweeps_performed = stored.sweeps_performed;
        state.total_removed = stored.total_removed;
        state.emergency_sweeps = stored.emergency_sweeps;
        state.last_report = stored.last_report.as_ref().map(SweepReport::from);
        Ok(true)
    }

    /// Atomically persists cleanup history without holding the state mutex during I/O.
    pub fn persist_state(&self) -> Result<(), String> {
        let Some((dir, snapshot)) = self.state_snapshot() else {
            return Ok(());
        };
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        write_state(&dir, &snapshot)
    }

    /// Persists cleanup history on a background thread off the tick path.
    pub fn persist_state_async(&self) {
        let Some((dir, snapshot)) = self.state_snapshot() else {
            return;
        };
        let write_lock = Arc::clone(&self.write_lock);
        std::thread::spawn(move || {
            let _guard = write_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = write_state(&dir, &snapshot);
        });
    }

    /// Returns a snapshot of the incrementally tracked entities without scanning worlds.
    #[must_use]
    pub fn check(&self, server: &mut dyn ServerContext) -> Snapshot {
        self.refresh_host_metrics(server);
        let state = self.lock_state();
        let thresholds = adaptive_thresholds(
            state.engine.config(),
            state
                .metrics
                .tick_stats
                .as_ref()
                .map(|stats| stats.average_nanos),
        )
        .effective;
        state.engine.snapshot_with_thresholds(thresholds)
    }

    /// Manual whitelist-respecting sweep across all loaded worlds.
    #[must_use]
    pub fn clear(&self, server: &mut dyn ServerContext, target: SweepTarget) -> SweepReport {
        let report = self.execute_sweep(server, target, false);
        self.record_report(&report);
        report
    }

    /// Smart sweep touching only chunks above configured cluster thresholds.
    #[must_use]
    pub fn clear_smart(&self, server: &mut dyn ServerContext, target: SweepTarget) -> SweepReport {
        let report = self.execute_sweep(server, target, true);
        self.record_report(&report);
        report
    }

    fn record_report(&self, report: &SweepReport) {
        {
            let mut state = self.lock_state();
            state.sweeps_performed = state.sweeps_performed.saturating_add(1);
            state.total_removed = state
                .total_removed
                .saturating_add(report.removed_total() as u64);
            state.last_report = Some(report.clone());
        }
        self.persist_state_async();
    }

    fn execute_sweep(
        &self,
        server: &mut dyn ServerContext,
        target: SweepTarget,
        smart: bool,
    ) -> SweepReport {
        self.refresh_host_metrics(server);
        let (plan, protected_skipped, deferred, scanned) = {
            let state = self.lock_state();
            let budget = state.engine.config().max_removals_per_tick;
            let thresholds = adaptive_thresholds(
                state.engine.config(),
                state
                    .metrics
                    .tick_stats
                    .as_ref()
                    .map(|stats| stats.average_nanos),
            )
            .effective;
            let planned = state
                .engine
                .plan_with_budget_at(target, smart, budget, thresholds);
            let scanned = state.engine.tracked_count();
            (
                planned.entities,
                planned.protected_skipped,
                planned.deferred,
                scanned,
            )
        };

        let mut by_world: BTreeMap<String, Vec<EntityInfo>> = BTreeMap::new();
        for info in &plan {
            by_world
                .entry(info.world.clone())
                .or_default()
                .push(info.clone());
        }

        let mut removed: Vec<EntityInfo> = Vec::new();
        for (world_name, entries) in &by_world {
            let Ok(world_id) = WorldId::new(world_name.clone()) else {
                continue;
            };
            let mut world_removed: Vec<EntityInfo> = Vec::new();
            server.with_world(&world_id, &mut |world| {
                for entry in entries {
                    if world.remove_entity(EntityId::new(entry.id)) {
                        world_removed.push(entry.clone());
                    }
                }
            });
            removed.extend(world_removed);
        }

        let mut removed_items = 0;
        let mut removed_mobs = 0;
        let mut removed_chunks: BTreeSet<(String, i32, i32)> = BTreeSet::new();
        let mut state = self.lock_state();
        for info in &removed {
            if info.is_item() {
                removed_items += 1;
            } else if state.engine.is_mob(info) {
                removed_mobs += 1;
            }
            removed_chunks.insert((info.world.clone(), info.chunk_x, info.chunk_z));
            state.engine.observe_death(info.id);
        }
        drop(state);

        SweepReport {
            target,
            smart,
            scanned,
            removed_items,
            removed_mobs,
            protected_skipped,
            deferred,
            chunks_affected: removed_chunks.len(),
        }
    }

    /// Builds the admin-console panel descriptor for cleanup stats and status.
    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        let state = self.lock_state();
        let config = state.engine.config();
        let adaptive = adaptive_thresholds(
            config,
            state
                .metrics
                .tick_stats
                .as_ref()
                .map(|stats| stats.average_nanos),
        );
        let snapshot = state.engine.snapshot_with_thresholds(adaptive.effective);
        let mut widgets = vec![
            PanelWidget::metric("tracked_entities", snapshot.total_entities as f64),
            PanelWidget::metric("items", snapshot.total_items as f64),
            PanelWidget::metric("mobs", snapshot.total_mobs as f64),
            PanelWidget::metric("protected_entities", snapshot.protected_entities as f64),
            PanelWidget::metric("sweeps", state.sweeps_performed as f64),
            PanelWidget::metric("removed_total", state.total_removed as f64),
            PanelWidget::metric("emergency_sweeps", state.emergency_sweeps as f64),
            PanelWidget::metric("item_threshold", adaptive.effective.item as f64),
            PanelWidget::metric("entity_threshold", adaptive.effective.entity as f64),
            PanelWidget::new(Component::text(format!(
                "enabled={} interval={}s next_sweep={}s adaptive={} exempt_worlds={} exempt_regions={} emergency_tps={:.2}",
                config.enabled,
                config.sweep_interval_seconds,
                state.remaining_seconds,
                adaptive.triggered,
                config.exempt_worlds.len(),
                config.exempt_regions.len(),
                config.emergency_tps_threshold
            ))),
        ];
        if let Some(tps) = adaptive.tps {
            widgets.push(PanelWidget::metric("tps", tps));
        }
        if !state.metrics.world_census.worlds.is_empty() {
            widgets.push(PanelWidget::metric(
                "census_entities",
                state.metrics.world_census.total_entities() as f64,
            ));
            widgets.push(PanelWidget::metric(
                "census_loaded_chunks",
                state.metrics.world_census.total_loaded_chunks() as f64,
            ));
        }
        if let Some(report) = &state.last_report {
            widgets.push(PanelWidget::new(Component::text(format!(
                "Last sweep: {} removed ({} items, {} mobs), {} skipped, {} deferred",
                report.removed_total(),
                report.removed_items,
                report.removed_mobs,
                report.protected_skipped,
                report.deferred
            ))));
        }
        if !snapshot.hotspots.is_empty() {
            let rows = snapshot
                .hotspots
                .iter()
                .map(|chunk| {
                    vec![
                        chunk.world.clone(),
                        chunk.x.to_string(),
                        chunk.z.to_string(),
                        chunk.items.to_string(),
                        chunk.mobs.to_string(),
                        chunk.entities.to_string(),
                        chunk.protected.to_string(),
                    ]
                })
                .collect();
            widgets.push(PanelWidget::Table {
                columns: vec![
                    "world".to_owned(),
                    "x".to_owned(),
                    "z".to_owned(),
                    "items".to_owned(),
                    "mobs".to_owned(),
                    "entities".to_owned(),
                    "protected".to_owned(),
                ],
                rows,
            });
        }
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise ClearLag"))
            .with_revision(state.sweeps_performed)
            .with_widgets(widgets)
    }

    /// Executes an admin-console panel action (bounded to the supported cleanup controls).
    pub fn apply_panel_action(
        &self,
        server: &mut dyn ServerContext,
        action: &str,
    ) -> Result<String, String> {
        match action.trim().to_ascii_lowercase().as_str() {
            "sweep" | "clear" => {
                let report = self.clear(server, SweepTarget::All);
                Ok(format_report(&report))
            }
            "smart" | "sweep_smart" => {
                let report = self.clear_smart(server, SweepTarget::All);
                Ok(format_report(&report))
            }
            "status" => Ok(format_status_lines(&self.status()).join("\n")),
            other => Err(format!("unsupported panel action '{other}'")),
        }
    }

    /// One-second scheduler tick: emits warnings, performs emergency TPS sweeps and
    /// triggers the scheduled smart sweep when due.
    pub fn on_timer_tick(&self, server: &mut dyn ServerContext) {
        self.refresh_host_metrics(server);
        let (emit_warnings, remaining, sweep_due, emergency) = {
            let mut state = self.lock_state();
            let config = state.engine.config().clone();
            if !config.enabled {
                return;
            }
            state.remaining_seconds = state.remaining_seconds.saturating_sub(1);
            state.emergency_cooldown_seconds = state.emergency_cooldown_seconds.saturating_sub(1);
            let remaining = state.remaining_seconds;
            let mut warning_count = 0usize;
            for threshold in &config.warning_seconds {
                if remaining > 0 && remaining <= *threshold && state.warned.insert(*threshold) {
                    warning_count += 1;
                }
            }
            let emit_warnings = if config.broadcast_events {
                warning_count
            } else {
                0
            };
            let tps = state
                .metrics
                .tick_stats
                .as_ref()
                .filter(|stats| stats.sample_count > 0 && stats.average_nanos > 0)
                .map(|stats| 1_000_000_000.0 / stats.average_nanos as f64);
            let emergency = tps.is_some_and(|tps| tps < config.emergency_tps_threshold)
                && state.emergency_cooldown_seconds == 0;
            (emit_warnings, remaining, remaining == 0, emergency)
        };

        for _ in 0..emit_warnings {
            server.broadcast(&Component::text(format!(
                "{CLEARLAG_PREFIX} Smart cleanup in {remaining}s."
            )));
        }

        if !sweep_due && !emergency {
            return;
        }

        let report = self.execute_sweep(server, SweepTarget::All, true);
        let (broadcast, was_scheduled) = {
            let mut state = self.lock_state();
            let interval = state.engine.config().sweep_interval_seconds;
            let broadcast = state.engine.config().broadcast_events;
            let emergency_cooldown = state.engine.config().emergency_cooldown_seconds;
            state.sweeps_performed = state.sweeps_performed.saturating_add(1);
            state.total_removed = state
                .total_removed
                .saturating_add(report.removed_total() as u64);
            state.last_report = Some(report.clone());
            if sweep_due {
                state.remaining_seconds = interval;
                state.warned.clear();
            }
            if emergency {
                state.emergency_sweeps = state.emergency_sweeps.saturating_add(1);
                state.emergency_cooldown_seconds = emergency_cooldown;
            }
            (broadcast, sweep_due)
        };
        self.persist_state_async();
        if broadcast {
            if emergency && !was_scheduled {
                server.broadcast(&Component::text(format!(
                    "{CLEARLAG_PREFIX} Emergency TPS sweep: {}",
                    format_report(&report)
                )));
            } else {
                server.broadcast(&Component::text(format_report(&report)));
            }
        }
    }
}

fn write_state(dir: &Path, state: &StoredState) -> Result<(), String> {
    let path = confined_write_path(dir, Path::new(STATE_FILE))
        .map_err(|err| format!("resolve {STATE_FILE}: {err}"))?;
    let json =
        serde_json::to_vec_pretty(state).map_err(|err| format!("serialize {STATE_FILE}: {err}"))?;
    atomic_write(&path, &json).map_err(|err| format!("write {}: {err}", path.display()))
}

fn validated_key(raw: &str) -> SdkResult<String> {
    if raw.trim().is_empty() {
        return Err(SdkError::InvalidArgument(
            "whitelist identifier must not be empty".to_owned(),
        ));
    }
    let normalized = normalize_key(raw);
    if let Some(namespace) = normalized.strip_suffix(":*") {
        let valid = !namespace.is_empty()
            && !namespace.contains(':')
            && namespace
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'));
        if !valid {
            return Err(SdkError::InvalidArgument(format!(
                "invalid whitelist wildcard '{raw}'"
            )));
        }
        return Ok(normalized);
    }
    NamespacedKey::parse(&normalized).map_err(|err| {
        SdkError::InvalidArgument(format!("invalid whitelist identifier '{raw}': {err}"))
    })?;
    Ok(normalized)
}

fn pdc_value_truthy(value: &PdcValue) -> bool {
    match value {
        PdcValue::Byte(raw) => *raw != 0,
        PdcValue::Short(raw) => *raw != 0,
        PdcValue::Int(raw) => *raw != 0,
        PdcValue::Long(raw) => *raw != 0,
        PdcValue::Float(raw) => *raw != 0.0,
        PdcValue::Double(raw) => *raw != 0.0,
        PdcValue::String(raw) => !raw.trim().is_empty() && !raw.eq_ignore_ascii_case("false"),
        PdcValue::ByteArray(raw) => !raw.is_empty(),
        PdcValue::IntArray(raw) => !raw.is_empty(),
        PdcValue::LongArray(raw) => !raw.is_empty(),
        PdcValue::Container(container) => !container.is_empty(),
        _ => false,
    }
}

fn is_tame_key(key: &str) -> bool {
    matches!(key, "tamed" | "owner" | "trusted" | "tameable" | "sitting")
}

fn is_item_key(key: &str) -> bool {
    matches!(key, "item" | "item_type" | "item_id")
}

fn refresh_entity_metadata(
    server: &mut dyn ServerContext,
    world_id: &WorldId,
    entity_id: EntityId,
    entity_type: &NamespacedKey,
    info: &mut EntityInfo,
) {
    let mut dropped_material: Option<MaterialId> = None;
    server.with_world(world_id, &mut |world| {
        world.with_entity(entity_id, &mut |entity| {
            info.named = entity.custom_name().is_some();
            if entity.is_tamed() {
                info.tamed = true;
            }
            if let Some(owner) = entity.owner_uuid() {
                info.owner_uuid = Some(owner.to_string());
            }
            let scoreboard_tags = entity.scoreboard_tags();
            if !scoreboard_tags.is_empty() {
                info.scoreboard_tags = scoreboard_tags.to_vec();
            }
            if let Some(stack) = entity.dropped_item() {
                dropped_material = Some(stack.material.clone());
                info.item_key = Some(normalize_key(&stack.material.key().to_string()));
            }
            let pdc = entity.pdc();
            for key in pdc.keys() {
                let Some(value) = pdc.get(key) else {
                    continue;
                };
                let key_name = key.key().to_ascii_lowercase();
                if is_tame_key(&key_name) && pdc_value_truthy(value) {
                    info.tamed = true;
                }
                if is_item_key(&key_name)
                    && let PdcValue::String(raw) = value
                {
                    let normalized = normalize_key(raw);
                    if !normalized.is_empty() && normalized != "minecraft:" {
                        info.item_key = Some(normalized);
                    }
                }
            }
        });
    });
    if dropped_material.is_none()
        && let Some(item_key) = &info.item_key
    {
        dropped_material = MaterialId::parse(item_key).ok();
    }
    let registry = server.registry_lookup();
    apply_registry_metadata(info, registry, entity_type, dropped_material.as_ref());
}

fn apply_registry_metadata(
    info: &mut EntityInfo,
    registry: Option<&mut dyn RegistryLookup>,
    entity_type: &NamespacedKey,
    dropped_material: Option<&MaterialId>,
) {
    let Some(registry) = registry else {
        return;
    };
    if let Some(category) = registry.entity_type_category(entity_type) {
        info.mob_category = Some(category);
    }
    if let Some(material) = dropped_material {
        info.item_tags = registry
            .item_tags(material)
            .iter()
            .map(|tag| normalize_tag_key(&tag.to_string()))
            .filter(|tag| !tag.is_empty() && tag != "minecraft:")
            .collect();
    }
}

#[must_use]
pub fn format_report(report: &SweepReport) -> String {
    let base = format!(
        "{CLEARLAG_PREFIX} Removed {} entities ({} items, {} mobs) across {} chunk(s); skipped {} protected.",
        report.removed_total(),
        report.removed_items,
        report.removed_mobs,
        report.chunks_affected,
        report.protected_skipped
    );
    if report.deferred > 0 {
        format!(
            "{base} {} deferred by per-tick removal budget.",
            report.deferred
        )
    } else {
        base
    }
}

#[must_use]
pub fn format_snapshot_lines(snapshot: &Snapshot, config: &ClearLagConfig) -> Vec<String> {
    let mut lines = vec![format!(
        "{CLEARLAG_PREFIX} Tracked {} entities: {} items, {} mobs, {} protected.",
        snapshot.total_entities,
        snapshot.total_items,
        snapshot.total_mobs,
        snapshot.protected_entities
    )];
    if snapshot.hotspots.is_empty() {
        lines.push(format!(
            "{CLEARLAG_PREFIX} Hotspots: none (thresholds items >= {}, mobs >= {}).",
            config.chunk_item_threshold, config.chunk_entity_threshold
        ));
    } else {
        lines.push(format!(
            "{CLEARLAG_PREFIX} Hotspots ({}):",
            snapshot.hotspots.len()
        ));
        for chunk in &snapshot.hotspots {
            lines.push(format!(
                " - {} {},{}: {} items, {} mobs, {} entities, {} protected",
                chunk.world,
                chunk.x,
                chunk.z,
                chunk.items,
                chunk.mobs,
                chunk.entities,
                chunk.protected
            ));
        }
    }
    lines
}

#[must_use]
pub fn format_status_lines(status: &ServiceStatus) -> Vec<String> {
    let config = &status.config;
    let mut lines = vec![
        format!(
            "{CLEARLAG_PREFIX} status: enabled={}, interval={}s, next sweep in {}s.",
            config.enabled, config.sweep_interval_seconds, status.next_sweep_seconds
        ),
        format!(
            "{CLEARLAG_PREFIX} thresholds: items>={}, mobs>={}, warnings={:?}, hotspots={}, broadcast={}.",
            config.chunk_item_threshold,
            config.chunk_entity_threshold,
            config.warning_seconds,
            config.hotspot_limit,
            config.broadcast_events
        ),
        format!(
            "{CLEARLAG_PREFIX} whitelist={} entries, tracked={}, sweeps={}, removed={}.",
            config.whitelist.len(),
            status.tracked_entities,
            status.sweeps_performed,
            status.total_removed
        ),
    ];
    let adaptive = &status.effective_thresholds;
    lines.push(format!(
        "{CLEARLAG_PREFIX} effective thresholds: items>={}, mobs>={} (adaptive_triggered={}, tps={}).",
        adaptive.effective.item,
        adaptive.effective.entity,
        adaptive.triggered,
        adaptive
            .tps
            .map_or_else(|| "unknown".to_owned(), |tps| format!("{tps:.1}"))
    ));
    lines.push(format!(
        "{CLEARLAG_PREFIX} exemptions: worlds={}, regions={}, emergency_tps<{:.1} cooldown={}s, emergency_sweeps={}.",
        config.exempt_worlds.len(),
        config.exempt_regions.len(),
        config.emergency_tps_threshold,
        config.emergency_cooldown_seconds,
        status.emergency_sweeps
    ));
    if !status.host_metrics.world_census.worlds.is_empty() {
        lines.push(format!(
            "{CLEARLAG_PREFIX} host census: {} loaded chunks, {} entities.",
            status.host_metrics.world_census.total_loaded_chunks(),
            status.host_metrics.world_census.total_entities()
        ));
    }
    if let Some(report) = &status.last_report {
        lines.push(format!(
            "{CLEARLAG_PREFIX} last sweep: {} removed ({} items, {} mobs), {} protected skipped.",
            report.removed_total(),
            report.removed_items,
            report.removed_mobs,
            report.protected_skipped
        ));
    }
    lines
}

impl ClearLagPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self {
            meta: plugin_meta(),
            service: Arc::new(ClearLagService::new(ClearLagConfig::default())),
            sweep_task: None,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<ClearLagService> {
        Arc::clone(&self.service)
    }
}

impl Default for ClearLagPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ClearLagPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let load_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            let config = match &loaded {
                Ok(config) => config.clone(),
                Err(_) => ClearLagConfig::default().normalized(),
            };
            if !store.exists(CONFIG_PATH)
                && let Err(err) = save_config(&store, &config)
            {
                Err(err)
            } else {
                loaded
            }
        };
        let config = match load_result {
            Ok(config) => config,
            Err(err) => {
                ctx.logger().warn(
                    PLUGIN_NAME,
                    &format!("failed to load config, using defaults: {err}"),
                );
                ClearLagConfig::default().normalized()
            }
        };
        self.service.replace_config(config);
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger().warn(
                PLUGIN_NAME,
                &format!("failed to load cleanup history: {err}"),
            );
        }
        ctx.register_service(Arc::clone(&self.service))?;

        let service = Arc::clone(&self.service);
        ctx.subscribe::<EntitySpawnEvent>(EventPriority::Normal, move |event, server| {
            let chunk = event.location.chunk_pos();
            let mut info = EntityInfo::new(
                event.entity_id.as_u64(),
                event.entity_type.to_string(),
                event.location.world.key(),
                chunk.x,
                chunk.z,
            );
            refresh_entity_metadata(
                server,
                &event.location.world,
                event.entity_id,
                &event.entity_type,
                &mut info,
            );
            service.observe_spawn(info);
        });

        let service = Arc::clone(&self.service);
        ctx.subscribe::<EntityDeathEvent>(EventPriority::Normal, move |event, _server| {
            service.observe_death(event.entity_id.as_u64());
        });

        let service = Arc::clone(&self.service);
        ctx.subscribe::<EntityLeaveLevelEvent>(EventPriority::Normal, move |event, _server| {
            service.observe_death(event.entity_id.as_u64());
        });

        let service = Arc::clone(&self.service);
        ctx.subscribe::<EntityPickupItemEvent>(EventPriority::Normal, move |event, _server| {
            service.observe_death(event.item_entity_id.as_u64());
        });

        let service = Arc::clone(&self.service);
        ctx.subscribe::<ChunkUnloadEvent>(EventPriority::Normal, move |event, _server| {
            service.forget_chunk(event.world.key(), event.chunk.x, event.chunk.z);
        });

        register_commands(ctx, Arc::clone(&self.service))?;

        let service = Arc::clone(&self.service);
        let owner = ctx.folia_owner();
        let task_id = ctx.server().global_scheduler_mut().run_at_fixed_rate(
            &owner,
            TICKS_PER_SECOND,
            TICKS_PER_SECOND,
            Box::new(move |server, _handle| {
                service.on_timer_tick(server);
            }),
        )?;
        self.sweep_task = Some(task_id);
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        if let Some(id) = self.sweep_task.take() {
            let owner = ctx.folia_owner();
            let _ = ctx.server().global_scheduler_mut().cancel(&owner, id);
        }
        let persist_result = {
            let store = ctx.config();
            self.service.persist(&store)
        };
        if let Err(err) = persist_result {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist config: {err}"));
        }
        if let Err(err) = self.service.persist_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist state: {err}"));
        }
        ctx.logger().info(PLUGIN_NAME, "disabled");
        Ok(())
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<ClearLagService>) -> SdkResult<()> {
    let spec = CommandSpec::new(COMMAND_NAME)
        .alias(COMMAND_ALIAS)
        .permission(PERMISSION_NODE)
        .description("Smart entity and item cleanup with hotspot detection and whitelist")
        .usage("/clearlag [subcommand:choice]")
        .subcommand(
            CommandSpec::new("check")
                .description("Report tracked entity/item counts and hotspot chunks")
                .usage("/clearlag check"),
        )
        .subcommand(
            CommandSpec::new("clear")
                .description("Run a manual whitelist-respecting sweep")
                .usage("/clearlag clear [target:choice]")
                .arg(ArgSpec::optional("target")),
        )
        .subcommand(
            CommandSpec::new("whitelist")
                .description("Manage the protected entity/item whitelist")
                .usage("/clearlag whitelist [action:choice]")
                .subcommand(
                    CommandSpec::new("add")
                        .usage("/clearlag whitelist add <id:string>")
                        .arg(ArgSpec::required("id")),
                )
                .subcommand(
                    CommandSpec::new("remove")
                        .usage("/clearlag whitelist remove <id:string>")
                        .arg(ArgSpec::required("id")),
                )
                .subcommand(CommandSpec::new("list").usage("/clearlag whitelist list")),
        )
        .subcommand(
            CommandSpec::new("status")
                .description("Show scheduler, threshold and whitelist status")
                .usage("/clearlag status"),
        )
        .subcommand(
            CommandSpec::new("action")
                .description("Run a bounded admin-panel cleanup action")
                .usage("/clearlag action <action:choice>")
                .arg(ArgSpec::required("action")),
        )
        .subcommand(
            CommandSpec::new("reload")
                .description("Reload configuration from ConfigStore")
                .usage("/clearlag reload"),
        );
    ctx.register_command(
        spec,
        Box::new(move |command_ctx: &CommandContext<'_>, server, sink| {
            handle_command(&service, command_ctx, server, sink)
        }),
    )
}

fn handle_command(
    service: &Arc<ClearLagService>,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        None | Some("status") => {
            let status = service.status();
            let lines = format_status_lines(&status);
            for line in &lines {
                sink.send_message(line);
            }
            CommandResult::Ok(Some(lines.first().cloned().unwrap_or_default()))
        }
        Some("check") => {
            let snapshot = service.check(server);
            let config = service.config();
            let lines = format_snapshot_lines(&snapshot, &config);
            for line in &lines {
                sink.send_message(line);
            }
            CommandResult::Ok(Some(format!(
                "tracked={} items={} mobs={} hotspots={}",
                snapshot.total_entities,
                snapshot.total_items,
                snapshot.total_mobs,
                snapshot.hotspots.len()
            )))
        }
        Some("clear") => {
            let target = match ctx.args.get(1) {
                None => SweepTarget::All,
                Some(raw) => match SweepTarget::parse(raw) {
                    Some(target) => target,
                    None => {
                        let usage = "Usage: /clearlag clear [target:choice] (items|mobs|all)";
                        sink.send_message(usage);
                        return CommandResult::Usage(usage.to_owned());
                    }
                },
            };
            let report = service.clear(server, target);
            let message = format_report(&report);
            sink.send_message(&message);
            if service.config().broadcast_events {
                server.broadcast(&Component::text(message.clone()));
            }
            CommandResult::Ok(Some(message))
        }
        Some("whitelist") => handle_whitelist_command(service, ctx, server, sink),
        Some("action") => {
            let Some(action) = ctx.args.get(1) else {
                let usage = "Usage: /clearlag action <sweep|smart|status>";
                sink.send_message(usage);
                return CommandResult::Usage(usage.to_owned());
            };
            match service.apply_panel_action(server, action) {
                Ok(message) => {
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CLEARLAG_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some("reload") => {
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload(&store) {
                Ok(config) => {
                    let message = format!(
                        "{CLEARLAG_PREFIX} Reloaded configuration: interval={}s, items>={}, mobs>={}, whitelist={}.",
                        config.sweep_interval_seconds,
                        config.chunk_item_threshold,
                        config.chunk_entity_threshold,
                        config.whitelist.len()
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CLEARLAG_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some(other) => {
            let message = format!(
                "{CLEARLAG_PREFIX} Unknown subcommand '{other}'. Usage: /clearlag [subcommand:choice]"
            );
            sink.send_message(&message);
            CommandResult::Usage("/clearlag [subcommand:choice]".to_owned())
        }
    }
}

fn handle_whitelist_command(
    service: &Arc<ClearLagService>,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn MessageSink,
) -> CommandResult {
    match ctx.args.get(1).map(String::as_str) {
        Some("list") | None => {
            let entries = service.whitelist_list();
            let rendered = if entries.is_empty() {
                "none".to_owned()
            } else {
                entries.join(", ")
            };
            let message = format!(
                "{CLEARLAG_PREFIX} Whitelist ({}): {rendered}",
                entries.len()
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(action @ ("add" | "remove")) => {
            let Some(raw_id) = ctx.args.get(2) else {
                let usage = format!("Usage: /clearlag whitelist {action} <id:string>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let changed = if action == "add" {
                service.whitelist_add(raw_id)
            } else {
                service.whitelist_remove(raw_id)
            };
            let changed = match changed {
                Ok(changed) => changed,
                Err(err) => {
                    let message = format!("{CLEARLAG_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let config = service.config();
            let persist_result = {
                let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
                save_config(&store, &config)
            };
            if let Err(err) = persist_result {
                let message = format!("{CLEARLAG_PREFIX} Failed to persist whitelist: {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let normalized = normalize_key(raw_id);
            let message = match (action, changed) {
                ("add", true) => format!("{CLEARLAG_PREFIX} Added {normalized} to whitelist."),
                ("add", false) => {
                    format!("{CLEARLAG_PREFIX} {normalized} is already whitelisted.")
                }
                ("remove", true) => {
                    format!("{CLEARLAG_PREFIX} Removed {normalized} from whitelist.")
                }
                _ => format!("{CLEARLAG_PREFIX} {normalized} is not in the whitelist."),
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(other) => {
            let usage = format!(
                "{CLEARLAG_PREFIX} Unknown whitelist action '{other}'. Usage: /clearlag whitelist [action:choice]"
            );
            sink.send_message(&usage);
            CommandResult::Usage("/clearlag whitelist [action:choice]".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sunrise_plugin_sdk::identity::PlayerId;
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};
    use sunrise_plugin_sdk::permission::DenyAll;
    use sunrise_plugin_sdk::player::MockPlayer;
    use sunrise_plugin_sdk::prelude::VecMessageSink;
    use sunrise_plugin_sdk::server::Server;
    use sunrise_plugin_sdk::spatial::Location;
    use sunrise_plugin_sdk::tags::MobCategory;
    use sunrise_plugin_sdk::world::{MockWorld, World};

    #[test]
    fn plugin_meta_negotiates_api_version() {
        let meta = plugin_meta();
        assert_eq!(meta.name, PLUGIN_NAME);
        assert_eq!(meta.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(meta.api_version, Some(ApiVersion::new(8, 0)));
    }

    #[test]
    fn enable_registers_service_and_disable_cleans_up() -> SdkResult<()> {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        manager.register(Box::new(ClearLagPlugin::new()))?;
        manager.enable_plugin(PLUGIN_NAME, &mut host)?;
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(host.services().contains::<ClearLagService>());
        manager.disable_plugin(PLUGIN_NAME, &mut host)?;
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Disabled));
        assert!(!host.services().contains::<ClearLagService>());
        Ok(())
    }

    #[test]
    fn spawn_events_read_pdc_tamed_and_item_metadata() -> SdkResult<()> {
        let mut host = LiveServerHost::new();
        let world_id = WorldId::new("overworld")?;
        host.server_mut()
            .add_world(MockWorld::new(world_id.clone()));
        let location = Location::at(world_id.clone(), 4.5, 64.0, 8.5);

        let wolf_kind = NamespacedKey::minecraft("wolf")?;
        let star_item = sunrise_plugin_sdk::item::ItemStack::new(
            sunrise_plugin_sdk::item::MaterialId::minecraft("nether_star")?,
            1,
        )?;
        let mut spawn_error: Option<SdkError> = None;
        let found = host.server_mut().with_world(&world_id, &mut |world| {
            if let Err(err) = World::spawn_entity(world, wolf_kind.clone(), location.clone()) {
                spawn_error = Some(err);
            }
            if let Err(err) = world.drop_item(location.clone(), star_item.clone()) {
                spawn_error = Some(err);
            }
        });
        if !found {
            return Err(SdkError::PluginError("missing world".to_owned()));
        }
        if let Some(err) = spawn_error {
            return Err(err);
        }

        let tamed_key = NamespacedKey::new("sunrise", "tamed")?;
        let item_key = NamespacedKey::new("sunrise", "item")?;
        let entities = host
            .server()
            .mock_world(&world_id)
            .map(|world| world.entities())
            .unwrap_or_default();
        let wolf = entities
            .iter()
            .find(|entity| entity.kind.key() == "wolf")
            .ok_or_else(|| SdkError::PluginError("wolf missing".to_owned()))?;
        let star = entities
            .iter()
            .find(|entity| entity.kind.key() == "item")
            .ok_or_else(|| SdkError::PluginError("item missing".to_owned()))?;
        let wolf_id = EntityId::new(wolf.id);
        let star_id = EntityId::new(star.id);
        let _ = host.server_mut().with_world(&world_id, &mut |world| {
            world.with_entity(wolf_id, &mut |entity| {
                entity.pdc_mut().set(tamed_key.clone(), PdcValue::Int(1));
            });
            world.with_entity(star_id, &mut |entity| {
                entity.pdc_mut().set(
                    item_key.clone(),
                    PdcValue::String("minecraft:nether_star".to_owned()),
                );
            });
        });

        let mut manager = PluginManager::new();
        manager.register(Box::new(ClearLagPlugin::new()))?;
        manager.enable_plugin(PLUGIN_NAME, &mut host)?;

        let mut wolf_event = EntitySpawnEvent {
            entity_id: wolf_id,
            entity_type: NamespacedKey::minecraft("wolf")?,
            location: Location::at(world_id.clone(), 4.5, 64.0, 8.5),
            loaded_from_disk: false,
            cancelled: false,
        };
        sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut wolf_event)?;
        let mut item_event = EntitySpawnEvent {
            entity_id: star_id,
            entity_type: NamespacedKey::minecraft("item")?,
            location: Location::at(world_id, 4.5, 64.0, 8.5),
            loaded_from_disk: false,
            cancelled: false,
        };
        sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut item_event)?;

        let service = host.services().require::<ClearLagService>()?;
        let snapshot = service.check(&mut host);
        assert_eq!(snapshot.total_items, 1);
        assert_eq!(snapshot.total_mobs, 1);
        assert_eq!(snapshot.protected_entities, 2);
        manager.disable_plugin(PLUGIN_NAME, &mut host)?;
        Ok(())
    }

    #[test]
    fn command_permission_denied_for_unprivileged_player() -> SdkResult<()> {
        let mut host = LiveServerHost::new();
        host.server_mut().set_permission_provider(Box::new(DenyAll));
        let world_id = WorldId::new("overworld")?;
        host.server_mut()
            .add_world(MockWorld::new(world_id.clone()));
        let player_id = PlayerId::new(1);
        host.server_mut().add_player(MockPlayer::new(
            player_id,
            "Alice",
            Location::at(world_id, 0.0, 64.0, 0.0),
        ));
        let mut manager = PluginManager::new();
        manager.register(Box::new(ClearLagPlugin::new()))?;
        manager.enable_plugin(PLUGIN_NAME, &mut host)?;

        let actor = sunrise_plugin_sdk::actor::CommandActor::player(
            sunrise_plugin_sdk::identity::PlayerRef::new(player_id, "Alice"),
            None,
        );
        let mut sink = VecMessageSink::new();
        let dispatcher = std::mem::take(host.commands_mut());
        let result = dispatcher.dispatch(&actor, &mut host, "/clearlag status", &mut sink);
        *host.commands_mut() = dispatcher;
        assert!(matches!(result, Err(SdkError::PermissionDenied { .. })));
        assert!(
            sink.messages()
                .iter()
                .any(|line| line.contains("permission"))
        );
        manager.disable_plugin(PLUGIN_NAME, &mut host)?;
        Ok(())
    }

    struct FakeMetricsHost {
        ticks: TickStats,
        census: WorldCensus,
    }

    impl ServerMetricsHost for FakeMetricsHost {
        fn tick_stats(&self) -> TickStats {
            self.ticks.clone()
        }

        fn tick_times_nanos(
            &self,
            _limit: usize,
        ) -> Vec<sunrise_plugin_sdk::server_metrics::ServerTickSample> {
            Vec::new()
        }

        fn latest_tick(&self) -> Option<sunrise_plugin_sdk::server_metrics::ServerTickSample> {
            None
        }

        fn memory_stats(&self) -> Option<sunrise_plugin_sdk::server_metrics::MemoryStats> {
            None
        }

        fn world_census(&self) -> WorldCensus {
            self.census.clone()
        }
    }

    struct FakeRegistry;

    impl RegistryLookup for FakeRegistry {
        fn item_in_tag(&self, _item: &MaterialId, _tag: &NamespacedKey) -> bool {
            false
        }

        fn item_tags(&self, item: &MaterialId) -> Vec<NamespacedKey> {
            if item.key().key() == "diamond_sword" {
                vec![NamespacedKey::minecraft_static("swords")]
            } else {
                Vec::new()
            }
        }

        fn block_in_tag(&self, _block: &MaterialId, _tag: &NamespacedKey) -> bool {
            false
        }

        fn block_tags(&self, _block: &MaterialId) -> Vec<NamespacedKey> {
            Vec::new()
        }

        fn entity_type_in_tag(&self, _entity_type: &NamespacedKey, _tag: &NamespacedKey) -> bool {
            false
        }

        fn entity_type_tags(&self, _entity_type: &NamespacedKey) -> Vec<NamespacedKey> {
            Vec::new()
        }

        fn entity_type_category(&self, entity_type: &NamespacedKey) -> Option<MobCategory> {
            match entity_type.key() {
                "zombie" => Some(MobCategory::Hostile),
                "contraption" => Some(MobCategory::Other),
                _ => None,
            }
        }
    }

    #[test]
    fn host_metrics_and_panel_descriptor_expose_live_cleanup_status() -> SdkResult<()> {
        use sunrise_plugin_sdk::admin_panel::{AdminConsoleHost, EvidenceRef, PanelAction};
        use sunrise_plugin_sdk::server_metrics::{ChunkCensus, WorldCensusEntry};

        let world = WorldId::new("overworld")?;
        let mut metrics_host = FakeMetricsHost {
            ticks: TickStats::new(
                20,
                100_000_000,
                80_000_000,
                120_000_000,
                95_000_000,
                110_000_000,
                118_000_000,
            ),
            census: WorldCensus::new(vec![WorldCensusEntry::new(
                world.clone(),
                ChunkCensus::new(9, 2, 120, 4),
            )]),
        };
        let metrics = HostMetrics::from_host(&mut metrics_host);
        assert_eq!(
            metrics.tick_stats.as_ref().map(|stats| stats.average_nanos),
            Some(100_000_000)
        );
        assert_eq!(metrics.world_census.total_loaded_chunks(), 9);
        assert_eq!(metrics.world_census.total_entities(), 120);

        let service = ClearLagService::new(ClearLagConfig::default());
        service.replace_config(ClearLagConfig {
            chunk_item_threshold: 64,
            chunk_entity_threshold: 32,
            adaptive_tps_threshold: 20.0,
            adaptive_min_factor: 0.5,
            ..ClearLagConfig::default()
        });
        service.apply_host_metrics(metrics);
        let adaptive = service.effective_thresholds();
        assert!(adaptive.triggered);
        assert_eq!(adaptive.tps, Some(10.0));
        assert_eq!(adaptive.effective.item, 32);
        assert_eq!(adaptive.effective.entity, 16);

        service.observe_spawn(
            EntityInfo::new(1, "minecraft:zombie", "overworld", 0, 0)
                .with_scoreboard_tag("keep")
                .with_mob_category(MobCategory::Hostile),
        );
        let panel = service.panel_descriptor();
        assert_eq!(panel.id, PLUGIN_NAME);
        assert_eq!(panel.title.to_plain_text(), "Sunrise ClearLag");
        assert_eq!(panel.revision, 0);

        struct RecordingConsole(Vec<PanelDescriptor>);
        impl AdminConsoleHost for RecordingConsole {
            fn panels(&self) -> Vec<PanelDescriptor> {
                self.0.clone()
            }
            fn submit_panel_action(&mut self, _action: PanelAction) -> SdkResult<()> {
                Ok(())
            }
            fn evidence(&self, _reference: &EvidenceRef) -> Option<Vec<u8>> {
                None
            }
        }
        let console = RecordingConsole(vec![panel]);
        let listed = console
            .panel(PLUGIN_NAME)
            .ok_or_else(|| SdkError::PluginError("panel missing".to_owned()))?;
        let metric = |label: &str| {
            listed.widgets.iter().find_map(|widget| match widget {
                PanelWidget::Metric {
                    label: name, value, ..
                } if name == label => Some(*value),
                _ => None,
            })
        };
        assert_eq!(metric("tracked_entities"), Some(1.0));
        assert_eq!(metric("protected_entities"), Some(1.0));
        assert_eq!(metric("item_threshold"), Some(32.0));
        assert_eq!(metric("entity_threshold"), Some(16.0));
        assert_eq!(metric("tps"), Some(10.0));
        assert_eq!(metric("census_entities"), Some(120.0));
        assert_eq!(metric("census_loaded_chunks"), Some(9.0));
        Ok(())
    }

    #[test]
    fn registry_metadata_sets_mob_category_and_dropped_item_tags() -> SdkResult<()> {
        let mut info = EntityInfo::new(1, "modded:monster", "overworld", 0, 0)
            .with_dropped_item("minecraft:diamond_sword");
        let zombie = NamespacedKey::minecraft("zombie")?;
        let sword = MaterialId::minecraft("diamond_sword")?;
        let mut registry = FakeRegistry;
        apply_registry_metadata(&mut info, Some(&mut registry), &zombie, Some(&sword));
        assert_eq!(info.mob_category, Some(MobCategory::Hostile));
        assert_eq!(info.item_tags, vec!["minecraft:swords".to_owned()]);

        let mut technical = EntityInfo::new(2, "modded:contraption", "overworld", 0, 0);
        let contraption = NamespacedKey::minecraft("contraption")?;
        let mut registry = FakeRegistry;
        apply_registry_metadata(&mut technical, Some(&mut registry), &contraption, None);
        assert_eq!(technical.mob_category, Some(MobCategory::Other));
        assert!(!ClearLagEngine::new(ClearLagConfig::default()).is_mob(&technical));
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod persistence_tests {
    use std::path::PathBuf;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-clearlag-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn crash_restart_restores_cleanup_counters() {
        let dir = temp_dir("restart");
        let first = ClearLagService::new(ClearLagConfig::default());
        first.set_data_dir(dir.clone());
        first.record_report(&SweepReport {
            target: SweepTarget::All,
            smart: true,
            scanned: 10,
            removed_items: 3,
            removed_mobs: 2,
            protected_skipped: 1,
            deferred: 0,
            chunks_affected: 2,
        });
        if let Ok(mut state) = first.inner.lock() {
            state.emergency_sweeps = 2;
        }
        first.persist_state().expect("persist state");

        let restarted = ClearLagService::new(ClearLagConfig::default());
        restarted.set_data_dir(dir.clone());
        assert!(restarted.load_state().expect("load state"));
        let status = restarted.status();
        assert_eq!(status.sweeps_performed, 1);
        assert_eq!(status.total_removed, 5);
        assert_eq!(status.emergency_sweeps, 2);
        assert!(
            status
                .last_report
                .as_ref()
                .is_some_and(|report| report.removed_total() == 5)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn panel_action_routes_bounded_controls() {
        let mut host = sunrise_plugin_sdk::live_host::LiveServerHost::new();
        let service = ClearLagService::new(ClearLagConfig::default());
        assert!(service.apply_panel_action(&mut host, "bogus").is_err());
        let status = service
            .apply_panel_action(&mut host, "status")
            .expect("status action");
        assert!(status.contains("status:"));
        let sweep = service
            .apply_panel_action(&mut host, "sweep")
            .expect("sweep action");
        assert!(sweep.contains("Removed"));
    }

    #[test]
    fn exemptions_protect_worlds_and_regions() {
        let config = ClearLagConfig {
            exempt_worlds: vec![" World_Nether ".to_owned()],
            exempt_regions: vec!["overworld:10,10,20,20".to_owned()],
            ..ClearLagConfig::default()
        }
        .normalized();
        assert!(config.is_exempt("world_nether", 0, 0));
        assert!(config.is_exempt("overworld", 15, 15));
        assert!(!config.is_exempt("overworld", 5, 5));
        let engine = ClearLagEngine::new(config);
        assert!(engine.is_protected(&EntityInfo::new(
            1,
            "minecraft:zombie",
            "world_nether",
            0,
            0
        )));
        assert!(engine.is_protected(&EntityInfo::new(2, "minecraft:zombie", "overworld", 15, 15)));
        assert!(!engine.is_protected(&EntityInfo::new(3, "minecraft:zombie", "overworld", 5, 5)));
    }
}
