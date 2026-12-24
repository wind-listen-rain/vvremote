//! 麦克风：主控端交进去的声音经隧道到达被控端的“设备”（这里是一个记在内存里的假设备），
//! 被控端在各种结束方式下都立即停止播放；同一时间只给一台主控端用；新旧版本互通；中转加丢包时靠丢包补偿撑住；
//! 任何情况下输出里都没有远超输入的帧（2026-12-15 验收时发现过满幅的直流）。

mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use vv_agent::mic::pcm::dominant_hz;
use vv_agent::mic::tone::play_tone;
use vv_agent::mic::{FRAME, FRAME_SAMPLES};
use vv_agent::{
    Controller, ControllerConfig, ControllerEvent, ControllerEvents, Error, HostEvent, HostEvents,
    MicAvailability, MicBackend, MicOutput, MicState, MicView, PathMode, Playout,
};

/// 假的虚拟麦克风：像声卡一样每 20 毫秒取一帧，记在内存里。
#[derive(Debug, Default)]
struct MemBackend {
    avail: Mutex<Option<MicAvailability>>,
    opens: AtomicU32,
    closes: Arc<AtomicU32>,
    /// 每次打开的声音（最后一次在最后）。
    pcm: Arc<Mutex<Vec<Vec<i16>>>>,
}

impl MemBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            avail: Mutex::new(Some(MicAvailability::Ready("CABLE Input (测试)".into()))),
            ..Default::default()
        })
    }

    fn set(&self, a: MicAvailability) {
        *self.avail.lock().unwrap() = Some(a);
    }

    fn opens(&self) -> u32 {
        self.opens.load(Ordering::SeqCst)
    }

    fn closes(&self) -> u32 {
        self.closes.load(Ordering::SeqCst)
    }

    fn last_pcm(&self) -> Vec<i16> {
        self.pcm.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

struct MemOutput {
    stop: Arc<AtomicBool>,
    th: Option<std::thread::JoinHandle<()>>,
    closes: Arc<AtomicU32>,
}

impl MicOutput for MemOutput {
    fn device(&self) -> String {
        "CABLE Input (测试)".into()
    }
}

impl Drop for MemOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.th.take() {
            let _ = t.join();
        }
        self.closes.fetch_add(1, Ordering::SeqCst);
    }
}

impl MicBackend for MemBackend {
    fn availability(&self) -> MicAvailability {
        self.avail.lock().unwrap().clone().unwrap()
    }

    fn open(&self, playout: Playout) -> Result<Box<dyn MicOutput>, String> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let store = self.pcm.clone();
        let idx = {
            let mut g = store.lock().unwrap();
            g.push(Vec::new());
            g.len() - 1
        };
        let th = std::thread::spawn(move || {
            let t0 = Instant::now();
            let mut k = 0u32;
            let mut f = [0i16; FRAME_SAMPLES];
            while !s2.load(Ordering::SeqCst) {
                playout.pull_frame(&mut f);
                store.lock().unwrap()[idx].extend_from_slice(&f);
                k += 1;
                let due = t0 + FRAME * k;
                if let Some(d) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
            }
        });
        Ok(Box::new(MemOutput {
            stop,
            th: Some(th),
            closes: self.closes.clone(),
        }))
    }
}

/// 测试音的峰值约 0.3 × 32767 ≈ 9830：输出里任何一帧的峰值都不许超过它的 1.5 倍（满幅的直流就是一声“嘭”），
/// 结尾要收到 0。
fn assert_no_blowup(pcm: &[i16]) {
    for (k, f) in pcm.chunks(FRAME_SAMPLES).enumerate() {
        let p = f.iter().map(|&x| (x as i32).abs()).max().unwrap_or(0);
        assert!(p <= 9830 * 3 / 2, "第 {k} 帧峰值 {p}");
    }
    assert!(
        pcm.iter().rev().take(FRAME_SAMPLES).all(|&x| x == 0),
        "结尾没有收到 0"
    );
}

