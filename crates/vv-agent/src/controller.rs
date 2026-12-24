//! 主控端（与 Moonlight 同机）。
//!
//! 按设备码找到被控端；第一次用配对码做 SPAKE2 配对并记住被控端身份，之后只认这个身份；
//! 在本地监听与被控端 Sunshine 相同的端口，把流量经隧道转过去。断线后自动重连。
//! 配置了 [`ControllerConfig::mic`] 时还能把本机麦克风的声音送过去（见 [`crate::mic`]）。

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::{Connection, ConnectionError};
use iroh::{Endpoint, EndpointAddr, EndpointId, TransportAddr};
use n0_future::boxed::BoxFuture;
use n0_future::{FuturesUnordered, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use vv_proto::api::LookupRequest;
use vv_proto::ports;
use vv_proto::session::{STREAM_CONTROL, STREAM_PAIR, close};

use crate::clipboard::ClipboardSync;
use crate::control::{
    ChannelEnd, ChannelOptions, ControlHandle, ExtendMode, ExtendReply, InputBlock, KeymapReply,
    LINK_REPORT_INTERVAL, LinkCtx, MicStateFn, TransferHook, hello_as_controller, my_features,
    spawn_channel,
};
use crate::error::Error;
use crate::events::{EventSink, EventStream, channel};
use crate::mic::uplink::{MicSink, MicUplink};
use crate::mic::{MicInput, MicState, MicView, UplinkStats};
use crate::net::{
    EndpointOptions, PathInfo, PathKind, PathMode, RelayAddrs, build_endpoint, is_relayed,
    path_info, watch_relayed, watch_selected_path,
};
use crate::netcheck::{self, DirectOutlook, NetworkReport, PeerNetwork, describe_candidates};
use crate::pairing::{normalize_pairing_code, run_controller};
use crate::probe::{
    self, ProbePlan, ProbeResult, ProbeSlot, SustainPlan, SustainReport, SustainSecond,
};
use crate::rendezvous::{
    Client, Reflector, pick_server, reflect_changed, server_list, wait_for_addrs, worth_repicking,
};
use crate::stats::{
    LinkCounters, LinkQuality, PaceView, Snapshot, Stats, StatsReport, StatsReporter, inc,
};
use crate::store::{self, CONTROLLER_KEY_FILE, KNOWN_HOSTS_FILE, KnownHosts};
use crate::transfer::{FileTransfer, RateCap};
use crate::transport::TransportOptions;
use crate::tunnel::{
    DatagramSender, LocalUdpChannel, bind_udp, controller_datagram_loop, open_tcp,
    send_datagram_now, splice,
};
use crate::{Tasks, default_device_name};

/// 等待连上被控端的时间上限。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// 开始连接后过了这些时间还没连上，就重新查询一次（重发打洞请求）。
///
/// 被控端要领到打洞请求、反向拨号之后，中转才锁定它那一侧的地址，NAT 后面的被控端也才放行主控端的包。
/// 打洞请求丢了（例如被控端恰好在重启，旧版服务器在它重新注册时把排队的请求清掉了），或者查到的是
/// 被控端重启前的旧地址，以前只能等满 [`CONNECT_TIMEOUT`] 报错；重新查询能拿到被控端的新地址，
/// 并再发一次打洞请求。正常情况下连接在 1 秒内建立，用不上它。每次重新查询会多占一个打洞请求的名额
/// （服务器按设备码限流）和一对中转端口（空闲 30 秒后归还）。
const RESEND_AFTER: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(10)];

/// 会话结束后，发“已断开”之前最多等端点关闭多久。
const CLOSE_WAIT: Duration = Duration::from_millis(300);

/// 重连时两次尝试之间最多隔多久。
const RETRY_MAX: Duration = Duration::from_secs(15);

/// 同上，但服务器说“找不到这台电脑”或“尝试太多”时。
///
/// 服务器限制每个出口 IP 10 分钟内最多 20 次“找不到”，超过后一律拒绝，对方开机上线了也查不到，还连累同一个出口的
/// 别人。按 1、2、4、8、16、32、45、45…… 秒的间隔，任意 10 分钟内最多 18 次（35 秒封顶时前面几次密集的加起来
/// 会到 22 次）。代价是对方恢复后最多多等 45 秒。
const RETRY_MAX_NOT_FOUND: Duration = Duration::from_secs(45);

/// 这次失败后等多久再试；`next` 是下一次的基准间隔（连上后重置为 1 秒）。
fn retry_delay(next: &mut Duration, e: &Error) -> Duration {
    let cap = match e {
        Error::DeviceNotFound | Error::RateLimited => RETRY_MAX_NOT_FOUND,
        _ => RETRY_MAX,
    };
    let d = (*next).min(cap);
    *next = (*next * 2).min(RETRY_MAX_NOT_FOUND);
    d
}

/// 主控端配置。
#[derive(Debug, Clone)]
pub struct ControllerConfig {
    /// 会合服务器地址，例如 `http://1.2.3.4:7843`。
    pub server: String,
    /// 同一台服务器的一组候选地址（按优先顺序）；非空时取代 `server`，连接时自动选一个通的，
    /// 断线重连时连不上服务器会重新选。见 [`crate::rendezvous::pick_server`]。
    pub server_candidates: Vec<String>,
    /// 会合服务器的访问密钥（服务器设置了才需要）。
    pub access_key: Option<String>,
    /// 本机名称（配对时告诉对方）。
    pub device_name: String,
    /// 数据目录（主控端密钥、已配对的被控端），默认 `~/.vv`。
    pub data_dir: PathBuf,
    /// 本地监听地址。每个会话可以不同（Windows 上可用 127.0.0.2、127.0.0.3……，每台被控端一个）。
    pub listen_ip: IpAddr,
    /// 本地监听的基准端口；`None` 表示与被控端相同（正常使用必须相同，测试时可以不同）。
    pub local_base: Option<u16>,
    /// 路径策略（测试用）。
    pub path_mode: PathMode,
    pub transport: TransportOptions,
    /// 自建 iroh 中继地址（走 TCP，不推荐）；`None` 不用。
    pub iroh_relay_url: Option<String>,
    /// 统计事件间隔；`None` 不发。
    pub stats_interval: Option<Duration>,
    /// 剪贴板文字同步（见 [`crate::clipboard`]）；`None` 不同步，也不向被控端声明这个功能。
    pub clipboard: Option<ClipboardSync>,
    /// 文件互传（见 [`crate::transfer`]）；`None` 不互传，也不向被控端声明这个功能。
    pub transfer: Option<FileTransfer>,
    /// 能把本机麦克风的声音发给被控端（见 [`Controller::mic_input`]、[`Controller::set_mic`]）；
    /// `false` 时不向被控端声明这个功能。
    pub mic: bool,
}

impl ControllerConfig {
    /// 实际要试的服务器地址（见 [`Self::server_candidates`]）。
    pub fn servers(&self) -> Vec<String> {
        server_list(&self.server, &self.server_candidates)
    }

    /// 默认参数（数据目录 `~/.vv`，本地监听 127.0.0.1）。
    pub fn new(server: impl Into<String>) -> Self {
        Self {
            server: server.into(),
            server_candidates: Vec::new(),
            access_key: None,
            device_name: default_device_name(),
            data_dir: store::default_dir(),
            listen_ip: IpAddr::from([127, 0, 0, 1]),
            local_base: None,
            path_mode: PathMode::Auto,
            transport: TransportOptions::default(),
            iroh_relay_url: None,
            stats_interval: Some(Duration::from_secs(5)),
            clipboard: None,
            transfer: None,
            mic: false,
        }
    }
}

/// 连上被控端时的信息。
#[derive(Debug, Clone)]
pub struct ConnectedInfo {
    /// 被控端名称。
    pub host_name: String,
    /// 被控端身份（不透明字符串）。
    pub host_peer_id: String,
    /// 当前路径。
    pub path: Option<PathInfo>,
    /// 本地监听地址（Moonlight 里添加这个地址）。
    pub listen_ip: IpAddr,
    /// 本地监听的基准端口。
    pub local_base: u16,
    /// 被控端 Sunshine 的基准端口。
    pub host_base: u16,
    /// 是否是断线后的重连。
    pub reconnect: bool,
    /// 被控端支持线路测速（[`Controller::probe_link`]）；旧版本的被控端不支持。
    pub probe_supported: bool,
    /// 被控端会报告发送计数，统计里有送达率（[`StatsReport::link`]）；旧版本的被控端没有。
    pub link_report_supported: bool,
    /// 被控端支持持续发送测试（[`Controller::sustain_test`]）。
    pub sustain_supported: bool,
    /// 被控端支持平滑发送画面数据（[`Controller::set_pace`]）和按帧突发的持续发送测试。
    pub pace_supported: bool,
    /// 被控端支持键位方案（[`Controller::set_keymap`]）。
    pub keymap_supported: bool,
    /// 被控端支持剪贴板文字互通（它那边的开关另说）。
    pub clipboard_supported: bool,
    /// 被控端支持文件互传（它那边是否接收另说，见 [`FileTransfer::peers`]）。
    pub file_transfer_supported: bool,
    /// 被控端支持麦克风（它那边有没有设备另说，见 [`ControllerEvent::Mic`]）。本机没开麦克风功能时也是 `false`。
    pub mic_supported: bool,
    /// 被控端能处理副屏请求（[`Controller::extend_start`]；它那边有没有装驱动另说）。
    pub extend_supported: bool,
}

