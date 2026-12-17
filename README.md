# sunrise-clearlag

Smart entity and dropped-item cluster cleanup for heavy modded [Sunrise](https://playsunrise.net/docs/modding)
servers. Built for the Sunrise plugin SDK 8.1.2 and Folia's global region scheduler.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK and the documented behaviour of ClearLag-style cleanup tools.

## What it does

- Periodic smart sweeps driven by Folia `GlobalRegionScheduler::run_at_fixed_rate`.
- Zero full-world scans on tick: an incremental event-driven tracker consumes
  `EntitySpawnEvent`, `EntityDeathEvent`, `EntityPickupItemEvent` and `ChunkUnloadEvent`
  events and maintains per-chunk item/mob/protection indices in memory.
- Every sweep (automatic or manual) is bounded by `max_removals_per_tick` (default 128); any
  eligible leftovers are reported as `deferred` instead of stalling the server tick.
- Configurable warning countdowns (default 60 s and 10 s before a sweep).
- Decoupled per-chunk item and mob cluster thresholds: a chunk over only the item threshold
  sweeps items only, and a chunk over only the mob threshold sweeps mobs only. Manual
  `/clearlag clear` sweeps every tracked chunk.
- Explicit mob classification: only known vanilla `minecraft:` mobs are mobs by default.
  Modded technical/contraption entities (Create contraptions, seats, trains, etc.) are never
  treated as mobs. A modded mob namespace or id must be opted in through
  `clearable_modded_mobs` (namespace wildcards such as `gregtech:*` are supported).
- Protected whitelist supporting entity/item identifiers and namespace wildcards
  (`gregtech:*`, `create:*`), plus named entities, tamed pets and players.
- Configuration lives in the plugin-scoped `clearlag.toml` through `ConfigStore`, loaded on
  enable/reload and saved atomically on whitelist changes and disable.
- `#![forbid(unsafe_code)]`; no filesystem calls, locks or blocking work in lifecycle loops.

## Honest SDK metadata caveat

Entity-kind protection and custom-name detection work natively on all hosts. Dropped-item
material protection and tamed-pet detection are best-effort and require host-provided
entity metadata: dropped-item material lookup reads entity PDC keys `item`, `item_type` or
`item_id`, and tame detection reads PDC keys `tamed`, `owner`, `trusted`, `tameable` or
`sitting`. When the host does not expose that PDC metadata, only the entity kind
`minecraft:item` is matched for drops and tame detection is unavailable. The default sweep
target is therefore the safe entity/item kinds (vanilla mobs and `minecraft:item` drops), not
arbitrary modded entities.

## Commands

Root command `/clearlag`, alias `/lagg`, permission node `clearlag.admin` (console bypasses).

| Command | Description |
| --- | --- |
| `/clearlag` or `/clearlag status` | Show enabled state, interval, thresholds, countdown and sweep statistics. |
| `/clearlag check` | Report incrementally tracked entity/item counts plus hotspot chunks. |
| `/clearlag clear [items\|mobs\|all]` | Manual whitelist-respecting sweep (default `all`). |
| `/clearlag whitelist add <id>` | Add an entity kind, item id or namespace wildcard (`modid:*`) and persist it. |
| `/clearlag whitelist remove <id>` | Remove an entry from the whitelist and persist it. |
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
hotspot_limit = 5
broadcast_events = true
max_removals_per_tick = 128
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
`max_removals_per_tick` at least 1, warning countdowns are sorted/deduplicated, and whitelist
keys plus `clearable_modded_mobs` entries are lowercased with an implicit `minecraft:`
namespace. A `modid:*` entry matches every identifier in that namespace.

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
`observe_spawn`, `observe_death`, `forget_chunk`, `config`, `status`, `whitelist_add`,
`whitelist_remove`, `whitelist_list`, `reload` and `persist` for other plugins and tests.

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
hotspots, modded entity protection and namespace wildcard whitelists; the integration tests
boot the plugin in `LiveServerHost`, spawn/remove real mock entities through events, dispatch
commands, exercise whitelist persistence, reload, permission denial and the fixed-rate scheduler.

## License

[PolyForm Shield License 1.0.0](https://polyformproject.org/licenses/shield/1.0.0/), as
declared in `Cargo.toml` and `sunrise-mod.toml`.
