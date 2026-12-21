//! vv远程 连接代理（库）。图形界面程序直接链接这个库；`vv` 命令行也建立在它之上。
//!
//! - [`Host`]：被控端（与 Sunshine 同机），注册设备码、显示配对码、只为已信任的主控端开隧道；
//! - [`Controller`]：主控端（与 Moonlight 同机），按设备码找到被控端，第一次用配对码配对，
//!   在本地监听与被控端 Sunshine 相同的端口；
//! - [`mic`]：把主控端的麦克风声音送到被控端的虚拟麦克风（不经过 Sunshine 和 Moonlight）。
//!
//! 两者都通过事件流（[`HostEvents`] / [`ControllerEvents`]）报告进展；错误是 [`Error`]，
//! `Display` 是可以直接给最终用户看的中文。公开接口里不出现 iroh 的类型，对端身份是不透明的字符串。
//!
//! 只使用 iroh 的 `presets::Minimal`：不用 n0 的公共中继，也不用其 DNS 地址发现。
//! 双方只从自建的会合服务器得知彼此地址；打洞失败时走会合服务器上的 UDP 端口对中转。
//!
//! 标为 `#[doc(hidden)]` 的模块是内部实现（测试会用到），不属于稳定接口。

pub mod clipboard;
mod control;
mod controller;
mod error;
mod events;
mod host;
pub mod mic;
#[doc(hidden)]
pub mod net;
mod netcheck;
mod pacer;
mod pairing;
mod probe;
#[doc(hidden)]
pub mod rendezvous;
#[doc(hidden)]
pub mod stats;
mod store;
pub mod transfer;
#[doc(hidden)]
pub mod transport;
#[doc(hidden)]
pub mod tunnel;

pub use clipboard::{ClipRead, ClipboardAccess, ClipboardSync};
pub use control::{EXTEND_HANDLER_TIMEOUT, ExtendMode, ExtendReply, InputBlock, KeymapReply};
pub use controller::{
    ConnectedInfo, Controller, ControllerConfig, ControllerEvent, ControllerEvents,
};
pub use error::{CAPTIVE_PORTAL_MSG, Error};
pub use events::EventStream;
pub use host::{
    ExtendHandler, ExtendRequest, Host, HostConfig, HostEvent, HostEvents, KeymapHandler,
    KeymapRequest, MicActive, PairingCodeReason, PairingLimits, PairingResumeReason,
    STREAM_ACTIVITY_WINDOW, StreamActivity, SunshinePinHandler, SunshinePinRequest, extend_handler,
    keymap_handler, sunshine_pin_handler,
};
pub use mic::{
    MicAvailability, MicBackend, MicInput, MicOutput, MicState, MicView, Playout, PlayoutReader,
};
pub use net::{PathInfo, PathKind, PathMode};
pub use netcheck::{
    DirectOutlook, NatMapping, NetworkReport, PeerNetwork, SELF_HOSTED_NOTE,
    allow_loopback_netcheck, check_network, check_network_any, pair_outlook,
};
pub use pairing::normalize_pairing_code;
pub use probe::{
    Confidence, ProbePlan, ProbeResult, ProbeStep, STEPS_LEGEND, StepMark, SustainPlan,
    SustainReport, SustainSecond,
};
pub use rendezvous::{
    PickOptions, Picked, ServerCheck, check_server, check_servers, looks_peer_hosted, pick_server,
    pick_server_with, server_list,
};
pub use stats::{LinkQuality, Snapshot, StatsReport};
pub use store::{
    HOST_IDENTITY_FILE_MAX, HOST_IDENTITY_FILES, HostIdentity, KnownHost, TrustedDevice,
    default_dir, forget_host, host_identity_is_blank, import_host_identity, known_hosts,
    read_host_identity, revoke_trusted_device, trusted_devices, validate_host_identity,
};
pub use transfer::{
    Direction, FileTransfer, TransferEvent, TransferId, TransferInfo, TransferPeer,
    TransferSettings, TransferState,
};
pub use transport::{CcMode, TransportOptions};

/// 默认设备名称：取系统的计算机名（Windows 的 `COMPUTERNAME`，其它系统的 `HOSTNAME`），取不到时为“未命名设备”。
pub fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| vv_proto::session::sanitize_name(&s))
        .unwrap_or_else(|| "未命名设备".to_string())
}

/// 一组后台任务，drop 时全部取消。
#[derive(Debug, Default)]
pub(crate) struct Tasks(Vec<tokio::task::JoinHandle<()>>);

impl Tasks {
    pub fn spawn<F>(&mut self, f: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.0.push(tokio::spawn(f));
    }
}

impl Drop for Tasks {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}
