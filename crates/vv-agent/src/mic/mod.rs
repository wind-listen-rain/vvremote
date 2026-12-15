//! 麦克风：把主控端（电脑或安卓平板）的麦克风声音经隧道送到被控电脑，放进那边的“虚拟线缆”设备，
//! 被控电脑上的别的程序（会议、语音聊天）把线缆的另一头选作麦克风。不经过 Sunshine 和 Moonlight。
//!
//! 这个模块与平台无关，不碰声卡：
//!
//! - 主控端：采集的一方把声音交给 [`MicInput`]（电脑上是 `vv-desktop` 用 cpal 采集，安卓上是 Java 的
//!   `AudioRecord` 经 JNI 交进来），这里分帧、编码，发成麦克风数据报（[`vv_proto::frame::MicPacket`]）；
//! - 被控端：收到的数据报进 [`Playout`]（抖动缓冲加解码），由应用提供的 [`MicBackend`] 打开播放设备、
//!   按设备的节奏把声音取走（电脑上是 `vv-desktop` 用 cpal 播放进虚拟线缆；测试和验收用 [`wav::WavBackend`]
//!   把声音写进 WAV 文件）。
//!
//! 声音格式固定：48 kHz 单声道 16 位，每帧 20 毫秒；Opus 语音模式约 32 kbps，开静音不发。
//! 丢包补偿不用 libopus 的（`unsafe-libopus` 0.2 的那一步会输出满幅直流），由 [`playout`] 自己做：倒放上一帧并淡出。
//! 声音内容不写日志，日志里只有开关、设备名、帧数和丢包统计。

pub mod codec;
pub mod device;
pub mod jitter;
pub mod pcm;
pub mod playout;
pub mod tone;
pub(crate) mod uplink;
pub mod wav;

pub use playout::{Playout, PlayoutReader, PlayoutStats};
pub use uplink::{MicInput, UplinkStats};

use vv_proto::session::mic_state;

/// 采样率。
pub const SAMPLE_RATE: u32 = 48_000;
/// 每帧的采样数（20 毫秒）。
pub const FRAME_SAMPLES: usize = 960;
/// 每帧多长。
pub const FRAME: std::time::Duration = std::time::Duration::from_millis(20);
/// Opus 码率（比特每秒）。
pub const BITRATE_BPS: i32 = 32_000;

/// 被控端的麦克风对某台主控端来说现在怎样（线上的写法见 [`vv_proto::session::mic_state`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicState {
    /// 可以用（或者已经在为这台主控端播放）；`device` 是被控端用的虚拟麦克风设备名。
    Ready { device: String },
    /// 被控端没有虚拟麦克风设备，或者打不开。
    NoDevice,
    /// 另一台主控端正在用。
    Busy,
    /// 被控端关掉了“允许对方使用麦克风”。
    Off,
    /// 对方说了本版本不认识的状态（对方版本更新），按“现在不能用”处理。
    Unknown(String),
}

impl MicState {
    /// 线上的写法：（`state`，`device`）。
    pub fn wire(&self) -> (String, Option<String>) {
        match self {
            Self::Ready { device } => (mic_state::READY.into(), Some(device.clone())),
            Self::NoDevice => (mic_state::NO_DEVICE.into(), None),
            Self::Busy => (mic_state::BUSY.into(), None),
            Self::Off => (mic_state::OFF.into(), None),
            Self::Unknown(s) => (s.clone(), None),
        }
    }

