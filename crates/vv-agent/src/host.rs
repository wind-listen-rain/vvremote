//! 被控端（与 Sunshine 同机）。
//!
//! - 向会合服务器注册，拿到 9 位设备码；
//! - 本机生成 6 位配对码（从不发给服务器）；
//! - 只为信任列表里的主控端提供隧道（TCP 流和数据报）和控制通道；
//!   未被信任的连接只能做一次配对握手；
//! - 应用提供了 [`HostConfig::mic`] 时，把主控端的麦克风声音放进本机的虚拟麦克风（同一时间只给一台主控端用），
//!   见 [`crate::mic`]。

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use iroh::endpoint::{Connection, ConnectionError, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, TransportAddr, Watcher};
use tokio::sync::Semaphore;
use vv_proto::api::{PollRequest, Punch, RegisterRequest};
use vv_proto::session::{PAIR_MAX_FAILURES, STREAM_CONTROL, STREAM_PAIR, STREAM_TCP, close};

use crate::clipboard::ClipboardSync;
use crate::control::{
    ChannelEnd, ChannelOptions, ControlHandle, ExtendFn, ExtendMode, ExtendReply, ExtendStopFn,
    InputBlock, KeymapFn, KeymapReply, LINK_REPORT_INTERVAL, LinkCtx, MicModeFn, PaceFn, PinFn,
    ProbeFn, TransferHook, hello_as_host, my_features, spawn_channel,
};
use crate::error::Error;
use crate::events::{EventSink, EventStream, channel};
use crate::mic::{MicAvailability, MicBackend, MicOutput, MicState, Playout, PlayoutStats};
use crate::net::{
    EndpointOptions, PathInfo, PathKind, PathMode, RelayAddrs, build_endpoint, is_relayed,
    path_info, peer_id, watch_relayed, watch_selected_path,
};
use crate::netcheck::{self, NetworkReport, PeerNetwork, describe_candidates};
use crate::pacer::Pacer;
use crate::pairing::{
    HostPairOutcome, generate_pairing_code, host_finish, host_read_start, host_refuse_paused,
};
use crate::rendezvous::{Client, Picked, Reflector, pick_server, server_list, wait_for_addrs};
use crate::stats::{LinkCounters, PaceView, Snapshot, Stats, StatsReport, StatsReporter};
use crate::store::{
    self, HOST_KEY_FILE, HOST_STATE_FILE, HostState, TRUSTED_DEVICES_FILE, TrustStore,
    TrustedDevice,
};
use crate::transfer::{FileTransfer, RateCap};
use crate::transport::TransportOptions;
use crate::tunnel::{DatagramSender, HostCtx, MicRx, host_datagram_loop, host_tcp_stream};
use crate::{Tasks, default_device_name};

/// 同时处理的未配对连接上限。
const MAX_UNTRUSTED_CONNS: usize = 8;
/// 未配对连接最多存活多久（只够完成一次配对握手）。
const UNTRUSTED_TIMEOUT: Duration = Duration::from_secs(45);
/// 一次配对失败后，下一次握手至少要等多久（减慢在线猜测）。
const PAIR_FAILURE_DELAY: Duration = Duration::from_secs(1);
/// 检查信任列表是否被别的进程修改（移除设备）的间隔。
const TRUST_CHECK_INTERVAL: Duration = Duration::from_secs(2);
/// 地址反射的间隔（同时维持 NAT 映射）。
const REFLECT_INTERVAL: Duration = Duration::from_secs(20);
/// 外部地址没变时，多久重新判断一次本机网络情况（NAT 类型、IPv6）。
const NET_RECHECK_INTERVAL: Duration = Duration::from_secs(600);

/// 防猜配对码的限制：时间窗口内失败太多次就暂停接受新设备配对。
///
/// 默认：任意 10 分钟内最多失败 5 次；超过后换一个新配对码，并暂停配对 10 分钟。
/// 暂停期间的配对请求会被立即拒绝（不计入失败），已信任的设备不受影响；
/// 本机用户可以随时调用 [`Host::resume_pairing`] 提前恢复。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingLimits {
    /// 时间窗口内允许的失败次数，达到这个数就暂停。
    pub max_failures: u32,
    /// 统计失败次数的时间窗口。
    pub window: Duration,
    /// 暂停多久。
    pub pause: Duration,
}

impl Default for PairingLimits {
    fn default() -> Self {
        Self {
            max_failures: 5,
            window: Duration::from_secs(600),
            pause: Duration::from_secs(600),
        }
    }
}

/// 被控端配置。
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// 会合服务器地址，例如 `http://1.2.3.4:7843`。
    pub server: String,
    /// 同一台服务器的一组候选地址（按优先顺序）；非空时取代 `server`，连接时自动选一个通的，
    /// 用着用着连不上了会重新选。见 [`crate::rendezvous::pick_server`]。
    pub server_candidates: Vec<String>,
    /// 会合服务器的访问密钥（服务器设置了才需要）。
    pub access_key: Option<String>,
    /// 本机名称（配对时告诉对方）。
    pub device_name: String,
    /// 数据目录（密钥、设备码、配对码、信任列表），默认 `~/.vv`。
    pub data_dir: PathBuf,
    /// Sunshine 基准端口。
    pub base_port: u16,
    /// 路径策略（测试用）。
    pub path_mode: PathMode,
    pub transport: TransportOptions,
    /// 自建 iroh 中继地址（走 TCP，不推荐）；`None` 不用。
    pub iroh_relay_url: Option<String>,
    /// 统计事件间隔；`None` 不发。
    pub stats_interval: Option<Duration>,
    /// 防猜配对码的限制。
    pub pairing_limits: PairingLimits,
    /// 启动后是否立即接受主控端。为 `false` 时，主控端连上来会被告知“对方正在启动”，
    /// 直到调用 [`Host::set_accepting`]（例如等 Sunshine 开始监听之后）。
    pub accept_controllers: bool,
    /// 剪贴板文字同步（见 [`crate::clipboard`]）；`None` 不同步，也不向主控端声明这个功能。
    pub clipboard: Option<ClipboardSync>,
    /// 文件互传（见 [`crate::transfer`]）；`None` 不互传，也不向主控端声明这个功能。
    pub transfer: Option<FileTransfer>,
    /// 麦克风（见 [`crate::mic`]）：怎样把主控端的声音放进本机的虚拟麦克风。`None` 不支持，
    /// 也不向主控端声明这个功能。
    pub mic: Option<Arc<dyn MicBackend>>,
    /// 能处理副屏请求（向主控端声明 `extend_display`）。请求交给 [`Host::set_extend_handler`] 设置的回调；
    /// 有没有装虚拟显示器驱动由回调回答。
    pub extend_display: bool,
    /// 测试用：扮演旧版本的被控端（不声明任何可选功能，不测速、不报发送计数）。
    #[doc(hidden)]
    pub legacy_peer: bool,
}

impl HostConfig {
    /// 实际要试的服务器地址（见 [`Self::server_candidates`]）。
    pub fn servers(&self) -> Vec<String> {
        server_list(&self.server, &self.server_candidates)
    }

    /// 默认参数（数据目录 `~/.vv`，基准端口 47989）。
    pub fn new(server: impl Into<String>) -> Self {
        Self {
            server: server.into(),
            server_candidates: Vec::new(),
            access_key: None,
            device_name: default_device_name(),
            data_dir: store::default_dir(),
            base_port: vv_proto::ports::DEFAULT_BASE_PORT,
            path_mode: PathMode::Auto,
            transport: TransportOptions::default(),
            iroh_relay_url: None,
            stats_interval: Some(Duration::from_secs(5)),
            pairing_limits: PairingLimits::default(),
            accept_controllers: true,
            clipboard: None,
            transfer: None,
            mic: None,
            extend_display: false,
            legacy_peer: false,
        }
    }
}

/// 配对恢复的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingResumeReason {
    /// 暂停时间到了。
    Expired,
    /// 调用了 [`Host::resume_pairing`]。
    Manual,
}

/// 配对码变化的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingCodeReason {
    /// 启动时（沿用上次保存的，或第一次生成）。
    Initial,
    /// 调用了 [`Host::regenerate_pairing_code`]。
    Manual,
    /// 连续失败次数达到上限，自动更换。
    TooManyFailures,
}

/// 被控端事件。
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum HostEvent {
    /// 已在会合服务器注册（启动时，或设备码变化时）。
    Registered { device_code: String },
    /// 配对码变了，界面应显示新的配对码。
    PairingCodeChanged {
        pairing_code: String,
        reason: PairingCodeReason,
    },
    /// 一台主控端配对成功，已加入信任列表。
    Paired { peer_id: String, name: String },
    /// 一次配对失败。
    PairingFailed {
        peer_id: String,
        consecutive_failures: u32,
    },
    /// 短时间内配对失败太多次，暂停接受新设备配对，直到 `until`（本机时钟）。
    /// 配对码已同时更换（另有 `PairingCodeChanged` 事件）。已信任的设备不受影响。
    PairingPaused { until: SystemTime },
    /// 恢复接受新设备配对。
    PairingResumed { reason: PairingResumeReason },
    /// 暂停期间有设备尝试配对，已被拒绝（不计入失败次数）。
    PairingRefusedWhilePaused { peer_id: String },
    /// 主控端已连上（控制通道已建立）。
    ControllerConnected {
        peer_id: String,
        name: String,
        path: Option<PathInfo>,
    },
    /// 主控端断开。
    ControllerDisconnected {
        peer_id: String,
        name: String,
        reason: String,
    },
    /// 某台主控端的连接换了路径。
    PathChanged { peer_id: String, path: PathInfo },
    /// 信任被移除（连接已断开）。
    Revoked { peer_id: String, name: String },
    /// 主控端请求设置 Sunshine PIN（回调随后被调用）。
    SunshinePinRequested {
        peer_id: String,
        name: String,
        client_name: String,
    },
    /// 定期统计（装箱：统计报告比其它事件大得多）。
    Stats(Box<StatsReport>),
    /// 本机网络情况（NAT 类型、有没有 IPv6）判断出来了或变了。界面可以用 [`NetworkReport::summary`]
    /// 显示一句话，例如“这个网络不容易直连（对称型 NAT），对方也在 NAT 后面时会走中转”。
    NetworkReport(NetworkReport),
    /// 一台主控端告诉了本机它的网络情况（旧版本的主控端不发）。
    PeerNetwork {
        peer_id: String,
        name: String,
        network: PeerNetwork,
    },
    /// 选定了（或换了）服务器地址；`addresses` 是服务器告诉的它自己的候选地址（旧版服务器没有，为空）。
    /// 应用可以用它刷新保存的候选地址。启动时发一次；之后换地址、或服务器的候选地址变了时再发。
    Server { url: String, addresses: Vec<String> },
    /// 这个网络要不要先在浏览器里登录（学校、酒店的 Wi-Fi）：访问服务器时被登录页顶替了为 `true`，
    /// 之后又能正常访问服务器时为 `false`。变了才发。界面可以显示 [`crate::CAPTIVE_PORTAL_MSG`]。
    NetworkLogin { required: bool },
    /// 一台主控端的麦克风开始放进本机的虚拟麦克风（`device` 是设备名）。
    MicStarted {
        peer_id: String,
        name: String,
        device: String,
    },
    /// 那台主控端的麦克风停了（`reason` 是一句话，例如“对方关掉了麦克风”“连接已断开”）。
    MicStopped {
        peer_id: String,
        name: String,
        reason: String,
    },
    /// 一台主控端不再需要副屏了：它发来了“结束副屏”，或者它请求过副屏、现在连接断了（`conn` 与
    /// [`ExtendRequest::conn`] 对应，`reason` 是一句话）。应用应删掉为它建的虚拟屏、把画面服务改回原来的屏。
    /// 请求还在处理时也可能先收到这个事件（例如对方等不及断开了），应用要在处理完后照样收拾。
    ExtendEnded {
        conn: u64,
        peer_id: String,
        name: String,
        reason: String,
    },
    /// 不影响运行的问题（例如地址反射失败、与服务器通信暂时失败）。
    Warning(String),
}

