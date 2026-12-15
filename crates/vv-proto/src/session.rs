//! 隧道连接上的会话层消息：配对（SPAKE2）与控制通道。
//!
//! 主控端在隧道连接上打开的每条双向流，第一个字节是流类型：
//!
//! | 字节 | 类型 | 谁可以用 |
//! |---|---|---|
//! | `'V'` | TCP 转发（见 [`crate::frame`]，这个字节同时是 TCP 请求头的魔数） | 只限已信任的设备 |
//! | `'P'` | 配对握手（[`PairMsg`]） | 任何连接，每条连接只能试一次 |
//! | `'C'` | 控制通道（[`ControlMsg`]） | 只限已信任的设备 |
//!
//! `'P'` 和 `'C'` 流上的消息都是“4 字节大端长度 + JSON”，单条不超过 [`MAX_MSG_LEN`]。

use serde::{Deserialize, Serialize};

/// 流类型：TCP 转发（与 [`crate::frame::TCP_MAGIC`] 相同）。
pub const STREAM_TCP: u8 = crate::frame::TCP_MAGIC;
/// 流类型：配对握手。
pub const STREAM_PAIR: u8 = b'P';
/// 流类型：控制通道。
pub const STREAM_CONTROL: u8 = b'C';

/// 单条会话消息的最大长度。
pub const MAX_MSG_LEN: usize = 16 * 1024;

/// 配对协议版本。
pub const PAIR_VERSION: u32 = 1;
/// 控制通道协议版本。
///
/// 旧版本要求双方版本**完全相同**，所以新功能不靠升版本号，而是在 `Hello` 里用 [`features`] 声明；
/// 不认识的消息类型和字段都会被旧版本忽略。
pub const CONTROL_VERSION: u32 = 1;

/// `Hello` 里声明的可选功能。双方都声明了才使用。
pub mod features {
    /// 线路测速（[`super::ControlMsg::ProbeStart`] 与测速数据报）。被控端声明。
    pub const PROBE: &str = "probe";
    /// 每秒互报发送计数（[`super::ControlMsg::LinkReport`]），用来算送达率。
    pub const LINK_REPORT: &str = "link_report";
    /// 持续发送测试（[`super::ControlMsg::SustainStart`]）：按固定速率发一段时间的测速包，
    /// 用来查线路是否对持续流量限速。被控端声明。
    pub const SUSTAIN: &str = "sustain";
    /// 平滑发送（[`super::ControlMsg::PaceSet`]）：被控端把画面数据按主控端给的速率均匀发出，
    /// 不再一帧几十个包同时涌出；持续发送测试也支持“按帧突发”（`SustainStart` 的 `frame_fps`）。被控端声明。
    pub const PACE: &str = "pace";
    /// 键位方案（[`super::ControlMsg::KeymapSet`]）：主控端请被控端按某种键盘习惯处理按键
    /// （例如 Mac 主控端控制 Windows 时把 Command 当作 Ctrl）。被控端声明。
    pub const KEYMAP: &str = "keymap";
    /// 剪贴板文字互通（[`super::ControlMsg::ClipboardMode`]、[`super::ControlMsg::ClipboardText`]）。
    /// 双方都可以声明：表示“本端能收发剪贴板文字”。声明了并不等于开着同步——开关的状态另用
    /// `ClipboardMode` 告诉对方（会话中途也可能变），对方说开着之前不发任何内容。
    pub const CLIPBOARD: &str = "clipboard_text";
    /// 被控端的键盘鼠标是否被系统拦住（[`super::ControlMsg::InputState`]）。主控端声明（表示它看得懂这条消息），
    /// 被控端只向声明了的主控端发。
    pub const INPUT_STATE: &str = "input_state";
    /// 文件互传（[`super::ControlMsg::FileRecvMode`]、[`super::ControlMsg::FileLinkRequest`] 和单独的传文件连接，
    /// 见 [`crate::transfer`]）。双方都可以声明：表示“本端能收发文件”。是否接收另用 `FileRecvMode` 告诉对方
    /// （会话中途也可能变）；对方说接收之前不向它发文件。
    pub const FILE_TRANSFER: &str = "file_transfer";
    /// 麦克风（[`super::ControlMsg::MicMode`]、[`super::ControlMsg::MicState`] 和麦克风数据报，
    /// 见 [`crate::frame::MicPacket`]）。被控端声明表示“能把对方的声音放进本机的虚拟麦克风”，
    /// 主控端声明表示“能采集本机麦克风发过去”。双方都声明了才用：被控端只向声明了的主控端发 `MicState`，
    /// 主控端只在被控端声明了时发 `MicMode` 和麦克风数据报。
    pub const MIC: &str = "mic";
    /// 副屏（[`super::ControlMsg::ExtendStart`]、[`super::ControlMsg::ExtendResult`]、
    /// [`super::ControlMsg::ExtendStop`]）：把主控端当作被控电脑的一块额外的扩展屏。被控端声明，表示“能处理副屏请求”
    /// （有没有装虚拟显示器驱动另说，在 `ExtendResult` 里回答）。
    pub const EXTEND_DISPLAY: &str = "extend_display";
}

