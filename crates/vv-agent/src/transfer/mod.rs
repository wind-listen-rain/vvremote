//! 文件互传：远程控制连着的时候，两台电脑互相发文件（包括几个 GB 的大文件）。
//!
//! 这是一个相对独立的模块，对外的接口是 [`FileTransfer`]：
//!
//! - 告诉它接收文件夹、是否接收、经中转时的速度上限（[`TransferSettings`]）；
//! - 用 [`FileTransfer::send_file`] 把文件发给一个对方，用 [`FileTransfer::list`] 看进度，
//!   [`FileTransfer::cancel`] / [`FileTransfer::retry`] 取消、重试；
//! - 用 [`FileTransfer::set_listener`] 收事件（开始接收、收好了、失败……）。
//!
//! 连接部分由连接库接上（被控端、主控端的配置里各有一个 `transfer` 字段）：对方连上并声明了
//! `file_transfer` 功能时登记为一个“对方”，需要传的时候由主控端另开一条传文件的 QUIC 连接
//! （ALPN `vv/xfer/1`，见 [`vv_proto::transfer`]），交给这里使用。协议本身与画面、隧道无关。
//!
//! 要点：
//! - **单独的连接、让路的拥塞控制**（[`cc`]）：远程画面的数据报在另一条连接上，文件只用剩下的带宽；
//!   经服务器中转时另有速度上限（默认 [`DEFAULT_RELAY_LIMIT_MBPS`]），切到直连后自动解除。
//! - **流式读写**：读、写、算校验都在专用线程里按 1 MB 一块进行，内存占用与文件大小无关。
//! - **断点续传**：接收方先写临时文件（`.vvpart`）并定期记下已经写好的位置；同一个文件再发时，双方先核对
//!   已有那一段的 BLAKE3，一致才接着传，否则从头来。连接断开后重连上，没传完的自动接着传。
//! - **校验**：整个文件的 BLAKE3 一致才改成正式文件名；不一致删掉临时文件并报错。
//! - **安全**：对方给的文件名一律清理（[`name`]），只写在接收文件夹里，同名不覆盖；收到的文件只保存，
//!   不打开不执行，并加上“来自网络”的标记（[`sys::mark_from_network`]）。日志只记文件名和大小。

pub mod cc;
pub mod name;
pub mod partial;
mod recv;
mod send;
pub mod sys;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use iroh::endpoint::Connection;
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};

use crate::error::Error;
pub use cc::RateCap;

/// 经服务器中转时，默认的传文件速度上限（Mbps）。
///
/// 会合服务器的中转本身没有默认限速（`vv-server --relay-max-mbps` 默认不限），云主机按流量计费、带宽有限，
/// 画面在中转线路上实测能跑 20 Mbps 以上（2026-12-03 国内线路，干净速率至少 30 Mbps）。文件再占 8 Mbps
/// （1 MB/s），合计仍在这条线路实测的干净速率之内，也让一次传几个 GB 的流量可控。设置里可以改。
pub const DEFAULT_RELAY_LIMIT_MBPS: u32 = 8;

/// 数据块大小。
const CHUNK: usize = 1024 * 1024;
/// 断开后最多等多久重新连上（超过就算失败，可以手动重试）。
pub const WAIT_LIMIT: Duration = Duration::from_secs(180);
/// 向同一个对方请求打开传文件连接的最短间隔。
const LINK_REQUEST_GAP: Duration = Duration::from_secs(3);
/// 进度事件最多每隔多久发一次。
const UPDATE_GAP: Duration = Duration::from_millis(200);
/// 同一个对方同时在收的文件最多几个。
const MAX_INCOMING_PER_PEER: usize = 4;
/// 连接没断却接连出错时，同一个文件最多自动重试几次（中间有进展就重新数）。
const MAX_LIVE_RETRIES: u32 = 3;

/// 传文件的设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferSettings {
    /// 收到的文件放在哪里（不存在会自动创建）。
    pub receive_dir: PathBuf,
    /// 是否接收对方发来的文件（关掉时对方的发送入口不可用）。
    pub allow_receive: bool,
    /// 经服务器中转时的发送速度上限（字节/秒），0 为不限。直连时不限。
    pub relay_limit: u64,
}

impl Default for TransferSettings {
    fn default() -> Self {
        Self {
            receive_dir: sys::default_receive_dir(),
            allow_receive: true,
            relay_limit: mbps_to_bytes(DEFAULT_RELAY_LIMIT_MBPS),
        }
    }
}

/// Mbps → 字节/秒。
pub fn mbps_to_bytes(mbps: u32) -> u64 {
    u64::from(mbps) * 1_000_000 / 8
}

/// 一次传输的编号。
pub type TransferId = u64;

/// 方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// 本机发给对方。
    Send,
    /// 对方发给本机。
    Receive,
}

/// 一次传输的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    /// 排队等前面的文件传完。
    Queued,
    /// 在等连接（附说明，例如“连接断开了，恢复后自动继续”）。
    Waiting(String),
    /// 正在核对上次已经传过的部分。
    Checking,
    /// 正在传。
    Running,
    /// 完成（收到的文件已保存）。
    Done,
    /// 失败（附给人看的原因）。
    Failed(String),
    /// 取消了；`by_peer` 表示是对方取消的。
    Cancelled { by_peer: bool },
}

