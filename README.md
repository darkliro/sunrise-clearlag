# sunrise-clearlag

Smart entity and dropped-item cluster cleanup for heavy modded [Sunrise](https://playsunrise.net/docs/modding)
servers. Built for the Sunrise plugin SDK 8.2.0 and Folia's global region scheduler.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK and the documented behaviour of ClearLag-style cleanup tools.

## What it does

- Periodic smart sweeps driven by Folia `GlobalRegionScheduler::run_at_fixed_rate`.
- Zero full-world scans on tick: an incremental event-driven tracker consumes
  `EntitySpawnEvent`, `EntityDeathEvent`, `EntityLeaveLevelEvent`, `EntityPickupItemEvent` and
  `ChunkUnloadEvent` events and maintains per-chunk item/mob/protection indices in memory.
- Every sweep (automatic or manual) is bounded by `max_removals_per_tick` (default 128); any
  eligible leftovers are reported as `deferred` instead of stalling the server tick.
- Configurable warning countdowns (default 60 s and 10 s before a sweep).
- Decoupled per-chunk item and mob cluster thresholds: a chunk over only the item threshold
  sweeps items only, and a chunk over only the mob threshold sweeps mobs only. Manual
  `/clearlag clear` sweeps every tracked chunk.
- Registry-aware mob classification through SDK 8.2 `RegistryLookup` / `MobCategory`: only
  living mob categories are swept, while technical entities (contraptions, seats, trains,
  projectiles, displays, etc.) stay protected. A modded mob namespace or id can also be opted
  in through `clearable_modded_mobs` (namespace wildcards such as `gregtech:*`).
- Native SDK 8.2 protection for tamed pets (`is_tamed`), owned entities (`owner_uuid`),
  scoreboard-tagged entities (`scoreboard_tags`), and dropped items (`dropped_item` plus
  `RegistryLookup::item_tags`) whose item tags match `protected_item_tags`.
- Adaptive thresholds driven by `ServerMetricsHost`: when `tick_stats` reports average TPS
  below `adaptive_tps_threshold`, item/mob cluster thresholds are tightened towards
  `adaptive_min_factor`; `world_census` totals are surfaced in status and the admin panel.
- Protected whitelist supporting entity/item identifiers and namespace wildcards
  (`gregtech:*`, `create:*`), plus named entities, tamed/owned pets, tagged entities, protected
  item tags and players.
- Exported `ClearLagService::panel_descriptor()` builder using SDK 8.2 `PanelDescriptor` /
  `PanelWidget` admin-console types for live cleanup stats, thresholds, TPS, census and hotspots.
- Configuration lives in the plugin-scoped `clearlag.toml` through `ConfigStore`, loaded on
  enable/reload and saved atomically on whitelist changes and disable.
- `#![forbid(unsafe_code)]`; no filesystem calls, locks or blocking work in lifecycle loops.

## Host metadata fallback

Native entity methods in SDK 8.2 provide tamed/owner/scoreboard-tag/dropped-item metadata.
For older hosts that only expose PDC data, dropped-item material falls back to PDC keys
`item`, `item_type` or `item_id`, and tame detection falls back to PDC keys `tamed`, `owner`,
`trusted`, `tameable` or `sitting`.

## Commands

Root command `/clearlag`, alias `/lagg`, permission node `clearlag.admin` (console bypasses).

| Command | Description |
| --- | --- |
| `/clearlag` or `/clearlag status` | Show enabled state, interval, effective/adaptive thresholds, countdown, host TPS/census and sweep statistics. |
| `/clearlag check` | Report incrementally tracked entity/item counts plus hotspot chunks. |
| `/clearlag clear [target:choice]` | Manual whitelist-respecting sweep (`items`, `mobs` or `all`, default `all`). |
| `/clearlag whitelist add <id:string>` | Add an entity kind, item id or namespace wildcard (`modid:*`) and persist it. |
| `/clearlag whitelist remove <id:string>` | Remove an entry from the whitelist and persist it. |
| `/clearlag whitelist list` | List whitelisted identifiers. |
| `/clearlag reload` | Reload `clearlag.toml` from `ConfigStore`. |

## Configuration

`clearlag.toml` is created with defaults on first enable:

```toml
enabled = true
sweep_interval_seconds = 300
warning_seconds = [60, 10]
chunk_item_threshold = 64
chunk_entity_threshold = 32
protect_named_entities = true
protect_tamed_pets = true
protect_scoreboard_tagged = true
protected_item_tags = []
hotspot_limit = 5
broadcast_events = true
max_removals_per_tick = 128
adaptive_thresholds = true
adaptive_tps_threshold = 18.0
adaptive_min_factor = 0.5
clearable_modded_mobs = []
whitelist = [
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
]
```

Values are normalized on load: the interval is at least 1 second, thresholds and
`max_removals_per_tick` at least 1, warning countdowns are sorted/deduplicated,
`adaptive_tps_threshold` is clamped to `1.0..=20.0`, `adaptive_min_factor` to `0.1..=1.0`,
and whitelist keys, `protected_item_tags` and `clearable_modded_mobs` entries are lowercased
with an implicit `minecraft:` namespace (a leading `#` on item tags is accepted). A `modid:*`
entry matches every identifier in that namespace.

## Sunrise plugin SDK

| Item | Value |
| --- | --- |
| Plugin struct | `ClearLagPlugin` |
| Manifest name | `sunrise-clearlag` |
| API version | `ApiVersion::new(8, 0)` |
| Registered service | `Arc<ClearLagService>` |
| Host hooks | one Folia fixed-rate task, event subscriptions, `/clearlag` command |
| Soft dependencies | none |

The service is exported through `ServiceRegistry` and exposes `check`, `clear`, `clear_smart`,
`observe_spawn`, `observe_death`, `forget_chunk`, `config`, `status`, `host_metrics`,
`refresh_host_metrics`, `apply_host_metrics`, `effective_thresholds`, `panel_descriptor`,
`whitelist_add`, `whitelist_remove`, `whitelist_list`, `reload` and `persist` for other
plugins and tests.

## Tests and verification

```bash
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
sunrise-plugin check .
sunrise-plugin sim . --scenario sim.toml
sunrise-plugin bench . --ticks 5 --events-per-tick 4
sunrise-plugin pack . sunrise-clearlag.smod --release --locked
```

The unit tests cover pure config/engine logic including budgeted sweeps, decoupled item/mob
hotspots, modded entity protection, tamed/owned/scoreboard-tagged protection, dropped-item tag
filters, `MobCategory` filtering, TPS-adaptive thresholds, namespace wildcard whitelists and
the admin-console panel descriptor; the integration tests boot the plugin in `LiveServerHost`,
spawn/remove real mock entities through events (including `EntityLeaveLevelEvent`), dispatch
commands, exercise whitelist persistence, reload, permission denial, host metrics on the panel
and the fixed-rate scheduler.

## License

[PolyForm Shield License 1.0.0](https://polyformproject.org/licenses/shield/1.0.0/), as
declared in `Cargo.toml` and `sunrise-mod.toml`.