/// [`ControlMsg::ExtendResult`] 里 `state` 的取值。不认识的值按“没成功（原因见说明）”处理。
pub mod extend_state {
    /// 副屏已准备好：虚拟屏建好了，画面服务已改为采集它（`width`、`height`、`fps` 是实际的模式）。
    pub const READY: &str = "ready";
    /// 被控端没有装能用的虚拟显示器驱动（Windows 上要用户自己装 Virtual Display Driver）。
    pub const DRIVER_MISSING: &str = "driver_missing";
    /// 另一台设备正在使用被控端（正在串流，或正在当副屏），这时改画面服务会打断对方。
    pub const BUSY: &str = "busy";
    /// 被控端这个系统或这个版本做不了副屏。
    pub const UNSUPPORTED: &str = "unsupported";
    /// 准备过程中出错（已经恢复原样，普通控制不受影响）。
    pub const FAILED: &str = "failed";
}

/// [`ControlMsg::MicState`] 里 `state` 的取值。不认识的值按“现在不能用（原因不明）”处理。
pub mod mic_state {
    /// 可以用：被控端找到了虚拟麦克风设备（`device` 是设备名）；对这台主控端已经打开时也是这个状态。
    pub const READY: &str = "ready";
    /// 被控端没有虚拟麦克风设备（没装 VB-CABLE、BlackHole 之类），或者打不开它。
    pub const NO_DEVICE: &str = "no_device";
    /// 另一台主控端正在用被控端的麦克风。
    pub const BUSY: &str = "busy";
    /// 被控端在设置里关掉了“允许对方使用麦克风”。
    pub const OFF: &str = "off";
}

/// 剪贴板文字的上限（UTF-8 字节数）。超过的不同步。
pub const CLIPBOARD_MAX_BYTES: usize = 1024 * 1024;
/// 剪贴板文字分段发送：每段的文字在 JSON 里转义之后最多这么多字节（再加上其它字段，单条消息仍远小于
/// [`MAX_MSG_LEN`]）。
pub const CLIPBOARD_CHUNK_BYTES: usize = 12 * 1024;
/// 一段剪贴板文字最多分成几段（每段至少 2000 个字符，1 MB 最多约 525 段）。
pub const CLIPBOARD_MAX_PARTS: u32 = 1024;

/// [`ControlMsg::InputState`] 里 `blocked` 的取值。不认识的值按“暂时不接受远程操作（原因不明）”处理。
pub mod input_block {
    /// 没有受阻。
    pub const NONE: &str = "none";
    /// 最前面的窗口属于权限更高（管理员）的程序，远程的键盘鼠标被系统丢弃。
    pub const ELEVATED: &str = "elevated";
    /// 屏幕上正在显示权限确认框、锁屏或登录界面（安全桌面），远程无法操作。
    pub const SECURE_DESKTOP: &str = "secure_desktop";
}

/// 键位方案的名字（[`ControlMsg::KeymapSet`] 的 `scheme`）。用字符串是为了以后能加新的方案；
/// 被控端不认识的方案回“未应用”。
pub mod keymap {
    /// 默认：按键原样交给被控端（Windows 主控端，或不想改变习惯的 Mac 主控端）。
    pub const DEFAULT: &str = "default";
    /// Mac 习惯：Command 当作 Ctrl，Control 当作 Windows 徽标键（被控端是 Windows 时才有区别）。
    pub const MAC: &str = "mac";
}

/// [`ControlMsg::KeymapResult`] 里 `reason` 的取值（没应用时为什么）。不认识的值按“其它原因”处理。
pub mod keymap_reason {
    /// 另一台设备正在使用被控端（正在串流），这时换键位要重启画面服务，会打断对方，所以没换。
    pub const BUSY: &str = "busy";
    /// 被控端不认识这个方案。
    pub const UNKNOWN_SCHEME: &str = "unknown_scheme";
    /// 换的过程中出错（已恢复原来的方案）。
    pub const FAILED: &str = "failed";
    /// 被控端没有处理键位的能力（例如只运行了连接库、没有管理画面服务）。
    pub const UNSUPPORTED: &str = "unsupported";
}

/// 平滑发送速率的上限（kbps）。被控端收到更大的值时按这个上限处理。
pub const PACE_MAX_KBPS: u32 = 1_000_000;

/// 测速的上限（被控端据此拒绝不合理的请求）。
pub mod probe_limits {
    /// 最多几档。
    pub const MAX_STEPS: usize = 32;
    /// 每档最短、最长（毫秒）。
    pub const MIN_STEP_MS: u32 = 20;
    pub const MAX_STEP_MS: u32 = 500;
    /// 整次测速最长发送多久（毫秒）。
    pub const MAX_TOTAL_MS: u32 = 2000;
    /// 单档最高速率（kbps）。
    pub const MAX_KBPS: u32 = 1_000_000;
    /// 整次测速最多发送多少字节。
    pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
    /// 测速包长度范围（字节）。
    pub const MIN_PACKET: u16 = 200;
    pub const MAX_PACKET: u16 = 1400;
}

