//! 自检：`vvremote --headless selftest`。
//!
//! 在一台电脑、一个进程里把两个角色都跑一遍：启动自带的会合服务器（vv-server 子进程，只监听 127.0.0.1），
//! 打开“允许控制本机”（Sunshine），再用本机自己的设备码和配对码连接本机，自动完成 Moonlight 配对并串流，
//! 然后免码、强制经中转再连一次（自检的服务器把中转限速为 [`RELAY_CAP_MBPS`]，另加瞬时限速 [`RELAY_BURST_MBPS`]，
//! 检查自动码率真的按测速结果降了下来、平滑发送之后画面不因成批突发而丢帧），
//! 最后关闭并确认没有遗留的子进程。
//! 每一步打印“通过 / 失败”，全部内容写进报告文件，方便不懂技术的用户把报告发回来。
//!
//! 报告里设备码、配对码和访问密钥都会被遮盖。

use std::fmt::Write as _;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use vv_agent::PathMode;

use crate::core::child::{self, ProcessSpec, Spawned};
use crate::core::settings::{Settings, SettingsStore};
use crate::core::state::HostPhase;
use crate::core::{Core, CoreConfig, CoreEvent, Mark, MarkRole, Milestone};
use crate::platform;

/// 自检用的会合服务器给中转限速（Mbps，每个方向）。直连不经过中转，不受影响；
/// 第 7、8 项经中转连接时，自动码率应按测速结果降到这个限速以下。
pub const RELAY_CAP_MBPS: f64 = 4.0;
/// 自检的中转另加的测试用瞬时限速（Mbps，突发额度约 10 毫秒的量，见 vv-server 的 `--relay-test-burst-mbps`）。
/// 模拟“成批突发就丢包”的线路：Sunshine 一次涌出的关键帧超过约 15 KB 的部分会被丢，
/// 平滑发送（按码率的 1.5 倍，约 4 Mbps）之后不受影响。
pub const RELAY_BURST_MBPS: f64 = 12.0;
/// Sunshine 在名义码率之外加的纠错数据和开销（与 `core::quality` 的说明一致）。
const WIRE_FACTOR: f64 = 1.2;

/// 修改核心配置的回调（测试用）。
pub type Customize = Box<dyn Fn(&mut CoreConfig) + Send>;

/// 自检的选项。
pub struct SelftestOptions {
    /// 用户真正的数据目录（报告默认放在它的 `selftest/` 下；也用来检查是否有 vvremote 正在运行）。
    pub real_data_dir: PathBuf,
    /// 这次自检用的全新数据目录（默认 `<真正的数据目录>/selftest/run-<时间>`）。
    pub run_dir: PathBuf,
    /// 第一次连接串流多少秒。
    pub stream_seconds: u64,
    /// 经中转的第二次连接串流多少秒。
    pub relay_seconds: u64,
    /// 报告文件；`None` 表示 `<真正的数据目录>/selftest/report-<时间>.txt`。
    pub report: Option<PathBuf>,
    /// vv-server 程序；`None` 表示默认位置。
    pub server_bin: Option<PathBuf>,
    /// 结束后保留这次的数据目录（失败时总是保留）。
    pub keep_data: bool,
    /// 检查真正的数据目录是否被正在运行的 vvremote 占用（测试里关掉）。
    pub check_running_instance: bool,
    /// Sunshine / Moonlight 是真的程序（默认）。测试里用假程序时关掉：不等 Sunshine 的端口，也不要求真的有画面数据。
    pub real_programs: bool,
    /// 本程序自己的日志文件（失败时附在报告里）。
    pub log_file: Option<PathBuf>,
    /// 测试用：修改核心配置（假的 Sunshine / Moonlight 等）。
    pub customize: Option<Customize>,
}

impl SelftestOptions {
    /// 默认选项（`stamp` 用于目录和报告文件名）。
    pub fn new(real_data_dir: PathBuf, stamp: &str) -> Self {
        Self {
            run_dir: real_data_dir.join("selftest").join(format!("run-{stamp}")),
            real_data_dir,
            stream_seconds: 15,
            relay_seconds: 5,
            report: None,
            server_bin: None,
            keep_data: false,
            check_running_instance: true,
            real_programs: true,
            log_file: None,
            customize: None,
        }
    }
}

/// 自检结果。
#[derive(Debug, Clone)]
pub struct SelftestResult {
    pub passed: bool,
    pub report_path: PathBuf,
    /// 打印过的全部内容（已遮盖）。
    pub lines: Vec<String>,
    /// 每一步的结果（标题, 是否通过）。
    pub steps: Vec<(String, bool)>,
}

/// 当前时间，形如 `20261202-171530`（UTC）。
pub fn timestamp() -> String {
    let secs = crate::core::settings::now_unix();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // 公历换算（Howard Hinnant 的 civil_from_days）。
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// 打印与记录。
struct Out {
    t0: Instant,
    lines: Vec<String>,
    secrets: Vec<String>,
    steps: Vec<(String, bool)>,
    step_no: u32,
    /// 最近一次打印的时间（长时间没有输出时打印“仍在进行”）。
    last_print: Instant,
    /// 每一项预计要多少秒（用来估计还要多久）。
    plan: Vec<u64>,
}

impl Out {
    fn mask(&self, s: &str) -> String {
        let mut s = s.to_string();
        for sec in &self.secrets {
            if !sec.is_empty() {
                s = s.replace(sec, &"*".repeat(sec.chars().count().min(12)));
            }
        }
        s
    }

    fn add_secret(&mut self, s: &str) {
        if s.len() >= 4 && !self.secrets.iter().any(|x| x == s) {
            self.secrets.push(s.to_string());
            // 长的先替换，免得短的把长的拆开。
            self.secrets.sort_by_key(|x| std::cmp::Reverse(x.len()));
        }
    }

    fn add_code_secrets(&mut self, device: &str, pairing: &str) {
        self.add_secret(device);
        self.add_secret(&vv_proto::format_code(device));
        self.add_secret(pairing);
        if pairing.len() == 6 {
            self.add_secret(&format!("{} {}", &pairing[..3], &pairing[3..]));
        }
    }

    fn raw(&mut self, s: &str) {
        let s = self.mask(s);
        println!("{s}");
        self.lines.push(s);
        self.last_print = Instant::now();
    }

    /// 核心的进度（缩进，带时间）。
    fn progress(&mut self, s: &str) {
        let t = self.t0.elapsed().as_secs_f64();
        for (i, l) in s.lines().enumerate() {
            if i == 0 {
                self.raw(&format!("      [{t:6.1}s] {l}"));
            } else {
                self.raw(&format!("                {l}"));
            }
        }
    }

    fn info(&mut self, s: &str) {
        self.raw(&format!("      · {s}"));
    }

    fn begin(&mut self, title: &str) -> u32 {
        self.step_no += 1;
        let n = self.step_no as usize;
        let left: u64 = self.plan.iter().skip(n - 1).sum();
        self.raw(&format!(
            "[{n}] {title}……（第 {n}/{} 项，已用 {} 秒，预计还要约 {} 秒）",
            self.plan.len(),
            self.t0.elapsed().as_secs(),
            left
        ));
        self.step_no
    }

    fn pass(&mut self, n: u32, title: &str, detail: &str) {
        let tail = if detail.is_empty() {
            String::new()
        } else {
            format!("（{detail}）")
        };
        self.raw(&format!("[{n}] {title}：通过{tail}"));
        self.steps.push((title.to_string(), true));
    }

    fn fail(&mut self, n: u32, title: &str, reason: &str) {
        self.raw(&format!("[{n}] {title}：失败——{reason}"));
        self.steps.push((title.to_string(), false));
    }

    fn skip(&mut self, title: &str, why: &str) {
        self.step_no += 1;
        let n = self.step_no;
        self.raw(&format!("[{n}] {title}：失败——跳过（{why}）"));
        self.steps.push((title.to_string(), false));
    }
}

fn has_non_ascii(p: &Path) -> bool {
    !p.to_string_lossy().is_ascii()
}

fn dir_writable(dir: &Path) -> bool {
    let f = dir.join(format!(".vv-write-test-{:x}", rand::random::<u32>()));
    let ok = std::fs::write(&f, b"ok").is_ok();
    let _ = std::fs::remove_file(&f);
    ok
}

fn file_desc(p: &Path) -> String {
    match std::fs::metadata(p) {
        Ok(m) => format!("{}（{:.1} MB）", p.display(), m.len() as f64 / 1_048_576.0),
        Err(e) => format!("{}（读不到：{e}）", p.display()),
    }
}

/// 找一个 TCP 和 UDP 都空着的端口，以及紧跟其后的 `relay` 个空着的 UDP 端口（中转用）。
fn free_ports(relay: u16) -> Option<(u16, u16)> {
    for _ in 0..200 {
        let p = rand::random_range(30000u16..44000);
        let ok = TcpListener::bind((Ipv4Addr::LOCALHOST, p)).is_ok()
            && UdpSocket::bind((Ipv4Addr::LOCALHOST, p)).is_ok()
            && (1..=relay).all(|i| UdpSocket::bind((Ipv4Addr::LOCALHOST, p + i)).is_ok());
        if ok {
            return Some((p, p + 1));
        }
    }
    None
}

/// 等待中的核心事件处理：把进度打印出来，收集关键节点。
struct Watch {
    rx: mpsc::UnboundedReceiver<CoreEvent>,
    milestones: Vec<Milestone>,
    marks: Vec<crate::core::Mark>,
    ended: Option<Result<(), String>>,
    need_code: bool,
}

impl Watch {
    fn handle(&mut self, out: &mut Out, core: &Core, e: CoreEvent) {
        // 进度里可能出现设备码、配对码：先从状态里取出来加入遮盖名单。
        let st = core.state();
        if let (Some(d), Some(p)) = (&st.host.device_code, &st.host.pairing_code) {
            out.add_code_secrets(d, p);
        }
        match e {
            CoreEvent::Progress(l) => out.progress(&l),
            CoreEvent::NeedPairingCode(_) => self.need_code = true,
            CoreEvent::SessionEnded(r) => self.ended = Some(r),
            CoreEvent::Milestone(m) => self.milestones.push(m),
            CoreEvent::Mark(m) => self.marks.push(m),
        }
    }

    /// 处理事件直到 `done` 返回 `Some`，或超时（返回 `None`）。
    async fn until<T>(
        &mut self,
        out: &mut Out,
        core: &Core,
        timeout: Duration,
        mut done: impl FnMut(&Self, &Core) -> Option<T>,
    ) -> Option<T> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(v) = done(self, core) {
                return Some(v);
            }
            tokio::select! {
                e = self.rx.recv() => match e {
                    Some(e) => self.handle(out, core, e),
                    None => return None,
                },
                _ = tokio::time::sleep_until(deadline) => return None,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    if out.last_print.elapsed() >= Duration::from_secs(10) {
                        let t = out.t0.elapsed().as_secs();
                        out.raw(&format!("      ……仍在进行，请稍候（已用 {t} 秒）"));
                    }
                }
            }
        }
    }

    fn take_milestones(&mut self) -> Vec<Milestone> {
        std::mem::take(&mut self.milestones)
    }
}