fn mic_ctl_cfg(url: &str, dir: &TempDir) -> ControllerConfig {
    let mut c = ctl_cfg(url, dir);
    c.mic = true;
    c
}

/// 等主控端的麦克风情况满足条件，返回那时的情况。
async fn wait_mic(ev: &mut ControllerEvents, secs: u64, f: impl Fn(&MicView) -> bool) -> MicView {
    let e = wait_ctl_event(ev, secs, |e| matches!(e, ControllerEvent::Mic(v) if f(v))).await;
    let ControllerEvent::Mic(v) = e else {
        unreachable!()
    };
    v
}

async fn wait_stopped(ev: &mut HostEvents, secs: u64) -> String {
    match wait_host_event(ev, secs, |e| matches!(e, HostEvent::MicStopped { .. })).await {
        HostEvent::MicStopped { reason, .. } => reason,
        _ => unreachable!(),
    }
}

/// 等某个条件成立（最多 `secs` 秒）。
async fn until(secs: u64, f: impl Fn() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(secs) {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f()
}

/// 被控端（带假设备）和一台已配对、声明了麦克风的主控端。
async fn setup_mic(
    be: &Arc<MemBackend>,
    mode: PathMode,
    server: vv_server::RunningServer,
) -> Setup2 {
    let sunshine = start_fake_sunshine().await;
    let host_dir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &host_dir, sunshine.base);
    hc.path_mode = mode;
    hc.mic = Some(be.clone() as Arc<dyn MicBackend>);
    let (host, host_events) = vv_agent::Host::start(hc).await.expect("启动被控端");
    let ctl_dir = TempDir::new();
    let mut cc = mic_ctl_cfg(&server.url(), &ctl_dir);
    cc.path_mode = mode;
    let (ctl, ctl_events, info) =
        connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    assert!(info.mic_supported);
    Setup2 {
        _server: server,
        _sunshine: sunshine,
        host,
        host_events,
        _host_dir: host_dir,
        ctl,
        ctl_events,
        ctl_dir,
    }
}

struct Setup2 {
    _server: vv_server::RunningServer,
    _sunshine: FakeSunshine,
    host: vv_agent::Host,
    host_events: HostEvents,
    _host_dir: TempDir,
    ctl: Controller,
    ctl_events: ControllerEvents,
    ctl_dir: TempDir,
}