impl TransferState {
    /// 已经结束（完成、失败或取消）。
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Done | Self::Failed(_) | Self::Cancelled { .. })
    }
}

/// 一次传输的快照（界面显示用）。
#[derive(Debug, Clone, PartialEq)]
pub struct TransferInfo {
    pub id: TransferId,
    pub direction: Direction,
    pub peer_id: String,
    pub peer_name: String,
    /// 文件名（收到的文件保存时同名加了序号的，是最终的名字）。
    pub name: String,
    /// 发送：本机的源文件；接收：保存好的文件（完成后才有）。
    pub path: Option<PathBuf>,
    pub size: u64,
    /// 已经传好的字节数（对方确认收到并写入的）。
    pub done: u64,
    /// 最近几秒的速度（字节/秒）。
    pub speed: f64,
    /// 预计还要多久（正在传且速度不为 0 时才有）。
    pub eta: Option<Duration>,
    pub state: TransferState,
    /// 这一次是从哪里接着传的（0 表示从头）。
    pub resumed_from: u64,
    /// 正经服务器中转（速度可能受限）。
    pub relayed: bool,
}

impl TransferInfo {
    /// 失败或取消的发送可以重试。
    pub fn can_retry(&self) -> bool {
        self.direction == Direction::Send
            && matches!(
                self.state,
                TransferState::Failed(_) | TransferState::Cancelled { .. }
            )
    }
}

/// 事件。监听函数在连接库的任务里被调用，要尽快返回。
#[derive(Debug, Clone, PartialEq)]
pub enum TransferEvent {
    /// 列表或进度有变化（进度变化最多每 0.2 秒一次）。
    Updated,
    /// 开始接收一个文件（包括断开后接着收）。
    ReceiveStarted {
        id: TransferId,
        peer_name: String,
        name: String,
        size: u64,
    },
    /// 收好了一个文件。
    Received {
        id: TransferId,
        peer_name: String,
        path: PathBuf,
    },
    /// 发完了一个文件（对方已校验并保存）。
    Sent {
        id: TransferId,
        peer_name: String,
        name: String,
    },
    /// 失败了。
    Failed {
        id: TransferId,
        direction: Direction,
        name: String,
        reason: String,
    },
}

/// 一个连着的对方。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferPeer {
    pub peer_id: String,
    pub name: String,
    /// 对方现在接收文件（对方关了“允许接收文件”时为假）。
    pub accepts: bool,
    /// 与对方的连接正经服务器中转。
    pub relayed: bool,
}

/// 对方的控制通道（连接库实现；测试里可以用假的）。
pub(crate) trait PeerControl: Send + Sync {
    /// 告诉对方本端是否接收文件。
    fn send_recv_mode(&self, enabled: bool);
    /// 请求打开传文件的连接（主控端：自己去连；被控端：请主控端来连）。
    fn request_link(&self);
}

type Listener = Arc<dyn Fn(TransferEvent) + Send + Sync>;

/// 最近几秒的速度。
#[derive(Debug, Default, Clone)]
struct RateMeter {
    samples: VecDeque<(Instant, u64)>,
}

const RATE_WINDOW: Duration = Duration::from_secs(3);

impl RateMeter {
    fn reset(&mut self) {
        self.samples.clear();
    }

