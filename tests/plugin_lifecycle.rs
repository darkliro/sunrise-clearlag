use std::collections::BTreeMap;

use sunrise_clearlag::{
    ClearLagConfig, ClearLagPlugin, ClearLagService, HostMetrics, PLUGIN_NAME, SweepTarget,
};
use sunrise_plugin_sdk::actor::{CommandActor, VecMessageSink};
use sunrise_plugin_sdk::config::{ConfigStore, MemoryConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::entity::EntityId;
use sunrise_plugin_sdk::events::{ChunkUnloadEvent, EntityDeathEvent, EntitySpawnEvent};
use sunrise_plugin_sdk::identity::{PlayerId, PlayerRef, WorldId};
use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
use sunrise_plugin_sdk::live_host::LiveServerHost;
use sunrise_plugin_sdk::manager::PluginManager;
use sunrise_plugin_sdk::pdc::{NamespacedKey, PdcValue};
use sunrise_plugin_sdk::player::MockPlayer;
use sunrise_plugin_sdk::prelude::{CommandResult, SdkError, SdkResult};
use sunrise_plugin_sdk::server::Server;
use sunrise_plugin_sdk::spatial::{ChunkPos, Location};
use sunrise_plugin_sdk::world::{MockWorld, World};

fn setup() -> SdkResult<(LiveServerHost, PluginManager, WorldId)> {
    let mut host = LiveServerHost::new();
    let world_id = WorldId::new("overworld")?;
    host.server_mut()
        .add_world(MockWorld::new(world_id.clone()));
    let mut manager = PluginManager::new();
    manager.register(Box::new(ClearLagPlugin::new()))?;
    manager.enable_plugin(PLUGIN_NAME, &mut host)?;
    Ok((host, manager, world_id))
}

fn parse_kind(kind: &str) -> SdkResult<NamespacedKey> {
    if kind.contains(':') {
        NamespacedKey::parse(kind)
    } else {
        NamespacedKey::minecraft(kind)
    }
}

fn announce_spawn(
    host: &mut LiveServerHost,
    world_id: &WorldId,
    entity_id: EntityId,
    kind: &str,
    x: f64,
    z: f64,
) -> SdkResult<()> {
    let mut event = EntitySpawnEvent {
        entity_id,
        entity_type: parse_kind(kind)?,
        location: Location::at(world_id.clone(), x, 64.0, z),
        loaded_from_disk: false,
        cancelled: false,
    };
    sunrise_plugin_sdk::event::dispatch_event_observe(host, &mut event)?;
    Ok(())
}

fn spawn(
    host: &mut LiveServerHost,
    world_id: &WorldId,
    kind: &str,
    x: f64,
    z: f64,
) -> SdkResult<EntityId> {
    let key = parse_kind(kind)?;
    let location = Location::at(world_id.clone(), x, 64.0, z);
    let mut spawned: Option<EntityId> = None;
    let mut error: Option<SdkError> = None;
    let found = host
        .server_mut()
        .with_world(world_id, &mut |world| match World::spawn_entity(
            world,
            key.clone(),
            location.clone(),
        ) {
            Ok(id) => spawned = Some(id),
            Err(err) => error = Some(err),
        });
    if !found {
        return Err(SdkError::PluginError("world not loaded".to_owned()));
    }
    if let Some(err) = error {
        return Err(err);
    }
    let spawned =
        spawned.ok_or_else(|| SdkError::PluginError("entity was not spawned".to_owned()))?;
    announce_spawn(host, world_id, spawned, kind, x, z)?;
    Ok(spawned)
}

fn drop_stack(
    host: &mut LiveServerHost,
    world_id: &WorldId,
    material: &str,
    x: f64,
    z: f64,
) -> SdkResult<EntityId> {
    let stack = ItemStack::new(MaterialId::minecraft(material)?, 1)?;
    let location = Location::at(world_id.clone(), x, 64.0, z);
    let mut dropped: Option<EntityId> = None;
    let mut error: Option<SdkError> = None;
    let found =
        host.server_mut()
            .with_world(world_id, &mut |world| match world
                .drop_item(location.clone(), stack.clone())
            {
                Ok(id) => dropped = Some(id),
                Err(err) => error = Some(err),
            });
    if !found {
        return Err(SdkError::PluginError("world not loaded".to_owned()));
    }
    if let Some(err) = error {
        return Err(err);
    }
    let dropped =
        dropped.ok_or_else(|| SdkError::PluginError("item was not dropped".to_owned()))?;
    announce_spawn(host, world_id, dropped, "item", x, z)?;
    Ok(dropped)
}

fn entity_ids(host: &LiveServerHost, world_id: &WorldId, kind_suffix: &str) -> Vec<EntityId> {
    host.server()
        .mock_world(world_id)
        .map(|world| {
            world
                .entities()
                .into_iter()
                .filter(|snapshot| snapshot.kind.key() == kind_suffix)
                .map(|snapshot| EntityId::new(snapshot.id))
                .collect()
        })
        .unwrap_or_default()
}

fn entity_at_x(
    host: &LiveServerHost,
    world_id: &WorldId,
    kind_suffix: &str,
    x: f64,
) -> Option<EntityId> {
    let world = host.server().mock_world(world_id)?;
    world
        .entities()
        .into_iter()
        .find(|snapshot| {
            snapshot.kind.key() == kind_suffix && (snapshot.location.x - x).abs() < 0.001
        })
        .map(|snapshot| EntityId::new(snapshot.id))
}

fn run_command(
    host: &mut LiveServerHost,
    actor: &CommandActor,
    line: &str,
) -> SdkResult<(CommandResult, Vec<String>)> {
    let mut sink = VecMessageSink::new();
    let dispatcher = std::mem::take(host.commands_mut());
    let result = dispatcher.dispatch(actor, host, line, &mut sink);
    *host.commands_mut() = dispatcher;
    result.map(|outcome| (outcome, sink.messages().to_vec()))
}

fn console_cmd(host: &mut LiveServerHost, line: &str) -> SdkResult<Vec<String>> {
    let (_, messages) = run_command(host, &CommandActor::console(), line)?;
    Ok(messages)
}

fn manager_disable(mut host: LiveServerHost, mut manager: PluginManager) -> SdkResult<()> {
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    assert!(!host.services().contains::<ClearLagService>());
    Ok(())
}

#[test]
fn exported_service_checks_hotspots_and_clears_with_whitelist() -> SdkResult<()> {
    let (mut host, manager, world_id) = setup()?;
    let service = host.services().require::<ClearLagService>()?;
    service.replace_config(ClearLagConfig {
        chunk_item_threshold: 2,
        chunk_entity_threshold: 2,
        broadcast_events: false,
        ..ClearLagConfig::default()
    });

    drop_stack(&mut host, &world_id, "dirt", 0.0, 0.0)?;
    drop_stack(&mut host, &world_id, "dirt", 2.0, 0.0)?;
    drop_stack(&mut host, &world_id, "dirt", 4.0, 0.0)?;
    drop_stack(&mut host, &world_id, "nether_star", 8.0, 0.0)?;
    spawn(&mut host, &world_id, "zombie", 0.5, 0.5)?;
    spawn(&mut host, &world_id, "villager", 1.5, 0.5)?;
    let wolf = spawn(&mut host, &world_id, "wolf", 2.5, 0.5)?;

    let tamed_key = NamespacedKey::new("sunrise", "tamed")?;
    let item_key = NamespacedKey::new("sunrise", "item")?;
    let star = entity_at_x(&host, &world_id, "item", 8.0)
        .ok_or_else(|| SdkError::PluginError("nether star item missing".to_owned()))?;
    let _ = host.server_mut().with_world(&world_id, &mut |world| {
        world.with_entity(wolf, &mut |entity| {
            entity.pdc_mut().set(tamed_key.clone(), PdcValue::Int(1));
        });
        world.with_entity(star, &mut |entity| {
            entity.pdc_mut().set(
                item_key.clone(),
                PdcValue::String("minecraft:nether_star".to_owned()),
            );
        });
    });
    announce_spawn(&mut host, &world_id, wolf, "wolf", 2.5, 0.5)?;
    announce_spawn(&mut host, &world_id, star, "item", 8.0, 0.0)?;

    let snapshot = service.check(&mut host);
    assert_eq!(snapshot.total_items, 4);
    assert_eq!(snapshot.total_mobs, 3);
    assert_eq!(snapshot.protected_entities, 3);
    assert_eq!(snapshot.hotspots.len(), 1);

    let messages = console_cmd(&mut host, "/clearlag check")?;
    assert!(
        messages
            .iter()
            .any(|line| line.contains("Tracked 7 entities")),
        "{messages:?}"
    );

    let report = service.clear(&mut host, SweepTarget::Items);
    assert_eq!(report.removed_items, 3);
    assert_eq!(report.removed_mobs, 0);
    assert_eq!(report.protected_skipped, 1);
    assert_eq!(entity_ids(&host, &world_id, "item").len(), 1);

    let report = service.clear_smart(&mut host, SweepTarget::All);
    assert_eq!(report.removed_mobs, 1);
    assert_eq!(report.removed_items, 0);
    assert_eq!(report.protected_skipped, 2);
    assert_eq!(entity_ids(&host, &world_id, "zombie").len(), 0);
    assert_eq!(entity_ids(&host, &world_id, "villager").len(), 1);
    assert_eq!(entity_ids(&host, &world_id, "wolf").len(), 1);
    assert_eq!(entity_ids(&host, &world_id, "item").len(), 1);

    assert!(host.services().contains::<ClearLagService>());
    manager_disable(host, manager)?;
    Ok(())
}

#[test]
fn commands_whitelist_persist_and_reload() -> SdkResult<()> {
    let (mut host, mut manager, world_id) = setup()?;
    let player_id = PlayerId::new(1);
    host.server_mut().add_player(MockPlayer::new(
        player_id,
        "Alice",
        Location::at(world_id.clone(), 0.0, 64.0, 0.0),
    ));

    let messages = console_cmd(&mut host, "/clearlag whitelist add diamond_block")?;
    assert!(
        messages
            .iter()
            .any(|line| line.contains("Added minecraft:diamond_block")),
        "{messages:?}"
    );
    let raw = host
        .server()
        .config()
        .load_raw("sunrise-clearlag/clearlag.toml")?
        .unwrap_or_default();
    assert!(raw.contains("minecraft:diamond_block"), "{raw}");

    let messages = console_cmd(&mut host, "/lagg whitelist list")?;
    assert!(
        messages
            .iter()
            .any(|line| line.contains("minecraft:diamond_block")),
        "{messages:?}"
    );

    let messages = console_cmd(&mut host, "/clearlag whitelist remove diamond_block")?;
    assert!(
        messages
            .iter()
            .any(|line| line.contains("Removed minecraft:diamond_block")),
        "{messages:?}"
    );

    host.server_mut().config_mut().save_raw(
        "sunrise-clearlag/clearlag.toml",
        "sweep_interval_seconds = 42\nwarning_seconds = [20, 5]\nchunk_item_threshold = 7\n",
    )?;
    let messages = console_cmd(&mut host, "/clearlag reload")?;
    assert!(
        messages
            .iter()
            .any(|line| line.contains("Reloaded configuration")),
        "{messages:?}"
    );
    let service = host.services().require::<ClearLagService>()?;
    assert_eq!(service.config().sweep_interval_seconds, 42);
    assert_eq!(service.config().chunk_item_threshold, 7);

    let actor = CommandActor::player(PlayerRef::new(player_id, "Alice"), None);
    let (_, messages) = run_command(&mut host, &actor, "/clearlag status")?;
    assert!(
        messages.iter().any(|line| line.contains("interval=42s")),
        "{messages:?}"
    );

    let (result, _) = run_command(&mut host, &CommandActor::console(), "/clearlag clear nope")?;
    assert!(matches!(result, CommandResult::Usage(_)));

    let (result, _) = run_command(&mut host, &CommandActor::console(), "/clearlag reload")?;
    assert!(matches!(result, CommandResult::Ok(_)));

    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    Ok(())
}

#[test]
fn scheduler_warns_and_smart_sweeps_at_fixed_rate() -> SdkResult<()> {
    let mut host = LiveServerHost::new();
    let world_id = WorldId::new("overworld")?;
    host.server_mut()
        .add_world(MockWorld::new(world_id.clone()));
    host.server_mut().config_mut().save_raw(
        "sunrise-clearlag/clearlag.toml",
        "sweep_interval_seconds = 2\nwarning_seconds = [2]\nchunk_item_threshold = 2\nchunk_entity_threshold = 2\nwhitelist = []\n",
    )?;
    let mut manager = PluginManager::new();
    manager.register(Box::new(ClearLagPlugin::new()))?;
    manager.enable_plugin(PLUGIN_NAME, &mut host)?;

    spawn(&mut host, &world_id, "zombie", 0.2, 0.0)?;
    spawn(&mut host, &world_id, "zombie", 0.4, 0.0)?;
    spawn(&mut host, &world_id, "zombie", 40.0, 40.0)?;
    spawn(&mut host, &world_id, "cow", 80.0, 80.0)?;
    assert_eq!(entity_ids(&host, &world_id, "zombie").len(), 3);

    host.advance_folia(20);
    let broadcasts_after_warning = host
        .server()
        .broadcasts()
        .iter()
        .map(|component| component.to_plain_text())
        .collect::<Vec<_>>();
    assert!(
        broadcasts_after_warning
            .iter()
            .any(|line| line.contains("Smart cleanup in 1s")),
        "{broadcasts_after_warning:?}"
    );
    assert_eq!(entity_ids(&host, &world_id, "zombie").len(), 3);

    host.advance_folia(20);
    let all_broadcasts = host
        .server()
        .broadcasts()
        .iter()
        .map(|component| component.to_plain_text())
        .collect::<Vec<_>>();
    assert!(
        all_broadcasts
            .iter()
            .any(|line| line.contains("Removed 2 entities")),
        "{all_broadcasts:?}"
    );
    assert_eq!(entity_ids(&host, &world_id, "zombie").len(), 1);
    assert_eq!(entity_ids(&host, &world_id, "cow").len(), 1);

    let service = host.services().require::<ClearLagService>()?;
    let status = service.status();
    assert_eq!(status.sweeps_performed, 1);
    assert_eq!(status.total_removed, 2);

    let broadcast_count = host.server().broadcasts().len();
    manager.disable_plugin(PLUGIN_NAME, &mut host)?;
    host.advance_folia(80);
    assert_eq!(host.server().broadcasts().len(), broadcast_count);
    Ok(())
}

#[test]
fn spawn_death_and_chunk_unload_events_update_tracker() -> SdkResult<()> {
    let (mut host, manager, world_id) = setup()?;
    let service = host.services().require::<ClearLagService>()?;
    let zombie = spawn(&mut host, &world_id, "zombie", 2.0, 2.0)?;

    let mut spawn_event = EntitySpawnEvent {
        entity_id: zombie,
        entity_type: NamespacedKey::minecraft("zombie")?,
        location: Location::at(world_id.clone(), 2.0, 64.0, 2.0),
        loaded_from_disk: false,
        cancelled: false,
    };
    sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut spawn_event)?;
    assert_eq!(service.status().tracked_entities, 1);

    let mut death = EntityDeathEvent {
        entity_id: zombie,
        entity_type: NamespacedKey::minecraft("zombie")?,
        drops: Vec::new(),
        dropped_exp: 0,
        cancelled: false,
    };
    sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut death)?;
    assert_eq!(service.status().tracked_entities, 0);

    let other = spawn(&mut host, &world_id, "zombie", 3.0, 3.0)?;
    let mut spawn_other = EntitySpawnEvent {
        entity_id: other,
        entity_type: NamespacedKey::minecraft("zombie")?,
        location: Location::at(world_id.clone(), 3.0, 64.0, 3.0),
        loaded_from_disk: false,
        cancelled: false,
    };
    sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut spawn_other)?;
    assert_eq!(service.status().tracked_entities, 1);

    let mut unload = ChunkUnloadEvent::new(world_id.clone(), ChunkPos::new(0, 0), true);
    sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut unload)?;
    assert_eq!(service.status().tracked_entities, 0);
    manager_disable(host, manager)?;
    Ok(())
}