/// 持续发送测试的上限（被控端据此拒绝不合理的请求）。包长范围与 [`probe_limits`] 相同。
pub mod sustain_limits {
    /// 最长多久（毫秒）。
    pub const MAX_MS: u32 = 60_000;
    /// 最短多久（毫秒）。
    pub const MIN_MS: u32 = 1_000;
    /// 最高速率（kbps）。
    pub const MAX_KBPS: u32 = 200_000;
    /// 最多发送多少字节。
    pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
}

/// 被控端连续失败多少次后自动更换配对码。
pub const PAIR_MAX_FAILURES: u32 = 5;

/// 关闭隧道连接时使用的错误码（QUIC 应用层错误码）。
pub mod close {
    /// 主控端关闭多余（重复）连接。
    pub const DUPLICATE: u32 = 2;
    /// 对方正常退出。
    pub const GOODBYE: u32 = 3;
    /// 对方未被信任（未配对或已被移除），且请求了配对以外的功能。
    pub const NOT_TRUSTED: u32 = 4;
    /// 配对失败（每条连接只能试一次）。
    pub const PAIR_FAILED: u32 = 5;
    /// 被控端已移除对这台设备的信任。
    pub const REVOKED: u32 = 6;
    /// 被控端同时处理的未配对连接太多。
    pub const BUSY: u32 = 7;
    /// 控制通道超时（对方没有响应保活）。
    pub const TIMEOUT: u32 = 8;
    /// 协议错误。
    pub const PROTOCOL: u32 = 9;
    /// 被控端正在启动（画面服务还没准备好），请稍后再试。
    pub const STARTING: u32 = 10;
}

/// 配对握手失败的原因（被控端告诉主控端）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairFailReason {
    /// 主控端以为的设备码与被控端当前的设备码不一致（不计入失败次数）。
    DeviceCodeMismatch,
    /// 协议版本不兼容。
    Version,
    /// 被控端正忙或格式错误等其它原因。
    Other,
    /// 短时间内配对失败次数过多，被控端暂停接受新设备配对（不计入失败次数）。
    Paused,
}

/// 配对握手消息。主控端是 SPAKE2 的 A 方，被控端是 B 方（与 QUIC 连接方向无关）。
///
/// 1. 主控端 → `Start`（A 的 SPAKE2 消息）
/// 2. 被控端 → `Reply`（B 的 SPAKE2 消息 + B 的确认值 + 本次之前剩余的尝试次数）
/// 3. 主控端核对 B 的确认值；不对就说明配对码错了，直接放弃（被控端计一次失败）；
///    对了就 → `Confirm`（A 的确认值 + 本机名称）
/// 4. 被控端核对 A 的确认值，成功则记住主控端 → `Done`（被控端名称）
///
/// 被控端在第 2 步之后没有收到正确的 `Confirm`（包括超时、断开），一律计为一次失败。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PairMsg {
    Start {
        version: u32,
        /// 主控端输入的设备码（9 位纯数字），参与 SPAKE2 口令与确认值的计算。
        device_code: String,
        /// SPAKE2 A 消息（十六进制）。
        spake: String,
    },
    Reply {
        /// SPAKE2 B 消息（十六进制）。
        spake: String,
        /// 被控端的确认值（十六进制）。
        confirm: String,
        /// 本次尝试之前，还剩多少次尝试就会更换配对码。
        attempts_left: u32,
    },
    Confirm {
        /// 主控端的确认值（十六进制）。
        confirm: String,
        /// 主控端的设备名称。
        device_name: String,
    },
    Done {
        /// 被控端的设备名称。
        device_name: String,
    },
    Failed {
        reason: PairFailReason,
        /// 原因是 [`PairFailReason::Paused`] 时：大约还要多少秒才恢复配对。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
    },
}

