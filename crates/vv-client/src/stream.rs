//! 串流画质相关的设置类型（分辨率、帧率、码率模式、串流结果的记录）和服务器地址的规范化。
//!
//! 这些类型原先在 vv-desktop 的 `core/settings.rs` 里，原样搬到这里给桌面版和安卓版共用；
//! 序列化格式（桌面版设置文件 `vvremote.json` 里的写法）没有任何改变，vv-desktop 在原位置 `pub use` 它们。

use serde::{Deserialize, Serialize};

/// 串流分辨率。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Resolution {
    #[serde(rename = "720p")]
    P720,
    #[default]
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "1440p")]
    P1440,
    #[serde(rename = "4k")]
    P2160,
}

impl Resolution {
    pub const ALL: [Resolution; 4] = [Self::P720, Self::P1080, Self::P1440, Self::P2160];

    pub fn size(self) -> (u32, u32) {
        match self {
            Self::P720 => (1280, 720),
            Self::P1080 => (1920, 1080),
            Self::P1440 => (2560, 1440),
            Self::P2160 => (3840, 2160),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::P720 => "720P",
            Self::P1080 => "1080P",
            Self::P1440 => "2K（1440P）",
            Self::P2160 => "4K",
        }
    }

    /// 命令行写法：720p / 1080p / 1440p / 4k。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "720p" | "720" => Some(Self::P720),
            "1080p" | "1080" => Some(Self::P1080),
            "1440p" | "1440" | "2k" => Some(Self::P1440),
            "4k" | "2160p" | "2160" => Some(Self::P2160),
            _ => None,
        }
    }
}

/// Moonlight 窗口模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DisplayMode {
    #[default]
    Windowed,
    Fullscreen,
    Borderless,
}

impl DisplayMode {
    pub const ALL: [DisplayMode; 3] = [Self::Windowed, Self::Fullscreen, Self::Borderless];

    pub fn label(self) -> &'static str {
        match self {
            Self::Windowed => "窗口",
            Self::Fullscreen => "全屏",
            Self::Borderless => "无边框全屏",
        }
    }

    /// Moonlight `--display-mode` 的取值。
    pub fn arg(self) -> &'static str {
        match self {
            Self::Windowed => "windowed",
            Self::Fullscreen => "fullscreen",
            Self::Borderless => "borderless",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "windowed" | "window" => Some(Self::Windowed),
            "fullscreen" => Some(Self::Fullscreen),
            "borderless" => Some(Self::Borderless),
            _ => None,
        }
    }
}

/// 可选的帧率。
pub const FPS_CHOICES: [u32; 3] = [30, 60, 120];

/// 码率怎么定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum BitrateMode {
    /// 自动：连接时先测线路，按测得的干净速率选码率，不超过 `max_mbps`（见 `core::quality`）。
    Auto { max_mbps: u32 },
    /// 固定：总用这个码率（线路带不动时只提醒）。
    Fixed { mbps: u32 },
}

/// 串流设置（每次连接都按这个启动 Moonlight；“自动”码率时实际画质可能更低，见 `core::quality`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawStreamSettings")]
pub struct StreamSettings {
    pub resolution: Resolution,
    pub fps: u32,
    pub bitrate: BitrateMode,
    pub display_mode: DisplayMode,
}

/// 设置文件里的样子，兼容旧版本：旧版本只有 `bitrate_mbps`（`null` 表示按分辨率和帧率取一个固定值，
/// 界面上叫“自动”但其实不看线路；有数字表示用户自己定的固定码率）。
/// 迁移：旧的 `null` → 自动，最高码率取当时按分辨率和帧率的默认值；旧的数字 → 固定为这个数字。
#[derive(Deserialize)]
#[serde(default)]
struct RawStreamSettings {
    resolution: Resolution,
    fps: u32,
    bitrate: Option<BitrateMode>,
    bitrate_mbps: Option<u32>,
    display_mode: DisplayMode,
}

impl Default for RawStreamSettings {
    fn default() -> Self {
        let d = StreamSettings::default();
        Self {
            resolution: d.resolution,
            fps: d.fps,
            bitrate: None,
            bitrate_mbps: None,
            display_mode: d.display_mode,
        }
    }
}