/// 正在为哪台主控端播放麦克风（[`Host::mic_active`]）。
#[derive(Debug, Clone)]
pub struct MicActive {
    pub peer_id: String,
    pub name: String,
    pub device: String,
    /// 开了多久。
    pub elapsed: Duration,
    pub stats: PlayoutStats,
}

/// Sunshine PIN 请求（交给应用的回调）。
#[derive(Debug, Clone)]
pub struct SunshinePinRequest {
    /// 4 位 PIN。
    pub pin: String,
    /// Moonlight 客户端名称。
    pub client_name: String,
    /// 发起请求的主控端。
    pub peer_id: String,
    pub peer_name: String,
}

/// 处理 Sunshine PIN 的回调：返回 `Ok(())` 表示已交给 Sunshine，`Err(原因)` 会原样告诉主控端。
pub type SunshinePinHandler = Arc<
    dyn Fn(SunshinePinRequest) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// 用异步闭包构造 [`SunshinePinHandler`]。
pub fn sunshine_pin_handler<F, Fut>(f: F) -> SunshinePinHandler
where
    F: Fn(SunshinePinRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
{
    Arc::new(move |req| Box::pin(f(req)))
}

/// 主控端请求换键位方案（交给应用的回调）。
#[derive(Debug, Clone)]
pub struct KeymapRequest {
    /// 方案名（见 [`vv_proto::session::keymap`]；可能是本版本不认识的新名字）。
    pub scheme: String,
    /// 发起请求的主控端。
    pub peer_id: String,
    pub peer_name: String,
    /// 用来查“别的主控端是不是正在串流”。
    pub activity: StreamActivity,
}

/// 查看除发起请求的那条连接之外，别的主控端连接上有没有画面数据在走（也就是有人正在串流）。
#[derive(Clone)]
pub struct StreamActivity {
    sh: Weak<Shared>,
    except: usize,
}

impl std::fmt::Debug for StreamActivity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamActivity")
            .field("except", &self.except)
            .finish()
    }
}

/// 判断“正在串流”时看多久的数据报计数。串流时画面、声音、控制数据每秒都有很多个数据报，
/// 画面静止时也有声音和控制数据，所以 1.5 秒里一个都没有就说明没在串流。
pub const STREAM_ACTIVITY_WINDOW: Duration = Duration::from_millis(1500);

impl StreamActivity {
    /// 别的主控端连接上，最近 [`STREAM_ACTIVITY_WINDOW`] 内是否有数据报（测速包不算）在走。
    /// 要等这么久才能回答。
    pub async fn others_streaming(&self) -> bool {
        let sample = || -> Vec<(usize, u64)> {
            let Some(sh) = self.sh.upgrade() else {
                return Vec::new();
            };
            let conns = sh.conns.lock().expect("锁中毒");
            conns
                .iter()
                .filter(|(id, c)| **id != self.except && c.trusted)
                .filter_map(|(id, c)| {
                    c.link.as_ref().map(|l| {
                        (
                            *id,
                            l.tx.load(Ordering::Relaxed) + l.rx.load(Ordering::Relaxed),
                        )
                    })
                })
                .collect()
        };
        let before = sample();
        if before.is_empty() {
            return false;
        }
        tokio::time::sleep(STREAM_ACTIVITY_WINDOW).await;
        let after = sample();
        after
            .iter()
            .any(|(id, n)| before.iter().any(|(i, m)| i == id && n > m))
    }
}

/// 主控端请求当副屏（交给应用的回调）。
#[derive(Debug, Clone)]
pub struct ExtendRequest {
    /// 请求的模式（主控端按自己的屏幕在标准档里选的）。
    pub mode: ExtendMode,
    /// 这条连接的编号（与 [`HostEvent::ExtendEnded`] 的 `conn` 对应）。
    pub conn: u64,
    /// 发起请求的主控端。
    pub peer_id: String,
    pub peer_name: String,
    /// 用来查“别的主控端是不是正在串流”。
    pub activity: StreamActivity,
}

/// 处理副屏请求的回调：返回结果原样告诉主控端（回调最多可以用 200 秒）。
pub type ExtendHandler =
    Arc<dyn Fn(ExtendRequest) -> Pin<Box<dyn Future<Output = ExtendReply> + Send>> + Send + Sync>;

