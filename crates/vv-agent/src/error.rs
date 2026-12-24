//! 对外的错误类型。`Display` 是可以直接显示给最终用户的中文说明。

use std::fmt;

/// vv远程 连接代理的错误。
///
/// 所有字段都是普通字符串或数字，可以克隆、可以跨线程传递，适合放进界面的事件里。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// 配置有误（例如基准端口无效、服务器地址格式不对）。
    InvalidConfig(String),
    /// 设备码格式不对（应为 9 位数字）。
    InvalidDeviceCode,
    /// 配对码格式不对（应为 6 位数字）。
    InvalidPairingCode,
    /// Sunshine PIN 格式不对（应为 4 位数字）。
    InvalidSunshinePin,
    /// 连不上会合服务器。
    ServerUnreachable(String),
    /// 连不上会合服务器，而且保存的地址全是局域网地址（或连接码里的多个候选，没有公网 IPv4 和域名），
    /// 也就是服务器多半是别人的电脑（“把这台电脑当服务器”）。与 [`Error::ServerUnreachable`] 是同一类问题，
    /// 只是给用户的说明不同。
    PeerServerUnreachable(String),
    /// 这个网络要先在浏览器里登录才能上网（学校、酒店的 Wi-Fi 常这样）：访问服务器时被转到了别的网址，
    /// 或者回来的是网页而不是服务器的回答。
    CaptivePortal,
    /// 会合服务器拒绝访问（访问密钥错误或缺失）。
    AccessDenied,
    /// 设备码无效或设备不在线（服务器故意不区分这两种情况）。
    DeviceNotFound,
    /// 查询失败次数过多，被服务器限流。
    RateLimited,
    /// 会合服务器返回了其它错误。
    Server(String),
    /// 要求只走中转（`--path relay`），但服务器没有开启中转或没能分配。
    RelayUnavailable,
    /// 本地端口被占用。
    LocalPortInUse { addr: String, detail: String },
    /// 在限定时间内没能与对方建立连接。`relay_available` 表示服务器开着中转（这次请求了中转）：
    /// 为 `true` 时直连和中转都没连通，多半是对方刚离线（服务器要约 1 分钟才知道）或服务器的中转端口没放行；
    /// 为 `false` 时只能直连，双方网络都限制直连就会这样，让服务器开启中转有用。
    ConnectFailed {
        detail: String,
        relay_available: bool,
    },
    /// 第一次连接这台被控端，需要被控端屏幕上显示的配对码。
    PairingCodeRequired,
    /// 配对失败（配对码错误）。`attempts_left` 为 0 表示被控端已经换了新的配对码。
    PairingFailed { attempts_left: u32 },
    /// 被控端短时间内配对失败次数过多，暂停接受新设备配对。`retry_after_secs` 为大约还要等多少秒。
    PairingPaused { retry_after_secs: Option<u64> },
    /// 主控端输入的设备码与被控端当前的设备码不一致。
    DeviceCodeMismatch,
    /// 设备码对应的被控端身份与之前配对时记住的不同。
    HostIdentityChanged {
        device_code: String,
        pinned: String,
        got: String,
    },
    /// 被控端不信任本机（从没配对过，或已被移除），需要重新配对。
    NotTrusted,
    /// 被控端在连接期间移除了对本机的信任。
    Revoked,
    /// 被控端同时处理的未配对连接太多。
    HostBusy,
    /// 被控端正在启动（画面服务还没准备好）。
    HostStarting,
    /// 配对码是对的，但被控端没能把本机存进信任列表（磁盘满、文件夹不可写等），配对没有完成。
    HostStorage,
    /// 当前没有连上被控端。
    NotConnected,
    /// 被控端拒绝了 Sunshine PIN（附带原因）。
    SunshinePinRejected(String),
    /// 等待对方回复超时。
    Timeout,
    /// 双方协议不兼容或对方发来了无法理解的消息。
    Protocol(String),
    /// 本地文件读写出错。
    Storage(String),
    /// 网络或内部错误。
    Network(String),
    /// 已主动停止。
    Shutdown,
    /// 对方的版本较旧，不支持线路测速。
    ProbeUnsupported,
    /// 线路测速没能完成（附原因）。
    ProbeFailed(String),
    /// 对方的版本较旧，不支持持续发送测试（`sustain`）。
    SustainUnsupported,
    /// 对方的版本较旧，不支持平滑发送（`pace`），也就不支持按帧突发的持续发送测试。
    PaceUnsupported,
    /// 对方的版本较旧，不支持键位方案（`keymap`）。
    KeymapUnsupported,
    /// 被控端主动、正常地停止了被控（退出程序、关闭“允许控制本机”等），会话结束，不再重连。
    /// `reason` 是对方给的说明（旧版本的被控端总是“被控端已退出”）。
    HostQuit { reason: String },
    /// 对方的版本较旧（或没有打开文件互传），不能互传文件。
    FileTransferUnsupported,
    /// 对方关闭了“允许接收文件”。
    FileReceiveOff,
    /// 要发送的不是一个普通文件（例如是文件夹）。
    NotAFile { name: String },
    /// 对方的版本较旧（或本机没有打开麦克风功能），不能用麦克风。
    MicUnsupported,
    /// 对方的版本较旧，不能当副屏（`extend_display`）。
    ExtendUnsupported,
}

