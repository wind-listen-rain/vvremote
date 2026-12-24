//! 随附的 Sunshine（被控端的画面服务）：私有配置目录、基准端口选择、日志里的故障识别、
//! 意外退出后的重启（带退避，几次后放弃）、把 Moonlight 配对 PIN 写进它的标准输入。
//!
//! 依据 docs/bundling-notes.md：只监听 127.0.0.1、所有路径类配置写绝对路径、首次启动前预置网页管理密码、
//! 用 `-0` 从标准输入读 PIN（不等提示，直接写“PIN + 换行”）。

use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, watch};

use super::child::{ExitInfo, ProcessSpec, SpawnFn, Spawned, run_capture};
use super::settings::write_private;

/// Sunshine 默认的基准端口。
pub const DEFAULT_BASE_PORT: u16 = vv_proto::ports::DEFAULT_BASE_PORT;
/// 默认端口被占用时，依次尝试 基准 + 100、+200……
pub const BASE_PORT_STEP: u16 = 100;
/// 网页管理的用户名（密码随机生成）。
pub const WEBUI_USER: &str = "vvremote";

/// Sunshine 用到的 TCP 端口（相对基准端口的偏移）：HTTPS −5、HTTP 0、网页管理 +1、RTSP +21。
const TCP_OFFSETS: [i32; 4] = [-5, 0, 1, 21];
/// UDP：视频 +9、控制 +10、音频 +11。
const UDP_OFFSETS: [i32; 3] = [9, 10, 11];

fn port_at(base: u16, off: i32) -> Option<u16> {
    u16::try_from(base as i32 + off).ok().filter(|p| *p > 0)
}

/// 这个基准端口是否已被别的程序（例如用户自己装的 Sunshine）占用。
///
/// 不能只靠“绑定失败”判断：Sunshine 设置了 reuse_address，绑定未必报错（见 bundling-notes）。
/// 所以先尝试连接本机的 TCP 端口，连得上就说明有人在用；再试绑定。
pub fn base_port_in_use(base: u16) -> bool {
    let mut addrs = Vec::new();
    for off in TCP_OFFSETS {
        let Some(p) = port_at(base, off) else {
            return true;
        };
        addrs.push(SocketAddr::from((Ipv4Addr::LOCALHOST, p)));
    }
    // 四个端口同时试连：Windows 上连接本机没人监听的端口不会立即被拒绝，而是等到超时，挨个试要多花几倍时间。
    let connected = std::thread::scope(|sc| {
        let hs: Vec<_> = addrs
            .iter()
            .map(|a| {
                sc.spawn(move || TcpStream::connect_timeout(a, Duration::from_millis(150)).is_ok())
            })
            .collect();
        hs.into_iter().any(|h| h.join().unwrap_or(true))
    });
    if connected {
        return true;
    }
    for a in &addrs {
        if TcpListener::bind(a).is_err() {
            return true;
        }
    }
    for off in UDP_OFFSETS {
        let Some(p) = port_at(base, off) else {
            return true;
        };
        if UdpSocket::bind((Ipv4Addr::UNSPECIFIED, p)).is_err() {
            return true;
        }
    }
    false
}

/// 选一个没人用的基准端口：先试 `preferred`，再试 `preferred + 100`、`+200`……最多试 30 个。
pub fn choose_base_port(preferred: u16) -> Option<u16> {
    (0..30u16)
        .filter_map(|i| preferred.checked_add(i * BASE_PORT_STEP))
        .filter(|b| vv_proto::ports::base_port_valid(*b))
        .find(|b| !base_port_in_use(*b))
}

/// 准备好的 Sunshine 私有目录。
#[derive(Debug, Clone)]
pub struct SunshineSetup {
    /// 私有目录（配置、状态、证书、日志都在这里）。
    pub dir: PathBuf,
    /// Sunshine 程序。
    pub program: PathBuf,
    /// 配置文件。
    pub conf: PathBuf,
    /// Sunshine 自己写的日志（我们从这里识别故障）。
    pub log: PathBuf,
    /// 标准输出 / 标准错误。
    pub console_log: PathBuf,
    /// 记录子进程号，下次启动时清理上次遗留的进程。
    pub pid_file: PathBuf,
    pub base_port: u16,
}

impl SunshineSetup {
    /// 启动 Sunshine 的命令：`sunshine <配置文件> -0`，工作目录是程序所在的文件夹。
    pub fn spec(&self) -> ProcessSpec {
        ProcessSpec::new(&self.program)
            .arg(&self.conf)
            .arg("-0")
            .cwd_opt(self.program.parent())
            .stdin(true)
            .output(&self.console_log)
    }
}