/// 用异步闭包构造 [`ExtendHandler`]。
pub fn extend_handler<F, Fut>(f: F) -> ExtendHandler
where
    F: Fn(ExtendRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ExtendReply> + Send + 'static,
{
    Arc::new(move |req| Box::pin(f(req)))
}

/// 处理键位方案请求的回调：返回结果原样告诉主控端（回调最多可以用 200 秒，例如要重启画面服务）。
pub type KeymapHandler =
    Arc<dyn Fn(KeymapRequest) -> Pin<Box<dyn Future<Output = KeymapReply> + Send>> + Send + Sync>;

/// 用异步闭包构造 [`KeymapHandler`]。
pub fn keymap_handler<F, Fut>(f: F) -> KeymapHandler
where
    F: Fn(KeymapRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = KeymapReply> + Send + 'static,
{
    Arc::new(move |req| Box::pin(f(req)))
}

/// 被控端事件流。
pub type HostEvents = EventStream<HostEvent>;

struct PairingState {
    code: String,
    /// 连续失败次数（成功后清零）。
    failures: u32,
    last_failure: Option<Instant>,
    /// 时间窗口内的失败时刻。
    recent_failures: VecDeque<Instant>,
    /// 暂停到什么时候（单调时钟与本机时钟各一份）。
    paused_until: Option<(Instant, SystemTime)>,
    /// 每次暂停/恢复加一，让过期的定时器失效。
    pause_gen: u64,
}

impl PairingState {
    /// 还要暂停多久；没有暂停（或已经到期）时为 `None`。
    fn pause_remaining(&self, now: Instant) -> Option<Duration> {
        self.paused_until
            .map(|(t, _)| t.saturating_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    fn prune(&mut self, now: Instant, window: Duration) {
        while let Some(t) = self.recent_failures.front() {
            if now.duration_since(*t) >= window {
                self.recent_failures.pop_front();
            } else {
                break;
            }
        }
    }
}

struct LiveConn {
    conn: Connection,
    peer_id: String,
    trusted: bool,
    /// 控制通道建立后：对方名称和控制通道。
    control: Option<(String, ControlHandle)>,
    /// 这条连接的数据报计数（受信任之后才有）。
    link: Option<Arc<LinkCounters>>,
}

struct Shared {
    cfg: HostConfig,
    ep: Endpoint,
    my_id: String,
    events: EventSink<HostEvent>,
    stats: Arc<Stats>,
    relays: RelayAddrs,
    /// 现在用的服务器地址（连不上时会换成另一个候选地址）。
    link: RwLock<Picked>,
    /// 换过几次服务器地址（地址反射任务据此重建反射客户端）。
    link_gen: AtomicU64,
    trust: TrustStore,
    state_file: PathBuf,
    /// 设备码与令牌。
    reg: Mutex<(String, String)>,
    pairing: Mutex<PairingState>,
    pair_lock: tokio::sync::Mutex<()>,
    untrusted: Arc<Semaphore>,
    conns: Mutex<HashMap<usize, LiveConn>>,
    pin_handler: RwLock<Option<SunshinePinHandler>>,
    keymap_handler: RwLock<Option<KeymapHandler>>,
    extend_handler: RwLock<Option<ExtendHandler>>,
    stopping: AtomicBool,
    accepting: AtomicBool,
    /// 本机网络情况。
    net: Mutex<Option<NetworkReport>>,
    /// 本机的键盘鼠标现在是否被系统拦住（应用检测后告诉连接库，连接库转告主控端）。
    input_block: Mutex<Option<InputBlock>>,
    /// 麦克风：正在为哪条连接播放、或正在为哪条连接打开设备。
    mic: Mutex<MicSlot>,
}

/// 麦克风的占用情况（同一时间只给一台主控端用）。
#[derive(Default)]
struct MicSlot {
    active: Option<ActiveMic>,
    /// 正在为这条连接打开设备（打开要一点时间）。
    opening: Option<usize>,
}

struct ActiveMic {
    conn: usize,
    peer_id: String,
    name: String,
    device: String,
    playout: Playout,
    output: Box<dyn MicOutput>,
    since: Instant,
}

/// 正在运行的被控端。drop 时停止后台任务（不发告别）；正常退出请调用 [`Host::shutdown`]。
pub struct Host {
    shared: Arc<Shared>,
    _tasks: Tasks,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("peer_id", &self.shared.my_id)
            .field("device_code", &self.device_code())
            .finish()
    }
}

impl Host {
    /// 启动被控端：创建端点、注册设备码、开始接受连接。返回时设备码已注册成功。
    pub async fn start(cfg: HostConfig) -> Result<(Host, HostEvents), Error> {
        if !vv_proto::ports::base_port_valid(cfg.base_port) {
            return Err(Error::InvalidConfig(format!(
                "基准端口 {} 无效",
                cfg.base_port
            )));
        }
        store::ensure_dir(&cfg.data_dir)?;
        let (key, _) = store::load_or_create_key(&cfg.data_dir.join(HOST_KEY_FILE))?;
        let relays = RelayAddrs::default();
        let mut alpns = vec![vv_proto::ALPN_TUNNEL.to_vec()];
        if cfg.transfer.is_some() && !cfg.legacy_peer {
            alpns.push(vv_proto::ALPN_XFER.to_vec());
        }
        let ep = build_endpoint(
            key,
            alpns,
            &EndpointOptions {
                transport: cfg.transport.clone(),
                iroh_relay: cfg.iroh_relay_url.clone(),
                path_mode: cfg.path_mode,
                relays: relays.clone(),
            },
        )
        .await?;
        // 出错时先关闭端点再返回，否则 iroh 会在 drop 时打印一行英文 ERROR 日志。
        match Self::start_with(cfg, ep.clone(), relays).await {
            Ok(h) => Ok(h),
            Err(e) => {
                ep.close().await;
                Err(e)
            }
        }
    }

    async fn start_with(
        cfg: HostConfig,
        ep: Endpoint,
        relays: RelayAddrs,
    ) -> Result<(Host, HostEvents), Error> {
        let (events, stream) = channel();
        let picked = pick_server(&cfg.servers(), cfg.access_key.as_deref()).await?;
        let (client, info) = (picked.client.clone(), picked.info.clone());
        events.emit(HostEvent::Server {
            url: picked.url.clone(),
            addresses: info.addresses.clone(),
        });
        let mut reflector = Reflector::new(&client, &info);
        match &mut reflector {
            Some(r) => {
                if let Err(e) = r.refresh(&ep).await {
                    events.emit(HostEvent::Warning(format!("地址反射失败：{e}")));
                }
            }
            None => events.emit(HostEvent::Warning(
                "会合服务器没有开启地址反射，NAT 后面的设备可能无法直连".into(),
            )),
        }
        let _ = wait_for_addrs(&ep, Duration::from_secs(3)).await;

        // 配对码：沿用上次保存的，没有就生成。
        let state_file = cfg.data_dir.join(HOST_STATE_FILE);
        let mut st = store::load_host_state(&state_file);
        if crate::pairing::normalize_pairing_code(&st.pairing_code).as_deref()
            != Some(st.pairing_code.as_str())
        {
            st.pairing_code = generate_pairing_code();
        }

        // 注册（尽量沿用上次的设备码）。设备码按服务器分别记：带上这台服务器当初给的设备码和令牌
        // （任一个地址对得上就算同一台），换到别的服务器再换回来时拿回同一个设备码。这台服务器没记过
        // （第一次用，或它的地址变了）时带最近用过的那份：令牌由服务器用自己的密钥验证，同一台服务器
        // 换了地址照样验证得过；另一台服务器验证不过、换发新码，不会有别的影响。
        let addrs = server_addrs(&cfg.servers(), &info);
        let prev = st.credentials_for(&addrs);
        let (code, token) = register(&client, &ep, cfg.base_port, prev.clone()).await?;
        match &prev {
            Some((c, _)) if *c == code => tracing::info!("[服务器] 沿用这台服务器上的设备码"),
            Some(_) => tracing::info!("[服务器] 这台服务器换发了新的设备码"),
            None => {}
        }
        st.record(&picked.url, &addrs, &code, &token);
        if let Err(e) = store::save_host_state(&state_file, &st) {
            events.emit(HostEvent::Warning(format!("保存被控端状态失败：{e}")));
        }

        let shared = Arc::new(Shared {
            trust: TrustStore::new(cfg.data_dir.join(TRUSTED_DEVICES_FILE)),
            my_id: ep.id().to_string(),
            ep: ep.clone(),
            events: events.clone(),
            stats: Arc::new(Stats::default()),
            relays,
            link: RwLock::new(picked),
            link_gen: AtomicU64::new(0),
            state_file,
            reg: Mutex::new((code.clone(), token)),
            pairing: Mutex::new(PairingState {
                code: st.pairing_code.clone(),
                failures: 0,
                last_failure: None,
                recent_failures: VecDeque::new(),
                paused_until: None,
                pause_gen: 0,
            }),
            pair_lock: tokio::sync::Mutex::new(()),
            untrusted: Arc::new(Semaphore::new(MAX_UNTRUSTED_CONNS)),
            conns: Mutex::new(HashMap::new()),
            pin_handler: RwLock::new(None),
            keymap_handler: RwLock::new(None),
            extend_handler: RwLock::new(None),
            stopping: AtomicBool::new(false),
            accepting: AtomicBool::new(cfg.accept_controllers),
            net: Mutex::new(None),
            input_block: Mutex::new(None),
            mic: Mutex::new(MicSlot::default()),
            cfg,
        });
        events.emit(HostEvent::Registered { device_code: code });
        events.emit(HostEvent::PairingCodeChanged {
            pairing_code: st.pairing_code,
            reason: PairingCodeReason::Initial,
        });

        let mut tasks = Tasks::default();
        // 接受主控端的连接。
        {
            let sh = shared.clone();
            tasks.spawn(async move {
                while let Some(incoming) = sh.ep.accept().await {
                    let sh = sh.clone();
                    tokio::spawn(async move {
                        // 传文件的连接要用自己的拥塞控制，必须在握手之前从 ClientHello 里认出来。
                        if sh.cfg.transfer.is_some() && !sh.cfg.legacy_peer && wants_xfer(&incoming)
                        {
                            let cap = RateCap::default();
                            let sc = sh
                                .ep
                                .create_server_config_builder(vec![vv_proto::ALPN_XFER.to_vec()])
                                .set_transport_config(sh.cfg.transport.build_xfer(cap.clone()))
                                .build();
                            let Ok(accepting) = incoming.accept_with(Arc::new(sc)) else {
                                return;
                            };
                            let Ok(conn) = accepting.await else { return };
                            serve_xfer(sh, conn, cap).await;
                            return;
                        }
                        let Ok(conn) = incoming.await else { return };
                        if conn.alpn() == vv_proto::ALPN_XFER {
                            // 没能在握手前认出来（ClientHello 被拆成了几个包）：这条连接用的是隧道的固定窗口，
                            // 不能拿来传文件。
                            tracing::warn!("[文件] 没能在握手前认出传文件的连接，已拒绝");
                            conn.close(close::PROTOCOL.into(), b"xfer not recognized");
                            return;
                        }
                        if conn.alpn() != vv_proto::ALPN_TUNNEL {
                            conn.close(close::PROTOCOL.into(), b"bad alpn");
                            return;
                        }
                        serve_conn(sh, conn).await;
                    });
                }
            });
        }
        // 定期地址反射，维持 NAT 映射并发现公网地址变化；顺便判断本机网络情况（启动时、
        // 外部地址变了、或每隔一段时间），写进日志并告诉连上来的主控端。
        {
            let sh = shared.clone();
            tasks.spawn(async move {
                let mut iv = tokio::time::interval(REFLECT_INTERVAL);
                let mut last_check: Option<Instant> = None;
                let mut seen_gen = 0u64;
                loop {
                    let mut first = last_check.is_none();
                    iv.tick().await;
                    // 换了服务器地址：按新地址重建反射客户端（新地址可能在另一个网络上，外部地址也就不同）。
                    let now_gen = sh.link_gen.load(Ordering::Relaxed);
                    if now_gen != seen_gen {
                        seen_gen = now_gen;
                        let (client, info) = {
                            let l = sh.link.read().expect("锁中毒");
                            (l.client.clone(), l.info.clone())
                        };
                        if let Some(old) = reflector.as_ref().and_then(Reflector::current) {
                            sh.ep.remove_external_addr(&old).await;
                        }
                        reflector = Reflector::new(&client, &info);
                        last_check = None;
                        first = false;
                    }
                    let Some(r) = reflector.as_mut() else {
                        let rep = netcheck::check(
                            &sh.ep,
                            Err("会合服务器没有开启地址反射".into()),
                            None,
                            None,
                        )
                        .await;
                        set_network_report(&sh, rep);
                        return;
                    };
                    let before = r.current();
                    // 第一次在启动时已经反射过（结果就是 before），不必再来一次。
                    let main = match (first, before) {
                        (true, Some(a)) => Ok(a),
                        _ => r.refresh(&sh.ep).await,
                    };
                    if let Err(e) = &main
                        && !first
                    {
                        sh.events
                            .emit(HostEvent::Warning(format!("地址反射失败：{e}")));
                    }
                    let changed = matches!(&main, Ok(a) if Some(*a) != before);
                    let due = last_check.is_none_or(|t| t.elapsed() >= NET_RECHECK_INTERVAL);
                    if changed || due {
                        let alt = r.alt().cloned();
                        let rep = netcheck::check(
                            &sh.ep,
                            main.map_err(|e| e.to_string()),
                            alt.as_ref(),
                            Some(r.server_sock()),
                        )
                        .await;
                        set_network_report(&sh, rep);
                        last_check = Some(Instant::now());
                    }
                }
            });
        }
        // 长轮询：保活、上报地址变化、领取打洞请求。
        tasks.spawn(poll_loop(shared.clone()));
        // 信任列表被别的进程修改时，断开已被移除的设备。
        {
            let sh = shared.clone();
            tasks.spawn(async move {
                let mut iv = tokio::time::interval(TRUST_CHECK_INTERVAL);
                loop {
                    iv.tick().await;
                    close_untrusted(&sh);
                }
            });
        }
        if let Some(iv) = shared.cfg.stats_interval {
            let sh = shared.clone();
            tasks.spawn(async move {
                let mut rep = StatsReporter::new(
                    sh.stats.clone(),
                    sh.relays.clone(),
                    sh.cfg.transport.cc.name(),
                    ("↑", "↓"),
                    PaceView::Host,
                );
                let mut t = tokio::time::interval(iv);
                t.tick().await;
                loop {
                    t.tick().await;
                    sh.events.emit(HostEvent::Stats(Box::new(rep.report())));
                }
            });
        }
        Ok((
            Host {
                shared,
                _tasks: tasks,
            },
            stream,
        ))
    }

    /// 本机网络情况（NAT 类型、有没有 IPv6）。启动后约一两秒内判断出来，之前为 `None`。
    pub fn network_report(&self) -> Option<NetworkReport> {
        self.shared.net.lock().expect("锁中毒").clone()
    }

    /// 本机身份（不透明字符串）。
    pub fn peer_id(&self) -> String {
        self.shared.my_id.clone()
    }

    /// 开始或暂停接受主控端。暂停期间新来的连接会被告知“对方正在启动，请稍后再试”（已连着的不受影响）。
    pub fn set_accepting(&self, on: bool) {
        self.shared.accepting.store(on, Ordering::SeqCst);
    }

    /// 当前设备码（9 位纯数字）。
    pub fn device_code(&self) -> String {
        self.shared.reg.lock().expect("锁中毒").0.clone()
    }

    /// 当前配对码（6 位数字）。
    pub fn pairing_code(&self) -> String {
        self.shared.pairing.lock().expect("锁中毒").code.clone()
    }

    /// 生成新的配对码（旧的立即失效）。
    pub fn regenerate_pairing_code(&self) -> String {
        regenerate(&self.shared, PairingCodeReason::Manual)
    }

    /// 正在暂停接受新设备配对时，返回恢复的时间（本机时钟）。
    pub fn pairing_paused_until(&self) -> Option<SystemTime> {
        let p = self.shared.pairing.lock().expect("锁中毒");
        p.pause_remaining(Instant::now())
            .and(p.paused_until.map(|(_, w)| w))
    }

    /// 立即恢复接受新设备配对（本机用户的操作），同时清空失败计数。没有暂停时什么也不做。
    pub fn resume_pairing(&self) {
        let was_paused = {
            let mut p = self.shared.pairing.lock().expect("锁中毒");
            let was = p.paused_until.take().is_some();
            p.pause_gen += 1;
            p.recent_failures.clear();
            p.failures = 0;
            p.last_failure = None;
            was
        };
        if was_paused {
            self.shared.events.emit(HostEvent::PairingResumed {
                reason: PairingResumeReason::Manual,
            });
        }
    }

    /// 信任列表。
    pub fn trusted_devices(&self) -> Result<Vec<TrustedDevice>, Error> {
        self.shared.trust.list()
    }

    /// 移除对一台主控端的信任，并断开它当前的连接。返回被移除的设备（不在列表里时为 `None`）。
    pub fn revoke(&self, peer_id: &str) -> Result<Option<TrustedDevice>, Error> {
        let dev = self.shared.trust.remove(peer_id)?;
        if let Some(d) = &dev {
            self.shared.events.emit(HostEvent::Revoked {
                peer_id: d.peer_id.clone(),
                name: d.name.clone(),
            });
        }
        close_untrusted(&self.shared);
        Ok(dev)
    }

    /// 设置处理 Sunshine PIN 的回调（替换之前的）。
    pub fn set_sunshine_pin_handler(&self, h: SunshinePinHandler) {
        *self.shared.pin_handler.write().expect("锁中毒") = Some(h);
    }

    /// 设置处理键位方案请求的回调（替换之前的）。没有设置时，主控端的请求得到“不支持”。
    pub fn set_keymap_handler(&self, h: KeymapHandler) {
        *self.shared.keymap_handler.write().expect("锁中毒") = Some(h);
    }

    /// 设置处理副屏请求的回调（替换之前的）。没有设置时，主控端的请求得到“不支持”。
    pub fn set_extend_handler(&self, h: ExtendHandler) {
        *self.shared.extend_handler.write().expect("锁中毒") = Some(h);
    }

    /// 告诉连上来的主控端（以及之后连上来的）本机的键盘鼠标是否被系统拦住；只说种类。
    /// 和上次一样时什么也不发。版本较旧的主控端（没声明 `input_state`）收不到。
    pub fn set_input_block(&self, b: Option<InputBlock>) {
        {
            let mut cur = self.shared.input_block.lock().expect("锁中毒");
            if *cur == b {
                return;
            }
            *cur = b;
        }
        if self.shared.cfg.legacy_peer {
            return;
        }
        for h in control_handles(&self.shared) {
            h.input_state(b);
        }
    }

    /// 告诉连接库“麦克风的情况可能变了”（设置里开关了“允许对方使用麦克风”、换了设备、设备插拔）：
    /// 重新看一遍能不能用，告诉所有连着的主控端；变得不能用时停掉正在播放的。不阻塞。
    pub fn mic_changed(&self) {
        let sh = self.shared.clone();
        tokio::spawn(async move {
            let avail = mic_availability(&sh).await;
            match &avail {
                Some(MicAvailability::Off) => {
                    mic_stop(&sh, None, "本机关掉了“允许对方使用麦克风”").await;
                }
                Some(MicAvailability::NoDevice) => {
                    mic_stop(&sh, None, "本机的虚拟麦克风设备不见了").await;
                }
                _ => {}
            }
            mic_broadcast(&sh, avail).await;
        });
    }

    /// 停掉正在播放的麦克风（例如用户在设置里换了设备，要对方重新打开）。没有在播放时什么也不做。
    pub async fn mic_stop(&self, reason: &str) {
        mic_stop(&self.shared, None, reason).await;
        let avail = mic_availability(&self.shared).await;
        mic_broadcast(&self.shared, avail).await;
    }

    /// 正在为哪台主控端播放麦克风（没有时为 `None`）。
    pub fn mic_active(&self) -> Option<MicActive> {
        let g = self.shared.mic.lock().expect("锁中毒");
        g.active.as_ref().map(|a| MicActive {
            peer_id: a.peer_id.clone(),
            name: a.name.clone(),
            device: a.device.clone(),
            elapsed: a.since.elapsed(),
            stats: a.playout.stats(),
        })
    }

    /// 计数器快照。
    pub fn stats(&self) -> Snapshot {
        self.shared.stats.snapshot()
    }

    /// 测试用：像网络突然中断一样关掉所有连接（不告别，关闭码不是“已退出”），被控端本身照常运行。
    /// 主控端应当自动重连。
    #[doc(hidden)]
    pub fn debug_drop_connections(&self) {
        let conns: Vec<Connection> = self
            .shared
            .conns
            .lock()
            .expect("锁中毒")
            .values()
            .map(|c| c.conn.clone())
            .collect();
        for c in conns {
            c.close(0u32.into(), b"test: connection dropped");
        }
    }

    /// 正常退出：告诉所有主控端“被控端已退出”，然后关闭。
    pub async fn shutdown(self) {
        self.shutdown_with("被控端已退出").await
    }

    /// 正常退出，并告诉主控端原因（例如“对方关闭了允许控制本机”）。新版本的主控端收到后结束会话、
    /// 不再重连；旧版本的主控端会一直重连。**只在真正停止被控时调用**（画面服务重启之类不要调用）。
    pub async fn shutdown_with(self, reason: &str) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        mic_stop(&self.shared, None, "本机停止了被控").await;
        let conns: Vec<(Connection, Option<ControlHandle>)> = self
            .shared
            .conns
            .lock()
            .expect("锁中毒")
            .values()
            .map(|c| (c.conn.clone(), c.control.as_ref().map(|x| x.1.clone())))
            .collect();
        let mut had_control = false;
        for (_, ctl) in &conns {
            if let Some(ctl) = ctl {
                ctl.goodbye(reason);
                had_control = true;
            }
        }
        if had_control {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for (c, _) in &conns {
            c.close(close::GOODBYE.into(), b"host quit");
        }
        self.shared.ep.close().await;
    }
}

/// 已建立控制通道的所有连接的发送句柄。
fn control_handles(sh: &Shared) -> Vec<ControlHandle> {
    sh.conns
        .lock()
        .expect("锁中毒")
        .values()
        .filter_map(|c| c.control.as_ref().map(|x| x.1.clone()))
        .collect()
}

/// 记下本机网络情况：变了才写日志、发事件，并告诉已连上的主控端。
fn set_network_report(sh: &Shared, r: NetworkReport) {
    let same = sh.net.lock().expect("锁中毒").as_ref().is_some_and(|old| {
        (old.nat, &old.ipv6, old.public_addr) == (r.nat, &r.ipv6, r.public_addr)
    });
    *sh.net.lock().expect("锁中毒") = Some(r.clone());
    if same {
        return;
    }
    tracing::info!("[网络] 本机：{}。{}", r.details(), r.summary());
    if !sh.cfg.legacy_peer {
        for h in control_handles(sh) {
            h.net_info(&r);
        }
    }
    sh.events.emit(HostEvent::NetworkReport(r));
}

/// 同一台服务器的所有地址：配置里的候选地址加上服务器自己报的（用来认出“是不是同一台服务器”）。
fn server_addrs(configured: &[String], info: &vv_proto::api::InfoResponse) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in configured.iter().chain(&info.addresses) {
        if !s.trim().is_empty() && !out.contains(s) {
            out.push(s.clone());
        }
    }
    out
}

fn save_state(sh: &Shared) {
    let (code, token) = sh.reg.lock().expect("锁中毒").clone();
    let (url, addrs) = {
        let l = sh.link.read().expect("锁中毒");
        (l.url.clone(), server_addrs(&sh.cfg.servers(), &l.info))
    };
    // 先读出文件里别的服务器的注册，再记下这一份。
    let mut st: HostState = store::load_host_state(&sh.state_file);
    st.pairing_code = sh.pairing.lock().expect("锁中毒").code.clone();
    st.record(&url, &addrs, &code, &token);
    if let Err(e) = store::save_host_state(&sh.state_file, &st) {
        sh.events
            .emit(HostEvent::Warning(format!("保存被控端状态失败：{e}")));
    }
}

fn regenerate(sh: &Shared, reason: PairingCodeReason) -> String {
    let code = {
        let mut p = sh.pairing.lock().expect("锁中毒");
        let mut code = generate_pairing_code();
        while code == p.code {
            code = generate_pairing_code();
        }
        p.code = code.clone();
        p.failures = 0;
        code
    };
    save_state(sh);
    sh.events.emit(HostEvent::PairingCodeChanged {
        pairing_code: code.clone(),
        reason,
    });
    code
}

/// 断开所有已不在信任列表里的（曾受信任的）连接。
fn close_untrusted(sh: &Shared) {
    let victims: Vec<(Connection, String, Option<String>)> = sh
        .conns
        .lock()
        .expect("锁中毒")
        .values()
        .filter(|c| c.trusted)
        .map(|c| {
            (
                c.conn.clone(),
                c.peer_id.clone(),
                c.control.as_ref().map(|x| x.0.clone()),
            )
        })
        .collect();
    for (conn, peer, _name) in victims {
        if sh.trust.get(&peer).is_none() && conn.close_reason().is_none() {
            conn.close(close::REVOKED.into(), b"revoked");
        }
    }
}

async fn register(
    client: &Client,
    ep: &Endpoint,
    base_port: u16,
    prev: Option<(String, String)>,
) -> Result<(String, String), Error> {
    let (code, token) = prev.unzip();
    let r = client
        .register(&RegisterRequest {
            addr: ep.addr(),
            base_port,
            code,
            token,
        })
        .await?;
    Ok((r.code, r.token))
}

impl Shared {
    /// 现在用的服务器客户端。
    fn client(&self) -> Client {
        self.link.read().expect("锁中毒").client.clone()
    }
}

/// 连续几次与服务器通信失败后，重新从候选地址里选一个（只有一个候选地址时不选）。
const RESELECT_AFTER_FAILURES: u32 = 2;

/// 每隔多久重新读一次服务器的 `/v1/info`，看它的候选地址有没有变（变了就发 [`HostEvent::Server`]）。
const INFO_REFRESH_INTERVAL: Duration = Duration::from_secs(600);

/// 重新选服务器地址。换了地址返回 `true`。
async fn reselect(sh: &Arc<Shared>) -> bool {
    let servers = sh.cfg.servers();
    if servers.len() < 2 {
        return false;
    }
    let cur = sh.link.read().expect("锁中毒").url.clone();
    match pick_server(&servers, sh.cfg.access_key.as_deref()).await {
        Ok(p) if p.url != cur => {
            tracing::info!("[服务器] {cur} 连不上了，改用 {}", p.url);
            sh.events.emit(HostEvent::Server {
                url: p.url.clone(),
                addresses: p.info.addresses.clone(),
            });
            *sh.link.write().expect("锁中毒") = p;
            sh.link_gen.fetch_add(1, Ordering::Relaxed);
            save_state(sh);
            true
        }
        Ok(_) => false,
        Err(e) => {
            tracing::info!("[服务器] 重新选地址也没有成功：{e}");
            false
        }
    }
}

/// 重新读一次 `/v1/info`；服务器的候选地址变了就发事件。
async fn refresh_info(sh: &Arc<Shared>) {
    let client = sh.client();
    if let Ok(info) = client.info().await {
        let changed = {
            let mut l = sh.link.write().expect("锁中毒");
            let changed = l.info.addresses != info.addresses;
            l.info = info.clone();
            changed.then(|| l.url.clone())
        };
        if let Some(url) = changed {
            sh.events.emit(HostEvent::Server {
                url,
                addresses: info.addresses,
            });
        }
    }
}

/// 与服务器通信失败时的提示。网络要先登录时只说那一句（不再说“服务器回复格式不对”之类）。
fn trouble(what: &str, e: &Error) -> String {
    match e {
        Error::CaptivePortal => format!("{}3 秒后重试", crate::error::CAPTIVE_PORTAL_MSG),
        e => format!("{what}：{e}，3 秒后重试"),
    }
}

async fn poll_loop(sh: Arc<Shared>) {
    let mut addr_watch = sh.ep.watch_addr();
    let mut failures = 0u32;
    let mut last_info = Instant::now();
    // 网络是不是要先登录（变了才发事件）。
    let mut login_needed = false;
    let set_login = |now: bool, cur: &mut bool| {
        if now != *cur {
            *cur = now;
            if now {
                tracing::warn!("[服务器] {}", crate::error::CAPTIVE_PORTAL_MSG);
            } else {
                tracing::info!("[服务器] 网络已经能访问服务器了");
            }
            sh.events.emit(HostEvent::NetworkLogin { required: now });
        }
    };
    loop {
        if last_info.elapsed() >= INFO_REFRESH_INTERVAL {
            last_info = Instant::now();
            refresh_info(&sh).await;
        }
        let client = sh.client();
        let (c, t) = sh.reg.lock().expect("锁中毒").clone();
        let req = PollRequest {
            code: c.clone(),
            token: t.clone(),
            addr: sh.ep.addr(),
            base_port: sh.cfg.base_port,
            wait_secs: 20,
        };
        tokio::select! {
            r = client.poll(&req) => match r {
                Ok(Some(resp)) => {
                    failures = 0;
                    set_login(false, &mut login_needed);
                    for p in resp.punches {
                        tokio::spawn(reverse_dial(sh.clone(), p));
                    }
                }
                Ok(None) => {
                    set_login(false, &mut login_needed);
                    sh.events.emit(HostEvent::Warning(
                        "会合服务器不认识本机的注册（可能服务器重启过），正在重新注册".into(),
                    ));
                    failures = 0;
                    match register(&client, &sh.ep, sh.cfg.base_port, Some((c.clone(), t))).await {
                        Ok((code, token)) => {
                            *sh.reg.lock().expect("锁中毒") = (code.clone(), token);
                            save_state(&sh);
                            if code != c {
                                sh.events.emit(HostEvent::Registered { device_code: code });
                            }
                        }
                        Err(e) => {
                            sh.events.emit(HostEvent::Warning(trouble("重新注册失败", &e)));
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                    }
                }
                Err(e) => {
                    failures += 1;
                    if e == Error::CaptivePortal {
                        set_login(true, &mut login_needed);
                    }
                    if failures >= RESELECT_AFTER_FAILURES && reselect(&sh).await {
                        failures = 0;
                        continue;
                    }
                    sh.events.emit(HostEvent::Warning(trouble("与会合服务器通信失败", &e)));
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            },
            r = addr_watch.updated() => {
                if r.is_err() {
                    break;
                }
                // 地址变了：取消这次长轮询，马上带新地址重新发。
            }
        }
    }
}

/// 被控端主动拨向主控端（由主控端查询触发）。双方同时向对方发包，可以打通大多数锥形 NAT；
/// 服务器分配了中转时，同时向中转端口 Y 发包（这也让中转锁定被控端一侧的地址）。
async fn reverse_dial(sh: Arc<Shared>, punch: Punch) {
    let relay = punch
        .relay_port
        .map(|p| SocketAddr::new(sh.client().server_ip(), p));
    if let Some(r) = relay {
        sh.relays.insert(r);
    }
    let id = punch.addr.id;
    tracing::info!(
        "[打洞] 收到主控端 {} 的打洞请求，反向拨号；主控端候选：{}；中转：{}；本机候选：{}",
        id.fmt_short(),
        describe_candidates(&punch.addr, &sh.relays),
        relay.map_or("没有".to_string(), |r| r.to_string()),
        describe_candidates(&sh.ep.addr(), &sh.relays)
    );
    let addr = match (sh.cfg.path_mode, relay) {
        (PathMode::Direct, _) | (PathMode::Auto, None) => punch.addr,
        (PathMode::Auto, Some(r)) => punch.addr.with_ip_addr(r),
        (PathMode::Relay, Some(r)) => EndpointAddr::from_parts(id, [TransportAddr::Ip(r)]),
        (PathMode::Relay, None) => return,
    };
    match tokio::time::timeout(
        Duration::from_secs(15),
        sh.ep.connect(addr, vv_proto::ALPN_TUNNEL_REV),
    )
    .await
    {
        Ok(Ok(conn)) => serve_conn(sh, conn).await,
        Ok(Err(e)) => tracing::debug!("反向拨号到主控端 {} 失败：{e}", id.fmt_short()),
        Err(_) => tracing::debug!("反向拨号到主控端 {} 超时", id.fmt_short()),
    }
}

/// 读流类型字节。
async fn read_tag(recv: &mut RecvStream) -> Option<u8> {
    let mut b = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut b)).await {
        Ok(Ok(_)) => Some(b[0]),
        _ => None,
    }
}

fn describe_close(r: Option<ConnectionError>) -> String {
    match r {
        Some(ConnectionError::ApplicationClosed(c)) => {
            let code: u64 = c.error_code.into();
            match code as u32 {
                close::GOODBYE => "对方已退出".into(),
                close::REVOKED => "已移除信任".into(),
                close::DUPLICATE => "重复连接".into(),
                close::TIMEOUT => "控制通道超时".into(),
                _ => format!("对方关闭连接（{code}）"),
            }
        }
        Some(ConnectionError::LocallyClosed) => "本机关闭连接".into(),
        Some(ConnectionError::TimedOut) => "网络超时".into(),
        Some(e) => e.to_string(),
        None => "连接关闭".into(),
    }
}

/// 服务一条隧道连接（主控端连入的，或被控端反向拨出的）。
async fn serve_conn(sh: Arc<Shared>, conn: Connection) {
    if sh.stopping.load(Ordering::SeqCst) {
        conn.close(close::GOODBYE.into(), b"host quit");
        return;
    }
    if !sh.accepting.load(Ordering::SeqCst) {
        // 先给对方一点时间把连接建好，再以“正在启动”关闭，对方能看到明确的原因。
        tokio::time::sleep(Duration::from_millis(50)).await;
        conn.close(close::STARTING.into(), b"starting");
        return;
    }
    let id = conn.stable_id();
    let peer = peer_id(&conn);
    let trusted = sh.trust.get(&peer).is_some();
    sh.conns.lock().expect("锁中毒").insert(
        id,
        LiveConn {
            conn: conn.clone(),
            peer_id: peer.clone(),
            trusted,
            control: None,
            link: None,
        },
    );
    let ok = trusted || {
        match sh.untrusted.clone().try_acquire_owned() {
            Err(_) => {
                conn.close(close::BUSY.into(), b"busy");
                false
            }
            Ok(_permit) => {
                let r = tokio::time::timeout(UNTRUSTED_TIMEOUT, untrusted_phase(&sh, &conn, &peer))
                    .await
                    .unwrap_or(false);
                if !r && conn.close_reason().is_none() {
                    conn.close(close::NOT_TRUSTED.into(), b"not trusted");
                }
                r
            }
        }
    };
    if ok {
        if let Some(c) = sh.conns.lock().expect("锁中毒").get_mut(&id) {
            c.trusted = true;
        }
        trusted_phase(&sh, &conn, &peer).await;
    }
    mic_stop(&sh, Some(id), "连接已断开").await;
    let gone = sh.conns.lock().expect("锁中毒").remove(&id);
    if let Some(LiveConn {
        control: Some((name, _)),
        ..
    }) = gone
    {
        sh.events.emit(HostEvent::ControllerDisconnected {
            peer_id: peer,
            name,
            reason: describe_close(conn.close_reason()),
        });
    }
}

/// 未信任的连接：只允许一次配对握手。成功返回 `true`（连接随即转为受信任）。
async fn untrusted_phase(sh: &Arc<Shared>, conn: &Connection, peer: &str) -> bool {
    let Ok((mut send, mut recv)) = conn.accept_bi().await else {
        return false;
    };
    match read_tag(&mut recv).await {
        Some(STREAM_PAIR) => {}
        _ => {
            // 先以“未被信任”重置这条流（流重置会可靠重传），稍等再关闭连接，
            // 让主控端无论先看到哪一个都能得到明确的原因。
            let _ = send.reset(close::NOT_TRUSTED.into());
            let _ = recv.stop(close::NOT_TRUSTED.into());
            tokio::time::sleep(Duration::from_millis(100)).await;
            conn.close(close::NOT_TRUSTED.into(), b"not trusted");
            return false;
        }
    }
    if host_pairing(sh, &mut send, &mut recv, peer).await {
        true
    } else {
        // 每条连接只能试一次。给对方一点时间读到失败结果再关闭。
        tokio::time::sleep(Duration::from_millis(50)).await;
        conn.close(close::PAIR_FAILED.into(), b"pairing failed");
        false
    }
}

/// 被控端的配对握手（含失败计数、自动换码）。成功返回 `true`。
async fn host_pairing(
    sh: &Arc<Shared>,
    send: &mut SendStream,
    recv: &mut RecvStream,
    peer: &str,
) -> bool {
    let code = sh.reg.lock().expect("锁中毒").0.clone();
    let Ok(start) = host_read_start(recv, send, &code).await else {
        return false;
    };
    // 暂停期间立即拒绝（不排队、不计失败）。
    if refuse_if_paused(sh, send, peer).await {
        return false;
    }
    // 串行处理配对握手，失败计数才准确；失败后至少隔一段时间才处理下一次。
    let _guard = sh.pair_lock.lock().await;
    let wait = sh
        .pairing
        .lock()
        .expect("锁中毒")
        .last_failure
        .map(|t| (t + PAIR_FAILURE_DELAY).saturating_duration_since(Instant::now()));
    if let Some(w) = wait {
        tokio::time::sleep(w).await;
    }
    // 排队期间可能刚进入暂停。
    if refuse_if_paused(sh, send, peer).await {
        return false;
    }
    let limits = sh.cfg.pairing_limits;
    let (pcode, left) = {
        let mut p = sh.pairing.lock().expect("锁中毒");
        p.prune(Instant::now(), limits.window);
        let window_left = limits
            .max_failures
            .saturating_sub(p.recent_failures.len() as u32);
        (
            p.code.clone(),
            PAIR_MAX_FAILURES
                .saturating_sub(p.failures)
                .min(window_left),
        )
    };
    let outcome = host_finish(
        recv,
        send,
        start,
        &pcode,
        left,
        peer,
        &sh.my_id,
        &sh.cfg.device_name,
    )
    .await;
    match outcome {
        HostPairOutcome::Success { peer_name } => {
            if let Err(e) = sh.trust.add(peer, &peer_name) {
                sh.events
                    .emit(HostEvent::Warning(format!("保存信任列表失败：{e}")));
                return false;
            }
            {
                // 成功只清零“连续失败”；时间窗口内的失败记录保留，猜中前的失败照样计入。
                let mut p = sh.pairing.lock().expect("锁中毒");
                p.failures = 0;
                p.last_failure = None;
            }
            sh.events.emit(HostEvent::Paired {
                peer_id: peer.to_string(),
                name: peer_name,
            });
            true
        }
        HostPairOutcome::Failed(e) => {
            tracing::debug!("配对失败：{e}");
            let now = Instant::now();
            let (failures, pause) = {
                let mut p = sh.pairing.lock().expect("锁中毒");
                p.failures += 1;
                p.last_failure = Some(now);
                p.prune(now, limits.window);
                p.recent_failures.push_back(now);
                let pause = (p.recent_failures.len() as u32 >= limits.max_failures).then(|| {
                    let until = SystemTime::now() + limits.pause;
                    p.paused_until = Some((now + limits.pause, until));
                    p.recent_failures.clear();
                    p.pause_gen += 1;
                    (until, p.pause_gen)
                });
                (p.failures, pause)
            };
            sh.events.emit(HostEvent::PairingFailed {
                peer_id: peer.to_string(),
                consecutive_failures: failures,
            });
            if let Some((until, generation)) = pause {
                regenerate(sh, PairingCodeReason::TooManyFailures);
                sh.events.emit(HostEvent::PairingPaused { until });
                spawn_pause_timer(Arc::downgrade(sh), limits.pause, generation);
            } else if failures >= PAIR_MAX_FAILURES {
                regenerate(sh, PairingCodeReason::TooManyFailures);
            }
            false
        }
    }
}

/// 暂停期间：回复“暂停中”并返回 `true`。
async fn refuse_if_paused(sh: &Arc<Shared>, send: &mut SendStream, peer: &str) -> bool {
    let remaining = sh
        .pairing
        .lock()
        .expect("锁中毒")
        .pause_remaining(Instant::now());
    let Some(r) = remaining else {
        return false;
    };
    host_refuse_paused(send, r).await;
    sh.events.emit(HostEvent::PairingRefusedWhilePaused {
        peer_id: peer.to_string(),
    });
    true
}

/// 暂停到期后自动恢复（期间被手动恢复或再次暂停则什么也不做）。
fn spawn_pause_timer(sh: Weak<Shared>, pause: Duration, generation: u64) {
    tokio::spawn(async move {
        tokio::time::sleep(pause).await;
        let Some(sh) = sh.upgrade() else { return };
        let expired = {
            let mut p = sh.pairing.lock().expect("锁中毒");
            if p.pause_gen == generation && p.paused_until.is_some() {
                p.paused_until = None;
                p.pause_gen += 1;
                true
            } else {
                false
            }
        };
        if expired {
            sh.events.emit(HostEvent::PairingResumed {
                reason: PairingResumeReason::Expired,
            });
        }
    });
}

/// 受信任的连接：转发 TCP 流和数据报，处理控制通道，直到连接关闭。
async fn trusted_phase(sh: &Arc<Shared>, conn: &Connection, peer: &str) {
    let ctx = HostCtx {
        base_port: sh.cfg.base_port,
        target_ip: IpAddr::from([127, 0, 0, 1]),
        stats: sh.stats.clone(),
    };
    let conn_rx = sh.stats.add_conn(conn);
    let link = Arc::new(LinkCounters::default());
    if let Some(c) = sh.conns.lock().expect("锁中毒").get_mut(&conn.stable_id()) {
        c.link = Some(link.clone());
    }
    let sender = Arc::new(DatagramSender::new(sh.stats.clone()));
    // 画面数据的平滑发送（主控端下发速率之前不平滑）。
    let pacer = Arc::new(Pacer::new(
        conn.clone(),
        sender.clone(),
        link.clone(),
        sh.stats.clone(),
    ));
    let pacer_task = tokio::spawn(pacer.clone().run());
    // 麦克风包：只收这条连接正在用的那一路。
    let mic_rx: MicRx = {
        let w = Arc::downgrade(sh);
        let id = conn.stable_id();
        Arc::new(move |p, opus| {
            let Some(sh) = w.upgrade() else {
                return false;
            };
            let g = sh.mic.lock().expect("锁中毒");
            match &g.active {
                Some(a) if a.conn == id => {
                    a.playout.push(p, opus);
                    true
                }
                _ => false,
            }
        })
    };
    let dg = tokio::spawn(host_datagram_loop(
        conn.clone(),
        ctx.clone(),
        conn_rx,
        link.clone(),
        sender,
        pacer.clone(),
        mic_rx,
    ));
    let watcher = {
        let sh2 = sh.clone();
        let p = peer.to_string();
        tokio::spawn(watch_selected_path(
            conn.clone(),
            sh.relays.clone(),
            move |path| {
                if let Some(ft) = &sh2.cfg.transfer {
                    ft.set_peer_relayed(&p, path.kind == PathKind::Relay);
                }
                sh2.events.emit(HostEvent::PathChanged {
                    peer_id: p.clone(),
                    path,
                })
            },
        ))
    };
    while let Ok((send, mut recv)) = conn.accept_bi().await {
        let sh = sh.clone();
        let conn = conn.clone();
        let peer = peer.to_string();
        let ctx = ctx.clone();
        let link = link.clone();
        let pacer = pacer.clone();
        tokio::spawn(async move {
            let Some(tag) = read_tag(&mut recv).await else {
                return;
            };
            // 每条流都重新确认一次信任（可能刚被移除）。
            if sh.trust.get(&peer).is_none() {
                conn.close(close::REVOKED.into(), b"revoked");
                return;
            }
            match tag {
                STREAM_TCP => host_tcp_stream(send, recv, ctx, tag).await,
                STREAM_CONTROL => control_stream(sh, conn, peer, send, recv, link, pacer).await,
                STREAM_PAIR => {
                    // 已受信任的设备重新配对（例如换了名字）；结果不影响当前信任。
                    let (mut send, mut recv) = (send, recv);
                    let _ = host_pairing(&sh, &mut send, &mut recv, &peer).await;
                }
                _ => {
                    let mut send = send;
                    let _ = send.reset(1u32.into());
                }
            }
        });
    }
    dg.abort();
    watcher.abort();
    pacer_task.abort();
    // 这条连接的平滑速率不再有效（统计里显示的是最近一次设置的速率，只在它属于这条连接时清零）。
    let _ = sh.stats.pace_kbps.compare_exchange(
        pacer.kbps() as u64,
        0,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
}

async fn control_stream(
    sh: Arc<Shared>,
    conn: Connection,
    peer: String,
    mut send: SendStream,
    mut recv: RecvStream,
    link: Arc<LinkCounters>,
    pacer: Arc<Pacer>,
) {
    let legacy = sh.cfg.legacy_peer;
    let Ok(hello) = hello_as_host(
        &mut recv,
        &mut send,
        &sh.cfg.device_name,
        sh.cfg.base_port,
        if legacy {
            Vec::new()
        } else {
            my_features(
                sh.cfg.clipboard.is_some(),
                sh.cfg.transfer.is_some(),
                sh.cfg.mic.is_some(),
                sh.cfg.extend_display,
            )
        },
    )
    .await
    else {
        return;
    };
    let name = hello.device_name;
    let on_pin: PinFn = {
        let sh = sh.clone();
        let peer = peer.clone();
        let name = name.clone();
        Arc::new(move |pin, client_name| {
            let sh = sh.clone();
            let req = SunshinePinRequest {
                pin,
                client_name,
                peer_id: peer.clone(),
                peer_name: name.clone(),
            };
            Box::pin(async move {
                sh.events.emit(HostEvent::SunshinePinRequested {
                    peer_id: req.peer_id.clone(),
                    name: req.peer_name.clone(),
                    client_name: req.client_name.clone(),
                });
                let h = sh.pin_handler.read().expect("锁中毒").clone();
                match h {
                    Some(h) => h(req).await,
                    None => Err("被控端没有设置 Sunshine PIN 的处理方式".to_string()),
                }
            })
        })
    };
    // 测速和持续发送测试：按主控端给的计划经这条连接发测速包。
    let on_probe: ProbeFn = {
        let conn = conn.clone();
        let stats = sh.stats.clone();
        let pacer = pacer.clone();
        Arc::new(move |id, job, stop| {
            let conn = conn.clone();
            let stats = stats.clone();
            let pacer = pacer.clone();
            Box::pin(async move {
                let r = crate::probe::run_job(&conn, id, &job, stop, &stats, Some(&pacer)).await;
                tracing::info!(
                    "应主控端请求{}：{} 段，发出 {} 个测速包，缓冲区满没发出 {} 个",
                    match job {
                        crate::probe::ProbeJob::Ramp(_) => "测速",
                        crate::probe::ProbeJob::Sustain(_) => "持续发送测试",
                    },
                    r.sent.len(),
                    r.sent.iter().sum::<u32>(),
                    r.dropped.iter().sum::<u32>()
                );
                r
            })
        })
    };
    // 主控端下发的平滑速率。
    let on_pace: PaceFn = {
        let pacer = pacer.clone();
        let name = name.clone();
        Arc::new(move |kbps| {
            if kbps == 0 {
                tracing::info!("主控端「{name}」关闭了画面数据的平滑发送");
            } else {
                tracing::info!(
                    "主控端「{name}」请求平滑发送画面数据：{:.1} Mbps",
                    kbps as f64 / 1000.0
                );
            }
            pacer.set_kbps(kbps);
        })
    };
    // 键位方案：交给应用的回调（应用决定要不要重启画面服务）。
    let on_keymap: KeymapFn = {
        let sh2 = Arc::downgrade(&sh);
        let peer = peer.clone();
        let name = name.clone();
        let except = conn.stable_id();
        Arc::new(move |scheme| {
            let sh = sh2.clone();
            let req = KeymapRequest {
                scheme,
                peer_id: peer.clone(),
                peer_name: name.clone(),
                activity: StreamActivity {
                    sh: sh.clone(),
                    except,
                },
            };
            Box::pin(async move {
                let h = sh
                    .upgrade()
                    .and_then(|s| s.keymap_handler.read().expect("锁中毒").clone());
                tracing::info!("主控端「{}」请求键位方案“{}”", req.peer_name, req.scheme);
                match h {
                    Some(h) => h(req).await,
                    None => KeymapReply::refused(
                        vv_proto::session::keymap_reason::UNSUPPORTED,
                        "被控端没有设置键位方案的处理方式",
                    ),
                }
            })
        })
    };
    // 副屏：交给应用的回调；这条连接请求过副屏的话，对方说不要了、或者连接断了时告诉应用。
    let extended = Arc::new(AtomicBool::new(false));
    let conn_no = conn.stable_id() as u64;
    let on_extend: ExtendFn = {
        let sh2 = Arc::downgrade(&sh);
        let peer = peer.clone();
        let name = name.clone();
        let except = conn.stable_id();
        let extended = extended.clone();
        Arc::new(move |mode| {
            let sh = sh2.clone();
            extended.store(true, Ordering::SeqCst);
            let req = ExtendRequest {
                mode,
                conn: conn_no,
                peer_id: peer.clone(),
                peer_name: name.clone(),
                activity: StreamActivity {
                    sh: sh.clone(),
                    except,
                },
            };
            Box::pin(async move {
                let h = sh
                    .upgrade()
                    .and_then(|s| s.extend_handler.read().expect("锁中毒").clone());
                tracing::info!(
                    "[副屏] 主控端「{}」请求当这台电脑的副屏（{}）",
                    req.peer_name,
                    req.mode.label()
                );
                match h {
                    Some(h) => h(req).await,
                    None => ExtendReply::refused(
                        vv_proto::session::extend_state::UNSUPPORTED,
                        mode,
                        "被控端没有设置副屏的处理方式",
                    ),
                }
            })
        })
    };
    let on_extend_stop: ExtendStopFn = {
        let sh = Arc::downgrade(&sh);
        let peer = peer.clone();
        let name = name.clone();
        let extended = extended.clone();
        Arc::new(move || {
            if !extended.swap(false, Ordering::SeqCst) {
                return;
            }
            tracing::info!("[副屏] 主控端「{name}」结束了副屏");
            if let Some(sh) = sh.upgrade() {
                sh.events.emit(HostEvent::ExtendEnded {
                    conn: conn_no,
                    peer_id: peer.clone(),
                    name: name.clone(),
                    reason: "对方结束了副屏".into(),
                });
            }
        })
    };
    // 麦克风开关：处理要时间（打开声卡），放到单独的任务里；这条连接的控制句柄等通道建好后放进 `mic_h`。
    let mic_h: Arc<Mutex<Option<ControlHandle>>> = Arc::default();
    let on_mic_mode: MicModeFn = {
        let sh = Arc::downgrade(&sh);
        let id = conn.stable_id();
        let peer = peer.clone();
        let name = name.clone();
        let mic_h = mic_h.clone();
        Arc::new(move |on| {
            let (Some(sh), Some(h)) = (sh.upgrade(), mic_h.lock().expect("锁中毒").clone())
            else {
                return;
            };
            let (peer, name) = (peer.clone(), name.clone());
            tokio::spawn(async move {
                if on {
                    mic_on(sh, id, peer, name, h).await;
                } else {
                    tracing::info!("[麦克风] 主控端「{name}」关掉了麦克风");
                    mic_stop(&sh, Some(id), "对方关掉了麦克风").await;
                    let avail = mic_availability(&sh).await;
                    mic_broadcast(&sh, avail).await;
                }
            });
        })
    };
    let (handle, task) = spawn_channel(
        recv,
        send,
        ChannelOptions {
            on_pin: Some(on_pin),
            on_keymap: (!legacy).then_some(on_keymap),
            on_probe: (!legacy).then_some(on_probe),
            on_pace: (!legacy).then_some(on_pace),
            link: (!legacy).then(|| LinkCtx {
                counters: link,
                quality: sh.stats.link_quality.clone(),
                interval: LINK_REPORT_INTERVAL,
            }),
            on_net_info: (!legacy).then(|| {
                let sh = sh.clone();
                let peer = peer.clone();
                let name = name.clone();
                Arc::new(move |p: PeerNetwork| {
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
                                "[网络] 主控端「{name}」：{peer_text}。双方合起来：{}，{text}",
                                o.label()
                            );
                        }
                        None => tracing::info!("[网络] 主控端「{name}」：{peer_text}"),
                    }
                    sh.events.emit(HostEvent::PeerNetwork {
                        peer_id: peer.clone(),
                        name: name.clone(),
                        network: p,
                    });
                }) as crate::control::NetInfoFn
            }),
            clipboard: if legacy {
                None
            } else {
                sh.cfg.clipboard.clone().map(|c| (c, name.clone()))
            },
            on_input_state: None,
            on_mic_mode: (!legacy && sh.cfg.mic.is_some()).then_some(on_mic_mode),
            on_mic_state: None,
            on_extend: (!legacy && sh.cfg.extend_display).then_some(on_extend),
            on_extend_stop: (!legacy && sh.cfg.extend_display).then_some(on_extend_stop),
            transfer: if legacy {
                None
            } else {
                sh.cfg.transfer.clone().map(|ft| TransferHook {
                    ft,
                    peer_id: peer.clone(),
                    name: name.clone(),
                    dial: None,
                    relayed: is_relayed(&conn, &sh.relays),
                })
            },
            peer_features: hello.features,
        },
    );
    if let Some(c) = sh.conns.lock().expect("锁中毒").get_mut(&conn.stable_id()) {
        c.control = Some((name.clone(), handle.clone()));
    }
    if !legacy {
        let net = sh.net.lock().expect("锁中毒").clone();
        if let Some(r) = net {
            handle.net_info(&r);
        }
        // 先登记再读：登记之后的变化由 set_input_block 发给它，登记之前的在这里补发。
        let blocked = *sh.input_block.lock().expect("锁中毒");
        if blocked.is_some() {
            handle.input_state(blocked);
        }
        // 麦克风：告诉它现在能不能用。
        if sh.cfg.mic.is_some() {
            *mic_h.lock().expect("锁中毒") = Some(handle.clone());
            if handle.peer_supports(vv_proto::session::features::MIC) {
                let sh = sh.clone();
                let h = handle.clone();
                let id = conn.stable_id();
                tokio::spawn(async move {
                    if let Some(avail) = mic_availability(&sh).await {
                        h.mic_state(&mic_state_for(&sh, id, &avail));
                    }
                });
            }
        }
    }
    sh.events.emit(HostEvent::ControllerConnected {
        peer_id: peer.clone(),
        name: name.clone(),
        path: path_info(&conn, &sh.relays),
    });
    let end = task.await;
    // 控制通道一断：这条连接请求过副屏的话，告诉应用收拾（删屏、画面服务改回原来的屏）。
    if extended.swap(false, Ordering::SeqCst) {
        tracing::info!("[副屏] 主控端「{name}」的连接断了，副屏随之结束");
        sh.events.emit(HostEvent::ExtendEnded {
            conn: conn_no,
            peer_id: peer.clone(),
            name: name.clone(),
            reason: "连接已断开".into(),
        });
    }
    // 控制通道一断就停麦克风（不等连接彻底关闭），别的主控端随之可以用了。
    if mic_stop(&sh, Some(conn.stable_id()), "连接已断开").await {
        let avail = mic_availability(&sh).await;
        mic_broadcast(&sh, avail).await;
    }
    match end {
        Ok(ChannelEnd::Goodbye(_)) => conn.close(close::GOODBYE.into(), b"bye"),
        Ok(ChannelEnd::Timeout) => conn.close(close::TIMEOUT.into(), b"control timeout"),
        _ => {}
    }
}

