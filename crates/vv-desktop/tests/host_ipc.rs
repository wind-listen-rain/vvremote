//! 后台服务方式（`core::host_ipc`）的流程测试：一个后台被控进程的 `Core`（`host_service`）在临时目录里的
//! Unix 套接字上提供服务，一个“后台服务方式”的界面 `Core`（`HostBackend::Remote`）连上去。
//! 用 shell 脚本假扮 Sunshine（与 `core_flows.rs` 相同的做法），进程内跑会合服务器。只在 Unix 上运行。

#![cfg(unix)]

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use vv_desktop::core::child::direct_spawner;
use vv_desktop::core::host_ipc::{self, Command, Conn, IpcAddr, IpcSecurity, IpcService};
use vv_desktop::core::settings::{Settings, SettingsStore};
use vv_desktop::core::state::{CoreState, HostPhase};
use vv_desktop::core::sunshine::{self, SupervisorOptions};
use vv_desktop::core::{Core, CoreConfig, HostBackend};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        // 套接字路径有长度上限（macOS 约 104 字节），名字取短一些。
        let p = std::env::temp_dir().join(format!("vi{tag}{:08x}", rand::random::<u32>()));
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

/// 与 core_flows.rs 的假 Sunshine 相同：监听基准端口，把标准输入的每一行追加到 pins.txt。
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
echo "[t]: Info: // Testing for available encoders, this may generate errors. You can safely ignore those errors. //" >> "$log"
echo "[t]: Info: Trying encoder [software]" >> "$log"
echo "[t]: Info: Found H.264 encoder: libx264 [software]" >> "$log"
port=$(sed -n 's/^port = //p' "$conf")
( exec nc -lk 127.0.0.1 "$port" ) >/dev/null 2>&1 &
ncpid=$!
trap 'kill $ncpid 2>/dev/null; exit 0' TERM INT
while IFS= read -r line; do
  echo "$line" >> "$dir/pins.txt"
done
kill $ncpid 2>/dev/null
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