#[test]
fn reload_and_persist_use_scoped_config_store() -> SdkResult<()> {
    let (mut host, manager, _world_id) = setup()?;
    let stored = host
        .server()
        .config()
        .load_raw("sunrise-clearlag/clearlag.toml")?
        .unwrap_or_default();
    assert!(stored.contains("sweep_interval_seconds = 300"), "{stored}");

    let service = host.services().require::<ClearLagService>()?;
    let mut map = BTreeMap::new();
    map.insert(
        "sunrise-clearlag/clearlag.toml".to_owned(),
        "enabled = false\n".to_owned(),
    );
    let custom_store = MemoryConfigStore::with_entries(map);
    let scoped = ScopedConfigStore::new(&custom_store, PLUGIN_NAME);
    let loaded = service.reload(&scoped)?;
    assert!(!loaded.enabled);
    service.persist(&scoped)?;
    let persisted = scoped.load_raw("clearlag.toml")?.unwrap_or_default();
    assert!(persisted.contains("enabled = false"), "{persisted}");
    assert!(!service.config().enabled);

    let messages = console_cmd(&mut host, "/clearlag status")?;
    assert!(
        messages.iter().any(|line| line.contains("enabled=false")),
        "{messages:?}"
    );
    manager_disable(host, manager)?;
    Ok(())
}