/// 网络要先登录时给用户的说明（被控端的界面和日志、主控端都用这一句）。
pub const CAPTIVE_PORTAL_MSG: &str =
    "这个网络要先登录才能上网（学校、酒店的 Wi-Fi 常这样）。请先打开浏览器完成登录，再回来重试。";

fn short(id: &str) -> &str {
    id.get(..10).unwrap_or(id)
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(s) => write!(f, "配置有误：{s}"),
            Self::InvalidDeviceCode => write!(f, "设备码应为 9 位数字"),
            Self::InvalidPairingCode => write!(f, "配对码应为 6 位数字"),
            Self::InvalidSunshinePin => write!(f, "Sunshine PIN 应为 4 位数字"),
            Self::ServerUnreachable(s) => write!(f, "无法访问会合服务器：{s}"),
            Self::PeerServerUnreachable(s) => {
                write!(f, "连不上当服务器的那台电脑：{s}")
            }
            Self::CaptivePortal => write!(f, "{CAPTIVE_PORTAL_MSG}"),
            Self::AccessDenied => write!(
                f,
                "会合服务器拒绝访问：访问密钥错误或未设置（请确认与服务器的 --access-key 相同，并检查本机时间是否准确）"
            ),
            Self::DeviceNotFound => write!(f, "{}", vv_proto::api::LOOKUP_NOT_FOUND_MSG),
            Self::RateLimited => write!(f, "{}", vv_proto::api::LOOKUP_RATE_LIMITED_MSG),
            Self::Server(s) => write!(f, "会合服务器返回错误：{s}"),
            Self::RelayUnavailable => write!(
                f,
                "会合服务器没有开启 UDP 中转，或中转端口已用完（只走中转时需要服务器加 --relay-ports）"
            ),
            Self::LocalPortInUse { addr, detail } => write!(
                f,
                "无法监听本地 {addr}（{detail}）。如果本机也在运行 Sunshine，请换一个本地地址（例如 Windows 上的 127.0.0.2）；或检查是否已有另一个连接在使用这个地址"
            ),
            Self::ConnectFailed { detail, .. } => write!(f, "没能连上被控端：{detail}"),
            Self::PairingCodeRequired => {
                write!(f, "第一次连接这台电脑，需要输入对方屏幕上显示的 6 位配对码")
            }
            Self::PairingFailed { attempts_left: 0 } => write!(
                f,
                "配对码错误。连续错误次数已达上限，被控端已更换配对码，请向对方要新的配对码"
            ),
            Self::PairingFailed { attempts_left } => write!(
                f,
                "配对码错误，请核对对方屏幕上的 6 位配对码（再错 {attempts_left} 次，被控端会更换配对码）"
            ),
            Self::PairingPaused { retry_after_secs } => {
                write!(f, "对方暂时不接受新设备配对（最近输错配对码的次数太多），")?;
                match retry_after_secs {
                    Some(s) if *s > 60 => write!(f, "请约 {} 分钟后再试", s.div_ceil(60))?,
                    Some(_) => write!(f, "请 1 分钟后再试")?,
                    None => write!(f, "请稍后再试")?,
                }
                write!(f, "，或请对方在 vv远程 里点“恢复配对”")
            }
            Self::DeviceCodeMismatch => write!(
                f,
                "设备码与被控端当前的设备码不一致，请核对对方屏幕上的设备码"
            ),
            Self::HostIdentityChanged {
                device_code,
                pinned,
                got,
            } => write!(
                f,
                "安全警告：设备码 {} 对应的电脑身份变了（配对时记住的是 {}…，这次会合服务器给出的是 {}…），已拒绝连接。\
                 可能的原因有两种：一是会合服务器或网络被人篡改，想把你引到另一台电脑；\
                 二是对方重装了系统或 vv远程、删除了密钥文件，身份因此改变。\
                 如果确认是第二种情况，请先“忘记”这台设备（命令行：vv forget {}），再用对方屏幕上新的配对码重新配对。",
                vv_proto::format_code(device_code),
                short(pinned),
                short(got),
                device_code
            ),
            Self::NotTrusted => write!(
                f,
                "被控端不信任本机（可能已被对方移除）。请向对方要配对码，重新配对"
            ),
            Self::Revoked => write!(f, "被控端已移除对本机的信任，连接已断开"),
            Self::HostBusy => write!(f, "被控端正忙（同时有太多未配对的连接），请稍后再试"),
            Self::HostStarting => write!(f, "对方正在启动，请稍后再试"),
            Self::HostStorage => write!(
                f,
                "对方电脑没能保存配对结果（可能是磁盘满了或文件夹不可写），请对方检查后再试"
            ),
            Self::NotConnected => write!(f, "当前没有连上被控端"),
            Self::SunshinePinRejected(s) => write!(f, "被控端没能完成 Sunshine 配对：{s}"),
            Self::Timeout => write!(f, "等待对方回复超时"),
            Self::Protocol(s) => write!(f, "协议错误：{s}（双方版本可能不一致）"),
            Self::Storage(s) => write!(f, "读写本地文件失败：{s}"),
            Self::Network(s) => write!(f, "网络错误：{s}"),
            Self::Shutdown => write!(f, "已停止"),
            Self::ProbeUnsupported => write!(f, "对方的 vv远程 版本较旧，不支持线路测速"),
            Self::ProbeFailed(s) => write!(f, "线路测速没能完成：{s}"),
            Self::SustainUnsupported => write!(
                f,
                "被控端的 vv远程 版本较旧，不支持持续发送测试（sustain），请先把被控端更新到新版本"
            ),
            Self::PaceUnsupported => write!(
                f,
                "被控端的 vv远程 版本较旧，不支持平滑发送（以及按帧突发的持续发送测试），请先把被控端更新到新版本"
            ),
            Self::KeymapUnsupported => {
                write!(f, "被控端的 vv远程 版本较旧，不支持键位方案")
            }
            Self::HostQuit { reason } => write!(f, "被控端已停止被控（{reason}）"),
            Self::FileTransferUnsupported => {
                write!(
                    f,
                    "对方的 vv远程 版本较旧，不能互传文件，请对方更新到新版本"
                )
            }
            Self::FileReceiveOff => write!(f, "对方关闭了“允许接收文件”"),
            Self::NotAFile { name } => write!(
                f,
                "「{name}」是文件夹，暂时只能发送文件。可以先把文件夹压缩成一个文件再发送"
            ),
            Self::MicUnsupported => write!(
                f,
                "对方的 vv远程 版本较旧，不能使用麦克风，请对方更新到新版本"
            ),
            Self::ExtendUnsupported => {
                write!(f, "对方的 vv远程 版本较旧，不能当副屏，请对方更新到新版本")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Network(e.to_string())
    }
}
