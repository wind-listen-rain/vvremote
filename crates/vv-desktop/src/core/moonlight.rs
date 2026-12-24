//! 随附的 Moonlight（主控端的画面客户端）：命令行 `list`、`pair`、`stream`、`quit` 的封装，
//! 以及从它的日志里取出串流结束时的统计。
//!
//! 依据 docs/bundling-notes.md：`pair` 不会自己退出，配对是否成功用 `list` 判断（成功退出码 0）；
//! 串流一定带 `--packet-size 1024`；Windows 上工作目录必须是放了 `portable.dat` 的文件夹。
//!
//! 怎样结束各个 Moonlight 进程（2026-12-04 查 macOS 上“Moonlight 意外退出”时定下）：
//! - `list`：一打印出结论就强制结束，不让它自己退出（它自己退出时偶尔崩溃，见 [`run_until_answer`]）；
//! - `pair`：确认配对成功（或放弃）后强制结束——配对结果此时已写进设置文件，它没有需要收尾的事；
//! - `stream`：必须请它正常退出（释放键盘鼠标、打印统计、按 `--quit-after` 通知对方结束会话），
//!   见 `controller_role::stop_stream`。

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::child::{Answer, OutStream, ProcessSpec, Spawned, run_until_answer, spawn};
use super::quality::StreamPlan;

/// Moonlight 里的应用名（Sunshine 的桌面）。
pub const APP_NAME: &str = "Desktop";

/// 怎样运行 Moonlight。
#[derive(Debug, Clone)]
pub struct Moonlight {
    pub program: PathBuf,
    /// 工作目录（Windows 上是便携模式的数据文件夹）；`None` 表示继承。
    pub cwd: Option<PathBuf>,
    /// 我们保存它输出的文件夹。
    pub log_dir: PathBuf,
}

/// `list` 没能给出结论的两种情况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListError {
    /// 在限定时间内没有结束（第一次运行时被安全软件扫描、线路延迟很高等），再试一次多半就好。
    Slow,
    /// 启动不了（附给用户看的原因）。
    Failed(String),
}

impl std::fmt::Display for ListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Slow => {
                f.write_str("本机的画面客户端（Moonlight）启动太慢或没有响应，请再试一次。")
            }
            Self::Failed(m) => f.write_str(m),
        }
    }
}

impl Moonlight {
    fn spec(&self) -> ProcessSpec {
        ProcessSpec::new(&self.program).cwd_opt(self.cwd.as_deref())
    }

    /// 本机的 Moonlight 是否已与 `addr` 上的 Sunshine 配对（`list` 成功即为已配对）。
    ///
    /// `list` 一打印出结论（标准输出里出现应用名，或标准错误里说“没有配对”）就立即强制结束它，
    /// 不让它自己退出：Moonlight 6.2.0 自己退出时偶尔崩溃（见 [`run_until_answer`]）。
    pub async fn is_paired(&self, addr: &str, timeout: Duration) -> Result<bool, ListError> {
        let spec = self.spec().arg("list").arg(addr);
        match run_until_answer(&spec, timeout, list_verdict).await {
            Ok(Answer::Decided { value: paired, .. }) => {
                if !paired {
                    tracing::debug!("Moonlight list {addr}：还没有配对");
                }
                Ok(paired)
            }
            Ok(Answer::Exited(Some(0), _)) => Ok(true),
            Ok(Answer::Exited(code, out)) => {
                let tail = out.lines().rev().take(3).collect::<Vec<_>>().join(" / ");
                if code.is_none() {
                    // 被信号结束：多半就是上面说的退出时崩溃。按“未配对”处理，调用方会再试。
                    tracing::warn!("Moonlight list {addr} 异常结束（被信号结束）：{tail}");
                } else {
                    tracing::debug!("Moonlight list {addr} 退出码 {code:?}：{tail}");
                }
                Ok(false)
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                tracing::warn!("Moonlight list {addr}：{e}");
                Err(ListError::Slow)
            }
            Err(e) => Err(ListError::Failed(format!("无法运行 Moonlight：{e}"))),
        }
    }

