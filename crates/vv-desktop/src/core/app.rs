//! [`Core`]：把被控端和主控端两个角色、设置、子进程管理串在一起。界面和无界面模式都只通过它工作。
//!
//! 所有耗时操作都在 tokio 运行时里进行；调用方只发指令（方法立即返回），通过 [`Core::state`]
//! 读状态快照，或订阅 [`CoreEvent`]（无界面模式打印进度用）。

use std::ffi::OsString;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use vv_agent::{ClipboardAccess, ClipboardSync, Direction, FileTransfer, PathMode, TransferEvent};

use super::builtin_server::{self, ServerCmd};
use super::child::SpawnFn;
use super::errors::friendly;
use super::host_ipc::{self, Command, IpcAddr, RemoteHost};
use super::input_guard::InputFacts;
use super::settings::{Settings, SettingsStore};
use super::state::{
    AdminView, CoreState, CtlPhase, HostPhase, LogExport, RelayConfirm, ServerPhase, ServerTest,
    TrustedPeer,
};
use super::sunshine::{DEFAULT_BASE_PORT, SupervisorOptions};
use super::{controller_role, host_role};

/// 环境变量（测试用）：见 [`CoreConfig::keymap_swap_anywhere`]。
pub const ENV_TEST_KEYMAP_SWAP: &str = "VV_TEST_KEYMAP_SWAP";

/// 启动 Moonlight 串流前的回调，参数是 Moonlight 的工作目录。
pub type BeforeStream = Arc<dyn Fn(Option<&std::path::Path>) + Send + Sync>;

/// 查一次“键盘鼠标是否被系统拦住”的事实（见 `platform::input_probe`；测试里可以换成假的）。
/// 返回 `None` 表示这次查不了。会在阻塞线程里调用。
pub type InputProbeFn = Arc<dyn Fn() -> Option<InputFacts> + Send + Sync>;

/// “允许控制本机”（被控）这一半跑在哪里。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HostBackend {
    /// 在本进程里跑（以前的做法，默认）。
    #[default]
    Local,
    /// 在后台被控进程里跑（`vvremote --headless host-service`）：本进程不跑被控流程和内置服务器，
    /// 经本机通道看它的状态、给它发命令（见 `core::host_ipc`）。主控这一半照旧在本进程里。
    Remote { addr: IpcAddr },
}

/// 核心的配置（多数字段只在测试里改）。
#[derive(Clone)]
pub struct CoreConfig {
    /// 数据目录：设置、连接库的密钥与信任列表、Sunshine 私有目录、日志。
    pub data_dir: PathBuf,
    /// 优先使用的 Sunshine 基准端口。
    pub default_base_port: u16,
    /// Sunshine 程序；`None` 表示按平台和设置查找。
    pub sunshine_program: Option<PathBuf>,
    /// 启动 Sunshine 的方式；`None` 表示用平台默认（macOS 上经 `open`）。
    pub sunshine_spawner: Option<SpawnFn>,
    pub supervisor: SupervisorOptions,
    /// Moonlight 程序；`None` 表示按平台和设置查找。
    pub moonlight_program: Option<PathBuf>,
    /// 以便携模式运行 Moonlight：用我们自己数据目录里独立的设置和配对身份，不碰用户自己装的 Moonlight。默认开启。
    pub portable_moonlight: bool,
    /// 启动 `Moonlight stream` 之前调用（参数是 Moonlight 的工作目录）。自检用来去掉 Moonlight 学到的直接地址。
    pub before_stream: Option<BeforeStream>,
    /// 主控端本地监听地址；`None` 表示按平台规则分配。
    pub listen_ip: Option<IpAddr>,
    /// 等 Moonlight 配对成功的最长时间。
    pub pair_timeout: Duration,
    /// 检查 Moonlight 配对是否成功的间隔。
    pub pair_poll: Duration,
    /// 启动 `pair` 之后过多久把 PIN 交给对方。
    pub pin_delay: Duration,
    /// 单次 `Moonlight list` 的超时。
    pub list_timeout: Duration,
    /// 连不上服务器时多久重试一次。
    pub host_retry: Duration,
    /// 被服务器拒绝访问（密钥不对，或本机时间不准）时多久重试一次（不会比 `host_retry` 更勤）。
    pub host_retry_denied: Duration,
    /// 连接库统计事件的间隔（界面上的延迟、码率按这个刷新）。
    pub stats_interval: Duration,
    /// 测试用：被控端不是 Windows 时也按 Mac 习惯互换按键（用来在 Mac 上验证换键位的整个流程和
    /// Sunshine 对这行配置的解析）。默认取环境变量 `VV_TEST_KEYMAP_SWAP`（非空即开）。
    pub keymap_swap_anywhere: bool,
    /// 被控端切换键位方案时，等新的画面服务准备好最多多久（超过就恢复原来的方案）。
    pub keymap_switch_limit: Duration,
    /// 本机剪贴板（同步剪贴板文字用）；`None` 不同步，也不向对方声明这个功能。
    /// 默认 `None`（测试里不碰真的剪贴板）；正式运行时由 `main` 设为 `platform::system_clipboard()`。
    pub clipboard: Option<Arc<dyn ClipboardAccess>>,
    /// 多久看一次剪贴板的变更计数。
    pub clipboard_poll: Duration,
    /// 被控端检测“键盘鼠标是否被系统拦住”的方法；`None` 不检测（默认只在 Windows 上有）。
    pub input_probe: Option<InputProbeFn>,
    /// 有主控端连着时多久检测一次。
    pub input_probe_interval: Duration,
    /// 同一个检测结果连续出现几次才算数（去抖）。
    pub input_debounce: u32,
    /// 启动时的命令行参数（不含程序名），以管理员身份重新启动时沿用。
    pub launch_args: Vec<OsString>,
    /// 测试用：控制远程电脑时只建到隧道为止（不启动 Moonlight、不配对画面、不打开画面），然后断开。
    pub tunnel_only: bool,
    /// 测试用：允许控制本机时，把对方的麦克风声音写成这个 WAV 文件，代替虚拟麦克风设备（界面上不出现）。
    pub mic_wav: Option<PathBuf>,
    /// 副屏的虚拟屏后端；`None` 表示按平台（macOS 的 `CGVirtualDisplay`、Windows 的 Virtual Display Driver）。
    /// 测试里（和无界面模式的 `--test-extend`）换成 [`super::extend::FakeBackend`]，不建屏。
    pub extend_backend: Option<Arc<dyn super::extend::DisplayBackend>>,
    /// 测试用：与 `tunnel_only` 和副屏方式一起用，副屏准备好之后保持这么久再结束（不打开画面）。
    pub extend_hold: Option<Duration>,
    /// 测试用：与 `tunnel_only` 一起用，隧道建好后打开麦克风、发这么多秒的测试音（440 Hz）代替真麦克风，
    /// 发完关掉麦克风再断开（界面上不出现）。
    pub mic_tone: Option<f64>,
    /// 被控这一半在哪里跑（默认本进程）。
    pub host_backend: HostBackend,
    /// 本核心就是后台被控进程（`host-service`）：接收目录固定为 `<数据目录>/received`、不能主动给对方发文件、
    /// 不检测“键鼠被系统拦住”、不提供“以管理员身份重新启动”，发布版不读开发用的环境变量覆盖项。
    pub host_service: bool,
    /// 后台服务方式下，连不上后台进程时多久重试一次。
    pub host_ipc_retry: Duration,
    /// 后台服务方式下，连上通道后先核对命名管道的所有者（Windows 完整安装时由 `main` 按注册表打开；
    /// 用 `--host-ipc` 手工指定时不核对）。见 `host_ipc::ConnectOptions`。
    pub host_ipc_verify_owner: bool,
    /// 后台服务方式下，后台进程导出日志的固定位置（Windows 完整安装时是 `%ProgramData%\vvremote\exports`）。
    /// 知道时，界面只接受这个文件夹里的压缩包。
    pub host_service_exports: Option<PathBuf>,
}

impl CoreConfig {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            default_base_port: DEFAULT_BASE_PORT,
            sunshine_program: None,
            sunshine_spawner: None,
            supervisor: SupervisorOptions::default(),
            moonlight_program: None,
            portable_moonlight: true,
            before_stream: None,
            listen_ip: None,
            pair_timeout: Duration::from_secs(45),
            pair_poll: Duration::from_millis(1000),
            pin_delay: Duration::from_millis(500),
            list_timeout: Duration::from_secs(10),
            host_retry: Duration::from_secs(10),
            host_retry_denied: super::errors::ACCESS_DENIED_RETRY,
            stats_interval: Duration::from_secs(2),
            keymap_swap_anywhere: std::env::var_os(ENV_TEST_KEYMAP_SWAP)
                .is_some_and(|v| !v.is_empty()),
            keymap_switch_limit: super::keymap::SWITCH_READY_LIMIT,
            clipboard: None,
            clipboard_poll: vv_agent::clipboard::DEFAULT_POLL,
            input_probe: crate::platform::input_probe_supported()
                .then(|| Arc::new(crate::platform::input_probe) as InputProbeFn),
            input_probe_interval: Duration::from_secs(1),
            input_debounce: 2,
            launch_args: Vec::new(),
            tunnel_only: false,
            mic_wav: None,
            mic_tone: None,
            extend_backend: None,
            extend_hold: None,
            host_backend: HostBackend::Local,
            host_service: false,
            host_ipc_retry: Duration::from_secs(3),
            host_ipc_verify_owner: false,
            host_service_exports: None,
        }
    }
}

/// 给无界面模式（和日志）的事件。
#[derive(Debug, Clone, PartialEq)]
pub enum CoreEvent {
    /// 一行进度说明。
    Progress(String),
    /// 第一次连接，需要配对码（附上一次的错误）。
    NeedPairingCode(Option<String>),
    /// 一次主控端会话结束：正常结束（含用户断开）为 `Ok`，出错为 `Err(说明)`。
    SessionEnded(Result<(), String>),
    /// 主控端会话的关键节点（自检用；界面不需要）。
    Milestone(Milestone),
    /// 计时节点（自检的计时表用）。
    Mark(Mark),
}

/// 计时节点来自哪一端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkRole {
    Host,
    Controller,
}

/// 一个计时节点：什么时候（本进程的单调时钟）、哪一端、发生了什么。
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    pub at: std::time::Instant,
    pub role: MarkRole,
    /// 固定的英文标识，例如 `sunshine_listening`、`first_dgram`。
    pub key: &'static str,
    /// 中文说明。
    pub label: String,
}