/// 现在能不能用麦克风（在阻塞线程里问应用）。应用没提供麦克风时为 `None`。
async fn mic_availability(sh: &Arc<Shared>) -> Option<MicAvailability> {
    let be = sh.cfg.mic.clone()?;
    tokio::task::spawn_blocking(move || be.availability())
        .await
        .ok()
}

/// 连接 `conn` 上的主控端看到的麦克风状态。
fn mic_state_for(sh: &Shared, conn: usize, avail: &MicAvailability) -> MicState {
    let g = sh.mic.lock().expect("锁中毒");
    if let Some(a) = &g.active {
        return if a.conn == conn {
            MicState::Ready {
                device: a.device.clone(),
            }
        } else {
            MicState::Busy
        };
    }
    if g.opening.is_some_and(|c| c != conn) {
        return MicState::Busy;
    }
    match avail {
        MicAvailability::Ready(d) => MicState::Ready { device: d.clone() },
        MicAvailability::NoDevice => MicState::NoDevice,
        MicAvailability::Off => MicState::Off,
    }
}

/// 把麦克风状态告诉每一台声明了 `mic` 的主控端（各按自己的角度）。
async fn mic_broadcast(sh: &Arc<Shared>, avail: Option<MicAvailability>) {
    let Some(avail) = avail else { return };
    let hs: Vec<(usize, ControlHandle)> = sh
        .conns
        .lock()
        .expect("锁中毒")
        .iter()
        .filter_map(|(id, c)| c.control.as_ref().map(|(_, h)| (*id, h.clone())))
        .collect();
    for (id, h) in hs {
        h.mic_state(&mic_state_for(sh, id, &avail));
    }
}

