//! 界面和无界面模式读取的状态快照。全部是普通数据，可以克隆，也可以手工构造（截图模式的示例数据）。

use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::quality::LineLevel;
use super::settings::Settings;

/// “允许控制本机”的阶段。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub enum HostPhase {
    #[default]
    Off,
    /// 正在启动（附当前步骤）。
    Starting(String),
    Running,
    /// 正在关闭。
    Stopping,
    /// 出错停止（附原因）。
    Failed(String),
}

/// 当前连着本机的一台主控端。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectedPeer {
    pub peer_id: String,
    pub name: String,
    /// “直连”或“中转”。
    pub path_label: Option<String>,
    pub rtt_ms: Option<f64>,
}

/// 本机信任的一台主控端。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub peer_id: String,
    pub name: String,
    /// 配对时间（Unix 秒）。
    pub paired_at: u64,
}

/// 被控端（允许控制本机）的状态。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostView {
    pub phase: HostPhase,
    pub device_code: Option<String>,
    pub pairing_code: Option<String>,
    /// 暂停接受新设备配对，直到这个时间（经本机通道传时写成 Unix 毫秒）。
    #[serde(with = "unix_ms_opt")]
    pub paused_until: Option<SystemTime>,
    pub connected: Vec<ConnectedPeer>,
    pub trusted: Vec<TrustedPeer>,
    /// 实际使用的 Sunshine 基准端口。
    pub base_port: Option<u16>,
    /// 不影响运行、但用户应该知道的问题（例如画面服务正在重启、没有检测到显示器）。
    pub notice: Option<String>,
    /// 与服务器之间的问题：失去联系，或者这个网络要先登录（两者不会同时出现）。与 `notice`（画面服务的问题）
    /// 分开放，互不覆盖；恢复后清掉。旧的后台进程不发这个字段，按没有处理。
    pub server_notice: Option<String>,
    /// 远程的键盘鼠标正被系统拦住（只在 Windows 上、有主控端连着时检测）。
    pub input_notice: Option<InputNotice>,
    /// 麦克风（把对方的声音放进本机的虚拟麦克风）。
    pub mic: HostMicView,
    /// 副屏（把别的设备当作这台电脑的扩展屏）。
    pub extend: HostExtendView,
}

/// 本机能不能做副屏（查过之后才有）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExtendDriver {
    /// 能做（附后端的名字）。
    Ready(String),
    /// 要先装虚拟显示器驱动（附说明）。
    Missing(String),
    /// 这个系统做不了（附原因）。
    Unsupported(String),
}

/// 被控端的副屏情况。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostExtendView {
    /// 本机能不能做副屏（“允许控制本机”打开时查一次，收到请求时再查）。
    pub driver: Option<ExtendDriver>,
    /// 正在当副屏的设备名和模式（例如“1920×1080 · 60 帧”）。
    pub active: Option<(String, String)>,
    /// 正在为这台设备准备副屏（建屏、重启画面服务）。
    pub starting: Option<String>,
}

/// 被控端的麦克风情况。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostMicView {
    /// 已经查过本机的设备（没查过时不显示“没有设备”之类的话）。
    pub checked: bool,
    /// 认出来的虚拟麦克风设备（没有时为 `None`）。
    pub device: Option<String>,
    /// 它同时是系统的默认播放设备（电脑的所有声音都会进到这个“麦克风”里）。
    pub default_output: bool,
    /// 正在用麦克风的主控端名字和设备名。
    pub active: Option<(String, String)>,
}

/// 远程的键盘鼠标被系统拦住时，被控端界面上的提示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputNotice {
    /// 一两句话，例如“现在最前面的窗口（任务管理器）需要管理员权限，远程的键盘鼠标控制不了它。……”
    pub text: String,
    /// 以管理员身份重新启动能解决（前台窗口权限更高的那一种）。
    pub offer_admin: bool,
}