    fn push(&mut self, now: Instant, done: u64) {
        self.samples.push_back((now, done));
        while self.samples.len() > 2
            && self
                .samples
                .get(1)
                .is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    /// 截至 `now` 的速度（字节/秒）。很久没进展时为 0。
    fn speed(&self, now: Instant) -> f64 {
        let (Some((t0, d0)), Some((_, d1))) = (self.samples.front(), self.samples.back()) else {
            return 0.0;
        };
        let span = now.duration_since(*t0).as_secs_f64();
        if span < 0.3 {
            return 0.0;
        }
        (d1.saturating_sub(*d0)) as f64 / span
    }
}

pub(crate) struct Item {
    info: TransferInfo,
    meter: RateMeter,
    cancel: watch::Sender<bool>,
    /// 接收：认出“同一个文件”的键（发送方身份 + 临时文件指纹），对方重发时接着用这一项。
    key: Option<String>,
    /// 开始等连接的时刻。
    waiting_since: Option<Instant>,
}

struct Online {
    epoch: u64,
    ctl: Arc<dyn PeerControl>,
    accepts: bool,
    relayed: bool,
}

struct LinkSlot {
    epoch: u64,
    conn: Connection,
    cap: RateCap,
    relayed: bool,
}

#[derive(Default)]
struct Peer {
    name: String,
    online: Option<Online>,
    link: Option<LinkSlot>,
    last_request: Option<Instant>,
}

impl Peer {
    /// 现在是否经服务器中转：有传文件连接时看它的路径，否则看隧道的。
    fn relayed(&self) -> bool {
        match (&self.link, &self.online) {
            (Some(l), _) => l.relayed,
            (None, Some(o)) => o.relayed,
            _ => false,
        }
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    next_epoch: u64,
    items: Vec<Item>,
    peers: HashMap<String, Peer>,
    /// 正在跑发送队列的对方。
    pumps: HashSet<String>,
    last_update: Option<Instant>,
}

pub(crate) struct Inner {
    rt: Handle,
    settings: RwLock<TransferSettings>,
    state: Mutex<State>,
    listener: RwLock<Option<Listener>>,
    wake: Notify,
    sweeper: AtomicBool,
    /// 接收：每个临时文件一把锁，同一个文件同一时间只有一个接收任务在写（对方断线重发时，
    /// 旧的任务要先收好尾）。
    part_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 发完后多久没有任何进展算超时（毫秒；[`send::SAVED_TIMEOUT`]，测试里可以改短）。
    saved_timeout_ms: AtomicU64,
}

/// 连接还好好的却接连出错的次数（例如对方那边一直出问题）：试几次就算失败，不无休止地重试。
/// 对方确认的位置比以往都靠前，说明在往前走，重新数。
#[derive(Default)]
struct LiveRetries {
    id: TransferId,
    count: u32,
    /// 这个文件到过的最靠前的位置。
    best: u64,
}

impl LiveRetries {
    /// 又出错了一次，对方确认到了 `done`。返回是不是该放弃了。
    fn failed(&mut self, id: TransferId, done: u64) -> bool {
        if self.id != id {
            *self = Self {
                id,
                count: 0,
                best: 0,
            };
        }
        if done > self.best {
            self.best = done;
            self.count = 0;
        }
        self.count += 1;
        self.count > MAX_LIVE_RETRIES
    }
}

/// 文件互传。克隆开销很小；一个程序通常只建一个，被控端和主控端共用。
#[derive(Clone)]
pub struct FileTransfer {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for FileTransfer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileTransfer")
            .field("settings", &*self.inner.settings.read().expect("锁中毒"))
            .finish()
    }
}

impl FileTransfer {
    /// 在当前 tokio 运行时里创建（必须在运行时里调用）。
    pub fn new(settings: TransferSettings) -> Self {
        Self::with_runtime(settings, Handle::current())
    }

    /// 指定运行时创建（可以在运行时之外调用，例如界面线程）。
    pub fn with_runtime(settings: TransferSettings, rt: Handle) -> Self {
        let dir = settings.receive_dir.clone();
        rt.spawn_blocking(move || {
            let n = partial::clean_stale(&dir, partial::STALE_AFTER);
            if n > 0 {
                tracing::info!("[文件] 清掉了接收文件夹里 {n} 个很久没动的临时文件");
            }
        });
        Self {
            inner: Arc::new(Inner {
                rt,
                settings: RwLock::new(settings),
                state: Mutex::default(),
                listener: RwLock::new(None),
                wake: Notify::new(),
                sweeper: AtomicBool::new(false),
                part_locks: Mutex::default(),
                saved_timeout_ms: AtomicU64::new(send::SAVED_TIMEOUT.as_millis() as u64),
            }),
        }
    }

    /// 设置事件的监听函数（替换之前的）。
    pub fn set_listener(&self, f: impl Fn(TransferEvent) + Send + Sync + 'static) {
        *self.inner.listener.write().expect("锁中毒") = Some(Arc::new(f));
    }

    /// 测试用：数据发完后多久没有任何进展算超时（默认 120 秒）。
    #[doc(hidden)]
    pub fn debug_set_saved_timeout(&self, d: Duration) {
        self.inner
            .saved_timeout_ms
            .store(d.as_millis() as u64, Ordering::Relaxed);
    }

    pub fn settings(&self) -> TransferSettings {
        self.inner.settings.read().expect("锁中毒").clone()
    }

    /// 修改设置：是否接收的变化立即告诉连着的对方；速度上限立即作用于正在进行的传输。
    pub fn set_settings(&self, s: TransferSettings) {
        let old = {
            let mut cur = self.inner.settings.write().expect("锁中毒");
            std::mem::replace(&mut *cur, s.clone())
        };
        if old == s {
            return;
        }
        let st = self.inner.state.lock().expect("锁中毒");
        if old.allow_receive != s.allow_receive {
            tracing::info!(
                "[文件] 本机{}了“允许接收文件”，已告诉对方",
                if s.allow_receive { "打开" } else { "关闭" }
            );
            for p in st.peers.values() {
                if let Some(o) = &p.online {
                    o.ctl.send_recv_mode(s.allow_receive);
                }
            }
        }
        for p in st.peers.values() {
            if let Some(l) = &p.link {
                l.cap.set(cap_for(&s, l.relayed));
            }
        }
        drop(st);
        if old.receive_dir != s.receive_dir {
            let dir = s.receive_dir.clone();
            self.inner.rt.spawn_blocking(move || {
                partial::clean_stale(&dir, partial::STALE_AFTER);
            });
        }
        self.inner.emit(TransferEvent::Updated);
    }