/// 主控端要打开麦克风：没被别人占着、设备能用，就打开设备开始播放。结果用 `MicState` 告诉它。
async fn mic_on(sh: Arc<Shared>, conn: usize, peer: String, name: String, h: ControlHandle) {
    {
        let mut g = sh.mic.lock().expect("锁中毒");
        if let Some(a) = &g.active {
            let st = if a.conn == conn {
                MicState::Ready {
                    device: a.device.clone(),
                }
            } else {
                tracing::info!(
                    "[麦克风] 主控端「{name}」要打开麦克风，但「{}」正在用",
                    a.name
                );
                MicState::Busy
            };
            drop(g);
            h.mic_state(&st);
            return;
        }
        match g.opening {
            Some(c) if c == conn => return, // 已经在打开了
            Some(_) => {
                drop(g);
                h.mic_state(&MicState::Busy);
                return;
            }
            None => g.opening = Some(conn),
        }
    }
    let clear_opening = |sh: &Shared| {
        let mut g = sh.mic.lock().expect("锁中毒");
        if g.opening == Some(conn) {
            g.opening = None;
        }
    };
    let Some(be) = sh.cfg.mic.clone() else {
        clear_opening(&sh);
        h.mic_state(&MicState::NoDevice);
        return;
    };
    let avail = {
        let be = be.clone();
        tokio::task::spawn_blocking(move || be.availability()).await
    };
    let avail = match avail {
        Ok(MicAvailability::Ready(d)) => d,
        Ok(other) => {
            clear_opening(&sh);
            let st = match other {
                MicAvailability::Off => MicState::Off,
                _ => MicState::NoDevice,
            };
            tracing::info!(
                "[麦克风] 主控端「{name}」要打开麦克风，但本机{}",
                if st == MicState::Off {
                    "关掉了“允许对方使用麦克风”"
                } else {
                    "没有虚拟麦克风设备"
                }
            );
            h.mic_state(&st);
            return;
        }
        Err(_) => {
            clear_opening(&sh);
            h.mic_state(&MicState::NoDevice);
            return;
        }
    };
    let playout = Playout::new(crate::mic::jitter::DEFAULT_TARGET);
    let opened = {
        let p = playout.clone();
        tokio::task::spawn_blocking(move || be.open(p)).await
    };
    let out = match opened {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            clear_opening(&sh);
            tracing::warn!("[麦克风] 打不开「{avail}」：{e}");
            sh.events.emit(HostEvent::Warning(format!(
                "打不开虚拟麦克风设备「{avail}」：{e}"
            )));
            h.mic_state(&MicState::NoDevice);
            return;
        }
        Err(_) => {
            clear_opening(&sh);
            h.mic_state(&MicState::NoDevice);
            return;
        }
    };
    let device = out.device();
    let since = Instant::now();
    let unused = {
        let mut g = sh.mic.lock().expect("锁中毒");
        if g.opening != Some(conn) {
            // 打开期间对方关了麦克风或断开了：不用了。
            Some(out)
        } else {
            g.opening = None;
            g.active = Some(ActiveMic {
                conn,
                peer_id: peer.clone(),
                name: name.clone(),
                device: device.clone(),
                playout: playout.clone(),
                output: out,
                since,
            });
            None
        }
    };
    if let Some(out) = unused {
        drop_output(out).await;
        return;
    }
    tracing::info!("[麦克风] 主控端「{name}」打开了麦克风，声音放进「{device}」");
    sh.events.emit(HostEvent::MicStarted {
        peer_id: peer,
        name: name.clone(),
        device: device.clone(),
    });
    h.mic_state(&MicState::Ready { device });
    // 别的主控端：现在是“另一台设备正在用”。
    let avail = mic_availability(&sh).await;
    mic_broadcast(&sh, avail).await;
    // 开着期间每 30 秒在日志里记一次统计（只有帧数和丢包，没有声音内容）。
    let w = Arc::downgrade(&sh);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let Some(sh) = w.upgrade() else { return };
            let g = sh.mic.lock().expect("锁中毒");
            match &g.active {
                Some(a) if a.conn == conn && a.since == since => {
                    tracing::info!("[麦克风] 「{}」：{}", a.name, a.playout.stats().text());
                }
                _ => return,
            }
        }
    });
}

