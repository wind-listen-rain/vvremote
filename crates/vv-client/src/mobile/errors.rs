//! 连接库错误 → 稳定的错误代码 + 给用户看的中文说明（`ended` 事件里用）。

use vv_agent::Error;

/// 本机记得对方、对方却不再信任本机时，请用户重新输入配对码的说明（电脑版和移动端共用）。
pub const NOT_TRUSTED_REPAIR: &str = "对方电脑不再信任这台设备了（可能在对方那边被移除过，或对方重装过 vv远程）。请输入对方屏幕上现在显示的 6 位配对码，重新配对。";

/// 连不上“别人电脑当的服务器”时的说明（保存的服务器地址全是局域网地址或连接码给的多个候选，没有公网 IPv4
/// 和域名，见 [`vv_agent::looks_peer_hosted`]）。电脑版和移动端共用。
pub const PEER_SERVER_UNREACHABLE: &str = "连不上当服务器的那台电脑。请确认它开着、vv远程 在运行，并且和这台设备连的是同一个 Wi-Fi；不在同一个网络时，只有它显示“已确认在外面也能用”才连得上。它的网络换过的话，请在它上面点“添加设备”，重新扫码或粘贴连接码。";

/// 找不到设备码对应的电脑时的说明（电脑版和移动端共用）。
pub const DEVICE_NOT_FOUND: &str = "找不到这台电脑。可能是设备码不对，或者对方没有打开“允许控制本机”；也可能是对方换了服务器——请在对方电脑上点“添加设备”，在这台设备上重新扫码或粘贴连接码。";

/// 直连和中转都没连通、而服务器开着中转时的说明（电脑版和移动端共用）：多半是对方刚离线，或中转端口没放行。
pub const CONNECT_FAILED_WITH_RELAY: &str = "连不上对方电脑。对方可能刚刚离线（关机、睡眠或断网），请过一分钟再试；一直这样的话，请让服务器管理员检查服务器的中转端口（UDP）有没有放行。";

/// 只能直连而没连通、服务器没开中转时的说明（电脑版和移动端共用）。
pub const CONNECT_FAILED_NO_RELAY: &str =
    "连不上对方电脑。双方网络可能都限制了直接连接，请让服务器管理员开启中转功能，或稍后再试。";

/// 没连上对方时的说明：服务器开没开中转，该做的事不一样。
pub fn connect_failed(relay_available: bool) -> &'static str {
    if relay_available {
        CONNECT_FAILED_WITH_RELAY
    } else {
        CONNECT_FAILED_NO_RELAY
    }
}

/// 配对码是对的，但对方没能把本机存进信任列表时的说明（电脑版和移动端共用）。
pub const HOST_STORAGE: &str = "配对码是对的，但对方电脑没能保存配对结果，所以没有连上。多半是对方的磁盘满了，或者 vv远程 的数据文件夹写不进去。请对方检查后再试一次。";

/// 对方电脑的键盘鼠标被系统拦住时，主控端上显示的一句话（电脑版和移动端共用）。
pub fn input_block_text(b: vv_agent::InputBlock) -> &'static str {
    use vv_agent::InputBlock;
    match b {
        InputBlock::ElevatedWindow => {
            "对方电脑最前面的窗口需要管理员权限，暂时控制不了它。可以请对方电脑前的人处理，或让对方用管理员身份运行 vv远程。对方安装 vv远程 时选“完整安装”，以后就能远程操作这类窗口。"
        }
        InputBlock::SecureDesktop => {
            "对方电脑上正在显示权限确认框或锁屏，暂时控制不了，需要对方电脑前的人处理。对方安装 vv远程 时选“完整安装”，以后就能远程操作这类窗口。"
        }
        _ => "对方电脑暂时不接受远程的键盘鼠标操作。",
    }
}