/// 写配置文件和应用列表；第一次时预置网页管理的随机密码。
///
/// `extra` 是平台相关的附加配置（例如 Windows 上的手柄驱动与 NVIDIA 选项）。
pub async fn prepare(
    dir: &Path,
    program: &Path,
    base_port: u16,
    device_name: &str,
    extra: &[(&str, &str)],
) -> Result<SunshineSetup, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("无法创建 {}：{e}", dir.display()))?;
    let p = |name: &str| dir.join(name);
    let conf = p("sunshine.conf");
    let creds = p("sunshine_credentials.json");
    let apps = p("apps.json");
    let mut lines: Vec<(String, String)> = vec![
        ("port".into(), base_port.to_string()),
        ("bind_address".into(), "127.0.0.1".into()),
        ("sunshine_name".into(), sanitize_conf_value(device_name)),
        ("file_state".into(), path_str(&p("sunshine_state.json"))),
        ("credentials_file".into(), path_str(&creds)),
        ("file_apps".into(), path_str(&apps)),
        ("pkey".into(), path_str(&p("cakey.pem"))),
        ("cert".into(), path_str(&p("cacert.pem"))),
        ("log_path".into(), path_str(&p("sunshine.log"))),
        ("system_tray".into(), "disabled".into()),
        ("upnp".into(), "disabled".into()),
        // 第一版只支持键鼠，不支持手柄。关掉手柄还能省掉 Sunshine 启动时一次手柄驱动授权检查：
        // 没装那个驱动的 Windows 电脑上，这个检查要白等约 7.8 秒（2026-12-02 实测并在源码里确认）。
        ("controller".into(), "disabled".into()),
    ];
    for (k, v) in extra {
        lines.push(((*k).into(), (*v).into()));
    }
    let mut text = String::from("# 由 vv远程 生成，每次启动都会覆盖。\n");
    for (k, v) in &lines {
        text.push_str(&format!("{k} = {v}\n"));
    }
    std::fs::write(&conf, text).map_err(|e| format!("无法写入 {}：{e}", conf.display()))?;
    // 内容是固定的：文件没有、是空的、损坏了（例如上次写到一半断电），或者里面没有主控端要找的 “Desktop”，都重写。
    if !apps_file_ok(&apps) {
        if apps.exists() {
            tracing::warn!("[本机] 画面服务的应用列表损坏或缺少桌面，重新生成");
        }
        let json = serde_json::json!({
            "env": {},
            "apps": [{ "name": super::moonlight::APP_NAME, "image-path": "desktop.png" }]
        });
        write_private(&apps, &serde_json::to_vec_pretty(&json).unwrap_or_default())
            .map_err(|e| format!("无法写入 {}：{e}", apps.display()))?;
    }
    if !creds.exists() {
        // 首次启动前预置网页管理的用户名和随机密码，免得被本机其它程序抢先设置。
        let password: String = (0..24)
            .map(|_| {
                const A: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
                A[rand::random_range(0..A.len())] as char
            })
            .collect();
        let spec = ProcessSpec::new(program)
            .arg(&conf)
            .arg("--creds")
            .arg(WEBUI_USER)
            .arg(&password)
            .cwd_opt(program.parent());
        let r = run_capture(&spec, Duration::from_secs(30)).await;
        if !creds.exists() {
            let detail = match r {
                Ok((code, out)) => format!(
                    "退出码 {:?}，输出：{}",
                    code,
                    out.lines().rev().take(3).collect::<Vec<_>>().join(" / ")
                ),
                Err(e) => e.to_string(),
            };
            return Err(format!("没能初始化画面服务的管理密码（{detail}）"));
        }
        write_private(
            &p("webui-password.txt"),
            format!("Sunshine 网页管理（仅本机 127.0.0.1:{}）\n用户名：{WEBUI_USER}\n密码：{password}\n", base_port + 1).as_bytes(),
        )
        .map_err(|e| format!("保存管理密码失败：{e}"))?;
    }
    Ok(SunshineSetup {
        dir: dir.to_path_buf(),
        program: program.to_path_buf(),
        conf,
        log: p("sunshine.log"),
        console_log: p("sunshine-console.log"),
        pid_file: p("sunshine.pid"),
        base_port,
    })
}

/// 应用列表能读、能解析，而且里面有主控端固定要找的那个应用（“Desktop”）。
fn apps_file_ok(p: &Path) -> bool {
    std::fs::read(p)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| {
            v.get("apps")?.as_array().map(|a| {
                a.iter().any(|x| {
                    x.get("name").and_then(serde_json::Value::as_str)
                        == Some(super::moonlight::APP_NAME)
                })
            })
        })
        .unwrap_or(false)
}

fn path_str(p: &Path) -> String {
    p.display().to_string()
}

