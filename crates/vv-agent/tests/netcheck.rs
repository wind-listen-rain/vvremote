//! 网络情况诊断（NAT 类型、IPv6）的端到端测试：新服务器的第二个反射端点、旧服务器下的降级、
//! 双方经控制通道互报网络情况（旧版本的对方不报，也不影响连接）。
//!
//! 本机回环上没有 NAT，所以这里判断出来的总是“没有 NAT”；对称型/锥形的判断逻辑由
//! `netcheck` 模块里的单元测试覆盖。

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::*;
use vv_agent::rendezvous::{Client, Reflector};
use vv_agent::{
    ControllerEvent, DirectOutlook, Host, HostEvent, NatMapping, NetworkReport, PathMode,
};
use vv_server::{ExtraConfig, ServerConfig};

/// 新版服务器：带第二个反射端点。
async fn new_server() -> vv_server::RunningServer {
    vv_server::start_ext(
        ServerConfig {
            http_bind: "127.0.0.1:0".parse().unwrap(),
            reflect_bind: Some("127.0.0.1:0".parse().unwrap()),
            fail_delay: Duration::from_millis(20),
            ..Default::default()
        },
        ExtraConfig {
            reflect_alt_bind: Some("127.0.0.1:0".parse().unwrap()),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn host_report(ev: &mut vv_agent::HostEvents) -> NetworkReport {
    match wait_host_event(ev, 15, |e| matches!(e, HostEvent::NetworkReport(_))).await {
        HostEvent::NetworkReport(r) => r,
        _ => unreachable!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_advertises_second_reflector() {
    // 测试里的服务器在本机回环地址上，照常判断（正式运行时本机当服务器不判断）。
    vv_agent::allow_loopback_netcheck(true);
    let server = new_server().await;
    let alt = server.reflect_alt_addr.expect("应开启第二反射端点");
    assert_ne!(alt.port(), server.reflect_addr.unwrap().port());
    let client = Client::new(&server.url(), None).await.unwrap();
    let info = client.info().await.unwrap();
    assert_eq!(info.reflect_alt_port, Some(alt.port()));
    assert!(info.reflect_alt_id.is_some());
    assert_ne!(
        info.reflect_alt_id, info.reflect_id,
        "两个反射端点的身份必须不同"
    );
    let r = Reflector::new(&client, &info).unwrap();
    assert_eq!(
        r.alt().unwrap().ip_addrs().next().copied(),
        Some(SocketAddr::new(client.server_ip(), alt.port()))
    );
    // 旧版服务器（start 不开第二反射端点）：info 里没有这两个字段。
    let old = start_server(ServerOpts::default()).await;
    let info = Client::new(&old.url(), None)
        .await
        .unwrap()
        .info()
        .await
        .unwrap();
    assert!(info.reflect_alt_id.is_none() && info.reflect_alt_port.is_none());
}

/// 被控端启动后判断网络情况：新服务器上两次反射都成功、外部地址相同；旧服务器上只有一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_reports_network() {
    // 测试里的服务器在本机回环地址上，照常判断（正式运行时本机当服务器不判断）。
    vv_agent::allow_loopback_netcheck(true);
    for new in [true, false] {
        let server = if new {
            new_server().await
        } else {
            start_server(ServerOpts::default()).await
        };
        let dir = TempDir::new();
        let (host, mut ev) = Host::start(host_cfg(&server.url(), &dir, random_base()))
            .await
            .unwrap();
        let r = host_report(&mut ev).await;
        eprintln!("新服务器={new}：{}；{}", r.details(), r.summary());
        assert!(r.public_addr.is_some(), "{r:?}");
        // 回环地址上没有 NAT：反射看到的 IP 就是访问服务器所用的本机地址。
        assert_eq!(r.nat, NatMapping::None, "{r:?}");
        assert_eq!(r.local_ip, Some(LOCALHOST));
        if new {
            assert_eq!(r.public_addr_alt, r.public_addr, "{r:?}");
        } else {
            assert_eq!(r.public_addr_alt, None);
        }
        assert_eq!(host.network_report(), Some(r));
        host.shutdown().await;
    }
}

/// 双方经控制通道互报网络情况，主控端能给出“双方合起来”的判断。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peers_exchange_network_info() {
    // 测试里的服务器在本机回环地址上，照常判断（正式运行时本机当服务器不判断）。
    vv_agent::allow_loopback_netcheck(true);
    let mut s = setup_with(new_server().await, PathMode::Auto).await;
    let p = match wait_ctl_event(&mut s.ctl_events, 15, |e| {
        matches!(e, ControllerEvent::PeerNetwork(_))
    })
    .await
    {
        ControllerEvent::PeerNetwork(p) => p,
        _ => unreachable!(),
    };
    assert_eq!(p.nat, NatMapping::None);
    // 主控端自己的判断也会出来（可能早于或晚于对方的）。
    for _ in 0..50 {
        if s.ctl.network_report().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (o, text) = s.ctl.direct_outlook().expect("应有直连前景的判断");
    assert_eq!(o, DirectOutlook::Good, "{text}");
    assert_eq!(s.ctl.peer_network(), Some(p));
    // 被控端也收到了主控端的网络情况。
    let e = wait_host_event(&mut s.host_events, 15, |e| {
        matches!(e, HostEvent::PeerNetwork { .. })
    })
    .await;
    let HostEvent::PeerNetwork { network, .. } = e else {
        unreachable!()
    };
    assert_eq!(network.nat, NatMapping::None);
}

/// 旧版本的被控端（不发、也不认识 NetInfo）：照常连上、照常转发，只是主控端不知道对方的网络情况。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_peer_without_net_info_still_works() {
    // 测试里的服务器在本机回环地址上，照常判断（正式运行时本机当服务器不判断）。
    vv_agent::allow_loopback_netcheck(true);
    let server = new_server().await;
    let sunshine = start_fake_sunshine().await;
    let host_dir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &host_dir, sunshine.base);
    hc.legacy_peer = true;
    let (host, _hev) = Host::start(hc).await.unwrap();
    let ctl_dir = TempDir::new();
    let (ctl, _cev, info) = connect(
        ctl_cfg(&server.url(), &ctl_dir),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 10_000).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(ctl.peer_network(), None);
    // 只按本机判断。
    let (_, text) = ctl.direct_outlook().expect("本机的判断应已出来");
    assert!(text.contains("公网地址"), "{text}");
    ctl.shutdown().await;
    host.shutdown().await;
}

/// 在 `[::1]` 上模拟一台 NAT：HTTP（TCP）原样转发；发往两个反射端口的 UDP 包换一个出口端口后
/// 转给 `127.0.0.1` 上的真服务器。`symmetric` 为真时每个目的端口用各自的出口端口（对称型），
/// 否则共用一个（锥形）。客户端用 `http://[::1]:端口` 访问服务器，就相当于在这台 NAT 后面。
async fn fake_nat(server: &vv_server::RunningServer, symmetric: bool) -> String {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    let hp = server.http_addr.port();
    let tcp = TcpListener::bind(("::1", hp))
        .await
        .expect("[::1] 上的同号端口被占用");
    tokio::spawn(async move {
        while let Ok((mut c, _)) = tcp.accept().await {
            tokio::spawn(async move {
                if let Ok(mut s) = TcpStream::connect(("127.0.0.1", hp)).await {
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut s).await;
                }
            });
        }
    });
    let ports = [
        server.reflect_addr.unwrap().port(),
        server.reflect_alt_addr.unwrap().port(),
    ];
    // 服务器端口 → 客户端看到的前端套接字（[::1] 上同号端口）。
    let mut fronts = HashMap::new();
    for p in ports {
        fronts.insert(p, Arc::new(UdpSocket::bind(("::1", p)).await.unwrap()));
    }
    let fronts = Arc::new(fronts);
    // 出口套接字：对称型每个目的端口一个，锥形共用一个。
    let shared = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let mut outs = Vec::new();
    for p in ports {
        let out = if symmetric {
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
        } else {
            shared.clone()
        };
        outs.push((p, out));
    }
    let client: Arc<Mutex<Option<SocketAddr>>> = Default::default();
    // 去程：前端收到的包从对应的出口套接字发给服务器。
    for (p, out) in &outs {
        let (front, out, client) = (fronts[p].clone(), out.clone(), client.clone());
        let dst = SocketAddr::from(([127, 0, 0, 1], *p));
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, src)) = front.recv_from(&mut buf).await {
                *client.lock().unwrap() = Some(src);
                let _ = out.send_to(&buf[..n], dst).await;
            }
        });
    }
    // 回程：出口套接字收到服务器的回复，按回复来自哪个端口，从对应的前端发回客户端。
    let mut distinct: Vec<Arc<UdpSocket>> = Vec::new();
    for (_, out) in outs {
        if !distinct.iter().any(|o| Arc::ptr_eq(o, &out)) {
            distinct.push(out);
        }
    }
    for out in distinct {
        let (fronts, client) = (fronts.clone(), client.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, from)) = out.recv_from(&mut buf).await {
                let c = *client.lock().unwrap();
                if let (Some(f), Some(c)) = (fronts.get(&from.port()), c) {
                    let _ = f.send_to(&buf[..n], c).await;
                }
            }
        });
    }
    format!("http://[::1]:{hp}")
}

/// 在模拟的 NAT 后面判断：对称型能认出来，锥形不会被误判成对称型（两次反射确实走同一个本地端口）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detects_symmetric_and_cone_nat() {
    // 测试里的服务器在本机回环地址上，照常判断（正式运行时本机当服务器不判断）。
    vv_agent::allow_loopback_netcheck(true);
    for symmetric in [true, false] {
        let server = new_server().await;
        let url = fake_nat(&server, symmetric).await;
        let r = vv_agent::check_network(&url).await.unwrap();
        eprintln!(
            "模拟{}：{}",
            if symmetric { "对称型" } else { "锥形" },
            r.details()
        );
        let want = if symmetric {
            NatMapping::EndpointDependent
        } else {
            NatMapping::EndpointIndependent
        };
        assert_eq!(r.nat, want, "{r:?}");
        assert_eq!(r.local_ip, Some("::1".parse().unwrap()));
        assert!(r.public_addr.unwrap().ip().to_canonical().is_loopback());
    }
}