/// 稳定的错误代码（Java 侧可以按它分支）。**取值是对外约定，不能随便改**；新增的错误归到 `other`。
///
/// | 代码 | 含义 |
/// |---|---|
/// | `closed` | 调用方主动关闭（不是错误） |
/// | `host_quit` | 对方主动停止了被控 |
/// | `invalid_config` | 配置有误（服务器地址、数据目录等） |
/// | `invalid_device_code` | 设备码格式不对 |
/// | `server_unreachable` | 连不上会合服务器（含连不上别人电脑当的服务器） |
/// | `captive_portal` | 这个网络要先在浏览器里登录才能上网 |
/// | `access_denied` | 访问密钥不对 |
/// | `device_not_found` | 设备码不对或对方不在线 |
/// | `rate_limited` | 查询太频繁，被服务器限流 |
/// | `server_error` | 会合服务器出错 |
/// | `relay_unavailable` | 服务器没开中转 |
/// | `local_port_in_use` | 本机端口被占用 |
/// | `connect_failed` | 打洞和中转都没连通 |
/// | `pairing_paused` | 对方暂停接受新设备配对 |
/// | `identity_changed` | 设备码对应的电脑身份变了（安全警告） |
/// | `not_trusted` | 对方不信任本机，需要重新配对 |
/// | `revoked` | 对方移除了对本机的信任 |
/// | `host_busy` | 对方正忙 |
/// | `host_starting` | 对方正在启动 |
/// | `timeout` | 等待对方回复超时 |
/// | `protocol` | 双方版本不兼容 |
/// | `storage` | 读写数据目录失败 |
/// | `network` | 其它网络错误 |
/// | `internal` | 内部错误（程序缺陷） |
/// | `other` | 其它 |
pub fn error_code(e: &Error) -> &'static str {
    match e {
        Error::InvalidConfig(_) => "invalid_config",
        Error::InvalidDeviceCode => "invalid_device_code",
        Error::ServerUnreachable(_) | Error::PeerServerUnreachable(_) => "server_unreachable",
        Error::CaptivePortal => "captive_portal",
        Error::AccessDenied => "access_denied",
        Error::DeviceNotFound => "device_not_found",
        Error::RateLimited => "rate_limited",
        Error::Server(_) => "server_error",
        Error::RelayUnavailable => "relay_unavailable",
        Error::LocalPortInUse { .. } => "local_port_in_use",
        Error::ConnectFailed { .. } => "connect_failed",
        Error::PairingPaused { .. } => "pairing_paused",
        Error::HostIdentityChanged { .. } => "identity_changed",
        Error::NotTrusted => "not_trusted",
        Error::Revoked => "revoked",
        Error::HostBusy => "host_busy",
        Error::HostStarting => "host_starting",
        Error::Timeout => "timeout",
        Error::Protocol(_) => "protocol",
        Error::Storage(_) => "storage",
        Error::Network(_) => "network",
        Error::HostQuit { .. } => "host_quit",
        Error::Shutdown => "closed",
        _ => "other",
    }
}