/// 配置值里不能有换行。
fn sanitize_conf_value(s: &str) -> String {
    let v: String = s.chars().filter(|c| !c.is_control()).collect();
    if v.trim().is_empty() {
        "vv远程".into()
    } else {
        v.trim().to_string()
    }
}

/// 从 Sunshine 日志里识别出的问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SunshineIssue {
    /// macOS：没有“屏幕录制”权限。
    NoScreenPermission,
    /// 找不到可用的显示器或编码器。
    NoDisplayOrEncoder,
    /// 程序所在的文件夹不可写（Windows 上它会打印 “Do not run Sunshine.exe manually” 后退出）。
    FolderNotWritable,
    /// 其它致命错误（日志原文）。
    Fatal(String),
}

impl SunshineIssue {
    /// 重启也解决不了的问题。
    pub fn is_permanent(&self) -> bool {
        matches!(self, Self::NoScreenPermission | Self::FolderNotWritable)
    }

    /// 给最终用户看的说明。
    pub fn message(&self) -> String {
        match self {
            Self::NoScreenPermission => "画面服务还没有“录屏”权限。请打开“系统设置 → 隐私与安全性 → 录屏与系统录音”，把列表里的 Sunshine（vv远程 自带的画面服务）打开，然后回到这里重新打开“允许控制本机”。".into(),
            Self::NoDisplayOrEncoder => "没有找到可用的显示器或显卡编码器，对方可能看不到画面。请确认显示器已连接、显卡驱动已正常安装。".into(),
            Self::FolderNotWritable => "画面服务无法在它自己的文件夹里写文件。用压缩包版的，请把 vv远程 整个文件夹放到桌面、D 盘等普通位置（不要放在 Program Files 里）；用安装版的，请重新安装一次。然后重新打开 vv远程。".into(),
            Self::Fatal(t) => format!("画面服务遇到严重错误：{t}"),
        }
    }
}

/// 识别一行 Sunshine 日志。
pub fn classify_line(line: &str) -> Option<SunshineIssue> {
    if line.contains("No screen capture permission") {
        return Some(SunshineIssue::NoScreenPermission);
    }
    if line.contains("Unable to find display or encoder") {
        return Some(SunshineIssue::NoDisplayOrEncoder);
    }
    if line.contains("Do not run Sunshine.exe manually") {
        return Some(SunshineIssue::FolderNotWritable);
    }
    if let Some(i) = line.find("Fatal: ") {
        let t = line[i + 7..].trim();
        if !t.is_empty() {
            return Some(SunshineIssue::Fatal(t.chars().take(200).collect()));
        }
    }
    None
}

/// 跟踪一个不断增长的日志文件（文件变短时从头读）。
#[derive(Debug)]
pub struct LogTail {
    path: PathBuf,
    pos: u64,
    partial: String,
}

impl LogTail {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            pos: 0,
            partial: String::new(),
        }
    }

    /// 读出新增的完整行。
    pub fn poll(&mut self) -> Vec<String> {
        let Ok(mut f) = std::fs::File::open(&self.path) else {
            return Vec::new();
        };
        let len = f.metadata().map_or(0, |m| m.len());
        if len < self.pos {
            self.pos = 0;
            self.partial.clear();
        }
        if len == self.pos || f.seek(SeekFrom::Start(self.pos)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        if f.take(4 * 1024 * 1024).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        self.pos += buf.len() as u64;
        self.partial.push_str(&String::from_utf8_lossy(&buf));
        let mut out = Vec::new();
        while let Some(i) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=i).collect();
            out.push(line.trim_end().to_string());
        }
        out
    }
}

/// 从 Sunshine 日志里看到的、计时和记住编码器用的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SunEvent {
    /// 一个计时节点（`key` 是固定的英文标识，`label` 是中文说明）。
    Mark { key: &'static str, label: String },
    /// Sunshine 选定了编码器（例如 `nvenc`、`quicksync`、`videotoolbox`）。
    EncoderChosen(String),
    /// 指定的编码器没有通过 Sunshine 的检测。
    EncoderRejected(String),
}

/// 接收 [`SunEvent`] 的回调。
pub type SunEventFn = std::sync::Arc<dyn Fn(SunEvent) + Send + Sync>;

/// 方括号里的名字，例如 "Trying encoder [nvenc]" → "nvenc"。
fn bracketed(line: &str) -> String {
    line.rsplit_once('[')
        .and_then(|(_, r)| r.split_once(']'))
        .map(|(n, _)| n.trim().to_string())
        .unwrap_or_default()
}