/// 主控端会话的关键节点。
#[derive(Debug, Clone, PartialEq)]
pub enum Milestone {
    /// 隧道已建立。`local_addr` 是 Moonlight 使用的本地地址。
    TunnelUp {
        host_name: String,
        local_addr: String,
        path_label: Option<String>,
        rtt_ms: Option<f64>,
    },
    /// Moonlight 已与对方配对；`already` 表示之前就配对过（这次没有运行 pair）。
    MoonlightPaired { already: bool },
    /// Moonlight 已开始串流。
    StreamStarted,
    /// 串流期间的一次统计。`loss` 是画面方向近几秒丢失的比例（对方支持时才有）。
    Stats {
        path_label: Option<String>,
        bitrate_mbps: f64,
        loss: Option<f64>,
    },
    /// 一次线路测速（开始串流前，或降低画质重连前）和据此选定的画质。
    Probe {
        /// 测速摘要；对方不支持或失败时是原因。
        summary: String,
        /// 测得的速度（kbps）；没测成时为 `None`。
        estimate_kbps: Option<u32>,
        at_least: bool,
        /// 干净速率（kbps，码率由它决定）；没测成时为 `None`。
        clean_kbps: Option<u32>,
        /// 选定的画质，例如“720P · 60 帧 · 2.3 Mbps”。
        chosen: String,
        chosen_kbps: u32,
        /// 给用户的提示。
        notice: Option<String>,
    },
    /// 因线路拥堵降低画质并重新打开了远程画面。`auto` 表示按设置自动做的。
    /// `stats_before` 是重开前那次串流的 Moonlight 统计。
    QualityLowered {
        auto: bool,
        plan: String,
        stats_before: Option<String>,
    },
    /// 串流结束；`stats` 是 Moonlight 打印的统计（原文）。
    StreamEnded { stats: Option<String> },
}

pub(crate) enum HostCmd {
    Stop(oneshot::Sender<()>),
    Regenerate,
    Resume,
    Revoke(String),
    /// 麦克风的设置变了；`restart` 为真时设备换了，正在用的要停掉、请对方重新打开。
    MicChanged {
        restart: bool,
    },
    /// 用户点了“结束副屏”。
    EndExtend,
}

pub(crate) enum CtlCmd {
    PairingCode(String),
    Disconnect,
    /// 用户点了“降低画质并重连”。
    LowerQuality,
    /// 用户打开或关闭麦克风。
    Mic(bool),
}

type Repaint = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct Inner {
    pub cfg: CoreConfig,
    pub rt: Handle,
    store: SettingsStore,
    state: Mutex<CoreState>,
    /// 用了临时设置（无界面模式的命令行覆盖项）时，这里是设置文件里的那份：之后的修改同时改两份，
    /// 但只把这一份写回文件，临时覆盖项不落盘。没用临时设置时为 `None`（状态里的就是文件里的）。
    persisted: Mutex<Option<Settings>>,
    repaint: Mutex<Option<Repaint>>,
    events: Mutex<Option<mpsc::UnboundedSender<CoreEvent>>>,
    host_tx: Mutex<Option<mpsc::UnboundedSender<HostCmd>>>,
    ctl_tx: Mutex<Option<mpsc::UnboundedSender<CtlCmd>>>,
    builtin_tx: Mutex<Option<mpsc::UnboundedSender<ServerCmd>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    path_mode: Mutex<PathMode>,
    use_encoder_memory: Mutex<bool>,
    pacing: Mutex<bool>,
    /// 剪贴板文字同步（有本机剪贴板时才有；开关跟着设置走）。被控端和主控端共用。
    pub clip: Option<ClipboardSync>,
    /// 文件互传（设置跟着设置走）。被控端和主控端共用。
    pub xfer: FileTransfer,
    /// 程序要退出（例如已经以管理员身份启动了新实例）：界面看到后不再询问，直接关闭窗口。
    quit: AtomicBool,
    /// 正在以管理员身份重新启动（等用户回答权限确认框）。
    relaunching: AtomicBool,
    /// 关闭“允许控制本机”时告诉主控端的话（没设时用默认的）。
    pub bye_reason: Mutex<Option<String>>,
    /// 允许控制本机时怎样放出对方的麦克风声音（正式运行是虚拟线缆，测试时可以是 WAV 文件）。
    pub mic_backend: Arc<dyn vv_agent::MicBackend>,
    /// 正式运行时的那个（设置变了要告诉它）；测试用 WAV 文件时为 `None`。
    mic_cpal: Option<Arc<super::mic::HostMicBackend>>,
    /// 最近一次交给它的麦克风设置（允许，设备名）。
    mic_applied: Mutex<(bool, String)>,
    /// 后台服务方式时：后台被控进程的代理。
    remote: OnceLock<Arc<RemoteHost>>,
    /// 最近一次“允许控制本机”出错停止，过一会儿重试有没有用（见 `host_role::fail`）。后台被控进程的看护用。
    pub host_retry_worthwhile: AtomicBool,
    /// 正在关闭的“允许控制本机”关好之后要再打开（服务器设置变了，或者关闭途中用户又打开了）。
    restart_pending: AtomicBool,
    /// 正在列本机的声音设备（设置页每隔几秒刷新一次，上一次没列完就不再开一次）。
    listing_audio: AtomicBool,
    /// 后台服务方式：“添加设备”页的连接码缓存（见 [`Core::join_code_view`]）。
    join_cache: Mutex<JoinCache>,
}

/// 从后台进程取来的连接码，以及它是按哪份设置取的。里面有访问密钥，不进日志（没有 `Debug`）。
#[derive(Default)]
struct JoinCache {
    /// 连接码由这些内容决定；变了就作废。
    key: Option<JoinKey>,
    value: Option<Result<String, String>>,
    fetched_at: Option<std::time::Instant>,
    inflight: bool,
}

/// 决定连接码内容的几样：服务器地址、访问密钥、名称、内置服务器的候选地址；再加上连没连着后台进程。
#[derive(Clone, PartialEq)]
struct JoinKey {
    servers: Vec<String>,
    access_key: String,
    names: (String, String),
    builtin: Vec<String>,
    connected: bool,
}

impl JoinKey {
    fn of(s: &CoreState) -> Self {
        Self {
            servers: s.settings.servers(),
            access_key: s.settings.access_key.clone(),
            names: (s.settings.server_name.clone(), s.device_name.clone()),
            builtin: s.builtin.addresses.clone(),
            connected: s.host_service.as_ref().is_some_and(|h| h.connected),
        }
    }
}

/// 退出时，正在关闭的“允许控制本机”最多等多久。
const HOST_STOP_LIMIT: Duration = Duration::from_secs(15);

/// 连接码缓存多久后再取一次。
const JOIN_REFRESH: Duration = Duration::from_secs(5);

/// “允许控制本机”启动时用到、改了要重新打开才生效的设置：服务器地址、访问密钥、本机名称。
fn host_inputs(s: &Settings) -> (Vec<String>, Option<String>, String) {
    (s.servers(), s.access_key_opt(), device_name_of(s))
}

impl Inner {
    /// 读不读开发用的环境变量覆盖项（见 [`host_ipc::env_overrides_allowed`]）。
    pub fn env_overrides_allowed(&self) -> bool {
        host_ipc::env_overrides_allowed(self.cfg.host_service, cfg!(debug_assertions))
    }

    /// 文件互传的设置。后台被控进程的接收目录固定为 `<数据目录>/received`（不看设置里的 `receive_dir`）。
    fn transfer_settings(&self) -> vv_agent::TransferSettings {
        transfer_settings_for(&self.cfg, &self.read(|s| s.settings.clone()))
    }

    /// 路径策略（默认自动；自检时可以强制只走中转）。
    pub fn path_mode(&self) -> PathMode {
        *self.path_mode.lock().expect("锁中毒")
    }

    /// 控制远程电脑时是否请对方平滑发送画面数据（默认是；测试时可以关掉做对照）。
    pub fn pacing(&self) -> bool {
        *self.pacing.lock().expect("锁中毒")
    }

    /// 修改状态并通知界面重绘。
    pub fn update(&self, f: impl FnOnce(&mut CoreState)) {
        f(&mut self.state.lock().expect("锁中毒"));
        self.repaint();
    }

    pub fn repaint(&self) {
        let r = self.repaint.lock().expect("锁中毒").clone();
        if let Some(r) = r {
            r();
        }
    }

    pub fn snapshot(&self) -> CoreState {
        self.state.lock().expect("锁中毒").clone()
    }

    /// 只读状态的一部分（不克隆整份）。
    pub fn read<T>(&self, f: impl FnOnce(&CoreState) -> T) -> T {
        f(&self.state.lock().expect("锁中毒"))
    }

    /// 剪贴板同步的开关、文件互传的设置、麦克风的设置跟着设置走。
    fn sync_clipboard_switch(&self) {
        if let Some(c) = &self.clip {
            c.set_enabled(self.read(|s| s.settings.clipboard_sync));
        }
        self.xfer.set_settings(self.transfer_settings());
        self.sync_mic_settings();
    }

    /// 麦克风的设置变了：告诉放声音的那一方，并请被控端重新告诉主控端们（设备换了时停掉正在用的）。
    fn sync_mic_settings(&self) {
        let now = self.read(|s| {
            (
                s.settings.mic_allow,
                s.settings.mic_output.trim().to_string(),
            )
        });
        let restart = {
            let mut g = self.mic_applied.lock().expect("锁中毒");
            if *g == now {
                return;
            }
            let restart = g.1 != now.1;
            *g = now.clone();
            restart
        };
        tracing::info!(
            "[麦克风] 设置：{}允许对方使用麦克风，设备{}",
            if now.0 { "" } else { "不" },
            if now.1.is_empty() {
                "自动识别".to_string()
            } else {
                format!("手动指定「{}」", now.1)
            }
        );
        if let Some(b) = &self.mic_cpal {
            b.set(now.0, &now.1);
        }
        if let Some(tx) = self.host_tx.lock().expect("锁中毒").as_ref() {
            let _ = tx.send(HostCmd::MicChanged { restart });
        }
    }

    /// 把文件互传的列表抄进状态（界面每帧读状态）。
    fn refresh_transfers(&self) {
        let items = self.xfer.list();
        let peers = self.xfer.peers();
        self.update(|s| {
            s.transfers.items = items;
            s.transfers.peers = peers;
        });
    }

