//! 会话发出的事件。序列化成 JSON 后交给 Java 侧解析：**字段名和取值是对外约定，不能随便改**
//! （`tests/json_contract.rs` 把它们固定了下来）。
//!
//! 每个事件是一个 JSON 对象，`type` 字段说明是哪种事件，其余字段见各变体的说明。
//! 可选字段没有值时是 `null`（不会省略）。

use serde::{Deserialize, Serialize};

/// 进度阶段（`stage` 事件的 `stage` 字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// 正在向会合服务器查找对方并建立连接（已配对过的设备）。
    Connecting,
    /// 正在用配对码配对并建立连接（第一次连接这台电脑）。
    Pairing,
    /// 已连上；对方正在切换按键处理方式（或正在为副屏建虚拟屏）、需要重启它的画面服务（可能要几秒到半分钟）。
    /// 这期间不要开始画面配对或串流，等 `tunnel_ready`。
    PreparingRemote,
    /// 正在测网速（约 1～3 秒；双方网络容易直连时可能先多等几秒直连打通）。
    Probing,
}

/// 路径类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathLabel {
    /// 点对点直连。
    Direct,
    /// 经会合服务器中转。
    Relay,
    /// 经 iroh 中继（本应用不使用，保留）。
    IrohRelay,
}

impl From<vv_agent::PathKind> for PathLabel {
    fn from(k: vv_agent::PathKind) -> Self {
        match k {
            vv_agent::PathKind::Direct => Self::Direct,
            vv_agent::PathKind::Relay => Self::Relay,
            vv_agent::PathKind::IrohRelay => Self::IrohRelay,
        }
    }
}

/// 线路好坏的三档（画面方向的丢失比例：<2% 良好，<8% 不稳，否则拥堵）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineLevelName {
    Good,
    Unstable,
    Congested,
}

impl From<crate::quality::LineLevel> for LineLevelName {
    fn from(l: crate::quality::LineLevel) -> Self {
        match l {
            crate::quality::LineLevel::Good => Self::Good,
            crate::quality::LineLevel::Unstable => Self::Unstable,
            crate::quality::LineLevel::Congested => Self::Congested,
        }
    }
}

/// 请对方平滑发送的结果（`pace` 事件的 `status` 字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaceStatus {
    /// 对方已按这个速率平滑发送（0 表示已关闭平滑发送）。
    Applied,
    /// 对方版本较旧，不支持平滑发送（画面照常，只是线路差时更容易丢帧）。
    Unsupported,
    /// 现在没连着（正在重连）；速率已记下，重连后自动下发。
    Pending,
    /// 其它原因没成功（`message` 里有说明）。
    Failed,
}

/// 隧道就绪时的信息（`tunnel_ready` 事件）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelInfo {
    /// 对方名称（对方报告的）。
    pub host_name: String,
    /// 对方身份（不透明字符串，可用来区分“同一个设备码换了电脑”）。
    pub host_id: String,
    /// 本地监听地址，例如 `127.0.0.1`。
    pub listen_ip: String,
    /// Moonlight 要用的 HTTP 基准端口（与对方 Sunshine 的相同，默认 47989）。
    pub http_port: u16,
    /// HTTPS 端口（基准 − 5，默认 47984）。
    pub https_port: u16,
    /// 全部本地 TCP 端口（HTTPS、HTTP、RTSP）。
    pub tcp_ports: Vec<u16>,
    /// 全部本地 UDP 端口（画面、控制、声音、麦克风）。
    pub udp_ports: Vec<u16>,
    /// Moonlight 里添加电脑用的地址，总是带端口，例如 `127.0.0.1:47989`。
    pub moonlight_address: String,
    /// 当前路径；不知道时为 `null`。
    pub path: Option<PathLabel>,
    /// 往返时延（毫秒）；不知道时为 `null`。
    pub rtt_ms: Option<f64>,
    /// 对方支持测速（旧版本不支持时直接按设定的画质）。
    pub probe_supported: bool,
    /// 对方支持平滑发送。
    pub pace_supported: bool,
}