    /// 连着的、能收发文件的对方。
    pub fn peers(&self) -> Vec<TransferPeer> {
        let st = self.inner.state.lock().expect("锁中毒");
        let mut v: Vec<TransferPeer> = st
            .peers
            .iter()
            .filter_map(|(id, p)| {
                p.online.as_ref().map(|o| TransferPeer {
                    peer_id: id.clone(),
                    name: p.name.clone(),
                    accepts: o.accepts,
                    relayed: p.relayed(),
                })
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name).then(a.peer_id.cmp(&b.peer_id)));
        v
    }

    /// 能不能现在给 `peer_id` 发文件：不能时返回原因（[`Error::NotConnected`]、
    /// [`Error::FileTransferUnsupported`]、[`Error::FileReceiveOff`]）。
    pub fn can_send_to(&self, peer_id: &str) -> Result<(), Error> {
        let st = self.inner.state.lock().expect("锁中毒");
        match st.peers.get(peer_id).and_then(|p| p.online.as_ref()) {
            None => Err(Error::FileTransferUnsupported),
            Some(o) if !o.accepts => Err(Error::FileReceiveOff),
            Some(_) => Ok(()),
        }
    }

    /// 把一个文件加入发给 `peer_id` 的队列。不是普通文件（例如文件夹）时返回 [`Error::NotAFile`]；
    /// 对方不在、不支持或不接收时返回相应的错误（见 [`FileTransfer::can_send_to`]）。
    pub fn send_file(&self, peer_id: &str, path: &Path) -> Result<TransferId, Error> {
        let fname = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let meta = std::fs::metadata(path)
            .map_err(|e| Error::Storage(format!("读不到「{fname}」：{e}")))?;
        if !meta.is_file() {
            return Err(Error::NotAFile { name: fname });
        }
        self.can_send_to(peer_id)?;
        let id = {
            let mut st = self.inner.state.lock().expect("锁中毒");
            st.next_id += 1;
            let id = st.next_id;
            let peer_name = st
                .peers
                .get(peer_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            let relayed = st.peers.get(peer_id).is_some_and(Peer::relayed);
            let (cancel, _) = watch::channel(false);
            st.items.push(Item {
                info: TransferInfo {
                    id,
                    direction: Direction::Send,
                    peer_id: peer_id.to_string(),
                    peer_name,
                    name: fname.clone(),
                    path: Some(path.to_path_buf()),
                    size: meta.len(),
                    done: 0,
                    speed: 0.0,
                    eta: None,
                    state: TransferState::Queued,
                    resumed_from: 0,
                    relayed,
                },
                meter: RateMeter::default(),
                cancel,
                key: None,
                waiting_since: None,
            });
            id
        };
        tracing::info!("[文件] 排队发送「{fname}」（{}）", human_bytes(meta.len()));
        self.inner.ensure_pump(peer_id);
        self.inner.emit(TransferEvent::Updated);
        Ok(id)
    }

    /// 取消一次传输（发送或接收都可以；对方会收到“对方取消了”）。已收到的部分保留，同一个文件再发时接着传。
    pub fn cancel(&self, id: TransferId) {
        let mut st = self.inner.state.lock().expect("锁中毒");
        let Some(it) = st.items.iter_mut().find(|i| i.info.id == id) else {
            return;
        };
        match &it.info.state {
            TransferState::Queued | TransferState::Waiting(_) => {
                it.info.state = TransferState::Cancelled { by_peer: false };
                it.waiting_since = None;
                let _ = it.cancel.send(true);
                tracing::info!("[文件] 取消了「{}」", it.info.name);
            }
            TransferState::Checking | TransferState::Running => {
                let _ = it.cancel.send(true);
            }
            _ => return,
        }
        drop(st);
        self.inner.wake.notify_waiters();
        self.inner.emit(TransferEvent::Updated);
    }

    /// 重试失败或取消了的发送（从已经传好的地方接着传）。
    pub fn retry(&self, id: TransferId) {
        let peer = {
            let mut st = self.inner.state.lock().expect("锁中毒");
            let Some(it) = st.items.iter_mut().find(|i| i.info.id == id) else {
                return;
            };
            if !it.info.can_retry() {
                return;
            }
            it.info.state = TransferState::Queued;
            it.info.speed = 0.0;
            it.meter.reset();
            let (cancel, _) = watch::channel(false);
            it.cancel = cancel;
            it.info.peer_id.clone()
        };
        self.inner.ensure_pump(&peer);
        self.inner.emit(TransferEvent::Updated);
    }

    /// 从列表里去掉一个已经结束的传输。
    pub fn dismiss(&self, id: TransferId) {
        let mut st = self.inner.state.lock().expect("锁中毒");
        st.items
            .retain(|i| !(i.info.id == id && i.info.state.is_finished()));
        drop(st);
        self.inner.emit(TransferEvent::Updated);
    }

    /// 去掉所有已经结束的传输。
    pub fn clear_finished(&self) {
        let mut st = self.inner.state.lock().expect("锁中毒");
        st.items.retain(|i| !i.info.state.is_finished());
        drop(st);
        self.inner.emit(TransferEvent::Updated);
    }

    /// 所有传输（按加入的先后）。
    pub fn list(&self) -> Vec<TransferInfo> {
        let now = Instant::now();
        let st = self.inner.state.lock().expect("锁中毒");
        st.items
            .iter()
            .map(|i| {
                let mut info = i.info.clone();
                if matches!(info.state, TransferState::Running) {
                    info.speed = i.meter.speed(now);
                    info.eta = (info.speed > 1.0).then(|| {
                        Duration::from_secs_f64(
                            info.size.saturating_sub(info.done) as f64 / info.speed,
                        )
                    });
                } else {
                    info.speed = 0.0;
                    info.eta = None;
                }
                info
            })
            .collect()
    }

    /// 一次传输的快照。
    pub fn get(&self, id: TransferId) -> Option<TransferInfo> {
        self.list().into_iter().find(|i| i.id == id)
    }

    // ---------------- 给连接库用的 ----------------

    /// 对方的控制通道建好了（对方声明了 `file_transfer`）。返回的守卫被丢弃时（控制通道结束）对方下线。
    pub(crate) fn add_peer(
        &self,
        peer_id: &str,
        name: &str,
        ctl: Arc<dyn PeerControl>,
        relayed: bool,
    ) -> PeerGuard {
        let allow = self.inner.settings.read().expect("锁中毒").allow_receive;
        ctl.send_recv_mode(allow);
        let epoch = {
            let mut st = self.inner.state.lock().expect("锁中毒");
            st.next_epoch += 1;
            let epoch = st.next_epoch;
            let p = st.peers.entry(peer_id.to_string()).or_default();
            p.name = name.to_string();
            if let Some(old) = p.link.take() {
                old.conn.close(0u32.into(), b"peer reconnected");
            }
            p.online = Some(Online {
                epoch,
                ctl,
                accepts: false,
                relayed,
            });
            for it in st.items.iter_mut().filter(|i| i.info.peer_id == peer_id) {
                it.info.peer_name = name.to_string();
            }
            epoch
        };
        tracing::info!("[文件] 「{name}」可以互传文件了");
        self.inner.ensure_pump(peer_id);
        self.inner.ensure_sweeper();
        self.inner.wake.notify_waiters();
        self.inner.emit(TransferEvent::Updated);
        PeerGuard {
            inner: Arc::downgrade(&self.inner),
            peer: peer_id.to_string(),
            epoch,
        }
    }

    /// 对方告诉了它是否接收文件。
    pub(crate) fn set_peer_accepts(&self, peer_id: &str, epoch: u64, accepts: bool) {
        let mut st = self.inner.state.lock().expect("锁中毒");
        let Some(p) = st.peers.get_mut(peer_id) else {
            return;
        };
        let name = p.name.clone();
        if let Some(o) = p.online.as_mut().filter(|o| o.epoch == epoch) {
            if o.accepts != accepts {
                tracing::info!(
                    "[文件] 「{name}」{}接收文件",
                    if accepts { "现在" } else { "不再" }
                );
            }
            o.accepts = accepts;
        }
        drop(st);
        self.inner.wake.notify_waiters();
        self.inner.emit(TransferEvent::Updated);
    }

    /// 与对方的隧道连接换了路径（界面提示“经服务器中转”用；传文件连接自己的路径另见 [`FileTransfer::set_link_relayed`]）。
    pub(crate) fn set_peer_relayed(&self, peer_id: &str, relayed: bool) {
        let mut st = self.inner.state.lock().expect("锁中毒");
        if let Some(o) = st.peers.get_mut(peer_id).and_then(|p| p.online.as_mut()) {
            o.relayed = relayed;
        }
        drop(st);
        self.inner.emit(TransferEvent::Updated);
    }

    /// 这个对方现在是否在线（控制通道建着、声明了文件互传）。
    pub(crate) fn has_peer(&self, peer_id: &str) -> bool {
        let st = self.inner.state.lock().expect("锁中毒");
        st.peers.get(peer_id).is_some_and(|p| p.online.is_some())
    }

    /// 传文件的连接建好了。`cap` 是这条连接拥塞控制用的速度上限（由这里按路径设置）。返回连接的编号。
    pub(crate) fn attach_link(
        &self,
        peer_id: &str,
        conn: Connection,
        cap: RateCap,
        relayed: bool,
    ) -> Option<u64> {
        let settings = self.settings();
        let epoch = {
            let mut st = self.inner.state.lock().expect("锁中毒");
            st.next_epoch += 1;
            let epoch = st.next_epoch;
            let Some(p) = st.peers.get_mut(peer_id).filter(|p| p.online.is_some()) else {
                conn.close(0u32.into(), b"no such peer");
                return None;
            };
            cap.set(cap_for(&settings, relayed));
            if let Some(old) = p.link.replace(LinkSlot {
                epoch,
                conn: conn.clone(),
                cap,
                relayed,
            }) {
                old.conn.close(0u32.into(), b"replaced");
            }
            tracing::info!(
                "[文件] 与「{}」的传文件连接已建立（{}）",
                p.name,
                if relayed {
                    "经服务器中转"
                } else {
                    "直连"
                }
            );
            for it in st
                .items
                .iter_mut()
                .filter(|i| i.info.peer_id == peer_id && !i.info.state.is_finished())
            {
                it.info.relayed = relayed;
            }
            epoch
        };
        let inner = self.inner.clone();
        let peer = peer_id.to_string();
        self.inner.rt.spawn(async move {
            loop {
                match conn.accept_bi().await {
                    Ok((send, recv)) => {
                        let inner = inner.clone();
                        let peer = peer.clone();
                        tokio::spawn(recv::serve_stream(inner, peer, epoch, send, recv));
                    }
                    Err(e) => {
                        tracing::info!("[文件] 传文件连接已关闭：{e}");
                        break;
                    }
                }
            }
            inner.link_closed(&peer, epoch);
        });
        self.inner.wake.notify_waiters();
        self.inner.emit(TransferEvent::Updated);
        Some(epoch)
    }

    /// 传文件连接换了路径：经中转时按设置限速，直连时不限。
    pub(crate) fn set_link_relayed(&self, peer_id: &str, epoch: u64, relayed: bool) {
        let settings = self.settings();
        let mut st = self.inner.state.lock().expect("锁中毒");
        if let Some(l) = st
            .peers
            .get_mut(peer_id)
            .and_then(|p| p.link.as_mut())
            .filter(|l| l.epoch == epoch)
        {
            if l.relayed != relayed {
                tracing::info!(
                    "[文件] 传文件连接改走{}，速度上限{}",
                    if relayed { "服务器中转" } else { "直连" },
                    match cap_for(&settings, relayed) {
                        0 => "解除".to_string(),
                        c => format!("设为 {:.1} Mbps", c as f64 * 8.0 / 1e6),
                    }
                );
            }
            l.relayed = relayed;
            l.cap.set(cap_for(&settings, relayed));
        }
        for it in st
            .items
            .iter_mut()
            .filter(|i| i.info.peer_id == peer_id && !i.info.state.is_finished())
        {
            it.info.relayed = relayed;
        }
        drop(st);
        self.inner.emit(TransferEvent::Updated);
    }
}

fn cap_for(s: &TransferSettings, relayed: bool) -> u64 {
    if relayed { s.relay_limit } else { 0 }
}

/// 对方在线期间持有；丢弃时对方下线（关闭传文件的连接，正在进行的传输转为等待重连）。
pub(crate) struct PeerGuard {
    inner: Weak<Inner>,
    peer: String,
    epoch: u64,
}

impl PeerGuard {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for PeerGuard {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut st = inner.state.lock().expect("锁中毒");
        if let Some(p) = st.peers.get_mut(&self.peer)
            && p.online.as_ref().is_some_and(|o| o.epoch == self.epoch)
        {
            p.online = None;
            if let Some(l) = p.link.take() {
                l.conn.close(0u32.into(), b"peer gone");
            }
            tracing::info!("[文件] 「{}」已断开", p.name);
        }
        drop(st);
        inner.wake.notify_waiters();
        inner.emit(TransferEvent::Updated);
    }
}

/// 取到的传文件连接。
#[derive(Clone)]
pub(crate) struct Link {
    pub conn: Connection,
}

/// 等连接的结果。
enum LinkWait {
    Ready(Link),
    Cancelled,
    GaveUp(String),
}

/// 一次发送或接收的结局。
#[derive(Debug)]
pub(crate) enum Outcome {
    Done,
    /// 连接出了问题，等重连后接着传。
    Retry(String),
    Failed(String),
    Cancelled {
        by_peer: bool,
    },
}

impl Inner {
    pub(crate) fn emit(&self, e: TransferEvent) {
        if matches!(e, TransferEvent::Updated) {
            let now = Instant::now();
            let mut st = self.state.lock().expect("锁中毒");
            st.last_update = Some(now);
        }
        let l = self.listener.read().expect("锁中毒").clone();
        if let Some(l) = l {
            l(e);
        }
    }

