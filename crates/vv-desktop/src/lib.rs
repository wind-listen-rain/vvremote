//! vv远程 桌面程序：一个程序管两头——“允许控制本机”（驱动随附的 Sunshine）和
//! “控制远程电脑”（驱动随附的 Moonlight），连接由 `vv-agent` 库负责。
//!
//! - [`core`]：两个角色的流程、子进程管理、设置（不依赖 egui）；
//! - [`platform`]：各系统的差异；
//! - `ui`：egui 界面（含截图模式）；
//! - `headless`：无界面模式（验收测试与调试用）。

pub mod core;
pub mod headless;
pub mod platform;
pub mod selftest;
pub mod ui;
