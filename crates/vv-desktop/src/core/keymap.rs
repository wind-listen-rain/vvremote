//! 键位方案：Mac 主控端控制 Windows 时，让 Command 起 Ctrl 的作用。
//!
//! Moonlight 6.2.0 在 macOS 上打开“捕获系统快捷键”后，左 Command 发 Windows 的左徽标键（VK 0x5B）、
//! 右 Command 发右徽标键（0x5C），Control 发 0xA2/0xA3，Option 发 0xA4/0xA5；它自己没有“把 Command 当 Ctrl”
//! 的选项。所以在被控端的 Sunshine 上用 `keybindings` 配置**互换**徽标键和 Ctrl（只把徽标键换成 Ctrl 的话，
//! Windows 上就再也按不出徽标键了）：
//! - Command + C/V/X/Z/A/S/F/W/T… 变成 Ctrl 组合；
//! - Mac 的 Control 当徽标键用（Control+D 显示桌面）；
//! - 对不上的：Command+Tab 变成 Ctrl+Tab（切换窗口用 Option+Tab）、Command+Q 不是关闭窗口、
//!   Command+←/→ 是按词跳而不是到行首行尾。
//!
//! Sunshine 的 `keybindings` 对所有会话生效、只在启动时读取，所以换方案要重启 Sunshine（见 `host_role`）。
//! 被控端是 Mac 时不需要互换：Sunshine 在 macOS 上把徽标键还原成 Command，Mac 控 Mac 本来就对。

use std::time::Duration;

use vv_proto::session::keymap;

pub use keymap::{DEFAULT, MAC};

/// 被控端换键位方案时，等新的画面服务准备好最多多久；超过了就恢复原来的方案（再等同样久）。
/// 依据：Windows 上 Sunshine 启动时要检测编码器，用记住的编码器时一般几秒到十几秒，没有记住时可能半分钟以上
/// （见 `sunshine.rs` 和 `host_role.rs` 的 `STARTUP_LIMIT`）。主控端最多等 [`CONTROLLER_WAIT`]。
pub const SWITCH_READY_LIMIT: Duration = Duration::from_secs(90);

/// 主控端最多等被控端回复多久：两次重启各 [`SWITCH_READY_LIMIT`]，加上结束旧进程（最多 8 秒）
/// 和判断别人是否在串流（1.5 秒）的时间，再留些余量。被控端那边处理请求的上限是 200 秒。
pub const CONTROLLER_WAIT: Duration = Duration::from_secs(210);

/// Sunshine 的默认键位替换（它自己的默认值，原样保留在列表最前面）：通用的 Shift/Ctrl/Alt 换成左边的那个。
const SUNSHINE_DEFAULTS: [(u8, u8); 3] = [(0x10, 0xA0), (0x11, 0xA2), (0x12, 0xA4)];
/// Mac 习惯：左右徽标键与左右 Ctrl 互换。
const MAC_SWAP: [(u8, u8); 4] = [(0x5B, 0xA2), (0xA2, 0x5B), (0x5C, 0xA3), (0xA3, 0x5C)];

/// 本机（被控端）是否需要为 Mac 习惯互换按键：只有 Windows 需要。`force` 是测试用的开关
/// （在 Mac 上也互换，用来验证 Sunshine 能读懂这一行配置）。
pub fn swap_needed_here(force: bool) -> bool {
    force || cfg!(windows)
}

/// 是否认识这个方案。
pub fn known(scheme: &str) -> bool {
    scheme == DEFAULT || scheme == MAC
}

/// 这个方案在本机的 Sunshine 上要写的 `keybindings` 值；不需要写（用 Sunshine 的默认值）时为 `None`。
/// 不认识的方案按默认处理（调用方应先用 [`known`] 拒绝）。
pub fn keybindings(scheme: &str, swap_here: bool) -> Option<String> {
    if scheme != MAC || !swap_here {
        return None;
    }
    let items: Vec<String> = SUNSHINE_DEFAULTS
        .iter()
        .chain(MAC_SWAP.iter())
        .flat_map(|(a, b)| [format!("0x{a:02X}"), format!("0x{b:02X}")])
        .collect();
    Some(format!("[{}]", items.join(", ")))
}

/// 主控端该请求哪个方案：macOS 上打开了“按 Mac 的习惯使用快捷键”时是 `mac`，其它情况是 `default`
/// （Windows 主控端连上时请求 `default`，被控端就会换回去）。
pub fn requested_scheme(mac_shortcuts: bool) -> &'static str {
    if cfg!(target_os = "macos") && mac_shortcuts {
        MAC
    } else {
        DEFAULT
    }
}

/// 给用户看的方案名。
pub fn label(scheme: &str) -> &'static str {
    match scheme {
        MAC => "Mac 快捷键习惯",
        DEFAULT => "默认键位",
        _ => "未知键位方案",
    }
}

/// 环境变量（开发、实测用）：覆盖传给 Moonlight 的 `--capture-system-keys` 取值（`always`、`fullscreen`、`never`；
/// `omit` 表示不传，按 Moonlight 自己的设置）。
pub const ENV_CAPTURE_SYSTEM_KEYS: &str = "VV_MOONLIGHT_CAPTURE_SYSTEM_KEYS";

/// 传给 Moonlight 的 `--capture-system-keys` 取值；不传时为 `None`。主控端是 macOS 时总传 `always`，
/// 否则 Command 键根本不发出去（Moonlight 默认只在捕获系统快捷键时才发送 Command）。
pub fn capture_system_keys() -> Option<String> {
    match std::env::var(ENV_CAPTURE_SYSTEM_KEYS).as_deref() {
        Ok(v @ ("always" | "fullscreen" | "never")) => return Some(v.to_string()),
        // 不传这个参数，按 Moonlight 自己的设置（实测“默认不发 Command”用）。
        Ok("omit") => return None,
        _ => {}
    }
    cfg!(target_os = "macos").then(|| "always".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings() {
        assert_eq!(keybindings(DEFAULT, true), None);
        assert_eq!(keybindings(MAC, false), None);
        assert_eq!(
            keybindings(MAC, true).unwrap(),
            "[0x10, 0xA0, 0x11, 0xA2, 0x12, 0xA4, 0x5B, 0xA2, 0xA2, 0x5B, 0x5C, 0xA3, 0xA3, 0x5C]"
        );
        assert!(known("mac") && known("default") && !known("linux"));
        assert!(swap_needed_here(true));
        assert_eq!(swap_needed_here(false), cfg!(windows));
        assert_eq!(requested_scheme(false), DEFAULT);
        assert_eq!(
            requested_scheme(true),
            if cfg!(target_os = "macos") {
                MAC
            } else {
                DEFAULT
            }
        );
    }

    /// 列表里每个来源键只出现一次（Sunshine 读配置时同一个来源键只认第一次），而且是成对的。
    #[test]
    fn no_duplicate_sources() {
        let all: Vec<u8> = SUNSHINE_DEFAULTS
            .iter()
            .chain(MAC_SWAP.iter())
            .map(|p| p.0)
            .collect();
        let mut d = all.clone();
        d.sort();
        d.dedup();
        assert_eq!(d.len(), all.len());
    }
}