/// 开麦克风、发 1.5 秒测试音：被控端的“设备”打开、收到的声音主频是 440 Hz；关麦、主控端退出、
/// 网络中断、被控端退出，每一种都让设备立即关闭。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mic_plays_on_host_and_stops_on_every_end() {
    let be = MemBackend::new();
    let mut s = setup_mic(
        &be,
        PathMode::Auto,
        start_server(ServerOpts::default()).await,
    )
    .await;
    // 连上后被控端先说“可以用”；默认关着、不发。
    let v = wait_mic(&mut s.ctl_events, 10, |v| v.host.is_some()).await;
    assert!(v.supported && !v.on && !v.sending);
    assert_eq!(
        v.host,
        Some(MicState::Ready {
            device: "CABLE Input (测试)".into()
        })
    );
    // 关着时交进去的声音不发。
    let input = s.ctl.mic_input();
    play_tone(&input, 440.0, 0.3, 0.2).await;
    assert_eq!(s.ctl.mic_stats().sent, 0);
    assert_eq!(be.opens(), 0);

    // 1. 打开、发 1.5 秒、关掉。
    s.ctl.set_mic(true).unwrap();
    wait_mic(&mut s.ctl_events, 10, |v| v.sending).await;
    wait_host_event(
        &mut s.host_events,
        10,
        |e| matches!(e, HostEvent::MicStarted { device, .. } if device == "CABLE Input (测试)"),
    )
    .await;
    assert_eq!(be.opens(), 1);
    let n = play_tone(&input, 440.0, 0.3, 1.5).await;
    assert_eq!(n, 75);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let act = s.host.mic_active().expect("正在播放");
    assert!(act.stats.jitter.packets >= 70, "{:?}", act.stats);
    assert_eq!(act.stats.jitter.lost, 0);
    s.ctl.set_mic(false).unwrap();
    assert_eq!(
        wait_stopped(&mut s.host_events, 5).await,
        "对方关掉了麦克风"
    );
    assert_eq!(be.closes(), 1);
    assert!(s.host.mic_active().is_none());
    let pcm = be.last_pcm();
    // 有声音的部分主频是 440 Hz。
    let loud: Vec<i16> = pcm
        .chunks(FRAME_SAMPLES)
        .filter(|f| vv_agent::mic::pcm::rms(f) > 0.05)
        .flatten()
        .copied()
        .collect();
    assert!(
        loud.len() >= 60 * FRAME_SAMPLES,
        "有声音的只有 {} 帧",
        loud.len() / FRAME_SAMPLES
    );
    let hz = dominant_hz(&loud, 300, 600);
    assert!((435.0..445.0).contains(&hz), "主频 {hz:.1} Hz");
    assert_no_blowup(&pcm);
    let st = s.ctl.mic_stats();
    assert!(st.sent >= 70 && st.send_failed == 0, "{st:?}");
    let host_rx = s.host.stats().mic_rx;
    assert_eq!(host_rx, st.sent, "被控端收下的包数与主控端发出的一致");

    // 2. 网络突然中断：设备立即关闭；主控端重连后（开关还开着）自动再请对方打开。
    s.ctl.set_mic(true).unwrap();
    wait_host_event(&mut s.host_events, 10, |e| {
        matches!(e, HostEvent::MicStarted { .. })
    })
    .await;
    s.host.debug_drop_connections();
    assert_eq!(wait_stopped(&mut s.host_events, 5).await, "连接已断开");
    assert_eq!(be.closes(), 2);
    wait_host_event(&mut s.host_events, 30, |e| {
        matches!(e, HostEvent::MicStarted { .. })
    })
    .await;
    assert_eq!(be.opens(), 3);

    // 3. 主控端正常退出：设备立即关闭。
    s.ctl.shutdown().await;
    wait_stopped(&mut s.host_events, 5).await;
    assert_eq!(be.closes(), 3);

    // 4. 另一台主控端开着时被控端退出：设备关闭。
    let d = TempDir::new();
    let (c2, mut e2, _) = connect(
        mic_ctl_cfg(&s._server.url(), &d),
        &s.host.device_code(),
        Some(&s.host.pairing_code()),
    )
    .await;
    wait_mic(&mut e2, 10, |v| v.host.is_some()).await;
    c2.set_mic(true).unwrap();
    wait_mic(&mut e2, 10, |v| v.sending).await;
    assert!(until(5, || be.opens() == 4).await);
    s.host.shutdown().await;
    assert!(until(5, || be.closes() == 4).await, "被控端退出后设备没关");
    drop(c2);
    drop(s.ctl_dir);
}