    /// 进度有变化：最多每 [`UPDATE_GAP`] 发一次 `Updated`。
    fn emit_progress(&self) {
        let due = {
            let st = self.state.lock().expect("锁中毒");
            st.last_update.is_none_or(|t| t.elapsed() >= UPDATE_GAP)
        };
        if due {
            self.emit(TransferEvent::Updated);
        }
    }

    pub(crate) fn settings(&self) -> TransferSettings {
        self.settings.read().expect("锁中毒").clone()
    }

    /// 修改一项。
    pub(crate) fn with_item<T>(&self, id: TransferId, f: impl FnOnce(&mut Item) -> T) -> Option<T> {
        let mut st = self.state.lock().expect("锁中毒");
        st.items.iter_mut().find(|i| i.info.id == id).map(f)
    }

    pub(crate) fn set_state(&self, id: TransferId, s: TransferState) {
        self.with_item(id, |it| {
            if matches!(s, TransferState::Running)
                && !matches!(it.info.state, TransferState::Running)
            {
                it.meter.reset();
                it.meter.push(Instant::now(), it.info.done);
            }
            it.waiting_since = match &s {
                TransferState::Waiting(_) => it.waiting_since.or(Some(Instant::now())),
                _ => None,
            };
            it.info.state = s;
        });
        self.emit(TransferEvent::Updated);
    }

