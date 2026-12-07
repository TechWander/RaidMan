mod backend;
mod cli;
mod discovery;
mod error;
mod health;
pub mod help;
mod identity;
mod md_ioctl;
mod model;
mod native;
mod operations;
mod sha1;
mod superblock;

pub use backend::{
    BackendKind, CommandOutput, CommandRequest, RaidBackend, SimulationBackend, SimulationState,
    SystemBackend,
};
pub use cli::{init_program_name, set_program_name, MdCommand, Mode};
pub use error::{hint_for_text, RaidError, Result};
pub use health::{collect_disk_health, evaluate_disk_health, find_smartctl};
pub use identity::SlotResolver;
pub use model::*;
pub use native::{execute as execute_native, maybe_run_reshape_monitor};
pub use operations::{analyze_array, PartitionService, RaidService, SyncSpeedTrend};