    /// 文件互传的事件：更新列表；开始接收、收好、失败时给一句提示并写进进度（无界面模式会打印出来）；
    /// 收到文件时请系统提醒用户（用户可能正看着远程画面窗口，而不是 vv远程 的窗口）。
    fn on_transfer_event(&self, e: TransferEvent) {
        let line = match &e {
            TransferEvent::Updated => None,
            TransferEvent::ReceiveStarted {
                peer_name,
                name,
                size,
                ..
            } => Some(format!(
                "正在接收「{peer_name}」发来的「{name}」（{}）",
                vv_agent::transfer::human_bytes(*size)
            )),
            TransferEvent::Received {
                peer_name, path, ..
            } => Some(format!(
                "已收到「{peer_name}」发来的「{}」",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            )),
            TransferEvent::Sent {
                peer_name, name, ..
            } => Some(format!("「{name}」已发给「{peer_name}」")),
            TransferEvent::Failed { name, reason, .. } => {
                Some(format!("「{name}」没传成：{reason}"))
            }
        };
        let attention = matches!(
            e,
            TransferEvent::ReceiveStarted { .. } | TransferEvent::Received { .. }
        );
        if let Some(l) = &line {
            self.progress(format!("[文件] {l}"));
        }
        self.refresh_transfers();
        if line.is_some() || attention {
            self.update(|s| {
                if let Some(l) = line {
                    s.toast = Some(l);
                }
                if attention {
                    s.transfers.attention += 1;
                }
            });
        }
    }

    pub fn emit(&self, e: CoreEvent) {
        if let Some(tx) = self.events.lock().expect("锁中毒").as_ref() {
            let _ = tx.send(e);
        }
    }

    /// 一个计时节点。
    pub fn mark(&self, role: MarkRole, key: &'static str, label: impl Into<String>) {
        let label = label.into();
        tracing::debug!("计时：{key} {label}");
        self.emit(CoreEvent::Mark(Mark {
            at: std::time::Instant::now(),
            role,
            key,
            label,
        }));
    }

    /// 启动 Sunshine 时是否使用记住的编码器。
    pub fn use_encoder_memory(&self) -> bool {
        *self.use_encoder_memory.lock().expect("锁中毒")
    }

    /// 一行进度：写日志，并发给订阅者。
    pub fn progress(&self, s: impl Into<String>) {
        let s = s.into();
        tracing::info!("{s}");
        self.emit(CoreEvent::Progress(s));
    }

    /// 一行含配对码之类密钥的进度：订阅者（无界面模式打印到屏幕上）看到 `shown`，日志文件里只写 `logged`。
    pub fn progress_secret(&self, shown: impl Into<String>, logged: impl Into<String>) {
        tracing::info!("{}", logged.into());
        self.emit(CoreEvent::Progress(shown.into()));
    }

    pub fn settings(&self) -> Settings {
        self.state.lock().expect("锁中毒").settings.clone()
    }

    /// 修改并保存设置。用了临时设置时（见 [`Core::use_settings_temporarily`]），`f` 同时作用于
    /// 这次运行用的设置和设置文件里的那份，只把后者写回文件，所以 `f` 可能被调用两次。
    pub fn modify_settings(&self, mut f: impl FnMut(&mut Settings)) -> Result<(), String> {
        let s = {
            let mut st = self.state.lock().expect("锁中毒");
            f(&mut st.settings);
            st.device_name = device_name_of(&st.settings);
            let mut persisted = self.persisted.lock().expect("锁中毒");
            match persisted.as_mut() {
                Some(p) => {
                    f(p);
                    p.clone()
                }
                None => st.settings.clone(),
            }
        };
        self.repaint();
        self.sync_clipboard_switch();
        self.store.save(&s)
    }

    pub fn device_name(&self) -> String {
        self.state.lock().expect("锁中毒").device_name.clone()
    }

