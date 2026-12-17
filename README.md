# sunrise-clearlag

Smart entity and dropped-item cluster cleanup for heavy modded [Sunrise](https://playsunrise.net/docs/modding)
servers. Built for the Sunrise plugin SDK 8.1.2 and Folia's global region scheduler.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK and the documented behaviour of ClearLag-style cleanup tools.

## What it does

- Periodic smart sweeps driven by Folia `GlobalRegionScheduler::run_at_fixed_rate`.
- Configurable warning countdowns (default 60 s and 10 s before a sweep).
- Per-chunk item and mob cluster thresholds so only overflow "hotspot" chunks are touched by
  automatic sweeps, while manual `/clearlag clear` sweeps every loaded chunk.
- Protected whitelist: entity and item identifiers (`minecraft:nether_star`,
  `minecraft:shulker_box`, `minecraft:villager`, `minecraft:armor_stand`, etc.), named
  entities, tamed pets (`sunrise:tamed` / owner-style PDC markers) and players.
- Dropped-item material metadata is read from entity PDC keys `item`, `item_type` or `item_id`
  when the host exposes it; otherwise the entity kind `minecraft:item` is matched.
- Configuration lives in the plugin-scoped `clearlag.toml` through `ConfigStore`, loaded on
  enable/reload and saved atomically on whitelist changes and disable.
- `#![forbid(unsafe_code)]`; no filesystem calls, locks or blocking work in lifecycle loops.

## Commands

Root command `/clearlag`, alias `/lagg`, permission node `clearlag.admin` (console bypasses).

| Command | Description |
| --- | --- |
| `/clearlag` or `/clearlag status` | Show enabled state, interval, thresholds, countdown and sweep statistics. |
| `/clearlag check` | Scan loaded worlds and report tracked entity/item counts plus hotspot chunks. |
| `/clearlag clear [items\|mobs\|all]` | Manual whitelist-respecting sweep (default `all`). |
| `/clearlag whitelist add <id>` | Add an entity kind or item id to the whitelist and persist it. |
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

Values are normalized on load: the interval is at least 1 second, thresholds at least 1,
warning countdowns are sorted/deduplicated, and whitelist keys are lowercased with an implicit
`minecraft:` namespace.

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
`config`, `status`, `whitelist_add`, `whitelist_remove`, `whitelist_list`, `reload` and
`persist` for other plugins and tests.

## Tests and verification

```bash
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
sunrise-plugin check .
sunrise-plugin sim . --scenario sim.toml
sunrise-plugin bench . --ticks 5 --events-per-tick 4
sunrise-plugin pack . sunrise-clearlag.smod --release --locked
```

The unit tests cover pure config/engine logic; the integration tests boot the plugin in
`LiveServerHost`, spawn/remove real mock entities, dispatch commands, exercise whitelist
persistence, reload, permission denial and the fixed-rate scheduler.

## License

[PolyForm Shield License 1.0.0](https://polyformproject.org/licenses/shield/1.0.0/), as
declared in `Cargo.toml` and `sunrise-mod.toml`.
