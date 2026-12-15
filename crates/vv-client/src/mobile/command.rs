//! 发给会话的命令。可以从 JSON 读出：`{"cmd":"submit_pin","pin":"1234"}`。
//! **字段名和取值是对外约定，不能随便改**（`tests/json_contract.rs` 把它们固定了下来）。

use serde::{Deserialize, Serialize};

/// 会话命令。`cmd` 是 snake_case 的变体名。
///
/// `Debug` 不会打印配对码和 PIN（日志里不许出现它们）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    /// 提供配对码（收到 `pairing_code_required` 之后）：`{"cmd":"pairing_code","code":"123456"}`。
    PairingCode { code: String },
    /// 把画面配对的 PIN（Moonlight 配对时的 4 位数字）交给对方的 Sunshine：
    /// `{"cmd":"submit_pin","pin":"1234","client_name":"我的平板"}`（`client_name` 可省略，
    /// 是 Sunshine 里显示的客户端名称，默认“vv远程”）。结果见 `pin_result` 事件。
    SubmitPin {
        pin: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_name: Option<String>,
    },
    /// 测速并选画质（`auto_probe` 为 `false` 时用；正在测时再发会被忽略）：`{"cmd":"probe"}`。
    Probe,
    /// 设置平滑发送：给 `bitrate_kbps`（画面码率，按 1.5 倍请求）或 `pace_kbps`（直接给平滑速率，0 关闭）。
    /// 选定画质后会自动按画面码率请求一次；调用方发过这条命令之后不再自动请求。
    SetPace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bitrate_kbps: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pace_kbps: Option<u32>,
    },
    /// 串流已开始（Game 已打开）：`{"cmd":"stream_started","bitrate_kbps":8000}`（`bitrate_kbps` 是实际交给
    /// Moonlight 的码率，可省略，省略时按选定的画质）。用于判断线路好坏（开始后 5 秒内不判断）和记录串流结果。
    StreamStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bitrate_kbps: Option<u32>,
    },
    /// 串流已停止（Game 已关闭）：`{"cmd":"stream_stopped"}`。
    StreamStopped,
    /// 系统报告网络变了（Wi-Fi 与移动网络切换等）：`{"cmd":"network_changed"}`。
    NetworkChanged,
    /// 打开或关闭麦克风：`{"cmd":"mic","on":true}`。每次连接默认关着；结果见 `mic` 事件
    /// （对方没有虚拟麦克风设备、另一台设备正在用等情况下会自动关掉并说明原因）。打开后把采集到的声音
    /// 经 `nativeMicPcm` 交进来。
    Mic { on: bool },
    /// 关闭会话（告诉对方“主控端已退出”，干净收尾）：`{"cmd":"close"}`。
    Close,
}

impl Command {
    /// 命令名（写日志用，不含参数）。
    pub fn name(&self) -> &'static str {
        match self {
            Self::PairingCode { .. } => "pairing_code",
            Self::SubmitPin { .. } => "submit_pin",
            Self::Probe => "probe",
            Self::SetPace { .. } => "set_pace",
            Self::StreamStarted { .. } => "stream_started",
            Self::StreamStopped => "stream_stopped",
            Self::NetworkChanged => "network_changed",
            Self::Mic { .. } => "mic",
            Self::Close => "close",
        }
    }

    /// 从 JSON 读出。出错时返回中文说明（不含原文，免得把配对码、PIN 带进日志）。
    pub fn from_json(s: &str) -> Result<Command, String> {
        serde_json::from_str(s).map_err(|e| {
            format!(
                "命令格式不对（第 {} 行第 {} 列：{:?}）",
                e.line(),
                e.column(),
                e.classify()
            )
        })
    }
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PairingCode { .. } => f.write_str("PairingCode { code: \"******\" }"),
            Self::SubmitPin { client_name, .. } => f
                .debug_struct("SubmitPin")
                .field("pin", &"****")
                .field("client_name", client_name)
                .finish(),
            Self::SetPace {
                bitrate_kbps,
                pace_kbps,
            } => f
                .debug_struct("SetPace")
                .field("bitrate_kbps", bitrate_kbps)
                .field("pace_kbps", pace_kbps)
                .finish(),
            Self::StreamStarted { bitrate_kbps } => f
                .debug_struct("StreamStarted")
                .field("bitrate_kbps", bitrate_kbps)
                .finish(),
            Self::Mic { on } => f.debug_struct("Mic").field("on", on).finish(),
            other => f.write_str(other.name()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_secrets() {
        let a = Command::PairingCode {
            code: "654321".into(),
        };
        let b = Command::SubmitPin {
            pin: "0427".into(),
            client_name: None,
        };
        assert!(!format!("{a:?}").contains("654321"));
        assert!(!format!("{b:?}").contains("0427"));
        // 解析出错的说明里也不带原文。
        let e = Command::from_json(r#"{"cmd":"submit_pin","pin":0427}"#).unwrap_err();
        assert!(!e.contains("0427"), "{e}");
    }
}