/// 没人用的基准端口（与 core_flows.rs 的做法相同，换一段范围）。
fn random_base() -> u16 {
    static START: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let start = *START.get_or_init(|| rand::random_range(0u32..60));
    loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let b = (21000 + ((start + n) % 60) * 300) as u16;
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

/// 被控端的配置：假 Sunshine、快速重试。
fn host_cfg(dir: &Path, base: u16) -> CoreConfig {
    let script = dir.join("fake-sunshine.sh");
    if !script.exists() {
        write_script(&script, FAKE_SUNSHINE);
    }
    let mut cfg = CoreConfig::new(dir.to_path_buf());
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
    cfg
}

/// 一个后台被控进程（核心 + 通道服务）。
struct Service {
    core: Core,
    svc: Option<IpcService>,
}

impl Service {
    async fn start(dir: &Path, base: u16, addr: &IpcAddr) -> Self {
        let mut cfg = host_cfg(dir, base);
        cfg.host_service = true;
        let core = Core::new(tokio::runtime::Handle::current(), cfg);
        let svc = host_ipc::serve(core.clone(), addr, &IpcSecurity::default())
            .await
            .expect("通道服务");
        host_ipc::restore_from_settings(&core);
        Self {
            core,
            svc: Some(svc),
        }
    }

    /// 像 host-service 收到退出信号那样收尾。
    async fn stop(mut self) {
        if let Some(s) = self.svc.take() {
            s.stop().await;
        }
        self.core.shutdown(Duration::from_secs(10)).await;
    }
}

fn ui_core(dir: &Path, addr: &IpcAddr) -> Core {
    let mut cfg = CoreConfig::new(dir.to_path_buf());
    cfg.host_backend = HostBackend::Remote { addr: addr.clone() };
    cfg.host_ipc_retry = Duration::from_millis(300);
    Core::new(tokio::runtime::Handle::current(), cfg)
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
                (&st.host.phase, &st.host_service, &st.host.device_code)
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn connected(st: &CoreState) -> bool {
    st.host_service.as_ref().is_some_and(|h| h.connected)
}

fn alive(pid: i32) -> bool {
    // SAFETY: 只是探测进程是否存在。
    unsafe { libc::kill(pid, 0) == 0 }
}

fn sunshine_pids(dir: &Path) -> Vec<i32> {
    std::fs::read_to_string(dir.join("sunshine").join("fake-starts.txt"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// 界面经通道看到并操作后台进程里的被控端：设备码和配对码、换配对码、开关、移除信任设备、推送设置；
/// 界面断开不影响后台；后台重启后界面自动恢复，且后台按上次的设置自己打开“允许控制本机”、设备码不变。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_ui_controls_the_background_host() {
    let srv = server().await;
    let svc_dir = TempDir::new("s");
    let ui_dir = TempDir::new("u");
    save_settings(&svc_dir.0, &srv.url(), "后台被控端");
    save_settings(&ui_dir.0, &srv.url(), "界面");
    let addr = IpcAddr::parse(&svc_dir.0.join("h.sock").display().to_string());
    let base = random_base();
    let svc = Service::start(&svc_dir.0, base, &addr).await;
    // 套接字只有本人可读写。
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(addr.as_str())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o777, 0o600, "套接字权限 {m:o}");
    }

    let ui = ui_core(&ui_dir.0, &addr);
    assert!(ui.is_remote_host());
    let st = wait_for(&ui, 10, "界面连上后台", connected).await;
    assert_eq!(st.host.phase, HostPhase::Off);
    assert!(
        !st.admin.can_relaunch,
        "后台服务方式下没有“以管理员身份重新启动”"
    );
    // 界面照抄了后台的被控设置（本机名称以后台为准）。
    assert_eq!(st.settings.device_name, "后台被控端");

    // 打开“允许控制本机”。
    ui.set_host_enabled(true);
    let st = wait_for(&ui, 20, "界面看到被控端运行", |s| {
        s.host.phase == HostPhase::Running && s.host.pairing_code.is_some()
    })
    .await;
    let code = st.host.device_code.clone().unwrap();
    let pcode = st.host.pairing_code.clone().unwrap();
    assert_eq!(
        svc.core.state().host.device_code.as_deref(),
        Some(code.as_str())
    );
    assert_eq!(
        svc.core.state().host.pairing_code.as_deref(),
        Some(pcode.as_str())
    );
    assert!(svc.core.settings().host_enabled, "后台记住了打开的选择");
    assert!(st.settings.host_enabled, "界面照抄了后台的开关");

    // 换配对码：界面看到新码。
    ui.regenerate_pairing_code();
    let st = wait_for(&ui, 10, "界面看到新配对码", |s| {
        s.host.pairing_code.as_deref().is_some_and(|p| p != pcode)
    })
    .await;
    let pcode2 = st.host.pairing_code.clone().unwrap();
    assert_eq!(
        svc.core.state().host.pairing_code.as_deref(),
        Some(pcode2.as_str())
    );

    // 一台主控端配对连上来：界面看到它在连着、信任列表里有它；从界面移除。
    let ctl_dir = TempDir::new("c");
    let mut cc = vv_agent::ControllerConfig::new(srv.url());
    cc.data_dir = ctl_dir.0.clone();
    cc.listen_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    cc.local_base = Some(random_base());
    cc.stats_interval = None;
    let (ctl, mut ev) = vv_agent::Controller::start(cc, &code, Some(&pcode2));
    tokio::time::timeout(Duration::from_secs(20), ev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    let st = wait_for(&ui, 10, "界面看到主控端连着", |s| {
        s.host.connected.len() == 1 && s.host.trusted.len() == 1
    })
    .await;
    let peer = st.host.trusted[0].peer_id.clone();
    // 后台服务方式：不能从界面给连着本机的设备发文件。
    let f = ui_dir.0.join("a.txt");
    std::fs::write(&f, b"x").unwrap();
    ui.request_send(&peer, vec![f]);
    assert_eq!(
        ui.state().toast.as_deref(),
        Some(host_ipc::REMOTE_NO_SEND),
        "界面说明不能发"
    );
    ui.clear_toast();
    ui.revoke(&peer);
    wait_for(&ui, 10, "界面看到信任列表清空", |s| {
        s.host.trusted.is_empty() && s.host.connected.is_empty()
    })
    .await;
    wait_for(&ui, 5, "移除的提示从后台转过来", |s| {
        s.toast.as_deref().is_some_and(|t| t.contains("已移除"))
    })
    .await;
    ctl.shutdown().await;

    // 推送设置：后台只采用被控相关的字段；接收目录、Sunshine 位置不采用。
    let mut s = ui.settings();
    s.device_name = "改过的名字".into();
    s.mic_output = "CABLE".into();
    s.receive_dir = "/tmp/不该被后台采用".into();
    s.sunshine_path = "/bin/sh".into();
    ui.save_settings(s).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while svc.core.settings().device_name != "改过的名字" {
        assert!(
            tokio::time::Instant::now() < deadline,
            "后台没有采用推来的设置"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ss = svc.core.settings();
    assert_eq!(ss.mic_output, "CABLE");
    assert!(ss.receive_dir.is_empty(), "后台不采用接收目录");
    assert!(ss.sunshine_path.is_empty(), "后台不采用 Sunshine 位置");
    assert_eq!(
        svc.core.transfer().settings().receive_dir,
        svc_dir.0.join("received"),
        "后台的接收目录固定"
    );
    let st = wait_for(&ui, 5, "界面看到新名字", |s| {
        s.device_name == "改过的名字"
    })
    .await;
    assert_eq!(
        st.settings.receive_dir, "/tmp/不该被后台采用",
        "界面自己的接收目录照旧"
    );
    assert_eq!(
        st.host_service.as_ref().unwrap().receive_dir.as_deref(),
        Some(svc_dir.0.join("received").as_path())
    );

    // 关闭再打开。
    ui.set_host_enabled(false);
    wait_for(&ui, 15, "界面看到已关闭", |s| {
        s.host.phase == HostPhase::Off
    })
    .await;
    ui.set_host_enabled(true);
    wait_for(&ui, 20, "界面看到又打开了", |s| {
        s.host.phase == HostPhase::Running && s.host.device_code.as_deref() == Some(code.as_str())
    })
    .await;

    // 界面断开（退出）：后台照常运行；另一个客户端看到的是同一个设备码。
    ui.shutdown(Duration::from_secs(5)).await;
    drop(ui);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(svc.core.state().host.phase, HostPhase::Running);
    let mut c = Conn::open(&addr).await.unwrap();
    assert!(!c.blank_identity);
    let snap = c.next_state().await.unwrap();
    assert_eq!(snap.host.device_code.as_deref(), Some(code.as_str()));
    drop(c);

    // 后台停掉：界面显示连不上；后台重新起来（同一个数据目录）：自己打开“允许控制本机”，界面自动恢复。
    let ui = ui_core(&ui_dir.0, &addr);
    wait_for(&ui, 10, "界面连上", |s| {
        connected(s) && s.host.phase == HostPhase::Running
    })
    .await;
    let pids = sunshine_pids(&svc_dir.0);
    svc.stop().await;
    let st = wait_for(&ui, 10, "界面看到后台没在运行", |s| !connected(s)).await;
    assert_eq!(
        st.host.phase,
        HostPhase::Failed(host_ipc::SERVICE_DOWN.into())
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    for p in &pids {
        assert!(!alive(*p), "后台收尾后假 Sunshine {p} 应已退出");
    }
    assert!(!Path::new(addr.as_str()).exists(), "套接字文件已删掉");
    // 连不上时的命令：直接回原因，不卡住。
    assert!(ui.join_code().is_err());

    let svc = Service::start(&svc_dir.0, base, &addr).await;
    let st = wait_for(&ui, 25, "界面自动恢复并看到被控端运行", |s| {
        connected(s) && s.host.phase == HostPhase::Running
    })
    .await;
    assert_eq!(
        st.host.device_code.as_deref(),
        Some(code.as_str()),
        "设备码不变"
    );
    ui.shutdown(Duration::from_secs(5)).await;
    svc.stop().await;
}

/// 导入身份：空白的后台进程接受界面原来的被控身份，设备码沿用；界面的服务器设置交过去；界面原来的文件改名留作备份。
/// 已经有身份的后台进程拒绝导入。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blank_service_imports_identity_and_keeps_device_code() {
    let srv = server().await;
    let ui_dir = TempDir::new("u");
    save_settings(&ui_dir.0, &srv.url(), "原来的电脑");
    // 1. 以前的做法：界面进程自己当被控端，得到设备码 X。
    let base = random_base();
    let old = Core::new(tokio::runtime::Handle::current(), host_cfg(&ui_dir.0, base));
    old.set_host_enabled(true);
    let st = wait_for(&old, 20, "本进程的被控端运行", |s| {
        s.host.phase == HostPhase::Running
    })
    .await;
    let code = st.host.device_code.clone().unwrap();
    old.shutdown(Duration::from_secs(10)).await;
    drop(old);
    assert!(ui_dir.0.join("host.key").exists());
    let key_before = std::fs::read_to_string(ui_dir.0.join("host.key")).unwrap();

    // 2. 换成后台服务方式：后台是空白的（连服务器都没设）。
    let svc_dir = TempDir::new("s");
    let addr = IpcAddr::parse(&svc_dir.0.join("h.sock").display().to_string());
    let svc = Service::start(&svc_dir.0, base, &addr).await;
    assert!(svc.core.settings().servers().is_empty());
    let ui = ui_core(&ui_dir.0, &addr);
    let st = wait_for(&ui, 25, "后台用导入的身份打开了被控端", |s| {
        connected(s) && s.host.phase == HostPhase::Running && s.host.device_code.is_some()
    })
    .await;
    assert_eq!(
        st.host.device_code.as_deref(),
        Some(code.as_str()),
        "设备码沿用"
    );
    assert_eq!(
        std::fs::read_to_string(svc_dir.0.join("host.key")).unwrap(),
        key_before
    );
    assert_eq!(
        svc.core.settings().servers(),
        vec![srv.url()],
        "服务器设置交过去了"
    );
    // 界面原来的三个文件改名留作备份，没有删。
    assert!(!ui_dir.0.join("host.key").exists());
    let backups: Vec<String> = std::fs::read_dir(&ui_dir.0)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".moved-to-service-"))
        .collect();
    assert!(
        backups.iter().any(|n| n.starts_with("host.key.")),
        "{backups:?}"
    );
    assert!(
        backups.iter().any(|n| n.starts_with("host-state.json.")),
        "{backups:?}"
    );

    // 3. 已经有身份：拒绝导入。
    let mut c = Conn::open(&addr).await.unwrap();
    assert!(!c.blank_identity);
    let r = c
        .call(
            Command::ImportIdentity {
                host_key: "00".repeat(32),
                host_state: None,
                trusted_devices: None,
            },
            |_| {},
        )
        .await;
    assert!(r.is_err(), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(svc_dir.0.join("host.key")).unwrap(),
        key_before,
        "原来的身份没被覆盖"
    );
    drop(c);
    ui.shutdown(Duration::from_secs(5)).await;
    svc.stop().await;
}

type RawLines = tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>;

/// 下一行不是状态快照的消息（对方断开时为 `None`）。
async fn next_non_state(r: &mut RawLines) -> Option<String> {
    loop {
        let l = tokio::time::timeout(Duration::from_secs(5), r.next_line())
            .await
            .expect("等回答超时")
            .unwrap_or(None);
        match l {
            Some(l) if l.contains(r#""type":"state""#) => continue,
            other => return other,
        }
    }
}

/// 通道上的坏输入：不是 JSON、不认识的命令、参数不对都回错误并继续服务；一行太长断开这一个连接；
/// 版本不对给出清楚的错误。之后新的连接照常可用。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_input_on_the_channel_is_answered_and_survived() {
    let svc_dir = TempDir::new("s");
    save_settings(&svc_dir.0, "http://203.0.113.7:7843", "x");
    let addr = IpcAddr::parse(&svc_dir.0.join("h.sock").display().to_string());
    let svc = Service::start(&svc_dir.0, random_base(), &addr).await;

    let raw = || async {
        let s = tokio::net::UnixStream::connect(addr.as_str())
            .await
            .unwrap();
        let (r, w) = s.into_split();
        let mut r = BufReader::new(r).lines();
        let hello = r.next_line().await.unwrap().unwrap();
        assert!(hello.contains(r#""type":"hello""#), "{hello}");
        (r, w)
    };
    // 版本不对。
    let (mut r, mut w) = raw().await;
    w.write_all(b"{\"type\":\"hello\",\"protocol\":999,\"version\":\"9\"}\n")
        .await
        .unwrap();
    let l = next_non_state(&mut r).await.unwrap();
    assert!(
        l.contains(r#""type":"error""#) && l.contains("版本不配套"),
        "{l}"
    );
    assert!(next_non_state(&mut r).await.is_none(), "随后断开");

    // 正常握手后的各种坏输入。
    let (mut r, mut w) = raw().await;
    w.write_all(b"{\"type\":\"hello\",\"protocol\":1,\"version\":\"t\"}\n")
        .await
        .unwrap();
    for (line, want) in [
        (&b"not json\n"[..], r#""type":"error""#),
        (b"[1,2,3]\n", r#""type":"error""#),
        (
            b"{\"type\":\"cmd\",\"id\":5,\"cmd\":{\"name\":\"rm_rf\",\"path\":\"/\"}}\n",
            r#""id":5,"ok":false"#,
        ),
        (
            b"{\"type\":\"cmd\",\"id\":6,\"cmd\":{\"name\":\"set_host_enabled\",\"on\":\"yes\"}}\n",
            r#""id":6,"ok":false"#,
        ),
        (
            b"{\"type\":\"cmd\",\"id\":7,\"cmd\":{\"name\":\"regenerate_pairing_code\"}}\n",
            r#""id":7,"ok":false"#,
        ),
        (
            b"{\"type\":\"cmd\",\"id\":8,\"cmd\":{\"name\":\"revoke\",\"peer_id\":\"a\\nb\"}}\n",
            r#""id":8,"ok":false"#,
        ),
        (
            b"{\"type\":\"cmd\",\"id\":9,\"cmd\":{\"name\":\"import_identity\",\"host_key\":\"zz\"}}\n",
            r#""id":9,"ok":false"#,
        ),
    ] {
        w.write_all(line).await.unwrap();
        let l = next_non_state(&mut r).await.unwrap();
        assert!(l.contains(want), "{} → {l}", String::from_utf8_lossy(line));
    }
    // 坏导入没有写任何文件。
    assert!(vv_agent::host_identity_is_blank(&svc_dir.0));
    // 一行太长：回一句错误并断开这一个连接。
    let big = vec![b'x'; host_ipc::MAX_LINE + 10];
    let _ = w.write_all(&big).await;
    let l = next_non_state(&mut r).await.unwrap();
    assert!(l.contains(r#""type":"error""#), "{l}");
    assert!(next_non_state(&mut r).await.is_none(), "随后断开");

    // 服务照常：新的连接可以用。
    let mut c = Conn::open(&addr).await.unwrap();
    assert!(c.blank_identity);
    let st = c.next_state().await.unwrap();
    assert_eq!(st.host.phase, HostPhase::Off);
    let v = c.call(Command::JoinCode, |_| {}).await.unwrap();
    assert!(v.value.unwrap().as_str().unwrap().starts_with("VV1"));
    // 同一个地址不能再起第二个服务。
    let mut cfg = CoreConfig::new(svc_dir.0.clone());
    cfg.host_service = true;
    let other = Core::new(tokio::runtime::Handle::current(), cfg);
    assert!(
        host_ipc::serve(other, &addr, &IpcSecurity::default())
            .await
            .is_err()
    );
    // shutdown 命令。
    let mut c2 = Conn::open(&addr).await.unwrap();
    c2.call(Command::Shutdown, |_| {}).await.unwrap();
    let mut s = svc;
    tokio::time::timeout(
        Duration::from_secs(5),
        s.svc.as_mut().unwrap().shutdown_requested(),
    )
    .await
    .expect("收到 shutdown");
    s.stop().await;
}

/// 导出日志：后台进程按完整安装的布局（数据目录是 `<根>/data`）把它的日志、Sunshine 的日志和服务日志打包到
/// `<根>/exports`，不收密钥类文件；界面这边的“导出日志”把它复制到自己的导出文件夹里。命令没有任何路径参数。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn export_logs_over_the_channel() {
    let root = TempDir::new("ex");
    let svc_root = root.0.join("vvremote");
    let svc_dir = svc_root.join("data");
    let ui_dir = root.0.join("ui");
    std::fs::create_dir_all(svc_dir.join("logs")).unwrap();
    std::fs::create_dir_all(svc_dir.join("sunshine")).unwrap();
    std::fs::create_dir_all(svc_root.join("logs")).unwrap();
    std::fs::create_dir_all(&ui_dir).unwrap();
    std::fs::write(svc_dir.join("logs/vvremote.log"), "后台进程的日志\n").unwrap();
    std::fs::write(svc_dir.join("sunshine/sunshine.log"), "sunshine 的日志\n").unwrap();
    // 密钥类文件：不能进压缩包。
    std::fs::write(svc_dir.join("sunshine/cakey.pem"), "SECRET-KEY").unwrap();
    std::fs::write(svc_dir.join("host.key"), "SECRET-HOST").unwrap();
    std::fs::write(svc_root.join("logs/service.log"), "服务的日志\n").unwrap();
    let addr = IpcAddr::parse(&root.0.join("h.sock").display().to_string());
    let svc = Service::start(&svc_dir, random_base(), &addr).await;

    // 1. 直接经通道：回答里是压缩包的位置，在固定的 exports 文件夹里。
    let mut c = Conn::open(&addr).await.unwrap();
    assert!(
        c.features
            .iter()
            .any(|f| f == host_ipc::FEATURE_EXPORT_LOGS),
        "招呼里声明了导出日志：{:?}",
        c.features
    );
    let v = c
        .call_timeout(Command::ExportLogs, Duration::from_secs(60), |_| {})
        .await
        .unwrap()
        .value
        .unwrap();
    let zip = host_ipc::accept_service_export(&v, Some(&svc_root.join("exports"))).unwrap();
    assert_eq!(zip.parent().unwrap(), svc_root.join("exports"));
    let names = zip_names(&zip);
    for want in [
        "logs/vvremote.log",
        "sunshine/sunshine.log",
        "service/service.log",
        "说明.txt",
    ] {
        assert!(names.iter().any(|n| n == want), "缺 {want}：{names:?}");
    }
    let all = zip_text(&zip);
    assert!(!all.contains("SECRET"), "不能收密钥类文件");
    // 别的位置不认。
    assert!(host_ipc::accept_service_export(&v, Some(&root.0)).is_err());
    assert!(
        host_ipc::accept_service_export(&serde_json::json!({"zip": "/etc/passwd"}), None).is_err()
    );

    // 2. 界面的“导出日志”：两份放在一起。
    let ui = ui_core(&ui_dir, &addr);
    wait_for(&ui, 10, "连上后台服务", connected).await;
    ui.export_logs();
    let st = wait_for(&ui, 60, "导出完成", |s| {
        matches!(
            s.log_export,
            Some(vv_desktop::core::state::LogExport::Done { .. })
                | Some(vv_desktop::core::state::LogExport::Failed(_))
        )
    })
    .await;
    match st.log_export {
        Some(vv_desktop::core::state::LogExport::Done {
            zip,
            folder,
            service_zip,
            note,
        }) => {
            assert_eq!(note, None);
            let s = service_zip.expect("后台服务那份");
            assert_eq!(s.parent().unwrap(), folder);
            assert!(
                s.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with("-后台服务.zip")
            );
            assert!(zip_names(&s).iter().any(|n| n == "service/service.log"));
            assert!(zip.exists());
        }
        other => panic!("导出失败：{other:?}"),
    }
    ui.shutdown(Duration::from_secs(5)).await;
    svc.stop().await;
}

fn zip_names(p: &Path) -> Vec<String> {
    let f = std::fs::File::open(p).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    (0..z.len())
        .map(|i| z.by_index(i).unwrap().name().unwrap().to_string())
        .collect()
}

fn zip_text(p: &Path) -> String {
    use std::io::Read;
    let f = std::fs::File::open(p).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut out = String::new();
    for i in 0..z.len() {
        let mut e = z.by_index(i).unwrap();
        let mut s = String::new();
        let _ = e.read_to_string(&mut s);
        out.push_str(&s);
    }
    out
}