/// 管理员身份（只有 Windows 有）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdminView {
    /// 这个系统上能“以管理员身份重新启动”。
    pub can_relaunch: bool,
    /// 正以管理员身份运行。
    pub running_as_admin: bool,
}

/// 主控端（控制远程电脑）的阶段。
#[derive(Debug, Clone, PartialEq, Default)]
pub enum CtlPhase {
    #[default]
    Idle,
    /// 正在连接（附当前步骤，例如“正在查找对方”）。
    Connecting {
        device_code: String,
        name: Option<String>,
        step: String,
        /// 上次测得的网速（连过的电脑才有），例如“上次测得网速约 3.9 Mbps，延迟 246 毫秒”。
        hint: Option<String>,
        /// 双方网络合起来能不能直连的一句话（还没直连、判断得出来时才有）。
        net_hint: Option<String>,
    },
    /// 第一次连接这台电脑，等用户输入配对码；`message` 是上一次的错误（例如还剩几次机会）。
    NeedPairingCode {
        device_code: String,
        name: Option<String>,
        message: Option<String>,
    },
    /// 正在控制对方。
    Connected {
        device_code: String,
        host_name: String,
        /// “直连”或“中转”。
        path_label: Option<String>,
        rtt_ms: Option<f64>,
        /// 当前画面码率（Mbps）。
        bitrate_mbps: Option<f64>,
        /// 网络波动、隧道正在重连时的提示。
        note: Option<String>,
        /// 线路好坏（画面方向的送达率；对方版本较旧时没有）。
        line: Option<LineView>,
        /// 这次实际使用的画质，例如“720P · 60 帧 · 2.3 Mbps”。
        stream: Option<String>,
        /// 关于画质的提示（例如“线路较窄，已自动改用 …”“线路可能带不动设定的码率”）。
        advice: Option<String>,
        /// 线路拥堵持续了一段时间：显示“降低画质并重连”。
        offer_lower: bool,
        /// 关于快捷键的提示（例如对方版本较旧、没能按 Mac 的习惯处理快捷键）。
        keyboard: Option<String>,
        /// 双方网络合起来能不能直连的一句话（已经直连时不显示）。
        net_hint: Option<String>,
        /// 对方电脑的键盘鼠标被系统拦住时的提示（对方说的；解除后消失）。
        remote_input: Option<String>,
    },
    /// 正在断开。
    Disconnecting { device_code: String },
    /// 连接失败或中途出错（附说明），等用户点“知道了”。
    Failed {
        device_code: String,
        message: String,
        /// 是对方主动停止了被控（退出程序、关闭“允许控制本机”），不是出错。
        ended_by_peer: bool,
    },
}

/// 串流期间的线路好坏。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineView {
    pub level: LineLevel,
    /// 画面方向近几秒丢失的比例（百分数）。
    pub loss_pct: f64,
}

impl LineView {
    /// 例如“线路不稳（丢包 3.2%）”。
    pub fn text(&self) -> String {
        let pct = if self.loss_pct > 0.0 && self.loss_pct < 0.1 {
            "不到 0.1%".to_string()
        } else {
            format!("{:.1}%", self.loss_pct)
        };
        format!("{}（丢包 {pct}）", self.level.label())
    }
}

/// 主控端的麦克风情况（控制远程电脑时，“已连接”的卡片上显示）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CtlMicView {
    /// 对方支持麦克风（新版本）。
    pub supported: bool,
    /// 本机的麦克风开着。
    pub on: bool,
    /// 声音正在发过去。
    pub sending: bool,
    /// 对方说的状态（还没说时为 `None`）。
    pub host: Option<vv_agent::MicState>,
    /// 正在采集的本机麦克风。
    pub input: Option<String>,
    /// 出了问题（例如打不开本机的麦克风、对方说不能用而自动关掉）时的一句话。
    pub error: Option<String>,
}

impl CtlMicView {
    /// 开关能不能点：对方支持，并且对方说可以用（或者本机开着，可以关）。
    pub fn can_toggle(&self) -> bool {
        self.supported && (self.on || self.host.as_ref().is_some_and(|h| h.is_ready()))
    }