    /// 等正在关闭的“允许控制本机”收完尾，最多等 `limit`；到时还没好就记一行日志，返回 `false`。
    async fn wait_host_stopped(&self, limit: Duration) -> bool {
        let t = std::time::Instant::now();
        while self.read(|s| s.host.phase == HostPhase::Stopping) {
            if t.elapsed() >= limit {
                tracing::warn!(
                    "[本机] “允许控制本机”{} 秒还没有关好，不再等，继续退出",
                    limit.as_secs()
                );
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    }

    pub fn track(&self, h: tokio::task::JoinHandle<()>) {
        let mut t = self.tasks.lock().expect("锁中毒");
        t.retain(|h| !h.is_finished());
        t.push(h);
    }

    /// 连上服务器后，用服务器告诉的候选地址刷新设置里保存的（见 `vv_client::servers::merge_candidates`）。
    /// 本机正当服务器时不改（本机总是用 127.0.0.1）。只改“这次用的就是它”的那份设置：无界面模式用临时
    /// 服务器地址时，不会把临时地址写进设置文件。
    pub fn refresh_candidates(&self, url: &str, advertised: &[String]) {
        if advertised.is_empty() || self.read(|s| s.settings.builtin_server.enabled) {
            return;
        }
        let changed = std::cell::Cell::new(false);
        let r = self.modify_settings(|s| {
            let cur = s.servers();
            if !cur
                .iter()
                .any(|c| vv_client::servers::canon(c) == vv_client::servers::canon(url))
            {
                return;
            }
            let new = vv_client::servers::merge_candidates(&cur, url, advertised);
            let canon: Vec<String> = cur.iter().map(|c| vv_client::servers::canon(c)).collect();
            if new != canon {
                s.set_servers(&new);
                changed.set(true);
            }
        });
        if changed.get() {
            tracing::info!(
                "[服务器] 按服务器的最新情况更新了候选地址（现在 {} 个）",
                self.read(|s| s.settings.servers().len())
            );
        }
        if let Err(e) = r {
            tracing::warn!("{e}");
        }
    }

    /// 内置服务器打开着、但还没启动好时，等它最多 `max`（被控端、主控端连接本机服务器之前用）。
    pub async fn wait_builtin_ready(&self, max: Duration) {
        if !self.read(|s| s.settings.builtin_server.enabled) {
            return;
        }
        let deadline = tokio::time::Instant::now() + max;
        while tokio::time::Instant::now() < deadline {
            if !matches!(
                self.read(|s| s.builtin.phase.clone()),
                ServerPhase::Starting
            ) && self.builtin_tx.lock().expect("锁中毒").is_some()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// 从文件读信任列表（被控端没在运行时用）。
    pub fn load_trusted(&self) -> Vec<TrustedPeer> {
        vv_agent::trusted_devices(&self.cfg.data_dir)
            .unwrap_or_default()
            .into_iter()
            .map(|d| TrustedPeer {
                peer_id: d.peer_id,
                name: d.name,
                paired_at: d.paired_at,
            })
            .collect()
    }
}

/// 后台服务方式：请后台进程导出它那边的日志，核对它给的位置后，复制到界面这份 `local_zip` 的旁边
/// （`<同名>-后台服务.zip`）。返回复制出来的文件；失败时是给用户看的一句话。
async fn fetch_service_logs(
    inner: &Arc<Inner>,
    r: &RemoteHost,
    local_zip: &std::path::Path,
) -> Result<PathBuf, String> {
    let connected = inner.read(|s| s.host_service.as_ref().is_some_and(|h| h.connected));
    if !connected {
        return Err("后台服务没有在运行，下面只有界面这边的日志。".into());
    }
    if !r.supports(host_ipc::FEATURE_EXPORT_LOGS) {
        return Err(host_ipc::OLD_SERVICE_NO_EXPORT.into());
    }
    let reply = r
        .request_timeout(Command::ExportLogs, Duration::from_secs(120))
        .await
        .map_err(|e| format!("没能导出后台服务的日志（{e}），下面只有界面这边的日志。"))?;
    let value = reply
        .value
        .ok_or_else(|| "后台服务的回答里没有压缩包的位置".to_string())?;
    let expected = inner.cfg.host_service_exports.clone();
    let stem = local_zip
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "vv远程-日志".into());
    let dst = local_zip.with_file_name(format!("{stem}-后台服务.zip"));
    tokio::task::spawn_blocking(move || {
        let src = host_ipc::accept_service_export(&value, expected.as_deref())?;
        std::fs::copy(&src, &dst).map_err(|e| format!("复制不了后台服务导出的日志（{e}）"))?;
        tracing::info!(
            "[通道] 已把后台服务导出的日志 {} 复制到 {}",
            src.display(),
            dst.display()
        );
        Ok(dst)
    })
    .await
    .unwrap_or_else(|e| Err(format!("复制时出了意外（{e}）")))
}

fn transfer_settings_for(cfg: &CoreConfig, s: &Settings) -> vv_agent::TransferSettings {
    let mut t = s.transfer_settings();
    if cfg.host_service {
        t.receive_dir = host_ipc::service_receive_dir(&cfg.data_dir);
    }
    t
}

fn device_name_of(s: &Settings) -> String {
    let n = s.device_name.trim();
    if n.is_empty() {
        crate::platform::computer_name()
    } else {
        n.to_string()
    }
}

/// 应用的核心。克隆开销很小（内部是 `Arc`）。
#[derive(Clone)]
pub struct Core {
    inner: Arc<Inner>,
}

impl Core {
    /// 读取设置并创建核心（不会自动打开任何角色）。必须给一个 tokio 运行时。
    pub fn new(rt: Handle, mut cfg: CoreConfig) -> Self {
        if cfg.host_service {
            // 后台被控进程：高权限，没有“键鼠被系统拦住”的问题；发布版不读开发用的环境变量。
            cfg.input_probe = None;
            if !host_ipc::env_overrides_allowed(true, cfg!(debug_assertions)) {
                cfg.keymap_swap_anywhere = false;
            }
        }
        let remote_addr = match &cfg.host_backend {
            HostBackend::Remote { addr } => Some(addr.clone()),
            HostBackend::Local => None,
        };
        let store = SettingsStore::new(&cfg.data_dir);
        let (settings, settings_note) = store.load_with_note();
        let mut state = CoreState {
            device_name: device_name_of(&settings),
            settings,
            ..Default::default()
        };
        let (can_relaunch, running_as_admin) = crate::platform::admin_status();
        // 设置文件读不了、改用了默认设置：告诉用户原来的文件在哪。
        state.toast = settings_note;
        state.admin = AdminView {
            // 后台服务方式（两头都是）：被控由高权限的后台进程负责，不需要“以管理员身份重新启动”。
            can_relaunch: can_relaunch && !cfg.host_service && remote_addr.is_none(),
            running_as_admin,
        };
        if running_as_admin {
            tracing::info!("[权限] 本程序正以管理员身份运行");
        }
        let clip = cfg.clipboard.clone().map(|a| {
            ClipboardSync::with_poll(a, state.settings.clipboard_sync, cfg.clipboard_poll)
        });
        let xfer =
            FileTransfer::with_runtime(transfer_settings_for(&cfg, &state.settings), rt.clone());
        let mic_applied = (
            state.settings.mic_allow,
            state.settings.mic_output.trim().to_string(),
        );
        let (mic_backend, mic_cpal): (Arc<dyn vv_agent::MicBackend>, _) = match &cfg.mic_wav {
            Some(p) => (
                Arc::new(vv_agent::mic::wav::WavBackend::new(p.clone())),
                None,
            ),
            None => {
                let b = Arc::new(super::mic::HostMicBackend::new(
                    mic_applied.0,
                    &mic_applied.1,
                ));
                (b.clone(), Some(b))
            }
        };
        state.host.trusted = vv_agent::trusted_devices(&cfg.data_dir)
            .unwrap_or_default()
            .into_iter()
            .map(|d| TrustedPeer {
                peer_id: d.peer_id,
                name: d.name,
                paired_at: d.paired_at,
            })
            .collect();
        if remote_addr.is_some() {
            state.host.phase = HostPhase::Starting("正在连接后台服务…".into());
            state.host_service = Some(super::state::HostServiceView::default());
        }
        let core = Self {
            inner: Arc::new(Inner {
                cfg,
                rt,
                store,
                state: Mutex::new(state),
                persisted: Mutex::new(None),
                repaint: Mutex::new(None),
                events: Mutex::new(None),
                host_tx: Mutex::new(None),
                ctl_tx: Mutex::new(None),
                builtin_tx: Mutex::new(None),
                tasks: Mutex::new(Vec::new()),
                path_mode: Mutex::new(PathMode::Auto),
                use_encoder_memory: Mutex::new(true),
                pacing: Mutex::new(true),
                clip,
                xfer,
                quit: AtomicBool::new(false),
                relaunching: AtomicBool::new(false),
                bye_reason: Mutex::new(None),
                mic_backend,
                mic_cpal,
                mic_applied: Mutex::new(mic_applied),
                remote: OnceLock::new(),
                host_retry_worthwhile: AtomicBool::new(true),
                restart_pending: AtomicBool::new(false),
                listing_audio: AtomicBool::new(false),
                join_cache: Mutex::new(JoinCache::default()),
            }),
        };
        if let Some(addr) = remote_addr {
            let r = RemoteHost::start(
                &core.inner,
                addr,
                core.inner.cfg.host_ipc_retry,
                host_ipc::ConnectOptions {
                    verify_owner: core.inner.cfg.host_ipc_verify_owner,
                },
            );
            let _ = core.inner.remote.set(r);
        }
        let weak = Arc::downgrade(&core.inner);
        core.inner.xfer.set_listener(move |e| {
            if let Some(inner) = weak.upgrade() {
                inner.on_transfer_event(e);
            }
        });
        core
    }

    /// 状态变化时调用（界面用它请求重绘）。
    pub fn set_repaint(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.inner.repaint.lock().expect("锁中毒") = Some(Arc::new(f));
    }

    /// 订阅事件（只保留最后一个订阅者）。
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<CoreEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.inner.events.lock().expect("锁中毒") = Some(tx);
        rx
    }

    pub fn state(&self) -> CoreState {
        self.inner.snapshot()
    }

    /// 只读状态的一部分（不克隆整份）。
    pub fn with_state<T>(&self, f: impl FnOnce(&CoreState) -> T) -> T {
        self.inner.read(f)
    }

    pub fn config(&self) -> &CoreConfig {
        &self.inner.cfg
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings()
    }

    /// 保存设置（整份替换，界面的“保存”用）。整份替换之后就不再有临时设置了。
    ///
    /// 后台服务方式：照常存进自己的设置文件，并把整份设置推给后台进程（它只采用被控相关的字段）。
    /// “允许控制本机”正开着、改动影响到它时，见 [`Core::apply_host_inputs`]。
    pub fn save_settings(&self, s: Settings) -> Result<(), String> {
        *self.inner.persisted.lock().expect("锁中毒") = None;
        let before = host_inputs(&self.inner.settings());
        self.inner.modify_settings(|cur| *cur = s.clone())?;
        if let Some(r) = self.remote() {
            self.remote_fire(
                r,
                Command::PushSettings {
                    settings: Box::new(s),
                },
            );
            return Ok(());
        }
        self.apply_host_inputs(&before);
        self.resume_host_if_waiting();
        Ok(())
    }

    /// 保存设置之后：服务器地址、访问密钥或本机名称变了，而“允许控制本机”正开着，就自动重新打开它，
    /// 免得它一直用旧的设置（例如地址抄错时一直重试连不上的地址）。有设备正连着时不动，免得把对方断开。
    fn apply_host_inputs(&self, before: &(Vec<String>, Option<String>, String)) {
        if host_inputs(&self.inner.settings()) == *before {
            return;
        }
        if self.inner.read(|s| s.host.connected.is_empty()) {
            self.restart_host_if_running();
        } else {
            self.inner
                .progress("[本机] 设置变了，但有设备正在控制本机，重新打开“允许控制本机”后才生效");
        }
    }

    // ---------------- 后台服务方式（见 `core::host_ipc`） ----------------

    /// 后台服务方式时的后台被控进程代理。
    fn remote(&self) -> Option<Arc<RemoteHost>> {
        self.inner.remote.get().cloned()
    }

    /// 被控这一半是不是跑在后台进程里（后台服务方式）。
    pub fn is_remote_host(&self) -> bool {
        self.inner.remote.get().is_some()
    }

    /// 后台服务方式：发一条命令，不等回答；失败时显示原因。
    fn remote_fire(&self, r: Arc<RemoteHost>, cmd: Command) {
        let inner = self.inner.clone();
        let h = self.inner.rt.spawn(async move {
            if let Err(e) = r.request(cmd).await {
                inner.update(|s| s.toast = Some(e));
            }
        });
        self.inner.track(h);
    }

    /// 后台服务方式：发一条命令并等回答（界面线程也可以调用，最多等十几秒）。
    fn remote_call(
        &self,
        r: &Arc<RemoteHost>,
        cmd: Command,
    ) -> Result<host_ipc::ReplyBody, String> {
        r.request_blocking(&self.inner.rt, cmd)
    }

    /// 后台被控进程：界面推来了设置，只采用被控相关的字段（见 `Settings::adopt_pushed`）。返回有没有变化。
    /// “允许控制本机”因为还没有选服务器而停着、现在有服务器了时自动重新打开。
    pub fn adopt_pushed_settings(&self, pushed: &Settings) -> Result<bool, String> {
        let mut changed = false;
        let before = host_inputs(&self.inner.settings());
        self.inner
            .modify_settings(|s| changed |= s.adopt_pushed(pushed))?;
        if changed {
            tracing::info!("[通道] 采用了界面推来的设置（只取被控相关的几项）");
        }
        self.apply_host_inputs(&before);
        self.resume_host_if_waiting();
        Ok(changed)
    }

    /// 从文件重新读一遍信任列表（导入身份之后）。
    pub fn reload_trusted(&self) {
        let t = self.inner.load_trusted();
        self.inner.update(|s| s.host.trusted = t);
    }

    /// 后台服务方式：打开后台进程收别人发到本机的文件的文件夹。
    pub fn open_host_receive_dir(&self) {
        if self.inner.cfg.host_service {
            return;
        }
        match self
            .inner
            .read(|s| s.host_service.as_ref().and_then(|h| h.receive_dir.clone()))
        {
            Some(d) if d.is_dir() => crate::platform::open_folder(&d),
            Some(_) => self.toast("还没有收到过别人发到本机的文件"),
            None => self.open_receive_dir(),
        }
    }

    /// 显示一条一次性的提示。
    pub fn toast(&self, text: impl Into<String>) {
        let t = text.into();
        self.inner.update(|s| s.toast = Some(t));
    }

    pub fn clear_toast(&self) {
        self.inner.update(|s| s.toast = None);
    }

    /// 显示完了：清掉这一条（期间已经换成别的提示时不动）。
    pub fn clear_toast_if(&self, shown: &str) {
        self.inner.update(|s| {
            if s.toast.as_deref() == Some(shown) {
                s.toast = None;
            }
        });
    }

    /// 后台被控进程：把提示取走（没有时为 `None`），由通道转发给界面。
    pub(crate) fn take_toast(&self) -> Option<String> {
        self.inner.state.lock().expect("锁中毒").toast.take()
    }

    pub(crate) fn inner(&self) -> &Arc<Inner> {
        &self.inner
    }

    /// 后台被控进程：开始看护“允许控制本机”和内置服务器，出错停止后自动重试（见 `core::watchdog`）。
    /// 别的进程（图形界面、无界面模式）不看护，返回 `None`。
    pub fn start_service_watchdog(
        &self,
        opts: super::watchdog::WatchdogOptions,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.inner.cfg.host_service.then(|| {
            self.inner
                .rt
                .spawn(super::watchdog::run(self.clone(), opts))
        })
    }

    // ---------------- 导出日志 ----------------

    /// 把日志打成一个压缩包（在后台进行，结果写在 `state().log_export`）。
    /// 成功后用系统的文件管理器打开压缩包所在的文件夹（界面用；无界面模式直接调用 [`super::log_export::export`]）。
    ///
    /// 后台服务方式：另外请后台进程把它那边的日志打成一个压缩包（放在它固定的导出位置），再复制到本机的导出文件夹里，
    /// 和界面这份放在一起（文件名后面加“-后台服务”）。后台进程连不上、是旧版本或导出失败时，只导出界面这份并说明原因。
    pub fn export_logs(&self) {
        // 后台被控进程不导出到界面、不打开文件夹（它的日志经 `ExportLogs` 命令导出）。
        if self.inner.cfg.host_service {
            return;
        }
        if matches!(self.inner.snapshot().log_export, Some(LogExport::Working)) {
            return;
        }
        self.inner
            .update(|s| s.log_export = Some(LogExport::Working));
        let inner = self.inner.clone();
        let remote = self.remote();
        let h = self.inner.rt.spawn(async move {
            let dir = inner.cfg.data_dir.clone();
            let settings = inner.settings();
            let r = tokio::task::spawn_blocking(move || {
                super::log_export::export(&dir, Some(&settings))
            })
            .await
            .unwrap_or_else(|e| Err(format!("导出时出了意外（{e}）")));
            let st = match r {
                Ok(r) => {
                    let folder = r
                        .zip_path
                        .parent()
                        .map(std::path::Path::to_path_buf)
                        .unwrap_or_default();
                    let (service_zip, note) = match remote {
                        Some(rh) => match fetch_service_logs(&inner, &rh, &r.zip_path).await {
                            Ok(p) => (Some(p), None),
                            Err(e) => {
                                tracing::warn!("[通道] 没能导出后台服务的日志：{e}");
                                (None, Some(e))
                            }
                        },
                        None => (None, None),
                    };
                    crate::platform::open_folder(&folder);
                    LogExport::Done {
                        zip: r.zip_path,
                        folder,
                        service_zip,
                        note,
                    }
                }
                Err(e) => {
                    tracing::warn!("导出日志失败：{e}");
                    LogExport::Failed(e)
                }
            };
            inner.update(|s| s.log_export = Some(st));
        });
        self.inner.track(h);
    }

    /// 关掉“导出日志”的结果提示。
    pub fn dismiss_log_export(&self) {
        self.inner.update(|s| {
            if !matches!(s.log_export, Some(LogExport::Working)) {
                s.log_export = None;
            }
        });
    }

    // ---------------- 被控端 ----------------

    /// 打开或关闭“允许控制本机”（同时记住这个选择，下次启动时恢复）。
    pub fn set_host_enabled(&self, on: bool) {
        if let Some(r) = self.remote() {
            return self.remote_fire(r, Command::SetHostEnabled { on });
        }
        if let Err(e) = self.inner.modify_settings(|s| s.host_enabled = on) {
            tracing::warn!("{e}");
        }
        if on {
            self.start_host_without_remembering();
        } else {
            self.stop_host();
        }
    }

    /// 打开“允许控制本机”，但不改设置里记住的选择（无界面模式用）。
    pub fn start_host_without_remembering(&self) {
        if let Some(r) = self.remote() {
            return self.remote_fire(r, Command::SetHostEnabled { on: true });
        }
        // 判断和改阶段在同一把锁里做，连着调用两次也只会启动一份。
        let try_start = || {
            let mut st = self.inner.state.lock().expect("锁中毒");
            match st.host.phase {
                HostPhase::Off | HostPhase::Failed(_) => {
                    st.host.phase = HostPhase::Starting("正在准备…".into());
                    true
                }
                // 正在关闭：记下来，关好之后再打开。
                HostPhase::Stopping => {
                    self.inner.restart_pending.store(true, Ordering::SeqCst);
                    false
                }
                HostPhase::Starting(_) | HostPhase::Running => false,
            }
        };
        if !try_start() {
            return;
        }
        self.inner.restart_pending.store(false, Ordering::SeqCst);
        self.inner.repaint();
        let (tx, rx) = mpsc::unbounded_channel();
        *self.inner.host_tx.lock().expect("锁中毒") = Some(tx);
        let inner = self.inner.clone();
        let h = self.inner.rt.spawn(host_role::run(inner, rx));
        self.inner.track(h);
    }

    /// 设置之后启动的被控端和主控端会话所用的路径策略（默认自动）。
    /// 两端应一致；只在自检里用来强制走中转。已经在运行的不受影响。
    pub fn set_path_mode(&self, mode: PathMode) {
        *self.inner.path_mode.lock().expect("锁中毒") = mode;
    }

    /// 之后开始的控制会话是否请对方平滑发送画面数据（默认是）。只在测试里关掉，用来对照。
    pub fn set_pacing(&self, on: bool) {
        *self.inner.pacing.lock().expect("锁中毒") = on;
    }

    /// 之后启动 Sunshine 时是否使用记住的编码器（默认使用；自检用来对比）。
    /// 不使用时照样会在 Sunshine 选定编码器后记下来。
    pub fn set_use_encoder_memory(&self, on: bool) {
        *self.inner.use_encoder_memory.lock().expect("锁中毒") = on;
    }

    /// 关闭“允许控制本机”，但不改设置里记住的选择（无界面模式、自检用）。
    pub fn stop_host_without_remembering(&self) {
        if let Some(r) = self.remote() {
            return self.remote_fire(r, Command::SetHostEnabled { on: false });
        }
        self.stop_host();
    }

    fn stop_host(&self) {
        self.stop_host_then(false);
    }

    /// 关闭“允许控制本机”；`reopen` 时关好之后再打开（用那时最新的设置）。
    fn stop_host_then(&self, reopen: bool) {
        self.inner.restart_pending.store(reopen, Ordering::SeqCst);
        let tx = self.inner.host_tx.lock().expect("锁中毒").take();
        let Some(tx) = tx else {
            self.inner.update(|s| {
                if matches!(s.host.phase, HostPhase::Failed(_)) {
                    s.host.phase = HostPhase::Off;
                }
            });
            return;
        };
        let (done_tx, done_rx) = oneshot::channel();
        if tx.send(HostCmd::Stop(done_tx)).is_ok() {
            self.inner.update(|s| {
                if !matches!(s.host.phase, HostPhase::Failed(_) | HostPhase::Off) {
                    s.host.phase = HostPhase::Stopping;
                }
            });
            let me = self.clone();
            let h = self.inner.rt.spawn(async move {
                let _ = done_rx.await;
                // 在锁里取走“还要打开”的记号：与 `start_host_without_remembering` 里记下它的那一步不会错开。
                let mut reopen = false;
                me.inner.update(|s| {
                    if matches!(s.host.phase, HostPhase::Failed(_) | HostPhase::Stopping) {
                        s.host.phase = HostPhase::Off;
                    }
                    reopen = me.inner.restart_pending.swap(false, Ordering::SeqCst);
                });
                if reopen {
                    me.start_host_without_remembering();
                }
            });
            self.inner.track(h);
        } else {
            self.inner.update(|s| s.host.phase = HostPhase::Off);
            if reopen {
                self.start_host_without_remembering();
            }
        }
    }

    /// 只在这次运行中使用这份设置，不写回文件（无界面模式的命令行覆盖项用）。之后运行中对设置的修改
    /// （记住连过的电脑、测速结果、编码器等）照常写回文件，但写的是设置文件里原来的那份加上这些修改，
    /// 临时覆盖项（服务器、分辨率、码率、自动降画质等）不会落盘。
    pub fn use_settings_temporarily(&self, s: Settings) {
        {
            // 先锁状态再锁这一份（与 modify_settings 的加锁顺序相同）。
            let st = self.inner.state.lock().expect("锁中毒");
            let mut p = self.inner.persisted.lock().expect("锁中毒");
            if p.is_none() {
                *p = Some(st.settings.clone());
            }
        }
        self.inner.update(|st| {
            st.device_name = device_name_of(&s);
            st.settings = s;
        });
        self.inner.sync_clipboard_switch();
    }

    fn host_cmd(&self, c: HostCmd) -> bool {
        self.inner
            .host_tx
            .lock()
            .expect("锁中毒")
            .as_ref()
            .is_some_and(|tx| tx.send(c).is_ok())
    }

    /// 换一个配对码。
    pub fn regenerate_pairing_code(&self) {
        if let Some(r) = self.remote() {
            return self.remote_fire(r, Command::RegeneratePairingCode);
        }
        self.host_cmd(HostCmd::Regenerate);
    }

    /// 立即恢复接受新设备配对。
    pub fn resume_pairing(&self) {
        if let Some(r) = self.remote() {
            return self.remote_fire(r, Command::ResumePairing);
        }
        self.host_cmd(HostCmd::Resume);
    }

    /// 移除对一台主控端的信任（正在连着的会被断开）。被控端没在运行时直接改信任列表文件。
    pub fn revoke(&self, peer_id: &str) {
        if let Some(r) = self.remote() {
            return self.remote_fire(
                r,
                Command::Revoke {
                    peer_id: peer_id.to_string(),
                },
            );
        }
        if !self.host_cmd(HostCmd::Revoke(peer_id.to_string())) {
            host_role::revoke_in_file(&self.inner, peer_id);
        }
    }

    /// 正在运行的“允许控制本机”重新打开一次（服务器设置变了之后）。没在运行时什么也不做。
    fn restart_host_if_running(&self) {
        let running = matches!(
            self.inner.snapshot().host.phase,
            HostPhase::Running | HostPhase::Starting(_)
        );
        if !running {
            return;
        }
        self.inner
            .progress("[本机] 设置变了，重新打开“允许控制本机”");
        self.stop_host_then(true);
    }

    // ---------------- 内置服务器 ----------------

    /// 打开或关闭“把这台电脑当服务器”（记住这个选择，下次启动时恢复）。
    ///
    /// 打开时：生成（或读出）访问密钥，把本机的服务器设置改成 `http://127.0.0.1:端口` 加这个密钥（原来的服务器设置被替换），
    /// 启动服务器；“允许控制本机”正开着时自动重新打开。关闭时停掉服务器（本机的服务器设置不动，界面会请用户另选）。
    pub fn set_builtin_server(&self, on: bool) -> Result<(), String> {
        if let Some(r) = self.remote() {
            return self
                .remote_call(&r, Command::SetBuiltinServer { on })
                .map(|_| ());
        }
        if on {
            let dir = builtin_server::server_dir(&self.inner.cfg.data_dir);
            let key = builtin_server::load_or_create_access_key(&dir)?;
            self.inner.modify_settings(|s| {
                s.builtin_server.enabled = true;
                s.set_servers(&[builtin_server::local_url(s.builtin_server.port)]);
                s.access_key = key.clone();
                s.server_name.clear();
            })?;
            self.start_builtin();
            self.restart_host_if_running();
            self.resume_host_if_waiting();
        } else {
            // 本机的服务器设置还指着自己（127.0.0.1）时清空：服务器关了，再连它只会每隔几秒失败一次。
            // 清空后“允许控制本机”停在“还没有选服务器”，等用户另选好再自动打开。
            let mut cleared = false;
            self.inner.modify_settings(|s| {
                s.builtin_server.enabled = false;
                let list = s.servers();
                if !list.is_empty() && list.iter().all(|u| vv_client::servers::is_loopback(u)) {
                    s.set_servers(&[]);
                    s.access_key.clear();
                    s.server_name.clear();
                    cleared = true;
                }
            })?;
            self.stop_builtin();
            if cleared {
                self.restart_host_if_running();
            }
        }
        Ok(())
    }

    /// “允许控制本机”因为还没有选服务器而停着、现在有服务器了：自动重新打开。
    fn resume_host_if_waiting(&self) {
        let waiting = matches!(
            &self.inner.snapshot().host.phase,
            HostPhase::Failed(m) if m == host_role::NO_SERVER
        );
        if waiting && !self.inner.settings().servers().is_empty() {
            self.inner
                .progress("[本机] 选好了服务器，重新打开“允许控制本机”");
            self.start_host_without_remembering();
        }
    }

    /// 启动内置服务器（按设置里的端口），不改设置里的开关。已经在运行时什么也不做。
    pub fn start_builtin(&self) {
        if let Some(r) = self.remote() {
            return self.remote_fire(r, Command::BuiltinStart);
        }
        let mut g = self.inner.builtin_tx.lock().expect("锁中毒");
        if g.as_ref().is_some_and(|tx| !tx.is_closed()) {
            return;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        *g = Some(tx);
        drop(g);
        self.inner
            .update(|s| s.builtin.phase = ServerPhase::Starting);
        let inner = self.inner.clone();
        let h = self.inner.rt.spawn(builtin_server::run(inner, rx));
        self.inner.track(h);
    }

    /// 无界面模式：只在这次运行中把本机当服务器（不改设置文件），本机的服务器设置也临时指向它。
    pub fn start_builtin_temporarily(&self) -> Result<(), String> {
        if self.is_remote_host() {
            return Err("后台服务方式下不能临时把本机当服务器".into());
        }
        let dir = builtin_server::server_dir(&self.inner.cfg.data_dir);
        let key = builtin_server::load_or_create_access_key(&dir)?;
        let mut s = self.inner.settings();
        s.builtin_server.enabled = true;
        s.set_servers(&[builtin_server::local_url(s.builtin_server.port)]);
        s.access_key = key;
        s.server_name.clear();
        self.use_settings_temporarily(s);
        self.start_builtin();
        Ok(())
    }

    /// 停掉内置服务器（不改设置里的开关），等它关好（最多几秒）。
    fn stop_builtin(&self) {
        let tx = self.inner.builtin_tx.lock().expect("锁中毒").take();
        match tx {
            Some(tx) => {
                let (done_tx, done_rx) = oneshot::channel();
                if tx.send(ServerCmd::Stop(done_tx)).is_ok() {
                    let h = self.inner.rt.spawn(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(5), done_rx).await;
                    });
                    self.inner.track(h);
                }
            }
            None => self.inner.update(|s| {
                s.builtin.phase = ServerPhase::Off;
                s.builtin.addresses.clear();
            }),
        }
    }

    /// 端口被占时：换成一组空闲的端口，重新启动服务器（和“允许控制本机”）。返回新的端口。
    pub fn builtin_use_free_ports(&self) -> Result<u16, String> {
        if let Some(r) = self.remote() {
            let v = self.remote_call(&r, Command::BuiltinUseFreePorts)?;
            return v
                .value
                .and_then(|v| v.as_u64())
                .and_then(|p| u16::try_from(p).ok())
                .ok_or_else(|| "后台服务的回答不对".to_string());
        }
        let b = self.inner.settings().builtin_server;
        let from = builtin_server::Ports::from_settings(&b);
        // 先停掉自己（自己占着的端口也算“被占”），再找。
        self.stop_builtin_and_wait();
        let p = builtin_server::find_free_ports(&from)
            .ok_or_else(|| "附近的端口都被占用了，请重启电脑后再试。".to_string())?;
        let port = p.http;
        self.inner.modify_settings(|s| {
            s.builtin_server.port = p.http;
            s.builtin_server.relay_start = *p.relay.start();
            if s.builtin_server.enabled {
                s.set_servers(&[builtin_server::local_url(p.http)]);
            }
        })?;
        self.inner.progress(format!(
            "[服务器] 改用端口 {port}（中转 {}-{}）",
            p.relay.start(),
            p.relay.end()
        ));
        if self.inner.settings().builtin_server.enabled {
            self.start_builtin();
            self.restart_host_if_running();
        }
        Ok(port)
    }

    fn stop_builtin_and_wait(&self) {
        let tx = self.inner.builtin_tx.lock().expect("锁中毒").take();
        if let Some(tx) = tx {
            let (done_tx, done_rx) = oneshot::channel();
            if tx.send(ServerCmd::Stop(done_tx)).is_ok() {
                let rt = self.inner.rt.clone();
                // 可能在运行时里（无界面模式）也可能不在（界面线程）：另起一个线程等。
                let _ = std::thread::spawn(move || {
                    rt.block_on(async {
                        let _ = tokio::time::timeout(Duration::from_secs(5), done_rx).await;
                    })
                })
                .join();
            }
        }
    }

    /// 修改“对外地址”（详细信息里手填的）。服务器正在运行时马上重新算一次候选地址（不用重启服务器）。
    pub fn set_public_address(&self, addr: &str) -> Result<(), String> {
        if let Some(r) = self.remote() {
            return self
                .remote_call(
                    &r,
                    Command::SetPublicAddress {
                        address: addr.to_string(),
                    },
                )
                .map(|_| ());
        }
        let a = addr.trim().to_string();
        if !a.is_empty() {
            let port = self.inner.settings().builtin_server.port;
            if builtin_server::normalize_public_address(&a, port).is_none() {
                return Err("对外地址的格式不对：请填域名或 IP 地址，可以带端口，例如 home.example.com 或 203.0.113.5:7843。".into());
            }
        }
        self.inner
            .modify_settings(|s| s.builtin_server.public_address = a.clone())?;
        if let Some(tx) = self.inner.builtin_tx.lock().expect("锁中毒").as_ref() {
            let _ = tx.send(ServerCmd::Refresh);
        }
        Ok(())
    }

    /// 用连接码配置服务器：解析、写进设置（服务器地址、访问密钥、服务器名称）。本机正当服务器时先关掉它。
    /// “允许控制本机”正开着时自动重新打开。返回解析出的内容（界面显示“已加入「书房电脑」”）。
    pub fn apply_join_code(&self, text: &str) -> Result<vv_proto::joincode::JoinCode, String> {
        let c =
            vv_proto::joincode::decode(text).map_err(|e| vv_proto::joincode::explain(text, e))?;
        if let Some(r) = self.remote() {
            self.remote_call(
                &r,
                Command::ApplyJoinCode {
                    code: text.to_string(),
                },
            )?;
            // 自己这份（主控也用）马上跟上，不等下一条状态快照。
            self.inner.modify_settings(|s| {
                builtin_server::apply_join_code(s, &c);
                s.builtin_server.enabled = false;
            })?;
            return Ok(c);
        }
        if self.inner.settings().builtin_server.enabled {
            self.set_builtin_server(false)?;
        }
        self.inner
            .modify_settings(|s| builtin_server::apply_join_code(s, &c))?;
        tracing::info!(
            "[服务器] 用连接码配置了服务器（{} 个地址{}）",
            c.servers.len(),
            if c.access_key.is_some() {
                "，带访问密钥"
            } else {
                ""
            }
        );
        self.restart_host_if_running();
        self.resume_host_if_waiting();
        Ok(c)
    }

    /// “添加设备”里显示的连接码（见 [`builtin_server::join_code`]）。里面有访问密钥，不要写进日志。
    pub fn join_code(&self) -> Result<String, String> {
        if let Some(r) = self.remote() {
            return self
                .remote_call(&r, Command::JoinCode)?
                .value
                .and_then(|v| v.as_str().map(str::to_string))
                .ok_or_else(|| "后台服务的回答不对".to_string());
        }
        builtin_server::join_code(&self.inner.snapshot())
    }

    /// “添加设备”页每一帧都调用的版本：从不等待。被控在本进程里时直接算；后台服务方式下只读缓存，
    /// 内容变了或过了几秒就在后台再取一次（取到后请求重绘）。还没取到时为 `None`。
    pub fn join_code_view(&self) -> Option<Result<String, String>> {
        let Some(r) = self.remote() else {
            return Some(builtin_server::join_code(&self.inner.snapshot()));
        };
        let key = self.inner.read(JoinKey::of);
        let mut c = self.inner.join_cache.lock().expect("锁中毒");
        if c.key.as_ref() != Some(&key) {
            c.key = Some(key.clone());
            c.value = None;
            c.fetched_at = None;
        }
        if !c.inflight && c.fetched_at.is_none_or(|t| t.elapsed() >= JOIN_REFRESH) {
            c.inflight = true;
            let inner = self.inner.clone();
            let h = self.inner.rt.spawn(async move {
                let v = r.request(Command::JoinCode).await.and_then(|b| {
                    b.value
                        .and_then(|v| v.as_str().map(str::to_string))
                        .ok_or_else(|| "后台服务的回答不对".to_string())
                });
                {
                    let mut c = inner.join_cache.lock().expect("锁中毒");
                    c.inflight = false;
                    // 等回答期间内容又变了：这份作废，下一帧再取。
                    if c.key.as_ref() == Some(&key) {
                        c.value = Some(v);
                        c.fetched_at = Some(std::time::Instant::now());
                    }
                }
                inner.repaint();
            });
            self.inner.track(h);
        }
        c.value.clone()
    }

    // ---------------- 主控端 ----------------

    /// 开始连接一台远程电脑。`pairing_code` 只在第一次连接时需要。
    pub fn connect(&self, device_code: &str, pairing_code: Option<String>) {
        self.connect_with(device_code, pairing_code, false);
    }

    /// 连接；`extend` 为真时“当作对方的副屏”（只影响这一次连接）：请对方建一块虚拟屏，远程画面显示那块屏。
    pub fn connect_with(&self, device_code: &str, pairing_code: Option<String>, extend: bool) {
        // 后台被控进程不去控制别的电脑（那会启动画面客户端，而它以高权限运行）。
        if self.inner.cfg.host_service {
            tracing::warn!("[安全] 后台被控进程不去连接别的电脑，已忽略");
            return;
        }
        let phase = self.inner.snapshot().ctl.phase;
        if !matches!(phase, CtlPhase::Idle | CtlPhase::Failed { .. }) {
            return;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        *self.inner.ctl_tx.lock().expect("锁中毒") = Some(tx);
        let inner = self.inner.clone();
        let code = device_code.to_string();
        let h = self
            .inner
            .rt
            .spawn(controller_role::run(inner, code, pairing_code, extend, rx));
        self.inner.track(h);
    }

    /// 提交用户输入的配对码。
    pub fn submit_pairing_code(&self, code: &str) {
        if let Some(tx) = self.inner.ctl_tx.lock().expect("锁中毒").as_ref() {
            let _ = tx.send(CtlCmd::PairingCode(code.to_string()));
        }
    }

    /// 断开（或取消正在进行的连接）。
    pub fn disconnect(&self) {
        if let Some(tx) = self.inner.ctl_tx.lock().expect("锁中毒").as_ref() {
            let _ = tx.send(CtlCmd::Disconnect);
        }
    }

    /// 被控端：结束正在进行的副屏（删掉虚拟屏、画面服务改回原来的屏）。
    pub fn end_extend(&self) {
        if let Some(r) = self.remote() {
            return self.remote_fire(r, Command::EndExtend);
        }
        if let Some(tx) = self.inner.host_tx.lock().expect("锁中毒").as_ref() {
            let _ = tx.send(HostCmd::EndExtend);
        }
    }

    /// 降低画质并重新打开远程画面（隧道不断）。只在串流期间有效。
    pub fn lower_quality(&self) {
        if let Some(tx) = self.inner.ctl_tx.lock().expect("锁中毒").as_ref() {
            let _ = tx.send(CtlCmd::LowerQuality);
        }
    }

    /// 控制远程电脑时打开或关闭麦克风（只在“已连接”时有效）。
    pub fn set_mic(&self, on: bool) {
        if let Some(tx) = self.inner.ctl_tx.lock().expect("锁中毒").as_ref() {
            let _ = tx.send(CtlCmd::Mic(on));
        }
    }

    /// 在后台重新列一遍本机的声音设备（设置页打开时和打开期间每隔几秒调用），结果放进状态的 `audio_devices`。
    pub fn refresh_audio_devices(&self) {
        if self.inner.listing_audio.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.inner.clone();
        let h = self.inner.rt.spawn(async move {
            let r = tokio::task::spawn_blocking(super::mic::list_devices).await;
            inner.listing_audio.store(false, Ordering::SeqCst);
            if let Ok(d) = r
                && inner.read(|s| s.audio_devices.as_ref() != Some(&d))
            {
                inner.update(|s| s.audio_devices = Some(d));
            }
        });
        self.inner.track(h);
    }

    /// 剪贴板文字同步（有本机剪贴板时才有）。
    pub fn clipboard(&self) -> Option<ClipboardSync> {
        self.inner.clip.clone()
    }

    // ---------------- 文件互传 ----------------

    /// 文件互传（测试和无界面模式用）。
    pub fn transfer(&self) -> FileTransfer {
        self.inner.xfer.clone()
    }

    /// 把选好（或拖进窗口）的文件发给 `peer_id`。文件夹不发，给一句说明；经服务器中转时先请用户确认一次
    /// （确认框见 `state().transfers.confirm`），直连时直接开始。
    pub fn request_send(&self, peer_id: &str, paths: Vec<PathBuf>) {
        // 后台被控进程不提供“主动给对方发文件”的入口（否则等于让普通用户借高权限进程读任意文件）。
        if self.inner.cfg.host_service {
            tracing::warn!("[文件] 后台被控进程不主动发文件，已拒绝");
            return;
        }
        // 后台服务方式：连着本机的设备由后台进程负责，这边不能给它们发。
        if self.is_remote_host()
            && self.inner.read(|s| {
                s.ctl.host_peer.as_deref() != Some(peer_id)
                    && s.host.connected.iter().any(|c| c.peer_id == peer_id)
            })
        {
            self.toast(host_ipc::REMOTE_NO_SEND);
            return;
        }
        let (folders, files): (Vec<PathBuf>, Vec<PathBuf>) =
            paths.into_iter().partition(|p| p.is_dir());
        if !folders.is_empty() {
            self.toast(if files.is_empty() {
                "暂时只能发送文件，不能发送文件夹。可以先把文件夹压缩成一个文件再发送"
            } else {
                "文件夹没有发送（暂时只能发送文件，可以先压缩成一个文件）"
            });
        }
        if files.is_empty() {
            return;
        }
        if let Err(e) = self.inner.xfer.can_send_to(peer_id) {
            self.toast(friendly(&e));
            return;
        }
        let peer = self
            .inner
            .xfer
            .peers()
            .into_iter()
            .find(|p| p.peer_id == peer_id);
        match peer {
            Some(p) if p.relayed => {
                let limit = self.inner.read(|s| s.settings.relay_file_mbps);
                let total_bytes = files
                    .iter()
                    .filter_map(|f| std::fs::metadata(f).ok())
                    .map(|m| m.len())
                    .sum();
                self.inner.update(|s| {
                    s.transfers.confirm = Some(RelayConfirm {
                        peer_id: p.peer_id,
                        peer_name: p.name,
                        files,
                        total_bytes,
                        limit_mbps: limit,
                    })
                });
            }
            _ => self.send_now(peer_id, files),
        }
    }

    /// 用户回答了“经服务器中转，确定发送吗”。
    pub fn confirm_send(&self, ok: bool) {
        let c = {
            let mut st = self.inner.state.lock().expect("锁中毒");
            st.transfers.confirm.take()
        };
        self.inner.repaint();
        if let (true, Some(c)) = (ok, c) {
            self.send_now(&c.peer_id, c.files);
        }
    }

    fn send_now(&self, peer_id: &str, files: Vec<PathBuf>) {
        let mut errors = Vec::new();
        for f in &files {
            if let Err(e) = self.inner.xfer.send_file(peer_id, f) {
                errors.push(friendly(&e));
            }
        }
        if let Some(e) = errors.first() {
            self.toast(e.clone());
        }
        self.inner.refresh_transfers();
    }

    pub fn cancel_transfer(&self, id: vv_agent::TransferId) {
        self.inner.xfer.cancel(id);
    }

    pub fn retry_transfer(&self, id: vv_agent::TransferId) {
        self.inner.xfer.retry(id);
    }

    pub fn dismiss_transfer(&self, id: vv_agent::TransferId) {
        self.inner.xfer.dismiss(id);
    }

    /// 清掉列表里已经结束的传输。
    pub fn clear_finished_transfers(&self) {
        self.inner.xfer.clear_finished();
    }

    /// 打开一个传输的文件所在的文件夹（收到的文件：保存的位置；发出的文件：源文件的位置）。不打开文件本身。
    pub fn reveal_transfer(&self, id: vv_agent::TransferId) {
        if self.inner.cfg.host_service {
            return;
        }
        let Some(t) = self.inner.xfer.get(id) else {
            return;
        };
        match (&t.path, t.direction) {
            (Some(p), _) if p.exists() => crate::platform::reveal_file(p),
            (_, Direction::Receive) => self.open_receive_dir(),
            _ => self.toast("找不到这个文件了"),
        }
    }

    /// 打开接收文件夹（还没有时先建好）。
    pub fn open_receive_dir(&self) {
        if self.inner.cfg.host_service {
            return;
        }
        let d = self.inner.settings().receive_dir_path();
        let _ = std::fs::create_dir_all(&d);
        crate::platform::open_folder(&d);
    }

    /// 有没有正在进行（排队、等待、核对、传输中）的传输。
    pub fn transfers_active(&self) -> bool {
        self.inner
            .xfer
            .list()
            .iter()
            .any(|t| !t.state.is_finished())
    }

    /// 程序是否要退出（界面据此直接关闭窗口，见 [`Core::relaunch_as_admin`]）。
    pub fn quit_requested(&self) -> bool {
        self.inner.quit.load(Ordering::SeqCst)
    }

    /// 以管理员身份重新启动（只有 Windows 上有）：弹出系统的权限确认框，用户同意后启动新实例
    /// （同一个数据目录、原来的其它参数），本实例随后正常收尾退出（告诉主控端“正在以管理员身份重新启动”）；
    /// 用户取消时什么都不变，提示一句“已取消”。
    pub fn relaunch_as_admin(&self) {
        if self.inner.cfg.host_service {
            return;
        }
        let admin = self.inner.read(|s| s.admin);
        if !admin.can_relaunch || admin.running_as_admin {
            return;
        }
        if self.inner.relaunching.swap(true, Ordering::SeqCst) {
            return;
        }
        let args =
            crate::platform::relaunch_args(&self.inner.cfg.launch_args, &self.inner.cfg.data_dir);
        tracing::info!("[权限] 用户要求以管理员身份重新启动，正在请系统确认");
        let inner = self.inner.clone();
        let h = self.inner.rt.spawn(async move {
            let r = tokio::task::spawn_blocking(move || crate::platform::relaunch_as_admin(&args))
                .await
                .unwrap_or_else(|e| {
                    Err(crate::platform::RelaunchError::Failed(format!(
                        "出了意外（{e}）"
                    )))
                });
            inner.relaunching.store(false, Ordering::SeqCst);
            match r {
                Ok(()) => {
                    tracing::info!("[权限] 已用管理员身份启动新的 vv远程，本程序收尾后退出");
                    *inner.bye_reason.lock().expect("锁中毒") =
                        Some("对方正在以管理员身份重新启动 vv远程，请稍后重新连接".into());
                    inner.quit.store(true, Ordering::SeqCst);
                    inner.repaint();
                }
                Err(crate::platform::RelaunchError::Cancelled) => {
                    tracing::info!("[权限] 用户在权限确认框里取消了，照常运行");
                    inner.update(|s| s.toast = Some("已取消".into()));
                }
                Err(e) => {
                    let why = match e {
                        crate::platform::RelaunchError::Failed(m) => m,
                        _ => "这个系统上不支持".into(),
                    };
                    tracing::warn!("[权限] 没能以管理员身份重新启动：{why}");
                    inner.update(|s| s.toast = Some(format!("没能以管理员身份重新启动：{why}")));
                }
            }
        });
        self.inner.track(h);
    }

    /// 关掉错误提示，回到主界面。
    pub fn dismiss_error(&self) {
        self.inner.update(|s| {
            if matches!(s.ctl.phase, CtlPhase::Failed { .. }) {
                s.ctl.phase = CtlPhase::Idle;
            }
        });
    }

    /// 给记住的电脑改名。
    pub fn rename_host(&self, device_code: &str, name: &str) {
        if let Err(e) = self.inner.modify_settings(|s| {
            s.rename(device_code, name);
        }) {
            self.toast(e);
        }
    }

    /// 忘记一台电脑：从列表里去掉，并忘记它的身份（下次连接需要重新输入配对码）。
    pub fn forget_host(&self, device_code: &str) {
        if let Err(e) = self.inner.modify_settings(|s| {
            s.forget(device_code);
        }) {
            self.toast(e);
        }
        if let Err(e) = vv_agent::forget_host(&self.inner.cfg.data_dir, device_code) {
            self.toast(friendly(&e));
        }
    }

    // ---------------- 设置 ----------------

    /// 测试能否连上服务器（结果写在 `state().server_test`）。`servers` 是一组候选地址（只有一个也行）。
    pub fn test_server(&self, servers: &[String], access_key: &str) {
        let servers: Vec<String> = vv_agent::server_list(
            "",
            &servers
                .iter()
                .map(|s| super::settings::normalize_server(s))
                .collect::<Vec<_>>(),
        );
        let key = access_key.trim().to_string();
        let inner = self.inner.clone();
        inner.update(|s| s.server_test = Some(ServerTest::Testing));
        let h = self.inner.rt.spawn(async move {
            let r = if servers.is_empty() {
                ServerTest::Failed("请先填写服务器地址。".into())
            } else {
                // 顺带判断本机网络类型（与检查服务器同时进行；判断不出或出错时不显示）。
                let net = async {
                    tokio::time::timeout(
                        Duration::from_secs(12),
                        vv_agent::check_network_any(&servers),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                };
                let check = tokio::time::timeout(
                    Duration::from_secs(15),
                    vv_agent::check_servers(&servers, (!key.is_empty()).then_some(key.as_str())),
                );
                let (r, net) = tokio::join!(check, net);
                if let Some(n) = &net {
                    tracing::info!(
                        "[网络] 测试连接时判断本机网络：{}。{}",
                        n.details(),
                        n.summary()
                    );
                    super::network::save_latest(&inner.cfg.data_dir, "测试连接", n, None);
                    let line = super::network::local_sentence(n);
                    if line.is_some() {
                        inner.update(|s| s.local_net = line);
                    }
                }
                let net_text = net
                    .as_ref()
                    .and_then(super::network::test_sentence)
                    .unwrap_or_default();
                match r {
                    Ok(Ok((c, _))) => ServerTest::Ok(format!(
                        "连接成功（服务器版本 {}{}）。{net_text}",
                        c.version,
                        if c.relay {
                            "，已开启中转"
                        } else {
                            "，未开启中转：双方网络都比较严格时可能连不上"
                        }
                    )),
                    Ok(Err(e)) => ServerTest::Failed(friendly(&e)),
                    Err(_) => {
                        ServerTest::Failed("等了 15 秒服务器都没有回应，请检查地址和端口。".into())
                    }
                }
            };
            inner.update(|s| s.server_test = Some(r));
        });
        self.inner.track(h);
    }

    /// 在后台判断一次本机网络（主界面上显示一句话）。没设置服务器时什么也不做；出错时只写日志。
    pub fn refresh_network(&self) {
        let servers = self.inner.settings().servers();
        if servers.is_empty() {
            return;
        }
        let inner = self.inner.clone();
        let h = self.inner.rt.spawn(async move {
            // 本机正当服务器时，等它启动好再判断（不然第一次会连不上）。
            inner.wait_builtin_ready(Duration::from_secs(8)).await;
            match tokio::time::timeout(
                Duration::from_secs(15),
                vv_agent::check_network_any(&servers),
            )
            .await
            {
                Ok(Ok(r)) => {
                    tracing::info!(
                        "[网络] 启动时判断本机网络：{}。{}",
                        r.details(),
                        r.summary()
                    );
                    super::network::save_latest(&inner.cfg.data_dir, "启动", &r, None);
                    let line = super::network::local_sentence(&r);
                    // 角色已经报告过更新的结论时不覆盖。
                    inner.update(|s| {
                        if s.local_net.is_none() {
                            s.local_net = line;
                        }
                    });
                }
                Ok(Err(e)) => tracing::info!("[网络] 启动时没能判断本机网络：{e}"),
                Err(_) => tracing::info!("[网络] 启动时判断本机网络超时"),
            }
        });
        self.inner.track(h);
    }

    pub fn clear_server_test(&self) {
        self.inner.update(|s| s.server_test = None);
    }

    // ---------------- 新版本提醒（见 `core::update`） ----------------

    /// 图形界面启动时调用：先按上次的检查结果显示提醒（不联网），再在后台按时自动检查
    /// （启动约 30 秒后一次，之后每 24 小时一次；设置里关掉了就不查）。无界面模式、自检、截图模式不调用。
    pub fn start_update_checks(&self) {
        super::update::start_auto(&self.inner);
    }

    /// 设置里的“现在检查”：结果写在 `state().update.check`。
    pub fn check_update_now(&self) {
        let inner = self.inner.clone();
        let h = self
            .inner
            .rt
            .spawn(async move { super::update::run_check(&inner, true).await });
        self.inner.track(h);
    }

    /// “这个版本不再提醒”。
    pub fn ignore_update(&self, version: &str) {
        super::update::ignore_version(&self.inner, version);
    }

    /// 提示条上的“关闭”：本次运行里不再显示这个版本的提示。
    pub fn close_update_banner(&self) {
        self.inner.update(|s| {
            s.update.closed_version = s.update.banner.take().map(|b| b.version);
        });
    }

    /// “去下载”：用系统浏览器打开固定的下载页（不使用清单里的任何网址）。
    pub fn open_download_page(&self) {
        if self.inner.cfg.host_service {
            return;
        }
        tracing::info!("[更新] 打开下载页 {}", vv_client::update::DOWNLOAD_PAGE);
        crate::platform::open_url(vv_client::update::DOWNLOAD_PAGE);
    }

    /// 退出前调用：停止两个角色和所有子进程，最多等 `max`。
    pub async fn shutdown(&self, max: Duration) {
        self.disconnect();
        // 后台服务方式：只断开与后台进程的连接，后台进程（和“允许控制本机”）照常运行。
        if let Some(r) = self.remote() {
            r.stop();
        }
        let server_tx = self.inner.builtin_tx.lock().expect("锁中毒").take();
        // 正在重新打开的不要再打开了。
        self.inner.restart_pending.store(false, Ordering::SeqCst);
        let tx = self.inner.host_tx.lock().expect("锁中毒").take();
        let remote = self.is_remote_host();
        let host_done = async {
            if let Some(tx) = tx {
                let (done_tx, done_rx) = oneshot::channel();
                if tx.send(HostCmd::Stop(done_tx)).is_ok() {
                    let _ = done_rx.await;
                }
            } else if !remote {
                // 已经在关闭（刚点了关闭，或者正因为换设置而重新打开）：等它收完尾，免得留下画面服务。
                self.inner.wait_host_stopped(HOST_STOP_LIMIT).await;
            }
        };
        let inner = self.inner.clone();
        let ctl_done = async move {
            loop {
                let busy = !matches!(
                    inner.snapshot().ctl.phase,
                    CtlPhase::Idle | CtlPhase::Failed { .. }
                );
                if !busy {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        if tokio::time::timeout(max, async { tokio::join!(host_done, ctl_done) })
            .await
            .is_err()
        {
            tracing::warn!("{} 秒内没有收完尾，不再等，继续退出", max.as_secs());
        }
        // 内置服务器最后停（被控端告别时还要用它）。
        if let Some(tx) = server_tx {
            let (done_tx, done_rx) = oneshot::channel();
            if tx.send(ServerCmd::Stop(done_tx)).is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(3), done_rx).await;
            }
        }
    }

    /// 同步版本的 [`Core::shutdown`]（界面线程退出时用）。
    pub fn shutdown_blocking(&self, max: Duration) {
        let me = self.clone();
        let _ = std::thread::spawn(move || {
            me.inner.rt.block_on(me.shutdown(max));
        })
        .join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 收尾卡住（一直停在“正在关闭”）时，退出不会一直等下去；关好了就马上返回。
    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_for_a_stuck_stop_is_bounded() {
        let dir = std::env::temp_dir().join(format!("vv-app-{:x}", rand::random::<u64>()));
        let core = Core::new(
            tokio::runtime::Handle::current(),
            CoreConfig::new(dir.clone()),
        );
        core.inner.update(|s| s.host.phase = HostPhase::Stopping);
        let t = std::time::Instant::now();
        assert!(
            !core
                .inner
                .wait_host_stopped(Duration::from_millis(200))
                .await
        );
        core.shutdown(Duration::from_millis(300)).await;
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        core.inner.update(|s| s.host.phase = HostPhase::Off);
        assert!(core.inner.wait_host_stopped(Duration::from_secs(5)).await);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 连上服务器后用服务器告诉的候选地址刷新设置；无界面模式的临时地址不落盘；本机当服务器时不改。
    #[test]
    fn candidates_are_refreshed_only_where_used() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = std::env::temp_dir().join(format!("vv-app-{:x}", rand::random::<u64>()));
        let core = Core::new(rt.handle().clone(), CoreConfig::new(dir.clone()));
        let mut s = core.settings();
        s.set_servers(&["http://192.168.1.5:7843".into()]);
        core.save_settings(s).unwrap();
        let adv = vec![
            "http://192.168.1.6:7843".to_string(),
            "http://[2001:db8::6]:7843".to_string(),
        ];
        // 旧服务器（没告诉候选地址）：不变。
        core.inner
            .refresh_candidates("http://192.168.1.5:7843", &[]);
        assert_eq!(core.settings().servers().len(), 1);
        core.inner
            .refresh_candidates("http://192.168.1.5:7843", &adv);
        assert_eq!(
            core.settings().servers(),
            vec![
                "http://192.168.1.5:7843".to_string(),
                "http://192.168.1.6:7843".into(),
                "http://[2001:db8::6]:7843".into()
            ]
        );
        assert_eq!(SettingsStore::new(&dir).load().servers().len(), 3);

        // 临时用别的服务器（无界面模式的 --server）：只改这次运行用的，不写进文件。
        let mut t = core.settings();
        t.set_servers(&["http://203.0.113.9:7843".into()]);
        core.use_settings_temporarily(t);
        core.inner.refresh_candidates(
            "http://203.0.113.9:7843",
            &["http://198.51.100.9:7843".to_string()],
        );
        assert_eq!(core.settings().servers().len(), 2);
        assert_eq!(SettingsStore::new(&dir).load().servers().len(), 3);

        // 本机当服务器：不改。
        let mut b = core.settings();
        b.builtin_server.enabled = true;
        b.set_servers(&["http://127.0.0.1:7843".into()]);
        core.save_settings(b).unwrap();
        core.inner.refresh_candidates("http://127.0.0.1:7843", &adv);
        assert_eq!(
            core.settings().servers(),
            vec!["http://127.0.0.1:7843".to_string()]
        );
        drop(core);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