    pub(crate) fn progress(&self, id: TransferId, done: u64) {
        self.with_item(id, |it| {
            it.info.done = done.min(it.info.size);
            it.meter.push(Instant::now(), it.info.done);
        });
        self.emit_progress();
    }

    /// 这一项的取消信号。
    pub(crate) fn cancel_rx(&self, id: TransferId) -> Option<watch::Receiver<bool>> {
        self.with_item(id, |it| it.cancel.subscribe())
    }

    /// 某个临时文件的锁。
    pub(crate) fn part_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut m = self.part_locks.lock().expect("锁中毒");
        m.retain(|_, l| Arc::strong_count(l) > 1);
        m.entry(key.to_string()).or_default().clone()
    }

    pub(crate) fn peer_name(&self, peer: &str) -> String {
        let st = self.state.lock().expect("锁中毒");
        st.peers
            .get(peer)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    }

    fn link_closed(&self, peer: &str, epoch: u64) {
        let mut st = self.state.lock().expect("锁中毒");
        if let Some(p) = st.peers.get_mut(peer)
            && p.link.as_ref().is_some_and(|l| l.epoch == epoch)
        {
            p.link = None;
        }
        drop(st);
        self.wake.notify_waiters();
    }

    /// 有发送排队时确保这个对方的发送队列在跑。
    fn ensure_pump(self: &Arc<Self>, peer: &str) {
        let start = {
            let mut st = self.state.lock().expect("锁中毒");
            let pending = st.items.iter().any(|i| {
                i.info.direction == Direction::Send
                    && i.info.peer_id == peer
                    && matches!(
                        i.info.state,
                        TransferState::Queued | TransferState::Waiting(_)
                    )
            });
            pending && st.pumps.insert(peer.to_string())
        };
        if start {
            let inner = self.clone();
            let peer = peer.to_string();
            self.rt.spawn(async move { inner.pump(peer).await });
        }
        self.ensure_sweeper();
    }

