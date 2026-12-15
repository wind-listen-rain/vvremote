//! 控制通道：隧道连接上一条长期存在的双向流，传递小的版本化消息（见 [`vv_proto::session::ControlMsg`]）。
//!
//! - 打开后双方先交换 `Hello`（协议版本、设备名称、被控端的 Sunshine 基准端口）；
//! - 主控端可以发 `SunshinePin`，被控端交给应用提供的回调，回 `SunshinePinResult`；
//! - 双方每 [`PING_INTERVAL`] 发一次 `Ping`，超过 [`DEAD_AFTER`] 没收到任何消息就认为对方已失联；
//! - 正常退出前发 `Goodbye`。
//! - 双方都声明了 `link_report` 时，每秒互报一次发送计数，各自算出“对方发来的数据报”的送达率；
//! - 被控端声明了 `probe` 时，主控端可以请求测速（见 [`crate::probe`]）；
//! - 被控端声明了 `pace` 时，主控端可以请它平滑发送画面数据（`PaceSet`，见 [`crate::pacer`]）；
//! - 新版本双方互报本机网络情况（`NetInfo`，见 [`crate::netcheck`]），只用于日志和提示；旧版本会忽略。
//! - 被控端声明了 `keymap` 时，主控端可以请它换键位方案（`KeymapSet`，回 `KeymapResult`）。
//! - 双方都声明了 `clipboard_text` 时，互相告诉剪贴板同步的开关（`ClipboardMode`），开着的一方才会收到
//!   对方复制的文字（`ClipboardText`，分段发送），见 [`crate::clipboard`]。
//! - 主控端声明了 `input_state` 时，被控端告诉它本机的键盘鼠标是否被系统拦住（`InputState`）。
//! - 双方都声明了 `mic` 时，主控端用 `MicMode` 开关麦克风，被控端用 `MicState` 告诉它现在能不能用，见 [`crate::mic`]。
//! - 被控端声明了 `extend_display` 时，主控端可以请它当副屏（`ExtendStart`，回 `ExtendResult`；不用了发 `ExtendStop`）。
//!
//! 只依赖通用的异步读写接口，不依赖 iroh。

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use vv_proto::session::{
    CONTROL_VERSION, ControlMsg, extend_state, features, input_block, keymap_reason, sanitize_name,
    sunshine_pin_valid,
};

use crate::clipboard::{Assembler, ClipboardSync, PeerSink, split_chunks};
use crate::error::Error;
use crate::mic::MicState;
use crate::pairing::{read_msg, write_msg};
use crate::probe::{ProbeJob, ProbePlan, ProbeSent, SustainPlan};
use crate::stats::{LinkCounters, LinkQuality};
use crate::transfer::{FileTransfer, PeerControl};

/// 保活间隔。
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
/// 多久没收到任何消息就认为对方失联。
pub const DEAD_AFTER: Duration = Duration::from_secs(20);
/// 等待 Hello 的时间上限。
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// 等待 Sunshine PIN 结果的时间上限（被控端回调本身最多 25 秒）。
pub const PIN_TIMEOUT: Duration = Duration::from_secs(30);
const PIN_HANDLER_TIMEOUT: Duration = Duration::from_secs(25);

/// 处理 Sunshine PIN 的回调（参数：PIN、客户端名称）。
pub(crate) type PinFn = Arc<
    dyn Fn(String, String) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// 处理测速和持续发送测试请求的回调（被控端）：参数是测速号、任务、停止信号；返回每档（每秒）发出的包数。
pub(crate) type ProbeFn = Arc<
    dyn Fn(u32, ProbeJob, watch::Receiver<bool>) -> Pin<Box<dyn Future<Output = ProbeSent> + Send>>
        + Send
        + Sync,
>;

/// 设置平滑发送速率的回调（被控端）：参数是 kbps，0 为关闭。
pub(crate) type PaceFn = Arc<dyn Fn(u32) + Send + Sync>;

/// 收到对方网络情况的回调。
pub(crate) type NetInfoFn = Arc<dyn Fn(crate::netcheck::PeerNetwork) + Send + Sync>;

/// 处理键位方案请求的回调（被控端）：参数是方案名，返回结果。
pub(crate) type KeymapFn =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = KeymapReply> + Send>> + Send + Sync>;

/// 收到被控端键盘鼠标状态的回调（主控端）。
pub(crate) type InputStateFn = Arc<dyn Fn(Option<InputBlock>) + Send + Sync>;

/// 处理副屏请求的回调（被控端）：参数是请求的模式，返回结果。
pub(crate) type ExtendFn =
    Arc<dyn Fn(ExtendMode) -> Pin<Box<dyn Future<Output = ExtendReply> + Send>> + Send + Sync>;

/// 收到主控端“不再当副屏”的回调（被控端）。
pub(crate) type ExtendStopFn = Arc<dyn Fn() + Send + Sync>;

/// 收到主控端开关麦克风的回调（被控端）。
pub(crate) type MicModeFn = Arc<dyn Fn(bool) + Send + Sync>;

/// 收到被控端麦克风状态的回调（主控端）。
pub(crate) type MicStateFn = Arc<dyn Fn(MicState) + Send + Sync>;

/// 被控端的键盘鼠标为什么被系统拦住（远程的操作暂时不起作用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputBlock {
    /// 最前面的窗口属于权限更高（管理员）的程序。
    ElevatedWindow,
    /// 屏幕上正在显示权限确认框、锁屏或登录界面。
    SecureDesktop,
    /// 对方说受阻了，但本版本不认识它说的原因（对方版本更新）。
    Unknown,
}

impl InputBlock {
    /// 线上的写法（见 [`vv_proto::session::input_block`]）；`None` 是“没有受阻”。
    pub fn wire(b: Option<InputBlock>) -> &'static str {
        match b {
            None => input_block::NONE,
            Some(InputBlock::ElevatedWindow) => input_block::ELEVATED,
            Some(InputBlock::SecureDesktop) => input_block::SECURE_DESKTOP,
            // 不会由本版本发出；万一发了，按“原因不明的受阻”。
            Some(InputBlock::Unknown) => "unknown",
        }
    }

    /// 读线上的写法：`none` 是没有受阻，不认识的值是 [`InputBlock::Unknown`]。
    pub fn from_wire(s: &str) -> Option<InputBlock> {
        match s {
            input_block::NONE => None,
            input_block::ELEVATED => Some(InputBlock::ElevatedWindow),
            input_block::SECURE_DESKTOP => Some(InputBlock::SecureDesktop),
            _ => Some(InputBlock::Unknown),
        }
    }
}

/// 被控端处理一次键位方案请求最多多久（可能要重启画面服务，失败时还要恢复原来的方案再重启一次）。
pub const KEYMAP_HANDLER_TIMEOUT: Duration = Duration::from_secs(200);

/// 被控端对键位方案请求的回复。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeymapReply {
    /// 是否已按请求的方案处理按键。
    pub applied: bool,
    /// 没应用时的原因代码（见 [`vv_proto::session::keymap_reason`]）。
    pub reason: Option<String>,
    /// 给人看的说明。
    pub message: Option<String>,
}

impl KeymapReply {
    /// 已应用。
    pub fn applied() -> Self {
        Self {
            applied: true,
            reason: None,
            message: None,
        }
    }

    /// 没应用：原因代码和说明。
    pub fn refused(reason: &str, message: impl Into<String>) -> Self {
        Self {
            applied: false,
            reason: Some(reason.to_string()),
            message: Some(message.into()),
        }
    }

    /// 没应用的原因是“另一台设备正在使用”。
    pub fn is_busy(&self) -> bool {
        !self.applied && self.reason.as_deref() == Some(keymap_reason::BUSY)
    }
}

/// 被控端处理一次副屏请求最多多久（建屏、重启画面服务，失败时还要恢复原样再重启一次）。
pub const EXTEND_HANDLER_TIMEOUT: Duration = Duration::from_secs(200);

/// 副屏的模式：分辨率（像素）和帧率。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtendMode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl ExtendMode {
    /// 例如“1920×1080 · 60 帧”。
    pub fn label(&self) -> String {
        format!("{}×{} · {} 帧", self.width, self.height, self.fps)
    }
}

