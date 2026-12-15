//! QUIC 传输参数：拥塞控制、数据报缓冲区等。两端必须使用同一套配置。

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::{IdleTimeout, QuicTransportConfig};
use noq_proto::congestion::{Bbr3Config, Controller, ControllerFactory, CubicConfig};

/// 拥塞控制模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CcMode {
    /// 固定的超大拥塞窗口：不因丢包降速，行为最接近原生 Moonlight 的裸 UDP（默认）。
    Fixed,
    /// BBRv3：基于带宽与时延估计，对随机丢包不敏感，但有启动和 ProbeRTT 阶段。
    Bbr,
    /// Cubic：QUIC 默认算法，遇丢包会大幅降窗，不适合实时视频，仅供对比。
    Cubic,
}

impl CcMode {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Bbr => "bbr",
            Self::Cubic => "cubic",
        }
    }
}

/// 隧道传输参数。
#[derive(Debug, Clone)]
pub struct TransportOptions {
    pub cc: CcMode,
    /// QUIC 数据报发送缓冲区（字节）。满了以后直接丢弃新包并计入“缓冲满”，宁丢不排长队。
    pub dgram_send_buf: usize,
    /// 是否开启路径 MTU 探测（关闭后 `max_datagram_size` 一直停留在约 1150 字节，调试分片用）。
    pub pmtud: bool,
    /// `fixed` 模式的拥塞窗口（字节）。
    pub fixed_window: u64,
    /// 把 iroh 端点只绑定到这个地址（默认同时绑定 IPv4 和 IPv6 的所有地址）。主要供测试使用。
    pub bind: Option<std::net::SocketAddr>,
    /// 测试用（对照实验）：传文件的连接改用这种拥塞控制（`fixed` 时窗口同 `fixed_window`），而不是“让路”的算法，
    /// 用来量“文件按隧道的方式发”或“用常规的 BBR/Cubic 发”会把画面挤成什么样。正常使用必须为 `None`。
    #[doc(hidden)]
    pub xfer_cc: Option<CcMode>,
}

impl Default for TransportOptions {
    fn default() -> Self {
        Self {
            cc: CcMode::Fixed,
            // 约等于 80 Mbps、60 帧/秒时 1.6 帧的数据量（一帧约 167 KB）。
            // 只有发送被卡住（套接字背压，或 bbr/cubic 的拥塞窗口）时才会排队，
            // 排队时延上限 = 缓冲区大小 / 实际发送速率，例如 80 Mbps 时约 26 ms。
            dgram_send_buf: 256 * 1024,
            pmtud: true,
            fixed_window: 64 * 1024 * 1024,
            bind: None,
            xfer_cc: None,
        }
    }
}

impl TransportOptions {
    /// 生成 iroh 的 QUIC 传输配置（在 iroh 默认值的基础上修改，保留 iroh 打洞所需的多路径设置）。
    pub fn build(&self) -> QuicTransportConfig {
        let factory: Arc<dyn ControllerFactory + Send + Sync> = match self.cc {
            CcMode::Fixed => Arc::new(FixedWindowConfig {
                window: self.fixed_window,
            }),
            CcMode::Bbr => Arc::new(Bbr3Config::default()),
            CcMode::Cubic => Arc::new(CubicConfig::default()),
        };
        let mut b = QuicTransportConfig::builder()
            .congestion_controller_factory(factory)
            .datagram_send_buffer_size(self.dgram_send_buf)
            // Moonlight 会开若干条 TCP 连接，放宽并发流上限。
            .max_concurrent_bidi_streams(256u32.into())
            // noq 默认 30 秒才判定对方失联；对端崩溃或断网时我们希望更快发现并重连。
            // iroh 每 5 秒发一次保活，15 秒约等于连续丢 3 次保活。
            .max_idle_timeout(Some(
                IdleTimeout::try_from(Duration::from_secs(15)).expect("15 秒在合法范围内"),
            ));
        if !self.pmtud {
            b = b.mtu_discovery_config(None);
        }
        b.build()
    }
}

impl TransportOptions {
    /// 传文件连接的 QUIC 配置：与隧道相同的基础（iroh 打洞所需的多路径设置、MTU 探测），但拥塞控制换成
    /// “让路”的算法（见 [`crate::transfer::cc`]），`cap` 是它的速度上限；流的接收窗口放大到 16 MB，
    /// 远距离、高带宽的线路上也跑得满；每 5 秒发一次保活，空闲时连接不会因超时断开。
    pub(crate) fn build_xfer(&self, cap: crate::transfer::RateCap) -> QuicTransportConfig {
        let factory: Arc<dyn ControllerFactory + Send + Sync> = match self.xfer_cc {
            None => Arc::new(crate::transfer::cc::ScavengerConfig::new(cap)),
            Some(CcMode::Fixed) => Arc::new(FixedWindowConfig {
                window: self.fixed_window,
            }),
            Some(CcMode::Bbr) => Arc::new(Bbr3Config::default()),
            Some(CcMode::Cubic) => Arc::new(CubicConfig::default()),
        };
        let mut b = QuicTransportConfig::builder()
            .congestion_controller_factory(factory)
            .max_concurrent_bidi_streams(64u32.into())
            .stream_receive_window((16u32 * 1024 * 1024).into())
            .receive_window((32u32 * 1024 * 1024).into())
            .send_window(32 * 1024 * 1024)
            .keep_alive_interval(Duration::from_secs(5))
            .max_idle_timeout(Some(
                IdleTimeout::try_from(Duration::from_secs(15)).expect("15 秒在合法范围内"),
            ));
        if !self.pmtud {
            b = b.mtu_discovery_config(None);
        }
        b.build()
    }
}

/// `fixed` 模式的工厂。
#[derive(Debug, Clone)]
pub struct FixedWindowConfig {
    pub window: u64,
}

impl ControllerFactory for FixedWindowConfig {
    fn build(self: Arc<Self>, _now: Instant, _current_mtu: u16) -> Box<dyn Controller> {
        Box::new(FixedWindow {
            window: self.window,
        })
    }
}

/// 固定窗口“拥塞控制”：窗口恒定，不随丢包或 RTT 变化。
///
/// 因为窗口极大，noq 的 pacer（按 窗口/RTT 计算速率）也几乎不再限速，
/// 发送节奏完全由 Sunshine 决定——与不经隧道时的裸 UDP 相同。
/// 丢包后的流数据重传仍由 QUIC 正常处理。
#[derive(Debug, Clone)]
pub struct FixedWindow {
    window: u64,
}

impl Controller for FixedWindow {
    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        _is_persistent_congestion: bool,
        _is_ecn: bool,
        _lost_bytes: u64,
        _largest_lost_pn: u64,
    ) {
    }

    fn on_mtu_update(&mut self, _new_mtu: u16) {}

    fn window(&self) -> u64 {
        self.window
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.window
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