/// 测速情况的摘要（`quality_chosen` 事件的 `probe` 字段）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeSummary {
    /// `"measured"`（测成了）、`"unsupported"`（对方版本较旧）、`"failed"`（没测成）。
    pub outcome: String,
    /// 测得的速度（kbps）；没测成时为 `null`。
    pub estimate_kbps: Option<u32>,
    /// 测得的是“至少这么多”（没测到线路的极限）。
    pub at_least: bool,
    /// 干净速率（不明显丢包的最高速率，kbps）；没测成时为 `null`。
    pub clean_kbps: Option<u32>,
    /// 测速时的往返时延（毫秒）。
    pub rtt_ms: Option<f64>,
    /// 一句话（测成了是测速摘要，没测成是原因）。
    pub text: String,
}

/// 选定的画质（`quality_chosen` 事件）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityInfo {
    /// 分辨率（像素，横向）。
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// 画面码率（kbps），交给 Moonlight 的码率。
    pub bitrate_kbps: u32,
    /// 例如“720P · 60 帧 · 2.6 Mbps”。
    pub summary: String,
    /// 给用户看的一句话理由，例如“测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps”。
    pub reason: String,
    /// 需要特别提醒用户的话（例如固定码率可能带不动）；没有时为 `null`。
    pub notice: Option<String>,
    /// 写进日志的详细理由。
    pub detail: String,
    pub probe: ProbeSummary,
}

/// 线路统计（`link_stats` 事件）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkStats {
    pub path: Option<PathLabel>,
    pub rtt_ms: Option<f64>,
    /// 画面方向（对方 → 本机）经隧道收到的 UDP 速率（Mbps）。
    pub down_mbps: f64,
    /// 本机 → 对方的 UDP 速率（Mbps）。
    pub up_mbps: f64,
    /// 画面方向近几秒的丢失比例（百分数，0～100）；对方版本较旧或没有流量时为 `null`。
    pub loss_pct: Option<f64>,
    /// 线路好坏；没有丢失比例时为 `null`。
    pub level: Option<LineLevelName>,
    /// 线路好坏的中文，例如“线路良好”。
    pub level_text: Option<String>,
    /// 调用方是否报告了“串流已开始”。
    pub streaming: bool,
    /// 串流期间线路持续变差时的建议（例如“线路持续拥堵…”）；没有时为 `null`。
    pub advice: Option<String>,
}

