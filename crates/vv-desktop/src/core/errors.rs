//! 把连接库的错误改写成普通用户看得懂的中文（不出现命令行参数和网络术语）。

use vv_agent::Error;

/// 给最终用户看的说明。
pub fn friendly(e: &Error) -> String {
    match e {
        Error::InvalidConfig(s) if s.contains("服务器地址") => format!(
            "服务器地址格式不对（{s}）。应写成 http://服务器IP:7843 这样的形式。"
        ),
        Error::InvalidConfig(s) => format!("设置有误：{s}"),
        Error::InvalidDeviceCode => "设备码应为 9 位数字，请核对后再输入。".into(),
        Error::InvalidPairingCode => "配对码应为 6 位数字。".into(),
        Error::InvalidSunshinePin => "内部错误：画面配对码格式不对。".into(),
        Error::ServerUnreachable(_) => "连不上服务器。请确认提供服务器的那台电脑（或云主机）开着、连着网，地址和连接码没有抄错；不在同一个 Wi-Fi 里时，那台服务器要“在外面也能用”才连得上。云主机还要检查防火墙是否放行了相应端口。".into(),
        Error::PeerServerUnreachable(_) => vv_client::mobile::errors::PEER_SERVER_UNREACHABLE.into(),
        Error::CaptivePortal => vv_agent::CAPTIVE_PORTAL_MSG.into(),
        Error::AccessDenied => "服务器拒绝访问：访问密钥不对或没有填写。也请检查本机的日期和时间是否准确。".into(),
        Error::DeviceNotFound => vv_client::mobile::errors::DEVICE_NOT_FOUND.into(),
        Error::RateLimited => "尝试次数太多，服务器暂时拒绝查询，请过几分钟再试。".into(),
        Error::Server(s) => format!("服务器出错：{s}"),
        Error::RelayUnavailable => "服务器没有开启中转功能，连不上对方。请联系服务器的管理员。".into(),
        Error::LocalPortInUse { addr, .. } => format!(
            "本机的地址 {addr} 已被占用（可能有另一个连接正在使用）。请先断开其它连接后再试。"
        ),
        Error::ConnectFailed(_) => "连不上对方电脑。双方网络可能都限制了直接连接，请让服务器管理员开启中转功能，或稍后再试。".into(),
        Error::PairingCodeRequired => "第一次连接这台电脑，需要输入对方屏幕上显示的 6 位配对码。".into(),
        Error::PairingFailed { attempts_left: 0 } => "配对码不对。错误次数已达上限，对方的配对码已经更换，请向对方要新的配对码。".into(),
        Error::PairingFailed { attempts_left } => format!(
            "配对码不对，请核对对方屏幕上的 6 位配对码。再错 {attempts_left} 次，对方的配对码会自动更换。"
        ),
        Error::PairingPaused { .. } => e.to_string(),
        Error::DeviceCodeMismatch => "设备码与对方当前的设备码不一致，请核对对方屏幕上的设备码。".into(),
        Error::HostIdentityChanged { .. } => "安全警告：这个设备码对应的电脑和上次连接时不是同一台，已拒绝连接。如果对方重装过系统或 vv远程，请在“最近连接”里先“忘记”这台电脑，再用对方新的配对码重新连接；否则可能有人在冒充对方。".into(),
        Error::NotTrusted => "对方已不再信任本机（可能已把本机移除）。请向对方要配对码，重新配对。".into(),
        Error::Revoked => "对方已把本机移除，连接已断开。".into(),
        Error::HostBusy => "对方正忙，请稍后再试。".into(),
        Error::HostStarting => "对方正在启动，请稍后再试（对方的画面服务刚打开时需要准备一会儿，第一次可能要半分钟）。".into(),
        Error::NotConnected => "还没有连上对方。".into(),
        Error::SunshinePinRejected(s) => format!("对方电脑没能完成画面配对：{s}"),
        Error::Timeout => "等待对方回应超时，请稍后再试。".into(),
        Error::Protocol(_) => "双方的 vv远程 版本可能不一致，请都更新到最新版本。".into(),
        Error::Storage(s) => format!("读写本地文件失败：{s}"),
        Error::Network(s) => format!("网络出错：{s}"),
        Error::Shutdown => "已停止。".into(),
        Error::HostQuit { reason } if reason == "被控端已退出" || reason.trim().is_empty() => {
            "对方退出了 vv远程，或关闭了“允许控制本机”，连接已结束。".into()
        }
        Error::HostQuit { reason } => format!("{reason}，连接已结束。"),
        Error::KeymapUnsupported => {
            "对方的 vv远程 版本较旧，不能按 Mac 的习惯处理快捷键。".into()
        }
        other => other.to_string(),
    }
}

/// 连不上服务器这类问题值得自动重试（例如开机自启时网络还没准备好）。
pub fn retryable(e: &Error) -> bool {
    matches!(
        e,
        Error::ServerUnreachable(_)
            | Error::PeerServerUnreachable(_)
            | Error::CaptivePortal
            | Error::Network(_)
            | Error::Timeout
            | Error::Server(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_command_line_jargon() {
        let samples = [
            Error::AccessDenied,
            Error::ConnectFailed("x".into()),
            Error::RelayUnavailable,
            Error::HostIdentityChanged {
                device_code: "123456789".into(),
                pinned: "a".into(),
                got: "b".into(),
            },
            Error::PairingPaused {
                retry_after_secs: Some(300),
            },
            Error::PeerServerUnreachable("x".into()),
            Error::CaptivePortal,
            Error::DeviceNotFound,
        ];
        for e in samples {
            let t = friendly(&e);
            for bad in ["--", "NAT", "QUIC", "iroh", "vv forget", "格式不对"] {
                assert!(!t.contains(bad), "{t}");
            }
        }
        assert!(friendly(&Error::CaptivePortal).contains("先登录"));
        assert!(friendly(&Error::PeerServerUnreachable("x".into())).contains("同一个 Wi-Fi"));
        assert!(friendly(&Error::DeviceNotFound).contains("换了服务器"));
        assert!(
            retryable(&Error::CaptivePortal)
                && retryable(&Error::PeerServerUnreachable("x".into()))
        );
    }
}
