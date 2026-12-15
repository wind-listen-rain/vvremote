//! “把这台电脑当服务器”（内置服务器）：起停、密钥持久化、端口被占时换端口、本机服务器设置自动指向它、
//! 连接码、用连接码改用别的服务器时关掉内置服务器。

use std::path::PathBuf;
use std::time::Duration;

use vv_desktop::core::builtin_server::{self, Ports, RELAY_PORT_COUNT};
use vv_desktop::core::state::ServerPhase;
use vv_desktop::core::{Core, CoreConfig};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("vv-bs-it-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 找一组空闲的端口（避开默认的 7843，免得和本机上别的服务器冲突）。
fn free_ports() -> Ports {
    let start = 41_000 + (rand::random::<u16>() % 300) * 20;
    builtin_server::find_free_ports(&Ports {
        http: start + RELAY_PORT_COUNT,
        relay: start..=start + RELAY_PORT_COUNT - 1,
    })
    .expect("找不到空闲端口")
}

fn core_in(dir: &TempDir, ports: &Ports) -> Core {
    let core = Core::new(
        tokio::runtime::Handle::current(),
        CoreConfig::new(dir.0.clone()),
    );
    let mut s = core.settings();
    s.builtin_server.port = ports.http;
    s.builtin_server.relay_start = *ports.relay.start();
    core.save_settings(s).unwrap();
    core
}

async fn wait_phase(core: &Core, want: fn(&ServerPhase) -> bool, what: &str) -> ServerPhase {
    for _ in 0..150 {
        let p = core.state().builtin.phase;
        if want(&p) {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("等不到内置服务器{what}：{:?}", core.state().builtin.phase);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_stop_keys_and_join_code() {
    let dir = TempDir::new();
    let ports = free_ports();
    let core = core_in(&dir, &ports);

    core.set_builtin_server(true).unwrap();
    wait_phase(&core, |p| matches!(p, ServerPhase::Running), "运行").await;
    let s = core.settings();
    let key_file = builtin_server::server_dir(&dir.0).join(builtin_server::ACCESS_KEY_FILE);
    let key = std::fs::read_to_string(&key_file).unwrap();
    assert!(s.builtin_server.enabled);
    assert_eq!(s.servers(), vec![builtin_server::local_url(ports.http)]);
    assert_eq!(s.access_key, key.trim());

    // 本机用 127.0.0.1 加密钥能连上；服务器告诉的候选地址就是界面上显示的。
    let (check, picked) = vv_agent::check_servers(&s.servers(), Some(&s.access_key))
        .await
        .unwrap();
    assert!(check.relay && check.reflect);
    let st = core.state();
    assert_eq!(picked.info.addresses, st.builtin.addresses);
    // 第二个反射端点用中转端口段的最后一个。
    assert_eq!(picked.info.reflect_alt_port, Some(*ports.relay.end()));
    // 密钥不对：拒绝。
    assert!(matches!(
        vv_agent::check_servers(&s.servers(), Some("wrong")).await,
        Err(vv_agent::Error::AccessDenied)
    ));

    // 连接码：有地址时能生成，里面是候选地址和密钥，不含 127.0.0.1。
    if !st.builtin.addresses.is_empty() {
        let code = core.join_code().unwrap();
        let c = vv_proto::joincode::decode(&code).unwrap();
        assert_eq!(c.servers, st.builtin.addresses);
        assert_eq!(c.access_key.as_deref(), Some(key.trim()));
        assert!(!code.contains("127.0.0.1"));
    }

    // 关掉：端口放开；设置里记住“关着”。
    core.set_builtin_server(false).unwrap();
    wait_phase(&core, |p| matches!(p, ServerPhase::Off), "关闭").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        builtin_server::check_ports(&ports).is_ok(),
        "端口应该已放开"
    );
    assert!(!core.settings().builtin_server.enabled);
    // 本机的服务器设置原来指着自己（127.0.0.1）：清空，等用户另选（不再每隔几秒去连已经关掉的服务器）。
    let off = core.settings();
    assert!(off.servers().is_empty(), "{:?}", off.servers());
    assert!(off.access_key.is_empty());

    // 再打开：密钥和令牌密钥不变（文件里的）。
    let secret_file = builtin_server::server_dir(&dir.0).join(builtin_server::SECRET_FILE);
    let secret = std::fs::read(&secret_file).unwrap();
    core.set_builtin_server(true).unwrap();
    wait_phase(&core, |p| matches!(p, ServerPhase::Running), "再次运行").await;
    assert_eq!(std::fs::read_to_string(&key_file).unwrap(), key);
    assert_eq!(std::fs::read(&secret_file).unwrap(), secret);
    // 重新读设置文件（模拟程序重启）：开关、端口、地址都还在。
    let again = Core::new(
        tokio::runtime::Handle::current(),
        CoreConfig::new(dir.0.clone()),
    );
    let s2 = again.settings();
    assert!(s2.builtin_server.enabled);
    assert_eq!(s2.builtin_server.port, ports.http);
    assert_eq!(s2.servers(), vec![builtin_server::local_url(ports.http)]);

    // 用别人的连接码：内置服务器关掉，服务器设置换成连接码里的。
    let other = vv_proto::joincode::encode(&vv_proto::joincode::JoinCode {
        servers: vec![
            "http://192.168.1.77:7843".into(),
            "http://[2001:db8::77]:7843".into(),
        ],
        access_key: Some("k".into()),
        name: Some("客厅电脑".into()),
    })
    .unwrap();
    let c = core.apply_join_code(&format!("  “{other}” ")).unwrap();
    assert_eq!(c.name.as_deref(), Some("客厅电脑"));
    wait_phase(
        &core,
        |p| matches!(p, ServerPhase::Off),
        "因改用连接码而关闭",
    )
    .await;
    let s3 = core.settings();
    assert!(!s3.builtin_server.enabled);
    assert_eq!(
        s3.servers(),
        vec![
            "http://192.168.1.77:7843".to_string(),
            "http://[2001:db8::77]:7843".to_string()
        ]
    );
    assert_eq!(
        (s3.access_key.as_str(), s3.server_name.as_str()),
        ("k", "客厅电脑")
    );
    // 不是连接码：给出原因，设置不变。
    assert!(
        core.apply_join_code("http://1.2.3.4")
            .unwrap_err()
            .contains("连接码")
    );
    core.shutdown(Duration::from_secs(5)).await;
}

/// 关掉内置服务器后还没选新服务器：“允许控制本机”停在“还没有选服务器”，选好后自动重新打开。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_waits_for_a_server_and_resumes() {
    use vv_desktop::core::state::HostPhase;
    let dir = TempDir::new();
    let ports = free_ports();
    let mut cfg = CoreConfig::new(dir.0.clone());
    // 不让它真的去启动画面服务：给一个不存在的程序（重新打开后会停在“找不到画面服务”之类）。
    cfg.sunshine_program = Some(dir.0.join("没有这个程序"));
    let core = Core::new(tokio::runtime::Handle::current(), cfg);
    let mut s = core.settings();
    s.builtin_server.port = ports.http;
    s.builtin_server.relay_start = *ports.relay.start();
    core.save_settings(s).unwrap();
    core.set_builtin_server(true).unwrap();
    wait_phase(&core, |p| matches!(p, ServerPhase::Running), "运行").await;
    core.set_builtin_server(false).unwrap();

    let phase = |core: &Core| core.state().host.phase;
    core.start_host_without_remembering();
    for _ in 0..50 {
        if matches!(phase(&core), HostPhase::Failed(_)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let HostPhase::Failed(msg) = phase(&core) else {
        panic!("{:?}", phase(&core))
    };
    assert!(msg.contains("还没有选服务器"), "{msg}");

    // 选好服务器（这里随便填一个）：自动重新打开，不再停在“还没有选服务器”。
    let mut s = core.settings();
    s.set_servers(&["http://192.168.1.77:7843".into()]);
    core.save_settings(s).unwrap();
    let mut resumed = false;
    for _ in 0..50 {
        match phase(&core) {
            HostPhase::Failed(m) if m.contains("还没有选服务器") => {}
            _ => {
                resumed = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(resumed, "{:?}", phase(&core));
    core.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_port_then_switch() {
    let dir = TempDir::new();
    let ports = free_ports();
    // 别的程序占着这个端口。
    let hold = std::net::TcpListener::bind(("0.0.0.0", ports.http)).unwrap();
    let core = core_in(&dir, &ports);
    core.set_builtin_server(true).unwrap();
    let phase = wait_phase(&core, |p| matches!(p, ServerPhase::Failed(_)), "失败").await;
    let ServerPhase::Failed(msg) = phase else {
        unreachable!()
    };
    assert!(
        msg.contains("别的程序") && msg.contains("自动换一个"),
        "{msg}"
    );
    assert!(core.state().builtin.port_busy);
    // 换一个端口：服务器起来，本机的服务器地址跟着换。
    let port = core.builtin_use_free_ports().unwrap();
    assert_ne!(port, ports.http);
    wait_phase(&core, |p| matches!(p, ServerPhase::Running), "换端口后运行").await;
    let s = core.settings();
    assert_eq!(s.builtin_server.port, port);
    assert_eq!(s.servers(), vec![builtin_server::local_url(port)]);
    vv_agent::check_servers(&s.servers(), Some(&s.access_key))
        .await
        .unwrap();
    drop(hold);
    core.shutdown(Duration::from_secs(5)).await;
    // 收尾时内置服务器也关掉了。
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(builtin_server::check_ports(&Ports::from_settings(&s.builtin_server)).is_ok());
}
