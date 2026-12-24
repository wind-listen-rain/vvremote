//! `core` 的流程测试：用 shell 脚本假扮 Sunshine 和 Moonlight，进程内跑会合服务器，
//! 两个 `Core`（被控端、主控端）用不同的数据目录。只在 Unix 上运行。
//!
//! 假 Sunshine：把标准输入读到的每一行（Moonlight 配对 PIN）追加到 `pins.txt`；
//! 可以用 `crash-count` 文件让它启动后立刻崩溃若干次。
//! 假 Moonlight：`list` 看 `paired` 文件是否存在；`pair` 一直运行，直到在假 Sunshine 的 `pins.txt`
//! 里看到自己的 PIN 才创建 `paired`；`stream` 记下参数，收到 SIGTERM 或到时间后打印统计并退出。

#![cfg(unix)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use vv_desktop::core::child::direct_spawner;
use vv_desktop::core::settings::{Settings, SettingsStore};
use vv_desktop::core::state::{CoreState, CtlPhase, HostPhase};
use vv_desktop::core::sunshine::{self, SupervisorOptions};
use vv_desktop::core::{Core, CoreConfig, CoreEvent};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("vvd-{tag}-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

const FAKE_SUNSHINE: &str = r#"#!/bin/sh
conf="$1"
dir=$(dirname "$conf")
if [ "$2" = "--creds" ]; then
  printf '{"username":"%s"}' "$3" > "$dir/sunshine_credentials.json"
  exit 0
fi
echo "$$" >> "$dir/fake-starts.txt"
log="$dir/sunshine.log"
echo "[t]: Info: fake sunshine started: $*" >> "$log"
if [ -f "$dir/crash-count" ]; then
  n=$(cat "$dir/crash-count")
  if [ "$n" -gt 0 ]; then
    echo $((n-1)) > "$dir/crash-count"
    echo "[t]: Fatal: fake crash" >> "$log"
    exit 3
  fi
fi
echo "[t]: Info: // Testing for available encoders, this may generate errors. You can safely ignore those errors. //" >> "$log"
echo "[t]: Info: Trying encoder [software]" >> "$log"
echo "[t]: Info: Found H.264 encoder: libx264 [software]" >> "$log"
# 像真的 Sunshine 一样：检测完编码器（可用 listen-delay 文件模拟耗时）才开始监听基准端口。
port=$(sed -n 's/^port = //p' "$conf")
delay=$(cat "$dir/listen-delay" 2>/dev/null || echo 0)
( sleep "$delay"; exec nc -lk 127.0.0.1 "$port" ) >/dev/null 2>&1 &
ncpid=$!
trap 'kill $ncpid 2>/dev/null; exit 0' TERM INT
while IFS= read -r line; do
  echo "$line" >> "$dir/pins.txt"
done
kill $ncpid 2>/dev/null
"#;

const FAKE_MOONLIGHT: &str = r#"#!/bin/sh
d="$(cd "$(dirname "$0")" && pwd)"
cmd="$1"; shift
echo "$cmd $*" >> "$d/calls.txt"
case "$cmd" in
  list)
    # list-slow 里是还要慢几次（每次 20 秒）；list-exit 里是启动就退出的退出码。
    n=$(cat "$d/list-slow" 2>/dev/null || echo 0)
    if [ "$n" -gt 0 ]; then echo $((n-1)) > "$d/list-slow"; exec sleep 20; fi
    [ -f "$d/paired" ] && exit 0
    exit 1 ;;
  pair)
    pin="$3"
    if [ -f "$d/pair-exit" ]; then exit "$(cat "$d/pair-exit")"; fi
    echo $$ > "$d/pair.pid"
    echo "$pin" > "$d/pair-pin"
    while true; do
      if [ -f "@PINS@" ] && grep -qx "$pin" "@PINS@"; then touch "$d/paired"; fi
      sleep 0.1
    done ;;
  stream)
    echo "$*" > "$d/stream-args"
    echo $$ > "$d/stream.pid"
    stats() { printf 'Global video stats\n------------------\nIncoming frame rate from network: 60.00 FPS\nAverage network latency: 1 ms (variance: 0 ms)\n'; }
    trap 'stats; exit 0' TERM
    lim=$(cat "$d/stream-seconds" 2>/dev/null || echo 100000)
    n=0
    while [ $n -lt $((lim*10)) ]; do sleep 0.1; n=$((n+1)); done
    stats
    exit 0 ;;
  quit) exit 0 ;;
esac
exit 2
"#;

async fn server() -> vv_server::RunningServer {
    vv_server::start(vv_server::ServerConfig {
        http_bind: "127.0.0.1:0".parse().unwrap(),
        reflect_bind: Some("127.0.0.1:0".parse().unwrap()),
        ttl: Duration::from_secs(60),
        fail_limit: 50,
        fail_window: Duration::from_secs(600),
        fail_delay: Duration::from_millis(10),
        max_poll_wait: Duration::from_secs(25),
        secret: rand::random(),
        punch_limit: 30,
        punch_window: Duration::from_secs(60),
        access_key: None,
        relay: None,
    })
    .await
    .expect("启动服务器")
}

/// 一个没人用的基准端口：随机起点，之后每次加 300（被控端被占用时会改用 +100），
/// 同一个测试进程里的并行测试不会互相撞上；范围在 20000～44000，避开系统的临时端口和 47989。
fn random_base() -> u16 {
    static START: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let start = *START.get_or_init(|| rand::random_range(0u32..80));
    loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let b = (20000 + ((start + n) % 80) * 300) as u16;
        if !sunshine::base_port_in_use(b) && !sunshine::base_port_in_use(b + 100) {
            return b;
        }
    }
}

fn save_settings(dir: &Path, server: &str, name: &str) {
    SettingsStore::new(dir)
        .save(&Settings {
            server: server.into(),
            device_name: name.into(),
            setup_done: true,
            ..Default::default()
        })
        .unwrap();
}

struct HostSide {
    core: Core,
    dir: TempDir,
}

impl HostSide {
    fn sunshine_dir(&self) -> PathBuf {
        self.dir.0.join("sunshine")
    }

    fn starts(&self) -> usize {
        std::fs::read_to_string(self.sunshine_dir().join("fake-starts.txt"))
            .map_or(0, |s| s.lines().count())
    }

    fn pins(&self) -> Vec<String> {
        std::fs::read_to_string(self.sunshine_dir().join("pins.txt"))
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }
}

fn host_side(server: &str, base: u16) -> HostSide {
    host_side_with(server, base, |_| {})
}

fn host_side_with(server: &str, base: u16, tweak: impl FnOnce(&mut CoreConfig)) -> HostSide {
    let dir = TempDir::new("host");
    let script = dir.0.join("fake-sunshine.sh");
    write_script(&script, FAKE_SUNSHINE);
    save_settings(&dir.0, server, "测试被控端");
    let mut cfg = CoreConfig::new(dir.0.clone());
    cfg.default_base_port = base;
    cfg.sunshine_program = Some(script);
    cfg.sunshine_spawner = Some(direct_spawner());
    cfg.supervisor = SupervisorOptions {
        backoff: vec![Duration::from_millis(100), Duration::from_millis(100)],
        stable_after: Duration::from_secs(60),
        poll: Duration::from_millis(50),
    };
    cfg.host_retry = Duration::from_millis(300);
    cfg.stats_interval = Duration::from_millis(500);
    tweak(&mut cfg);
    HostSide {
        core: Core::new(tokio::runtime::Handle::current(), cfg),
        dir,
    }
}

struct CtlSide {
    core: Core,
    dir: TempDir,
}

impl CtlSide {
    fn ml(&self, f: &str) -> PathBuf {
        self.dir.0.join("ml").join(f)
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.ml("calls.txt"))
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }
}

fn ctl_side(server: &str, host: &HostSide) -> CtlSide {
    let dir = TempDir::new("ctl");
    std::fs::create_dir_all(dir.0.join("ml")).unwrap();
    let script = dir.0.join("ml").join("moonlight.sh");
    let pins = host.sunshine_dir().join("pins.txt");
    write_script(
        &script,
        &FAKE_MOONLIGHT.replace("@PINS@", &pins.display().to_string()),
    );
    save_settings(&dir.0, server, "测试主控端");
    let mut cfg = CoreConfig::new(dir.0.clone());
    cfg.moonlight_program = Some(script);
    // 假 Sunshine 在 127.0.0.1 上监听基准端口，主控端像在真的 Mac 上一样监听网卡地址。
    cfg.listen_ip = Some(IpAddr::V4(
        vv_desktop::platform::primary_ipv4().expect("测试需要一个有 IPv4 地址的网卡"),
    ));
    cfg.pin_delay = Duration::from_millis(100);
    cfg.pair_poll = Duration::from_millis(200);
    cfg.pair_timeout = Duration::from_secs(15);
    cfg.list_timeout = Duration::from_secs(5);
    cfg.stats_interval = Duration::from_millis(500);
    CtlSide {
        core: Core::new(tokio::runtime::Handle::current(), cfg),
        dir,
    }
}

