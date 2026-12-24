//! 与界面无关的部分：两个角色的流程、子进程管理、设置。界面和无界面模式共用。
//!
//! 这里不依赖 egui。

pub mod app;
pub mod builtin_server;
pub mod child;
mod controller_role;
pub mod errors;
pub mod extend;
pub mod host_ipc;
mod host_role;
pub mod input_guard;
pub mod keymap;
pub mod log_export;
pub mod mic;
pub mod moonlight;
pub mod network;
pub mod quality;
pub mod settings;
pub mod state;
pub mod sunshine;
pub mod update;
pub mod vdd;
pub mod watchdog;
pub mod winsvc;

pub use app::{Core, CoreConfig, CoreEvent, HostBackend, Mark, MarkRole, Milestone};
pub use settings::{Settings, SettingsStore};
pub use state::CoreState;