    /// 定期把等太久的接收项标成失败。
    pub(crate) fn ensure_sweeper(self: &Arc<Self>) {
        if self.sweeper.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        self.rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let Some(inner) = weak.upgrade() else { return };
                let mut failed = Vec::new();
                {
                    let mut st = inner.state.lock().expect("锁中毒");
                    for it in st.items.iter_mut().filter(|i| {
                        i.info.direction == Direction::Receive
                            && i.waiting_since.is_some_and(|t| t.elapsed() > WAIT_LIMIT)
                    }) {
                        let why =
                            "连接断开了，没收完（已收到的部分会保留，对方再发这个文件时接着传）";
                        it.info.state = TransferState::Failed(why.into());
                        it.waiting_since = None;
                        failed.push((it.info.id, it.info.name.clone(), why.to_string()));
                    }
                }
                let any = !failed.is_empty();
                for (id, name, reason) in failed {
                    inner.emit(TransferEvent::Failed {
                        id,
                        direction: Direction::Receive,
                        name,
                        reason,
                    });
                }
                if any {
                    inner.emit(TransferEvent::Updated);
                }
            }
        });
    }

    /// 一个对方的发送队列：一次发一个文件，按加入的先后。
    async fn pump(self: Arc<Self>, peer: String) {
        let mut live_retries = LiveRetries::default();
        loop {
            let next = {
                let mut st = self.state.lock().expect("锁中毒");
                let next = st
                    .items
                    .iter()
                    .find(|i| {
                        i.info.direction == Direction::Send
                            && i.info.peer_id == peer
                            && matches!(
                                i.info.state,
                                TransferState::Queued | TransferState::Waiting(_)
                            )
                    })
                    .map(|i| i.info.id);
                if next.is_none() {
                    st.pumps.remove(&peer);
                }
                next
            };
            let Some(id) = next else { return };
            let link = match self.wait_link(&peer, id).await {
                LinkWait::Ready(l) => l,
                LinkWait::Cancelled => continue,
                LinkWait::GaveUp(why) => {
                    self.finish(id, Outcome::Failed(why));
                    continue;
                }
            };
            let conn = link.conn.clone();
            let outcome = send::run(&self, id, &peer, link).await;
            let give_up =
                matches!(outcome, Outcome::Retry(_)) && conn.close_reason().is_none() && {
                    let done = self.with_item(id, |it| it.info.done).unwrap_or(0);
                    live_retries.failed(id, done)
                };
            match outcome {
                Outcome::Retry(why) if give_up => {
                    self.finish(id, Outcome::Failed(format!("传输一再中断（{why}）")));
                }
                Outcome::Retry(why) => {
                    tracing::info!("[文件] 发送中断：{why}，恢复连接后自动继续");
                    self.set_state(
                        id,
                        TransferState::Waiting("连接断开了，恢复后自动继续".into()),
                    );
                    // 稍等一下，避免连接刚断时反复重试。
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                o => self.finish(id, o),
            }
        }
    }

    /// 一项结束：改状态、发事件。
    pub(crate) fn finish(&self, id: TransferId, o: Outcome) {
        let Some((dir, name, peer_name, path)) = self.with_item(id, |it| {
            it.waiting_since = None;
            it.info.state = match &o {
                Outcome::Done => {
                    it.info.done = it.info.size;
                    TransferState::Done
                }
                Outcome::Failed(why) | Outcome::Retry(why) => TransferState::Failed(why.clone()),
                Outcome::Cancelled { by_peer } => TransferState::Cancelled { by_peer: *by_peer },
            };
            (
                it.info.direction,
                it.info.name.clone(),
                it.info.peer_name.clone(),
                it.info.path.clone(),
            )
        }) else {
            return;
        };
        match o {
            Outcome::Done => match dir {
                Direction::Send => self.emit(TransferEvent::Sent {
                    id,
                    peer_name,
                    name,
                }),
                Direction::Receive => self.emit(TransferEvent::Received {
                    id,
                    peer_name,
                    path: path.unwrap_or_default(),
                }),
            },
            Outcome::Failed(reason) | Outcome::Retry(reason) => self.emit(TransferEvent::Failed {
                id,
                direction: dir,
                name,
                reason,
            }),
            Outcome::Cancelled { .. } => {}
        }
        self.emit(TransferEvent::Updated);
    }

    /// 等到能用的传文件连接（需要时请求打开）。
    async fn wait_link(&self, peer: &str, id: TransferId) -> LinkWait {
        let Some(mut cancel) = self.cancel_rx(id) else {
            return LinkWait::Cancelled;
        };
        loop {
            if *cancel.borrow() {
                // 排队或等待中被取消：cancel() 已经改好状态。
                return LinkWait::Cancelled;
            }
            let (link, request, waiting) = {
                let mut st = self.state.lock().expect("锁中毒");
                let since = st
                    .items
                    .iter()
                    .find(|i| i.info.id == id)
                    .and_then(|i| i.waiting_since);
                let p = st.peers.entry(peer.to_string()).or_default();
                match (&p.online, &p.link) {
                    (Some(_), Some(l)) => (
                        Some(Link {
                            conn: l.conn.clone(),
                        }),
                        None,
                        None,
                    ),
                    (Some(o), None) => {
                        let due = p
                            .last_request
                            .is_none_or(|t| t.elapsed() >= LINK_REQUEST_GAP);
                        let req = due.then(|| {
                            p.last_request = Some(Instant::now());
                            o.ctl.clone()
                        });
                        (None, req, Some(("正在建立传文件的连接…", since)))
                    }
                    (None, _) => (None, None, Some(("等待重新连上对方…", since))),
                }
            };
            if let Some(l) = link {
                return LinkWait::Ready(l);
            }
            if let Some(ctl) = request {
                ctl.request_link();
            }
            if let Some((text, since)) = waiting {
                if since.is_some_and(|t| t.elapsed() > WAIT_LIMIT) {
                    return LinkWait::GaveUp("连接断开了，没能继续（可以点“重试”接着传）".into());
                }
                // 已经在等（例如“连接断开了，恢复后自动继续”）就保留原来的说明和开始等的时刻。
                let waiting_already = self
                    .with_item(id, |it| matches!(it.info.state, TransferState::Waiting(_)))
                    .unwrap_or(true);
                if !waiting_already {
                    self.set_state(id, TransferState::Waiting(text.into()));
                }
            }
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                _ = cancel.changed() => {}
            }
        }
    }
}

