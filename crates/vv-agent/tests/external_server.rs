//! 新客户端对**单独运行的**会合服务器（例如上一个版本的 vv-server）的兼容性检查。
//!
//! 平时跳过；设置环境变量 `VV_TEST_SERVER_URL`（例如 `http://127.0.0.1:17843`）才运行。
//! 服务器需开启地址反射和 UDP 中转，且在本机回环地址上监听，例如：
//!
//! ```text
//! vv-server --bind 127.0.0.1:17843 --reflect-bind 127.0.0.1:17843 --relay-ports 46000-46049 --secret-file /tmp/x.secret
//! ```

mod common;

use std::time::{Duration, Instant};

use common::*;
use vv_agent::rendezvous::Client;
use vv_agent::{Controller, ControllerEvent, Host, HostEvent, PathMode};

fn url() -> Option<String> {
    let u = std::env::var("VV_TEST_SERVER_URL")
        .ok()
        .filter(|u| !u.is_empty());
    if u.is_none() {
        eprintln!("没有设置 VV_TEST_SERVER_URL，跳过");
    }
    u
}

/// 两端都是新版本，经外部服务器连接：自动模式、只走中转，都能转发数据；网络情况诊断按服务器能力降级。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_clients_work_with_external_server() {
    let Some(url) = url() else { return };
    let info = Client::new(&url, None).await.unwrap().info().await.unwrap();
    eprintln!(
        "服务器版本 {}，中转 {}，第二反射端点 {:?}",
        info.version, info.relay, info.reflect_alt_port
    );
    for mode in [PathMode::Auto, PathMode::Relay] {
        let sunshine = start_fake_sunshine().await;
        let host_dir = TempDir::new();
        let mut hc = host_cfg(&url, &host_dir, sunshine.base);
        hc.path_mode = mode;
        let (host, mut hev) = Host::start(hc).await.expect("启动被控端");
        let ctl_dir = TempDir::new();
        let mut cc = ctl_cfg(&url, &ctl_dir);
        cc.path_mode = mode;
        let (ctl, _cev, ci) = connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
        eprintln!("{mode:?}：已连上，路径 {:?}", ci.path);
        tcp_echo(ci.local_addr(sunshine.base).unwrap(), 50_000).await;
        let udp = ports_udp(sunshine.base);
        let got = udp_echo(ci.local_addr(udp).unwrap(), 1000, 100).await;
        assert!(got >= 95, "UDP 只收到 {got}/100");
        let HostEvent::NetworkReport(r) =
            wait_host_event(&mut hev, 15, |e| matches!(e, HostEvent::NetworkReport(_))).await
        else {
            unreachable!()
        };
        eprintln!("被控端网络情况：{}", r.details());
        assert!(r.public_addr.is_some());
        assert_eq!(r.public_addr_alt.is_some(), info.reflect_alt_port.is_some());
        ctl.shutdown().await;
        host.shutdown().await;
    }
}

/// 被控端重启期间主控端开始连接：新服务器保留打洞请求（很快连上）；旧服务器会清掉它，
/// 靠主控端 5 秒后重新查询补救。两种情况都不能等到 20 秒超时。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_restart_with_external_server() {
    let Some(url) = url() else { return };
    let sunshine = start_fake_sunshine().await;
    let host_dir = TempDir::new();
    let (host, _hev) = Host::start(host_cfg(&url, &host_dir, sunshine.base))
        .await
        .unwrap();
    let ctl_dir = TempDir::new();
    let code = host.device_code();
    let (ctl, _cev, _ci) =
        connect(ctl_cfg(&url, &ctl_dir), &code, Some(&host.pairing_code())).await;
    ctl.shutdown().await;
    host.shutdown().await;

    let t0 = Instant::now();
    let (ctl, mut ev) = Controller::start(ctl_cfg(&url, &ctl_dir), &code, None);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (host, _hev) = Host::start(host_cfg(&url, &host_dir, sunshine.base))
        .await
        .unwrap();
    let e = wait_ctl_event(&mut ev, 25, |e| {
        matches!(
            e,
            ControllerEvent::Connected(_) | ControllerEvent::Disconnected { .. }
        )
    })
    .await;
    let took = t0.elapsed();
    assert!(
        matches!(e, ControllerEvent::Connected(_)),
        "连接失败：{e:?}"
    );
    eprintln!("被控端重启期间开始连接：{:.1} 秒连上", took.as_secs_f64());
    assert!(
        took < Duration::from_secs(9),
        "用了 {:.1} 秒",
        took.as_secs_f64()
    );
    ctl.shutdown().await;
    host.shutdown().await;
}

/// 视频流端口之一（白名单里的 UDP 端口）。
fn ports_udp(base: u16) -> u16 {
    vv_proto::ports::udp_ports(base)[0]
}