/// 同一时间只给一台用：A 开着时 B 看到“另一台设备正在用”，B 打开会被自动关掉；A 关了 B 就能用。
/// 被控端关掉“允许对方使用麦克风”：正在用的立即停，主控端自动关掉。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_and_switched_off() {
    let be = MemBackend::new();
    let mut s = setup_mic(
        &be,
        PathMode::Auto,
        start_server(ServerOpts::default()).await,
    )
    .await;
    let d = TempDir::new();
    let (b, mut eb, _) = connect(
        mic_ctl_cfg(&s._server.url(), &d),
        &s.host.device_code(),
        Some(&s.host.pairing_code()),
    )
    .await;
    wait_mic(&mut s.ctl_events, 10, |v| v.host.is_some()).await;
    wait_mic(&mut eb, 10, |v| v.host.is_some()).await;
    s.ctl.set_mic(true).unwrap();
    wait_mic(&mut s.ctl_events, 10, |v| v.sending).await;
    wait_mic(&mut eb, 10, |v| v.host == Some(MicState::Busy)).await;
    b.set_mic(true).unwrap();
    let v = wait_mic(&mut eb, 10, |v| !v.on).await;
    assert_eq!(v.host, Some(MicState::Busy));
    assert_eq!(be.opens(), 1, "B 没有打开第二个");
    s.ctl.set_mic(false).unwrap();
    assert_eq!(
        wait_stopped(&mut s.host_events, 5).await,
        "对方关掉了麦克风"
    );
    wait_mic(&mut eb, 10, |v| {
        v.host.as_ref().is_some_and(MicState::is_ready)
    })
    .await;
    // B 用上了；被控端关掉这个功能。
    b.set_mic(true).unwrap();
    wait_mic(&mut eb, 10, |v| v.sending).await;
    wait_host_event(&mut s.host_events, 10, |e| {
        matches!(e, HostEvent::MicStarted { .. })
    })
    .await;
    be.set(MicAvailability::Off);
    s.host.mic_changed();
    let reason = wait_stopped(&mut s.host_events, 5).await;
    assert!(reason.contains("允许对方使用麦克风"), "{reason}");
    let v = wait_mic(&mut eb, 10, |v| !v.on).await;
    assert_eq!(v.host, Some(MicState::Off));
    assert!(until(5, || be.closes() == 2).await);
    // 没有设备：主控端看到“没有设备”，打开会被自动关掉。
    be.set(MicAvailability::NoDevice);
    s.host.mic_changed();
    wait_mic(&mut s.ctl_events, 10, |v| {
        v.host == Some(MicState::NoDevice)
    })
    .await;
    s.ctl.set_mic(true).unwrap();
    wait_mic(&mut s.ctl_events, 10, |v| {
        !v.on && v.host == Some(MicState::NoDevice)
    })
    .await;
    assert_eq!(be.opens(), 2);
    b.shutdown().await;
    s.ctl.shutdown().await;
    s.host.shutdown().await;
}

/// 新旧版本互通：被控端没有麦克风（或是旧版本）时主控端说“不支持”、什么也不发；
/// 主控端没声明麦克风时被控端什么也不发给它；隧道照常可用。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_peers_never_use_mic() {
    // 被控端没有麦克风（旧版本同样不声明 mic）。
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let (host, _hev) = vv_agent::Host::start(host_cfg(&server.url(), &hdir, sunshine.base))
        .await
        .unwrap();
    let d = TempDir::new();
    let (ctl, mut ev, info) = connect(
        mic_ctl_cfg(&server.url(), &d),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    assert!(!info.mic_supported);
    assert_eq!(ctl.set_mic(true), Err(Error::MicUnsupported));
    play_tone(&ctl.mic_input(), 440.0, 0.3, 0.3).await;
    assert_eq!(ctl.mic_stats().frames, 0);
    assert!(!ctl.mic_view().supported);
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 1000).await;
    ctl.shutdown().await;
    while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(50), ev.recv()).await {
        if let ControllerEvent::Mic(v) = e {
            assert!(!v.on && !v.sending, "{v:?}");
        }
    }
    host.shutdown().await;

    // 主控端没声明麦克风（旧版本）：被控端不发麦克风状态，主控端也打不开。
    let be = MemBackend::new();
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.mic = Some(be.clone() as Arc<dyn MicBackend>);
    let (host, _hev) = vv_agent::Host::start(hc).await.unwrap();
    let d = TempDir::new();
    let (ctl, mut ev, info) = connect(
        ctl_cfg(&server.url(), &d),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    assert!(!info.mic_supported);
    assert_eq!(ctl.set_mic(true), Err(Error::MicUnsupported));
    let got = tokio::time::timeout(Duration::from_millis(800), async {
        loop {
            if let Some(ControllerEvent::Mic(v)) = ev.recv().await {
                return v;
            }
        }
    })
    .await;
    assert!(got.is_err(), "不应收到：{got:?}");
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 1000).await;
    assert_eq!(be.opens(), 0);
    ctl.shutdown().await;
    host.shutdown().await;
}

