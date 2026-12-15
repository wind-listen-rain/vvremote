//! 移动端主控会话的配置（可从 JSON 读出）。字段名是对 Java 侧的约定，不能随便改。

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::stream::{BitrateMode, DisplayMode, FPS_CHOICES, Resolution, StreamSettings};

/// 会话配置。JSON 例子见 `crates/vv-android/JAVA接口说明.md`。
///
/// 只有 `server`（或 `servers`）、`data_dir`、`device_code` 是必填的；其余字段可以省略（取默认值）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MobileConfig {
    /// 会合服务器地址，例如 `http://1.2.3.4:7843`；只写 `1.2.3.4` 时自动补 `http://` 和默认端口 7843。
    /// 给了 `servers` 时可以省略（或填 `servers` 的第一个）。
    #[serde(default)]
    pub server: String,
    /// 同一台服务器的一组候选地址（按优先顺序，例如家里 Wi-Fi 里的地址、外面能用的地址），一般来自连接码。
    /// 非空时取代 `server`：连接时同时去试，排在前面的通了就用它。省略或为空时只用 `server`。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<String>,
    /// 会合服务器的访问密钥（服务器设置了才需要；空字符串视为没有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key: Option<String>,
    /// 数据目录（必须显式给出，安卓上没有 HOME）：本机身份密钥、已配对的被控端、串流结果的记录、日志都放这里。
    /// 安卓上一般用 `Context.getFilesDir()` 下的一个子目录。
    pub data_dir: PathBuf,
    /// 本机名称（配对时告诉对方，对方的“已信任设备”里显示它）。空时用“安卓设备”。
    #[serde(default)]
    pub device_name: String,
    /// 对方的 9 位设备码（可以带空格或连字符）。
    pub device_code: String,
    /// 对方屏幕上的 6 位配对码（第一次连接这台电脑时才需要；不知道时省略，需要时会收到
    /// `pairing_code_required` 事件，再用 `pairing_code` 命令提供）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_code: Option<String>,
    /// 画质偏好。
    #[serde(default)]
    pub quality: QualityPrefs,
    /// 本地监听地址，默认 `127.0.0.1`（Moonlight 里添加的就是这个地址）。
    #[serde(default = "default_listen_ip")]
    pub listen_ip: IpAddr,
    /// 隧道就绪后自动测速并选画质（默认 `true`）。为 `false` 时由调用方发 `probe` 命令。
    #[serde(default = "yes")]
    pub auto_probe: bool,
    /// 本地监听的基准端口。**正常使用必须省略**（与对方 Sunshine 的端口相同，Moonlight 才能用）；
    /// 只给自动化测试用（被控端和主控端在同一台机器上时端口会冲突）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_base_port: Option<u16>,
    /// 当作对方的副屏（默认 `false`）：连上后请对方建一块虚拟屏（扩展屏），画面显示那块屏。结果见 `extend` 事件；
    /// 准备好时 `quality_chosen` 的分辨率和帧率就是虚拟屏的模式。只影响这一次连接。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub extend_display: bool,
}

fn default_listen_ip() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn yes() -> bool {
    true
}

impl MobileConfig {
    /// 最少的几项，其余取默认值。
    pub fn new(
        server: impl Into<String>,
        data_dir: impl Into<PathBuf>,
        device_code: impl Into<String>,
    ) -> Self {
        Self {
            server: server.into(),
            servers: Vec::new(),
            access_key: None,
            data_dir: data_dir.into(),
            device_name: String::new(),
            device_code: device_code.into(),
            pairing_code: None,
            quality: QualityPrefs::default(),
            listen_ip: default_listen_ip(),
            auto_probe: true,
            local_base_port: None,
            extend_display: false,
        }
    }
}

/// 画质偏好。
///
/// 分辨率和帧率是**上限**：实际值由测速结果按画质表往下选（见 [`crate::quality`]）。
/// 屏幕的原生分辨率和刷新率由调用方给出：“自动”时取不超过屏幕的最高一档。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityPrefs {
    /// 码率：`{"mode":"auto","max_mbps":20}`（按测速自动选，不超过 20 Mbps）
    /// 或 `{"mode":"fixed","mbps":30}`（总用 30 Mbps，线路带不动时只提醒）。
    pub bitrate: BitrateMode,
    /// 分辨率上限：`"720p"`、`"1080p"`、`"1440p"`、`"4k"`，`null` 为自动（按屏幕）。
    pub max_resolution: Option<Resolution>,
    /// 帧率上限，`null` 为自动（按屏幕刷新率，取 30/60/120 里不超过它的最高一档）。
    pub max_fps: Option<u32>,
    /// 屏幕原生分辨率（像素，横竖不论）；不知道时为 0。
    pub screen_width: u32,
    pub screen_height: u32,
    /// 屏幕刷新率（Hz）；不知道时为 0。
    pub screen_refresh_hz: f64,
}