/// 会话事件。JSON 形状见各变体；`type` 是 snake_case 的变体名。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// 进度：`{"type":"stage","stage":"connecting","text":"正在连接对方电脑…"}`。
    Stage { stage: Stage, text: String },
    /// 需要配对码：第一次连接（`wrong_code` 为 `false`），或配对码不对（`wrong_code` 为 `true`，
    /// `attempts_left` 为还能错几次，0 表示对方已经换了新的配对码）。用 `pairing_code` 命令提供。
    PairingCodeRequired {
        wrong_code: bool,
        attempts_left: Option<u32>,
        message: String,
    },
    /// 配对成功，以后连接这台电脑不再需要配对码。
    Paired { host_name: String },
    /// 隧道已就绪：可以开始画面配对（Moonlight 的 pair）。见 [`TunnelInfo`]。
    TunnelReady(TunnelInfo),
    /// 已选定画质。见 [`QualityInfo`]。
    QualityChosen(QualityInfo),
    /// 平滑发送的结果。`pace_kbps` 是请求的平滑速率（一般是画面码率的 1.5 倍）。
    Pace {
        status: PaceStatus,
        pace_kbps: u32,
        message: Option<String>,
    },
    /// 提交画面配对 PIN 的结果（`ok` 为 `true` 表示对方的 Sunshine 已收下）。不含 PIN 本身。
    PinResult { ok: bool, message: Option<String> },
    /// 线路统计（两次之间至少隔 0.95 秒）。见 [`LinkStats`]。
    LinkStats(LinkStats),
    /// 路径变了（例如从中转切到了直连）。
    PathChanged {
        path: Option<PathLabel>,
        rtt_ms: Option<f64>,
    },
    /// 对方电脑的键盘鼠标被系统拦住（`blocked` 为 `true`，`reason` 为 `"elevated"`、`"secure_desktop"`、
    /// `"unknown"`），或恢复了（`blocked` 为 `false`，`reason`、`message` 为 `null`）。
    HostInput {
        blocked: bool,
        reason: Option<String>,
        message: Option<String>,
    },
    /// 麦克风的情况（隧道就绪时发一次，之后有变化、或收到 `mic` 命令时再发）：
    /// `supported` 对方支持麦克风（新版本）；`on` 本机的麦克风开着；`sending` 声音正在发过去；
    /// `state` 对方说的状态（`"ready"` 可以用、`"no_device"` 对方没有虚拟麦克风设备、`"busy"` 另一台设备正在用、
    /// `"off"` 对方关掉了这个功能、`"unknown"`；还没说时为 `null`）；`device` 对方用的设备名（`ready` 时才有）；
    /// `message` 不能用时给用户看的原因（能用时为 `null`）。
    Mic {
        supported: bool,
        on: bool,
        sending: bool,
        state: Option<String>,
        device: Option<String>,
        message: Option<String>,
    },
    /// 副屏的结果（配置里 `extend_display` 为 `true` 时，在 `tunnel_ready` 之前发一次）：`state` 为 `"ready"`
    /// （对方的虚拟屏准备好了，`width`、`height`、`fps` 是它的模式，`quality_chosen` 会按它给）、`"driver_missing"`
    /// （对方电脑没装虚拟显示器驱动）、`"busy"`（对方正被别的设备使用）、`"unsupported"`（对方版本较旧或系统不支持）、
    /// `"failed"`（其它原因，对方已恢复原样）。不是 `ready` 时 `message` 是给用户看的原因，可以让用户选“改为普通控制”
    /// （照常打开画面即可，对方的画面服务没有改动）或断开。
    /// 串流中隧道断过又重连时再发一次，`state` 为 `"ended"`：对方在连接断开时已经结束了副屏，应关闭画面并提示重新连接。
    Extend {
        state: String,
        width: u32,
        height: u32,
        fps: u32,
        message: Option<String>,
    },
    /// 网络中断，正在自动重连（重连期间可能收到多次）。串流不用停：重连后本地端口不变。
    Reconnecting { reason: String, message: String },
    /// 重连上了。
    Reconnected {
        path: Option<PathLabel>,
        rtt_ms: Option<f64>,
    },
    /// 对方主动停止了被控（退出程序、关闭“允许控制本机”等）。应立即结束串流（关闭 Game）；
    /// 随后一定会收到 `ended`。
    HostQuit { message: String },
    /// 选定了（或换了）服务器地址：`url` 是这次用的地址；`servers` 是**应当保存下来的候选地址列表**
    /// （已按服务器告诉的最新地址刷新过，见 [`crate::servers::merge_candidates`]）；`changed` 为 `true`
    /// 表示它和配置里的不一样，调用方应把它存起来、下次连接时作为配置的 `servers`。
    Server {
        url: String,
        servers: Vec<String>,
        changed: bool,
    },
    /// 不影响运行的问题（写日志或轻提示即可）。
    Warning { message: String },
    /// 会话已结束，这是最后一个事件。`code` 是稳定的错误代码（见 [`super::errors::error_code`]），
    /// `closed` 表示调用方主动关闭；`message` 是给用户看的说明；`by_peer` 为 `true` 表示是对方结束的。
    Ended {
        ok: bool,
        code: String,
        message: String,
        by_peer: bool,
    },
}

impl Event {
    /// 序列化成 JSON（不会失败；万一失败返回一个 `warning`）。
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|e| {
            format!(
                r#"{{"type":"warning","message":"事件序列化失败：{}"}}"#,
                e.to_string().replace(['"', '\\'], "'")
            )
        })
    }

    /// 是否是最后一个事件（`ended`）。
    pub fn is_end(&self) -> bool {
        matches!(self, Event::Ended { .. })
    }
}