/// 停掉麦克风：`conn` 为 `Some` 时只停这条连接的（也取消正在为它打开的），为 `None` 时停掉正在播放的。
/// 立即停止播放、关闭设备，写日志、发事件。返回是否停了。
async fn mic_stop(sh: &Arc<Shared>, conn: Option<usize>, reason: &str) -> bool {
    let a = {
        let mut g = sh.mic.lock().expect("锁中毒");
        if let Some(c) = conn
            && g.opening == Some(c)
        {
            g.opening = None;
        }
        match (&g.active, conn) {
            (Some(a), Some(c)) if a.conn != c => None,
            (Some(_), _) => g.active.take(),
            (None, _) => None,
        }
    };
    let Some(a) = a else { return false };
    let stats = a.playout.stats();
    tracing::info!(
        "[麦克风] 「{}」的麦克风已停止（{reason}），开了 {:.0} 秒：{}",
        a.name,
        a.since.elapsed().as_secs_f64(),
        stats.text()
    );
    let (peer_id, name) = (a.peer_id.clone(), a.name.clone());
    drop_output(a.output).await;
    sh.events.emit(HostEvent::MicStopped {
        peer_id,
        name,
        reason: reason.to_string(),
    });
    true
}

/// 关闭播放设备（可能要等声卡或文件收尾，放到阻塞线程里）。
async fn drop_output(out: Box<dyn MicOutput>) {
    let _ = tokio::task::spawn_blocking(move || drop(out)).await;
}