/// 副屏请求的结果（`state` 见 [`vv_proto::session::extend_state`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtendReply {
    /// 结果代码。
    pub state: String,
    /// `ready` 时是实际的模式，否则是请求的模式。
    pub mode: ExtendMode,
    /// 给人看的说明。
    pub message: Option<String>,
}

impl ExtendReply {
    /// 已准备好，实际模式是 `mode`。
    pub fn ready(mode: ExtendMode) -> Self {
        Self {
            state: extend_state::READY.into(),
            mode,
            message: None,
        }
    }

    /// 没准备好：原因代码和说明。
    pub fn refused(state: &str, mode: ExtendMode, message: impl Into<String>) -> Self {
        Self {
            state: state.to_string(),
            mode,
            message: Some(message.into()),
        }
    }

    /// 是否准备好了。
    pub fn is_ready(&self) -> bool {
        self.state == extend_state::READY
    }
}

/// 发送计数报告的间隔。
pub const LINK_REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// 送达率取最近几次报告的合计。
const LINK_WINDOW: usize = 3;
/// 每分钟最多接受几次测速请求（持续发送测试也算）。
const PROBES_PER_MINUTE: usize = 6;

/// 本端支持的全部可选功能。
pub(crate) fn all_features() -> Vec<String> {
    vec![
        features::PROBE.into(),
        features::LINK_REPORT.into(),
        features::SUSTAIN.into(),
        features::PACE.into(),
        features::KEYMAP.into(),
        features::INPUT_STATE.into(),
    ]
}

/// 本端声明的功能：全部固定的功能，加上剪贴板（有剪贴板同步时）、文件互传（有文件互传时）、麦克风（有麦克风时）、
/// 副屏（被控端能处理副屏请求时）。
pub(crate) fn my_features(clipboard: bool, transfer: bool, mic: bool, extend: bool) -> Vec<String> {
    let mut v = all_features();
    if clipboard {
        v.push(features::CLIPBOARD.into());
    }
    if transfer {
        v.push(features::FILE_TRANSFER.into());
    }
    if mic {
        v.push(features::MIC.into());
    }
    if extend {
        v.push(features::EXTEND_DISPLAY.into());
    }
    v
}

/// 对方的 Hello。
#[derive(Debug, Clone)]
pub(crate) struct PeerHello {
    pub device_name: String,
    pub sunshine_base_port: Option<u16>,
    pub features: Vec<String>,
}

async fn read_hello<R: AsyncRead + Unpin>(r: &mut R) -> Result<PeerHello, Error> {
    match tokio::time::timeout(HELLO_TIMEOUT, read_msg::<_, ControlMsg>(r)).await {
        Err(_) => Err(Error::Timeout),
        Ok(Err(e)) => Err(Error::Network(e.to_string())),
        Ok(Ok(None)) => Err(Error::Network("对方关闭了控制通道".into())),
        Ok(Ok(Some(ControlMsg::Hello {
            version,
            device_name,
            sunshine_base_port,
            features,
        }))) => {
            if version != CONTROL_VERSION {
                return Err(Error::Protocol(format!(
                    "控制通道版本不同（本机 {CONTROL_VERSION}，对方 {version}）"
                )));
            }
            Ok(PeerHello {
                device_name: sanitize_name(&device_name),
                sunshine_base_port,
                features: features.into_iter().take(32).collect(),
            })
        }
        Ok(Ok(Some(_))) => Err(Error::Protocol("控制通道的第一条消息不是 Hello".into())),
    }
}

/// 主控端：发 Hello，收被控端的 Hello。
pub(crate) async fn hello_as_controller<R, W>(
    r: &mut R,
    w: &mut W,
    my_name: &str,
    my_features: Vec<String>,
) -> Result<PeerHello, Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    write_msg(
        w,
        &ControlMsg::Hello {
            version: CONTROL_VERSION,
            device_name: my_name.to_string(),
            sunshine_base_port: None,
            features: my_features,
        },
    )
    .await
    .map_err(|e| Error::Network(e.to_string()))?;
    read_hello(r).await
}

/// 被控端：收主控端的 Hello，回自己的 Hello。
pub(crate) async fn hello_as_host<R, W>(
    r: &mut R,
    w: &mut W,
    my_name: &str,
    base_port: u16,
    my_features: Vec<String>,
) -> Result<PeerHello, Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let peer = read_hello(r).await?;
    write_msg(
        w,
        &ControlMsg::Hello {
            version: CONTROL_VERSION,
            device_name: my_name.to_string(),
            sunshine_base_port: Some(base_port),
            features: my_features,
        },
    )
    .await
    .map_err(|e| Error::Network(e.to_string()))?;
    Ok(peer)
}

/// 控制通道结束的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChannelEnd {
    /// 对方发来了告别。
    Goodbye(String),
    /// 超过 [`DEAD_AFTER`] 没收到任何消息。
    Timeout,
    /// 通道关闭或出错。
    Closed(String),
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<(), String>>>>>;
/// 等待中的测速：测速号 → 每档发出的包数或拒绝原因。
type ProbePending = Arc<Mutex<HashMap<u32, oneshot::Sender<Result<ProbeSent, String>>>>>;
/// 等待中的键位方案请求。
type KeymapPending = Arc<Mutex<HashMap<u64, oneshot::Sender<KeymapReply>>>>;
/// 等待中的副屏请求。
type ExtendPending = Arc<Mutex<HashMap<u64, oneshot::Sender<ExtendReply>>>>;

/// 控制通道的发送端句柄。
#[derive(Debug, Clone)]
pub(crate) struct ControlHandle {
    tx: mpsc::UnboundedSender<ControlMsg>,
    pending: Pending,
    probes: ProbePending,
    keymaps: KeymapPending,
    extends: ExtendPending,
    next_id: Arc<AtomicU64>,
    peer_features: Arc<Vec<String>>,
}

impl ControlHandle {
    /// 对方是否声明了某个可选功能。
    pub fn peer_supports(&self, feature: &str) -> bool {
        self.peer_features.iter().any(|f| f == feature)
    }

    /// 主控端：请求被控端开始测速。返回的接收端在被控端报告结束（或拒绝）时完成。
    pub fn probe_start(
        &self,
        id: u32,
        plan: &ProbePlan,
    ) -> Result<oneshot::Receiver<Result<ProbeSent, String>>, Error> {
        if !self.peer_supports(features::PROBE) {
            return Err(Error::ProbeUnsupported);
        }
        self.send_job(
            id,
            ControlMsg::ProbeStart {
                id,
                steps_kbps: plan.steps_kbps.clone(),
                step_ms: plan.step_ms,
                packet_size: plan.packet_size,
            },
        )
    }

    /// 主控端：请求被控端开始持续发送测试。对方没声明 `sustain` 时返回 [`Error::SustainUnsupported`]。
    pub fn sustain_start(
        &self,
        id: u32,
        plan: &SustainPlan,
    ) -> Result<oneshot::Receiver<Result<ProbeSent, String>>, Error> {
        if !self.peer_supports(features::SUSTAIN) {
            return Err(Error::SustainUnsupported);
        }
        // 旧版本的被控端不认识 frame_fps，会悄悄改成均匀发送，所以先确认它支持。
        if plan.frame_fps > 0 && !self.peer_supports(features::PACE) {
            return Err(Error::PaceUnsupported);
        }
        self.send_job(
            id,
            ControlMsg::SustainStart {
                id,
                kbps: plan.kbps,
                duration_ms: plan.duration_ms,
                packet_size: plan.packet_size,
                frame_fps: plan.frame_fps,
            },
        )
    }

    /// 主控端：请被控端按 `kbps` 平滑发送画面数据（0 关闭）。对方没声明 `pace` 时返回 [`Error::PaceUnsupported`]。
    pub fn pace_set(&self, kbps: u32) -> Result<(), Error> {
        if !self.peer_supports(features::PACE) {
            return Err(Error::PaceUnsupported);
        }
        self.tx
            .send(ControlMsg::PaceSet { kbps })
            .map_err(|_| Error::NotConnected)
    }