    /// 读线上的写法。设备名去掉控制字符、最多 128 个字。
    pub fn from_wire(state: &str, device: Option<&str>) -> Self {
        match state {
            mic_state::READY => Self::Ready {
                device: device
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(128)
                    .collect(),
            },
            mic_state::NO_DEVICE => Self::NoDevice,
            mic_state::BUSY => Self::Busy,
            mic_state::OFF => Self::Off,
            other => Self::Unknown(other.chars().take(32).collect()),
        }
    }

    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    /// 稳定的英文代码（安卓的 JSON 事件、日志用），与线上的写法相同；不认识的一律 `unknown`。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Ready { .. } => mic_state::READY,
            Self::NoDevice => mic_state::NO_DEVICE,
            Self::Busy => mic_state::BUSY,
            Self::Off => mic_state::OFF,
            Self::Unknown(_) => "unknown",
        }
    }

    /// 主控端界面上的一句话（为什么不能用，或者能用）。
    pub fn controller_text(&self) -> String {
        match self {
            Self::Ready { device } if device.is_empty() => "对方电脑可以接收你的麦克风声音。".into(),
            Self::Ready { device } => format!("对方电脑会把你的声音放进「{device}」。"),
            Self::NoDevice => "对方电脑还没有虚拟麦克风设备，用不了麦克风。请在对方电脑上安装 VB-CABLE（Windows）或 BlackHole 2ch（Mac），详见对方电脑上 vv远程 里的说明。".into(),
            Self::Busy => "另一台设备正在用对方电脑的麦克风，等它关掉之后再试。".into(),
            Self::Off => "对方电脑在设置里关掉了“允许对方使用麦克风”。".into(),
            Self::Unknown(_) => "对方电脑现在用不了麦克风（原因不明，对方的 vv远程 可能比这边新）。".into(),
        }
    }
}

/// 被控端的虚拟麦克风设备现在能不能用（由 [`MicBackend::availability`] 给出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicAvailability {
    /// 找到了，设备名。
    Ready(String),
    /// 没有虚拟麦克风设备。
    NoDevice,
    /// 设置里关掉了“允许对方使用麦克风”。
    Off,
}

/// 被控端打开的播放设备。drop 时关闭设备、停止播放（必须很快返回）。
pub trait MicOutput: Send {
    /// 实际打开的设备名。
    fn device(&self) -> String;
}

/// 被控端怎样把收到的声音放出去（由应用提供：电脑版用 cpal 放进虚拟线缆；测试用 WAV 文件）。
///
/// 两个方法都可能稍慢（要列设备、打开声卡），连接库在阻塞线程里调用它们。
pub trait MicBackend: Send + Sync + std::fmt::Debug {
    /// 现在能不能用（每次需要时都会调用，例如对方要开麦克风、应用说设置或设备变了）。
    fn availability(&self) -> MicAvailability;

    /// 打开设备，按设备的节奏从 `playout` 取声音（[`Playout::reader`] 或 [`Playout::pull_frame`]）。
    /// 返回的句柄 drop 时关闭设备。
    fn open(&self, playout: Playout) -> Result<Box<dyn MicOutput>, String>;
}

/// 主控端看到的麦克风情况（[`crate::ControllerEvent::Mic`]）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MicView {
    /// 对方支持麦克风（新版本，而且本机也声明了麦克风功能）。没连上时为 `false`。
    pub supported: bool,
    /// 本机的麦克风开关（用户要开着）。对方说不能用时会自动关掉。
    pub on: bool,
    /// 对方最近说的状态（还没说时为 `None`）。
    pub host: Option<MicState>,
    /// 现在交进来的声音会发出去（开着、连着、对方说可以用）。
    pub sending: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_state_wire_roundtrip() {
        for s in [
            MicState::Ready {
                device: "CABLE Input (VB-Audio Virtual Cable)".into(),
            },
            MicState::NoDevice,
            MicState::Busy,
            MicState::Off,
        ] {
            let (st, dev) = s.wire();
            assert_eq!(MicState::from_wire(&st, dev.as_deref()), s);
            assert!(!s.controller_text().is_empty());
        }
        let u = MicState::from_wire("broken_cable", None);
        assert_eq!(u, MicState::Unknown("broken_cable".into()));
        assert_eq!(u.code(), "unknown");
        assert!(!u.is_ready());
        // 设备名里的控制字符去掉，太长的截断。
        let r = MicState::from_wire("ready", Some(&format!("a\u{7}b{}", "长".repeat(300))));
        let MicState::Ready { device } = r else {
            panic!()
        };
        assert!(device.starts_with("ab"));
        assert_eq!(device.chars().count(), 128);
        assert!(
            MicState::Ready {
                device: String::new()
            }
            .controller_text()
            .contains("可以接收")
        );
    }
}