impl ConnectedInfo {
    /// 被控端端口对应的本地监听地址。
    pub fn local_addr(&self, host_port: u16) -> Option<SocketAddr> {
        ports::remap(host_port, self.host_base, self.local_base)
            .map(|p| SocketAddr::new(self.listen_ip, p))
    }

    /// Moonlight 里应添加的地址，总是带端口号。
    ///
    /// 不能省略端口：Moonlight 按“地址（不看端口）”认已经记住的电脑。被控端的基准端口换过之后
    /// （例如上次 47989 被别的程序占用而改用 48089，这次又空出来了），只给 IP 的话 Moonlight 会
    /// 认作原来那台并一直去连旧端口，`list` 永远等不到它上线。带上端口它才会按新地址重新添加，
    /// 再凭 uuid 合并到原来的记录里。2026-12-02 在真实连接里遇到过。
    pub fn moonlight_address(&self) -> String {
        SocketAddr::new(self.listen_ip, self.local_base).to_string()
    }
}

/// 主控端事件。
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ControllerEvent {
    /// 隧道已建立（首次或重连），本地端口可用。
    Connected(ConnectedInfo),
    /// 配对成功，已记住被控端身份。
    Paired { host_name: String },
    /// 需要配对码（随后会收到 `Disconnected`）。
    PairingCodeRequired,
    /// 配对失败（随后会收到 `Disconnected`）。
    PairingFailed { attempts_left: u32 },
    /// 路径变了。
    PathChanged(PathInfo),
    /// 定期统计（装箱：统计报告比其它事件大得多）。
    Stats(Box<StatsReport>),
    /// 本机网络情况（NAT 类型、有没有 IPv6）判断出来了或变了。界面可以用 [`NetworkReport::summary`]
    /// 显示一句话；连上之后更准确的说法见 [`Controller::direct_outlook`]。
    NetworkReport(NetworkReport),
    /// 被控端告诉了本机它的网络情况（旧版本的被控端不发）。
    PeerNetwork(PeerNetwork),
    /// 被控端的键盘鼠标被系统拦住了（`Some`），或恢复了（`None`）。旧版本的被控端不发；
    /// 连接断开、重连时如果之前是受阻的，会先发一个 `None`。
    HostInput(Option<InputBlock>),
    /// 麦克风的情况变了（本机开关、对方说能不能用、连上或断开）。见 [`MicView`]。
    Mic(MicView),
    /// 连接断了，正在重连。
    Reconnecting { reason: String },
    /// 会话结束（不再重连）。这是最后一个事件。
    Disconnected { error: Error },
    /// 选定了（或换了）服务器地址；`addresses` 是服务器告诉的它自己的候选地址（旧版服务器没有，为空）。
    /// 应用可以用它刷新保存的候选地址。
    Server { url: String, addresses: Vec<String> },
    /// 不影响运行的问题。
    Warning(String),
}

/// 主控端事件流。
pub type ControllerEvents = EventStream<ControllerEvent>;

impl EventStream<ControllerEvent> {
    /// 一直读事件，直到连上（返回连接信息）或会话结束（返回原因）。其它事件被丢弃。
    pub async fn wait_connected(&mut self) -> Result<ConnectedInfo, Error> {
        loop {
            match self.recv().await {
                Some(ControllerEvent::Connected(info)) => return Ok(info),
                Some(ControllerEvent::Disconnected { error }) => return Err(error),
                Some(_) => continue,
                None => return Err(Error::Shutdown),
            }
        }
    }
}

struct Shared {
    cfg: ControllerConfig,
    events: EventSink<ControllerEvent>,
    stats: Arc<Stats>,
    relays: RelayAddrs,
    control: Mutex<Option<ControlHandle>>,
    current: Mutex<Option<Connection>>,
    endpoint: Mutex<Option<Endpoint>>,
    info: Mutex<Option<ConnectedInfo>>,
    probe: Arc<ProbeSlot>,
    /// 请被控端使用的平滑发送速率（kbps，0 为不平滑）；隧道重连后自动重新下发。
    pace_kbps: AtomicU32,
    /// 本机网络情况。
    net: Mutex<Option<NetworkReport>>,
    /// 被控端的网络情况。
    peer_net: Mutex<Option<PeerNetwork>>,
    /// 被控端的键盘鼠标是否被系统拦住（被控端说的）。
    host_input: Mutex<Option<InputBlock>>,
    /// 麦克风的发送。
    mic: Arc<MicUplink>,
    /// 用户要开着麦克风（断线重连后自动再请对方打开）。
    mic_on: AtomicBool,
    /// 对方支持麦克风（当前连接）。
    mic_supported: AtomicBool,
    /// 对方最近说的麦克风状态（当前连接）。
    mic_host: Mutex<Option<MicState>>,
}