/// 从 Moonlight 的统计里取出一个数字，例如 "Incoming frame rate from network: 60.01 FPS"。
fn stat_number(stats: &str, key: &str) -> Option<f64> {
    let line = stats.lines().find(|l| l.contains(key))?;
    let after = line.split_once(':')?.1.trim();
    let num: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse().ok()
}

/// 解析后的串流统计。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamNumbers {
    pub fps: f64,
    pub network_drop_pct: f64,
    pub latency_ms: f64,
}

pub fn parse_stream_numbers(stats: &str) -> Option<StreamNumbers> {
    Some(StreamNumbers {
        fps: stat_number(stats, "Incoming frame rate from network")?,
        network_drop_pct: stat_number(stats, "Frames dropped by your network connection")?,
        latency_ms: stat_number(stats, "Average network latency")?,
    })
}

/// 一次测速和据此选的画质。
#[derive(Debug, Clone)]
struct ProbeSeen {
    summary: String,
    estimate_kbps: Option<u32>,
    clean_kbps: Option<u32>,
    chosen: String,
    chosen_kbps: u32,
    notice: Option<String>,
}

/// 一次串流会话的结果。
struct SessionOutcome {
    probe: Option<ProbeSeen>,
    /// 串流期间画面方向最大的丢失比例（统计里的送达率算出的）。
    max_loss: Option<f64>,
    lowered: usize,
    /// 开始串流后过了多久才有画面数据（秒）；`None` 表示一直没有。
    video_after: Option<f64>,
    tunnel: Option<(String, Option<String>, Option<f64>)>,
    paired: Option<bool>,
    started: bool,
    path_labels: Vec<Option<String>>,
    max_bitrate: f64,
    stats: Option<String>,
    ended: Option<Result<(), String>>,
    need_code: bool,
}

/// 连接、配对、串流 `seconds` 秒再断开。分步骤报告的部分由调用方完成。
#[allow(clippy::too_many_arguments)]
async fn run_session(
    real_programs: bool,
    out: &mut Out,
    w: &mut Watch,
    core: &Core,
    code: &str,
    pairing: Option<String>,
    seconds: u64,
    mut on_tunnel: impl FnMut(&mut Out, &SessionOutcome),
    mut on_paired: impl FnMut(&mut Out, &SessionOutcome),
) -> SessionOutcome {
    w.ended = None;
    w.need_code = false;
    w.milestones.clear();
    let mut o = SessionOutcome {
        probe: None,
        max_loss: None,
        lowered: 0,
        video_after: None,
        tunnel: None,
        paired: None,
        started: false,
        path_labels: Vec::new(),
        max_bitrate: 0.0,
        stats: None,
        ended: None,
        need_code: false,
    };
    core.connect(code, pairing);
    // 隧道。
    let _ = w
        .until(out, core, Duration::from_secs(60), |w, _| {
            (w.ended.is_some()
                || w.need_code
                || w.milestones
                    .iter()
                    .any(|m| matches!(m, Milestone::TunnelUp { .. })))
            .then_some(())
        })
        .await;
    absorb(&mut o, w);
    on_tunnel(out, &o);
    if o.tunnel.is_none() || o.need_code {
        if o.need_code {
            core.disconnect();
        }
        finish(out, w, core, &mut o).await;
        return o;
    }
    // Moonlight 配对。
    let _ = w
        .until(out, core, Duration::from_secs(120), |w, _| {
            (w.ended.is_some()
                || w.milestones
                    .iter()
                    .any(|m| matches!(m, Milestone::MoonlightPaired { .. })))
            .then_some(())
        })
        .await;
    absorb(&mut o, w);
    on_paired(out, &o);
    if o.paired.is_none() {
        finish(out, w, core, &mut o).await;
        return o;
    }
    // 串流。
    let _ = w
        .until(out, core, Duration::from_secs(60), |w, _| {
            (w.ended.is_some()
                || w.milestones
                    .iter()
                    .any(|m| matches!(m, Milestone::StreamStarted)))
            .then_some(())
        })
        .await;
    absorb(&mut o, w);
    if o.started && real_programs {
        // 从隧道里出现第一个数据报（画面数据）开始计时：Moonlight 启动、Sunshine 准备编码器要几秒。
        let spawn = w
            .marks
            .iter()
            .rev()
            .find(|m| m.key == "ml_spawn")
            .map_or_else(Instant::now, |m| m.at);
        let got = w
            .until(out, core, Duration::from_secs(VIDEO_WAIT_SECS), |w, _| {
                if w.ended.is_some() {
                    return Some(None);
                }
                w.marks
                    .iter()
                    .find(|m| m.key == "first_dgram" && m.at >= spawn)
                    .map(|m| Some(m.at.duration_since(spawn).as_secs_f64()))
            })
            .await
            .flatten();
        absorb(&mut o, w);
        match got {
            Some(t) => {
                o.video_after = Some(t);
                out.progress(&format!(
                    "启动 Moonlight 后 {t:.1} 秒隧道里有了画面数据，再串流 {seconds} 秒"
                ));
            }
            None if o.ended.is_none() => {
                out.progress(&format!("{VIDEO_WAIT_SECS} 秒内隧道里没有画面数据"))
            }
            None => {}
        }
    }
    if o.started && (!real_programs || o.video_after.is_some()) {
        let stop_at = tokio::time::Instant::now() + Duration::from_secs(seconds);
        let _ = w
            .until(out, core, Duration::from_secs(seconds + 1), |w, _| {
                (w.ended.is_some() || tokio::time::Instant::now() >= stop_at).then_some(())
            })
            .await;
        absorb(&mut o, w);
        if o.ended.is_none() {
            out.progress(&format!("已串流 {seconds} 秒，断开"));
        }
    }
    finish(out, w, core, &mut o).await;
    o
}