    /// 开关旁边的一句话。
    pub fn status_text(&self) -> String {
        if !self.supported {
            return "对方的 vv远程 版本较旧，不能用麦克风".into();
        }
        if self.on && self.sending {
            return format!(
                "麦克风开启中{}，对方电脑能听到你的声音；建议戴耳机，免得对方听到回声",
                self.input
                    .as_deref()
                    .map(|d| format!("（{d}）"))
                    .unwrap_or_default()
            );
        }
        if self.on {
            return "正在打开…".into();
        }
        match &self.host {
            None => "正在询问对方…".into(),
            Some(h) if h.is_ready() => "关着。打开后，你说的话会进到对方电脑的麦克风里".into(),
            Some(h) => h.controller_text(),
        }
    }
}

/// 主控端的状态。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CtlView {
    pub phase: CtlPhase,
    /// 麦克风（连上之后才有意义；断开后恢复默认）。
    pub mic: CtlMicView,
    /// 上一次串流结束时 Moonlight 的统计（原文）。
    pub last_stats: Option<String>,
    /// 正在控制的那台电脑的身份（连上之后才有；发送文件用）。
    pub host_peer: Option<String>,
    /// 副屏方式（这次连接是“当作对方的副屏”时才有内容）。
    pub extend: CtlExtendView,
}

/// 主控端这次连接的副屏情况。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CtlExtendView {
    /// 这次连接要“当作对方的副屏”。
    pub requested: bool,
    /// 对方已准备好副屏：虚拟屏的模式，例如“1920×1080 · 60 帧”。
    pub mode: Option<String>,
    /// 对方没能准备副屏（附对方给的原因）：失败的卡片上提供“改为普通控制”。
    pub refused: Option<String>,
}

/// 文件互传的状态（界面上的传输列表和发送入口）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TransferView {
    /// 所有传输，先加入的在前。
    pub items: Vec<vv_agent::TransferInfo>,
    /// 连着的、能互传文件的对方。
    pub peers: Vec<vv_agent::TransferPeer>,
    /// 经服务器中转时，发送前等用户确认的文件。
    pub confirm: Option<RelayConfirm>,
    /// 每收到（开始收、收好）一个文件加一：界面看到变化就请系统提醒用户（任务栏闪烁、程序坞图标跳动）。
    pub attention: u64,
}

/// 经服务器中转时发送前的确认。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayConfirm {
    pub peer_id: String,
    pub peer_name: String,
    pub files: Vec<PathBuf>,
    /// 这些文件一共多大（字节）。
    pub total_bytes: u64,
    /// 中转时的速度上限（Mbps，0 为不限）。
    pub limit_mbps: u32,
}

/// “测试连接”的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerTest {
    Testing,
    Ok(String),
    Failed(String),
}

/// 内置服务器（“把这台电脑当服务器”）的阶段。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ServerPhase {
    #[default]
    Off,
    Starting,
    Running,
    /// 没能启动（附给用户看的原因）。
    Failed(String),
}

/// 内置服务器的状态。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerView {
    pub phase: ServerPhase,
    /// 端口。
    pub port: u16,
    /// 告诉别的设备的候选地址（运行时才有）。
    pub addresses: Vec<String>,
    /// 在外面能不能用。
    pub reach: super::builtin_server::Reach,
    /// 最近一次有外网的设备连上来的时间（Unix 秒）。
    pub confirmed_at: Option<u64>,
    /// 没能启动是因为端口被占（界面上显示“换一个端口”）。
    pub port_busy: bool,
}

/// “导出日志”的进度和结果（界面上一直显示，直到用户关掉）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogExport {
    Working,
    /// 已生成 `zip`，所在文件夹是 `folder`。
    Done {
        zip: PathBuf,
        folder: PathBuf,
        /// 后台服务方式：后台进程那边的日志（复制到了 `folder` 里）。
        service_zip: Option<PathBuf>,
        /// 后台服务方式下没能导出后台进程那边的日志时的说明。
        note: Option<String>,
    },
    /// 没导出成功（附给用户看的说明）。
    Failed(String),
}