#[test]
fn smart_sweep_budget_is_enforced_across_calls() -> SdkResult<()> {
    let (mut host, manager, world_id) = setup()?;
    let service = host.services().require::<ClearLagService>()?;
    service.replace_config(ClearLagConfig {
        max_removals_per_tick: 2,
        broadcast_events: false,
        ..ClearLagConfig::default()
    });
    for index in 0..5 {
        drop_stack(&mut host, &world_id, "dirt", f64::from(index), 0.0)?;
    }
    assert_eq!(entity_ids(&host, &world_id, "item").len(), 5);

    let first = service.clear(&mut host, SweepTarget::Items);
    assert_eq!(first.removed_items, 2);
    assert_eq!(first.deferred, 3);
    assert_eq!(entity_ids(&host, &world_id, "item").len(), 3);

    let second = service.clear(&mut host, SweepTarget::Items);
    assert_eq!(second.removed_items, 2);
    assert_eq!(second.deferred, 1);
    assert_eq!(entity_ids(&host, &world_id, "item").len(), 1);

    let third = service.clear(&mut host, SweepTarget::Items);
    assert_eq!(third.removed_items, 1);
    assert_eq!(third.deferred, 0);
    assert_eq!(entity_ids(&host, &world_id, "item").len(), 0);

    manager_disable(host, manager)?;
    Ok(())
}