/// 识别 Sunshine 日志里与计时、编码器有关的行。
pub fn progress_events(line: &str) -> Vec<SunEvent> {
    let mark = |key, label: String| SunEvent::Mark { key, label };
    let mut v = Vec::new();
    if line.contains("Testing for available encoders") {
        v.push(mark(
            "encoder_probe_start",
            "Sunshine 开始检测编码器".into(),
        ));
    } else if line.contains("Trying encoder [") {
        v.push(mark(
            "encoder_try",
            format!("Sunshine 尝试编码器 {}", bracketed(line)),
        ));
    } else if line.contains("Encoder [") && line.contains("] failed") {
        let name = line
            .split_once("Encoder [")
            .and_then(|(_, r)| r.split_once(']'))
            .map_or(String::new(), |(n, _)| n.to_string());
        v.push(mark("encoder_fail", format!("编码器 {name} 不可用")));
    } else if line.contains("Found H.264 encoder:") {
        let name = bracketed(line);
        v.push(mark("encoder_found", format!("Sunshine 选定编码器 {name}")));
        v.push(SunEvent::EncoderChosen(name));
    } else if line.contains("Couldn't find any working encoder matching [") {
        let name = bracketed(line);
        v.push(mark(
            "encoder_rejected",
            format!("指定的编码器 {name} 不可用"),
        ));
        v.push(SunEvent::EncoderRejected(name));
    } else if line.contains("Encoder reenumeration is required") {
        v.push(mark(
            "sunshine_reprobe",
            "Sunshine 决定在开始会话前重新检测编码器".into(),
        ));
    } else if line.contains("Executing [") {
        v.push(mark(
            "sunshine_launch",
            "Sunshine 收到启动桌面的请求".into(),
        ));
    } else if line.contains("New streaming session started") {
        v.push(mark("sunshine_session", "Sunshine 开始串流会话".into()));
    } else if line.contains("CLIENT CONNECTED") {
        v.push(mark(
            "sunshine_client_connected",
            "Sunshine：客户端已连上".into(),
        ));
    } else if line.contains("CLIENT DISCONNECTED") {
        v.push(mark(
            "sunshine_client_disconnected",
            "Sunshine：客户端已断开".into(),
        ));
    }
    v
}

/// 开始第一个串流会话后这么久之内意外退出，才怀疑是编码器的问题（见 [`exit_suspects_encoder`]）。
pub const ENCODER_SUSPECT_WINDOW: Duration = Duration::from_secs(30);

/// Sunshine 意外退出时，是否像是指定的（记住的）编码器造成的。宁可少怀疑，不可错怀疑：
/// - 还没开始监听就退出：是。Sunshine 先检测编码器、之后才监听，编码器或驱动有问题时多半死在这里；
/// - 这次运行里第一个串流会话开始后 [`ENCODER_SUSPECT_WINDOW`] 内退出：是。每个进程的第一个会话会再检测一遍编码器
///   并开始真正编码，编码器有问题时会死在这里；
/// - 其它情况（已经正常提供过画面，或者一直空闲着）：不是。例如串流了几个小时后电脑断网、睡眠导致的退出，
///   与编码器无关（2026-12-03 的真实日志：用 nvenc 正常跑了三个半小时后退出码 1，被误判过一次）。
///
/// `first_session_age` 是这次运行里第一个会话开始到现在的时长，没有会话时为 `None`。
pub fn exit_suspects_encoder(listening: bool, first_session_age: Option<Duration>) -> bool {
    !listening || first_session_age.is_some_and(|a| a < ENCODER_SUSPECT_WINDOW)
}

/// 这一行 Sunshine 日志是否表示开始了一个串流会话（收到启动请求、会话开始、客户端连上）。
fn is_session_start(line: &str) -> bool {
    line.contains("Executing [")
        || line.contains("New streaming session started")
        || line.contains("CLIENT CONNECTED")
}

/// 画面服务的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SunshineStatus {
    /// 进程已启动，还没开始监听端口（启动时会先检测编码器，Windows 上可能要半分钟）。
    Starting,
    /// 正在运行；`warning` 是日志里识别到的、不致命的问题。
    Running {
        warning: Option<String>,
    },
    /// 意外退出，正在重启（第 `attempt` 次）。
    Restarting {
        attempt: u32,
        reason: String,
    },
    /// 放弃了，附带原因。
    Failed(String),
    Stopped,
}

/// 看管策略。
#[derive(Debug, Clone)]
pub struct SupervisorOptions {
    /// 每次重启前等待的时间；次数用完就放弃。
    pub backoff: Vec<Duration>,
    /// 连续运行超过这么久，重启计数清零。
    pub stable_after: Duration,
    /// 检查日志的间隔。
    pub poll: Duration,
}

