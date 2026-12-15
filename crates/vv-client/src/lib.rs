//! vv远程：与平台无关的主控端逻辑，桌面版（vv-desktop）和安卓版（vv-android）共用。
//!
//! - [`quality`]：按线路测速结果选画质、串流期间判断线路好坏（纯计算，原样从 vv-desktop 搬来）；
//! - [`stream`]：画质相关的设置类型（分辨率、帧率、码率模式、串流结果的记录）和服务器地址的规范化；
//! - [`mobile`]：移动端的“主控端会话”[`MobileSession`]，把 [`vv_agent::Controller`] 编排成
//!   “命令进、事件出”的样子，事件和命令都能序列化成 JSON，便于包一层很薄的 JNI；
//! - [`logging`]：把日志写到数据目录下的文件（带大小上限和轮转）；
//! - [`servers`]：服务器的候选地址怎么刷新、连接码怎么生成和解析（桌面版和安卓版共用的规则）。
//! - [`update`]：新版本提醒（版本清单的解析、版本号比较、要不要提醒），清单地址和下载页的常量。
//!
//! 这里不依赖任何界面库或桌面平台的东西。

pub mod logging;
pub mod mobile;
pub mod quality;
pub mod servers;
pub mod stream;
pub mod update;

mod history;

pub use mobile::{
    Command, Event, EventCallback, LineLevelName, LinkStats, MobileConfig, MobileSession,
    PaceStatus, PathLabel, ProbeSummary, QualityInfo, QualityPrefs, Stage, TunnelInfo,
};