#[test]
fn smart_sweep_decouples_item_and_mob_hotspots() -> SdkResult<()> {
    let (mut host, manager, world_id) = setup()?;
    let service = host.services().require::<ClearLagService>()?;
    service.replace_config(ClearLagConfig {
        chunk_item_threshold: 2,
        chunk_entity_threshold: 2,
        broadcast_events: false,
        ..ClearLagConfig::default()
    });

    drop_stack(&mut host, &world_id, "dirt", 0.0, 0.0)?;
    drop_stack(&mut host, &world_id, "dirt", 2.0, 0.0)?;
    spawn(&mut host, &world_id, "zombie", 0.5, 0.5)?;

    drop_stack(&mut host, &world_id, "dirt", 40.0, 40.0)?;
    spawn(&mut host, &world_id, "cow", 40.5, 40.5)?;
    spawn(&mut host, &world_id, "cow", 41.5, 40.5)?;

    let report = service.clear_smart(&mut host, SweepTarget::All);
    assert_eq!(report.removed_items, 2);
    assert_eq!(report.removed_mobs, 2);
    assert_eq!(entity_ids(&host, &world_id, "item").len(), 1);
    assert_eq!(entity_ids(&host, &world_id, "zombie").len(), 1);
    assert_eq!(entity_ids(&host, &world_id, "cow").len(), 0);

    manager_disable(host, manager)?;
    Ok(())
}