impl Default for SupervisorOptions {
    fn default() -> Self {
        Self {
            backoff: vec![
                Duration::from_secs(2),
                Duration::from_secs(5),
                Duration::from_secs(10),
            ],
            stable_after: Duration::from_secs(120),
            poll: Duration::from_millis(100),
        }
    }
}

enum SupCmd {
    Pin(String, oneshot::Sender<Result<(), String>>),
    Stop(oneshot::Sender<()>),
    Restart(oneshot::Sender<()>),
}

/// 空闲（放弃了或启动不了）时收到的指令。
enum Idle {
    Stop,
    Restart(oneshot::Sender<()>),
}

/// 控制正在运行的 Sunshine。可以克隆。
#[derive(Clone)]
pub struct SupervisorHandle {
    tx: mpsc::UnboundedSender<SupCmd>,
    status: watch::Receiver<SunshineStatus>,
    encoder_suspect: Arc<AtomicBool>,
    permanent: Arc<AtomicBool>,
}

impl SupervisorHandle {
    /// 把 Moonlight 配对 PIN 交给 Sunshine（写进它的标准输入）。
    pub async fn submit_pin(&self, pin: &str) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(SupCmd::Pin(pin.to_string(), tx))
            .map_err(|_| "画面服务没有在运行".to_string())?;
        rx.await.map_err(|_| "画面服务没有在运行".to_string())?
    }

    /// 按（调用方刚改好的）配置文件重新启动 Sunshine：正常结束正在运行的进程（已经放弃、正在等待重启时也行），
    /// 重启计数清零，马上重新启动。返回时旧进程已经结束、新进程已经启动（状态已是 `Starting`，
    /// 启动失败时是 `Failed`）；之后看 [`Self::status`] 等它变成 `Running`（或 `Restarting`、`Failed`）。
    pub async fn restart(&self) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(SupCmd::Restart(tx))
            .map_err(|_| "画面服务的看管任务已经结束".to_string())?;
        rx.await
            .map_err(|_| "画面服务的看管任务已经结束".to_string())
    }

    /// 停止 Sunshine 并等它退出。
    pub async fn stop(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(SupCmd::Stop(tx)).is_ok() {
            let _ = rx.await;
        }
    }

    pub fn status(&self) -> watch::Receiver<SunshineStatus> {
        self.status.clone()
    }

    /// 最近一次意外退出（状态变为 `Restarting` 或 `Failed` 的那次）是否像是编码器造成的，
    /// 见 [`exit_suspects_encoder`]。启动失败、权限问题等与编码器无关的失败为 `false`。
    pub fn last_exit_suspects_encoder(&self) -> bool {
        self.encoder_suspect.load(Ordering::SeqCst)
    }

    /// 最近一次放弃（状态变为 `Failed`）是不是重试也没用的那种（没有录屏权限、文件夹不可写，
    /// 见 [`SunshineIssue::is_permanent`]）。
    pub fn last_failure_is_permanent(&self) -> bool {
        self.permanent.load(Ordering::SeqCst)
    }
}