/// 新来的连接是不是传文件的连接（从 ClientHello 里的 ALPN 判断）。
fn wants_xfer(incoming: &iroh::endpoint::Incoming) -> bool {
    incoming
        .decrypt()
        .and_then(|d| d.alpns())
        .is_some_and(|mut it| it.any(|a| a.is_ok_and(|a| &a[..] == vv_proto::ALPN_XFER)))
}

/// 服务一条传文件的连接（主控端打开的）：只认受信任、并且控制通道已经建好的主控端。
async fn serve_xfer(sh: Arc<Shared>, conn: Connection, cap: RateCap) {
    let Some(ft) = sh.cfg.transfer.clone() else {
        return;
    };
    let peer = peer_id(&conn);
    if sh.trust.get(&peer).is_none() {
        conn.close(close::NOT_TRUSTED.into(), b"not trusted");
        return;
    }
    // 主控端在自己的控制通道建好后才会来连，本机这边可能还差一点点才登记好。
    let mut registered = false;
    for _ in 0..50 {
        if ft.has_peer(&peer) {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !registered {
        conn.close(close::PROTOCOL.into(), b"no control channel");
        return;
    }
    let relayed = is_relayed(&conn, &sh.relays);
    let Some(epoch) = ft.attach_link(&peer, conn.clone(), cap, relayed) else {
        return;
    };
    watch_relayed(conn, sh.relays.clone(), move |r| {
        ft.set_link_relayed(&peer, epoch, r)
    })
    .await;
}