/// 经中转、两个方向各随机丢 5% 的包：丢包补偿撑住，声音的主频仍是 440 Hz，没有远超输入的帧。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn survives_random_loss_on_relay() {
    let mut relay = relay_cfg("127.0.0.1");
    relay.test_loss = 0.05;
    let server = start_server(ServerOpts {
        relay: Some(relay),
        ..Default::default()
    })
    .await;
    let be = MemBackend::new();
    let mut s = setup_mic(&be, PathMode::Relay, server).await;
    wait_mic(&mut s.ctl_events, 15, |v| v.host.is_some()).await;
    s.ctl.set_mic(true).unwrap();
    wait_mic(&mut s.ctl_events, 15, |v| v.sending).await;
    assert!(until(10, || be.opens() == 1).await);
    play_tone(&s.ctl.mic_input(), 440.0, 0.3, 3.0).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let st = s.host.mic_active().expect("正在播放").stats;
    s.ctl.set_mic(false).unwrap();
    wait_stopped(&mut s.host_events, 5).await;
    let j = st.jitter;
    // 150 个包丢 5% 左右：至少丢了一个，丢的都补上了。
    assert!(j.lost >= 1, "{j:?}");
    assert!(j.plc >= j.lost, "{j:?}");
    assert_no_blowup(&be.last_pcm());
    let pcm = be.last_pcm();
    let loud: Vec<i16> = pcm
        .chunks(FRAME_SAMPLES)
        .filter(|f| vv_agent::mic::pcm::rms(f) > 0.05)
        .flatten()
        .copied()
        .collect();
    assert!(
        loud.len() >= 120 * FRAME_SAMPLES,
        "有声音的只有 {} 帧",
        loud.len() / FRAME_SAMPLES
    );
    let hz = dominant_hz(&loud, 300, 600);
    assert!((435.0..445.0).contains(&hz), "主频 {hz:.1} Hz");
    eprintln!("中转丢 5%：{}", st.text());
    s.ctl.shutdown().await;
    s.host.shutdown().await;
}

/// 主控端开着麦克风突然消失（来不及告别），同一台设备马上重新连上：旧连接占的麦克风立即放开，
/// 新连接不用等旧的超时就能打开，也不会先收到“另一台设备正在用”。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnected_device_gets_the_mic_back_at_once() {
    let be = MemBackend::new();
    let Setup2 {
        _server: server,
        _sunshine,
        host,
        mut host_events,
        _host_dir,
        ctl,
        ctl_events,
        ctl_dir,
    } = setup_mic(
        &be,
        PathMode::Direct,
        start_server(ServerOpts::default()).await,
    )
    .await;
    ctl.shutdown().await;
    drop(ctl_events);
    let (url, code) = (server.url(), host.device_code());
    let (cfg, c2) = (mic_ctl_cfg(&url, &ctl_dir), code.clone());
    let (rt, dead) = tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let ctl = rt.block_on(async {
            let (ctl, mut ev, _) = connect(cfg, &c2, None).await;
            ctl.set_mic(true).unwrap();
            wait_mic(&mut ev, 5, |v| v.sending).await;
            ctl
        });
        (rt, ctl)
    })
    .await
    .unwrap();
    wait_host_event(&mut host_events, 5, |e| {
        matches!(e, HostEvent::MicStarted { .. })
    })
    .await;
    rt.shutdown_background();
    std::mem::forget(dead); // 不让它的 drop 去关连接
    let t0 = Instant::now();
    let (ctl, mut ev, _) = connect(mic_ctl_cfg(&url, &ctl_dir), &code, None).await;
    ctl.set_mic(true).unwrap();
    wait_mic(&mut ev, 5, |v| {
        assert_ne!(v.host, Some(MicState::Busy), "不该说别的设备正在用");
        v.sending
    })
    .await;
    assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", t0.elapsed());
    assert_eq!(
        wait_stopped(&mut host_events, 5).await,
        "同一台设备重新连上了"
    );
    assert!(until(5, || host.mic_active().is_some() && be.opens() == 2).await);
    ctl.shutdown().await;
}