/// 给人看的字节数，例如“1.5 GB”“320 KB”。
pub fn human_bytes(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f < K {
        format!("{n} 字节")
    } else if f < K * K {
        format!("{:.0} KB", f / K)
    } else if f < K * K * K {
        format!("{:.1} MB", f / K / K)
    } else {
        format!("{:.2} GB", f / K / K / K)
    }
}

/// 读写文件的块大小（给 send/recv 用）。
pub(crate) const fn chunk_size() -> usize {
    CHUNK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_retries_give_up_only_without_progress() {
        let mut r = LiveRetries::default();
        // 每次都比上次靠前：一直重试下去。
        for k in 1..20u64 {
            assert!(!r.failed(7, k * 1000));
        }
        // 停在原地：第 4 次放弃（最后一次有进展的失败算第 1 次）。
        assert!(!r.failed(7, 19_000));
        assert!(!r.failed(7, 5_000), "退回去的不算进展");
        assert!(r.failed(7, 19_000));
        // 换了文件重新数；从没有进展的也是第 4 次放弃。
        assert_eq!(
            (0..4).map(|_| r.failed(8, 0)).collect::<Vec<_>>(),
            [false, false, false, true]
        );
    }

    #[test]
    fn rate_meter_and_bytes() {
        let mut m = RateMeter::default();
        let t = Instant::now();
        m.push(t, 0);
        m.push(t + Duration::from_secs(1), 1_000_000);
        let s = m.speed(t + Duration::from_secs(1));
        assert!((s - 1_000_000.0).abs() < 1.0, "{s}");
        // 很久没进展：速度降下来。
        assert!(m.speed(t + Duration::from_secs(10)) < 200_000.0);
        assert_eq!(human_bytes(512), "512 字节");
        assert_eq!(human_bytes(1536), "2 KB");
        assert_eq!(human_bytes(300 * 1024 * 1024), "300.0 MB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.00 GB");
        assert_eq!(mbps_to_bytes(8), 1_000_000);
    }
}
