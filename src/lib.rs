#![forbid(unsafe_code)]
//! `sunrise-clearlag`: smart entity and dropped-item cluster cleanup for Sunrise servers.
//!
//! The crate is a clean-room Rust implementation with zero upstream Java code. It tracks loaded
//! entities, protects whitelisted/named/tamed entities and cleans overflow hotspot chunks on a
//! Folia fixed-rate schedule while exposing a manual command surface and an embeddable service.

pub mod config;
pub mod engine;
pub mod sdk_plugin;

use std::sync::Arc;

use sunrise_plugin_sdk::folia::FoliaTaskId;
use sunrise_plugin_sdk::plugin::PluginMeta;

pub struct ClearLagPlugin {
    meta: PluginMeta,
    service: Arc<ClearLagService>,
    sweep_task: Option<FoliaTaskId>,
}

pub use config::{CONFIG_PATH, ClearLagConfig, load_config, save_config};
pub use engine::{
    CLEARLAG_PREFIX, ChunkKey, ChunkStats, ClearLagEngine, EntityInfo, Snapshot, SweepPlan,
    SweepReport, SweepTarget,
};
pub use sdk_plugin::{
    COMMAND_ALIAS, COMMAND_NAME, ClearLagService, PERMISSION_NODE, PLUGIN_NAME, ServiceStatus,
    format_report, format_snapshot_lines, format_status_lines, plugin_meta,
};