/// 给最终用户看的说明（不出现命令行参数和网络术语）。
pub fn user_message(e: &Error) -> String {
    match e {
        Error::InvalidConfig(s) => format!("设置有误：{s}"),
        Error::InvalidDeviceCode => "设备码应为 9 位数字，请核对后再输入。".into(),
        Error::InvalidPairingCode => "配对码应为 6 位数字。".into(),
        Error::InvalidSunshinePin => "画面配对码应为 4 位数字。".into(),
        Error::ServerUnreachable(_) => "连不上服务器。请检查服务器地址是否正确、服务器是否在运行，以及本机网络是否正常。".into(),
        Error::AccessDenied => "服务器拒绝访问：访问密钥不对或没有填写。也请检查本机的日期和时间是否准确。".into(),
        Error::PeerServerUnreachable(_) => PEER_SERVER_UNREACHABLE.into(),
        Error::CaptivePortal => vv_agent::CAPTIVE_PORTAL_MSG.into(),
        Error::DeviceNotFound => DEVICE_NOT_FOUND.into(),
        Error::RateLimited => "尝试次数太多，服务器暂时拒绝查询，请过几分钟再试。".into(),
        Error::Server(s) => format!("服务器出错：{s}"),
        Error::RelayUnavailable => "服务器没有开启中转功能，连不上对方。请联系服务器的管理员。".into(),
        Error::LocalPortInUse { addr, .. } => format!(
            "本机的端口 {addr} 已被占用（可能有另一个连接或应用正在使用）。请先断开其它连接后再试。"
        ),
        Error::ConnectFailed {
            relay_available, ..
        } => connect_failed(*relay_available).into(),
        Error::HostStorage => HOST_STORAGE.into(),
        Error::PairingCodeRequired => "第一次连接这台电脑，需要输入对方屏幕上显示的 6 位配对码。".into(),
        Error::PairingFailed { attempts_left: 0 } => "配对码不对。错误次数已达上限，对方的配对码已经更换，请向对方要新的配对码。".into(),
        Error::PairingFailed { attempts_left } => format!(
            "配对码不对，请核对对方屏幕上的 6 位配对码。再错 {attempts_left} 次，对方的配对码会自动更换。"
        ),
        Error::PairingPaused { .. } => e.to_string(),
        Error::HostIdentityChanged { .. } => "安全警告：这个设备码对应的电脑和上次连接时不是同一台，已拒绝连接。如果对方重装过系统或 vv远程，请先在本机忘记这台电脑，再用对方新的配对码重新连接；否则可能有人在冒充对方。".into(),
        Error::NotTrusted => "对方已不再信任本机（可能已把本机移除）。请向对方要配对码，重新配对。".into(),
        Error::Revoked => "对方已把本机移除，连接已断开。".into(),
        Error::HostBusy => "对方正忙，请稍后再试。".into(),
        Error::HostStarting => "对方正在启动，请稍后再试（对方的画面服务刚打开时需要准备一会儿）。".into(),
        Error::NotConnected => "还没有连上对方。".into(),
        Error::SunshinePinRejected(s) => format!("对方电脑没能完成画面配对：{s}"),
        Error::Timeout => "等待对方回应超时，请稍后再试。".into(),
        Error::Protocol(_) => "双方的 vv远程 版本可能不一致，请都更新到最新版本。".into(),
        Error::Storage(s) => format!("读写本地文件失败：{s}"),
        Error::Network(s) => format!("网络出错：{s}"),
        Error::Shutdown => "已断开。".into(),
        Error::HostQuit { reason } if reason == "被控端已退出" || reason.trim().is_empty() => {
            "对方退出了 vv远程，或关闭了“允许控制本机”，连接已结束。".into()
        }
        Error::HostQuit { reason } => format!("{reason}，连接已结束。"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_stable() {
        assert_eq!(error_code(&Error::DeviceNotFound), "device_not_found");
        assert_eq!(
            error_code(&Error::HostQuit { reason: "x".into() }),
            "host_quit"
        );
        assert_eq!(error_code(&Error::ProbeUnsupported), "other");
        assert_eq!(
            error_code(&Error::PeerServerUnreachable("x".into())),
            "server_unreachable"
        );
        assert_eq!(error_code(&Error::CaptivePortal), "captive_portal");
        assert_eq!(
            user_message(&Error::CaptivePortal),
            vv_agent::CAPTIVE_PORTAL_MSG
        );
        assert!(user_message(&Error::DeviceNotFound).contains("换了服务器"));
        // 普通的连不上服务器（单个公网地址）仍用原来的说法。
        assert!(user_message(&Error::ServerUnreachable("x".into())).starts_with("连不上服务器。"));
        for e in [
            Error::AccessDenied,
            Error::ConnectFailed {
                detail: "x".into(),
                relay_available: false,
            },
            Error::ConnectFailed {
                detail: "x".into(),
                relay_available: true,
            },
            Error::HostStorage,
            Error::RelayUnavailable,
            Error::PeerServerUnreachable("x".into()),
            Error::CaptivePortal,
            Error::DeviceNotFound,
        ] {
            let t = user_message(&e);
            for bad in ["--", "NAT", "QUIC", "iroh"] {
                assert!(!t.contains(bad), "{t}");
            }
        }
    }

    /// 没连上时，服务器开没开中转给的建议不同；开着时不能再叫人“开启中转”。
    #[test]
    fn connect_failed_depends_on_relay() {
        let t = |relay_available| {
            user_message(&Error::ConnectFailed {
                detail: "x".into(),
                relay_available,
            })
        };
        assert!(t(true).contains("过一分钟") && t(true).contains("中转端口（UDP）"));
        assert!(!t(true).contains("开启中转"), "{}", t(true));
        assert!(t(false).contains("开启中转"));
        // 代码不变（对外约定）。
        assert_eq!(error_code(&Error::HostStorage), "other");
        assert!(user_message(&Error::HostStorage).contains("没能保存配对结果"));
    }

    /// 被系统拦住的两种情况都告诉用户“完整安装”能解决。
    #[test]
    fn blocked_input_mentions_full_install() {
        use vv_agent::InputBlock;
        for b in [InputBlock::ElevatedWindow, InputBlock::SecureDesktop] {
            assert!(input_block_text(b).contains("完整安装"));
        }
        assert!(!input_block_text(InputBlock::Unknown).contains("完整安装"));
    }
}