impl From<RawStreamSettings> for StreamSettings {
    fn from(r: RawStreamSettings) -> Self {
        let bitrate = match (r.bitrate, r.bitrate_mbps) {
            (Some(b), _) => b,
            (None, Some(m)) => BitrateMode::Fixed { mbps: m },
            (None, None) => BitrateMode::Auto {
                max_mbps: Self::default_bitrate_mbps(r.resolution, r.fps),
            },
        };
        Self {
            resolution: r.resolution,
            fps: r.fps,
            bitrate,
            display_mode: r.display_mode,
        }
    }
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            resolution: Resolution::P1080,
            fps: 60,
            bitrate: BitrateMode::Auto { max_mbps: 20 },
            display_mode: DisplayMode::Windowed,
        }
    }
}

impl StreamSettings {
    /// 按分辨率和帧率给出的默认码率（Mbps），与 Moonlight 自带的默认值相近。
    pub fn default_bitrate_mbps(resolution: Resolution, fps: u32) -> u32 {
        let at60 = match resolution {
            Resolution::P720 => 10,
            Resolution::P1080 => 20,
            Resolution::P1440 => 40,
            Resolution::P2160 => 80,
        };
        match fps {
            0..=30 => at60 / 2,
            31..=60 => at60,
            _ => at60 * 3 / 2,
        }
    }

    /// 码率上限（自动时）或固定码率（Mbps）。
    pub fn limit_mbps(&self) -> u32 {
        match self.bitrate {
            BitrateMode::Auto { max_mbps } => max_mbps,
            BitrateMode::Fixed { mbps } => mbps,
        }
        .clamp(1, 500)
    }

    /// 是否自动码率。
    pub fn is_auto(&self) -> bool {
        matches!(self.bitrate, BitrateMode::Auto { .. })
    }

    /// 一行摘要，例如“1080P · 60 帧 · 码率自动（最高 20 Mbps）· 窗口”。
    pub fn summary(&self) -> String {
        let b = match self.bitrate {
            BitrateMode::Auto { .. } => format!("码率自动（最高 {} Mbps）", self.limit_mbps()),
            BitrateMode::Fixed { .. } => format!("{} Mbps", self.limit_mbps()),
        };
        format!(
            "{} · {} 帧 · {b} · {}",
            self.resolution.label(),
            self.fps,
            self.display_mode.label()
        )
    }
}

/// 一次串流结果的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    /// 以这个码率顺利跑了足够久（见 `quality::CLEAN_MIN_SECS`）。
    Clean,
    /// 在这个码率上持续拥堵，降低了画质。
    Lowered,
}

/// 一次串流的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkOutcome {
    pub kind: OutcomeKind,
    /// 当时设定的码率（kbps，名义值）。
    pub bitrate_kbps: u32,
    /// 线路上实际的流量（kbps）。顺利：画面方向接收速率的 90 百分位（画面静止时远低于码率，
    /// 所以“证明过”的只是这么多）；拥堵：被控端当时的发送速率（接收速率 ÷ 送达率）。没有数据时为 0。
    pub wire_kbps: u32,
    /// 持续了多久（秒）。
    pub secs: u32,
    /// 什么时候（Unix 秒）。
    pub at: u64,
    /// 走的是不是中转（`None` 为不知道）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<bool>,
    /// 这一段有没有请对方平滑发送（`None`：旧版本记下的，当时还没有平滑发送）。
    /// 没有平滑时的“降过画质”多半是成批突发造成的，不代表线路窄，选码率时不作为上限（见 `quality::History`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paced: Option<bool>,
}

/// 每台电脑最多记几次串流结果。
pub const OUTCOMES_KEEP: usize = 8;
/// 串流结果最多记多久（秒，30 天）。
pub const OUTCOMES_MAX_AGE: u64 = 30 * 86_400;

/// 见 [`Settings::normalized_server`]。
pub fn normalize_server(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    if s.is_empty() {
        return String::new();
    }
    let with_scheme = if s.contains("://") {
        s.to_string()
    } else {
        format!("http://{s}")
    };
    // 没有端口时补 7843（vv-server 的默认端口）。
    let after_scheme = with_scheme.split_once("://").map_or("", |x| x.1);
    let host_part = after_scheme.split('/').next().unwrap_or("");
    let has_port = if let Some(rest) = host_part.strip_prefix('[') {
        rest.split_once(']')
            .is_some_and(|(_, tail)| tail.starts_with(':'))
    } else {
        host_part.contains(':')
    };
    if has_port {
        with_scheme
    } else {
        let (scheme, rest) = with_scheme.split_once("://").unwrap_or(("http", ""));
        let (host, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        format!("{scheme}://{host}:7843{path}")
    }
}
