//! Sunrise SDK binding: live entity scanning, service export, commands and Folia scheduling.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::entity::EntityId;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::entity::EntityPickupItemEvent;
use sunrise_plugin_sdk::events::{ChunkUnloadEvent, EntityDeathEvent, EntitySpawnEvent};
use sunrise_plugin_sdk::identity::WorldId;
use sunrise_plugin_sdk::pdc::{NamespacedKey, PdcValue};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{
    MessageSink, Plugin, PluginContext, SdkError, SdkResult, ServerContext,
};

use crate::ClearLagPlugin;
use crate::config::{CONFIG_PATH, ClearLagConfig, load_config, normalize_key, save_config};
use crate::engine::{
    CLEARLAG_PREFIX, ClearLagEngine, EntityInfo, Snapshot, SweepReport, SweepTarget,
};

pub const PLUGIN_NAME: &str = "sunrise-clearlag";
pub const COMMAND_NAME: &str = "clearlag";
pub const COMMAND_ALIAS: &str = "lagg";
pub const PERMISSION_NODE: &str = "clearlag.admin";

const TICKS_PER_SECOND: u64 = 20;

#[must_use]
pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatus {
    pub config: ClearLagConfig,
    pub next_sweep_seconds: u64,
    pub sweeps_performed: u64,
    pub total_removed: u64,
    pub tracked_entities: usize,
    pub last_report: Option<SweepReport>,
}

struct ServiceState {
    engine: ClearLagEngine,
    remaining_seconds: u64,
    warned: BTreeSet<u64>,
    sweeps_performed: u64,
    total_removed: u64,
    last_report: Option<SweepReport>,
}

/// Thread-safe cleanup service exported through `ServiceRegistry`.
pub struct ClearLagService {
    inner: Mutex<ServiceState>,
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
                last_report: None,
            }),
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
        ServiceStatus {
            config: state.engine.config().clone(),
            next_sweep_seconds: state.remaining_seconds,
            sweeps_performed: state.sweeps_performed,
            total_removed: state.total_removed,
            tracked_entities: state.engine.tracked_count(),
            last_report: state.last_report.clone(),
        }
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

    /// Returns a snapshot of the incrementally tracked entities without scanning worlds.
    #[must_use]
    pub fn check(&self, _server: &mut dyn ServerContext) -> Snapshot {
        self.lock_state().engine.snapshot()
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
        let mut state = self.lock_state();
        state.sweeps_performed = state.sweeps_performed.saturating_add(1);
        state.total_removed = state
            .total_removed
            .saturating_add(report.removed_total() as u64);
        state.last_report = Some(report.clone());
    }

    fn execute_sweep(
        &self,
        server: &mut dyn ServerContext,
        target: SweepTarget,
        smart: bool,
    ) -> SweepReport {
        let (plan, protected_skipped, deferred, scanned) = {
            let state = self.lock_state();
            let budget = state.engine.config().max_removals_per_tick;
            let planned = state.engine.plan_with_budget(target, smart, budget);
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

    /// One-second scheduler tick: emits warnings, then performs a smart sweep when due.
    pub fn on_timer_tick(&self, server: &mut dyn ServerContext) {
        let (emit_warnings, remaining, sweep_due) = {
            let mut state = self.lock_state();
            let config = state.engine.config().clone();
            if !config.enabled {
                return;
            }
            state.remaining_seconds = state.remaining_seconds.saturating_sub(1);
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
            (emit_warnings, remaining, remaining == 0)
        };

        for _ in 0..emit_warnings {
            server.broadcast(&Component::text(format!(
                "{CLEARLAG_PREFIX} Smart cleanup in {remaining}s."
            )));
        }

        if !sweep_due {
            return;
        }

        let report = self.execute_sweep(server, SweepTarget::All, true);
        let broadcast = {
            let mut state = self.lock_state();
            let interval = state.engine.config().sweep_interval_seconds;
            let broadcast = state.engine.config().broadcast_events;
            state.remaining_seconds = interval;
            state.warned.clear();
            state.sweeps_performed = state.sweeps_performed.saturating_add(1);
            state.total_removed = state
                .total_removed
                .saturating_add(report.removed_total() as u64);
            state.last_report = Some(report.clone());
            broadcast
        };
        if broadcast {
            server.broadcast(&Component::text(format_report(&report)));
        }
    }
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
    info: &mut EntityInfo,
) {
    server.with_world(world_id, &mut |world| {
        world.with_entity(entity_id, &mut |entity| {
            info.named = entity.custom_name().is_some();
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
            refresh_entity_metadata(server, &event.location.world, event.entity_id, &mut info);
            service.observe_spawn(info);
        });

        let service = Arc::clone(&self.service);
        ctx.subscribe::<EntityDeathEvent>(EventPriority::Normal, move |event, _server| {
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
        ctx.logger().info(PLUGIN_NAME, "disabled");
        Ok(())
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<ClearLagService>) -> SdkResult<()> {
    let spec = CommandSpec::new(COMMAND_NAME)
        .alias(COMMAND_ALIAS)
        .permission(PERMISSION_NODE)
        .description("Smart entity and item cleanup with hotspot detection and whitelist")
        .usage("/clearlag <check|clear|whitelist|status|reload>")
        .subcommand(
            CommandSpec::new("check")
                .description("Report tracked entity/item counts and hotspot chunks")
                .usage("/clearlag check"),
        )
        .subcommand(
            CommandSpec::new("clear")
                .description("Run a manual whitelist-respecting sweep")
                .usage("/clearlag clear [items|mobs|all]")
                .arg(ArgSpec::optional("target")),
        )
        .subcommand(
            CommandSpec::new("whitelist")
                .description("Manage the protected entity/item whitelist")
                .usage("/clearlag whitelist <add|remove|list>")
                .subcommand(
                    CommandSpec::new("add")
                        .usage("/clearlag whitelist add <id>")
                        .arg(ArgSpec::required("id")),
                )
                .subcommand(
                    CommandSpec::new("remove")
                        .usage("/clearlag whitelist remove <id>")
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
                        let usage = "Usage: /clearlag clear [items|mobs|all]";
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
                "{CLEARLAG_PREFIX} Unknown subcommand '{other}'. Usage: /clearlag <check|clear|whitelist|status|reload>"
            );
            sink.send_message(&message);
            CommandResult::Usage("/clearlag <check|clear|whitelist|status|reload>".to_owned())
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
                let usage = format!("Usage: /clearlag whitelist {action} <id>");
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
                "{CLEARLAG_PREFIX} Unknown whitelist action '{other}'. Usage: /clearlag whitelist <add|remove|list>"
            );
            sink.send_message(&usage);
            CommandResult::Usage("/clearlag whitelist <add|remove|list>".to_owned())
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
            cancelled: false,
        };
        sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut wolf_event)?;
        let mut item_event = EntitySpawnEvent {
            entity_id: star_id,
            entity_type: NamespacedKey::minecraft("item")?,
            location: Location::at(world_id, 4.5, 64.0, 8.5),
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
}