#[test]
fn modded_contraptions_are_protected_and_gregtech_wildcard_whitelists() -> SdkResult<()> {
    let (mut host, manager, world_id) = setup()?;
    let service = host.services().require::<ClearLagService>()?;
    spawn(&mut host, &world_id, "create:contraption", 0.5, 0.5)?;
    spawn(&mut host, &world_id, "create:seat", 1.5, 0.5)?;
    spawn(&mut host, &world_id, "create:train", 2.5, 0.5)?;
    spawn(&mut host, &world_id, "gregtech:monster", 3.5, 0.5)?;

    let report = service.clear(&mut host, SweepTarget::All);
    assert_eq!(report.removed_total(), 0);
    assert_eq!(
        host.server()
            .mock_world(&world_id)
            .map(|w| w.entities().len()),
        Some(4)
    );

    let messages = console_cmd(&mut host, "/clearlag whitelist add gregtech:*")?;
    assert!(
        messages
            .iter()
            .any(|line| line.contains("Added gregtech:*")),
        "{messages:?}"
    );
    service.replace_config(ClearLagConfig {
        clearable_modded_mobs: vec!["gregtech:*".to_owned()],
        whitelist: service.whitelist_list(),
        ..ClearLagConfig::default()
    });
    let report = service.clear(&mut host, SweepTarget::Mobs);
    assert_eq!(report.removed_total(), 0);
    assert_eq!(report.protected_skipped, 1);

    let messages = console_cmd(&mut host, "/clearlag whitelist remove gregtech:*")?;
    assert!(
        messages
            .iter()
            .any(|line| line.contains("Removed gregtech:*")),
        "{messages:?}"
    );
    assert!(!service.config().whitelist_contains("gregtech:monster"));
    assert!(
        service
            .config()
            .clearable_modded_contains("gregtech:monster")
    );
    let report = service.clear(&mut host, SweepTarget::Mobs);
    assert_eq!(report.removed_mobs, 1);
    let remaining = host
        .server()
        .mock_world(&world_id)
        .map(|world| world.entities().len())
        .unwrap_or_default();
    assert_eq!(remaining, 3);

    manager_disable(host, manager)?;
    Ok(())
}