fn absorb(o: &mut SessionOutcome, w: &mut Watch) {
    for m in w.take_milestones() {
        match m {
            Milestone::TunnelUp {
                local_addr,
                path_label,
                rtt_ms,
                ..
            } => {
                o.path_labels.push(path_label.clone());
                o.tunnel = Some((local_addr, path_label, rtt_ms));
            }
            Milestone::MoonlightPaired { already } => o.paired = Some(already),
            Milestone::StreamStarted => o.started = true,
            Milestone::Stats {
                path_label,
                bitrate_mbps,
                loss,
            } => {
                o.path_labels.push(path_label);
                o.max_bitrate = o.max_bitrate.max(bitrate_mbps);
                if let Some(l) = loss {
                    o.max_loss = Some(o.max_loss.unwrap_or(0.0).max(l));
                }
            }
            Milestone::Probe {
                summary,
                estimate_kbps,
                clean_kbps,
                chosen,
                chosen_kbps,
                notice,
                ..
            } => {
                if o.probe.is_none() {
                    o.probe = Some(ProbeSeen {
                        summary,
                        estimate_kbps,
                        clean_kbps,
                        chosen,
                        chosen_kbps,
                        notice,
                    });
                }
            }
            Milestone::QualityLowered { .. } => o.lowered += 1,
            Milestone::StreamEnded { stats } => o.stats = stats,
        }
    }
    o.need_code |= w.need_code;
    if o.ended.is_none() {
        o.ended = w.ended.clone();
    }
}

/// 断开并等会话结束（最多 40 秒）。
async fn finish(out: &mut Out, w: &mut Watch, core: &Core, o: &mut SessionOutcome) {
    if w.ended.is_none() {
        core.disconnect();
        let _ = w
            .until(out, core, Duration::from_secs(40), |w, _| {
                w.ended.is_some().then_some(())
            })
            .await;
    }
    // 统计在会话结束前发出，这里再收一次尾巴。
    let _ = w
        .until(out, core, Duration::from_millis(300), |_, _| None::<()>)
        .await;
    absorb(o, w);
    core.dismiss_error();
}

fn describe_numbers(stats: &Option<String>) -> Result<(String, StreamNumbers), String> {
    let Some(s) = stats else {
        return Err("Moonlight 没有输出串流统计（可能出错停住了，或被强制结束）".into());
    };
    let Some(n) = parse_stream_numbers(s) else {
        return Err("看不懂 Moonlight 的串流统计".into());
    };
    Ok((
        format!(
            "收帧 {:.2} 帧/秒，网络丢帧 {:.2}%，平均网络延迟 {:.0} 毫秒",
            n.fps, n.network_drop_pct, n.latency_ms
        ),
        n,
    ))
}

/// 等被控端进入运行或失败。
async fn wait_host(out: &mut Out, w: &mut Watch, core: &Core) -> Result<(), String> {
    let r = w
        .until(out, core, Duration::from_secs(200), |_, c| {
            match c.state().host.phase {
                HostPhase::Running => Some(Ok(())),
                HostPhase::Failed(m) => Some(Err(m)),
                _ => None,
            }
        })
        .await;
    r.unwrap_or_else(|| Err("200 秒内没有启动完成".into()))
}

