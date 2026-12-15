//! 传文件对远程画面的影响（测量，不是常规测试；默认不跑）：
//!
//! ```sh
//! cargo test --release -p vv-agent --test transfer_impact -- --ignored --nocapture --test-threads 1
//! ```
//!
//! 画面用持续发送测试（`sustain`，按 60 帧/秒成批发，并按 1.5 倍码率平滑发送，和真实串流时一样）模拟，
//! 量“画面方向”（被控端 → 主控端）的丢包和排队时延；文件也从被控端发往主控端（与画面抢同一个方向）。
//! 每种线路先量“不传文件”，再量“传文件”（文件在画面开始约 2.5 秒后才开始，排队时延的基准不受影响）。
//!
//! 线路：本机回环直连（带宽几乎无限）；经本机中转、限速 30 Mbps 的两种线路——“排队型”（最多排队 100 毫秒，
//! 像家用宽带的上行）和“超出即丢型”（令牌桶，像云主机的带宽上限）。另有对照：文件连接改用隧道的固定窗口、
//! 常规的 Cubic 或 BBR。

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use vv_agent::transfer::mbps_to_bytes;
use vv_agent::{
    CcMode, Controller, FileTransfer, Host, PathMode, SustainPlan, SustainSecond, TransferSettings,
    TransferState, TransportOptions,
};

fn make_file(path: &Path, size: u64) {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut buf = vec![0u8; 1 << 20];
    let mut left = size;
    while left > 0 {
        let n = (left as usize).min(buf.len());
        for c in buf[..n].chunks_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            c.copy_from_slice(&x.to_le_bytes()[..c.len()]);
        }
        f.write_all(&buf[..n]).unwrap();
        left -= n as u64;
    }
    f.flush().unwrap();
}

struct Line {
    name: &'static str,
    mode: PathMode,
    queue: Option<(f64, Duration)>,
    police: Option<f64>,
    /// 中转给每个包加的单程时延。
    latency: Duration,
}

struct Env {
    _server: vv_server::RunningServer,
    _sunshine: FakeSunshine,
    _host: Host,
    ctl: Controller,
    hft: FileTransfer,
    _dirs: (TempDir, TempDir, TempDir),
    src: std::path::PathBuf,
    hrecv: std::path::PathBuf,
    crecv: std::path::PathBuf,
}

async fn env(line: &Line, xfer_cc: Option<CcMode>, relay_cap_mbps: u32, file_size: u64) -> Env {
    let mut so = ServerOpts::default();
    if line.mode == PathMode::Relay {
        let mut r = relay_cfg("127.0.0.1");
        r.max_mbps = line.police;
        r.test_queue = line.queue;
        r.test_latency = line.latency;
        so.relay = Some(r);
    }
    let server = start_server(so).await;
    let sunshine = start_fake_sunshine().await;
    let (hdir, cdir, sdir) = (TempDir::new(), TempDir::new(), TempDir::new());
    let tr = TransportOptions {
        xfer_cc,
        ..TransportOptions::default()
    };
    let settings = |d: &Path| TransferSettings {
        receive_dir: d.to_path_buf(),
        allow_receive: true,
        relay_limit: mbps_to_bytes(relay_cap_mbps),
    };
    let hrecv = hdir.0.join("收");
    let crecv = cdir.0.join("收");
    let hft = FileTransfer::new(settings(&hrecv));
    let cft = FileTransfer::new(settings(&crecv));
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.path_mode = line.mode;
    hc.transport = tr.clone();
    hc.transfer = Some(hft.clone());
    let (host, _hev) = Host::start(hc).await.unwrap();
    let mut cc = ctl_cfg(&server.url(), &cdir);
    cc.path_mode = line.mode;
    cc.transport = tr;
    cc.transfer = Some(cft);
    let (ctl, _cev, _info) = connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    let src = sdir.0.join("文件.bin");
    make_file(&src, file_size);
    Env {
        _server: server,
        _sunshine: sunshine,
        _host: host,
        ctl,
        hft,
        _dirs: (hdir, cdir, sdir),
        src,
        hrecv,
        crecv,
    }
}

/// 一次测量的汇总。
#[derive(Default, Debug)]
struct Phase {
    seconds: usize,
    received: u64,
    expected: u64,
    p50_sum: f64,
    p90_max: f64,
    p90_sum: f64,
}