async fn wait_for(core: &Core, secs: u64, what: &str, f: impl Fn(&CoreState) -> bool) -> CoreState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let st = core.state();
        if f(&st) {
            return st;
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "等待“{what}”超时，当前状态：{:#?}",
                (st.host.phase, st.ctl.phase)
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_file(path: &Path, secs: u64, f: impl Fn(&str) -> bool) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if let Ok(s) = std::fs::read_to_string(path)
            && f(&s)
        {
            return s;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("等待文件 {} 超时", path.display());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: 只是探测进程是否存在。
    unsafe { libc::kill(pid, 0) == 0 }
}

fn pid_in(path: &Path) -> i32 {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

async fn running_host(server: &str) -> (HostSide, u16) {
    let base = random_base();
    let h = host_side(server, base);
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    (h, base)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_starts_sunshine_and_pin_reaches_its_stdin() {
    let srv = server().await;
    let (h, base) = running_host(&srv.url()).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    let pcode = st.host.pairing_code.clone().unwrap();
    assert_eq!(code.len(), 9);
    assert_eq!(pcode.len(), 6);
    assert_eq!(st.host.base_port, Some(base));
    assert!(st.settings.host_enabled, "打开的选择要记住");
    // 配置文件：只监听回环、端口、私有路径。
    let conf = std::fs::read_to_string(h.sunshine_dir().join("sunshine.conf")).unwrap();
    assert!(conf.contains("bind_address = 127.0.0.1"), "{conf}");
    assert!(conf.contains(&format!("port = {base}")), "{conf}");
    assert!(conf.contains("sunshine_name = 测试被控端"), "{conf}");
    assert!(conf.contains(&format!(
        "credentials_file = {}",
        h.sunshine_dir().join("sunshine_credentials.json").display()
    )));
    assert!(h.sunshine_dir().join("webui-password.txt").exists());
    assert_eq!(h.starts(), 1);
    // 用连接库的主控端连上来，经控制通道发 PIN：应出现在假 Sunshine 的标准输入里。
    let ctl_dir = TempDir::new("lib-ctl");
    let mut cfg = vv_agent::ControllerConfig::new(srv.url());
    cfg.data_dir = ctl_dir.0.clone();
    cfg.listen_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    cfg.local_base = Some(random_base());
    cfg.stats_interval = None;
    let (ctl, mut ev) = vv_agent::Controller::start(cfg, &code, Some(&pcode));
    tokio::time::timeout(Duration::from_secs(20), ev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    ctl.submit_sunshine_pin("4321", "测试").await.unwrap();
    wait_file(&h.sunshine_dir().join("pins.txt"), 5, |s| {
        s.contains("4321")
    })
    .await;
    assert_eq!(h.pins(), vec!["4321"]);
    wait_for(&h.core, 5, "界面显示有设备连接", |s| {
        s.host.connected.len() == 1
    })
    .await;
    ctl.shutdown().await;
    // 关闭：Sunshine 子进程被结束。
    let pid = pid_in(&h.sunshine_dir().join("fake-starts.txt"));
    assert!(alive(pid));
    h.core.set_host_enabled(false);
    wait_for(&h.core, 15, "被控端关闭", |s| {
        s.host.phase == HostPhase::Off
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!alive(pid), "Sunshine 应已退出");
    assert!(!h.core.state().settings.host_enabled);
    assert!(!h.sunshine_dir().join("sunshine.pid").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn port_base_moves_when_default_is_taken() {
    let srv = server().await;
    let base = random_base();
    // 假装已经有一个 Sunshine 在默认端口上。
    let _other =
        std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, base))).unwrap();
    assert!(sunshine::base_port_in_use(base));
    assert_eq!(sunshine::choose_base_port(base), Some(base + 100));
    let h = host_side(&srv.url(), base);
    h.core.set_host_enabled(true);
    let st = wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    assert_eq!(st.host.base_port, Some(base + 100));
    let conf = std::fs::read_to_string(h.sunshine_dir().join("sunshine.conf")).unwrap();
    assert!(conf.contains(&format!("port = {}", base + 100)), "{conf}");
    // 主控端看到的也是新的基准端口（Moonlight 的地址里带端口号）。
    let c = ctl_side(&srv.url(), &h);
    std::fs::write(c.ml("paired"), b"").unwrap();
    c.core.connect(
        st.host.device_code.as_deref().unwrap(),
        st.host.pairing_code.clone(),
    );
    wait_for(&c.core, 30, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    let args = wait_file(&c.ml("stream-args"), 5, |s| !s.is_empty()).await;
    assert!(args.contains(&format!(":{} Desktop", base + 100)), "{args}");
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sunshine_crash_is_restarted_and_repeated_crashes_give_up() {
    let srv = server().await;
    // 崩溃一次：自动重启后正常运行。
    let h = host_side(&srv.url(), random_base());
    std::fs::create_dir_all(h.sunshine_dir()).unwrap();
    std::fs::write(h.sunshine_dir().join("crash-count"), b"1").unwrap();
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while h.starts() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "没有重启");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.starts(), 2);
    let st = h.core.state();
    assert_eq!(st.host.phase, HostPhase::Running);
    // 重启成功后“正在重新启动”的提示会清掉。
    assert_eq!(st.host.notice, None);
    h.core.shutdown(Duration::from_secs(10)).await;

    // 一直崩溃：重试几次后放弃，给出说明。
    let h = host_side(&srv.url(), random_base());
    std::fs::create_dir_all(h.sunshine_dir()).unwrap();
    std::fs::write(h.sunshine_dir().join("crash-count"), b"100").unwrap();
    h.core.set_host_enabled(true);
    let st = wait_for(&h.core, 20, "放弃重启", |s| {
        matches!(s.host.phase, HostPhase::Failed(_))
    })
    .await;
    let HostPhase::Failed(msg) = st.host.phase else {
        unreachable!()
    };
    assert!(
        msg.contains("反复退出") && msg.contains("fake crash"),
        "{msg}"
    );
    // 1 次启动 + 2 次重启。
    assert_eq!(h.starts(), 3);
    assert!(st.host.device_code.is_none());
    // 重试：再打开一次。
    std::fs::write(h.sunshine_dir().join("crash-count"), b"0").unwrap();
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "重试后运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn already_paired_streams_directly_and_disconnect_ends_everything() {
    let srv = server().await;
    let (h, base) = running_host(&srv.url()).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    let c = ctl_side(&srv.url(), &h);
    std::fs::write(c.ml("paired"), b"").unwrap();
    let mut ev = c.core.subscribe();
    c.core.connect(&code, st.host.pairing_code.clone());
    let cs = wait_for(&c.core, 30, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    let CtlPhase::Connected { host_name, .. } = &cs.ctl.phase else {
        unreachable!()
    };
    assert_eq!(host_name, "测试被控端");
    // 已配对：不运行 pair。
    let calls = c.calls();
    assert!(calls.iter().all(|l| !l.starts_with("pair")), "{calls:?}");
    assert!(calls.iter().any(|l| l.starts_with("list ")), "{calls:?}");
    let args = wait_file(&c.ml("stream-args"), 5, |s| !s.is_empty()).await;
    assert!(
        args.contains(&format!(
            ":{base} Desktop --resolution 1920x1080 --fps 60 --bitrate 20000 --packet-size 1024"
        )),
        "{args}"
    );
    // 记住了这台电脑。
    let remembered = c.core.settings().remembered;
    assert_eq!(remembered.len(), 1);
    assert_eq!(remembered[0].device_code, code);
    assert_eq!(remembered[0].name, "测试被控端");
    wait_for(&h.core, 10, "被控端看到连接", |s| {
        s.host.connected.len() == 1
    })
    .await;
    // 码率等统计会刷新。
    wait_for(&c.core, 10, "统计", |s| {
        matches!(
            s.ctl.phase,
            CtlPhase::Connected {
                bitrate_mbps: Some(_),
                path_label: Some(_),
                ..
            }
        )
    })
    .await;
    // 串流中断开：Moonlight 收到 SIGTERM 正常退出（打印统计），隧道关闭。
    let stream_pid = pid_in(&c.ml("stream.pid"));
    assert!(alive(stream_pid));
    c.core.disconnect();
    let done = wait_for(&c.core, 15, "回到空闲", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    assert!(
        done.ctl
            .last_stats
            .as_deref()
            .is_some_and(|s| s.contains("Global video stats")),
        "{:?}",
        done.ctl.last_stats
    );
    assert!(!alive(stream_pid));
    wait_for(&h.core, 10, "被控端看到断开", |s| {
        s.host.connected.is_empty()
    })
    .await;
    let mut ended = None;
    while let Ok(e) = ev.try_recv() {
        if let CoreEvent::SessionEnded(r) = e {
            ended = Some(r);
        }
    }
    assert_eq!(ended, Some(Ok(())));
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_connection_asks_for_code_then_pairs_moonlight_automatically() {
    let srv = server().await;
    let (h, _base) = running_host(&srv.url()).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    let pcode = st.host.pairing_code.clone().unwrap();
    let c = ctl_side(&srv.url(), &h);
    std::fs::write(c.ml("stream-seconds"), b"2").unwrap();
    let mut ev = c.core.subscribe();
    // 设备码可以带空格。
    c.core.connect(&vv_proto::format_code(&code), None);
    wait_for(&c.core, 20, "要配对码", |s| {
        matches!(s.ctl.phase, CtlPhase::NeedPairingCode { message: None, .. })
    })
    .await;
    // 错误的配对码：再次询问，并说明还剩几次。
    let wrong = format!("{:06}", (pcode.parse::<u32>().unwrap() + 1) % 1_000_000);
    c.core.submit_pairing_code(&wrong);
    let s = wait_for(&c.core, 20, "配对码错误", |s| {
        matches!(
            s.ctl.phase,
            CtlPhase::NeedPairingCode {
                message: Some(_),
                ..
            }
        )
    })
    .await;
    let CtlPhase::NeedPairingCode {
        message: Some(m), ..
    } = s.ctl.phase
    else {
        unreachable!()
    };
    assert!(m.contains("配对码不对") && m.contains("再错 4 次"), "{m}");
    // 正确的配对码：配对 → 自动完成 Moonlight 配对 → 串流。
    c.core.submit_pairing_code(&pcode);
    wait_for(&c.core, 30, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    // PIN：主控端生成，经隧道交给被控端的 Sunshine，与 Moonlight pair 用的是同一个。
    let pin = std::fs::read_to_string(c.ml("pair-pin"))
        .unwrap()
        .trim()
        .to_string();
    assert_eq!(pin.len(), 4);
    assert_eq!(h.pins(), vec![pin.clone()]);
    let calls = c.calls();
    let pair_line = calls.iter().find(|l| l.starts_with("pair ")).unwrap();
    assert!(pair_line.ends_with(&format!("--pin {pin}")), "{pair_line}");
    // 配对成功前后都用 list 检查过。
    assert!(
        calls.iter().filter(|l| l.starts_with("list ")).count() >= 2,
        "{calls:?}"
    );
    // pair 进程不会自己退出，必须由我们结束。
    let pair_pid = pid_in(&c.ml("pair.pid"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!alive(pair_pid), "pair 进程应已被结束");
    // Moonlight 2 秒后自己退出：会话随之结束，隧道关闭。
    let done = wait_for(&c.core, 20, "串流结束", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    assert!(done.ctl.last_stats.is_some());
    wait_for(&h.core, 10, "被控端看到断开", |s| {
        s.host.connected.is_empty()
    })
    .await;
    let mut saw = Vec::new();
    while let Ok(e) = ev.try_recv() {
        match e {
            CoreEvent::NeedPairingCode(m) => saw.push(format!("need:{}", m.is_some())),
            CoreEvent::SessionEnded(r) => saw.push(format!("ended:{}", r.is_ok())),
            CoreEvent::Progress(_) | CoreEvent::Milestone(_) | CoreEvent::Mark(_) => {}
        }
    }
    assert_eq!(saw, vec!["need:false", "need:true", "ended:true"]);
    assert_eq!(h.core.state().host.trusted.len(), 1);

    // 第二次连接：不要配对码，也不再做 Moonlight 配对。
    std::fs::write(c.ml("stream-seconds"), b"1").unwrap();
    let before = c.calls().iter().filter(|l| l.starts_with("pair ")).count();
    c.core.connect(&code, None);
    wait_for(&c.core, 30, "第二次串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    wait_for(&c.core, 20, "第二次结束", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    assert_eq!(
        c.calls().iter().filter(|l| l.starts_with("pair ")).count(),
        before
    );
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_errors_are_reported_in_plain_words() {
    let srv = server().await;
    let host = host_side(&srv.url(), random_base());
    let c = ctl_side(&srv.url(), &host);
    c.core.connect("123", None);
    let s = wait_for(&c.core, 10, "格式错误", |s| {
        matches!(s.ctl.phase, CtlPhase::Failed { .. })
    })
    .await;
    let CtlPhase::Failed { message, .. } = s.ctl.phase else {
        unreachable!()
    };
    assert!(message.contains("9 位数字"), "{message}");
    c.core.dismiss_error();
    assert_eq!(c.core.state().ctl.phase, CtlPhase::Idle);
    c.core.connect("111 222 333", None);
    let s = wait_for(&c.core, 20, "找不到", |s| {
        matches!(s.ctl.phase, CtlPhase::Failed { .. })
    })
    .await;
    let CtlPhase::Failed { message, .. } = s.ctl.phase else {
        unreachable!()
    };
    assert!(message.contains("找不到这台电脑"), "{message}");
    // 取消正在进行的连接。
    c.core.dismiss_error();
    let (h, _) = running_host(&srv.url()).await;
    let code = h.core.state().host.device_code.unwrap();
    c.core.connect(&code, None);
    wait_for(&c.core, 20, "要配对码", |s| {
        matches!(s.ctl.phase, CtlPhase::NeedPairingCode { .. })
    })
    .await;
    c.core.disconnect();
    wait_for(&c.core, 10, "取消", |s| s.ctl.phase == CtlPhase::Idle).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_is_not_ready_until_sunshine_listens() {
    let srv = server().await;
    let h = host_side(&srv.url(), random_base());
    std::fs::create_dir_all(h.sunshine_dir()).unwrap();
    // Sunshine 启动 3 秒后才开始监听（真机上是检测编码器的时间）。
    std::fs::write(h.sunshine_dir().join("listen-delay"), b"3").unwrap();
    let t0 = std::time::Instant::now();
    h.core.set_host_enabled(true);
    let st = wait_for(&h.core, 10, "显示“正在启动画面服务”", |s| {
        matches!(&s.host.phase, HostPhase::Starting(t) if t.contains("正在启动画面服务") && t.contains("秒"))
    })
    .await;
    // 还没准备好：不显示设备码和配对码。
    assert_eq!(st.host.device_code, None);
    assert_eq!(st.host.pairing_code, None);
    // 已经在服务器上注册了（状态文件里有设备码）：这时来连接的主控端被明确告知“对方正在启动”。
    let state: serde_json::Value = loop {
        if let Ok(t) = std::fs::read_to_string(h.dir.0.join("host-state.json"))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&t)
            && v["code"].as_str().is_some_and(|c| !c.is_empty())
        {
            break v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let code = state["code"].as_str().unwrap().to_string();
    let pcode = state["pairing_code"].as_str().unwrap().to_string();
    let ctl_dir = TempDir::new("early");
    let mut cfg = vv_agent::ControllerConfig::new(srv.url());
    cfg.data_dir = ctl_dir.0.clone();
    cfg.listen_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    cfg.local_base = Some(random_base());
    cfg.stats_interval = None;
    let (_c, mut ev) = vv_agent::Controller::start(cfg.clone(), &code, Some(&pcode));
    let e = tokio::time::timeout(Duration::from_secs(10), ev.wait_connected())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(e, vv_agent::Error::HostStarting);
    assert!(
        vv_desktop::core::errors::friendly(&e).starts_with("对方正在启动，请稍后再试"),
        "{}",
        vv_desktop::core::errors::friendly(&e)
    );
    assert!(
        h.core.state().host.device_code.is_none(),
        "还不应显示设备码"
    );
    // 开始监听后才显示设备码，并接受连接。
    let st = wait_for(&h.core, 15, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    assert!(t0.elapsed() >= Duration::from_secs(3), "{:?}", t0.elapsed());
    assert_eq!(st.host.device_code.as_deref(), Some(code.as_str()));
    let (ctl, mut ev) = vv_agent::Controller::start(cfg, &code, Some(&pcode));
    tokio::time::timeout(Duration::from_secs(20), ev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    ctl.shutdown().await;
    // Sunshine 选定的编码器被记下来（连同显卡列表），下次启动时直接指定。
    let mem = h.core.settings().encoder_memory.expect("应记下编码器");
    assert_eq!(mem.encoder, "software");
    h.core.set_host_enabled(false);
    wait_for(&h.core, 15, "关闭", |s| s.host.phase == HostPhase::Off).await;
    std::fs::write(h.sunshine_dir().join("listen-delay"), b"0").unwrap();
    h.core.set_host_enabled(true);
    wait_for(&h.core, 15, "再次运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let conf = std::fs::read_to_string(h.sunshine_dir().join("sunshine.conf")).unwrap();
    assert!(conf.contains("encoder = software"), "{conf}");
    h.core.shutdown(Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remembered_encoder_is_dropped_when_sunshine_rejects_it() {
    let srv = server().await;
    let h = host_side(&srv.url(), random_base());
    let gpus = vv_desktop::platform::gpu_names();
    let mut s = h.core.settings();
    s.encoder_memory = Some(vv_desktop::core::settings::EncoderMemory {
        encoder: "quicksync".into(),
        adapters: gpus,
        saved_at: 1,
    });
    h.core.save_settings(s).unwrap();
    // 假 Sunshine 报告“找不到指定的编码器”，然后自己选了 software。
    std::fs::create_dir_all(h.sunshine_dir()).unwrap();
    let mut ev = h.core.subscribe();
    h.core.set_host_enabled(true);
    wait_for(&h.core, 15, "运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let conf = std::fs::read_to_string(h.sunshine_dir().join("sunshine.conf")).unwrap();
    assert!(conf.contains("encoder = quicksync"), "{conf}");
    // 选定的是 software 而不是记下的 quicksync：清除记忆。
    wait_for(&h.core, 5, "清除记忆", |s| {
        s.settings.encoder_memory.is_none()
    })
    .await;
    let mut lines = Vec::new();
    while let Ok(e) = ev.try_recv() {
        if let CoreEvent::Progress(l) = e {
            lines.push(l);
        }
    }
    assert!(
        lines
            .iter()
            .any(|l| l.contains("记住的编码器 quicksync 没有被采用")),
        "{lines:?}"
    );
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 让被控端记住编码器 software（假 Sunshine 总是选它）。
fn remember_software_encoder(h: &HostSide) {
    let mut s = h.core.settings();
    s.encoder_memory = Some(vv_desktop::core::settings::EncoderMemory {
        encoder: "software".into(),
        adapters: vv_desktop::platform::gpu_names(),
        saved_at: 1,
    });
    h.core.save_settings(s).unwrap();
}

fn progress_lines(ev: &mut tokio::sync::mpsc::UnboundedReceiver<CoreEvent>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Ok(e) = ev.try_recv() {
        if let CoreEvent::Progress(l) = e {
            lines.push(l);
        }
    }
    lines
}

/// 用记住的编码器正常运行过之后 Sunshine 才退出（例如断网、睡眠）：不是编码器的问题，保留记忆。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remembered_encoder_is_kept_when_sunshine_exits_after_running() {
    let srv = server().await;
    let h = host_side(&srv.url(), random_base());
    remember_software_encoder(&h);
    let mut ev = h.core.subscribe();
    h.core.set_host_enabled(true);
    wait_for(&h.core, 15, "运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    assert_eq!(h.starts(), 1);
    // 让假 Sunshine 自己退出（不是我们叫它停的）。
    let pid = std::fs::read_to_string(h.sunshine_dir().join("sunshine.pid")).unwrap();
    // SAFETY: 只是给假 Sunshine 进程发 SIGTERM。
    unsafe { libc_kill(pid.trim().parse().unwrap(), 15) };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while h.starts() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "没有重启");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    wait_for(&h.core, 15, "重启后运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    assert!(
        h.core.settings().encoder_memory.is_some(),
        "运行过一段时间后的退出不应清除记住的编码器"
    );
    let lines = progress_lines(&mut ev);
    assert!(
        lines.iter().any(|l| l.contains("保留记住的编码器")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("已清除记住的编码器")),
        "{lines:?}"
    );
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 用记住的编码器一启动就退出（还没开始监听）：像是编码器的问题，清除记忆，并照样自动重启恢复。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remembered_encoder_is_dropped_when_sunshine_dies_at_startup() {
    let srv = server().await;
    let h = host_side(&srv.url(), random_base());
    remember_software_encoder(&h);
    std::fs::create_dir_all(h.sunshine_dir()).unwrap();
    std::fs::write(h.sunshine_dir().join("crash-count"), b"1").unwrap();
    let mut ev = h.core.subscribe();
    h.core.set_host_enabled(true);
    wait_for(&h.core, 15, "重启后运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    assert_eq!(h.starts(), 2);
    assert!(
        h.core.settings().encoder_memory.is_none(),
        "应清除记住的编码器"
    );
    let lines = progress_lines(&mut ev);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("刚启动就退出了，已清除记住的编码器")),
        "{lines:?}"
    );
    h.core.shutdown(Duration::from_secs(10)).await;
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

/// 会合服务器，开中转并限速（每个方向 `cap_mbps`）。
async fn server_with_capped_relay(cap_mbps: f64) -> vv_server::RunningServer {
    let start = rand::random_range(44000u16..48000) / 50 * 50;
    let mut relay = vv_server::RelayConfig::new(start..=start + 49, "127.0.0.1".parse().unwrap());
    relay.max_mbps = Some(cap_mbps);
    vv_server::start(vv_server::ServerConfig {
        http_bind: "127.0.0.1:0".parse().unwrap(),
        reflect_bind: Some("127.0.0.1:0".parse().unwrap()),
        ttl: Duration::from_secs(60),
        fail_limit: 50,
        fail_window: Duration::from_secs(600),
        fail_delay: Duration::from_millis(10),
        max_poll_wait: Duration::from_secs(25),
        secret: rand::random(),
        punch_limit: 30,
        punch_window: Duration::from_secs(60),
        access_key: None,
        relay: Some(relay),
    })
    .await
    .expect("启动服务器")
}

fn arg_after(args: &str, key: &str) -> Option<String> {
    let mut it = args.split_whitespace();
    while let Some(a) = it.next() {
        if a == key {
            return it.next().map(str::to_string);
        }
    }
    None
}

/// 自动码率：经限速 4 Mbps 的中转，测速后自动改用 720P 和约 2.6 Mbps（干净速率约 3.9 Mbps ÷ 1.5），并记住测速结果；
/// “降低画质并重连”重开 Moonlight（隧道不断），码率更低。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_bitrate_follows_narrow_relay_and_lower_quality_restarts_stream() {
    let srv = server_with_capped_relay(4.0).await;
    let base = random_base();
    let h = host_side(&srv.url(), base);
    h.core.set_path_mode(vv_agent::PathMode::Relay);
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    let c = ctl_side(&srv.url(), &h);
    c.core.set_path_mode(vv_agent::PathMode::Relay);
    std::fs::write(c.ml("paired"), b"").unwrap();
    let mut ev = c.core.subscribe();
    c.core.connect(&code, st.host.pairing_code.clone());
    let cs = wait_for(&c.core, 30, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    let args = wait_file(&c.ml("stream-args"), 5, |s| !s.is_empty()).await;
    assert_eq!(
        arg_after(&args, "--resolution").as_deref(),
        Some("1280x720"),
        "{args}"
    );
    let kbps: u32 = arg_after(&args, "--bitrate").unwrap().parse().unwrap();
    assert!((1500..=3000).contains(&kbps), "{args}");
    let CtlPhase::Connected { advice, stream, .. } = &cs.ctl.phase else {
        unreachable!()
    };
    assert!(
        advice
            .as_deref()
            .is_some_and(|a| a.contains("，已自动改用 720P")),
        "{advice:?}"
    );
    assert!(
        stream.as_deref().is_some_and(|s| s.starts_with("720P")),
        "{stream:?}"
    );
    let memo = c.core.settings().remembered[0]
        .last_link
        .expect("应记住测速结果");
    assert!(
        !memo.at_least && (2500..=4600).contains(&memo.estimate_kbps),
        "{memo:?}"
    );
    // 假 Moonlight 不收发画面数据，没有送达率可算，线路好坏一栏留空（不显示“良好”）。
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(matches!(
        c.core.state().ctl.phase,
        CtlPhase::Connected { line: None, .. }
    ));
    // 降低画质并重连：Moonlight 重开，码率更低，隧道不断。
    let first_pid = pid_in(&c.ml("stream.pid"));
    c.core.lower_quality();
    let args2 = wait_file(&c.ml("stream-args"), 15, |s| s != args).await;
    let kbps2: u32 = arg_after(&args2, "--bitrate").unwrap().parse().unwrap();
    assert!(kbps2 < kbps, "{args} → {args2}");
    let cs = wait_for(&c.core, 10, "重开后", |s| {
        matches!(&s.ctl.phase, CtlPhase::Connected { advice: Some(a), note: None, .. } if a.contains("已降低画质"))
    })
    .await;
    assert!(!alive(first_pid), "旧的 Moonlight 应已退出");
    assert!(matches!(cs.ctl.phase, CtlPhase::Connected { .. }));
    let mut lowered = false;
    let mut probes = 0;
    while let Ok(e) = ev.try_recv() {
        match e {
            CoreEvent::Milestone(vv_desktop::core::Milestone::QualityLowered {
                auto,
                stats_before,
                ..
            }) => {
                assert!(!auto);
                assert!(stats_before.is_some());
                lowered = true;
            }
            CoreEvent::Milestone(vv_desktop::core::Milestone::Probe { .. }) => probes += 1,
            _ => {}
        }
    }
    assert!(lowered);
    assert_eq!(probes, 1, "只在连接时发一次 Probe 节点");
    c.core.disconnect();
    wait_for(&c.core, 15, "回到空闲", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

// ---------------------------------------------------------------- 键位方案、对方退出

fn sunshine_conf(h: &HostSide) -> String {
    std::fs::read_to_string(h.sunshine_dir().join("sunshine.conf")).unwrap()
}

/// 被控端按 Mac 习惯互换按键（在 Mac 上跑测试时用 `keymap_swap_anywhere` 假装是 Windows 被控端）。
async fn running_swap_host(server: &str) -> HostSide {
    let base = random_base();
    let h = host_side_with(server, base, |c| c.keymap_swap_anywhere = true);
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    h
}

async fn stream_once(c: &CtlSide, code: &str, pairing: Option<String>) -> CoreState {
    let _ = std::fs::remove_file(c.ml("stream.pid"));
    c.core.connect(code, pairing);
    let cs = wait_for(&c.core, 40, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    wait_file(&c.ml("stream.pid"), 5, |s| !s.trim().is_empty()).await;
    c.core.disconnect();
    wait_for(&c.core, 15, "回到空闲", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    cs
}

fn progress_text(ev: &mut tokio::sync::mpsc::UnboundedReceiver<CoreEvent>) -> String {
    progress_lines(ev).join("\n")
}

/// Mac 主控端（打开“按 Mac 的习惯使用快捷键”）连接：被控端按新键位重写配置、重启画面服务，然后才开始串流，
/// Moonlight 带上捕获系统快捷键的参数；以默认键位再连接时换回去；方案没变时不再重启。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keymap_switch_restarts_sunshine_and_switches_back() {
    if !cfg!(target_os = "macos") {
        return; // 主控端只有 macOS 上会请求 Mac 习惯。
    }
    let srv = server().await;
    let h = running_swap_host(&srv.url()).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    assert_eq!(h.starts(), 1);
    assert!(!sunshine_conf(&h).contains("keybindings"));
    let c = ctl_side(&srv.url(), &h);
    std::fs::write(c.ml("paired"), b"").unwrap();
    assert!(c.core.settings().mac_shortcuts, "默认应打开");
    let mut ev = c.core.subscribe();
    let cs = stream_once(&c, &code, st.host.pairing_code.clone()).await;
    assert_eq!(h.starts(), 2, "应重启一次画面服务");
    assert!(
        sunshine_conf(&h).contains(
            "keybindings = [0x10, 0xA0, 0x11, 0xA2, 0x12, 0xA4, 0x5B, 0xA2, 0xA2, 0x5B, 0x5C, 0xA3, 0xA3, 0x5C]"
        ),
        "{}",
        sunshine_conf(&h)
    );
    assert_eq!(h.core.settings().sunshine_keymap, "mac");
    let args = std::fs::read_to_string(c.ml("stream-args")).unwrap();
    assert!(args.contains("--capture-system-keys always"), "{args}");
    let CtlPhase::Connected { keyboard, .. } = &cs.ctl.phase else {
        unreachable!()
    };
    assert_eq!(keyboard, &None);
    let text = progress_text(&mut ev);
    assert!(
        text.contains("对方已按「Mac 快捷键习惯」处理按键"),
        "{text}"
    );
    // Moonlight 的配对没有因为重启而失效（假 Moonlight 只看文件；这里确认只运行过 list，没有重新配对）。
    assert!(c.calls().iter().all(|l| !l.starts_with("pair")));

    // 关掉开关再连：请求默认键位，被控端换回去。
    let mut s = c.core.settings();
    s.mac_shortcuts = false;
    c.core.save_settings(s).unwrap();
    stream_once(&c, &code, None).await;
    assert_eq!(h.starts(), 3);
    assert!(!sunshine_conf(&h).contains("keybindings"));
    assert_eq!(h.core.settings().sunshine_keymap, "default");
    // 方案没变：不重启。
    stream_once(&c, &code, None).await;
    assert_eq!(h.starts(), 3);
    assert_eq!(h.core.state().host.phase, HostPhase::Running);
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 另一台设备正在串流时，换键位要重启画面服务、会打断它，所以不换；请求的一方照常连接，只是看到提示。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keymap_switch_refused_while_another_device_streams() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let srv = server().await;
    let h = running_swap_host(&srv.url()).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    let pcode = st.host.pairing_code.clone().unwrap();
    // “另一台设备”：直接用连接库连上，往画面端口不停地发包（像在串流）。
    let other_dir = TempDir::new("other");
    let mut oc = vv_agent::ControllerConfig::new(srv.url());
    oc.data_dir = other_dir.0.clone();
    oc.device_name = "另一台".into();
    oc.listen_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    oc.local_base = Some(random_base());
    oc.stats_interval = None;
    let (other, mut oev) = vv_agent::Controller::start(oc, &code, Some(&pcode));
    let oinfo = tokio::time::timeout(Duration::from_secs(20), oev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    let video = vv_proto::ports::video_port(oinfo.host_base).unwrap();
    let target = oinfo.local_addr(video).unwrap();
    let pump = tokio::spawn(async move {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        loop {
            let _ = sock.send_to(&[1u8; 500], target).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let c = ctl_side(&srv.url(), &h);
    std::fs::write(c.ml("paired"), b"").unwrap();
    let mut ev = c.core.subscribe();
    let cs = stream_once(&c, &code, Some(pcode)).await;
    pump.abort();
    let CtlPhase::Connected { keyboard, .. } = &cs.ctl.phase else {
        unreachable!()
    };
    assert!(
        keyboard
            .as_deref()
            .is_some_and(|k| k.contains("正被另一台设备使用")),
        "{keyboard:?}"
    );
    assert_eq!(h.starts(), 1, "不应重启画面服务");
    assert!(!sunshine_conf(&h).contains("keybindings"));
    assert_eq!(h.core.settings().sunshine_keymap, "default");
    let text = progress_text(&mut ev);
    assert!(text.contains("对方没有改用「Mac 快捷键习惯」"), "{text}");
    other.shutdown().await;
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 换键位后画面服务起不来：恢复原来的方案并重启，如实告诉主控端没换成；主控端照常连接。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keymap_switch_failure_restores_previous_scheme() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let srv = server().await;
    let h = running_swap_host(&srv.url()).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    // 下一次启动立刻崩溃（只崩一次）。
    std::fs::write(h.sunshine_dir().join("crash-count"), b"1").unwrap();
    let c = ctl_side(&srv.url(), &h);
    std::fs::write(c.ml("paired"), b"").unwrap();
    let cs = stream_once(&c, &code, st.host.pairing_code.clone()).await;
    let CtlPhase::Connected { keyboard, .. } = &cs.ctl.phase else {
        unreachable!()
    };
    assert!(
        keyboard
            .as_deref()
            .is_some_and(|k| k.contains("没能按 Mac 的习惯")),
        "{keyboard:?}"
    );
    // 启动了三次：最初、换键位（崩溃）、恢复。
    assert_eq!(h.starts(), 3);
    assert!(!sunshine_conf(&h).contains("keybindings"));
    assert_eq!(h.core.settings().sunshine_keymap, "default");
    let hs = h.core.state();
    assert_eq!(hs.host.phase, HostPhase::Running);
    assert_eq!(hs.host.notice, None);
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 被控端主动、正常地停止被控：主控端很快结束会话、关掉 Moonlight，显示“连接已结束”而不是无限重连。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_quitting_ends_the_controller_session() {
    let srv = server().await;
    let (h, _base) = running_host(&srv.url()).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    let c = ctl_side(&srv.url(), &h);
    std::fs::write(c.ml("paired"), b"").unwrap();
    let mut ev = c.core.subscribe();
    c.core.connect(&code, st.host.pairing_code.clone());
    wait_for(&c.core, 30, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    wait_file(&c.ml("stream.pid"), 5, |s| !s.trim().is_empty()).await;
    let stream_pid = pid_in(&c.ml("stream.pid"));
    assert!(alive(stream_pid));
    let t0 = std::time::Instant::now();
    h.core.set_host_enabled(false);
    let done = wait_for(&c.core, 15, "会话结束", |s| {
        matches!(s.ctl.phase, CtlPhase::Failed { .. })
    })
    .await;
    let CtlPhase::Failed {
        message,
        ended_by_peer,
        ..
    } = &done.ctl.phase
    else {
        unreachable!()
    };
    assert!(*ended_by_peer);
    assert!(message.contains("关闭了“允许控制本机”"), "{message}");
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    assert!(!alive(stream_pid), "Moonlight 应已退出");
    let text = progress_text(&mut ev);
    assert!(!text.contains("正在重新连接"), "{text}");
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

// ---------------------------------------------------------------- 键盘鼠标被系统拦住、剪贴板

/// 被控端检测到“前台窗口需要管理员权限”“权限确认框或锁屏”（检测结果是注入的）：被控端界面显示提示
/// （前一种带“以管理员身份重新启动”），主控端“正在控制”卡片上也显示；解除后两边都消失；
/// 一闪而过的结果不算；主控端断开后被控端清掉提示。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_block_is_shown_on_both_sides() {
    use std::sync::{Arc, Mutex};
    use vv_desktop::core::input_guard::{Foreground, InputDesktop, InputFacts, level};
    let normal = InputFacts {
        self_level: Some(level::MEDIUM),
        self_elevated: Some(false),
        foreground: Foreground::Level {
            level: level::MEDIUM,
            exe: Some("explorer.exe".into()),
        },
        desktop: InputDesktop::Name("Default".into()),
    };
    let facts = Arc::new(Mutex::new(normal.clone()));
    let srv = server().await;
    let base = random_base();
    let f2 = facts.clone();
    let h = host_side_with(&srv.url(), base, move |c| {
        c.input_probe = Some(Arc::new(move || Some(f2.lock().unwrap().clone())));
        c.input_probe_interval = Duration::from_millis(100);
        c.input_debounce = 2;
    });
    let mut hev = h.core.subscribe();
    h.core.set_host_enabled(true);
    let st = wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let code = st.host.device_code.clone().unwrap();
    let c = ctl_side(&srv.url(), &h);
    std::fs::write(c.ml("paired"), b"").unwrap();
    c.core.connect(&code, st.host.pairing_code.clone());
    wait_for(&c.core, 30, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    let remote = |s: &CoreState| match &s.ctl.phase {
        CtlPhase::Connected { remote_input, .. } => remote_input.clone(),
        _ => None,
    };
    // 管理员窗口到了最前面。
    *facts.lock().unwrap() = InputFacts {
        foreground: Foreground::Level {
            level: level::HIGH,
            exe: Some("Taskmgr.exe".into()),
        },
        ..normal.clone()
    };
    let hs = wait_for(&h.core, 10, "被控端显示提示", |s| {
        s.host.input_notice.is_some()
    })
    .await;
    let n = hs.host.input_notice.unwrap();
    assert!(
        n.text.contains("（任务管理器）需要管理员权限"),
        "{}",
        n.text
    );
    assert!(n.offer_admin);
    let cs = wait_for(&c.core, 10, "主控端显示提示", |s| {
        remote(s).is_some()
    })
    .await;
    assert!(remote(&cs).unwrap().contains("需要管理员权限"), "{cs:?}");
    // 权限确认框（安全桌面）。
    *facts.lock().unwrap() = InputFacts {
        desktop: InputDesktop::AccessDenied,
        ..normal.clone()
    };
    let hs = wait_for(&h.core, 10, "被控端换成确认框的提示", |s| {
        s.host.input_notice.as_ref().is_some_and(|n| !n.offer_admin)
    })
    .await;
    assert!(
        hs.host
            .input_notice
            .unwrap()
            .text
            .contains("权限确认框或锁屏")
    );
    wait_for(&c.core, 10, "主控端换成确认框的提示", |s| {
        remote(s).is_some_and(|t| t.contains("权限确认框"))
    })
    .await;
    // 解除：两边都消失。
    *facts.lock().unwrap() = normal.clone();
    wait_for(&h.core, 10, "被控端提示消失", |s| {
        s.host.input_notice.is_none()
    })
    .await;
    wait_for(&c.core, 10, "主控端提示消失", |s| {
        remote(s).is_none()
    })
    .await;
    // 一闪而过（只出现一次检测）不算。
    let flash = InputFacts {
        desktop: InputDesktop::Name("Winlogon".into()),
        ..normal.clone()
    };
    *facts.lock().unwrap() = flash;
    tokio::time::sleep(Duration::from_millis(110)).await;
    *facts.lock().unwrap() = normal.clone();
    tokio::time::sleep(Duration::from_millis(600)).await;
    // 日志里写明了是哪种情况、哪个程序（只有文件名）。
    let text = progress_text(&mut hev);
    assert!(
        text.contains(
            "远程的键盘鼠标被系统拦住：最前面的窗口属于权限更高（管理员）的程序 Taskmgr.exe"
        ),
        "{text}"
    );
    assert!(text.contains("远程的键盘鼠标恢复正常"), "{text}");
    assert_eq!(
        text.matches("被系统拦住").count(),
        2,
        "一闪而过的不记：{text}"
    );
    // 受阻时主控端断开：被控端清掉提示。
    *facts.lock().unwrap() = InputFacts {
        desktop: InputDesktop::AccessDenied,
        ..normal.clone()
    };
    wait_for(&h.core, 10, "被控端显示提示", |s| {
        s.host.input_notice.is_some()
    })
    .await;
    c.core.disconnect();
    wait_for(&c.core, 15, "回到空闲", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    wait_for(&h.core, 10, "主控端断开后提示消失", |s| {
        s.host.input_notice.is_none()
    })
    .await;
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 假剪贴板（两个核心各一个）。
#[derive(Default)]
struct FakeClip(std::sync::Mutex<(u64, Option<String>)>);

impl FakeClip {
    fn copy(&self, t: &str) {
        let mut s = self.0.lock().unwrap();
        s.0 += 1;
        s.1 = Some(t.into());
    }
    fn text(&self) -> Option<String> {
        self.0.lock().unwrap().1.clone()
    }
}

impl vv_agent::ClipboardAccess for FakeClip {
    fn change_count(&self) -> Option<u64> {
        Some(self.0.lock().unwrap().0)
    }
    fn read_text(&self) -> Result<vv_agent::ClipRead, String> {
        Ok(self
            .text()
            .map_or(vv_agent::ClipRead::NotText, vv_agent::ClipRead::Text))
    }
    fn write_text(&self, text: &str) -> Result<(), String> {
        self.copy(text);
        Ok(())
    }
}

/// 两个核心各用一个假剪贴板：控制进行中两个方向都通；被控端在设置里关掉后不再同步；断开后停止。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clipboard_text_syncs_during_a_session() {
    use std::sync::Arc;
    let srv = server().await;
    let base = random_base();
    let hclip = Arc::new(FakeClip::default());
    let hc2 = hclip.clone();
    let h = host_side_with(&srv.url(), base, move |c| {
        c.clipboard = Some(hc2);
        c.clipboard_poll = Duration::from_millis(30);
    });
    h.core.set_host_enabled(true);
    let st = wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let code = st.host.device_code.clone().unwrap();
    // 主控端：在 ctl_side 的配置上加剪贴板（重新建核心）。
    let c = ctl_side(&srv.url(), &h);
    let cclip = Arc::new(FakeClip::default());
    let mut cfg = c.core.config().clone();
    cfg.clipboard = Some(cclip.clone());
    cfg.clipboard_poll = Duration::from_millis(30);
    let ccore = Core::new(tokio::runtime::Handle::current(), cfg);
    std::fs::write(c.ml("paired"), b"").unwrap();
    ccore.connect(&code, st.host.pairing_code.clone());
    wait_for(&ccore, 30, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    let wait_text = |clip: Arc<FakeClip>, want: &'static str| async move {
        let t = tokio::time::Instant::now();
        while clip.text().as_deref() != Some(want) {
            assert!(t.elapsed() < Duration::from_secs(10), "等“{want}”超时");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let hs = h.core.clipboard().unwrap();
    let t = tokio::time::Instant::now();
    while hs.active_peers() == 0 {
        assert!(t.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    hclip.copy("被控端复制的");
    wait_text(cclip.clone(), "被控端复制的").await;
    cclip.copy("主控端复制的");
    wait_text(hclip.clone(), "主控端复制的").await;
    // 被控端在设置里关掉：主控端复制的不再过去。
    let mut s = h.core.settings();
    s.clipboard_sync = false;
    h.core.save_settings(s).unwrap();
    let cs = ccore.clipboard().unwrap();
    let t = tokio::time::Instant::now();
    while cs.active_peers() != 0 {
        assert!(t.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cclip.copy("关掉之后");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(hclip.text().as_deref(), Some("主控端复制的"));
    ccore.disconnect();
    wait_for(&ccore, 15, "回到空闲", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    assert_eq!(cs.active_peers(), 0);
    ccore.shutdown(Duration::from_secs(10)).await;
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

// ---------------------------------------------------------------- 副屏（测试用后端，不建屏）

use std::sync::{Arc, Mutex};
use vv_desktop::core::extend::{ACTIVE_MARKER, FakeBackend, FakeKind, FakeLog};

/// 用测试后端的被控端：“副屏”借用一个假的屏编号 777（假 Sunshine 不看它）。
/// 虚拟屏上各方法被调用时记下假 Sunshine 已经启动了几次（`FakeLog::calls`），用来核对先后顺序。
async fn running_extend_host(server: &str, kind: FakeKind) -> (HostSide, Arc<Mutex<FakeLog>>) {
    let base = random_base();
    let mut b = FakeBackend::new(kind, Some("777".into()));
    let log = b.log.clone();
    let dir_marker =
        std::env::temp_dir().join(format!("vvd-fake-marker-{:016x}", rand::random::<u64>()));
    b.marker = Some(dir_marker);
    let h = host_side_with(server, base, move |c| {
        let starts = c.data_dir.join("sunshine").join("fake-starts.txt");
        b.probe = Some(Arc::new(move || {
            std::fs::read_to_string(&starts).map_or(0, |s| s.lines().count())
        }));
        let backend: Arc<dyn vv_desktop::core::extend::DisplayBackend> = Arc::new(b);
        c.extend_backend = Some(backend);
    });
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    (h, log)
}

/// 当副屏的完整流程：被控端写 `output_name`、不传声音、重启画面服务，主控端照常打开 Moonlight；
/// 主控端断开后被控端删“屏”、把配置改回原样再重启；之后普通连接照常，不再重启。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_display_restarts_sunshine_and_restores_after_disconnect() {
    let srv = server().await;
    let (h, log) = running_extend_host(&srv.url(), FakeKind::UseMainScreen).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    assert_eq!(h.starts(), 1);
    assert!(matches!(
        st.host.extend.driver,
        Some(vv_desktop::core::state::ExtendDriver::Ready(_))
    ));
    let c = ctl_side(&srv.url(), &h);
    // 测试主控端不在 Mac 上时也不请求换键位（Mac 上默认请求 Mac 习惯，会先重启一次）：关掉。
    let mut s = c.core.settings();
    s.mac_shortcuts = false;
    c.core.save_settings(s).unwrap();
    std::fs::write(c.ml("paired"), b"").unwrap();
    let _ = std::fs::remove_file(c.ml("stream.pid"));
    c.core
        .connect_with(&code, st.host.pairing_code.clone(), true);
    let cs = wait_for(&c.core, 40, "开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    wait_file(&c.ml("stream.pid"), 5, |s| !s.trim().is_empty()).await;
    assert_eq!(cs.ctl.extend.mode.as_deref(), Some("1920×1080 · 60 帧"));
    let conf = sunshine_conf(&h);
    assert!(conf.contains("output_name = 777"), "{conf}");
    assert!(conf.contains("stream_audio = disabled"), "{conf}");
    assert_eq!(h.starts(), 2, "应为副屏重启一次画面服务");
    let hs = wait_for(&h.core, 5, "被控端显示副屏", |s| {
        s.host.extend.active.is_some()
    })
    .await;
    assert_eq!(
        hs.host.extend.active,
        Some(("测试主控端".to_string(), "1920×1080 · 60 帧".to_string()))
    );
    assert!(h.dir.0.join(ACTIVE_MARKER).exists());
    let args = std::fs::read_to_string(c.ml("stream-args")).unwrap();
    assert!(args.contains("--resolution 1920x1080"), "{args}");
    assert!(args.contains("--fps 60"), "{args}");
    assert_eq!(log.lock().unwrap().created, 1);

    c.core.disconnect();
    wait_for(&c.core, 15, "回到空闲", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    wait_for(&h.core, 20, "副屏收拾完", |s| {
        s.host.extend.active.is_none()
            && s.host.extend.starting.is_none()
            && s.host.notice.is_none()
            && s.host.phase == HostPhase::Running
    })
    .await;
    let t = tokio::time::Instant::now();
    while h.starts() < 3 {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "收拾后应重启画面服务"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(log.lock().unwrap().removed, 1);
    // 为副屏重启画面服务时前后包着那两步：启动第 2 次之前“即将启动”，第 2 次启动之后“已就绪”；
    // 收拾时先删屏，之后那次重启不再包。
    assert_eq!(
        log.lock().unwrap().calls,
        vec![("before", 1), ("after", 2), ("removed", 2)]
    );
    let conf = sunshine_conf(&h);
    assert!(!conf.contains("output_name"), "{conf}");
    assert!(!conf.contains("stream_audio"), "{conf}");
    assert!(!h.dir.0.join(ACTIVE_MARKER).exists());
    // 普通方式再连一次：照常，不重启。
    let cs = stream_once(&c, &code, None).await;
    assert!(matches!(cs.ctl.phase, CtlPhase::Connected { .. }));
    assert_eq!(cs.ctl.extend.mode, None);
    assert_eq!(h.starts(), 3);
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

async fn extend_refused_with(
    kind: FakeKind,
    crash_first: bool,
) -> (String, usize, Arc<Mutex<FakeLog>>) {
    let srv = server().await;
    let (h, log) = running_extend_host(&srv.url(), kind).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    if crash_first {
        // 下一次启动（改为采集虚拟屏之后）立刻崩溃，只崩一次。
        std::fs::write(h.sunshine_dir().join("crash-count"), b"1").unwrap();
    }
    let c = ctl_side(&srv.url(), &h);
    let mut s = c.core.settings();
    s.mac_shortcuts = false;
    c.core.save_settings(s).unwrap();
    std::fs::write(c.ml("paired"), b"").unwrap();
    c.core
        .connect_with(&code, st.host.pairing_code.clone(), true);
    let cs = wait_for(&c.core, 60, "连接失败", |s| {
        matches!(s.ctl.phase, CtlPhase::Failed { .. })
    })
    .await;
    let refused = cs
        .ctl
        .extend
        .refused
        .clone()
        .expect("应说明对方为什么没能当副屏");
    // 没有打开 Moonlight。
    assert!(!c.ml("stream-args").exists());
    // 被控端照常运行，配置是原样。
    let hs = wait_for(&h.core, 20, "被控端恢复", |s| {
        s.host.phase == HostPhase::Running
            && s.host.extend.starting.is_none()
            && s.host.notice.is_none()
    })
    .await;
    assert_eq!(hs.host.extend.active, None);
    let conf = sunshine_conf(&h);
    assert!(!conf.contains("output_name"), "{conf}");
    let starts = h.starts();
    // “改为普通控制”：普通方式连接照常。
    let cs = stream_once(&c, &code, None).await;
    assert!(matches!(cs.ctl.phase, CtlPhase::Connected { .. }));
    assert_eq!(h.starts(), starts, "普通控制不应再重启画面服务");
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
    (refused, starts, log)
}

/// 没装驱动：主控端看到原因，可以改为普通控制；被控端什么都没改、没有重启。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_without_driver_is_refused_and_normal_control_still_works() {
    let (why, starts, log) = extend_refused_with(FakeKind::NoDriver, false).await;
    assert!(why.contains("没有装虚拟显示器驱动"), "{why}");
    assert!(why.contains("Virtual Display Driver"), "{why}");
    assert_eq!(starts, 1);
    assert_eq!(log.lock().unwrap().created, 0);
}

/// 建屏失败：如实说明，被控端没有重启。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_create_failure_is_reported() {
    let (why, starts, _log) = extend_refused_with(FakeKind::CreateFails, false).await;
    assert!(why.contains("没能准备好副屏"), "{why}");
    assert!(why.contains("假装建虚拟屏失败"), "{why}");
    assert_eq!(starts, 1);
}

/// 写了配置之后画面服务起不来：删屏、把配置改回原样再重启，告诉主控端“已恢复原样”。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_rolls_back_when_sunshine_fails_to_restart() {
    let (why, starts, log) = extend_refused_with(FakeKind::UseMainScreen, true).await;
    assert!(why.contains("已恢复原样"), "{why}");
    // 最初、改为采集虚拟屏（崩溃）、恢复。
    assert_eq!(starts, 3);
    let l = log.lock().unwrap();
    assert_eq!((l.created, l.removed), (1, 1));
    // 重启失败时“已就绪”那一步照样做，之后才删屏。
    assert_eq!(l.calls, vec![("before", 1), ("after", 2), ("removed", 2)]);
}

/// 另一台设备正在串流时不改成副屏（会打断它）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_refused_while_another_device_streams() {
    let srv = server().await;
    let (h, log) = running_extend_host(&srv.url(), FakeKind::UseMainScreen).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    let pcode = st.host.pairing_code.clone().unwrap();
    let other_dir = TempDir::new("other");
    let mut oc = vv_agent::ControllerConfig::new(srv.url());
    oc.data_dir = other_dir.0.clone();
    oc.device_name = "另一台".into();
    oc.listen_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    oc.local_base = Some(random_base());
    oc.stats_interval = None;
    let (other, mut oev) = vv_agent::Controller::start(oc, &code, Some(&pcode));
    let oinfo = tokio::time::timeout(Duration::from_secs(20), oev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    let video = vv_proto::ports::video_port(oinfo.host_base).unwrap();
    let target = oinfo.local_addr(video).unwrap();
    let pump = tokio::spawn(async move {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        loop {
            let _ = sock.send_to(&[1u8; 500], target).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let c = ctl_side(&srv.url(), &h);
    let mut s = c.core.settings();
    s.mac_shortcuts = false;
    c.core.save_settings(s).unwrap();
    std::fs::write(c.ml("paired"), b"").unwrap();
    c.core.connect_with(&code, Some(pcode), true);
    let cs = wait_for(&c.core, 40, "连接失败", |s| {
        matches!(s.ctl.phase, CtlPhase::Failed { .. })
    })
    .await;
    pump.abort();
    let why = cs.ctl.extend.refused.unwrap();
    assert!(why.contains("正被另一台设备使用"), "{why}");
    assert_eq!(h.starts(), 1);
    assert_eq!(log.lock().unwrap().created, 0);
    other.shutdown().await;
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 被控端在副屏使用中关闭“允许控制本机”：删屏、不留记号；本机点“结束副屏”也一样会收拾。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_is_cleaned_up_when_host_stops_or_user_ends_it() {
    let srv = server().await;
    let (h, log) = running_extend_host(&srv.url(), FakeKind::UseMainScreen).await;
    let code = h.core.state().host.device_code.clone().unwrap();
    let pcode = h.core.state().host.pairing_code.clone();
    // 直接用连接库请求副屏（不打开画面）。
    let cdir = TempDir::new("ctl-lib");
    let mut oc = vv_agent::ControllerConfig::new(srv.url());
    oc.data_dir = cdir.0.clone();
    oc.device_name = "平板".into();
    oc.listen_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    oc.local_base = Some(random_base());
    oc.stats_interval = None;
    let (ctl, mut ev) = vv_agent::Controller::start(oc, &code, pcode.as_deref());
    let info = tokio::time::timeout(Duration::from_secs(20), ev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    assert!(info.extend_supported);
    let m = vv_agent::ExtendMode {
        width: 2560,
        height: 1440,
        fps: 120,
    };
    let r = ctl.extend_start(m, Duration::from_secs(60)).await.unwrap();
    assert!(r.is_ready(), "{r:?}");
    assert_eq!(r.mode, m);
    // 同一台再请求一次：直接说“好了”，不再重启。
    let r = ctl.extend_start(m, Duration::from_secs(10)).await.unwrap();
    assert!(r.is_ready());
    assert_eq!(h.starts(), 2);
    // 本机点“结束副屏”。
    h.core.end_extend();
    wait_for(&h.core, 20, "副屏收拾完", |s| {
        s.host.extend.active.is_none()
            && s.host.notice.is_none()
            && s.host.phase == HostPhase::Running
    })
    .await;
    assert_eq!(log.lock().unwrap().removed, 1);
    assert!(!sunshine_conf(&h).contains("output_name"));
    // 再请求一次，然后关闭“允许控制本机”。
    let r = ctl.extend_start(m, Duration::from_secs(60)).await.unwrap();
    assert!(r.is_ready());
    assert!(h.dir.0.join(ACTIVE_MARKER).exists());
    h.core.set_host_enabled(false);
    wait_for(&h.core, 20, "被控端关闭", |s| {
        s.host.phase == HostPhase::Off
    })
    .await;
    assert_eq!(log.lock().unwrap().removed, 2);
    assert!(!h.dir.0.join(ACTIVE_MARKER).exists());
    ctl.shutdown().await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 上次副屏没有正常结束（记号还在）：下次打开“允许控制本机”时按记号恢复并说明。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_marker_from_a_crash_is_recovered_on_start() {
    let srv = server().await;
    let base = random_base();
    let mut b = FakeBackend::new(FakeKind::UseMainScreen, Some("777".into()));
    let log = b.log.clone();
    let fake_marker =
        std::env::temp_dir().join(format!("vvd-fake-marker-{:016x}", rand::random::<u64>()));
    std::fs::write(&fake_marker, "上次留下的").unwrap();
    b.marker = Some(fake_marker.clone());
    let backend: Arc<dyn vv_desktop::core::extend::DisplayBackend> = Arc::new(b);
    let h = host_side_with(&srv.url(), base, move |c| c.extend_backend = Some(backend));
    vv_desktop::core::extend::write_marker(&h.dir.0, "平板", "测试");
    let mut ev = h.core.subscribe();
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let text = progress_text(&mut ev);
    assert!(
        text.contains("上次给「平板」当副屏时 vv远程 没有正常结束"),
        "{text}"
    );
    assert_eq!(log.lock().unwrap().recovered, 1);
    assert!(!fake_marker.exists());
    assert!(!h.dir.0.join(ACTIVE_MARKER).exists());
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 副屏进行中画面服务意外退出：看管任务的自动重启包不住，由被控端再做一次前后包好的重启；
/// 副屏照常进行（配置仍是采集虚拟屏），之后结束副屏照常收拾。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_survives_sunshine_crash_with_wrapped_restart() {
    let srv = server().await;
    let (h, log) = running_extend_host(&srv.url(), FakeKind::UseMainScreen).await;
    let code = h.core.state().host.device_code.clone().unwrap();
    let pcode = h.core.state().host.pairing_code.clone();
    let cdir = TempDir::new("ctl-lib");
    let mut oc = vv_agent::ControllerConfig::new(srv.url());
    oc.data_dir = cdir.0.clone();
    oc.device_name = "平板".into();
    oc.listen_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    oc.local_base = Some(random_base());
    oc.stats_interval = None;
    let (ctl, mut ev) = vv_agent::Controller::start(oc, &code, pcode.as_deref());
    tokio::time::timeout(Duration::from_secs(20), ev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    let m = vv_agent::ExtendMode {
        width: 1920,
        height: 1080,
        fps: 60,
    };
    let r = ctl.extend_start(m, Duration::from_secs(60)).await.unwrap();
    assert!(r.is_ready(), "{r:?}");
    wait_for(&h.core, 10, "被控端显示副屏", |s| {
        s.host.extend.active.is_some()
    })
    .await;
    assert_eq!(h.starts(), 2);
    assert_eq!(log.lock().unwrap().calls, vec![("before", 1), ("after", 2)]);
    let mut pev = h.core.subscribe();
    // 让假 Sunshine 自己退出（不是我们叫它停的）。
    let pid = pid_in(&h.sunshine_dir().join("sunshine.pid"));
    // SAFETY: 只是给假 Sunshine 进程发 SIGTERM。
    unsafe { libc_kill(pid, 15) };
    // 等到第二对“即将启动 / 已就绪”出现。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let n = log
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.0 == "after")
            .count();
        if n >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "没有按副屏的方式重启：{:?}",
            log.lock().unwrap().calls
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    wait_for(&h.core, 20, "重启后运行", |s| {
        s.host.phase == HostPhase::Running
            && s.host.notice.is_none()
            && s.host.extend.active.is_some()
    })
    .await;
    let calls = log.lock().unwrap().calls.clone();
    assert_eq!(calls.len(), 4, "{calls:?}");
    let (b, a) = (calls[2], calls[3]);
    assert_eq!((b.0, a.0), ("before", "after"), "{calls:?}");
    // 包住的那次重启：“即将启动”之后恰好又启动了一次，“已就绪”时已经是那一次。
    // （看管任务的退避很短，它自己可能先拉起过一次，所以“即将启动”时的读数是 2 或 3。）
    assert!(b.1 == 2 || b.1 == 3, "{calls:?}");
    assert_eq!(a.1, b.1 + 1, "{calls:?}");
    assert_eq!(h.starts(), a.1);
    assert!(sunshine_conf(&h).contains("output_name = 777"));
    let lines = progress_lines(&mut pev);
    assert!(
        lines.iter().any(|l| l.contains("已按副屏的方式重新启动")),
        "{lines:?}"
    );
    // 之后结束副屏照常收拾。
    h.core.end_extend();
    wait_for(&h.core, 20, "副屏收拾完", |s| {
        s.host.extend.active.is_none()
            && s.host.notice.is_none()
            && s.host.phase == HostPhase::Running
    })
    .await;
    assert_eq!(log.lock().unwrap().removed, 1);
    assert!(!sunshine_conf(&h).contains("output_name"));
    ctl.shutdown().await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 已经配对过的一对（主控端直接能开始串流）。
async fn paired_sides(srv: &vv_server::RunningServer) -> (HostSide, CtlSide, String, String) {
    let (h, _base) = running_host(&srv.url()).await;
    let st = h.core.state();
    let code = st.host.device_code.clone().unwrap();
    let pcode = st.host.pairing_code.clone().unwrap();
    let c = ctl_side(&srv.url(), &h);
    (h, c, code, pcode)
}

/// `Moonlight list` 第一次太慢：自动再试一次，照样连上；一直太慢时说是本机的画面客户端慢，不说“无法运行”。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_moonlight_list_is_retried_once() {
    let srv = server().await;
    let (h, mut c, code, pcode) = paired_sides(&srv).await;
    let mut cfg = c.core.config().clone();
    cfg.list_timeout = Duration::from_millis(700);
    c.core = Core::new(tokio::runtime::Handle::current(), cfg);
    std::fs::write(c.ml("paired"), b"").unwrap();
    std::fs::write(c.ml("stream-seconds"), b"1").unwrap();
    std::fs::write(c.ml("list-slow"), b"1").unwrap();
    c.core.connect(&code, Some(pcode));
    wait_for(&c.core, 30, "第二次 list 成功后开始串流", |s| {
        matches!(s.ctl.phase, CtlPhase::Connected { .. })
    })
    .await;
    wait_for(&c.core, 20, "结束", |s| s.ctl.phase == CtlPhase::Idle).await;

    std::fs::write(c.ml("list-slow"), b"9").unwrap();
    c.core.connect(&code, None);
    let s = wait_for(&c.core, 30, "两次都太慢", |s| {
        matches!(s.ctl.phase, CtlPhase::Failed { .. })
    })
    .await;
    let CtlPhase::Failed { message, .. } = s.ctl.phase else {
        unreachable!()
    };
    assert!(message.contains("启动太慢或没有响应"), "{message}");
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 本机的 Moonlight 一启动就退出：马上说清是本机的问题，不白等总时限、不怪对方；也不把 PIN 交给对方
/// （留在对方画面服务里的 PIN 会弄乱下一次配对）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_moonlight_exit_is_reported_at_once() {
    let srv = server().await;
    let (h, c, code, pcode) = paired_sides(&srv).await;
    std::fs::write(c.ml("pair-exit"), b"3").unwrap();
    let mut ev = c.core.subscribe();
    c.core.connect(&code, Some(pcode));
    let s = wait_for(&c.core, 12, "失败", |s| {
        matches!(s.ctl.phase, CtlPhase::Failed { .. })
    })
    .await;
    let CtlPhase::Failed { message, .. } = s.ctl.phase else {
        unreachable!()
    };
    assert!(
        message.contains("本机的画面客户端") && message.contains("退出码 3"),
        "{message}"
    );
    // 从启动 pair 到报错：远小于 15 秒的总时限。
    let (mut start, mut end) = (None, None);
    while let Ok(e) = ev.try_recv() {
        match e {
            CoreEvent::Mark(m) if m.key == "pair_start" => start = Some(m.at),
            CoreEvent::SessionEnded(_) => end = Some(std::time::Instant::now()),
            _ => {}
        }
    }
    assert!(start.is_some() && end.is_some());
    assert!(start.unwrap().elapsed() < Duration::from_secs(8));
    assert!(h.pins().is_empty(), "没有把 PIN 交给对方：{:?}", h.pins());
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 正在检查画面配对（`list` 很慢）、同时在测速时点“取消”：马上停下，那个 `list` 进程也结束。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_while_checking_moonlight_is_immediate() {
    let srv = server().await;
    let (h, mut c, code, pcode) = paired_sides(&srv).await;
    let mut cfg = c.core.config().clone();
    cfg.list_timeout = Duration::from_secs(15);
    c.core = Core::new(tokio::runtime::Handle::current(), cfg);
    std::fs::write(c.ml("list-slow"), b"9").unwrap();
    c.core.connect(&code, Some(pcode));
    wait_file(&c.ml("calls.txt"), 20, |s| s.contains("list ")).await;
    let t0 = std::time::Instant::now();
    c.core.disconnect();
    wait_for(&c.core, 5, "取消后回到空闲", |s| {
        s.ctl.phase == CtlPhase::Idle
    })
    .await;
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "取消用了 {:?}",
        t0.elapsed()
    );
    c.core.shutdown(Duration::from_secs(10)).await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 服务器地址抄错：在设置里改对、保存后自动重新打开“允许控制本机”，不用手动关掉再开。
/// 有设备正连着时不自动重启。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saving_a_corrected_server_restarts_the_host() {
    let srv = server().await;
    let h = host_side("http://127.0.0.1:9", random_base());
    h.core.set_host_enabled(true);
    wait_for(
        &h.core,
        20,
        "连不上错的地址",
        |s| matches!(&s.host.phase, HostPhase::Starting(m) if m.contains("自动重试")),
    )
    .await;
    let mut s = h.core.settings();
    s.set_servers(&[srv.url()]);
    h.core.save_settings(s).unwrap();
    let st = wait_for(&h.core, 20, "改对后自动运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    assert_eq!(h.starts(), 2, "旧的画面服务先停掉，再启动新的");
    let code = st.host.device_code.clone().unwrap();
    // 没有实际变化的保存不重启。
    h.core.save_settings(h.core.settings()).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.core.state().host.phase, HostPhase::Running);
    assert_eq!(h.starts(), 2);

    // 有设备连着：改名称只保存，不断开它。
    let ctl_dir = TempDir::new("ctl2");
    let mut cc = vv_agent::ControllerConfig::new(srv.url());
    cc.data_dir = ctl_dir.0.clone();
    cc.listen_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    cc.local_base = Some(random_base());
    let (ctl, mut ev) = vv_agent::Controller::start(cc, &code, st.host.pairing_code.as_deref());
    tokio::time::timeout(Duration::from_secs(20), ev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    wait_for(&h.core, 10, "看到主控端", |s| {
        s.host.connected.len() == 1
    })
    .await;
    let mut s = h.core.settings();
    s.device_name = "新名字".into();
    h.core.save_settings(s).unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let st = h.core.state();
    assert_eq!(st.host.phase, HostPhase::Running);
    assert_eq!(st.host.connected.len(), 1, "没有断开它");
    assert_eq!(h.starts(), 2);
    ctl.shutdown().await;
    wait_for(&h.core, 10, "断开", |s| s.host.connected.is_empty()).await;

    // 正在重新打开的途中用户关掉了：听用户的。
    let mut s = h.core.settings();
    s.device_name = "又一个名字".into();
    h.core.save_settings(s).unwrap();
    h.core.set_host_enabled(false);
    wait_for(&h.core, 10, "关掉", |s| s.host.phase == HostPhase::Off).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(h.core.state().host.phase, HostPhase::Off, "没有又自己打开");

    // 正在重新打开的途中退出程序：收尾要等旧的画面服务停掉，不留下进程。
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "又打开", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let mut s = h.core.settings();
    s.device_name = "第三个名字".into();
    h.core.save_settings(s).unwrap();
    h.core.shutdown(Duration::from_secs(10)).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let pids = std::fs::read_to_string(h.sunshine_dir().join("fake-starts.txt")).unwrap();
    for p in pids.lines() {
        assert!(
            !alive(p.trim().parse().unwrap()),
            "假 Sunshine {p} 应已退出"
        );
    }
}

/// 启动时访问密钥不对（或本机时间不准）：不直接停下，说明原因并一直重试，对了之后自己好。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn access_denied_at_start_is_retried() {
    let start = |bind: SocketAddr, key: &str| {
        let key = key.to_string();
        async move {
            vv_server::start(vv_server::ServerConfig {
                http_bind: bind,
                reflect_bind: Some("127.0.0.1:0".parse().unwrap()),
                secret: rand::random(),
                access_key: Some(key),
                ..Default::default()
            })
            .await
        }
    };
    let srv = start("127.0.0.1:0".parse().unwrap(), "other")
        .await
        .unwrap();
    let url = srv.url();
    let addr: SocketAddr = url.trim_start_matches("http://").parse().unwrap();
    let h = host_side_with(&url, random_base(), |c| {
        c.host_retry_denied = Duration::from_millis(500)
    });
    let mut s = h.core.settings();
    s.access_key = "right".into();
    h.core.save_settings(s).unwrap();
    h.core.set_host_enabled(true);
    wait_for(&h.core, 20, "说明被拒绝并重试", |s| {
        matches!(&s.host.phase, HostPhase::Starting(m)
            if m.contains("访问密钥不对") && m.contains("日期和时间") && m.contains("自动重试"))
    })
    .await;
    srv.shutdown().await;
    // 换成密钥对的服务器（同一个端口）。
    let mut srv2 = None;
    for _ in 0..50 {
        match start(addr, "right").await {
            Ok(s) => {
                srv2 = Some(s);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    let _srv2 = srv2.expect("同一个端口重新启动");
    wait_for(&h.core, 20, "自己恢复", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 被控端还在重试连服务器时移除信任：直接改信任列表文件、更新界面并提示，不会被悄悄丢掉。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_while_waiting_for_the_server_takes_effect() {
    let h = host_side("http://127.0.0.1:9", random_base());
    let f = h.dir.0.join("trusted-devices.json");
    std::fs::write(
        &f,
        r#"{"version":1,"devices":[{"peer_id":"aa11","name":"旧平板","paired_at":1},{"peer_id":"bb22","name":"笔记本","paired_at":2}]}"#,
    )
    .unwrap();
    h.core.set_host_enabled(true);
    let st = wait_for(
        &h.core,
        20,
        "正在重试",
        |s| matches!(&s.host.phase, HostPhase::Starting(m) if m.contains("自动重试")),
    )
    .await;
    assert_eq!(st.host.trusted.len(), 2);
    h.core.revoke("aa11");
    let st = wait_for(&h.core, 5, "移除生效", |s| s.host.trusted.len() == 1).await;
    assert_eq!(st.host.trusted[0].name, "笔记本");
    assert_eq!(st.toast.as_deref(), Some("已移除「旧平板」"));
    let text = std::fs::read_to_string(&f).unwrap();
    assert!(!text.contains("aa11") && text.contains("bb22"), "{text}");
    h.core.shutdown(Duration::from_secs(10)).await;
}

/// 画面服务准备好之前（已经连上服务器）移除信任：同样生效。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_before_the_picture_service_is_ready_takes_effect() {
    let srv = server().await;
    let h = host_side(&srv.url(), random_base());
    std::fs::create_dir_all(h.sunshine_dir()).unwrap();
    std::fs::write(h.sunshine_dir().join("listen-delay"), b"4").unwrap();
    let f = h.dir.0.join("trusted-devices.json");
    std::fs::write(
        &f,
        r#"{"version":1,"devices":[{"peer_id":"aa11","name":"旧平板","paired_at":1}]}"#,
    )
    .unwrap();
    h.core.set_host_enabled(true);
    wait_for(
        &h.core,
        20,
        "等画面服务",
        |s| matches!(&s.host.phase, HostPhase::Starting(m) if m.contains("正在启动画面服务，")),
    )
    .await;
    h.core.revoke("aa11");
    wait_for(&h.core, 3, "移除生效", |s| s.host.trusted.is_empty()).await;
    assert!(!std::fs::read_to_string(&f).unwrap().contains("aa11"));
    wait_for(&h.core, 20, "照常运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    h.core.shutdown(Duration::from_secs(10)).await;
}