impl Default for QualityPrefs {
    fn default() -> Self {
        Self {
            bitrate: BitrateMode::Auto { max_mbps: 20 },
            max_resolution: None,
            max_fps: None,
            screen_width: 0,
            screen_height: 0,
            screen_refresh_hz: 0.0,
        }
    }
}

fn rank(r: Resolution) -> usize {
    Resolution::ALL.iter().position(|x| *x == r).unwrap_or(0)
}

impl QualityPrefs {
    /// 屏幕放得下的最高一档分辨率（至少 720P）；不知道屏幕大小时为 `None`。
    pub fn native_resolution(&self) -> Option<Resolution> {
        if self.screen_width == 0 || self.screen_height == 0 {
            return None;
        }
        let long = self.screen_width.max(self.screen_height);
        let short = self.screen_width.min(self.screen_height);
        Some(
            Resolution::ALL
                .iter()
                .copied()
                .rfind(|r| {
                    let (w, h) = r.size();
                    w <= long && h <= short
                })
                .unwrap_or(Resolution::P720),
        )
    }

    /// 屏幕刷新率对应的帧率档（30/60/120 里不超过刷新率的最高一档，59.94 Hz 算 60）；不知道时为 `None`。
    pub fn native_fps(&self) -> Option<u32> {
        let hz = self.screen_refresh_hz;
        if !hz.is_finite() || hz < 1.0 {
            return None;
        }
        Some(
            FPS_CHOICES
                .iter()
                .copied()
                .rfind(|&c| c as f64 <= hz + 0.5)
                .unwrap_or(FPS_CHOICES[0]),
        )
    }

    /// 选画质的起点：分辨率取 min(上限, 屏幕)，帧率取 min(上限, 屏幕)；都不知道时 1080P、60 帧。
    pub fn resolution(&self) -> Resolution {
        match (self.max_resolution, self.native_resolution()) {
            (Some(m), Some(n)) => {
                if rank(m) <= rank(n) {
                    m
                } else {
                    n
                }
            }
            (Some(m), None) => m,
            (None, Some(n)) => n,
            (None, None) => Resolution::P1080,
        }
    }

    /// 见 [`Self::resolution`]。帧率限制在 10～240 之间。
    pub fn fps(&self) -> u32 {
        let f = match (self.max_fps, self.native_fps()) {
            (Some(c), Some(n)) => c.min(n),
            (Some(c), None) => c,
            (None, Some(n)) => n,
            (None, None) => 60,
        };
        f.clamp(10, 240)
    }

    /// 交给 [`crate::quality::choose`] 的设置（窗口模式对安卓没有意义，固定为全屏）。
    pub fn stream_settings(&self) -> StreamSettings {
        StreamSettings {
            resolution: self.resolution(),
            fps: self.fps(),
            bitrate: self.bitrate,
            display_mode: DisplayMode::Fullscreen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs(w: u32, h: u32, hz: f64) -> QualityPrefs {
        QualityPrefs {
            screen_width: w,
            screen_height: h,
            screen_refresh_hz: hz,
            ..Default::default()
        }
    }

    #[test]
    fn picks_from_screen() {
        // 2560×1600、120 Hz 的平板：2K、120 帧。
        let p = prefs(2560, 1600, 120.0);
        assert_eq!(p.resolution(), Resolution::P1440);
        assert_eq!(p.fps(), 120);
        // 竖着报的也一样。
        assert_eq!(prefs(1600, 2560, 90.0).resolution(), Resolution::P1440);
        assert_eq!(prefs(1600, 2560, 90.0).fps(), 60);
        assert_eq!(prefs(1200, 1920, 59.94).resolution(), Resolution::P1080);
        assert_eq!(prefs(1200, 1920, 59.94).fps(), 60);
        // 很小的屏幕：至少 720P。
        assert_eq!(prefs(1024, 600, 60.0).resolution(), Resolution::P720);
        // 不知道屏幕：1080P、60 帧。
        let d = QualityPrefs::default();
        assert_eq!((d.resolution(), d.fps()), (Resolution::P1080, 60));
        // 上限比屏幕低：按上限；比屏幕高：按屏幕。
        let mut p = prefs(2560, 1600, 120.0);
        p.max_resolution = Some(Resolution::P1080);
        p.max_fps = Some(60);
        assert_eq!((p.resolution(), p.fps()), (Resolution::P1080, 60));
        p.max_resolution = Some(Resolution::P2160);
        p.max_fps = Some(144);
        assert_eq!((p.resolution(), p.fps()), (Resolution::P1440, 120));
        let s = p.stream_settings();
        assert_eq!(s.bitrate, BitrateMode::Auto { max_mbps: 20 });
    }
}