/// 全部状态。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CoreState {
    pub settings: Settings,
    pub host: HostView,
    pub ctl: CtlView,
    pub server_test: Option<ServerTest>,
    /// 本机名称（设置里没填时为计算机名）。
    pub device_name: String,
    /// 一次性的提示（例如“已复制”），界面显示一会儿后清掉。
    pub toast: Option<String>,
    /// 最近一次“导出日志”。
    pub log_export: Option<LogExport>,
    /// 本机网络是否容易直连的一句话（判断出来之后才有）。
    pub local_net: Option<String>,
    /// 管理员身份。
    pub admin: AdminView,
    /// 文件互传。
    pub transfers: TransferView,
    /// 内置服务器（“把这台电脑当服务器”）。
    pub builtin: ServerView,
    /// 新版本提醒。
    pub update: UpdateView,
    /// 本机的声音设备（设置页的麦克风下拉框用；打开设置时刷新，没查过时为 `None`）。
    pub audio_devices: Option<super::mic::AudioDevices>,
    /// 后台服务方式时才有：“允许控制本机”跑在后台进程里，界面经本机通道看它、操作它。
    pub host_service: Option<HostServiceView>,
}

/// 新版本提醒（见 `core::update`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpdateView {
    /// 主界面顶部的“有新版本”提示（没有新版本、用户关掉了、选了不再提醒时为 `None`）。
    pub banner: Option<UpdateBanner>,
    /// 设置里“现在检查”的结果（没点过时为 `None`）。
    pub check: Option<UpdateCheck>,
    /// 本次运行里用户点“关闭”关掉的版本（同一版本本次运行不再显示）。
    pub closed_version: Option<String>,
}

/// 主界面顶部的“有新版本”提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateBanner {
    /// 新版本号，例如 `0.4.0`。
    pub version: String,
    /// 标题，例如“有新版本 0.4.0（当前 0.3.2）”。
    pub title: String,
    /// 一行说明（新版本的说明文字加上怎么更新；太旧时措辞加重）。
    pub message: String,
    /// 当前版本低于最低支持版本。
    pub below_min: bool,
}

/// “现在检查”的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheck {
    Checking,
    /// 已是最新版本（附当前版本）。
    UpToDate(String),
    /// 有新版本（附新版本号）。
    Available(String),
    /// 取到了清单，但里面没有本平台的信息。
    NoInfo,
    /// 所有地址都没取到。
    Failed,
}

impl UpdateCheck {
    /// 设置里显示的一行字。
    pub fn text(&self) -> String {
        match self {
            Self::Checking => "正在检查…".into(),
            Self::UpToDate(v) => format!("已是最新版本 {v}"),
            Self::Available(v) => format!("有新版本 {v}"),
            Self::NoInfo => "没有查到这个系统的版本信息，稍后再试".into(),
            Self::Failed => "检查失败，可能是网络连不上 GitHub".into(),
        }
    }
}

/// `Option<SystemTime>` 写成 Unix 毫秒（整数，没有时为 null）：与平台无关、稳定的表示法（本机通道用）。
mod unix_ms_opt {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(t: &Option<SystemTime>, s: S) -> Result<S::Ok, S::Error> {
        match t {
            None => s.serialize_none(),
            Some(t) => {
                let ms = t
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                s.serialize_some(&ms)
            }
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SystemTime>, D::Error> {
        let v: Option<u64> = Option::deserialize(d)?;
        // 不合理的大数（溢出）按“没有”处理，不出错。
        Ok(v.and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms))))
    }
}

/// 后台服务方式（`CoreConfig::host_backend` 是 `Remote`）时，界面进程与后台进程的连接情况。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostServiceView {
    /// 现在连着后台进程。
    pub connected: bool,
    /// 后台进程收别人发到本机的文件的固定位置（连上过之后才有）。
    pub receive_dir: Option<PathBuf>,
}