#[test]
fn entity_leave_level_event_removes_tracked_entity() -> SdkResult<()> {
    let (mut host, manager, world_id) = setup()?;
    let service = host.services().require::<ClearLagService>()?;
    let zombie = spawn(&mut host, &world_id, "zombie", 2.0, 2.0)?;
    assert_eq!(service.status().tracked_entities, 1);
    let mut leave = sunrise_plugin_sdk::events::EntityLeaveLevelEvent {
        entity_id: zombie,
        world: world_id,
        cancelled: false,
    };
    sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut leave)?;
    assert_eq!(service.status().tracked_entities, 0);
    manager_disable(host, manager)?;
    Ok(())
}

#[test]
fn service_panel_and_adaptive_thresholds_reflect_host_metrics() -> SdkResult<()> {
    use sunrise_plugin_sdk::server_metrics::{
        ChunkCensus, TickStats, WorldCensus, WorldCensusEntry,
    };

    let (mut host, manager, world_id) = setup()?;
    let service = host.services().require::<ClearLagService>()?;
    service.replace_config(ClearLagConfig {
        chunk_item_threshold: 64,
        chunk_entity_threshold: 32,
        adaptive_tps_threshold: 20.0,
        adaptive_min_factor: 0.5,
        ..ClearLagConfig::default()
    });
    service.apply_host_metrics(HostMetrics {
        tick_stats: Some(TickStats::new(
            20,
            100_000_000,
            80_000_000,
            120_000_000,
            95_000_000,
            110_000_000,
            118_000_000,
        )),
        world_census: WorldCensus::new(vec![WorldCensusEntry::new(
            world_id.clone(),
            ChunkCensus::new(7, 1, 90, 2),
        )]),
    });
    spawn(&mut host, &world_id, "zombie", 0.5, 0.5)?;

    let adaptive = service.effective_thresholds();
    assert!(adaptive.triggered);
    assert_eq!(adaptive.effective.item, 32);
    assert_eq!(adaptive.effective.entity, 16);
    let panel = service.panel_descriptor();
    assert_eq!(panel.id, PLUGIN_NAME);
    assert_eq!(panel.title.to_plain_text(), "Sunrise ClearLag");
    assert!(
        panel
            .widgets
            .iter()
            .any(|widget| matches!(widget, sunrise_plugin_sdk::admin_panel::PanelWidget::Metric { label, value, .. } if label == "census_entities" && *value == 90.0))
    );
    manager_disable(host, manager)?;
    Ok(())
}

#[test]
fn pickup_event_forgets_item_entity() -> SdkResult<()> {
    let (mut host, manager, world_id) = setup()?;
    let service = host.services().require::<ClearLagService>()?;
    let item = drop_stack(&mut host, &world_id, "dirt", 0.0, 0.0)?;
    assert_eq!(service.status().tracked_entities, 1);
    let mut pickup = sunrise_plugin_sdk::events::entity::EntityPickupItemEvent {
        entity_id: EntityId::new(999),
        item_entity_id: item,
        item: ItemStack::new(MaterialId::minecraft("dirt")?, 1)?,
        remaining: 0,
        cancelled: false,
    };
    sunrise_plugin_sdk::event::dispatch_event_observe(&mut host, &mut pickup)?;
    assert_eq!(service.status().tracked_entities, 0);
    manager_disable(host, manager)?;
    Ok(())
}