/// 一个主控端会话。drop 时停止（不发告别）；正常退出请调用 [`Controller::shutdown`]。
pub struct Controller {
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for Controller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Controller")
            .field("listen_ip", &self.shared.cfg.listen_ip)
            .finish()
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Controller {
    /// 开始连接 `device_code` 对应的被控端。立即返回；进展通过事件告知
    /// （可以用 [`ControllerEvents::wait_connected`] 等待连上）。
    ///
    /// 第一次连接某台被控端时需要 `pairing_code`（对方屏幕上的 6 位配对码）；
    /// 已配对过的不需要。给了配对码时总会重新配对一次。必须在 tokio 运行时里调用。
    pub fn start(
        cfg: ControllerConfig,
        device_code: &str,
        pairing_code: Option<&str>,
    ) -> (Controller, ControllerEvents) {
        let (events, stream) = channel();
        let shared = Arc::new(Shared {
            cfg,
            events,
            stats: Arc::new(Stats::default()),
            relays: RelayAddrs::default(),
            control: Mutex::new(None),
            current: Mutex::new(None),
            endpoint: Mutex::new(None),
            info: Mutex::new(None),
            probe: Arc::default(),
            pace_kbps: AtomicU32::new(0),
            net: Mutex::new(None),
            peer_net: Mutex::new(None),
            host_input: Mutex::new(None),
            mic: Arc::default(),
            mic_on: AtomicBool::new(false),
            mic_supported: AtomicBool::new(false),
            mic_host: Mutex::new(None),
        });
        let code = vv_proto::normalize_code(device_code);
        let pairing = pairing_code.map(normalize_pairing_code);
        let sh = shared.clone();
        let task = tokio::spawn(async move {
            let mut tasks = Tasks::default();
            let r = match (code, pairing) {
                (None, _) => Err(Error::InvalidDeviceCode),
                (_, Some(None)) => Err(Error::InvalidPairingCode),
                (Some(code), p) => session(&sh, &code, p.flatten(), &mut tasks).await,
            };
            let err = match r {
                Ok(never) => match never {},
                Err(e) => e,
            };
            *sh.control.lock().expect("锁中毒") = None;
            match &err {
                Error::PairingCodeRequired => sh.events.emit(ControllerEvent::PairingCodeRequired),
                Error::PairingFailed { attempts_left } => {
                    sh.events.emit(ControllerEvent::PairingFailed {
                        attempts_left: *attempts_left,
                    })
                }
                _ => {}
            }
            drop(tasks);
            mic_session_ended(&sh);
            let ep = sh.endpoint.lock().expect("锁中毒").take();
            if let Some(ep) = ep {
                // 关端点要等各条连接（包括到服务器的地址反射）的关闭都得到确认，确认丢了就要等满约 3 秒。
                // 关闭的包一开始就发出去了，剩下的放到后台等，不耽误告诉应用“已断开”。
                let closing = tokio::spawn(async move { ep.close().await });
                let _ = tokio::time::timeout(CLOSE_WAIT, closing).await;
            }
            sh.events.emit(ControllerEvent::Disconnected { error: err });
        });
        (Controller { shared, task }, stream)
    }

    /// 请求被控端把 Sunshine PIN 交给 Sunshine（用于 `moonlight pair --pin`）。
    pub async fn submit_sunshine_pin(&self, pin: &str, client_name: &str) -> Result<(), Error> {
        let h = self.shared.control.lock().expect("锁中毒").clone();
        match h {
            Some(h) => h.submit_pin(pin, client_name).await,
            None => Err(Error::NotConnected),
        }
    }

    /// 最近一次连上时的信息（断开期间仍返回上一次的）。
    pub fn connected_info(&self) -> Option<ConnectedInfo> {
        self.shared.info.lock().expect("锁中毒").clone()
    }

    /// 当前是否连着。
    pub fn is_connected(&self) -> bool {
        self.shared
            .current
            .lock()
            .expect("锁中毒")
            .as_ref()
            .is_some_and(|c| c.close_reason().is_none())
    }

    /// 计数器快照。
    pub fn stats(&self) -> Snapshot {
        self.shared.stats.snapshot()
    }

    /// 最近几秒两个方向的送达率（被控端支持发送计数报告时才有）。`incoming` 是画面方向。
    pub fn link_quality(&self) -> Option<LinkQuality> {
        if self.is_connected() {
            self.shared.stats.link_quality()
        } else {
            None
        }
    }

    /// 测一下“被控端 → 主控端”（画面方向）实际能跑多少，见 [`crate::probe`] 的说明。
    ///
    /// `ceiling_kbps` 是这次最高测到多少（一般是用户允许的最高码率再留些余量）。约 1～2 秒。
    /// 被控端版本较旧时立即返回 [`Error::ProbeUnsupported`]；声明支持却不回应时约 2 秒后返回 [`Error::ProbeFailed`]。
    /// 测速期间隧道照常转发；但最好在开始串流之前测，否则画面数据和测速包会互相挤占。
    pub async fn probe_link(&self, ceiling_kbps: u32) -> Result<ProbeResult, Error> {
        let h = self.shared.control.lock().expect("锁中毒").clone();
        let conn = self.shared.current.lock().expect("锁中毒").clone();
        let (Some(h), Some(conn)) = (h, conn) else {
            return Err(Error::NotConnected);
        };
        let plan = ProbePlan::for_ceiling(ceiling_kbps);
        let relays = self.shared.relays.clone();
        probe::measure(&h, &self.shared.probe, &plan, || path_info(&conn, &relays)).await
    }

    /// 诊断用：按调用方给的计划测一次（例如“突发一档、空闲几档”的形状），只看各档的丢包，估计值没有意义。
    pub async fn probe_with_plan(&self, plan: &ProbePlan) -> Result<ProbeResult, Error> {
        let h = self.shared.control.lock().expect("锁中毒").clone();
        let conn = self.shared.current.lock().expect("锁中毒").clone();
        let (Some(h), Some(conn)) = (h, conn) else {
            return Err(Error::NotConnected);
        };
        let relays = self.shared.relays.clone();
        probe::measure(&h, &self.shared.probe, plan, || path_info(&conn, &relays)).await
    }

    /// 请被控端按 `kbps` 的速率平滑发送画面数据（0 关闭），见 [`crate::pacer`]。一般取画面码率的 1.5 倍，
    /// 在启动 Moonlight 之前、定好码率之后调用；改码率后再调用。隧道断线重连后会自动重新下发。
    ///
    /// 被控端版本较旧时返回 [`Error::PaceUnsupported`]（画面照常，只是不平滑）；没连着时返回
    /// [`Error::NotConnected`]（速率记下了，连上后下发）。
    pub fn set_pace(&self, kbps: u32) -> Result<(), Error> {
        let kbps = kbps.min(vv_proto::session::PACE_MAX_KBPS);
        let h = self.shared.control.lock().expect("锁中毒").clone();
        let Some(h) = h else {
            self.shared.pace_kbps.store(kbps, Ordering::Relaxed);
            return Err(Error::NotConnected);
        };
        // 对方不支持时不记下（[`Controller::pace_kbps`] 仍为原值）。
        h.pace_set(kbps)?;
        self.shared.pace_kbps.store(kbps, Ordering::Relaxed);
        self.shared
            .stats
            .pace_kbps
            .store(kbps as u64, Ordering::Relaxed);
        Ok(())
    }

    /// 请被控端使用键位方案 `scheme`（见 [`vv_proto::session::keymap`]），最多等 `wait`。
    ///
    /// 被控端换方案时可能要重启画面服务（Windows 上可能要十几秒到半分钟），所以 `wait` 要给足。
    /// 应在启动 Moonlight 之前调用。被控端版本较旧时立即返回 [`Error::KeymapUnsupported`]（不发任何消息）；
    /// 没连着时返回 [`Error::NotConnected`]；等不到回复时返回 [`Error::Timeout`]。
    pub async fn set_keymap(&self, scheme: &str, wait: Duration) -> Result<KeymapReply, Error> {
        let h = self.shared.control.lock().expect("锁中毒").clone();
        match h {
            Some(h) => h.keymap_set(scheme, wait).await,
            None => Err(Error::NotConnected),
        }
    }

    /// 请被控端当副屏：建一块 `mode` 的虚拟屏并让画面服务采集它，最多等 `wait`。
    ///
    /// 被控端要重启画面服务（Windows 上可能要十几秒），`wait` 要给足；应在启动 Moonlight 之前调用。
    /// 被控端版本较旧时立即返回 [`Error::ExtendUnsupported`]；没连着时返回 [`Error::NotConnected`]；
    /// 等不到回复时返回 [`Error::Timeout`]。回复里 `state` 不是 `ready` 时，被控端已恢复原样、普通控制不受影响。
    /// **连接断开时被控端会自动结束副屏**，重连之后要重新请求。
    pub async fn extend_start(
        &self,
        mode: ExtendMode,
        wait: Duration,
    ) -> Result<ExtendReply, Error> {
        let h = self.shared.control.lock().expect("锁中毒").clone();
        match h {
            Some(h) => h.extend_start(mode, wait).await,
            None => Err(Error::NotConnected),
        }
    }

    /// 告诉被控端不再当副屏（不等待；没连着或对方不支持时什么也不做）。
    pub fn extend_stop(&self) {
        let h = self.shared.control.lock().expect("锁中毒").clone();
        if let Some(h) = h {
            h.extend_stop();
        }
    }

    /// 请被控端使用的平滑发送速率（kbps，0 为不平滑）。
    pub fn pace_kbps(&self) -> u32 {
        self.shared.pace_kbps.load(Ordering::Relaxed)
    }

    /// 本机网络情况（NAT 类型、有没有 IPv6）。会话开始后约一两秒内判断出来，之前为 `None`。
    pub fn network_report(&self) -> Option<NetworkReport> {
        self.shared.net.lock().expect("锁中毒").clone()
    }

    /// 被控端的网络情况（连上新版本的被控端后才有）。
    pub fn peer_network(&self) -> Option<PeerNetwork> {
        *self.shared.peer_net.lock().expect("锁中毒")
    }

    /// 直连的前景和一句给用户看的话：知道双方情况时按双方判断，否则只按本机判断；本机也还不知道时为 `None`。
    ///
    /// 例如“双方都是对称型 NAT，基本打不通，会走中转”。只是预估，实际走哪条路看 [`Controller::current_path`]。
    pub fn direct_outlook(&self) -> Option<(DirectOutlook, String)> {
        let local = self.network_report()?;
        Some(match self.peer_network() {
            Some(p) => netcheck::pair_outlook(&local, &p),
            None => (local.outlook(), local.summary()),
        })
    }

    /// 被控端的键盘鼠标现在是否被系统拦住（被控端说的；旧版本的被控端不说，总是 `None`）。
    pub fn host_input_block(&self) -> Option<InputBlock> {
        *self.shared.host_input.lock().expect("锁中毒")
    }

    /// 交本机麦克风声音的入口（给采集的一方；可以克隆、在任何线程上用）。见 [`MicInput`]。
    pub fn mic_input(&self) -> MicInput {
        MicInput(self.shared.mic.clone())
    }

    /// 打开或关闭麦克风（每次连接默认关着）。打开后对方会回状态（[`ControllerEvent::Mic`]）：
    /// 对方没有虚拟麦克风设备、另一台设备正在用、对方关掉了这个功能时，本机自动关掉并说明原因。
    ///
    /// 本机没开麦克风功能、对方版本较旧时返回 [`Error::MicUnsupported`]；打开时没连着返回 [`Error::NotConnected`]
    /// （关闭总是成功）。断线重连后会自动再请对方打开。
    pub fn set_mic(&self, on: bool) -> Result<(), Error> {
        let sh = &self.shared;
        if !sh.cfg.mic {
            return Err(Error::MicUnsupported);
        }
        let h = sh.control.lock().expect("锁中毒").clone();
        match h {
            Some(h) => h.mic_mode(on)?,
            None if on => return Err(Error::NotConnected),
            None => {}
        }
        mic_change(sh, || {
            let was = sh.mic_on.swap(on, Ordering::SeqCst);
            if was != on {
                if on {
                    tracing::info!("[麦克风] 打开麦克风");
                } else {
                    tracing::info!("[麦克风] 关掉麦克风：{}", sh.mic.stats().text());
                }
            }
        });
        Ok(())
    }

    /// 麦克风现在的情况。
    pub fn mic_view(&self) -> MicView {
        mic_view(&self.shared)
    }

    /// 麦克风的发送统计（从这次会话开始累计）。
    pub fn mic_stats(&self) -> UplinkStats {
        self.shared.mic.stats()
    }

    /// 告诉连接库“本机网络可能变了”（例如手机从 Wi-Fi 切到了移动网络）。
    ///
    /// iroh 在多数系统上能自己察觉网络变化，但在安卓上它的网络监视是空实现，听不到系统的通知，
    /// 需要应用在收到系统的网络变化回调时调用这里（内部转调 iroh 的 `Endpoint::network_change`，
    /// 它会重新绑定套接字、重新探测本机地址）。任何平台上都可以调用；网络其实没变、或者会话还没建好端点、
    /// 已经结束时调用都无害。
    pub async fn network_changed(&self) {
        let ep = self.shared.endpoint.lock().expect("锁中毒").clone();
        match ep {
            Some(ep) => {
                tracing::info!("[网络] 应用通知本机网络可能变了");
                ep.network_change().await;
            }
            None => tracing::debug!("[网络] 收到网络变化通知，但端点还没建好或已关闭，忽略"),
        }
    }

    /// 当前选用的路径（没连着时为 `None`）。
    pub fn current_path(&self) -> Option<PathInfo> {
        let conn = self.shared.current.lock().expect("锁中毒").clone()?;
        path_info(&conn, &self.shared.relays)
    }

    /// 等路径选择稳定下来，返回（当时的路径，等了多久）。
    ///
    /// 路径策略是 `auto` 时，连接刚建好可能还走着中转，iroh 打通直连后才切过去，而画面走的是之后的那条路径。
    /// 所以：已经是直连就立即返回；否则每 50 毫秒看一次，最多等 `max`，到时就接受当时的路径。
    /// 策略是 `direct` 或 `relay` 时只有一种路径可选，立即返回。
    pub async fn wait_path_settled(&self, max: Duration) -> (Option<PathInfo>, Duration) {
        let t0 = tokio::time::Instant::now();
        loop {
            let p = self.current_path();
            let settled = self.shared.cfg.path_mode != PathMode::Auto
                || p.as_ref().is_some_and(|p| p.kind == PathKind::Direct);
            if settled || t0.elapsed() >= max || !self.is_connected() {
                return (p, t0.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// 持续发送测试：请被控端以 `plan` 的固定速率发一段时间的测速包，每算完一秒调用一次 `on_second`，
    /// 结束后返回汇总（见 [`crate::probe::sustain`]）。用来查线路是否对持续流量限速，不需要画面。
    ///
    /// 被控端版本较旧时立即返回 [`Error::SustainUnsupported`]。future 被丢弃时会请被控端停下。
    pub async fn sustain_test(
        &self,
        plan: SustainPlan,
        on_second: impl FnMut(&SustainSecond),
    ) -> Result<SustainReport, Error> {
        let h = self.shared.control.lock().expect("锁中毒").clone();
        let Some(h) = h else {
            return Err(Error::NotConnected);
        };
        probe::sustain::measure(&h, &self.shared.probe, plan, on_second).await
    }

    /// 正常退出：告诉被控端“主控端已退出”，然后关闭。
    pub async fn shutdown(self) {
        mic_session_ended(&self.shared);
        let ctl = self.shared.control.lock().expect("锁中毒").take();
        if let Some(c) = ctl {
            c.goodbye("主控端已退出");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let conn = self.shared.current.lock().expect("锁中毒").take();
        if let Some(c) = conn {
            c.close(close::GOODBYE.into(), b"controller quit");
        }
        self.task.abort();
        let ep = self.shared.endpoint.lock().expect("锁中毒").take();
        if let Some(ep) = ep {
            ep.close().await;
        }
        self.shared.events.emit(ControllerEvent::Disconnected {
            error: Error::Shutdown,
        });
    }
}

/// 当前在用的隧道连接和它的数据报计数。
#[derive(Clone)]
struct Active {
    conn: Connection,
    link: Arc<LinkCounters>,
}

/// 本地端口与隧道之间的转发（整个会话期间只建一次，重连后换用新连接）。
struct Plumbing {
    cur_tx: watch::Sender<Option<Active>>,
    channels: Arc<HashMap<u16, Arc<LocalUdpChannel>>>,
    local_base: u16,
    host_base: u16,
}

/// 一次成功的连接。
struct Established {
    conn: Connection,
    control: ControlHandle,
    control_task: tokio::task::JoinHandle<ChannelEnd>,
    host_name: String,
    host_peer: String,
    link: Arc<LinkCounters>,
}

/// 断开后的处理方式。
enum AfterClose {
    Retry(String),
    Fatal(Error),
}

async fn session(
    sh: &Arc<Shared>,
    code: &str,
    mut pairing: Option<String>,
    tasks: &mut Tasks,
) -> Result<Infallible, Error> {
    let cfg = &sh.cfg;
    store::ensure_dir(&cfg.data_dir)?;
    let (key, _) = store::load_or_create_key(&cfg.data_dir.join(CONTROLLER_KEY_FILE))?;
    let ep = build_endpoint(
        key,
        vec![vv_proto::ALPN_TUNNEL_REV.to_vec()],
        &EndpointOptions {
            transport: cfg.transport.clone(),
            iroh_relay: cfg.iroh_relay_url.clone(),
            path_mode: cfg.path_mode,
            relays: sh.relays.clone(),
        },
    )
    .await?;
    *sh.endpoint.lock().expect("锁中毒") = Some(ep.clone());
    let my_id = ep.id().to_string();
    let known = KnownHosts::new(cfg.data_dir.join(KNOWN_HOSTS_FILE));
    if let Some(w) = known.repair() {
        sh.events.emit(ControllerEvent::Warning(format!(
            "记住的电脑列表{w}。以前连过的电脑要重新输入配对码"
        )));
    }

    let servers = cfg.servers();
    let picked = pick_server(&servers, cfg.access_key.as_deref()).await?;
    sh.events.emit(ControllerEvent::Server {
        url: picked.url.clone(),
        addresses: picked.info.addresses.clone(),
    });
    let mut server_url = picked.url;
    let mut client = picked.client;
    let mut info = picked.info;
    let mut want_relay = cfg.path_mode != PathMode::Direct && info.relay;
    if cfg.path_mode == PathMode::Relay && !info.relay {
        return Err(Error::RelayUnavailable);
    }
    let mut reflector = Reflector::new(&client, &info);
    let main = match &mut reflector {
        Some(r) => r.refresh(&ep).await.map_err(|e| e.to_string()),
        None => Err("会合服务器没有开启地址反射".to_string()),
    };
    if let Err(e) = &main {
        tracing::warn!("[网络] 地址反射失败：{e}");
        sh.events
            .emit(ControllerEvent::Warning(format!("地址反射失败：{e}")));
    }
    let _ = wait_for_addrs(&ep, Duration::from_secs(3)).await;
    // 判断本机网络情况（访问第二个反射端点要一两个来回），放在后台，不耽误连接。
    {
        let sh = sh.clone();
        let ep = ep.clone();
        let alt = reflector.as_ref().and_then(|r| r.alt().cloned());
        let server = reflector.as_ref().map(|r| r.server_sock());
        tasks.spawn(async move {
            let r = netcheck::check(&ep, main, alt.as_ref(), server).await;
            set_network_report(&sh, r);
        });
    }

    // 接受被控端的反向连接（打洞），只认当前查到的那个被控端。
    let expected: Arc<Mutex<Option<EndpointId>>> = Arc::default();
    let (rev_tx, mut rev_rx) = mpsc::channel::<Connection>(4);
    {
        let ep = ep.clone();
        let expected = expected.clone();
        tasks.spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let expected = expected.clone();
                let rev_tx = rev_tx.clone();
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    let ok = conn.alpn() == vv_proto::ALPN_TUNNEL_REV
                        && Some(conn.remote_id()) == *expected.lock().expect("锁中毒");
                    if !ok {
                        conn.close(close::PROTOCOL.into(), b"unexpected");
                        return;
                    }
                    let _ = rev_tx.send(conn).await;
                });
            }
        });
    }

    let mut plumbing: Option<Plumbing> = None;
    let mut backoff = Duration::from_secs(1);
    let mut reconnect = false;
    loop {
        let attempt = connect_once(
            sh,
            &ep,
            &client,
            &known,
            code,
            pairing.as_deref(),
            want_relay,
            &my_id,
            &expected,
            &mut rev_rx,
            &mut plumbing,
            tasks,
        )
        .await;
        let est = match attempt {
            Ok(e) => e,
            Err(e) if !reconnect || fatal(&e) => return Err(e),
            Err(e) => {
                let server_trouble = matches!(
                    e,
                    Error::ServerUnreachable(_)
                        | Error::PeerServerUnreachable(_)
                        | Error::CaptivePortal
                        | Error::Network(_)
                );
                sh.events.emit(ControllerEvent::Reconnecting {
                    reason: e.to_string(),
                });
                tokio::time::sleep(retry_delay(&mut backoff, &e)).await;
                // 连不上服务器了（例如带着电脑从家里出门，或者服务器的域名指向了新的 IP）：重新选一个地址。
                if server_trouble
                    && worth_repicking(&servers)
                    && let Ok(p) = pick_server(&servers, cfg.access_key.as_deref()).await
                    && p.differs_from(&server_url, client.server_ip())
                {
                    tracing::info!(
                        "[服务器] {server_url}（{}）连不上了，改用 {}（{}）",
                        client.server_ip(),
                        p.url,
                        p.client.server_ip()
                    );
                    sh.events.emit(ControllerEvent::Server {
                        url: p.url.clone(),
                        addresses: p.info.addresses.clone(),
                    });
                    if let Some(old) = reflector.as_ref().and_then(Reflector::current) {
                        ep.remove_external_addr(&old).await;
                    }
                    reflector = Reflector::new(&p.client, &p.info);
                    want_relay = cfg.path_mode != PathMode::Direct && p.info.relay;
                    server_url = p.url;
                    client = p.client;
                    info = p.info;
                }
                refresh_and_recheck(sh, &ep, &client, &mut info, &mut reflector, tasks).await;
                continue;
            }
        };
        // 配对码只在第一次用。
        pairing = None;
        backoff = Duration::from_secs(1);
        let p = plumbing.as_ref().expect("连接成功前已建好本地端口");
        let connected = ConnectedInfo {
            host_name: est.host_name.clone(),
            host_peer_id: est.host_peer.clone(),
            path: path_info(&est.conn, &sh.relays),
            listen_ip: cfg.listen_ip,
            local_base: p.local_base,
            host_base: p.host_base,
            reconnect,
            probe_supported: est
                .control
                .peer_supports(vv_proto::session::features::PROBE),
            link_report_supported: est
                .control
                .peer_supports(vv_proto::session::features::LINK_REPORT),
            sustain_supported: est
                .control
                .peer_supports(vv_proto::session::features::SUSTAIN),
            pace_supported: est.control.peer_supports(vv_proto::session::features::PACE),
            keymap_supported: est
                .control
                .peer_supports(vv_proto::session::features::KEYMAP),
            clipboard_supported: est
                .control
                .peer_supports(vv_proto::session::features::CLIPBOARD),
            file_transfer_supported: est
                .control
                .peer_supports(vv_proto::session::features::FILE_TRANSFER),
            mic_supported: cfg.mic && est.control.peer_supports(vv_proto::session::features::MIC),
            extend_supported: est
                .control
                .peer_supports(vv_proto::session::features::EXTEND_DISPLAY),
        };
        *sh.stats.link_quality.lock().expect("锁中毒") = None;
        activate(sh, &est.conn, &est.link, p);
        *sh.control.lock().expect("锁中毒") = Some(est.control.clone());
        // 重连后的新连接上，被控端的平滑发送器还没有速率：重新下发。
        let pace = sh.pace_kbps.load(Ordering::Relaxed);
        if connected.pace_supported && pace > 0 && est.control.pace_set(pace).is_ok() {
            sh.stats.pace_kbps.store(pace as u64, Ordering::Relaxed);
        }
        *sh.current.lock().expect("锁中毒") = Some(est.conn.clone());
        *sh.info.lock().expect("锁中毒") = Some(connected.clone());
        let mic_supported = connected.mic_supported;
        sh.events.emit(ControllerEvent::Connected(connected));
        mic_connected(sh, &est.conn, &est.link, &est.control, mic_supported);
        if !reconnect {
            reconnect = true;
            if let Some(iv) = cfg.stats_interval {
                let sh2 = sh.clone();
                tasks.spawn(async move {
                    let mut rep = StatsReporter::new(
                        sh2.stats.clone(),
                        sh2.relays.clone(),
                        sh2.cfg.transport.cc.name(),
                        ("↓", "↑"),
                        PaceView::Controller,
                    );
                    let mut t = tokio::time::interval(iv);
                    t.tick().await;
                    loop {
                        t.tick().await;
                        sh2.events
                            .emit(ControllerEvent::Stats(Box::new(rep.report())));
                    }
                });
            }
        }

        // 看护：连接存续期间关闭多余的反向连接；断开后判断是重连还是结束。
        let Established {
            conn,
            mut control_task,
            ..
        } = est;
        let after = loop {
            tokio::select! {
                _ = conn.closed() => {
                    let mut after = classify(conn.close_reason());
                    // 被控端正常退出时先发告别再关闭连接；关闭可能先到，告别里有原因，稍等一下取出来。
                    if matches!(after, AfterClose::Fatal(Error::HostQuit { .. }))
                        && let Ok(Ok(ChannelEnd::Goodbye(r))) =
                            tokio::time::timeout(Duration::from_millis(300), &mut control_task).await
                    {
                        after = AfterClose::Fatal(host_quit(&r));
                    }
                    break after;
                }
                end = &mut control_task => {
                    match end {
                        Ok(ChannelEnd::Goodbye(r)) => {
                            // 被控端主动、正常地停止了被控（画面服务重启之类不会发告别）：结束会话，不再重连。
                            conn.close(close::GOODBYE.into(), b"bye");
                            tracing::info!("被控端已停止被控：{r}");
                            break AfterClose::Fatal(host_quit(&r));
                        }
                        Ok(ChannelEnd::Timeout) => {
                            conn.close(close::TIMEOUT.into(), b"control timeout");
                            break AfterClose::Retry("被控端没有响应（控制通道超时）".into());
                        }
                        _ => {
                            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                            break classify(conn.close_reason());
                        }
                    }
                }
                Some(extra) = rev_rx.recv() => {
                    extra.close(close::DUPLICATE.into(), b"duplicate");
                }
            }
        };
        *sh.control.lock().expect("锁中毒") = None;
        *sh.current.lock().expect("锁中毒") = None;
        *sh.stats.link_quality.lock().expect("锁中毒") = None;
        set_host_input(sh, None);
        mic_disconnected(sh);
        if let Some(p) = &plumbing {
            let _ = p.cur_tx.send(None);
        }
        match after {
            AfterClose::Fatal(e) => return Err(e),
            AfterClose::Retry(reason) => {
                sh.events.emit(ControllerEvent::Reconnecting { reason });
                tokio::time::sleep(backoff).await;
                refresh_and_recheck(sh, &ep, &client, &mut info, &mut reflector, tasks).await;
            }
        }
    }
}

/// 记下本机网络情况：写日志、发事件，并告诉已连上的被控端。
fn set_network_report(sh: &Arc<Shared>, r: NetworkReport) {
    tracing::info!("[网络] 本机：{}。{}", r.details(), r.summary());
    *sh.net.lock().expect("锁中毒") = Some(r.clone());
    let ctl = sh.control.lock().expect("锁中毒").clone();
    if let Some(c) = ctl {
        c.net_info(&r);
    }
    if let Some(p) = *sh.peer_net.lock().expect("锁中毒") {
        let (o, text) = netcheck::pair_outlook(&r, &p);
        tracing::info!("[网络] 双方合起来：{}，{text}", o.label());
    }
    sh.events.emit(ControllerEvent::NetworkReport(r));
}

/// 重连前刷新地址反射；外部地址变了（多半换了网络）就在后台重新判断网络情况。
/// 反射失败时看看服务器的反射端点是不是变了（服务器重启过），变了就按新的重建。
async fn refresh_and_recheck(
    sh: &Arc<Shared>,
    ep: &Endpoint,
    client: &Client,
    info: &mut vv_proto::api::InfoResponse,
    reflector: &mut Option<Reflector>,
    tasks: &mut Tasks,
) {
    let Some(r) = reflector else { return };
    let before = r.current();
    let mut main = r.refresh(ep).await;
    if main.is_err()
        && let Ok(new) = client.info().await
        && reflect_changed(info, &new)
    {
        tracing::info!("[网络] 服务器的地址反射端点变了（多半重启过），重新建立");
        *info = new;
        if let Some(old) = &before {
            ep.remove_external_addr(old).await;
        }
        let Some(mut fresh) = Reflector::new(client, info) else {
            *reflector = None;
            return;
        };
        main = fresh.refresh(ep).await;
        *r = fresh;
    }
    let main = main.map_err(|e| e.to_string());
    let changed = match &main {
        Ok(a) => Some(*a) != before,
        Err(_) => false,
    };
    if changed {
        let sh = sh.clone();
        let ep = ep.clone();
        let alt = r.alt().cloned();
        let server = r.server_sock();
        tasks.spawn(async move {
            let r = netcheck::check(&ep, main, alt.as_ref(), Some(server)).await;
            set_network_report(&sh, r);
        });
    }
}

/// 记下被控端的键盘鼠标状态，变了才发事件。
fn set_host_input(sh: &Arc<Shared>, b: Option<InputBlock>) {
    let changed = {
        let mut cur = sh.host_input.lock().expect("锁中毒");
        let changed = *cur != b;
        *cur = b;
        changed
    };
    if changed {
        sh.events.emit(ControllerEvent::HostInput(b));
    }
}

/// 麦克风现在的情况。
fn mic_view(sh: &Shared) -> MicView {
    MicView {
        supported: sh.mic_supported.load(Ordering::SeqCst),
        on: sh.mic_on.load(Ordering::SeqCst),
        host: sh.mic_host.lock().expect("锁中毒").clone(),
        sending: sh.mic.is_sending(),
    }
}

/// 改麦克风的情况（`f`），再按开关、连接、对方的状态决定发不发，并告诉应用（有变化才发事件）。
fn mic_change(sh: &Shared, f: impl FnOnce()) {
    let before = mic_view(sh);
    f();
    let connected = sh.control.lock().expect("锁中毒").is_some();
    let ready = sh
        .mic_host
        .lock()
        .expect("锁中毒")
        .as_ref()
        .is_some_and(MicState::is_ready);
    sh.mic.set_sending(
        sh.mic_on.load(Ordering::SeqCst)
            && connected
            && sh.mic_supported.load(Ordering::SeqCst)
            && ready,
    );
    let after = mic_view(sh);
    if after != before {
        sh.events.emit(ControllerEvent::Mic(after));
    }
}

/// 被控端说了麦克风的状态。本机开着而对方说不能用：自动关掉。
fn on_mic_state(sh: &Shared, st: MicState) {
    mic_change(sh, || {
        let prev = sh.mic_host.lock().expect("锁中毒").replace(st.clone());
        if prev.as_ref() != Some(&st) {
            match &st {
                MicState::Ready { device } => {
                    tracing::info!("[麦克风] 对方可以用麦克风（设备「{device}」）")
                }
                other => tracing::info!("[麦克风] 对方现在不能用麦克风：{}", other.code()),
            }
        }
        if !st.is_ready() && sh.mic_on.swap(false, Ordering::SeqCst) {
            tracing::info!(
                "[麦克风] 对方说不能用（{}），已自动关掉：{}",
                st.code(),
                sh.mic.stats().text()
            );
        }
    });
}

/// 连上（或重连上）：换发送通道；用户开着麦克风就再请对方打开。
fn mic_connected(
    sh: &Arc<Shared>,
    conn: &Connection,
    link: &Arc<LinkCounters>,
    control: &ControlHandle,
    supported: bool,
) {
    if !sh.cfg.mic {
        return;
    }
    let sink: MicSink = {
        let conn = conn.clone();
        let link = link.clone();
        let stats = sh.stats.clone();
        Arc::new(move |b| {
            let ok = send_datagram_now(&conn, b);
            if ok {
                inc(&link.tx);
                inc(&stats.dgram_tx);
                inc(&stats.mic_tx);
            } else {
                inc(&link.dropped);
            }
            ok
        })
    };
    sh.mic.set_sink(Some(sink));
    mic_change(sh, || {
        sh.mic_supported.store(supported, Ordering::SeqCst);
        if !supported {
            tracing::info!("[麦克风] 对方的 vv远程 版本较旧（或没有麦克风功能），不能用麦克风");
            if sh.mic_on.swap(false, Ordering::SeqCst) {
                tracing::info!("[麦克风] 已关掉麦克风");
            }
        } else if sh.mic_on.load(Ordering::SeqCst) {
            tracing::info!("[麦克风] 重新连上了，再请对方打开麦克风");
            let _ = control.mic_mode(true);
        }
    });
}

/// 断开（会重连）：停止发送，忘掉对方的状态。
fn mic_disconnected(sh: &Shared) {
    if !sh.cfg.mic {
        return;
    }
    sh.mic.set_sink(None);
    mic_change(sh, || {
        sh.mic_supported.store(false, Ordering::SeqCst);
        *sh.mic_host.lock().expect("锁中毒") = None;
    });
}

/// 会话结束：彻底关掉。
fn mic_session_ended(sh: &Shared) {
    if !sh.cfg.mic {
        return;
    }
    mic_change(sh, || {
        if sh.mic_on.swap(false, Ordering::SeqCst) {
            tracing::info!("[麦克风] 会话结束，关掉麦克风：{}", sh.mic.stats().text());
        }
    });
    mic_disconnected(sh);
}

/// 收到被控端的网络情况。
fn on_peer_network(sh: &Arc<Shared>, p: PeerNetwork) {
    *sh.peer_net.lock().expect("锁中毒") = Some(p);
    let local = sh.net.lock().expect("锁中毒").clone();
    let peer_text = format!(
        "{}，{}",
        p.nat.label(),
        if p.ipv6 {
            "有全球 IPv6"
        } else {
            "没有全球 IPv6"
        }
    );
    match local {
        Some(l) => {
            let (o, text) = netcheck::pair_outlook(&l, &p);
            tracing::info!(
                "[网络] 被控端：{peer_text}。双方合起来：{}，{text}",
                o.label()
            );
        }
        None => tracing::info!("[网络] 被控端：{peer_text}"),
    }
    sh.events.emit(ControllerEvent::PeerNetwork(p));
}

/// 按路径策略决定往哪些地址连：中转地址是服务器 IP（本端解析到的）+ 分配给主控端一侧的端口 X。
fn dial_addr(
    mode: PathMode,
    host: &EndpointAddr,
    relay: Option<SocketAddr>,
) -> Result<EndpointAddr, Error> {
    Ok(match (mode, relay) {
        (PathMode::Relay, None) => return Err(Error::RelayUnavailable),
        (PathMode::Relay, Some(r)) => EndpointAddr::from_parts(host.id, [TransportAddr::Ip(r)]),
        (PathMode::Auto, Some(r)) => host.clone().with_ip_addr(r),
        _ => host.clone(),
    })
}

/// 被控端告别时说的原因 → 会话结束的错误。
fn host_quit(reason: &str) -> Error {
    let r: String = reason
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect::<String>()
        .trim()
        .to_string();
    Error::HostQuit {
        reason: if r.is_empty() {
            "被控端已退出".into()
        } else {
            r
        },
    }
}

/// 重连时遇到这些错误就不再重试。
fn fatal(e: &Error) -> bool {
    matches!(
        e,
        Error::HostIdentityChanged { .. }
            | Error::NotTrusted
            | Error::Revoked
            | Error::AccessDenied
            | Error::InvalidConfig(_)
            | Error::Storage(_)
            | Error::Protocol(_)
            | Error::LocalPortInUse { .. }
            | Error::PairingPaused { .. }
            | Error::HostQuit { .. }
    )
}

fn close_code(r: &Option<ConnectionError>) -> Option<u32> {
    match r {
        Some(ConnectionError::ApplicationClosed(c)) => {
            let code: u64 = c.error_code.into();
            Some(code as u32)
        }
        _ => None,
    }
}

fn classify(r: Option<ConnectionError>) -> AfterClose {
    match (close_code(&r), &r) {
        (Some(close::REVOKED), _) => AfterClose::Fatal(Error::Revoked),
        (Some(close::NOT_TRUSTED), _) => AfterClose::Fatal(Error::NotTrusted),
        // 被控端正常退出时用这个关闭码（新旧版本都是，且只在真正停止被控时用）：结束会话，不再重连。
        (Some(close::GOODBYE), _) => AfterClose::Fatal(host_quit("被控端已退出")),
        (Some(close::STARTING), _) => AfterClose::Retry("被控端正在启动".into()),
        (_, Some(ConnectionError::LocallyClosed)) => AfterClose::Fatal(Error::Shutdown),
        (_, Some(e)) => AfterClose::Retry(format!("连接断开：{e}")),
        (_, None) => AfterClose::Retry("连接断开".into()),
    }
}

/// 握手失败后，根据连接关闭码给出更明确的错误。
async fn explain_failure(conn: &Connection, fallback: Error) -> Error {
    // 被控端关闭连接的包可能晚到；QUIC 会在我们继续发包时重发关闭帧，多等一会儿。
    let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
    match close_code(&conn.close_reason()) {
        Some(close::NOT_TRUSTED) => Error::NotTrusted,
        Some(close::REVOKED) => Error::Revoked,
        Some(close::BUSY) => Error::HostBusy,
        Some(close::STARTING) => Error::HostStarting,
        Some(close::GOODBYE) => host_quit("被控端已退出"),
        _ => fallback,
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_once(
    sh: &Arc<Shared>,
    ep: &Endpoint,
    client: &Client,
    known: &KnownHosts,
    code: &str,
    pairing: Option<&str>,
    want_relay: bool,
    my_id: &str,
    expected: &Arc<Mutex<Option<EndpointId>>>,
    rev_rx: &mut mpsc::Receiver<Connection>,
    plumbing: &mut Option<Plumbing>,
    tasks: &mut Tasks,
) -> Result<Established, Error> {
    let cfg = &sh.cfg;
    let resp = client
        .lookup(&LookupRequest {
            code: code.to_string(),
            controller_addr: Some(ep.addr()),
            relay: want_relay,
        })
        .await?;
    let host_peer = resp.addr.id.to_string();

    // 身份检查：记住过就只认记住的那个。
    let mut alias_name = None;
    let need_pair = match known.by_code(code)? {
        Some(k) if k.peer_id != host_peer => {
            return Err(Error::HostIdentityChanged {
                device_code: code.to_string(),
                pinned: k.peer_id,
                got: host_peer,
            });
        }
        Some(_) => pairing.is_some(),
        None => match known.by_peer(&host_peer)? {
            // 同一台被控端换了设备码（例如服务器换了密钥）：身份已经验证过，不必重新配对。
            Some(k) => {
                alias_name = Some(k.name);
                pairing.is_some()
            }
            None if pairing.is_none() => return Err(Error::PairingCodeRequired),
            None => true,
        },
    };

    // 中转地址：服务器 IP（本端解析到的）+ 分配给主控端一侧的端口 X。
    let relay = resp
        .relay_port
        .map(|p| SocketAddr::new(client.server_ip(), p));
    if let Some(r) = relay {
        sh.relays.insert(r);
    }
    let host_addr = dial_addr(cfg.path_mode, &resp.addr, relay)?;
    tracing::info!(
        "[打洞] 本机候选：{}；被控端候选：{}；中转：{}",
        describe_candidates(&ep.addr(), &sh.relays),
        describe_candidates(&resp.addr, &sh.relays),
        relay.map_or("没有".to_string(), |r| r.to_string())
    );

    // 第一次：先把本地端口都占上，冲突的话尽早报错。
    if plumbing.is_none() {
        *plumbing = Some(setup_plumbing(sh, resp.base_port, tasks).await?);
    }
    if let Some(p) = plumbing.as_ref()
        && p.host_base != resp.base_port
    {
        sh.events.emit(ControllerEvent::Warning(format!(
            "被控端的基准端口变成了 {}（原为 {}），需要重新连接才能生效",
            resp.base_port, p.host_base
        )));
    }

    *expected.lock().expect("锁中毒") = Some(resp.addr.id);
    let relookup = || -> BoxFuture<Result<EndpointAddr, Error>> {
        let sh = sh.clone();
        let client = client.clone();
        let code = code.to_string();
        let ep = ep.clone();
        let id = resp.addr.id;
        Box::pin(async move {
            let r = client
                .lookup(&LookupRequest {
                    code,
                    controller_addr: Some(ep.addr()),
                    relay: want_relay,
                })
                .await?;
            if r.addr.id != id {
                return Err(Error::Protocol("重新查询时被控端身份变了".into()));
            }
            let relay = r.relay_port.map(|p| SocketAddr::new(client.server_ip(), p));
            if let Some(x) = relay {
                sh.relays.insert(x);
            }
            tracing::info!(
                "[打洞] 重新查询：被控端候选：{}；中转：{}",
                describe_candidates(&r.addr, &sh.relays),
                relay.map_or("没有".to_string(), |x| x.to_string())
            );
            dial_addr(sh.cfg.path_mode, &r.addr, relay)
        })
    };
    let conn = establish(ep, &host_addr, rev_rx, want_relay, relookup).await?;

    // 配对。
    let mut host_name = alias_name.clone();
    if need_pair {
        let pcode = pairing.expect("需要配对时一定有配对码");
        let r = async {
            let (mut send, mut recv) = conn
                .open_bi()
                .await
                .map_err(|e| Error::Network(e.to_string()))?;
            send.write_all(&[STREAM_PAIR])
                .await
                .map_err(|e| Error::Network(e.to_string()))?;
            run_controller(
                &mut recv,
                &mut send,
                code,
                pcode,
                my_id,
                &host_peer,
                &cfg.device_name,
            )
            .await
        }
        .await;
        match r {
            Ok(name) => {
                known.pin(code, &host_peer, &name)?;
                sh.events.emit(ControllerEvent::Paired {
                    host_name: name.clone(),
                });
                host_name = Some(name);
            }
            Err(e) => {
                let e = match e {
                    Error::Network(_) | Error::Timeout | Error::Protocol(_) => {
                        explain_failure(&conn, e).await
                    }
                    e => e,
                };
                conn.close(close::PAIR_FAILED.into(), b"pairing failed");
                return Err(e);
            }
        }
    } else if let Some(name) = &alias_name {
        known.pin(code, &host_peer, name)?;
    }

    // 控制通道。
    let hello = async {
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| Error::Network(e.to_string()))?;
        send.write_all(&[STREAM_CONTROL])
            .await
            .map_err(|e| Error::Network(e.to_string()))?;
        let h = hello_as_controller(
            &mut recv,
            &mut send,
            &cfg.device_name,
            my_features(
                cfg.clipboard.is_some(),
                cfg.transfer.is_some(),
                cfg.mic,
                false,
            ),
        )
        .await?;
        Ok::<_, Error>((h, send, recv))
    }
    .await;
    let (hello, send, recv) = match hello {
        Ok(x) => x,
        Err(e) => {
            let e = explain_failure(&conn, e).await;
            conn.close(close::PROTOCOL.into(), b"control failed");
            return Err(e);
        }
    };
    if host_name.is_none() {
        host_name = known.by_code(code)?.map(|k| k.name);
    }
    let shown_name = host_name
        .clone()
        .unwrap_or_else(|| hello.device_name.clone());
    let transfer = cfg.transfer.clone().map(|ft| TransferHook {
        dial: Some(xfer_dialer(
            ep.clone(),
            conn.clone(),
            sh.relays.clone(),
            cfg.transport.clone(),
            ft.clone(),
        )),
        ft,
        peer_id: host_peer.clone(),
        name: shown_name.clone(),
        relayed: is_relayed(&conn, &sh.relays),
    });
    let link = Arc::new(LinkCounters::default());
    let (control, control_task) = spawn_channel(
        recv,
        send,
        ChannelOptions {
            link: Some(LinkCtx {
                counters: link.clone(),
                quality: sh.stats.link_quality.clone(),
                interval: LINK_REPORT_INTERVAL,
            }),
            peer_features: hello.features.clone(),
            on_net_info: Some({
                let sh = sh.clone();
                Arc::new(move |p| on_peer_network(&sh, p))
            }),
            clipboard: cfg
                .clipboard
                .clone()
                .map(|c| (c, hello.device_name.clone())),
            on_input_state: Some({
                let sh = sh.clone();
                Arc::new(move |b| set_host_input(&sh, b))
            }),
            on_mic_state: cfg.mic.then(|| {
                let sh = sh.clone();
                Arc::new(move |st| on_mic_state(&sh, st)) as MicStateFn
            }),
            transfer,
            ..Default::default()
        },
    );
    let net = sh.net.lock().expect("锁中毒").clone();
    if let Some(r) = net {
        control.net_info(&r);
    }
    if let (Some(b), Some(p)) = (hello.sunshine_base_port, plumbing.as_ref())
        && b != p.host_base
    {
        sh.events.emit(ControllerEvent::Warning(format!(
            "被控端报告的 Sunshine 基准端口是 {b}，与本地监听所用的 {} 不同，需要重新连接",
            p.host_base
        )));
    }
    Ok(Established {
        conn,
        control,
        control_task,
        host_name: shown_name,
        host_peer,
        link,
    })
}

/// 同时尝试“主动连接被控端”和“等待被控端反向连接”，谁先成功用谁。
///
/// 过了 [`RESEND_AFTER`] 里的时间还没连上，就调用 `relookup` 重新查询（服务器会再转交一次打洞请求），
/// 用查到的新地址再发起一次主动连接；之前的尝试继续进行，谁先成功用谁。
async fn establish(
    ep: &Endpoint,
    host: &EndpointAddr,
    rev_rx: &mut mpsc::Receiver<Connection>,
    relay_available: bool,
    relookup: impl Fn() -> BoxFuture<Result<EndpointAddr, Error>>,
) -> Result<Connection, Error> {
    // 丢掉之前残留的反向连接。
    while let Ok(c) = rev_rx.try_recv() {
        if c.close_reason().is_none() && c.remote_id() == host.id {
            return Ok(c);
        }
    }
    let t0 = tokio::time::Instant::now();
    let late = |what: &str| {
        if t0.elapsed() > RESEND_AFTER[0] {
            tracing::info!(
                "[打洞] 重新查询后{what}（用时 {:.1} 秒）",
                t0.elapsed().as_secs_f64()
            );
        }
    };
    let mut fwd = FuturesUnordered::new();
    fwd.push(ep.connect(host.clone(), vv_proto::ALPN_TUNNEL));
    let deadline = tokio::time::sleep(CONNECT_TIMEOUT);
    tokio::pin!(deadline);
    let mut fwd_err: Option<String> = None;
    let mut resend = RESEND_AFTER.iter().map(|d| t0 + *d);
    let mut next_resend = resend.next();
    let mut lookup: Option<BoxFuture<Result<EndpointAddr, Error>>> = None;
    loop {
        let resend_due = async {
            match next_resend {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        let lookup_done = async {
            match lookup.as_mut() {
                Some(f) => f.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            Some(r) = fwd.next(), if !fwd.is_empty() => match r {
                Ok(c) => {
                    late("连上了");
                    return Ok(c);
                }
                Err(e) => fwd_err = Some(e.to_string()),
            },
            Some(c) = rev_rx.recv() => {
                if c.remote_id() == host.id {
                    late("被控端反向连上了");
                    return Ok(c);
                }
            }
            _ = resend_due => {
                tracing::info!(
                    "[打洞] {:.0} 秒还没连上被控端，重新查询（重发打洞请求）",
                    t0.elapsed().as_secs_f64()
                );
                next_resend = resend.next();
                if lookup.is_none() {
                    lookup = Some(relookup());
                }
            }
            r = lookup_done => {
                lookup = None;
                match r {
                    Ok(a) => fwd.push(ep.connect(a, vv_proto::ALPN_TUNNEL)),
                    Err(e) => tracing::warn!("[打洞] 重新查询失败：{e}"),
                }
            }
            _ = &mut deadline => {
                let hint = if relay_available {
                    "直连和中转都没能连通：对方可能刚离线，请过一分钟再试；一直这样请检查服务器的中转端口（UDP）是否放行"
                } else {
                    "双方可能都在对称型 NAT 后面；请让会合服务器开启 UDP 中转（--relay-ports）"
                };
                return Err(Error::ConnectFailed {
                    detail: format!(
                        "{} 秒内没有连通（{}）。{hint}",
                        CONNECT_TIMEOUT.as_secs(),
                        fwd_err.unwrap_or_else(|| "超时".to_string())
                    ),
                    relay_available,
                });
            }
        }
    }
}

/// 本地入口只给本机上的程序（Moonlight）用：来源必须是回环地址，或者就是入口监听的那个本机地址
/// （连本机自己的网卡地址时，系统用的来源就是这个地址）。
///
/// 入口不一定绑在回环地址上：macOS 上绑的是本机网卡的地址（见 vv-desktop 的 `ListenStrategy::PrimaryInterface`），
/// 同一网络里的别的机器（网卡直接拿到公网地址时甚至是任何人）都能连到它。不拦的话，别人能经隧道碰到对方电脑的
/// 画面服务，还能冒充 Moonlight 抢走本地 UDP 通道。监听地址是 `0.0.0.0`/`::` 时没法判断，按原样放行。
fn from_this_machine(src: IpAddr, listen: IpAddr) -> bool {
    let src = src.to_canonical();
    listen.is_unspecified() || src.is_loopback() || src == listen.to_canonical()
}

/// 占用本地端口并启动转发任务。
async fn setup_plumbing(
    sh: &Arc<Shared>,
    host_base: u16,
    tasks: &mut Tasks,
) -> Result<Plumbing, Error> {
    let cfg = &sh.cfg;
    let listen_ip = cfg.listen_ip;
    let local_base = cfg.local_base.unwrap_or(host_base);
    if !ports::base_port_valid(local_base) {
        return Err(Error::InvalidConfig(format!(
            "本地基准端口 {local_base} 无效"
        )));
    }
    let in_use = |addr: SocketAddr, e: std::io::Error| Error::LocalPortInUse {
        addr: addr.to_string(),
        detail: e.to_string(),
    };
    let mut listeners = Vec::new();
    for hp in ports::tcp_ports(host_base) {
        let lp = ports::remap(hp, host_base, local_base)
            .ok_or_else(|| Error::InvalidConfig("端口换算越界".into()))?;
        let addr = SocketAddr::new(cfg.listen_ip, lp);
        let l = TcpListener::bind(addr).await.map_err(|e| in_use(addr, e))?;
        listeners.push((hp, l));
    }
    let mut channels = HashMap::new();
    for hp in ports::udp_ports(host_base) {
        let lp = ports::remap(hp, host_base, local_base)
            .ok_or_else(|| Error::InvalidConfig("端口换算越界".into()))?;
        let addr = SocketAddr::new(cfg.listen_ip, lp);
        let s = bind_udp(addr).map_err(|e| in_use(addr, e))?;
        channels.insert(
            hp,
            Arc::new(LocalUdpChannel {
                socket: Arc::new(s),
                peer: std::sync::Mutex::new(None),
            }),
        );
    }
    let channels = Arc::new(channels);
    let (cur_tx, cur_rx) = watch::channel(None::<Active>);
    let sender = Arc::new(DatagramSender::new(sh.stats.clone()));

    // 本地 TCP 监听：每条连接开一条 QUIC 流。
    for (hp, l) in listeners {
        let rx = cur_rx.clone();
        let stats = sh.stats.clone();
        tasks.spawn(async move {
            loop {
                let (tcp, from) = match l.accept().await {
                    Ok(x) => x,
                    Err(e) => {
                        // 例如文件句柄耗尽；稍等再试，避免空转。
                        tracing::warn!("本地 TCP 监听出错：{e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                if !from_this_machine(from.ip(), listen_ip) {
                    inc(&stats.tcp_refused);
                    tracing::warn!("拒绝来自别的机器（{}）的本地连接", from.ip());
                    continue;
                }
                let _ = tcp.set_nodelay(true);
                let conn = rx.borrow().as_ref().map(|a| a.conn.clone());
                let Some(conn) = conn else {
                    tracing::warn!("隧道未连接，拒绝来自 {from} 的本地连接");
                    continue;
                };
                let stats = stats.clone();
                tokio::spawn(async move {
                    match open_tcp(&conn, hp).await {
                        Ok((send, recv)) => {
                            inc(&stats.tcp_total);
                            inc(&stats.tcp_active);
                            splice(tcp, send, recv).await;
                            stats
                                .tcp_active
                                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        Err(e) => {
                            inc(&stats.tcp_refused);
                            tracing::warn!("打开到被控端 TCP {hp} 的通道失败：{e}");
                        }
                    }
                });
            }
        });
    }

    // 本地 UDP：记录 Moonlight 的源地址，载荷送进隧道。
    for (hp, ch) in channels.iter() {
        let hp = *hp;
        let ch = ch.clone();
        let rx = cur_rx.clone();
        let sender = sender.clone();
        let stats = sh.stats.clone();
        tasks.spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let (n, src) = match ch.socket.recv_from(&mut buf).await {
                    Ok(x) => x,
                    Err(_) => {
                        // Windows 上的 ICMP 端口不可达等，忽略。
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        continue;
                    }
                };
                if !from_this_machine(src.ip(), listen_ip) {
                    // 不是本机程序发来的：丢掉，也不让它成为回包的目的地。
                    inc(&stats.drop_not_allowed);
                    continue;
                }
                *ch.peer.lock().expect("锁中毒") = Some(src);
                let active = rx.borrow().clone();
                match active {
                    Some(a) => sender.send(&a.conn, &a.link, hp, &buf[..n]),
                    None => inc(&stats.drop_other),
                }
            }
        });
    }
    Ok(Plumbing {
        cur_tx,
        channels,
        local_base,
        host_base,
    })
}

fn activate(sh: &Arc<Shared>, conn: &Connection, link: &Arc<LinkCounters>, p: &Plumbing) {
    let conn_rx = sh.stats.add_conn(conn);
    tokio::spawn(controller_datagram_loop(
        conn.clone(),
        p.channels.clone(),
        sh.stats.clone(),
        conn_rx,
        link.clone(),
        sh.probe.clone(),
    ));
    let events = sh.events.clone();
    let ft = sh.cfg.transfer.clone();
    let host = conn.remote_id().to_string();
    tokio::spawn(watch_selected_path(
        conn.clone(),
        sh.relays.clone(),
        move |path| {
            if let Some(ft) = &ft {
                ft.set_peer_relayed(&host, path.kind == PathKind::Relay);
            }
            events.emit(ControllerEvent::PathChanged(path))
        },
    ));
    let _ = p.cur_tx.send(Some(Active {
        conn: conn.clone(),
        link: link.clone(),
    }));
}

/// 打开传文件连接的函数（文件互传需要时调用；同一时间只连一次）。
///
/// 传文件的连接总是由主控端发起，用和隧道连接相同的地址（隧道连接当前的各条路径，包括中转地址），
/// 拥塞控制换成“让路”的算法（见 [`crate::transfer::cc`]）。
fn xfer_dialer(
    ep: Endpoint,
    tunnel: Connection,
    relays: RelayAddrs,
    transport: TransportOptions,
    ft: FileTransfer,
) -> Arc<dyn Fn() + Send + Sync> {
    let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
    Arc::new(move || {
        if busy.swap(true, Ordering::SeqCst) || tunnel.close_reason().is_some() {
            if tunnel.close_reason().is_some() {
                busy.store(false, Ordering::SeqCst);
            }
            return;
        }
        let (ep, tunnel, relays, transport, ft, busy) = (
            ep.clone(),
            tunnel.clone(),
            relays.clone(),
            transport.clone(),
            ft.clone(),
            busy.clone(),
        );
        tokio::spawn(async move {
            let id = tunnel.remote_id();
            let addrs: Vec<TransportAddr> = tunnel
                .paths()
                .iter()
                .map(|p| p.remote_addr().clone())
                .collect();
            let addr = EndpointAddr::from_parts(id, addrs);
            let cap = RateCap::default();
            let opts = iroh::endpoint::ConnectOptions::new()
                .with_transport_config(transport.build_xfer(cap.clone()));
            let r = tokio::time::timeout(Duration::from_secs(15), async {
                let connecting = ep
                    .connect_with_opts(addr, vv_proto::ALPN_XFER, opts)
                    .await
                    .map_err(|e| e.to_string())?;
                connecting.await.map_err(|e| e.to_string())
            })
            .await;
            busy.store(false, Ordering::SeqCst);
            let conn = match r {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    tracing::warn!("[文件] 打开传文件的连接失败：{e}");
                    return;
                }
                Err(_) => {
                    tracing::warn!("[文件] 打开传文件的连接超时");
                    return;
                }
            };
            let peer = id.to_string();
            let relayed = is_relayed(&conn, &relays);
            let Some(epoch) = ft.attach_link(&peer, conn.clone(), cap, relayed) else {
                return;
            };
            watch_relayed(conn, relays, move |r| ft.set_link_relayed(&peer, epoch, r)).await;
        });
    })
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    /// 对方一直离线：任意 10 分钟内“找不到”的次数留在服务器的上限（20 次）以内，并有余量。
    #[test]
    fn offline_host_never_trips_the_server_limit() {
        // 断线后可能先有几次别的失败（查得到但连不上），基准间隔从哪里开始都要成立。
        for warmup in 0..6 {
            let mut next = Duration::from_secs(1);
            for _ in 0..warmup {
                assert!(retry_delay(&mut next, &Error::Timeout) <= RETRY_MAX);
            }
            let mut t = Duration::ZERO;
            let mut at = Vec::new();
            while t < Duration::from_secs(3 * 3600) {
                at.push(t);
                t += retry_delay(&mut next, &Error::DeviceNotFound);
            }
            let window = Duration::from_secs(600);
            let worst = at
                .iter()
                .map(|s| at.iter().filter(|x| *x >= s && **x - *s <= window).count())
                .max()
                .unwrap();
            assert!(worst <= 18, "{worst}");
        }
    }

    #[test]
    fn other_errors_still_retry_within_15_seconds() {
        let mut next = Duration::from_secs(1);
        let d: Vec<u64> = (0..7)
            .map(|_| retry_delay(&mut next, &Error::ServerUnreachable("x".into())).as_secs())
            .collect();
        assert_eq!(d, [1, 2, 4, 8, 15, 15, 15]);
        assert_eq!(retry_delay(&mut next, &Error::RateLimited).as_secs(), 45);
        assert_eq!(retry_delay(&mut next, &Error::HostStarting).as_secs(), 15);
    }
}

#[cfg(test)]
mod local_entry_tests {
    use super::from_this_machine;
    use std::net::IpAddr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn only_this_machine_may_use_the_local_entry() {
        // 入口绑在回环地址上（Windows、Linux、安卓）：来源是回环地址。
        assert!(from_this_machine(ip("127.0.0.1"), ip("127.0.0.2")));
        assert!(from_this_machine(ip("127.0.0.2"), ip("127.0.0.2")));
        // 入口绑在本机网卡地址上（macOS）：本机程序连过来时来源就是这个地址。
        assert!(from_this_machine(ip("192.168.1.23"), ip("192.168.1.23")));
        assert!(from_this_machine(ip("127.0.0.1"), ip("192.168.1.23")));
        assert!(from_this_machine(
            ip("::ffff:192.168.1.23"),
            ip("192.168.1.23")
        ));
        // 同一网络里的别的机器、外网的机器：拒绝。
        assert!(!from_this_machine(ip("192.168.1.50"), ip("192.168.1.23")));
        assert!(!from_this_machine(ip("203.0.113.9"), ip("192.168.1.23")));
        assert!(!from_this_machine(ip("192.168.1.50"), ip("127.0.0.2")));
        assert!(!from_this_machine(ip("2001:db8::9"), ip("192.168.1.23")));
        // 监听在所有地址上时没法判断，放行（保持原来的行为）。
        assert!(from_this_machine(ip("203.0.113.9"), ip("0.0.0.0")));
    }
}