/// 启动并看管 Sunshine。
pub fn supervise(
    setup: SunshineSetup,
    spawner: SpawnFn,
    opts: SupervisorOptions,
    on_event: Option<SunEventFn>,
) -> SupervisorHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let (st_tx, st_rx) = watch::channel(SunshineStatus::Starting);
    let suspect = Arc::new(AtomicBool::new(false));
    let permanent = Arc::new(AtomicBool::new(false));
    tokio::spawn(supervisor_task(
        setup,
        spawner,
        opts,
        rx,
        st_tx,
        on_event,
        suspect.clone(),
        permanent.clone(),
    ));
    SupervisorHandle {
        tx,
        status: st_rx,
        encoder_suspect: suspect,
        permanent,
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervisor_task(
    setup: SunshineSetup,
    spawner: SpawnFn,
    opts: SupervisorOptions,
    mut rx: mpsc::UnboundedReceiver<SupCmd>,
    status: watch::Sender<SunshineStatus>,
    on_event: Option<SunEventFn>,
    suspect: Arc<AtomicBool>,
    permanent: Arc<AtomicBool>,
) {
    let emit = |e: SunEvent| {
        if let Some(f) = &on_event {
            f(e);
        }
    };
    let mark = |key: &'static str, label: &str| {
        emit(SunEvent::Mark {
            key,
            label: label.to_string(),
        })
    };
    let mut attempts: u32 = 0;
    // 有意重启时，等新进程启动后（状态已变为 Starting）才回复，调用方之后看到的 Running 一定是新进程的。
    let mut restart_reply: Option<oneshot::Sender<()>> = None;
    'run: loop {
        permanent.store(false, Ordering::SeqCst);
        // 这一次运行用新的日志文件；上一次的改名保留（最多 5 份），自检会把它们收集起来。
        rotate_log(&setup.log);
        mark("sunshine_spawn", "启动 Sunshine 进程");
        let mut child = match spawner(&setup.spec()) {
            Ok(c) => c,
            Err(e) => {
                suspect.store(false, Ordering::SeqCst);
                let _ = status.send(SunshineStatus::Failed(format!(
                    "无法启动画面服务（Sunshine）：{e}"
                )));
                if let Some(t) = restart_reply.take() {
                    let _ = t.send(());
                }
                match idle_until_stop(&mut rx).await {
                    Idle::Stop => return,
                    Idle::Restart(tx) => {
                        attempts = 0;
                        restart_reply = Some(tx);
                        continue 'run;
                    }
                }
            }
        };
        if let Some(pid) = child.pid() {
            let _ = std::fs::write(&setup.pid_file, pid.to_string());
        }
        let started = Instant::now();
        let mut tail = LogTail::new(&setup.log);
        let mut issue: Option<SunshineIssue> = None;
        let mut warning: Option<String> = None;
        let mut listening = false;
        // 这次运行里第一个串流会话开始的时间。
        let mut first_session: Option<Instant> = None;
        let mut first_line = true;
        let _ = status.send(SunshineStatus::Starting);
        if let Some(t) = restart_reply.take() {
            let _ = t.send(());
        }
        let mut tick = tokio::time::interval(opts.poll);
        let mut probe = tokio::time::interval(Duration::from_millis(250));
        let listen_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, setup.base_port));
        let exit: ExitInfo = loop {
            tokio::select! {
                e = child.wait() => break e,
                _ = probe.tick(), if !listening => {
                    // 端口能连上才算准备好：Sunshine 先检测编码器，之后才开始监听。
                    let ok = matches!(
                        tokio::time::timeout(
                            Duration::from_millis(250),
                            tokio::net::TcpStream::connect(listen_addr)
                        )
                        .await,
                        Ok(Ok(_))
                    );
                    if ok {
                        listening = true;
                        mark("sunshine_listening", "Sunshine 开始监听端口");
                        let _ = status.send(SunshineStatus::Running { warning: warning.clone() });
                    }
                }
                _ = tick.tick() => {
                    for line in tail.poll() {
                        if first_line {
                            first_line = false;
                            mark("sunshine_first_log", "Sunshine 写出第一行日志");
                        }
                        for e in progress_events(&line) {
                            emit(e);
                        }
                        if first_session.is_none() && is_session_start(&line) {
                            first_session = Some(Instant::now());
                        }
                        if let Some(i) = classify_line(&line) {
                            tracing::warn!("Sunshine：{line}");
                            if i.is_permanent() {
                                child.stop(Duration::from_secs(5)).await;
                                let _ = std::fs::remove_file(&setup.pid_file);
                                suspect.store(false, Ordering::SeqCst);
                                permanent.store(true, Ordering::SeqCst);
                                let _ = status.send(SunshineStatus::Failed(i.message()));
                                match idle_until_stop(&mut rx).await {
                                    Idle::Stop => return,
                                    Idle::Restart(tx) => {
                                        attempts = 0;
                                        restart_reply = Some(tx);
                                        continue 'run;
                                    }
                                }
                            }
                            if i == SunshineIssue::NoDisplayOrEncoder {
                                warning = Some(i.message());
                                if listening {
                                    let _ = status.send(SunshineStatus::Running { warning: warning.clone() });
                                }
                            }
                            issue = Some(i);
                        }
                    }
                }
                c = rx.recv() => match c {
                    Some(SupCmd::Pin(pin, tx)) => {
                        let r = child.write_line(&pin).await.map_err(|e| format!("无法把 PIN 交给画面服务：{e}"));
                        let _ = tx.send(r);
                    }
                    Some(SupCmd::Stop(tx)) => {
                        stop_child(&mut child, &setup).await;
                        let _ = status.send(SunshineStatus::Stopped);
                        let _ = tx.send(());
                        return;
                    }
                    Some(SupCmd::Restart(tx)) => {
                        // 有意的重启（例如换键位方案）：正常结束，不算意外退出，计数清零。
                        tracing::info!("按要求重新启动 Sunshine");
                        stop_child(&mut child, &setup).await;
                        attempts = 0;
                        suspect.store(false, Ordering::SeqCst);
                        restart_reply = Some(tx);
                        continue 'run;
                    }
                    None => {
                        stop_child(&mut child, &setup).await;
                        return;
                    }
                },
            }
        };
        // 意外退出：把日志剩下的部分读完再判断原因。
        for line in tail.poll() {
            if first_session.is_none() && is_session_start(&line) {
                first_session = Some(Instant::now());
            }
            if let Some(i) = classify_line(&line) {
                issue = Some(i);
            }
        }
        let _ = std::fs::remove_file(&setup.pid_file);
        let session_age = first_session.map(|t| t.elapsed());
        let blame = exit_suspects_encoder(listening, session_age);
        tracing::warn!(
            "Sunshine 意外退出：{}（{:?}；这次运行了 {:.0} 秒，{}，{}）",
            exit.text,
            issue,
            started.elapsed().as_secs_f64(),
            if listening {
                "已开始监听"
            } else {
                "还没开始监听"
            },
            match session_age {
                Some(a) => format!("第一个串流会话开始于 {:.0} 秒前", a.as_secs_f64()),
                None => "没有串流会话".into(),
            }
        );
        if let Some(i) = issue.as_ref().filter(|i| i.is_permanent()) {
            suspect.store(false, Ordering::SeqCst);
            permanent.store(true, Ordering::SeqCst);
            let _ = status.send(SunshineStatus::Failed(i.message()));
            match idle_until_stop(&mut rx).await {
                Idle::Stop => return,
                Idle::Restart(tx) => {
                    attempts = 0;
                    restart_reply = Some(tx);
                    continue 'run;
                }
            }
        }
        if started.elapsed() >= opts.stable_after {
            attempts = 0;
        }
        suspect.store(blame, Ordering::SeqCst);
        let Some(wait) = opts.backoff.get(attempts as usize).copied() else {
            let msg = match &issue {
                Some(i) => format!("画面服务（Sunshine）反复退出，已停止尝试。{}", i.message()),
                None => format!(
                    "画面服务（Sunshine）反复意外退出（最后一次：{}），已停止尝试。可以点“重试”；仍然不行的话，请点主界面左下角的“导出日志”，把导出的文件发给开发者。",
                    exit.text
                ),
            };
            let _ = status.send(SunshineStatus::Failed(msg));
            match idle_until_stop(&mut rx).await {
                Idle::Stop => return,
                Idle::Restart(tx) => {
                    attempts = 0;
                    restart_reply = Some(tx);
                    continue 'run;
                }
            }
        };
        attempts += 1;
        let _ = status.send(SunshineStatus::Restarting {
            attempt: attempts,
            reason: issue.map_or(exit.text, |i| i.message()),
        });
        let sleep = tokio::time::sleep(wait);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                c = rx.recv() => match c {
                    Some(SupCmd::Pin(_, tx)) => {
                        let _ = tx.send(Err("画面服务正在重启，请稍后再试".into()));
                    }
                    Some(SupCmd::Stop(tx)) => {
                        let _ = status.send(SunshineStatus::Stopped);
                        let _ = tx.send(());
                        return;
                    }
                    Some(SupCmd::Restart(tx)) => {
                        attempts = 0;
                        restart_reply = Some(tx);
                        break;
                    }
                    None => return,
                },
            }
        }
    }
}