impl Phase {
    fn add(&mut self, s: &SustainSecond) {
        self.seconds += 1;
        self.received += s.received as u64;
        self.expected += s.expected as u64;
        self.p50_sum += s.delay_p50_ms;
        self.p90_sum += s.delay_p90_ms;
        self.p90_max = self.p90_max.max(s.delay_p90_ms);
    }

    fn text(&self) -> String {
        if self.seconds == 0 {
            return "（没有数据）".into();
        }
        let loss = if self.expected == 0 {
            0.0
        } else {
            100.0 * self.expected.saturating_sub(self.received) as f64 / self.expected as f64
        };
        format!(
            "画面丢包 {loss:.2}%（{}/{}），排队 中位 {:.1} 毫秒、90% 平均 {:.1} / 最高 {:.1} 毫秒（{} 秒）",
            self.expected.saturating_sub(self.received),
            self.expected,
            self.p50_sum / self.seconds as f64,
            self.p90_sum / self.seconds as f64,
            self.p90_max,
            self.seconds
        )
    }
}

/// 量一次：画面 `video` Mbps 持续 `secs` 秒；`with_file` 时约 2.5 秒后开始传文件（被控端 → 主控端）。
async fn measure(e: &Env, video: f64, secs: u32, with_file: bool) -> (Phase, Option<f64>) {
    let peer = loop {
        if let Some(p) = e.hft.peers().into_iter().find(|p| p.accepts) {
            break p.peer_id;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    e.ctl.set_pace((video * 1.5 * 1000.0) as u32).unwrap();
    let file: Arc<Mutex<Option<(u64, Instant)>>> = Arc::default();
    let starter = with_file.then(|| {
        let hft = e.hft.clone();
        let src = e.src.clone();
        let file = file.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            let id = hft.send_file(&peer, &src).unwrap();
            *file.lock().unwrap() = Some((id, Instant::now()));
        })
    });
    let mut with = Phase::default();
    let mut last_done = 0u64;
    let rate: Arc<Mutex<Vec<(Instant, u64)>>> = Arc::default();
    let r2 = rate.clone();
    let hft = e.hft.clone();
    let f2 = file.clone();
    let mut active = Vec::new();
    let rep = e
        .ctl
        .sustain_test(SustainPlan::new(video, secs).frames(60), |s| {
            let cur = f2
                .lock()
                .unwrap()
                .and_then(|(id, _)| hft.get(id))
                .map(|i| (i.done, i.state));
            let running = matches!(cur, Some((d, TransferState::Running)) if d > last_done)
                || matches!(cur, Some((d, TransferState::Done)) if d > last_done);
            if let Some((d, _)) = cur {
                r2.lock().unwrap().push((Instant::now(), d));
                last_done = d;
            }
            active.push((s.clone(), running));
        })
        .await
        .expect("持续发送测试");
    if let Some(s) = starter {
        let _ = s.await;
    }
    let mut base = Phase::default();
    // 跳过第 1 秒（排队时延以它为基准，丢包计数也在这一秒对齐）。
    for (s, running) in active.iter().skip(1) {
        if *running {
            with.add(s);
        } else if !with_file {
            base.add(s);
        }
    }
    let _ = rep;
    let file_mbps = {
        let r = rate.lock().unwrap();
        (r.len() >= 2).then(|| {
            let (t0, d0) = r[0];
            let (t1, d1) = r[r.len() - 1];
            (d1 - d0) as f64 * 8.0 / t1.duration_since(t0).as_secs_f64().max(1e-3) / 1e6
        })
    };
    // 让文件停下来，删掉收到的副本。
    if let Some((id, _)) = *file.lock().unwrap() {
        e.hft.cancel(id);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    for d in [&e.hrecv, &e.crecv] {
        let _ = std::fs::remove_dir_all(d);
    }
    if with_file {
        (with, file_mbps)
    } else {
        (base, None)
    }
}

async fn run_line(line: &Line, video: f64, cases: &[(&str, Option<CcMode>, u32)], file_size: u64) {
    println!();
    println!(
        "=== {}，画面 {video} Mbps（60 帧/秒，平滑 {:.0} Mbps）===",
        line.name,
        video * 1.5
    );
    // 只跑名字里含这段文字的几种（例如 VV_IMPACT_ONLY=不限速）。
    let only = std::env::var("VV_IMPACT_ONLY").unwrap_or_default();
    for (label, cc, cap) in cases.iter().filter(|c| c.0.contains(only.as_str())) {
        let e = env(line, *cc, *cap, file_size).await;
        let (base, _) = measure(&e, video, 8, false).await;
        println!("  [{label}] 不传文件：{}", base.text());
        let (with, mbps) = measure(&e, video, 14, true).await;
        println!(
            "  [{label}] 传文件时：{}；文件 {}",
            with.text(),
            mbps.map_or("没有进展".to_string(), |m| format!("约 {m:.1} Mbps"))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "测量用，手动运行"]
async fn impact_loopback() {
    let line = Line {
        name: "本机回环直连（不限速）",
        mode: PathMode::Direct,
        queue: None,
        police: None,
        latency: Duration::ZERO,
    };
    run_line(&line, 20.0, &[("让路", None, 8)], 1_500_000_000).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "测量用，手动运行"]
async fn impact_queue_line() {
    let line = Line {
        name: "经本机中转，排队型线路 30 Mbps、最多排队 100 毫秒，单程另加 20 毫秒",
        mode: PathMode::Relay,
        queue: Some((30.0, Duration::from_millis(100))),
        police: None,
        latency: Duration::from_millis(20),
    };
    run_line(
        &line,
        10.0,
        &[
            ("让路，中转上限 8 Mbps（默认）", None, 8),
            ("让路，中转不限速", None, 0),
            ("对照：隧道的固定窗口", Some(CcMode::Fixed), 0),
            ("对照：Cubic", Some(CcMode::Cubic), 0),
            ("对照：BBR", Some(CcMode::Bbr), 0),
        ],
        300_000_000,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "测量用，手动运行"]
async fn impact_police_line() {
    let line = Line {
        name: "经本机中转，超出即丢型线路 30 Mbps（令牌桶，--relay-max-mbps 30），单程另加 20 毫秒",
        mode: PathMode::Relay,
        queue: None,
        police: Some(30.0),
        latency: Duration::from_millis(20),
    };
    run_line(
        &line,
        10.0,
        &[
            ("让路，中转上限 8 Mbps（默认）", None, 8),
            ("让路，中转不限速", None, 0),
            ("对照：隧道的固定窗口", Some(CcMode::Fixed), 0),
            ("对照：BBR", Some(CcMode::Bbr), 0),
        ],
        300_000_000,
    )
    .await;
}

/// 进程到目前为止用掉的 CPU 时间（用户态 + 内核态，秒）。
fn cpu_secs() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: ru 是可写的结构体。
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let t = |v: libc::timeval| v.tv_sec as f64 + v.tv_usec as f64 / 1e6;
    t(ru.ru_utime) + t(ru.ru_stime)
}

/// 本机回环上的传输速度和 CPU 占用（两端在同一个进程里，CPU 是两端合计），以及单独算 BLAKE3 的速度。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "测量用，手动运行"]
async fn throughput_loopback() {
    let line = Line {
        name: "本机回环直连",
        mode: PathMode::Direct,
        queue: None,
        police: None,
        latency: Duration::ZERO,
    };
    let size = 2_000_000_000u64;
    let e = env(&line, None, 0, size).await;
    // 单独算一遍 BLAKE3（读文件 + 算哈希，单线程），看它是不是瓶颈。
    let t = Instant::now();
    let mut h = blake3::Hasher::new();
    h.update_reader(std::fs::File::open(&e.src).unwrap())
        .unwrap();
    let hs = t.elapsed().as_secs_f64();
    println!(
        "BLAKE3（读文件 + 算哈希，单线程）：{:.0} MB/s",
        size as f64 / hs / 1e6
    );
    let peer = loop {
        if let Some(p) = e.hft.peers().into_iter().find(|p| p.accepts) {
            break p.peer_id;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let c0 = cpu_secs();
    let t = Instant::now();
    let id = e.hft.send_file(&peer, &e.src).unwrap();
    loop {
        let i = e.hft.get(id).unwrap();
        match i.state {
            TransferState::Done => break,
            TransferState::Failed(w) => panic!("{w}"),
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    let secs = t.elapsed().as_secs_f64();
    let cpu = cpu_secs() - c0;
    println!(
        "回环直连传 {} MB：用时 {secs:.2} 秒，{:.0} MB/s；CPU 合计 {cpu:.1} 秒（约 {:.0}% 个核，两端合计）",
        size / 1_000_000,
        size as f64 / secs / 1e6,
        cpu / secs * 100.0
    );
    let _ = std::fs::remove_dir_all(&e.crecv);
}