fn sunshine_pid(run_dir: &Path) -> String {
    std::fs::read_to_string(run_dir.join("sunshine").join("sunshine.pid"))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn count(marks: &[Mark], key: &str) -> usize {
    marks.iter().filter(|m| m.key == key).count()
}

/// 关掉再以指定的路径策略（和是否使用记下的编码器）重新打开被控端。
async fn restart_host(
    out: &mut Out,
    w: &mut Watch,
    c: &Core,
    mode: PathMode,
    use_memory: bool,
) -> Result<(), String> {
    c.stop_host_without_remembering();
    wait_host_off(out, w, c).await;
    c.set_path_mode(mode);
    c.set_use_encoder_memory(use_memory);
    c.start_host_without_remembering();
    wait_host(out, w, c).await
}

fn print_stream_timing(out: &mut Out, marks: &[Mark], n: usize, what: &str) {
    if let Some((start, stop, _)) = stream_summary(marks, n) {
        out.raw(&format!("      [计时] {what}：启动 Moonlight → {start}"));
        out.raw(&format!("      [计时] {what}的断开：{stop}"));
    }
}

/// 自动选择编码器与使用记下的编码器，用时对照。
fn print_comparison(
    out: &mut Out,
    marks: &[Mark],
    hosts: (usize, usize),
    streams: (usize, usize),
    encoder: &str,
) {
    let h0 = host_start_summary(marks, hosts.0)
        .map(|x| x.1)
        .unwrap_or_default();
    let h1 = host_start_summary(marks, hosts.1)
        .map(|x| x.1)
        .unwrap_or_default();
    let s0 = stream_summary(marks, streams.0)
        .map(|x| x.2)
        .unwrap_or_default();
    let s1 = stream_summary(marks, streams.1)
        .map(|x| x.2)
        .unwrap_or_default();
    let tried = |h: &HostTimes| {
        if h.tried.is_empty() {
            "未见".to_string()
        } else {
            h.tried.join("、")
        }
    };
    out.raw("      [对比]                         自动选择编码器        记下的编码器");
    out.raw(&format!(
        "      [对比] 启动 Sunshine 到开始监听    {:<18}    {}",
        secs(h0.listening),
        secs(h1.listening)
    ));
    out.raw(&format!(
        "      [对比] 启动 Moonlight 到有画面     {:<18}    {}",
        secs(s0.first_dgram),
        secs(s1.first_dgram)
    ));
    out.raw(&format!(
        "      [对比] 断开到 Moonlight 退出       {:<18}    {}",
        secs(s0.disconnect),
        secs(s1.disconnect)
    ));
    out.raw(&format!(
        "      [对比] 启动时尝试的编码器          {:<18}    {}",
        tried(&h0),
        tried(&h1)
    ));
    out.raw(&format!(
        "      [对比] 选定的编码器                {:<18}    {}（记下的是 {encoder}）",
        h0.chosen.clone().unwrap_or_else(|| "未见".into()),
        h1.chosen.clone().unwrap_or_else(|| "未见".into())
    ));
}

async fn wait_host_off(out: &mut Out, w: &mut Watch, core: &Core) {
    let _ = w
        .until(out, core, Duration::from_secs(30), |_, c| {
            matches!(c.state().host.phase, HostPhase::Off | HostPhase::Failed(_)).then_some(())
        })
        .await;
}

/// 去掉终端颜色控制符（vv-server 的日志里有）。
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' && it.peek() == Some(&'[') {
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn tail(path: &Path, n: usize) -> Option<String> {
    let text = std::fs::read(path).ok()?;
    let text = strip_ansi(&String::from_utf8_lossy(&text));
    let lines: Vec<&str> = text.lines().collect();
    Some(lines[lines.len().saturating_sub(n)..].join("\n"))
}

/// 最新的若干个 Moonlight 输出文件（以及它改写到的日志）。
fn moonlight_logs(run_dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(run_dir.join("logs"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("moonlight"))
                .map(|e| {
                    (
                        e.metadata()
                            .and_then(|m| m.modified())
                            .unwrap_or(std::time::UNIX_EPOCH),
                        e.path(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    let mut out: Vec<PathBuf> = Vec::new();
    for (_, p) in v.into_iter().rev().take(2) {
        if let Ok(t) = std::fs::read_to_string(&p)
            && let Some(r) = crate::core::moonlight::redirected_log_path(&t)
        {
            out.push(r);
        }
        out.push(p);
    }
    out
}

/// 写报告：Windows 上用带 BOM 的 UTF-8 和 CRLF，记事本才能正确显示中文。
fn write_report(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let body = if cfg!(windows) {
        let mut s = String::from("\u{feff}");
        s.push_str(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
        s
    } else {
        text.to_string()
    };
    std::fs::write(path, body)
}

/// 运行自检。
pub async fn run(mut opts: SelftestOptions, rt: tokio::runtime::Handle) -> SelftestResult {
    let stamp = timestamp();
    let report_path = opts.report.clone().unwrap_or_else(|| {
        opts.real_data_dir
            .join("selftest")
            .join(format!("report-{stamp}.txt"))
    });
    // 每一项预计的秒数（按第一次在 Windows 笔记本上实测的情况估计）。
    let plan = vec![
        3,
        2,
        30,
        5,
        8,
        25 + opts.stream_seconds,
        45 + opts.relay_seconds,
        1,
        40 + opts.relay_seconds,
        5,
    ];
    let total: u64 = plan.iter().sum();
    let mut out = Out {
        t0: Instant::now(),
        lines: Vec::new(),
        secrets: Vec::new(),
        steps: Vec::new(),
        step_no: 0,
        last_print: Instant::now(),
        plan,
    };
    out.raw(&format!(
        "vv远程 自检（vvremote {}，开始于 {stamp} UTC）",
        env!("CARGO_PKG_VERSION")
    ));
    out.raw(&format!(
        "这一项检查在本机同时扮演被控端和主控端：自己连接自己，并打开远程画面。全程约需 {} 分钟，中途没有输出时也请耐心等待。",
        total.div_ceil(60)
    ));
    out.raw("");

    let access_key: String = (0..24)
        .map(|_| char::from(b"abcdefghjkmnpqrstuvwxyz23456789"[rand::random_range(0..31usize)]))
        .collect();
    out.add_secret(&access_key);

    // ---------------------------------------------------------------- 1. 环境
    let title = "检查运行环境";
    let n = out.begin(title);
    let mut env_problems: Vec<String> = Vec::new();
    out.info(&format!("系统：{}", platform::os_description()));
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_dir = platform::exe_dir();
    out.info(&format!("程序：{}", exe.display()));
    out.info(&format!(
        "程序所在文件夹{}可写；路径{}含非英文字符",
        if dir_writable(&exe_dir) { "" } else { "不" },
        if has_non_ascii(&exe_dir) { "" } else { "不" }
    ));
    out.info(&format!(
        "自检数据目录：{}（路径{}含非英文字符）",
        opts.run_dir.display(),
        if has_non_ascii(&opts.run_dir) {
            ""
        } else {
            "不"
        }
    ));
    let mut cfg = CoreConfig::new(opts.run_dir.clone());
    // 自检在所有系统上都用便携模式的 Moonlight（全新的配对身份，并关掉 mDNS）。
    cfg.portable_moonlight = true;
    // 同一台电脑上 Moonlight 会用学到的 127.0.0.1 绕过隧道直接找到 Sunshine；每次串流前让它忘掉。
    cfg.before_stream = Some(std::sync::Arc::new(|dir: Option<&Path>| {
        if let Some(d) = dir {
            platform::forget_moonlight_direct_addresses(d);
        }
    }));
    if let Some(f) = opts.customize.take() {
        f(&mut cfg);
    }
    let sunshine = match &cfg.sunshine_program {
        Some(p) => Ok(p.clone()),
        None => platform::locate_sunshine(""),
    };
    let moonlight = match &cfg.moonlight_program {
        Some(p) => Ok(p.clone()),
        None => platform::locate_moonlight(""),
    };
    match &sunshine {
        Ok(p) => {
            out.info(&format!("画面服务 Sunshine：{}", file_desc(p)));
            if let Err(e) = platform::check_sunshine_folder(p) {
                env_problems.push(e);
            }
        }
        Err(e) => env_problems.push(e.clone()),
    }
    match &moonlight {
        Ok(p) => out.info(&format!("画面客户端 Moonlight：{}", file_desc(p))),
        Err(e) => env_problems.push(e.clone()),
    }
    let gpus = tokio::task::spawn_blocking(platform::gpu_names)
        .await
        .unwrap_or_default();
    out.info(&format!(
        "显卡：{}",
        if gpus.is_empty() {
            "未知".to_string()
        } else {
            gpus.join("；")
        }
    ));
    if opts.check_running_instance
        && let Err(e) = platform::acquire_instance_lock(&opts.real_data_dir)
    {
        env_problems.push(format!(
            "检测到 vv远程 正在运行（{e}）。请先完全退出它（包括在后台运行、最小化到任务栏的），再运行自检"
        ));
    }
    let base_busy = crate::core::sunshine::base_port_in_use(cfg.default_base_port);
    if base_busy {
        out.info(&format!(
            "注意：默认端口 {} 已被其它程序占用（可能另外装了 Sunshine 或其它串流软件），自检会自动改用别的端口",
            cfg.default_base_port
        ));
    }
    let env_ok = env_problems.is_empty();
    if env_ok {
        out.pass(n, title, "");
    } else {
        out.fail(n, title, &env_problems.join("；"));
    }

    // ---------------------------------------------------------------- 2. 服务器
    let mut server: Option<Spawned> = None;
    let mut server_url = String::new();
    if env_ok {
        let title = "启动自检用的会合服务器";
        let n = out.begin(title);
        let bin = opts
            .server_bin
            .clone()
            .unwrap_or_else(platform::default_server_bin);
        match start_server(&bin, &opts.run_dir, &access_key, Some(RELAY_CAP_MBPS)).await {
            Ok((child, url)) => {
                out.pass(
                    n,
                    title,
                    &format!(
                        "{}，只监听本机，中转限速每方向 {RELAY_CAP_MBPS} Mbps、瞬时限速 {RELAY_BURST_MBPS} Mbps",
                        bin.display()
                    ),
                );
                server = Some(child);
                server_url = url;
            }
            Err(e) => out.fail(n, title, &e),
        }
    } else {
        out.skip("启动自检用的会合服务器", "运行环境有问题");
    }

    let core_ok = server.is_some();
    let mut core: Option<Core> = None;
    let mut watch: Option<Watch> = None;
    if core_ok {
        let settings = Settings {
            server: server_url.clone(),
            access_key: access_key.clone(),
            device_name: "vv远程自检".into(),
            setup_done: true,
            ..Default::default()
        };
        if let Err(e) = SettingsStore::new(&opts.run_dir).save(&settings) {
            out.info(&format!("写设置失败：{e}"));
        }
        let c = Core::new(rt.clone(), cfg);
        watch = Some(Watch {
            rx: c.subscribe(),
            milestones: Vec::new(),
            marks: Vec::new(),
            ended: None,
            need_code: false,
        });
        core = Some(c);
    }

    // ---------------------------------------------------------------- 3. 被控端
    let mut codes: Option<(String, String)> = None;
    if let (Some(c), Some(w)) = (&core, &mut watch) {
        let title = "允许控制本机（启动 Sunshine、选端口、取得设备码）";
        let n = out.begin(title);
        // 先自动选择编码器（这一次会被记下来，第 8 项再用记下的对比）。
        c.set_use_encoder_memory(false);
        c.start_host_without_remembering();
        let r = wait_host(&mut out, w, c)
            .await
            .map(|()| sunshine_pid(&opts.run_dir));
        match r {
            Ok(pid) => {
                let st = c.state();
                let d = st.host.device_code.clone().unwrap_or_default();
                let p = st.host.pairing_code.clone().unwrap_or_default();
                out.add_code_secrets(&d, &p);
                out.pass(
                    n,
                    title,
                    &format!(
                        "基准端口 {}，Sunshine 进程号 {}，已开始监听，设备码 {}",
                        st.host.base_port.unwrap_or(0),
                        if pid.is_empty() {
                            "未知"
                        } else {
                            pid.as_str()
                        },
                        out.mask(&d)
                    ),
                );
                codes = Some((d, p));
                if let Some((t, _)) = host_start_summary(&w.marks, 0) {
                    out.raw(&format!("      [计时] 被控端启动（自动选择编码器）：{t}"));
                }
            }
            Err(e) => out.fail(n, title, &e),
        }
        if let Some(s) = crate::platform::broker_placeholder_status() {
            out.raw(&format!("      [说明] 手柄驱动授权检查的占位管道：{s}"));
        }
    } else {
        out.skip(
            "允许控制本机（启动 Sunshine、选端口、取得设备码）",
            "前面的步骤失败",
        );
    }

    // ---------------------------------------------------------------- 4～6. 第一次连接
    let titles = [
        "连接本机（直连）",
        "自动完成 Moonlight 画面配对",
        "串流并读取 Moonlight 的统计",
    ];
    if let (Some(c), Some(w), Some((code, pcode))) = (&core, &mut watch, &codes) {
        out.raw("");
        out.raw("接下来会弹出 Moonlight 窗口，里面显示的是本机自己的屏幕，这是正常的。请不要在里面点击或按键，它会自己关闭。");
        out.raw("");
        let mut n4 = 0;
        let mut n5 = 0;
        let o = run_session(
            opts.real_programs,
            &mut out,
            w,
            c,
            code,
            Some(pcode.clone()),
            opts.stream_seconds,
            |out, o| {
                n4 = out.begin(titles[0]);
                match &o.tunnel {
                    Some((addr, path, rtt)) => {
                        let detail = format!(
                            "本地地址 {addr}，线路 {}，延迟 {}",
                            path.as_deref().unwrap_or("未知"),
                            rtt.map_or("未知".into(), |r| format!("{r:.0} 毫秒"))
                        );
                        if path.as_deref() == Some("直连") {
                            out.pass(n4, titles[0], &detail);
                        } else {
                            out.fail(n4, titles[0], &format!("没有走直连：{detail}"));
                        }
                    }
                    None => out.fail(n4, titles[0], &session_error(o, "60 秒内没有连上")),
                }
            },
            |out, o| {
                n5 = out.begin(titles[1]);
                match o.paired {
                    Some(false) => out.pass(n5, titles[1], "PIN 已自动交给 Sunshine，配对成功"),
                    Some(true) => out.pass(n5, titles[1], "之前已经配对过，这次不需要"),
                    None => out.fail(n5, titles[1], &session_error(o, "120 秒内没有完成")),
                }
            },
        )
        .await;
        if n4 == 0 {
            n4 = out.begin(titles[0]);
            out.fail(n4, titles[0], &session_error(&o, "没有连上"));
        }
        if n5 == 0 {
            out.skip(titles[1], "没有连上");
        }
        let n6 = out.begin(titles[2]);
        if !o.started {
            out.fail(n6, titles[2], &session_error(&o, "Moonlight 没有开始串流"));
        } else if opts.real_programs && o.video_after.is_none() {
            out.fail(
                n6,
                titles[2],
                &session_error(
                    &o,
                    &format!("Moonlight 已启动，但 {VIDEO_WAIT_SECS} 秒内没有收到画面数据"),
                ),
            );
        } else {
            match (describe_numbers(&o.stats), &o.ended) {
                (_, Some(Err(e))) => out.fail(n6, titles[2], &format!("会话出错：{e}")),
                (Ok((d, nums)), _) if nums.fps >= 5.0 => out.pass(
                    n6,
                    titles[2],
                    &format!("{d}，最高画面码率 {:.1} Mbps", o.max_bitrate),
                ),
                (Ok((d, _)), _) => out.fail(n6, titles[2], &format!("帧率太低：{d}")),
                (Err(e), _) => out.fail(n6, titles[2], &e),
            }
        }
        print_probe(&mut out, &o, "直连");
        if let Some(t) = pairing_summary(&w.marks) {
            out.raw(&format!("      [计时] {t}"));
        }
        print_stream_timing(&mut out, &w.marks, 0, "第一次串流");
    } else {
        for t in titles {
            out.skip(t, "前面的步骤失败");
        }
    }

    // ---------------------------------------------------------------- 7. 第二次连接（中转）
    let title7 = "再次连接（不输入任何码，强制经中转）";
    let title_adapt = "经限速的中转自动选画质（测速、选码率、串流不丢帧）";
    let mut relay_outcome: Option<SessionOutcome> = None;
    if let (Some(c), Some(w), Some((code, _))) = (&core, &mut watch, &codes) {
        let n7 = out.begin(title7);
        // 两端的路径策略应一致：以“只走中转”重新打开被控端（设备码和信任关系都保留）。
        out.progress("以“只走中转”重新打开“允许控制本机”");
        let hs = count(&w.marks, "sunshine_spawn");
        let ss = count(&w.marks, "ml_spawn");
        let r = restart_host(&mut out, w, c, PathMode::Relay, false).await;
        if let Some((t, _)) = host_start_summary(&w.marks, hs) {
            out.raw(&format!(
                "      [计时] 被控端重新启动（自动选择编码器）：{t}"
            ));
        }
        match r {
            Err(e) => out.fail(n7, title7, &format!("重新打开被控端失败：{e}")),
            Ok(()) => {
                let same = c.state().host.device_code.as_deref() == Some(code.as_str());
                let o = run_session(
                    opts.real_programs,
                    &mut out,
                    w,
                    c,
                    code,
                    None,
                    opts.relay_seconds,
                    |_, _| {},
                    |_, _| {},
                )
                .await;
                let labels: Vec<String> = o
                    .path_labels
                    .iter()
                    .map(|l| l.clone().unwrap_or_else(|| "未知".into()))
                    .collect();
                let all_relay = !labels.is_empty() && labels.iter().all(|l| l == "中转");
                let reason = if !same {
                    Some("重新打开后设备码变了".to_string())
                } else if o.need_code {
                    Some("又要求输入配对码（信任关系没有保留）".into())
                } else if o.tunnel.is_none() {
                    Some(session_error(&o, "没有连上"))
                } else if !all_relay {
                    Some(format!(
                        "没有一直走中转（看到的线路：{}）",
                        labels.join("、")
                    ))
                } else if o.paired != Some(true) {
                    Some("Moonlight 又做了一次配对（预期已配对）".into())
                } else if !o.started {
                    Some(session_error(&o, "Moonlight 没有开始串流"))
                } else if opts.real_programs && o.video_after.is_none() {
                    Some(session_error(
                        &o,
                        &format!("Moonlight 已启动，但 {VIDEO_WAIT_SECS} 秒内没有收到画面数据"),
                    ))
                } else if let Some(Err(e)) = &o.ended {
                    Some(format!("会话出错：{e}"))
                } else {
                    describe_numbers(&o.stats).err()
                };
                match reason {
                    Some(r) => out.fail(n7, title7, &r),
                    None => {
                        let d = describe_numbers(&o.stats)
                            .map(|(d, _)| d)
                            .unwrap_or_default();
                        out.pass(
                            n7,
                            title7,
                            &format!(
                                "线路一直是中转，{}，最高画面码率 {:.1} Mbps",
                                d, o.max_bitrate
                            ),
                        );
                    }
                }
                print_probe(&mut out, &o, "经中转");
                relay_outcome = Some(o);
            }
        }
        c.set_path_mode(PathMode::Auto);
        print_stream_timing(&mut out, &w.marks, ss, "经中转的串流");
    } else {
        out.skip(title7, "前面的步骤失败");
    }

    // ---------------------------------------------------------------- 8. 自动选画质（经限速的中转）
    match &relay_outcome {
        None => out.skip(title_adapt, "上一项没有完成"),
        Some(o) => {
            let n = out.begin(title_adapt);
            let cap_kbps = (RELAY_CAP_MBPS * 1000.0) as u32;
            let verdict = match &o.probe {
                None => Err("没有看到线路测速的结果".to_string()),
                Some(p) => match p.estimate_kbps {
                    None => Err(format!("测速没成功：{}", p.summary)),
                    Some(est) if est as f64 > cap_kbps as f64 * 1.15 => Err(format!(
                        "测得 {:.1} Mbps，明显高于中转的限速 {RELAY_CAP_MBPS} Mbps",
                        est as f64 / 1000.0
                    )),
                    Some(_) if p.chosen_kbps as f64 * WIRE_FACTOR > cap_kbps as f64 => {
                        Err(format!(
                            "选定的码率 {:.1} Mbps 加上纠错数据后超过了中转的限速 {RELAY_CAP_MBPS} Mbps",
                            p.chosen_kbps as f64 / 1000.0
                        ))
                    }
                    Some(est) => match describe_numbers(&o.stats) {
                        Err(e) => Err(e),
                        Ok((_, nums)) if nums.network_drop_pct > 5.0 => Err(format!(
                            "按选定的画质串流仍有 {:.2}% 的帧因网络丢失",
                            nums.network_drop_pct
                        )),
                        Ok((d, _)) => Ok(format!(
                            "中转限速 {RELAY_CAP_MBPS} Mbps（瞬时 {RELAY_BURST_MBPS} Mbps），测得约 {:.1} Mbps、干净速率 {}，选定 {}，{d}{}",
                            est as f64 / 1000.0,
                            p.clean_kbps.map_or("未知".to_string(), |c| format!(
                                "{:.1} Mbps",
                                c as f64 / 1000.0
                            )),
                            p.chosen,
                            o.max_loss.map_or(String::new(), |l| format!(
                                "，串流期间画面方向最大丢包 {:.1}%",
                                l * 100.0
                            ))
                        )),
                    },
                },
            };
            match verdict {
                Ok(d) => out.pass(n, title_adapt, &d),
                Err(e) => out.fail(n, title_adapt, &e),
            }
        }
    }

    // ---------------------------------------------------------------- 9. 记下的编码器
    let title8 = "使用记下的编码器重新打开，再串流一次（对比用时）";
    if let (Some(c), Some(w), Some((code, _))) = (&core, &mut watch, &codes) {
        let n8 = out.begin(title8);
        match c.settings().encoder_memory {
            None => out.fail(n8, title8, "Sunshine 没有报告它选定的编码器，没法记下来"),
            Some(m) => {
                out.progress(&format!(
                    "以记下的编码器 {} 重新打开“允许控制本机”",
                    m.encoder
                ));
                let hs = count(&w.marks, "sunshine_spawn");
                let ss = count(&w.marks, "ml_spawn");
                match restart_host(&mut out, w, c, PathMode::Auto, true).await {
                    Err(e) => out.fail(n8, title8, &format!("重新打开被控端失败：{e}")),
                    Ok(()) => {
                        let o = run_session(
                            opts.real_programs,
                            &mut out,
                            w,
                            c,
                            code,
                            None,
                            opts.relay_seconds,
                            |_, _| {},
                            |_, _| {},
                        )
                        .await;
                        let still = c.settings().encoder_memory.is_some();
                        let reason = if o.tunnel.is_none() {
                            Some(session_error(&o, "没有连上"))
                        } else if !o.started {
                            Some(session_error(&o, "Moonlight 没有开始串流"))
                        } else if opts.real_programs && o.video_after.is_none() {
                            Some(session_error(
                                &o,
                                &format!(
                                    "Moonlight 已启动，但 {VIDEO_WAIT_SECS} 秒内没有收到画面数据"
                                ),
                            ))
                        } else if !still {
                            Some("记下的编码器在这次启动中不可用，已清除（详见日志）".to_string())
                        } else {
                            None
                        };
                        if let Some((t, _)) = host_start_summary(&w.marks, hs) {
                            out.raw(&format!("      [计时] 被控端启动（记下的编码器）：{t}"));
                        }
                        print_stream_timing(&mut out, &w.marks, ss, "用记下的编码器串流");
                        print_comparison(&mut out, &w.marks, (0, hs), (0, ss), &m.encoder);
                        match reason {
                            Some(r) => out.fail(n8, title8, &r),
                            None => out.pass(n8, title8, &format!("编码器 {}", m.encoder)),
                        }
                    }
                }
                c.set_use_encoder_memory(true);
            }
        }
    } else {
        out.skip(title8, "前面的步骤失败");
    }

    // ---------------------------------------------------------------- 10. 关闭
    let title9 = "关闭并检查没有遗留的子进程";
    let n9 = out.begin(title9);
    if let (Some(c), Some(w)) = (&core, &mut watch) {
        c.shutdown(Duration::from_secs(40)).await;
        let _ = w
            .until(&mut out, c, Duration::from_millis(500), |_, _| None::<()>)
            .await;
    }
    if let Some(mut s) = server.take() {
        s.stop(Duration::from_secs(5)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut left: Vec<(String, u32)> = child::spawned_pids()
        .into_iter()
        .filter(|(_, p)| platform::pid_alive(*p))
        .collect();
    left.sort();
    left.dedup();
    if left.is_empty() {
        out.pass(
            n9,
            title9,
            &format!(
                "本次共启动过 {} 个子进程，都已退出",
                child::spawned_pids().len()
            ),
        );
    } else {
        let names: Vec<String> = left.iter().map(|(n, p)| format!("{n}（{p}）")).collect();
        out.fail(
            n9,
            title9,
            &format!("这些进程还在：{}，已强制结束", names.join("、")),
        );
        for (_, p) in &left {
            force_kill(*p);
        }
    }

    // ---------------------------------------------------------------- 总结
    let failed: Vec<usize> = out
        .steps
        .iter()
        .enumerate()
        .filter(|(_, (_, ok))| !ok)
        .map(|(i, _)| i + 1)
        .collect();
    let passed = failed.is_empty() && !out.steps.is_empty();
    out.raw("");
    if passed {
        out.raw(&format!(
            "总结：全部 {} 项通过。这台电脑可以正常使用 vv远程。",
            out.steps.len()
        ));
    } else {
        let list: Vec<String> = failed.iter().map(|i| format!("第 {i} 项")).collect();
        out.raw(&format!(
            "总结：{} 项中有 {} 项失败（{}）。请把报告文件发给开发者。",
            out.steps.len(),
            failed.len(),
            list.join("、")
        ));
    }

    // 完整日志复制一份（遮盖后），通过时自检目录会被删除，这份留下。
    let logs = collect_logs(&opts.run_dir, opts.log_file.as_deref());
    let logs_dir = opts
        .real_data_dir
        .join("selftest")
        .join(format!("logs-{stamp}"));
    let copied = copy_logs(&logs, &logs_dir, &out);
    out.raw(&format!(
        "完整日志（{copied} 个文件）已复制到：{}",
        logs_dir.display()
    ));

    // 报告：计时表、日志摘录；失败时再附上日志末尾。
    // 第一行就是结论，用记事本打开时一眼能看到。
    let verdict = out
        .lines
        .iter()
        .rev()
        .find(|l| l.starts_with("总结："))
        .cloned()
        .unwrap_or_default();
    let mut report = format!("{verdict}\n\n");
    report.push_str(&out.lines.join("\n"));
    report.push('\n');
    let marks: Vec<Mark> = watch.as_ref().map(|w| w.marks.clone()).unwrap_or_default();
    let mut extra = String::new();
    let _ = writeln!(
        extra,
        "\n==================== 完整计时表（自检开始后的秒数，括号里是距上一行） ===================="
    );
    extra.push_str(&timing_table(out.t0, &marks));
    let _ = writeln!(
        extra,
        "\n==================== Sunshine 日志摘录（编码器、显示器、会话、警告和错误；最多 80 行） ===================="
    );
    extra.push_str(&excerpt(&logs, &["sunshine"], SUNSHINE_PATTERNS, 80));
    let _ = writeln!(
        extra,
        "\n\n==================== Moonlight 日志摘录（最多 80 行） ===================="
    );
    extra.push_str(&excerpt(&logs, &["moonlight"], MOONLIGHT_PATTERNS, 80));
    extra.push('\n');
    report.push_str(&out.mask(&extra));
    if !passed {
        let mut extra = String::new();
        let _ = writeln!(
            extra,
            "\n==================== 附：日志 ===================="
        );
        let _ = writeln!(
            extra,
            "这次自检的数据目录（含完整日志）已保留：{}",
            opts.run_dir.display()
        );
        let mut logs = vec![
            opts.log_file
                .clone()
                .unwrap_or_else(|| opts.run_dir.join("logs").join("vvremote.log")),
            opts.run_dir.join("sunshine").join("sunshine.log"),
            opts.run_dir.join("sunshine").join("sunshine-console.log"),
        ];
        logs.extend(moonlight_logs(&opts.run_dir));
        logs.push(opts.run_dir.join("logs").join("vv-server.log"));
        for p in logs {
            let _ = writeln!(extra, "\n---- {}（最后 80 行）----", p.display());
            match tail(&p, 80) {
                Some(t) => extra.push_str(&t),
                None => extra.push_str("（没有这个文件）"),
            }
            extra.push('\n');
        }
        report.push_str(&out.mask(&extra));
    }
    match write_report(&report_path, &report) {
        Ok(()) => println!("报告已保存：{}", report_path.display()),
        Err(e) => println!("无法保存报告 {}：{e}", report_path.display()),
    }
    if passed && !opts.keep_data {
        // 日志写在这个目录里，句柄关闭后才能删（Windows）。
        let _ = std::fs::remove_dir_all(&opts.run_dir);
    } else {
        println!("自检数据保留在：{}", opts.run_dir.display());
    }
    SelftestResult {
        passed,
        report_path,
        lines: out.lines,
        steps: out.steps,
    }
}

/// 打印一次会话的测速结果和选定的画质。
fn print_probe(out: &mut Out, o: &SessionOutcome, what: &str) {
    match &o.probe {
        Some(p) => {
            out.raw(&format!("      [测速] {what}：{}", p.summary));
            out.raw(&format!(
                "      [测速] {what}：选定画质 {}{}",
                p.chosen,
                p.notice
                    .as_ref()
                    .map_or(String::new(), |n| format!("（{n}）"))
            ));
        }
        None => out.raw(&format!("      [测速] {what}：没有测速结果")),
    }
    if o.lowered > 0 {
        out.raw(&format!(
            "      [测速] {what}：串流中因线路拥堵降低画质 {} 次",
            o.lowered
        ));
    }
}

fn session_error(o: &SessionOutcome, fallback: &str) -> String {
    match &o.ended {
        Some(Err(e)) => e.clone(),
        _ if o.need_code => "要求输入配对码".into(),
        _ => fallback.into(),
    }
}

fn force_kill(pid: u32) {
    #[cfg(unix)]
    // SAFETY: 结束本进程启动过的子进程。
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .creation_flags(0x0800_0000)
            .output();
    }
}

/// 启动 vv-server：只监听 127.0.0.1，随机端口，开中转和访问密钥。返回进程和地址。
async fn start_server(
    bin: &Path,
    run_dir: &Path,
    access_key: &str,
    relay_cap_mbps: Option<f64>,
) -> Result<(Spawned, String), String> {
    if !bin.is_file() {
        return Err(format!(
            "找不到会合服务器程序 {}。vv远程 本应自带它，可能是文件不全：请重新安装 vv远程；用压缩包版的，请把压缩包完整解压后再运行。",
            bin.display()
        ));
    }
    let (port, relay_start) = free_ports(20).ok_or("找不到空闲的端口")?;
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, port)).to_string();
    let mut args = vec![
        "--bind".to_string(),
        bind.clone(),
        "--reflect-bind".into(),
        bind,
        "--relay-ports".into(),
        format!("{}-{}", relay_start, relay_start + 19),
        "--access-key".into(),
        access_key.into(),
        "--secret-file".into(),
        run_dir.join("server.secret").display().to_string(),
    ];
    if let Some(m) = relay_cap_mbps {
        args.push("--relay-max-mbps".into());
        args.push(m.to_string());
        args.push("--relay-test-burst-mbps".into());
        args.push(RELAY_BURST_MBPS.to_string());
    }
    let spec = ProcessSpec::new(bin)
        .args(args)
        .output(run_dir.join("logs").join("vv-server.log"));
    std::fs::create_dir_all(run_dir.join("logs")).map_err(|e| e.to_string())?;
    let mut child = child::spawn(&spec).map_err(|e| format!("无法启动 {}：{e}", bin.display()))?;
    let url = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(e) = child.exited() {
            return Err(format!("会合服务器启动后马上退出了（{}）", e.text));
        }
        match vv_agent::check_server(&url, Some(access_key)).await {
            Ok(c) if c.relay => return Ok((child, url)),
            Ok(_) => {
                child.stop(Duration::from_secs(2)).await;
                return Err("会合服务器没有开启中转".into());
            }
            Err(e) if Instant::now() > deadline => {
                child.stop(Duration::from_secs(2)).await;
                return Err(format!("15 秒内连不上会合服务器：{e}"));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_from_moonlight_stats() {
        let s = "Global video stats\n------------------\nIncoming frame rate from network: 60.01 FPS\nDecoding frame rate: 60.01 FPS\nFrames dropped by your network connection: 0.00%\nFrames dropped due to network jitter: 0.11%\nAverage network latency: 1 ms (variance: 0 ms)\n";
        assert_eq!(
            parse_stream_numbers(s),
            Some(StreamNumbers {
                fps: 60.01,
                network_drop_pct: 0.0,
                latency_ms: 1.0
            })
        );
        assert_eq!(parse_stream_numbers("nothing"), None);
    }

    #[test]
    fn masking_and_timestamp() {
        let mut o = Out {
            t0: Instant::now(),
            lines: Vec::new(),
            secrets: Vec::new(),
            steps: Vec::new(),
            step_no: 0,
            last_print: Instant::now(),
            plan: Vec::new(),
        };
        o.add_code_secrets("123456789", "482913");
        o.add_secret("secretkey123");
        assert_eq!(
            o.mask("设备码：123 456 789 / 123456789 配对码：482 913 密钥 secretkey123"),
            "设备码：*********** / ********* 配对码：******* 密钥 ************"
        );
        let t = timestamp();
        assert_eq!(t.len(), 15);
        assert_eq!(&t[8..9], "-");
    }
}

// ---------------------------------------------------------------- 计时

/// 等隧道里出现画面数据的上限（秒）。Windows 上第一次串流前 Sunshine 会重新检测编码器，可能要二十秒左右。
const VIDEO_WAIT_SECS: u64 = 45;

fn first_after<'a>(
    marks: &'a [Mark],
    key: &str,
    from: Instant,
    until: Option<Instant>,
) -> Option<&'a Mark> {
    marks
        .iter()
        .find(|m| m.key == key && m.at >= from && until.is_none_or(|u| m.at < u))
}

fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn nth<'a>(marks: &'a [Mark], key: &str, n: usize) -> Option<&'a Mark> {
    marks.iter().filter(|m| m.key == key).nth(n)
}

/// “甲 1.2 秒 → 乙 3.4 秒”：每个节点相对 `anchor` 的时间；没出现的写“未见”。
fn chain(anchor: Instant, items: &[(&str, Option<Instant>)]) -> String {
    // 按实际发生的先后排列，没出现的放在最后。
    let mut items: Vec<&(&str, Option<Instant>)> = items.iter().collect();
    items.sort_by_key(|(_, t)| (t.is_none(), *t));
    items
        .into_iter()
        .map(|(label, t)| match t {
            Some(t) => format!("{label} {:.1} 秒", t.duration_since(anchor).as_secs_f64()),
            None => format!("{label} 未见"),
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

/// 一次被控端启动的计时。
#[derive(Debug, Clone, Default)]
struct HostTimes {
    listening: Option<f64>,
    tried: Vec<String>,
    chosen: Option<String>,
}

/// 第 `n` 次启动 Sunshine（从 0 数）的计时摘要。
fn host_start_summary(marks: &[Mark], n: usize) -> Option<(String, HostTimes)> {
    let spawn = nth(marks, "sunshine_spawn", n)?.at;
    let until = nth(marks, "sunshine_spawn", n + 1).map(|m| m.at);
    let get = |k: &str| first_after(marks, k, spawn, until).map(|m| m.at);
    let found = first_after(marks, "encoder_found", spawn, until);
    let tried: Vec<String> = marks
        .iter()
        .filter(|m| {
            m.key == "encoder_try"
                && m.at >= spawn
                && found.is_none_or(|f| m.at <= f.at)
                && until.is_none_or(|u| m.at < u)
        })
        .map(|m| {
            m.label
                .trim_start_matches("Sunshine 尝试编码器 ")
                .to_string()
        })
        .collect();
    let chosen = found.map(|m| {
        m.label
            .trim_start_matches("Sunshine 选定编码器 ")
            .to_string()
    });
    let text = format!(
        "{}（尝试过的编码器：{}）",
        chain(
            spawn,
            &[
                ("第一行日志", get("sunshine_first_log")),
                (
                    "开始检测编码器",
                    earliest(get("encoder_probe_start"), get("encoder_try"))
                ),
                (
                    &format!("选定编码器 {}", chosen.clone().unwrap_or_default()),
                    found.map(|m| m.at)
                ),
                ("开始监听", get("sunshine_listening")),
                ("显示设备码", get("host_ready")),
            ]
        ),
        if tried.is_empty() {
            "无".to_string()
        } else {
            tried.join("、")
        }
    );
    Some((
        text,
        HostTimes {
            listening: get("sunshine_listening").map(|t| t.duration_since(spawn).as_secs_f64()),
            tried,
            chosen,
        },
    ))
}

/// 一次串流的计时。
#[derive(Debug, Clone, Default)]
struct StreamTimes {
    first_dgram: Option<f64>,
    disconnect: Option<f64>,
}

/// 第 `n` 次启动 Moonlight stream（从 0 数）的计时摘要：开始串流一行，断开一行。
fn stream_summary(marks: &[Mark], n: usize) -> Option<(String, String, StreamTimes)> {
    let spawn = nth(marks, "ml_spawn", n)?.at;
    let until = nth(marks, "ml_spawn", n + 1).map(|m| m.at);
    let get = |k: &str| first_after(marks, k, spawn, until).map(|m| m.at);
    // 指定了编码器时，Sunshine 先检测它、之后才打印“Testing for available encoders”，所以取两者中早的。
    let probe = earliest(get("encoder_probe_start"), get("encoder_try"));
    let found = probe.and_then(|p| first_after(marks, "encoder_found", p, until).map(|m| m.at));
    let start = chain(
        spawn,
        &[
            ("隧道里第一个 TCP 连接", get("first_tcp")),
            ("Moonlight 请求启动桌面", get("ml_launch")),
            ("Sunshine 收到请求", get("sunshine_launch")),
            ("Sunshine 重新检测编码器", probe),
            ("检测完成", found),
            ("会话开始", get("sunshine_session")),
            ("客户端连上", get("sunshine_client_connected")),
            ("隧道里第一个数据报", get("first_dgram")),
            ("Moonlight 收到第一帧", get("ml_first_video")),
        ],
    );
    let req = get("disconnect_req");
    let stop = match req {
        Some(r) => chain(
            r,
            &[
                (
                    "Moonlight 退出",
                    first_after(marks, "ml_exit", r, until).map(|m| m.at),
                ),
                (
                    "被控端看到断开",
                    first_after(marks, "host_peer_disconnected", r, until).map(|m| m.at),
                ),
                (
                    "隧道关闭",
                    first_after(marks, "tunnel_closed", r, until).map(|m| m.at),
                ),
            ],
        ),
        None => match get("ml_exit") {
            Some(e) => format!(
                "Moonlight 自己退出（启动后 {:.1} 秒）",
                e.duration_since(spawn).as_secs_f64()
            ),
            None => "没有看到断开".into(),
        },
    };
    let times = StreamTimes {
        first_dgram: get("first_dgram").map(|t| t.duration_since(spawn).as_secs_f64()),
        disconnect: req.and_then(|r| {
            first_after(marks, "ml_exit", r, until).map(|m| m.at.duration_since(r).as_secs_f64())
        }),
    };
    Some((start, stop, times))
}

/// Moonlight list 和配对的用时。
fn pairing_summary(marks: &[Mark]) -> Option<String> {
    let ls = nth(marks, "list_start", 0)?.at;
    let le = first_after(marks, "list_end", ls, None)?.at;
    let mut s = format!(
        "第一次 Moonlight list 用时 {:.1} 秒",
        le.duration_since(ls).as_secs_f64()
    );
    if let (Some(ps), Some(pe)) = (
        nth(marks, "pair_start", 0).map(|m| m.at),
        nth(marks, "pair_end", 0).map(|m| m.at),
    ) {
        let _ = write!(
            s,
            "；自动配对用时 {:.1} 秒",
            pe.duration_since(ps).as_secs_f64()
        );
    }
    Some(s)
}

fn secs(v: Option<f64>) -> String {
    v.map_or("未见".into(), |v| format!("{v:.1} 秒"))
}

/// 全部计时节点，按时间排列。
fn timing_table(t0: Instant, marks: &[Mark]) -> String {
    let mut v: Vec<&Mark> = marks.iter().collect();
    v.sort_by_key(|m| m.at);
    let mut s = String::new();
    let mut prev: Option<Instant> = None;
    for m in v {
        let rel = m.at.saturating_duration_since(t0).as_secs_f64();
        let delta = prev.map_or(0.0, |p| m.at.duration_since(p).as_secs_f64());
        let role = match m.role {
            MarkRole::Host => "被控端",
            MarkRole::Controller => "主控端",
        };
        let _ = writeln!(s, "{rel:8.2}s  (+{delta:6.2}s)  {role}  {}", m.label);
        prev = Some(m.at);
    }
    s
}

// ---------------------------------------------------------------- 日志

/// 这次自检的全部日志文件（Sunshine 每次运行一份、Moonlight 的输出和它改写到的日志、vv-server、本程序）。
fn collect_logs(run_dir: &Path, own_log: Option<&Path>) -> Vec<(String, PathBuf)> {
    // Sunshine 与 Moonlight 的部分与“导出日志”共用同一份清单。
    let mut out = crate::core::log_export::child_log_files(run_dir);
    out.push((
        "vv-server".into(),
        run_dir.join("logs").join("vv-server.log"),
    ));
    if let Some(l) = own_log {
        out.push(("vvremote".into(), l.to_path_buf()));
    }
    out.retain(|(_, p)| p.is_file());
    let mut seen = std::collections::HashSet::new();
    out.retain(|(_, p)| seen.insert(p.canonicalize().unwrap_or_else(|_| p.clone())));
    out
}

/// 把日志复制到 `dest`（遮盖设备码、配对码、访问密钥）。返回复制的文件数。
fn copy_logs(logs: &[(String, PathBuf)], dest: &Path, out: &Out) -> usize {
    let _ = std::fs::create_dir_all(dest);
    let mut n = 0;
    for (i, (kind, p)) in logs.iter().enumerate() {
        let Ok(bytes) = std::fs::read(p) else {
            continue;
        };
        let text = out.mask(&strip_ansi(&String::from_utf8_lossy(&bytes)));
        let name = p
            .file_name()
            .map_or_else(|| format!("{i}.log"), |n| n.to_string_lossy().to_string());
        if std::fs::write(dest.join(format!("{i:02}-{kind}-{name}")), text).is_ok() {
            n += 1;
        }
    }
    n
}

/// 从日志里挑出与计时、编码器、显示器有关的行和所有警告、错误，最多 `cap` 行。
fn excerpt(logs: &[(String, PathBuf)], kinds: &[&str], patterns: &[&str], cap: usize) -> String {
    // 每个文件分到差不多的行数（至少 8 行），文件内取开头和结尾，免得后面几次运行被挤掉。
    let files: Vec<&PathBuf> = logs
        .iter()
        .filter(|(k, _)| kinds.contains(&k.as_str()))
        .map(|(_, p)| p)
        .collect();
    let per_file = (cap / files.len().max(1)).max(8);
    let mut picked: Vec<String> = Vec::new();
    for p in files {
        let Ok(bytes) = std::fs::read(p) else {
            continue;
        };
        let text = strip_ansi(&String::from_utf8_lossy(&bytes));
        let lines: Vec<String> = text
            .lines()
            .filter(|l| patterns.iter().any(|pat| l.contains(pat)))
            .filter(|l| !EXCERPT_NOISE.iter().any(|n| l.contains(n)))
            .map(|l| format!("    {}", l.chars().take(220).collect::<String>()))
            .collect();
        if lines.is_empty() {
            continue;
        }
        let name = p
            .file_name()
            .map_or(String::new(), |n| n.to_string_lossy().to_string());
        picked.push(format!("  [{name}]"));
        if lines.len() > per_file {
            let omitted = lines.len() - per_file;
            picked.extend_from_slice(&lines[..per_file / 2]);
            picked.push(format!("    ……（省略 {omitted} 行）……"));
            picked.extend_from_slice(&lines[lines.len() - per_file / 2..]);
        } else {
            picked.extend(lines);
        }
    }
    if picked.is_empty() {
        "  （没有相关的行）".into()
    } else {
        picked.join("\n")
    }
}

/// 摘录时跳过的、与问题无关的常见噪音。
const EXCERPT_NOISE: &[&str] = &[
    "Qt Warning: qrc:",
    "Gamepad ",
    "No gamepad input",
    "IMKCFRunLoopWakeUpReliable",
    "PrioritizeEncodingSpeedOverQuality",
];

const SUNSHINE_PATTERNS: &[&str] = &[
    "ncoder",
    "dapter",
    "isplay",
    "onitor",
    "Executing",
    "streaming session",
    "CLIENT",
    "Configuration UI",
    "Error:",
    "Warning:",
    "Fatal:",
];

const MOONLIGHT_PATTERNS: &[&str] = &[
    "RTSP",
    "first video",
    "first audio",
    "/launch",
    "/resume",
    "/cancel",
    "Quit",
    "rror",
    "ailed",
    "arn",
    "Global video stats",
    "decoder",
    "Decoder",
    "renderer",
    "Renderer",
];