    fn send_job(
        &self,
        id: u32,
        msg: ControlMsg,
    ) -> Result<oneshot::Receiver<Result<ProbeSent, String>>, Error> {
        let (tx, rx) = oneshot::channel();
        self.probes.lock().expect("锁中毒").insert(id, tx);
        if self.tx.send(msg).is_err() {
            self.probes.lock().expect("锁中毒").remove(&id);
            return Err(Error::NotConnected);
        }
        Ok(rx)
    }

    /// 主控端：请被控端停止测速（不等待）。
    pub fn probe_stop(&self, id: u32) {
        let _ = self.tx.send(ControlMsg::ProbeStop { id });
    }

    /// 主控端：不再等这次测速的结束报告。
    pub fn probe_forget(&self, id: u32) {
        self.probes.lock().expect("锁中毒").remove(&id);
    }

    /// 主控端：请求被控端把 Sunshine PIN 交给 Sunshine，等待结果。
    pub async fn submit_pin(&self, pin: &str, client_name: &str) -> Result<(), Error> {
        if !sunshine_pin_valid(pin) {
            return Err(Error::InvalidSunshinePin);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("锁中毒").insert(id, tx);
        let msg = ControlMsg::SunshinePin {
            id,
            pin: pin.to_string(),
            client_name: sanitize_name(client_name),
        };
        if self.tx.send(msg).is_err() {
            self.pending.lock().expect("锁中毒").remove(&id);
            return Err(Error::NotConnected);
        }
        match tokio::time::timeout(PIN_TIMEOUT, rx).await {
            Err(_) => {
                self.pending.lock().expect("锁中毒").remove(&id);
                Err(Error::Timeout)
            }
            Ok(Err(_)) => Err(Error::NotConnected),
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(Error::SunshinePinRejected(e)),
        }
    }

    /// 主控端：请被控端使用键位方案 `scheme`，最多等 `wait`。对方没声明 `keymap` 时立即返回
    /// [`Error::KeymapUnsupported`]（不发任何消息）；等不到回复时返回 [`Error::Timeout`]。
    pub async fn keymap_set(&self, scheme: &str, wait: Duration) -> Result<KeymapReply, Error> {
        if !self.peer_supports(features::KEYMAP) {
            return Err(Error::KeymapUnsupported);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.keymaps.lock().expect("锁中毒").insert(id, tx);
        let msg = ControlMsg::KeymapSet {
            id,
            scheme: scheme.to_string(),
        };
        if self.tx.send(msg).is_err() {
            self.keymaps.lock().expect("锁中毒").remove(&id);
            return Err(Error::NotConnected);
        }
        match tokio::time::timeout(wait, rx).await {
            Err(_) => {
                self.keymaps.lock().expect("锁中毒").remove(&id);
                Err(Error::Timeout)
            }
            Ok(Err(_)) => Err(Error::NotConnected),
            Ok(Ok(r)) => Ok(r),
        }
    }

    /// 主控端：请被控端当副屏（建 `mode` 的虚拟屏并让画面服务采集它），最多等 `wait`。对方没声明
    /// `extend_display` 时立即返回 [`Error::ExtendUnsupported`]（不发任何消息）；等不到回复时返回 [`Error::Timeout`]。
    pub async fn extend_start(
        &self,
        mode: ExtendMode,
        wait: Duration,
    ) -> Result<ExtendReply, Error> {
        if !self.peer_supports(features::EXTEND_DISPLAY) {
            return Err(Error::ExtendUnsupported);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.extends.lock().expect("锁中毒").insert(id, tx);
        let msg = ControlMsg::ExtendStart {
            id,
            width: mode.width,
            height: mode.height,
            fps: mode.fps,
        };
        if self.tx.send(msg).is_err() {
            self.extends.lock().expect("锁中毒").remove(&id);
            return Err(Error::NotConnected);
        }
        match tokio::time::timeout(wait, rx).await {
            Err(_) => {
                self.extends.lock().expect("锁中毒").remove(&id);
                Err(Error::Timeout)
            }
            Ok(Err(_)) => Err(Error::NotConnected),
            Ok(Ok(r)) => Ok(r),
        }
    }

    /// 主控端：不再当副屏（不等待；对方没声明 `extend_display` 时什么也不发）。
    pub fn extend_stop(&self) {
        if self.peer_supports(features::EXTEND_DISPLAY) {
            let _ = self.tx.send(ControlMsg::ExtendStop);
        }
    }

    /// 告诉对方本端是否开着剪贴板同步（对方没声明 `clipboard_text` 时什么也不发）。
    pub fn clip_mode(&self, enabled: bool) {
        if self.peer_supports(features::CLIPBOARD) {
            let _ = self.tx.send(ControlMsg::ClipboardMode { enabled });
        }
    }

    /// 发一段剪贴板文字（分段；对方没声明 `clipboard_text` 时什么也不发）。调用方负责检查大小和对方的开关。
    pub fn clip_text(&self, text: &str) {
        if !self.peer_supports(features::CLIPBOARD) {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let parts = split_chunks(text);
        let n = parts.len() as u32;
        for (i, p) in parts.into_iter().enumerate() {
            let _ = self.tx.send(ControlMsg::ClipboardText {
                id,
                part: i as u32,
                parts: n,
                text: p.to_string(),
            });
        }
    }

    /// 告诉对方本端是否接收文件（对方没声明 `file_transfer` 时什么也不发）。
    pub fn file_recv_mode(&self, enabled: bool) {
        if self.peer_supports(features::FILE_TRANSFER) {
            let _ = self.tx.send(ControlMsg::FileRecvMode { enabled });
        }
    }

    /// 被控端：请主控端打开传文件的连接（对方没声明 `file_transfer` 时什么也不发）。
    pub fn file_link_request(&self) {
        if self.peer_supports(features::FILE_TRANSFER) {
            let _ = self.tx.send(ControlMsg::FileLinkRequest);
        }
    }

    /// 被控端：告诉主控端本机的键盘鼠标是否被系统拦住（对方没声明 `input_state` 时什么也不发）。
    pub fn input_state(&self, b: Option<InputBlock>) {
        if self.peer_supports(features::INPUT_STATE) {
            let _ = self.tx.send(ControlMsg::InputState {
                blocked: InputBlock::wire(b).to_string(),
            });
        }
    }

    /// 主控端：打开或关闭麦克风。对方没声明 `mic` 时返回 [`Error::MicUnsupported`]（不发任何消息）。
    pub fn mic_mode(&self, on: bool) -> Result<(), Error> {
        if !self.peer_supports(features::MIC) {
            return Err(Error::MicUnsupported);
        }
        self.tx
            .send(ControlMsg::MicMode { on })
            .map_err(|_| Error::NotConnected)
    }

    /// 被控端：告诉主控端本机的麦克风现在对它能不能用（对方没声明 `mic` 时什么也不发）。
    pub fn mic_state(&self, s: &MicState) {
        if self.peer_supports(features::MIC) {
            let (state, device) = s.wire();
            let _ = self.tx.send(ControlMsg::MicState { state, device });
        }
    }

    /// 告诉对方本机的网络情况（不等待；旧版本的对方会忽略）。
    pub fn net_info(&self, r: &crate::netcheck::NetworkReport) {
        let _ = self.tx.send(ControlMsg::NetInfo {
            nat: r.nat.wire().to_string(),
            ipv6: r.has_ipv6(),
        });
    }

    /// 发送告别（不等待）。
    pub fn goodbye(&self, reason: &str) {
        let _ = self.tx.send(ControlMsg::Goodbye {
            reason: reason.to_string(),
        });
    }
}

impl PeerSink for ControlHandle {
    fn send_mode(&self, enabled: bool) {
        self.clip_mode(enabled);
    }

    fn send_text(&self, text: &str) {
        self.clip_text(text);
    }
}

/// 文件互传要的：对方是谁、怎么打开传文件的连接。
#[derive(Clone)]
pub(crate) struct TransferHook {
    pub ft: FileTransfer,
    pub peer_id: String,
    /// 对方的名字。
    pub name: String,
    /// 主控端：自己去打开传文件的连接；被控端为 `None`（请主控端来连）。
    pub dial: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 隧道连接现在是否经服务器中转（界面提示用）。
    pub relayed: bool,
}

/// 控制通道替文件互传转达消息。
struct CtlPeer {
    handle: ControlHandle,
    dial: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl PeerControl for CtlPeer {
    fn send_recv_mode(&self, enabled: bool) {
        self.handle.file_recv_mode(enabled);
    }

    fn request_link(&self) {
        match &self.dial {
            Some(d) => d(),
            None => self.handle.file_link_request(),
        }
    }
}

/// 控制通道结束（或任务被取消）时，把对方从剪贴板同步里去掉。
struct ClipPeerGuard(ClipboardSync, u64);

impl Drop for ClipPeerGuard {
    fn drop(&mut self) {
        self.0.remove_peer(self.1);
    }
}

/// 送达率的计算所需：本连接的数据报计数，以及算好之后写到哪里。
#[derive(Debug, Clone)]
pub(crate) struct LinkCtx {
    pub counters: Arc<LinkCounters>,
    pub quality: Arc<Mutex<Option<LinkQuality>>>,
    pub interval: Duration,
}

/// 控制通道的可选部分。
#[derive(Default)]
pub(crate) struct ChannelOptions {
    /// 处理 Sunshine PIN（只有被控端提供；主控端收到 `SunshinePin` 会回复“不支持”）。
    pub on_pin: Option<PinFn>,
    /// 处理测速请求（只有被控端提供）。
    pub on_probe: Option<ProbeFn>,
    /// 设置平滑发送速率（只有被控端提供；没有时收到的 `PaceSet` 被忽略）。
    pub on_pace: Option<PaceFn>,
    /// 发送计数报告与送达率（对方也声明了 `link_report` 才发）。
    pub link: Option<LinkCtx>,
    /// 收到对方的网络情况。
    pub on_net_info: Option<NetInfoFn>,
    /// 处理键位方案请求（只有被控端提供；没有时回复“不支持”）。
    pub on_keymap: Option<KeymapFn>,
    /// 剪贴板同步和对方的名字（日志用）。对方也声明了 `clipboard_text` 才会加入同步。
    pub clipboard: Option<(ClipboardSync, String)>,
    /// 收到被控端的键盘鼠标状态（只有主控端提供）。
    pub on_input_state: Option<InputStateFn>,
    /// 文件互传。对方也声明了 `file_transfer` 才会登记为可以互传的对方。
    pub transfer: Option<TransferHook>,
    /// 收到主控端开关麦克风（只有被控端提供；没有时 `MicMode` 被忽略）。
    pub on_mic_mode: Option<MicModeFn>,
    /// 收到被控端的麦克风状态（只有主控端提供）。
    pub on_mic_state: Option<MicStateFn>,
    /// 处理副屏请求（只有被控端提供；没有时回复“不支持”）。
    pub on_extend: Option<ExtendFn>,
    /// 收到主控端的“不再当副屏”（只有被控端提供；没有时被忽略）。
    pub on_extend_stop: Option<ExtendStopFn>,
    /// 对方在 Hello 里声明的功能。
    pub peer_features: Vec<String>,
}

/// 由双方的发送计数算送达率。
#[derive(Debug, Default)]
struct LinkState {
    /// 上一次收到对方报告时：对方累计“发出 + 本机丢弃”，本端累计收到。
    prev: Option<(u64, u64)>,
    /// 最近几次报告之间的（对方发出, 本端收到）。
    window: VecDeque<(u64, u64)>,
    /// 本端算出的对方发来的送达率（万分之一），随下一次报告告诉对方。
    incoming_bp: Option<u16>,
}

impl LinkState {
    /// 收到对方的一次报告。返回新的送达率。
    fn on_report(
        &mut self,
        sent: u64,
        dropped: u64,
        my_rx: u64,
        peer_bp: Option<u16>,
        interval: Duration,
    ) -> LinkQuality {
        let total = sent.saturating_add(dropped);
        if let Some((pt, pr)) = self.prev
            && total >= pt
        {
            self.window
                .push_back((total - pt, my_rx.saturating_sub(pr)));
            while self.window.len() > LINK_WINDOW {
                self.window.pop_front();
            }
        } else {
            self.window.clear();
        }
        self.prev = Some((total, my_rx));
        let (tx, rx) = self
            .window
            .iter()
            .fold((0u64, 0u64), |a, b| (a.0 + b.0, a.1 + b.1));
        // 报告与数据报走同一条路径但不是同一条流，个别时候边界会错开一点：送达率封顶 100%。
        let delivery = (tx > 0).then(|| (rx as f64 / tx as f64).min(1.0));
        self.incoming_bp = delivery.map(|d| (d * 10_000.0).round() as u16);
        LinkQuality {
            incoming_delivery: delivery,
            incoming_lost: tx.saturating_sub(rx),
            incoming_sent: tx,
            outgoing_delivery: peer_bp.map(|b| (b.min(10_000)) as f64 / 10_000.0),
            window_secs: self.window.len().max(1) as f64 * interval.as_secs_f64(),
        }
    }
}

/// 被控端正在进行的测速。
#[derive(Default)]
struct ProbeRun {
    running: Option<(u32, watch::Sender<bool>)>,
    history: VecDeque<Instant>,
}

/// 在 Hello 之后启动控制通道。返回发送句柄和一个在通道结束时完成的任务。
pub(crate) fn spawn_channel<R, W>(
    mut r: R,
    mut w: W,
    opts: ChannelOptions,
) -> (ControlHandle, JoinHandle<ChannelEnd>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let ChannelOptions {
        on_pin,
        on_probe,
        on_pace,
        link,
        on_net_info,
        on_keymap,
        clipboard,
        on_input_state,
        transfer,
        on_mic_mode,
        on_mic_state,
        on_extend,
        on_extend_stop,
        peer_features,
    } = opts;
    let (tx, mut rx) = mpsc::unbounded_channel::<ControlMsg>();
    let pending: Pending = Arc::default();
    let probes: ProbePending = Arc::default();
    let keymaps: KeymapPending = Arc::default();
    let extends: ExtendPending = Arc::default();
    let peer_link = peer_features.iter().any(|f| f == features::LINK_REPORT);
    let handle = ControlHandle {
        tx: tx.clone(),
        pending: pending.clone(),
        probes: probes.clone(),
        keymaps: keymaps.clone(),
        extends: extends.clone(),
        next_id: Arc::new(AtomicU64::new(1)),
        peer_features: Arc::new(peer_features),
    };
    let link_state: Arc<Mutex<LinkState>> = Arc::default();
    let probe_run: Arc<Mutex<ProbeRun>> = Arc::default();
    // 剪贴板：对方也支持时加入同步（立即告诉对方本端的开关），通道结束时自动退出。
    let clip = clipboard
        .filter(|_| handle.peer_supports(features::CLIPBOARD))
        .map(|(sync, name)| {
            let key = sync.add_peer(&name, Arc::new(handle.clone()));
            (ClipPeerGuard(sync, key), name)
        });

    // 文件互传：对方也支持时登记（立即告诉对方本端是否接收），通道结束时自动下线。
    let xfer = transfer
        .filter(|_| handle.peer_supports(features::FILE_TRANSFER))
        .map(|t| {
            let guard = t.ft.add_peer(
                &t.peer_id,
                &t.name,
                Arc::new(CtlPeer {
                    handle: handle.clone(),
                    dial: t.dial.clone(),
                }),
                t.relayed,
            );
            (t, guard)
        });

    let task = tokio::spawn(async move {
        let mut assembler = Assembler::default();
        // 写任务：按顺序写出所有消息；发完告别后结束写方向。
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                let bye = matches!(m, ControlMsg::Goodbye { .. });
                if write_msg(&mut w, &m).await.is_err() {
                    break;
                }
                if bye {
                    let _ = w.shutdown().await;
                    break;
                }
            }
        });
        // 保活。
        let ping_tx = tx.clone();
        let pinger = tokio::spawn(async move {
            let mut seq = 0u64;
            let mut iv = tokio::time::interval(PING_INTERVAL);
            iv.tick().await;
            loop {
                iv.tick().await;
                seq += 1;
                if ping_tx.send(ControlMsg::Ping { seq }).is_err() {
                    break;
                }
            }
        });
        // 发送计数报告。
        let reporter = match (&link, peer_link) {
            (Some(l), true) => {
                let l = l.clone();
                let tx = tx.clone();
                let st = link_state.clone();
                Some(tokio::spawn(async move {
                    let mut seq = 0u64;
                    let mut iv = tokio::time::interval(l.interval);
                    iv.tick().await;
                    loop {
                        iv.tick().await;
                        seq += 1;
                        let msg = ControlMsg::LinkReport {
                            seq,
                            sent: l.counters.tx.load(Ordering::Relaxed),
                            dropped: l.counters.dropped.load(Ordering::Relaxed),
                            peer_delivery_bp: st.lock().expect("锁中毒").incoming_bp,
                        };
                        if tx.send(msg).is_err() {
                            break;
                        }
                    }
                }))
            }
            _ => None,
        };
        let end = loop {
            let msg =
                match tokio::time::timeout(DEAD_AFTER, read_msg::<_, ControlMsg>(&mut r)).await {
                    Err(_) => break ChannelEnd::Timeout,
                    Ok(Err(e)) => break ChannelEnd::Closed(e.to_string()),
                    Ok(Ok(None)) => break ChannelEnd::Closed("对方关闭了控制通道".into()),
                    Ok(Ok(Some(m))) => m,
                };
            match msg {
                ControlMsg::Ping { seq } => {
                    let _ = tx.send(ControlMsg::Pong { seq });
                }
                ControlMsg::Pong { .. } | ControlMsg::Hello { .. } | ControlMsg::Unknown => {}
                ControlMsg::Goodbye { reason } => break ChannelEnd::Goodbye(reason),
                ControlMsg::ClipboardMode { enabled } => {
                    if let Some((g, _)) = &clip {
                        g.0.set_peer_mode(g.1, enabled);
                    }
                }
                ControlMsg::ClipboardText {
                    id,
                    part,
                    parts,
                    text,
                } => {
                    if let Some((g, name)) = &clip {
                        match assembler.push(id, part, parts, text) {
                            Some(Ok(t)) => g.0.on_remote_text(g.1, t),
                            Some(Err(why)) => {
                                tracing::info!("[剪贴板] 丢掉「{name}」发来的一段文字：{why}")
                            }
                            None => {}
                        }
                    }
                }
                ControlMsg::FileRecvMode { enabled } => {
                    if let Some((t, g)) = &xfer {
                        t.ft.set_peer_accepts(&t.peer_id, g.epoch(), enabled);
                    }
                }
                ControlMsg::FileLinkRequest => {
                    if let Some((t, _)) = &xfer
                        && let Some(d) = &t.dial
                    {
                        d();
                    }
                }
                ControlMsg::InputState { blocked } => {
                    if let Some(f) = &on_input_state {
                        f(InputBlock::from_wire(&blocked));
                    }
                }
                ControlMsg::MicMode { on } => {
                    if let Some(f) = &on_mic_mode {
                        f(on);
                    }
                }
                ControlMsg::MicState { state, device } => {
                    if let Some(f) = &on_mic_state {
                        f(MicState::from_wire(&state, device.as_deref()));
                    }
                }
                ControlMsg::NetInfo { nat, ipv6 } => {
                    if let Some(f) = &on_net_info {
                        f(crate::netcheck::PeerNetwork {
                            nat: crate::netcheck::NatMapping::from_wire(&nat),
                            ipv6,
                        });
                    }
                }
                ControlMsg::PaceSet { kbps } => {
                    if let Some(f) = &on_pace {
                        f(kbps.min(vv_proto::session::PACE_MAX_KBPS));
                    }
                }
                ControlMsg::LinkReport {
                    sent,
                    dropped,
                    peer_delivery_bp,
                    ..
                } => {
                    if let Some(l) = &link {
                        let q = link_state.lock().expect("锁中毒").on_report(
                            sent,
                            dropped,
                            l.counters.rx.load(Ordering::Relaxed),
                            peer_delivery_bp,
                            l.interval,
                        );
                        *l.quality.lock().expect("锁中毒") = Some(q);
                    }
                }
                msg @ (ControlMsg::ProbeStart { .. } | ControlMsg::SustainStart { .. }) => {
                    let (id, job) = match msg {
                        ControlMsg::ProbeStart {
                            id,
                            steps_kbps,
                            step_ms,
                            packet_size,
                        } => (
                            id,
                            ProbeJob::Ramp(ProbePlan {
                                steps_kbps,
                                step_ms,
                                packet_size,
                            }),
                        ),
                        ControlMsg::SustainStart {
                            id,
                            kbps,
                            duration_ms,
                            packet_size,
                            frame_fps,
                        } => (
                            id,
                            ProbeJob::Sustain(SustainPlan {
                                kbps,
                                duration_ms,
                                packet_size,
                                frame_fps,
                            }),
                        ),
                        _ => unreachable!("上面只匹配了这两种"),
                    };
                    let refuse = |e: String| ControlMsg::ProbeDone {
                        id,
                        ok: false,
                        sent: Vec::new(),
                        error: Some(e),
                        dropped: Vec::new(),
                    };
                    let Some(f) = on_probe.clone() else {
                        let _ = tx.send(refuse("对方不支持测速".into()));
                        continue;
                    };
                    let valid = match &job {
                        ProbeJob::Ramp(p) => p.validate(),
                        ProbeJob::Sustain(p) => p.validate(),
                    };
                    if let Err(e) = valid {
                        let _ = tx.send(refuse(format!("测速参数不对：{e}")));
                        continue;
                    }
                    let stop_rx = {
                        let mut pr = probe_run.lock().expect("锁中毒");
                        let now = Instant::now();
                        while pr
                            .history
                            .front()
                            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60))
                        {
                            pr.history.pop_front();
                        }
                        if pr.running.is_some() {
                            let _ = tx.send(refuse("上一次测速还没有结束".into()));
                            continue;
                        }
                        if pr.history.len() >= PROBES_PER_MINUTE {
                            let _ = tx.send(refuse("测速太频繁，请稍后再试".into()));
                            continue;
                        }
                        pr.history.push_back(now);
                        let (stop_tx, stop_rx) = watch::channel(false);
                        pr.running = Some((id, stop_tx));
                        stop_rx
                    };
                    let tx = tx.clone();
                    let pr = probe_run.clone();
                    tokio::spawn(async move {
                        let ProbeSent { sent, dropped } = f(id, job, stop_rx).await;
                        {
                            let mut p = pr.lock().expect("锁中毒");
                            if p.running.as_ref().is_some_and(|(i, _)| *i == id) {
                                p.running = None;
                            }
                        }
                        let _ = tx.send(ControlMsg::ProbeDone {
                            id,
                            ok: true,
                            sent,
                            error: None,
                            dropped,
                        });
                    });
                }
                ControlMsg::ProbeStop { id } => {
                    if let Some((i, stop)) = &probe_run.lock().expect("锁中毒").running
                        && *i == id
                    {
                        let _ = stop.send(true);
                    }
                }
                ControlMsg::ProbeDone {
                    id,
                    ok,
                    sent,
                    error,
                    dropped,
                } => {
                    if let Some(p) = probes.lock().expect("锁中毒").remove(&id) {
                        let _ = p.send(if ok {
                            Ok(ProbeSent { sent, dropped })
                        } else {
                            Err(error.unwrap_or_else(|| "对方拒绝了测速".into()))
                        });
                    }
                }
                ControlMsg::SunshinePin {
                    id,
                    pin,
                    client_name,
                } => {
                    let tx = tx.clone();
                    let on_pin = on_pin.clone();
                    tokio::spawn(async move {
                        let res = match on_pin {
                            None => Err("对方不接受 Sunshine PIN".to_string()),
                            Some(_) if !sunshine_pin_valid(&pin) => {
                                Err("PIN 应为 4 位数字".to_string())
                            }
                            Some(f) => {
                                match tokio::time::timeout(
                                    PIN_HANDLER_TIMEOUT,
                                    f(pin, sanitize_name(&client_name)),
                                )
                                .await
                                {
                                    Ok(r) => r,
                                    Err(_) => Err("被控端处理 PIN 超时".to_string()),
                                }
                            }
                        };
                        let (ok, error) = match res {
                            Ok(()) => (true, None),
                            Err(e) => (false, Some(e)),
                        };
                        let _ = tx.send(ControlMsg::SunshinePinResult { id, ok, error });
                    });
                }
                ControlMsg::KeymapSet { id, scheme } => {
                    let tx = tx.clone();
                    let on_keymap = on_keymap.clone();
                    tokio::spawn(async move {
                        let scheme: String = scheme.chars().take(32).collect();
                        let r = match on_keymap {
                            None => KeymapReply::refused(
                                keymap_reason::UNSUPPORTED,
                                "对方不支持键位方案",
                            ),
                            Some(f) => {
                                match tokio::time::timeout(KEYMAP_HANDLER_TIMEOUT, f(scheme)).await
                                {
                                    Ok(r) => r,
                                    Err(_) => KeymapReply::refused(
                                        keymap_reason::FAILED,
                                        "被控端处理超时",
                                    ),
                                }
                            }
                        };
                        let _ = tx.send(ControlMsg::KeymapResult {
                            id,
                            applied: r.applied,
                            reason: r.reason,
                            error: r.message,
                        });
                    });
                }
                ControlMsg::KeymapResult {
                    id,
                    applied,
                    reason,
                    error,
                } => {
                    if let Some(p) = keymaps.lock().expect("锁中毒").remove(&id) {
                        let _ = p.send(KeymapReply {
                            applied,
                            reason,
                            message: error.map(|e| e.chars().take(200).collect()),
                        });
                    }
                }
                ControlMsg::ExtendStart {
                    id,
                    width,
                    height,
                    fps,
                } => {
                    let tx = tx.clone();
                    let on_extend = on_extend.clone();
                    tokio::spawn(async move {
                        let mode = ExtendMode { width, height, fps };
                        let r = match on_extend {
                            None => ExtendReply::refused(
                                extend_state::UNSUPPORTED,
                                mode,
                                "对方不支持副屏",
                            ),
                            Some(f) => {
                                match tokio::time::timeout(EXTEND_HANDLER_TIMEOUT, f(mode)).await {
                                    Ok(r) => r,
                                    Err(_) => ExtendReply::refused(
                                        extend_state::FAILED,
                                        mode,
                                        "被控端处理超时",
                                    ),
                                }
                            }
                        };
                        let _ = tx.send(ControlMsg::ExtendResult {
                            id,
                            state: r.state,
                            width: r.mode.width,
                            height: r.mode.height,
                            fps: r.mode.fps,
                            message: r.message,
                        });
                    });
                }
                ControlMsg::ExtendStop => {
                    if let Some(f) = &on_extend_stop {
                        f();
                    }
                }
                ControlMsg::ExtendResult {
                    id,
                    state,
                    width,
                    height,
                    fps,
                    message,
                } => {
                    if let Some(p) = extends.lock().expect("锁中毒").remove(&id) {
                        let _ = p.send(ExtendReply {
                            state: state.chars().take(32).collect(),
                            mode: ExtendMode { width, height, fps },
                            message: message.map(|e| e.chars().take(300).collect()),
                        });
                    }
                }
                ControlMsg::SunshinePinResult { id, ok, error } => {
                    if let Some(p) = pending.lock().expect("锁中毒").remove(&id) {
                        let _ = p.send(if ok {
                            Ok(())
                        } else {
                            Err(error.unwrap_or_else(|| "未知原因".into()))
                        });
                    }
                }
            }
        };
        pinger.abort();
        if let Some(r) = reporter {
            r.abort();
        }
        if let Some((_, stop)) = probe_run.lock().expect("锁中毒").running.take() {
            let _ = stop.send(true);
        }
        // 给写任务一点时间把已排队的消息（例如告别）写完。
        drop(tx);
        let abort = writer.abort_handle();
        if tokio::time::timeout(Duration::from_millis(200), writer)
            .await
            .is_err()
        {
            abort.abort();
        }
        pending.lock().expect("锁中毒").clear();
        probes.lock().expect("锁中毒").clear();
        keymaps.lock().expect("锁中毒").clear();
        extends.lock().expect("锁中毒").clear();
        drop(clip);
        drop(xfer);
        end
    });
    (handle, task)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hello_pin_and_goodbye() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let host = tokio::spawn(async move {
            let h = hello_as_host(&mut br, &mut bw, "被控", 47989, all_features())
                .await
                .unwrap();
            assert_eq!(h.device_name, "主控");
            let on_pin: PinFn = Arc::new(|pin, client| {
                Box::pin(async move {
                    if pin == "1234" && client == "客户端" {
                        Ok(())
                    } else {
                        Err(format!("错误的 PIN {pin}"))
                    }
                })
            });
            spawn_channel(
                br,
                bw,
                ChannelOptions {
                    on_pin: Some(on_pin),
                    peer_features: h.features,
                    ..Default::default()
                },
            )
        });
        let h = hello_as_controller(&mut ar, &mut aw, "主控", vec![])
            .await
            .unwrap();
        assert_eq!(h.device_name, "被控");
        assert_eq!(h.sunshine_base_port, Some(47989));
        assert!(h.features.iter().any(|f| f == features::PROBE));
        let (ctl, ctl_task) = spawn_channel(
            ar,
            aw,
            ChannelOptions {
                peer_features: h.features,
                ..Default::default()
            },
        );
        let (_host_handle, host_task) = host.await.unwrap();
        ctl.submit_pin("1234", "客户端").await.unwrap();
        assert_eq!(
            ctl.submit_pin("9999", "客户端").await,
            Err(Error::SunshinePinRejected("错误的 PIN 9999".into()))
        );
        assert_eq!(
            ctl.submit_pin("12", "x").await,
            Err(Error::InvalidSunshinePin)
        );
        ctl.goodbye("测试结束");
        assert_eq!(
            host_task.await.unwrap(),
            ChannelEnd::Goodbye("测试结束".into())
        );
        let end = ctl_task.await.unwrap();
        assert!(matches!(end, ChannelEnd::Closed(_)), "{end:?}");
    }

    /// 对方声明支持测速，却对测速请求不理不睬：主控端约 2 秒后放弃并给出原因，而不是一直等。
    #[tokio::test]
    async fn probe_ignored_by_peer_times_out() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let peer = tokio::spawn(async move {
            let _ = hello_as_host(&mut br, &mut bw, "被控", 47989, all_features()).await;
            // 只读不回。
            while let Ok(Some(_)) = read_msg::<_, ControlMsg>(&mut br).await {}
            drop(bw);
        });
        let h = hello_as_controller(&mut ar, &mut aw, "主控", all_features())
            .await
            .unwrap();
        let (ctl, _task) = spawn_channel(
            ar,
            aw,
            ChannelOptions {
                peer_features: h.features,
                ..Default::default()
            },
        );
        let slot = crate::probe::ProbeSlot::default();
        let plan = ProbePlan::for_ceiling(26_000);
        let t = Instant::now();
        let r = crate::probe::measure(&ctl, &slot, &plan, || None).await;
        assert!(matches!(r, Err(Error::ProbeFailed(_))), "{r:?}");
        assert!(
            t.elapsed() < Duration::from_millis(2100),
            "{:?}",
            t.elapsed()
        );
        assert!(!slot.busy());
        peer.abort();
    }

    /// 对方是旧版本（不声明功能）：测速立即返回“不支持”，不发任何请求。
    #[tokio::test]
    async fn probe_unsupported_without_feature() {
        let (a, _b) = tokio::io::duplex(1024);
        let (ar, aw) = tokio::io::split(a);
        let (ctl, _task) = spawn_channel(ar, aw, ChannelOptions::default());
        let slot = crate::probe::ProbeSlot::default();
        let r = crate::probe::measure(&ctl, &slot, &ProbePlan::for_ceiling(5000), || None).await;
        assert_eq!(r, Err(Error::ProbeUnsupported));
    }

    /// 对方是现在已部署的版本（只声明测速和发送计数报告）：持续发送测试立即返回“不支持”，不发任何请求，
    /// 测速照常可用。
    #[tokio::test]
    async fn sustain_unsupported_on_probe_only_host() {
        let (a, _b) = tokio::io::duplex(1024);
        let (ar, aw) = tokio::io::split(a);
        let (ctl, _task) = spawn_channel(
            ar,
            aw,
            ChannelOptions {
                peer_features: vec![features::PROBE.into(), features::LINK_REPORT.into()],
                ..Default::default()
            },
        );
        let slot = crate::probe::ProbeSlot::default();
        let r = crate::probe::sustain::measure(
            &ctl,
            &slot,
            crate::probe::SustainPlan::new(8.0, 5),
            |_| {},
        )
        .await;
        assert_eq!(r, Err(Error::SustainUnsupported));
        assert!(!slot.busy());
        assert!(ctl.probe_start(1, &ProbePlan::for_ceiling(5000)).is_ok());
    }

    /// 对方是 v5（声明了测速、发送计数和持续发送测试，但没有平滑发送）：平滑发送和按帧突发立即返回“不支持”，
    /// 不发任何请求；均匀的持续发送测试照常可用。
    #[tokio::test]
    async fn pace_unsupported_on_v5_host() {
        let (a, _b) = tokio::io::duplex(1024);
        let (ar, aw) = tokio::io::split(a);
        let (ctl, _task) = spawn_channel(
            ar,
            aw,
            ChannelOptions {
                peer_features: vec![
                    features::PROBE.into(),
                    features::LINK_REPORT.into(),
                    features::SUSTAIN.into(),
                ],
                ..Default::default()
            },
        );
        assert_eq!(ctl.pace_set(9000), Err(Error::PaceUnsupported));
        let frames = SustainPlan::new(6.0, 2).frames(60);
        assert_eq!(
            ctl.sustain_start(1, &frames).map(|_| ()),
            Err(Error::PaceUnsupported)
        );
        assert!(ctl.sustain_start(2, &SustainPlan::new(6.0, 2)).is_ok());
    }

    /// 被控端收到 `PaceSet` 时调用回调（超过上限的按上限）；不认识的一方（没有回调）忽略它。
    #[tokio::test]
    async fn pace_set_reaches_host_callback() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let got: Arc<Mutex<Vec<u32>>> = Arc::default();
        let g = got.clone();
        let host = tokio::spawn(async move {
            let h = hello_as_host(&mut br, &mut bw, "被控", 47989, all_features())
                .await
                .unwrap();
            let on_pace: PaceFn = Arc::new(move |k| g.lock().unwrap().push(k));
            spawn_channel(
                br,
                bw,
                ChannelOptions {
                    on_pace: Some(on_pace),
                    peer_features: h.features,
                    ..Default::default()
                },
            )
        });
        let h = hello_as_controller(&mut ar, &mut aw, "主控", all_features())
            .await
            .unwrap();
        assert!(h.features.iter().any(|f| f == features::PACE));
        let (ctl, _t) = spawn_channel(
            ar,
            aw,
            ChannelOptions {
                peer_features: h.features,
                ..Default::default()
            },
        );
        let _host = host.await.unwrap();
        ctl.pace_set(9000).unwrap();
        ctl.pace_set(0).unwrap();
        ctl.pace_set(u32::MAX).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            *got.lock().unwrap(),
            vec![9000, 0, vv_proto::session::PACE_MAX_KBPS]
        );
    }

    /// 副屏：被控端的回调收到请求的模式，回复（含实际模式）原样回到主控端；`ExtendStop` 交给回调；
    /// 没有回调时回“不支持”；对方没声明 `extend_display`（旧版本）时立即返回“不支持”，不发任何消息。
    #[tokio::test]
    async fn extend_request_round_trip() {
        async fn pair(
            on_extend: Option<ExtendFn>,
            on_extend_stop: Option<ExtendStopFn>,
            host_features: Vec<String>,
        ) -> (ControlHandle, JoinHandle<ChannelEnd>) {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let (mut ar, mut aw) = tokio::io::split(a);
            let (mut br, mut bw) = tokio::io::split(b);
            let host = tokio::spawn(async move {
                let h = hello_as_host(&mut br, &mut bw, "被控", 47989, host_features)
                    .await
                    .unwrap();
                spawn_channel(
                    br,
                    bw,
                    ChannelOptions {
                        on_extend,
                        on_extend_stop,
                        peer_features: h.features,
                        ..Default::default()
                    },
                )
            });
            let h = hello_as_controller(&mut ar, &mut aw, "主控", all_features())
                .await
                .unwrap();
            let (ctl, _t) = spawn_channel(
                ar,
                aw,
                ChannelOptions {
                    peer_features: h.features,
                    ..Default::default()
                },
            );
            let (_, host_task) = host.await.unwrap();
            (ctl, host_task)
        }
        let mut with = all_features();
        with.push(features::EXTEND_DISPLAY.into());
        let stops = Arc::new(AtomicU64::new(0));
        let s2 = stops.clone();
        let stop: ExtendStopFn = Arc::new(move || {
            s2.fetch_add(1, Ordering::SeqCst);
        });
        let f: ExtendFn = Arc::new(|m: ExtendMode| {
            Box::pin(async move {
                if m.width == 2560 {
                    // 被控端只能建 1920×1080：回实际的模式。
                    ExtendReply::ready(ExtendMode {
                        width: 1920,
                        height: 1080,
                        fps: m.fps,
                    })
                } else {
                    ExtendReply::refused(extend_state::DRIVER_MISSING, m, "没有装驱动")
                }
            })
        });
        let (ctl, _h) = pair(Some(f), Some(stop), with.clone()).await;
        let w = Duration::from_secs(5);
        let m = ExtendMode {
            width: 2560,
            height: 1440,
            fps: 60,
        };
        let r = ctl.extend_start(m, w).await.unwrap();
        assert!(r.is_ready());
        assert_eq!((r.mode.width, r.mode.height, r.mode.fps), (1920, 1080, 60));
        let r = ctl
            .extend_start(
                ExtendMode {
                    width: 1280,
                    height: 720,
                    fps: 30,
                },
                w,
            )
            .await
            .unwrap();
        assert_eq!(r.state, extend_state::DRIVER_MISSING);
        assert_eq!(r.message.as_deref(), Some("没有装驱动"));
        assert_eq!((r.mode.width, r.mode.fps), (1280, 30));
        ctl.extend_stop();
        let t = Instant::now();
        while stops.load(Ordering::SeqCst) == 0 && t.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        // 声明了功能但没有处理回调：不支持。
        let (ctl, _h) = pair(None, None, with).await;
        let r = ctl.extend_start(m, w).await.unwrap();
        assert_eq!(r.state, extend_state::UNSUPPORTED);
        // 旧版本的被控端（没声明 extend_display）：立即返回“不支持”，也不发 ExtendStop。
        let (ctl, _h) = pair(None, None, all_features()).await;
        assert_eq!(ctl.extend_start(m, w).await, Err(Error::ExtendUnsupported));
        ctl.extend_stop();
    }

    /// 键位方案：被控端的回调收到方案名，回复原样回到主控端；没有回调时回“不支持”；
    /// 对方没声明 `keymap`（旧版本）时立即返回“不支持”，不发任何消息。
    #[tokio::test]
    async fn keymap_request_round_trip() {
        async fn pair(
            on_keymap: Option<KeymapFn>,
            host_features: Vec<String>,
        ) -> (ControlHandle, JoinHandle<ChannelEnd>) {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let (mut ar, mut aw) = tokio::io::split(a);
            let (mut br, mut bw) = tokio::io::split(b);
            let host = tokio::spawn(async move {
                let h = hello_as_host(&mut br, &mut bw, "被控", 47989, host_features)
                    .await
                    .unwrap();
                spawn_channel(
                    br,
                    bw,
                    ChannelOptions {
                        on_keymap,
                        peer_features: h.features,
                        ..Default::default()
                    },
                )
            });
            let h = hello_as_controller(&mut ar, &mut aw, "主控", all_features())
                .await
                .unwrap();
            let (ctl, _t) = spawn_channel(
                ar,
                aw,
                ChannelOptions {
                    peer_features: h.features,
                    ..Default::default()
                },
            );
            let (_, host_task) = host.await.unwrap();
            (ctl, host_task)
        }
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let s2 = seen.clone();
        let f: KeymapFn = Arc::new(move |scheme| {
            s2.lock().unwrap().push(scheme.clone());
            Box::pin(async move {
                match scheme.as_str() {
                    "mac" => KeymapReply::applied(),
                    "default" => KeymapReply::refused(keymap_reason::BUSY, "另一台设备正在使用"),
                    _ => KeymapReply::refused(keymap_reason::UNKNOWN_SCHEME, "不认识"),
                }
            })
        });
        let (ctl, _h) = pair(Some(f), all_features()).await;
        let w = Duration::from_secs(5);
        assert_eq!(ctl.keymap_set("mac", w).await, Ok(KeymapReply::applied()));
        let busy = ctl.keymap_set("default", w).await.unwrap();
        assert!(busy.is_busy());
        assert_eq!(busy.message.as_deref(), Some("另一台设备正在使用"));
        let r = ctl.keymap_set("将来的方案", w).await.unwrap();
        assert_eq!(r.reason.as_deref(), Some(keymap_reason::UNKNOWN_SCHEME));
        assert_eq!(*seen.lock().unwrap(), vec!["mac", "default", "将来的方案"]);
        // 声明了功能但没有处理回调：不支持。
        let (ctl, _h) = pair(None, all_features()).await;
        let r = ctl.keymap_set("mac", w).await.unwrap();
        assert_eq!(
            (r.applied, r.reason.as_deref()),
            (false, Some(keymap_reason::UNSUPPORTED))
        );
        // 旧版本的被控端（只声明到 pace）：立即返回“不支持”。
        let old = vec![
            features::PROBE.to_string(),
            features::LINK_REPORT.into(),
            features::SUSTAIN.into(),
            features::PACE.into(),
        ];
        let (ctl, _h) = pair(None, old).await;
        let t = Instant::now();
        assert_eq!(
            ctl.keymap_set("mac", w).await,
            Err(Error::KeymapUnsupported)
        );
        assert!(t.elapsed() < Duration::from_millis(100));
    }

    /// 对方是旧版本（没声明 `input_state`、`clipboard_text`、`mic`）：这几种新消息一条都不发；
    /// 声明了的对方能收到，不认识的状态值按“原因不明的受阻”处理。
    #[tokio::test]
    async fn new_messages_only_go_to_peers_that_declared_them() {
        async fn sent_types(peer_features: Vec<String>) -> Vec<ControlMsg> {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let (ar, aw) = tokio::io::split(a);
            let (mut br, _bw) = tokio::io::split(b);
            let (h, _t) = spawn_channel(
                ar,
                aw,
                ChannelOptions {
                    peer_features,
                    ..Default::default()
                },
            );
            h.input_state(Some(InputBlock::ElevatedWindow));
            h.clip_mode(true);
            h.clip_text("文字");
            let mic = h.mic_mode(true);
            h.mic_state(&MicState::NoDevice);
            assert_eq!(
                mic.is_ok(),
                h.peer_supports(features::MIC),
                "对方没声明 mic 时 mic_mode 报不支持"
            );
            if mic.is_err() {
                assert_eq!(mic, Err(Error::MicUnsupported));
            }
            h.goodbye("完");
            let mut got = Vec::new();
            while let Ok(Some(m)) = read_msg::<_, ControlMsg>(&mut br).await {
                let bye = matches!(m, ControlMsg::Goodbye { .. });
                got.push(m);
                if bye {
                    break;
                }
            }
            got
        }
        let old = sent_types(vec![features::PROBE.into(), features::KEYMAP.into()]).await;
        assert_eq!(
            old,
            vec![ControlMsg::Goodbye {
                reason: "完".into()
            }]
        );
        let new = sent_types(my_features(true, true, true, false)).await;
        assert!(new.contains(&ControlMsg::MicMode { on: true }));
        assert!(new.contains(&ControlMsg::MicState {
            state: "no_device".into(),
            device: None
        }));
        // 本端声明了剪贴板等，但没声明麦克风：麦克风的消息不发。
        let no_mic = sent_types(my_features(true, true, false, false)).await;
        assert!(
            !no_mic
                .iter()
                .any(|m| matches!(m, ControlMsg::MicMode { .. } | ControlMsg::MicState { .. }))
        );
        assert!(new.contains(&ControlMsg::InputState {
            blocked: "elevated".into()
        }));
        assert!(new.contains(&ControlMsg::ClipboardMode { enabled: true }));
        assert!(new.iter().any(
            |m| matches!(m, ControlMsg::ClipboardText { parts: 1, text, .. } if text == "文字")
        ));
        assert_eq!(
            InputBlock::from_wire("将来的原因"),
            Some(InputBlock::Unknown)
        );
        assert_eq!(InputBlock::from_wire("none"), None);
        for b in [
            None,
            Some(InputBlock::ElevatedWindow),
            Some(InputBlock::SecureDesktop),
        ] {
            assert_eq!(InputBlock::from_wire(InputBlock::wire(b)), b);
        }
    }

    /// 回复迟迟不来：按调用方给的时间放弃，返回超时。
    #[tokio::test]
    async fn keymap_request_times_out() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let peer = tokio::spawn(async move {
            let _ = hello_as_host(&mut br, &mut bw, "被控", 47989, all_features()).await;
            while let Ok(Some(_)) = read_msg::<_, ControlMsg>(&mut br).await {}
            drop(bw);
        });
        let h = hello_as_controller(&mut ar, &mut aw, "主控", all_features())
            .await
            .unwrap();
        let (ctl, _t) = spawn_channel(
            ar,
            aw,
            ChannelOptions {
                peer_features: h.features,
                ..Default::default()
            },
        );
        let r = ctl.keymap_set("mac", Duration::from_millis(300)).await;
        assert_eq!(r, Err(Error::Timeout));
        peer.abort();
    }

    #[test]
    fn link_state_math() {
        let mut st = LinkState::default();
        let iv = Duration::from_secs(1);
        // 第一次报告只记下起点。
        let q = st.on_report(1000, 0, 500, None, iv);
        assert_eq!(q.incoming_delivery, None);
        // 对方又发了 1000 个（另有 100 个在对方本机丢了），本端收到 990 个。
        let q = st.on_report(2000, 100, 1490, Some(9_950), iv);
        assert!((q.incoming_delivery.unwrap() - 990.0 / 1100.0).abs() < 1e-9);
        assert_eq!(q.incoming_lost, 110);
        assert_eq!(q.outgoing_delivery, Some(0.995));
        assert_eq!(st.incoming_bp, Some(9000));
        // 窗口只保留最近 3 次。
        for i in 0..5u64 {
            st.on_report(3000 + i * 1000, 100, 2490 + i * 1000, None, iv);
        }
        let q = st.on_report(8000, 100, 7490, None, iv);
        assert_eq!(q.incoming_delivery, Some(1.0));
        assert_eq!(q.incoming_sent, 3000);
        assert_eq!(q.window_secs, 3.0);
        // 对方计数变小（不应发生）：重新开始。
        let q = st.on_report(10, 0, 9000, None, iv);
        assert_eq!(q.incoming_delivery, None);
        // 没有新数据：送达率未知。
        let q = st.on_report(10, 0, 9000, None, iv);
        assert_eq!(q.incoming_delivery, None);
    }
}