/// 把上一次运行的日志改名保留，只留最近 5 份。
fn rotate_log(log: &Path) {
    if log.exists() {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let _ = std::fs::rename(log, log.with_file_name(format!("sunshine-{ms}.log")));
    }
    let Some(dir) = log.parent() else { return };
    let mut old: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().map(|n| n.to_string_lossy()).is_some_and(|n| {
                        n.starts_with("sunshine-")
                            && n.ends_with(".log")
                            && n != "sunshine-console.log"
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    old.sort();
    while old.len() > 5 {
        let _ = std::fs::remove_file(old.remove(0));
    }
}

async fn stop_child(child: &mut Spawned, setup: &SunshineSetup) {
    // Unix 上发 SIGTERM，Sunshine 会恢复显示设置后退出；Windows 上目前是强制结束（见 `docs/技术说明.md`）。
    child.stop(Duration::from_secs(8)).await;
    let _ = std::fs::remove_file(&setup.pid_file);
}

async fn idle_until_stop(rx: &mut mpsc::UnboundedReceiver<SupCmd>) -> Idle {
    while let Some(c) = rx.recv().await {
        match c {
            SupCmd::Pin(_, tx) => {
                let _ = tx.send(Err("画面服务没有在运行".into()));
            }
            SupCmd::Stop(tx) => {
                let _ = tx.send(());
                return Idle::Stop;
            }
            SupCmd::Restart(tx) => return Idle::Restart(tx),
        }
    }
    Idle::Stop
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify() {
        assert_eq!(
            classify_line("[2026-12-02 16:18:17.075]: Error: No screen capture permission!"),
            Some(SunshineIssue::NoScreenPermission)
        );
        assert_eq!(
            classify_line("[x]: Fatal: Unable to find display or encoder during startup."),
            Some(SunshineIssue::NoDisplayOrEncoder)
        );
        assert_eq!(
            classify_line("[x]: Fatal: Something broke"),
            Some(SunshineIssue::Fatal("Something broke".into()))
        );
        assert_eq!(classify_line("[x]: Info: CLIENT CONNECTED"), None);
    }

    #[test]
    fn progress_lines() {
        assert_eq!(
            progress_events(
                "[2026-12-02 16:18:57.725]: Info: Found H.264 encoder: h264_nvenc [nvenc]"
            ),
            vec![
                SunEvent::Mark {
                    key: "encoder_found",
                    label: "Sunshine 选定编码器 nvenc".into()
                },
                SunEvent::EncoderChosen("nvenc".into())
            ]
        );
        assert_eq!(
            progress_events("[x]: Error: Couldn't find any working encoder matching [quicksync]")
                [1],
            SunEvent::EncoderRejected("quicksync".into())
        );
        let k = |l: &str| match progress_events(l).first() {
            Some(SunEvent::Mark { key, .. }) => *key,
            _ => "",
        };
        assert_eq!(k("[x]: Info: Trying encoder [quicksync]"), "encoder_try");
        assert_eq!(k("[x]: Info: Encoder [nvenc] failed"), "encoder_fail");
        assert_eq!(
            k("[x]: Info: Encoder reenumeration is required"),
            "sunshine_reprobe"
        );
        assert_eq!(k("[x]: Info: Executing [Desktop]"), "sunshine_launch");
        assert_eq!(
            k("[x]: Info: New streaming session started [active sessions: 1]"),
            "sunshine_session"
        );
        assert_eq!(
            k("[x]: Info: CLIENT CONNECTED"),
            "sunshine_client_connected"
        );
        assert_eq!(k("[x]: Info: something else"), "");
    }

    /// 应用列表：没有、空的、坏的、缺 “Desktop” 的都重新生成；好的（包括用户加过别的应用的）不动。
    #[tokio::test]
    async fn damaged_apps_file_is_rewritten() {
        let dir = std::env::temp_dir().join(format!("vv-apps-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        // 已有凭据文件时不会去运行程序。
        std::fs::write(dir.join("sunshine_credentials.json"), "{}").unwrap();
        let apps = dir.join("apps.json");
        let prep = || prepare(&dir, Path::new("/nonexistent/sunshine"), 47989, "x", &[]);
        for bad in [
            None,
            Some(&b""[..]),
            Some(b"{\"env\":{},\"apps\":["),
            Some(b"[]"),
            Some(b"{\"apps\":[{\"name\":\"Steam\"}]}"),
            Some(b"\xff\xfe"),
        ] {
            match bad {
                Some(b) => std::fs::write(&apps, b).unwrap(),
                None => assert!(!apps.exists()),
            }
            prep().await.unwrap();
            assert!(apps_file_ok(&apps), "{bad:?}");
        }
        let custom = br#"{"env":{},"apps":[{"name":"Steam"},{"name":"Desktop"}]}"#;
        std::fs::write(&apps, custom).unwrap();
        prep().await.unwrap();
        assert_eq!(std::fs::read(&apps).unwrap(), custom, "好的不动");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encoder_suspicion() {
        let s = Duration::from_secs;
        // 还没开始监听就退出：怀疑编码器。
        assert!(exit_suspects_encoder(false, None));
        // 第一个会话刚开始就退出：怀疑编码器。
        assert!(exit_suspects_encoder(true, Some(s(3))));
        // 正常跑了三个半小时后退出（断网、睡眠）：不怀疑。
        assert!(!exit_suspects_encoder(true, Some(s(3 * 3600 + 1800))));
        // 一直空闲着（没有会话）时退出：不怀疑。
        assert!(!exit_suspects_encoder(true, None));
        assert!(!exit_suspects_encoder(true, Some(ENCODER_SUSPECT_WINDOW)));
        assert!(is_session_start("[x]: Info: CLIENT CONNECTED"));
        assert!(is_session_start("[x]: Info: Executing [Desktop]"));
        assert!(!is_session_start("[x]: Info: CLIENT DISCONNECTED"));
    }

    #[test]
    fn log_tail_reads_new_lines_and_handles_truncation() {
        let dir = std::env::temp_dir().join(format!("vv-tail-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.log");
        let mut t = LogTail::new(&f);
        assert!(t.poll().is_empty());
        std::fs::write(&f, "one\ntw").unwrap();
        assert_eq!(t.poll(), vec!["one"]);
        std::fs::write(&f, "one\ntwo\nthree\n").unwrap();
        assert_eq!(t.poll(), vec!["two", "three"]);
        std::fs::write(&f, "new\n").unwrap();
        assert_eq!(t.poll(), vec!["new"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