    /// 便携模式的设置文件里，地址为 `addr` 的电脑是否已存下对方的证书（Moonlight 配对成功时存下）。
    /// 找不到设置文件或这台电脑时返回 `None`（说不准）。用来在配对过程中少运行几次 `list`。
    pub fn has_server_cert(&self, addr: &str) -> Option<bool> {
        let dir = self.cwd.as_deref()?;
        crate::platform::moonlight_ini_paths(dir)
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .find_map(|text| ini_host_has_cert(&text, addr))
    }

    /// 开始配对（这个进程不会自己退出，配对成功后由调用方结束它）。
    pub fn start_pair(&self, addr: &str, pin: &str) -> std::io::Result<Spawned> {
        let spec = self
            .spec()
            .args(["pair", addr, "--pin", pin])
            .output(self.log_dir.join("moonlight-pair.log"));
        spawn(&spec)
    }

    /// 开始串流。返回进程和保存它输出的文件。`capture_keys`：`--capture-system-keys` 的取值，不传时为 `None`
    /// （macOS 主控端总传 `always`，见 `core::keymap::capture_system_keys`）。
    pub fn start_stream(
        &self,
        addr: &str,
        s: &StreamPlan,
        capture_keys: Option<&str>,
    ) -> std::io::Result<(Spawned, PathBuf)> {
        // 同一秒里可能重开（降低画质重连），文件名加一个序号免得覆盖。
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let out = self.log_dir.join(format!(
            "moonlight-stream-{}-{}.log",
            super::settings::now_unix(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let spec = self
            .spec()
            .args(stream_args(addr, s, capture_keys))
            .output(&out);
        Ok((spawn(&spec)?, out))
    }
}

/// 从 `list` 的一行输出判断是否已配对：标准输出只在成功时逐行打印应用名；
/// 没配对时标准错误里是 “Computer … has not been paired. …”。其它行（日志改写提示、Qt 告警）不算结论。
pub fn list_verdict(which: OutStream, line: &str) -> Option<bool> {
    match which {
        OutStream::Stdout if line.trim() == APP_NAME => Some(true),
        OutStream::Stderr if line.contains("has not been paired") => Some(false),
        _ => None,
    }
}

/// 在 Moonlight 设置文件（INI）的 `[hosts]` 段里找手工地址为 `addr`（“IP” 或 “IP:端口”，端口默认 47989）
/// 的电脑，返回它是否存有对方的证书（`srvcert`）；没有这台电脑时返回 `None`。
pub fn ini_host_has_cert(text: &str, addr: &str) -> Option<bool> {
    let (ip, port) = match addr.rsplit_once(':') {
        Some((ip, port)) if !ip.contains(':') => (ip, port),
        _ => (addr, "47989"),
    };
    let ip = ip.trim_start_matches('[').trim_end_matches(']');
    // 序号 → (手工地址, 手工端口, 是否有证书)
    let mut hosts: std::collections::BTreeMap<&str, (Option<&str>, Option<&str>, bool)> =
        Default::default();
    let mut in_hosts = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_hosts = t.eq_ignore_ascii_case("[hosts]");
            continue;
        }
        if !in_hosts {
            continue;
        }
        let Some((key, value)) = t.split_once('=') else {
            continue;
        };
        // 只看电脑本身的键（“1\manualaddress”），不看它的应用（“1\apps\1\name”）。
        let Some((n, leaf)) = key.split_once('\\') else {
            continue;
        };
        if leaf.contains('\\') {
            continue;
        }
        let e = hosts.entry(n).or_default();
        match leaf {
            "manualaddress" => e.0 = Some(value),
            "manualport" => e.1 = Some(value),
            "srvcert" => e.2 = value.contains("BEGIN CERTIFICATE"),
            _ => {}
        }
    }
    hosts
        .values()
        .find(|(a, p, _)| *a == Some(ip) && p.unwrap_or("47989") == port)
        .map(|h| h.2)
}

/// `stream` 的参数。`capture_keys` 见 [`Moonlight::start_stream`]。
///
/// `--capture-system-keys always`：Moonlight 6.2.0 在 macOS 上默认（不捕获系统快捷键时）根本不发送 Command 键；
/// 捕获之后左 Command 发左徽标键、右 Command 发右徽标键，Command+Tab 这类系统快捷键也发给对方。
/// 这个选项只对这一次串流生效，不改 Moonlight 自己的设置。
pub fn stream_args(addr: &str, s: &StreamPlan, capture_keys: Option<&str>) -> Vec<String> {
    let (w, h) = s.resolution.size();
    let mut v = vec![
        "stream".into(),
        addr.into(),
        APP_NAME.into(),
        "--resolution".into(),
        format!("{w}x{h}"),
        "--fps".into(),
        s.fps.to_string(),
        "--bitrate".into(),
        s.bitrate_kbps.to_string(),
        // 回环地址被判成“本地”还是“远程”不确定；1392 字节的包加上隧道开销可能超过路径上限。
        "--packet-size".into(),
        "1024".into(),
        "--display-mode".into(),
        s.display_mode.arg().into(),
        // 远程桌面用的鼠标模式；结束串流后让被控端退出桌面会话，下次连接不弹“是否退出”。
        "--absolute-mouse".into(),
        "--quit-after".into(),
    ];
    if let Some(c) = capture_keys {
        v.extend(["--capture-system-keys".into(), c.to_string()]);
    }
    v
}

/// Moonlight 在 macOS 等系统上会把日志改写到别的文件，并打印 “Redirecting log output to <路径>”。
pub fn redirected_log_path(output: &str) -> Option<PathBuf> {
    output.lines().find_map(|l| {
        l.split_once("Redirecting log output to ")
            .map(|(_, p)| PathBuf::from(p.trim()))
            .filter(|p| !p.as_os_str().is_empty())
    })
}

/// 读出一次串流的全部日志（我们保存的输出，加上它改写到的日志文件）。
pub fn read_stream_log(output_file: &Path) -> String {
    let mut text = std::fs::read_to_string(output_file).unwrap_or_default();
    if let Some(p) = redirected_log_path(&text)
        && let Ok(more) = std::fs::read_to_string(&p)
    {
        text.push('\n');
        text.push_str(&more);
    }
    text
}

/// 从 Moonlight 日志里取出 “Global video stats” 那一段（串流正常结束时它会打印）。
pub fn extract_video_stats(log: &str) -> Option<String> {
    let start = log.rfind("Global video stats")?;
    let mut out = Vec::new();
    for line in log[start..].lines() {
        let l = line.trim_end();
        if out.len() > 2 && (l.is_empty() || looks_like_timestamped(l)) {
            break;
        }
        out.push(l.to_string());
        if out.len() > 20 {
            break;
        }
    }
    Some(out.join("\n"))
}

/// Moonlight 普通日志行以“00:00:25 - ”开头。
fn looks_like_timestamped(l: &str) -> bool {
    let b = l.as_bytes();
    b.len() > 11 && b[2] == b':' && b[5] == b':' && &l[8..11] == " - "
}

/// 4 位随机 PIN。
pub fn random_pin() -> String {
    format!("{:04}", rand::random_range(0..10_000u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::settings::{DisplayMode, Resolution};

    #[test]
    fn stream_arguments() {
        let s = StreamPlan {
            resolution: Resolution::P1440,
            fps: 120,
            bitrate_kbps: 50_000,
            display_mode: DisplayMode::Borderless,
        };
        let a = stream_args("127.0.0.2", &s, None).join(" ");
        assert_eq!(
            a,
            "stream 127.0.0.2 Desktop --resolution 2560x1440 --fps 120 --bitrate 50000 --packet-size 1024 --display-mode borderless --absolute-mouse --quit-after"
        );
        let a = stream_args("127.0.0.2", &s, Some("always")).join(" ");
        assert!(
            a.ends_with("--quit-after --capture-system-keys always"),
            "{a}"
        );
    }

    #[test]
    fn list_output_verdict() {
        assert_eq!(list_verdict(OutStream::Stdout, "Desktop"), Some(true));
        assert_eq!(list_verdict(OutStream::Stdout, "Desktop\r"), Some(true));
        assert_eq!(list_verdict(OutStream::Stdout, "Steam Big Picture"), None);
        assert_eq!(
            list_verdict(
                OutStream::Stderr,
                "Computer 甲 has not been paired. Please open Moonlight to pair before retrieving games list."
            ),
            Some(false)
        );
        assert_eq!(
            list_verdict(
                OutStream::Stderr,
                "Redirecting log output to /tmp/Moonlight-1.log"
            ),
            None
        );
        // 应用名出现在标准错误里不算。
        assert_eq!(list_verdict(OutStream::Stderr, "Desktop"), None);
    }

    #[test]
    fn server_cert_in_ini() {
        let ini = "[General]\nmdns=false\n\n[hosts]\n1\\apps\\1\\name=Desktop\n1\\apps\\size=1\n1\\hostname=甲\n1\\manualaddress=203.0.113.5\n1\\manualport=47989\n1\\srvcert=@ByteArray(-----BEGIN CERTIFICATE-----\\nMIIC\\n-----END CERTIFICATE-----\\n)\n2\\hostname=乙\n2\\manualaddress=127.0.0.3\n2\\manualport=47989\n2\\srvcert=@ByteArray()\nsize=2\n";
        assert_eq!(ini_host_has_cert(ini, "203.0.113.5:47989"), Some(true));
        assert_eq!(ini_host_has_cert(ini, "203.0.113.5"), Some(true));
        assert_eq!(ini_host_has_cert(ini, "127.0.0.3:47989"), Some(false));
        assert_eq!(ini_host_has_cert(ini, "127.0.0.3:48989"), None);
        assert_eq!(ini_host_has_cert(ini, "127.0.0.4:47989"), None);
        // 还没有证书这一行（刚由 list 加进来的电脑）。
        let fresh = "[hosts]\r\n1\\hostname=甲\r\n1\\manualaddress=203.0.113.5\r\n1\\manualport=47989\r\nsize=1\r\n";
        assert_eq!(ini_host_has_cert(fresh, "203.0.113.5:47989"), Some(false));
        // 地址只出现在别的段里不算。
        assert_eq!(
            ini_host_has_cert("[General]\n1\\manualaddress=203.0.113.5\n", "203.0.113.5"),
            None
        );
        let m = Moonlight {
            program: PathBuf::from("/nonexistent"),
            cwd: None,
            log_dir: PathBuf::from("/nonexistent"),
        };
        assert_eq!(m.has_server_cert("203.0.113.5"), None);
    }

    #[test]
    fn stats_extraction() {
        let log = "Redirecting log output to /tmp/Moonlight-1.log\n00:00:24 - SDL Info (0): Quit event received\n00:00:25 - SDL Info (0): \nGlobal video stats\n------------------\nIncoming frame rate from network: 60.02 FPS\nAverage network latency: 1 ms (variance: 0 ms)\n00:00:25 - SDL Info (0): Stopping input stream...\n";
        assert_eq!(
            redirected_log_path(log),
            Some(PathBuf::from("/tmp/Moonlight-1.log"))
        );
        let s = extract_video_stats(log).unwrap();
        assert!(s.starts_with("Global video stats"));
        assert!(s.contains("60.02 FPS"));
        assert!(s.ends_with("(variance: 0 ms)"), "{s}");
        assert!(extract_video_stats("nothing").is_none());
        for _ in 0..50 {
            let p = random_pin();
            assert!(vv_proto::session::sunshine_pin_valid(&p));
        }
    }
}