/// 控制通道消息。双方都可以发；不认识的消息类型会被忽略（便于以后扩展）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMsg {
    /// 连接后第一条消息，双方各发一次。
    Hello {
        version: u32,
        device_name: String,
        /// 被控端 Sunshine 的基准端口（只有被控端填写）。
        #[serde(default)]
        sunshine_base_port: Option<u16>,
        /// 本端支持的可选功能（见 [`features`]）；旧版本不发这个字段。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    /// 主控端请求被控端把 PIN 交给 Sunshine（用于 Moonlight 配对）。
    SunshinePin {
        id: u64,
        pin: String,
        client_name: String,
    },
    /// 被控端对 [`ControlMsg::SunshinePin`] 的回复。
    SunshinePinResult {
        id: u64,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// 保活。
    Ping {
        seq: u64,
    },
    Pong {
        seq: u64,
    },
    /// 正常退出前的告别。被控端只在**真正停止被控**（退出程序、关闭“允许控制本机”、画面服务彻底失败）时发，
    /// 画面服务重启时不发；新版本的主控端收到后结束会话（不再重连），旧版本的主控端会一直重连。
    Goodbye {
        reason: String,
    },
    /// 主控端请求被控端测速：被控端按 `steps_kbps` 逐档发测速数据报（每档 `step_ms` 毫秒，
    /// 每个 `packet_size` 字节），发完或收到 [`ControlMsg::ProbeStop`] 后回 [`ControlMsg::ProbeDone`]。
    ProbeStart {
        id: u32,
        steps_kbps: Vec<u32>,
        step_ms: u32,
        packet_size: u16,
    },
    /// 主控端：已经测够了，停止发送。
    ProbeStop {
        id: u32,
    },
    /// 被控端：测速（或持续发送测试）结束。`sent` 是每档（持续发送测试为每秒）实际发出的包数
    /// （拒绝时为空，原因在 `error`）。
    ProbeDone {
        id: u32,
        ok: bool,
        #[serde(default)]
        sent: Vec<u32>,
        #[serde(default)]
        error: Option<String>,
        /// 每档因本端发送缓冲区满而没发出的包数。新版本才发；旧版本没有这个字段，读到时也会忽略。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dropped: Vec<u32>,
    },
    /// 主控端请求持续发送测试（对方声明了 [`features::SUSTAIN`] 才发）：被控端以 `kbps` 的固定速率
    /// 发 `duration_ms` 毫秒的测速数据报（与测速包格式相同，“档位”是从 0 开始的秒数，
    /// 序号只在成功送进隧道时才加一，所以序号的缺口就是网络上的丢失），
    /// 发完或收到 [`ControlMsg::ProbeStop`] 后回 [`ControlMsg::ProbeDone`]（`sent` 是每秒发出的包数）。
    SustainStart {
        id: u32,
        kbps: u32,
        duration_ms: u32,
        packet_size: u16,
        /// 按帧突发（对方声明了 [`features::PACE`] 才填）：每 1/`frame_fps` 秒把这一帧的包一次性交给隧道，
        /// 模拟 Sunshine 发画面的方式，并且和画面数据走同一条平滑发送路径。不填（0）为均匀发送。
        /// 旧版本的被控端不认识这个字段，会忽略它、按均匀发送。
        #[serde(default, skip_serializing_if = "is_zero")]
        frame_fps: u32,
    },
    /// 主控端请被控端按 `kbps` 的速率平滑发送画面数据（对方声明了 [`features::PACE`] 才发），0 表示不平滑。
    /// 主控端在定好画面码率之后、启动 Moonlight 之前发，每次降低画质后按新码率再发；隧道重连后也会再发。
    PaceSet {
        kbps: u32,
    },
    /// 每秒一次的发送计数（隧道数据报，不含测速包），对方据此计算送达率。
    LinkReport {
        seq: u64,
        /// 累计成功送进隧道的数据报数。
        sent: u64,
        /// 累计因本端缓冲区满等原因没送进隧道的数据报数（也算没送达）。
        dropped: u64,
        /// 本端算出的“对方发来的数据报”近几秒的送达率，单位万分之一；没有数据时不填。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_delivery_bp: Option<u16>,
    },
    /// 本端的网络情况（打洞条件），新版本在控制通道建好后发一次，情况变了再发。
    /// 只用于日志和界面上的提示，不影响连接逻辑。旧版本不认识这条消息，会忽略。
    NetInfo {
        /// NAT 映射方式，取值见 [`nat_kind`]；不认识的值按“无法判断”处理。
        nat: String,
        /// 本机网卡上是否有全球 IPv6 地址。
        ipv6: bool,
    },
    /// 主控端请被控端使用某种键位方案（对方声明了 [`features::KEYMAP`] 才发；方案名见 [`keymap`]）。
    /// 在启动 Moonlight 之前发，等 [`ControlMsg::KeymapResult`]。被控端换方案时可能要重启画面服务，
    /// 回复可能要等十几秒以上；隧道和控制通道不受影响。
    KeymapSet {
        id: u64,
        scheme: String,
    },
    /// 被控端对 [`ControlMsg::KeymapSet`] 的回复。`applied` 为假时 `reason` 是原因代码（见 [`keymap_reason`]），
    /// `error` 是给人看的说明。
    KeymapResult {
        id: u64,
        applied: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// 本端是否同步剪贴板文字（对方声明了 [`features::CLIPBOARD`] 才发）。控制通道建好后发一次，
    /// 开关变了再发。收到 `enabled: true` 之前，不向对方发任何剪贴板内容。
    ClipboardMode {
        enabled: bool,
    },
    /// 一段剪贴板文字的第 `part` 段（从 0 开始，共 `parts` 段，同一段文字的 `id` 相同）。
    /// 只发给声明了 [`features::CLIPBOARD`] 并且说过开着同步的一方；整段文字不超过 [`CLIPBOARD_MAX_BYTES`]。
    ClipboardText {
        id: u64,
        part: u32,
        parts: u32,
        text: String,
    },
    /// 被控端：本机的键盘鼠标现在是否被系统拦住（取值见 [`input_block`]）。只发给声明了
    /// [`features::INPUT_STATE`] 的主控端；只说种类，不带程序名和窗口标题。
    InputState {
        blocked: String,
    },
    /// 本端是否接收文件（对方声明了 [`features::FILE_TRANSFER`] 才发）。控制通道建好后发一次，开关变了再发。
    /// 收到 `enabled: true` 之前，不向对方发文件。
    FileRecvMode {
        enabled: bool,
    },
    /// 被控端：有文件要发给主控端，请主控端打开传文件的连接（[`crate::ALPN_XFER`]）。
    /// 传文件的连接总是由主控端发起；只发给声明了 [`features::FILE_TRANSFER`] 的主控端。
    FileLinkRequest,
    /// 主控端：打开（`on: true`）或关闭麦克风（对方声明了 [`features::MIC`] 才发）。打开后主控端开始发麦克风数据报；
    /// 被控端收到后打开虚拟麦克风设备并回 [`ControlMsg::MicState`]，收到关闭（或连接断开）时立即停止播放、关闭设备。
    MicMode {
        on: bool,
    },
    /// 被控端：本机的麦克风现在对这台主控端可不可以用（取值见 [`mic_state`]），`device` 是用的虚拟麦克风设备名
    /// （`ready` 时才有）。控制通道建好后发一次，情况变了（设置改了、设备插拔、另一台主控端开始或停止使用）、
    /// 以及每次收到 `MicMode` 后都再发。只发给声明了 [`features::MIC`] 的主控端。
    MicState {
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
    },
    /// 主控端：请被控端建一块 `width`×`height`、`fps` 帧的虚拟屏，并把画面服务改为采集它（对方声明了
    /// [`features::EXTEND_DISPLAY`] 才发）。在启动 Moonlight 之前发，等 [`ControlMsg::ExtendResult`]；被控端要重启
    /// 画面服务，回复可能要等十几秒以上。被控端只能建它支持的模式时，按最接近的标准档建，实际值在回复里。
    ExtendStart {
        id: u64,
        width: u32,
        height: u32,
        fps: u32,
    },
    /// 被控端对 [`ControlMsg::ExtendStart`] 的回复（`state` 取值见 [`extend_state`]）。`ready` 时 `width`、`height`、`fps`
    /// 是实际的模式（主控端打开 Moonlight 时按它请求），否则是请求的值；`message` 是给人看的说明。
    ExtendResult {
        id: u64,
        state: String,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        fps: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// 主控端：不再当副屏了（被控端删掉虚拟屏、画面服务改回采集原来的屏）。连接断开时被控端也会自动这样做。
    ExtendStop,
    /// 不认识的消息类型。
    #[serde(other)]
    Unknown,
}

/// [`ControlMsg::NetInfo`] 里 `nat` 的取值。
pub mod nat_kind {
    /// 没有地址转换（本机网卡上就是公网地址）。
    pub const NONE: &str = "none";
    /// 端点无关映射（锥形 NAT）。
    pub const INDEPENDENT: &str = "independent";
    /// 端点相关映射（对称型 NAT）。
    pub const DEPENDENT: &str = "dependent";
    /// 无法判断。
    pub const UNKNOWN: &str = "unknown";
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// Sunshine PIN 是否合法（4 位数字）。
pub fn sunshine_pin_valid(pin: &str) -> bool {
    pin.len() == 4 && pin.bytes().all(|b| b.is_ascii_digit())
}

/// 清理对方发来的名称：去掉控制字符，最多 64 个字符；空名称换成“未命名设备”。
pub fn sanitize_name(name: &str) -> String {
    let s: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    if s.is_empty() {
        "未命名设备".to_string()
    } else {
        s
    }
}

/// 编码一条消息（4 字节大端长度 + JSON）。
pub fn encode_msg<T: Serialize>(msg: &T) -> Vec<u8> {
    let body = serde_json::to_vec(msg).expect("会话消息总能序列化");
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// 小写十六进制编码。
pub fn to_hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(H[(x >> 4) as usize] as char);
        s.push(H[(x & 15) as usize] as char);
    }
    s
}

/// 十六进制解码；格式不对返回 `None`。
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_control_message_is_tolerated() {
        let m: ControlMsg = serde_json::from_str(r#"{"type":"future_thing","x":1}"#).unwrap();
        assert_eq!(m, ControlMsg::Unknown);
        let h = ControlMsg::Hello {
            version: 1,
            device_name: "a".into(),
            sunshine_base_port: Some(47989),
            features: vec![features::PROBE.into()],
        };
        let enc = encode_msg(&h);
        let back: ControlMsg = serde_json::from_slice(&enc[4..]).unwrap();
        assert_eq!(back, h);
    }

    /// 与旧版本互通：旧版本的 Hello 没有 features；新版本不声明功能时也不发这个字段，
    /// 旧版本读新版本的 Hello 时多出的字段会被忽略（serde 默认行为）。
    #[test]
    fn hello_is_compatible_with_old_peers() {
        let old = r#"{"type":"hello","version":1,"device_name":"旧","sunshine_base_port":47989}"#;
        let m: ControlMsg = serde_json::from_str(old).unwrap();
        assert!(matches!(m, ControlMsg::Hello { ref features, .. } if features.is_empty()));
        let plain = ControlMsg::Hello {
            version: 1,
            device_name: "x".into(),
            sunshine_base_port: None,
            features: vec![],
        };
        assert!(!String::from_utf8_lossy(&encode_msg(&plain)).contains("features"));
        // 旧版本的 Hello 定义（没有 features 字段）能读新版本发的 Hello。
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            Hello {
                version: u32,
                device_name: String,
                #[serde(default)]
                sunshine_base_port: Option<u16>,
            },
        }
        let new = ControlMsg::Hello {
            version: 1,
            device_name: "新".into(),
            sunshine_base_port: Some(1),
            features: vec![features::PROBE.into(), features::LINK_REPORT.into()],
        };
        let OldMsg::Hello {
            version,
            device_name,
            sunshine_base_port,
        } = serde_json::from_slice(&encode_msg(&new)[4..]).unwrap();
        assert_eq!(
            (version, device_name.as_str(), sunshine_base_port),
            (1, "新", Some(1))
        );
        // 新消息在旧版本那里是 Unknown（被忽略）——这里用本版本的 Unknown 模拟：
        let probe = encode_msg(&ControlMsg::ProbeStop { id: 1 });
        let v: serde_json::Value = serde_json::from_slice(&probe[4..]).unwrap();
        assert_eq!(v["type"], "probe_stop");
    }

    /// `ProbeDone` 新增的 `dropped` 字段：旧版本发的（没有这个字段）能读；不填时不发；
    /// 旧版本的定义读新版本发的（带这个字段）也没问题。`SustainStart` 在旧版本那里是不认识的消息。
    #[test]
    fn probe_done_and_sustain_are_compatible() {
        let old = r#"{"type":"probe_done","id":7,"ok":true,"sent":[1,2,3]}"#;
        let m: ControlMsg = serde_json::from_str(old).unwrap();
        assert_eq!(
            m,
            ControlMsg::ProbeDone {
                id: 7,
                ok: true,
                sent: vec![1, 2, 3],
                error: None,
                dropped: vec![],
            }
        );
        let enc = encode_msg(&m);
        assert!(!String::from_utf8_lossy(&enc).contains("dropped"));
        #[derive(Deserialize, Debug)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            ProbeDone {
                id: u32,
                ok: bool,
                #[serde(default)]
                sent: Vec<u32>,
                #[serde(default)]
                error: Option<String>,
            },
            #[serde(other)]
            Unknown,
        }
        let new = ControlMsg::ProbeDone {
            id: 7,
            ok: true,
            sent: vec![5],
            error: None,
            dropped: vec![2],
        };
        let OldMsg::ProbeDone {
            id,
            ok,
            sent,
            error,
        } = serde_json::from_slice(&encode_msg(&new)[4..]).unwrap()
        else {
            panic!("旧版本应能读出 ProbeDone")
        };
        assert_eq!((id, ok, sent, error), (7, true, vec![5], None));
        let s = ControlMsg::SustainStart {
            id: 1,
            kbps: 8000,
            duration_ms: 10_000,
            packet_size: 1043,
            frame_fps: 0,
        };
        assert!(!String::from_utf8_lossy(&encode_msg(&s)).contains("frame_fps"));
        let old: OldMsg = serde_json::from_slice(&encode_msg(&s)[4..]).unwrap();
        assert!(matches!(old, OldMsg::Unknown));
        let back: ControlMsg = serde_json::from_slice(&encode_msg(&s)[4..]).unwrap();
        assert_eq!(back, s);
    }

    /// `PaceSet` 在旧版本那里是不认识的消息（被忽略）；`SustainStart` 的 `frame_fps` 旧版本读得出其余字段，
    /// 新版本读旧版本发的（没有这个字段）时为 0。
    #[test]
    fn pace_messages_are_compatible() {
        #[derive(Deserialize, Debug)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            SustainStart {
                id: u32,
                kbps: u32,
                duration_ms: u32,
                packet_size: u16,
            },
            #[serde(other)]
            Unknown,
        }
        let p = ControlMsg::PaceSet { kbps: 9000 };
        let enc = encode_msg(&p);
        assert!(matches!(
            serde_json::from_slice::<OldMsg>(&enc[4..]).unwrap(),
            OldMsg::Unknown
        ));
        assert_eq!(serde_json::from_slice::<ControlMsg>(&enc[4..]).unwrap(), p);
        let f = ControlMsg::SustainStart {
            id: 2,
            kbps: 6000,
            duration_ms: 10_000,
            packet_size: 1043,
            frame_fps: 60,
        };
        let OldMsg::SustainStart {
            id,
            kbps,
            duration_ms,
            packet_size,
        } = serde_json::from_slice(&encode_msg(&f)[4..]).unwrap()
        else {
            panic!("旧版本应能读出 SustainStart")
        };
        assert_eq!(
            (id, kbps, duration_ms, packet_size),
            (2, 6000, 10_000, 1043)
        );
        let old =
            r#"{"type":"sustain_start","id":3,"kbps":1000,"duration_ms":1000,"packet_size":1043}"#;
        assert!(matches!(
            serde_json::from_str::<ControlMsg>(old).unwrap(),
            ControlMsg::SustainStart { frame_fps: 0, .. }
        ));
    }

    #[test]
    fn helpers() {
        assert!(sunshine_pin_valid("0123"));
        assert!(!sunshine_pin_valid("123"));
        assert!(!sunshine_pin_valid("12a4"));
        assert_eq!(sanitize_name("  a\nb\u{7}c "), "abc");
        assert_eq!(sanitize_name("\n"), "未命名设备");
        assert_eq!(
            from_hex(&to_hex(&[0, 1, 0xab, 0xff])).unwrap(),
            [0, 1, 0xab, 0xff]
        );
        assert!(from_hex("abc").is_none());
        assert!(from_hex("zz").is_none());
    }

    /// 键位方案的两条消息：旧版本（a56101a 及更早）那里是不认识的消息（被忽略，不会断开控制通道）；
    /// 本版本能读回；`KeymapResult` 只有必填字段时也能读（以后的版本可能不填原因）。
    #[test]
    fn keymap_messages_are_compatible() {
        // 旧版本的 ControlMsg：认识的类型之外一律是 Unknown（与 a56101a 的定义方式相同）。
        #[derive(Deserialize, Debug)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            Ping {
                #[allow(dead_code)]
                seq: u64,
            },
            #[serde(other)]
            Unknown,
        }
        let set = ControlMsg::KeymapSet {
            id: 7,
            scheme: keymap::MAC.into(),
        };
        let res = ControlMsg::KeymapResult {
            id: 7,
            applied: false,
            reason: Some(keymap_reason::BUSY.into()),
            error: Some("另一台设备正在使用".into()),
        };
        for m in [&set, &res] {
            let enc = encode_msg(m);
            assert!(matches!(
                serde_json::from_slice::<OldMsg>(&enc[4..]).unwrap(),
                OldMsg::Unknown
            ));
            assert_eq!(&serde_json::from_slice::<ControlMsg>(&enc[4..]).unwrap(), m);
        }
        let v: serde_json::Value = serde_json::from_slice(&encode_msg(&set)[4..]).unwrap();
        assert_eq!(v["type"], "keymap_set");
        assert_eq!(v["scheme"], "mac");
        let bare = r#"{"type":"keymap_result","id":3,"applied":true}"#;
        assert_eq!(
            serde_json::from_str::<ControlMsg>(bare).unwrap(),
            ControlMsg::KeymapResult {
                id: 3,
                applied: true,
                reason: None,
                error: None
            }
        );
        let ok = ControlMsg::KeymapResult {
            id: 3,
            applied: true,
            reason: None,
            error: None,
        };
        assert!(!String::from_utf8_lossy(&encode_msg(&ok)).contains("reason"));
    }

    /// 剪贴板和键盘鼠标状态的三条消息：旧版本（a56101a）那里是不认识的消息（被忽略，不会断开控制通道）；
    /// 本版本能读回；最大的一段剪贴板文字（全是要转义的字符）编码后仍在单条消息的上限之内。
    #[test]
    fn clipboard_and_input_messages_are_compatible() {
        #[derive(Deserialize, Debug)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            Ping {
                #[allow(dead_code)]
                seq: u64,
            },
            #[serde(other)]
            Unknown,
        }
        let msgs = [
            ControlMsg::ClipboardMode { enabled: true },
            ControlMsg::ClipboardText {
                id: 3,
                part: 0,
                parts: 2,
                text: "你好\r\n\"引号\"\t\u{1}".into(),
            },
            ControlMsg::InputState {
                blocked: input_block::ELEVATED.into(),
            },
        ];
        for m in &msgs {
            let enc = encode_msg(m);
            assert!(matches!(
                serde_json::from_slice::<OldMsg>(&enc[4..]).unwrap(),
                OldMsg::Unknown
            ));
            assert_eq!(&serde_json::from_slice::<ControlMsg>(&enc[4..]).unwrap(), m);
        }
        let v: serde_json::Value = serde_json::from_slice(&encode_msg(&msgs[0])[4..]).unwrap();
        assert_eq!(v["type"], "clipboard_mode");
        let v: serde_json::Value = serde_json::from_slice(&encode_msg(&msgs[2])[4..]).unwrap();
        assert_eq!(
            (v["type"].as_str(), v["blocked"].as_str()),
            (Some("input_state"), Some("elevated"))
        );
        // 最坏情况：每个字符转义成 6 字节（\u0001），一段最多 CLIPBOARD_CHUNK_BYTES 字节。
        let worst = ControlMsg::ClipboardText {
            id: u64::MAX,
            part: CLIPBOARD_MAX_PARTS,
            parts: CLIPBOARD_MAX_PARTS,
            text: "\u{1}".repeat(CLIPBOARD_CHUNK_BYTES / 6),
        };
        assert!(encode_msg(&worst).len() - 4 <= MAX_MSG_LEN);
        assert!(
            CLIPBOARD_MAX_BYTES.div_ceil(CLIPBOARD_CHUNK_BYTES / 6) <= CLIPBOARD_MAX_PARTS as usize
        );
    }

    /// 文件互传的两条控制消息：旧版本（剪贴板那一版及更早）那里是不认识的消息（被忽略，不会断开控制通道）；
    /// 本版本能读回；没有字段的 `FileLinkRequest` 编码成只有类型的 JSON。
    #[test]
    fn file_transfer_messages_are_compatible() {
        #[derive(Deserialize, Debug)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            Ping {
                #[allow(dead_code)]
                seq: u64,
            },
            ClipboardMode {
                #[allow(dead_code)]
                enabled: bool,
            },
            #[serde(other)]
            Unknown,
        }
        for m in [
            ControlMsg::FileRecvMode { enabled: false },
            ControlMsg::FileLinkRequest,
        ] {
            let enc = encode_msg(&m);
            assert!(matches!(
                serde_json::from_slice::<OldMsg>(&enc[4..]).unwrap(),
                OldMsg::Unknown
            ));
            assert_eq!(serde_json::from_slice::<ControlMsg>(&enc[4..]).unwrap(), m);
        }
        assert_eq!(
            &encode_msg(&ControlMsg::FileLinkRequest)[4..],
            br#"{"type":"file_link_request"}"#
        );
    }

    /// 麦克风的两条消息：旧版本那里是不认识的消息（被忽略，不会断开控制通道）；本版本能读回；
    /// 没有设备名时不写 `device`。
    #[test]
    fn mic_messages_are_compatible() {
        #[derive(Deserialize, Debug)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            Ping {
                #[allow(dead_code)]
                seq: u64,
            },
            FileLinkRequest,
            #[serde(other)]
            Unknown,
        }
        let msgs = [
            ControlMsg::MicMode { on: true },
            ControlMsg::MicState {
                state: mic_state::READY.into(),
                device: Some("CABLE Input (VB-Audio Virtual Cable)".into()),
            },
            ControlMsg::MicState {
                state: mic_state::NO_DEVICE.into(),
                device: None,
            },
        ];
        for m in &msgs {
            let enc = encode_msg(m);
            assert!(matches!(
                serde_json::from_slice::<OldMsg>(&enc[4..]).unwrap(),
                OldMsg::Unknown
            ));
            assert_eq!(&serde_json::from_slice::<ControlMsg>(&enc[4..]).unwrap(), m);
        }
        assert_eq!(
            &encode_msg(&msgs[0])[4..],
            br#"{"type":"mic_mode","on":true}"#
        );
        assert_eq!(
            &encode_msg(&msgs[2])[4..],
            br#"{"type":"mic_state","state":"no_device"}"#
        );
    }

    /// 副屏的三条消息：旧版本那里是不认识的消息（被忽略，不会断开控制通道）；本版本能读回；
    /// `ExtendResult` 只有必填字段时也能读（以后的版本可能不填模式），没有说明时不写 `message`。
    #[test]
    fn extend_messages_are_compatible() {
        #[derive(Deserialize, Debug)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            Ping {
                #[allow(dead_code)]
                seq: u64,
            },
            #[serde(other)]
            Unknown,
        }
        let msgs = [
            ControlMsg::ExtendStart {
                id: 7,
                width: 2560,
                height: 1440,
                fps: 60,
            },
            ControlMsg::ExtendResult {
                id: 7,
                state: extend_state::READY.into(),
                width: 1920,
                height: 1080,
                fps: 60,
                message: None,
            },
            ControlMsg::ExtendResult {
                id: 8,
                state: extend_state::DRIVER_MISSING.into(),
                width: 2560,
                height: 1440,
                fps: 60,
                message: Some("没有装虚拟显示器驱动".into()),
            },
            ControlMsg::ExtendStop,
        ];
        for m in &msgs {
            let enc = encode_msg(m);
            assert!(matches!(
                serde_json::from_slice::<OldMsg>(&enc[4..]).unwrap(),
                OldMsg::Unknown
            ));
            assert_eq!(&serde_json::from_slice::<ControlMsg>(&enc[4..]).unwrap(), m);
        }
        assert_eq!(
            &encode_msg(&msgs[0])[4..],
            br#"{"type":"extend_start","id":7,"width":2560,"height":1440,"fps":60}"#
        );
        assert_eq!(
            &encode_msg(&msgs[1])[4..],
            br#"{"type":"extend_result","id":7,"state":"ready","width":1920,"height":1080,"fps":60}"#
        );
        assert_eq!(&encode_msg(&msgs[3])[4..], br#"{"type":"extend_stop"}"#);
        let bare = r#"{"type":"extend_result","id":3,"state":"busy","future_field":1}"#;
        assert_eq!(
            serde_json::from_str::<ControlMsg>(bare).unwrap(),
            ControlMsg::ExtendResult {
                id: 3,
                state: "busy".into(),
                width: 0,
                height: 0,
                fps: 0,
                message: None,
            }
        );
    }

    /// `NetInfo` 在旧版本那里是不认识的消息（被忽略）；本版本能读回。
    #[test]
    fn net_info_is_compatible() {
        #[derive(Deserialize, Debug)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldMsg {
            Ping {
                #[allow(dead_code)]
                seq: u64,
            },
            #[serde(other)]
            Unknown,
        }
        let m = ControlMsg::NetInfo {
            nat: nat_kind::DEPENDENT.into(),
            ipv6: true,
        };
        let enc = encode_msg(&m);
        assert!(matches!(
            serde_json::from_slice::<OldMsg>(&enc[4..]).unwrap(),
            OldMsg::Unknown
        ));
        assert_eq!(serde_json::from_slice::<ControlMsg>(&enc[4..]).unwrap(), m);
    }
}
