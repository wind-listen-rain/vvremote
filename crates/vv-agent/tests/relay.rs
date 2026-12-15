//! UDP 端口对中转与会合服务器访问密钥。

mod common;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use iroh::{EndpointAddr, SecretKey};
use tokio::net::UdpSocket;
use vv_agent::rendezvous::Client;
use vv_agent::{ControllerEvent, Error, Host, HostEvent, PathKind, PathMode, TransportOptions};
use vv_proto::api::{LookupRequest, PollRequest, RegisterRequest};
use vv_proto::{auth, ports};

fn relay_bytes(s: &vv_server::RunningServer) -> u64 {
    s.relay()
        .unwrap()
        .stats()
        .forwarded_bytes
        .load(Ordering::Relaxed)
}

/// 两端都设 `--path relay`：TCP 和 UDP 回显都经过中转，统计行标注“中转”。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_path_carries_tcp_and_udp() {
    let server = start_server(ServerOpts {
        relay: Some(relay_cfg("127.0.0.1")),
        ..Default::default()
    })
    .await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.path_mode = PathMode::Relay;
    let (host, mut hev) = Host::start(hc).await.unwrap();
    let cdir = TempDir::new();
    let mut cc = ctl_cfg(&server.url(), &cdir);
    cc.path_mode = PathMode::Relay;
    cc.stats_interval = Some(Duration::from_millis(300));
    let (_ctl, mut cev, info) = connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    let path = info.path.clone().expect("应有路径");
    assert_eq!(path.kind, PathKind::Relay, "{path}");
    let before = relay_bytes(&server);
    for hp in ports::tcp_ports(sunshine.base) {
        tcp_echo(info.local_addr(hp).unwrap(), 100_000).await;
    }
    let got = udp_echo(
        info.local_addr(ports::udp_ports(sunshine.base)[0]).unwrap(),
        1040,
        200,
    )
    .await;
    assert!(got >= 190, "只收到 {got}/200");
    let moved = relay_bytes(&server) - before;
    // 3×100 KB TCP 往返 + 200×1040 字节 UDP 往返，至少 1 MB 经过中转。
    assert!(moved > 1_000_000, "经过中转的字节数只有 {moved}");
    // 统计行标注为“中转”。
    let e = wait_ctl_event(&mut cev, 5, |e| matches!(e, ControllerEvent::Stats(_))).await;
    let ControllerEvent::Stats(s) = e else {
        unreachable!()
    };
    assert!(s.line.contains("中转"), "{}", s.line);
    assert!(!s.line.contains("直连"), "{}", s.line);
    assert!(s.paths.iter().all(|p| p.kind == PathKind::Relay));
    // 被控端看到的也是中转。
    let e = wait_host_event(&mut hev, 5, |e| {
        matches!(e, HostEvent::ControllerConnected { .. })
    })
    .await;
    let HostEvent::ControllerConnected { path, .. } = e else {
        unreachable!()
    };
    assert_eq!(path.unwrap().kind, PathKind::Relay);
}

/// 默认策略下直连可用时用直连（中转虽然分配了，也只是备用）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_prefers_direct_when_available() {
    let server = start_server(ServerOpts {
        relay: Some(relay_cfg("127.0.0.1")),
        ..Default::default()
    })
    .await;
    let mut s = setup_with(server, PathMode::Auto).await;
    assert_eq!(
        s.server
            .relay()
            .unwrap()
            .stats()
            .sessions_created
            .load(Ordering::Relaxed),
        1,
        "auto 模式应申请中转作为候选"
    );
    // 等路径稳定（中转路径若先通，打洞成功后会切到直连）。
    tokio::time::sleep(Duration::from_secs(2)).await;
    tcp_echo(s.info.local_addr(s.sunshine.base).unwrap(), 50_000).await;
    let mut last = s.info.path.clone().unwrap();
    while let Some(e) = s.ctl_events.try_recv() {
        if let ControllerEvent::PathChanged(p) = e {
            last = p;
        }
    }
    assert_eq!(last.kind, PathKind::Direct, "{last}");
}

/// 直连不可能（被控端只有 IPv6、主控端只有 IPv4）时，默认策略自动走中转。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_uses_relay_when_direct_is_impossible() {
    let server = start_server(ServerOpts {
        http_bind: "[::]:0".parse().unwrap(),
        relay: Some(relay_cfg("::")),
        ..Default::default()
    })
    .await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&url_with_host(&server, "[::1]"), &hdir, sunshine.base);
    hc.transport = TransportOptions {
        bind: Some("[::1]:0".parse().unwrap()),
        ..transport()
    };
    let (host, _hev) = Host::start(hc).await.unwrap();
    let cdir = TempDir::new();
    let mut cc = ctl_cfg(&url_with_host(&server, "127.0.0.1"), &cdir);
    cc.transport = TransportOptions {
        bind: Some("127.0.0.1:0".parse().unwrap()),
        ..transport()
    };
    let (_ctl, _cev, info) = connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    assert_eq!(info.path.as_ref().unwrap().kind, PathKind::Relay);
    tokio::time::sleep(Duration::from_secs(2)).await;
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 100_000).await;
    let got = udp_echo(
        info.local_addr(ports::udp_ports(sunshine.base)[0]).unwrap(),
        1040,
        100,
    )
    .await;
    assert!(got >= 95, "只收到 {got}/100");
    assert!(relay_bytes(&server) > 200_000);
}

fn fake_addr() -> EndpointAddr {
    EndpointAddr::new(SecretKey::generate().public())
        .with_ip_addr(SocketAddr::from(([127, 0, 0, 1], 9)))
}

/// 中转只接受与 HTTP 请求同一源 IP 的包；会话空闲后结束并归还端口；会话数有上限。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_checks_source_ip_expires_and_is_bounded() {
    let mut rc = relay_cfg("::");
    rc.idle_timeout = Duration::from_secs(1);
    rc.max_sessions = 1;
    let server = start_server(ServerOpts {
        http_bind: "[::]:0".parse().unwrap(),
        reflect: false,
        relay: Some(rc),
        ..Default::default()
    })
    .await;
    // 被控端从 127.0.0.1 注册，主控端从 ::1 查询。
    let host_client = Client::new(&url_with_host(&server, "127.0.0.1"), None)
        .await
        .unwrap();
    let ctl_client = Client::new(&url_with_host(&server, "[::1]"), None)
        .await
        .unwrap();
    let haddr = fake_addr();
    let reg = host_client
        .register(&RegisterRequest {
            addr: haddr.clone(),
            base_port: 47989,
            code: None,
            token: None,
        })
        .await
        .unwrap();
    let lookup = |relay: bool| LookupRequest {
        code: reg.code.clone(),
        controller_addr: Some(fake_addr()),
        relay,
    };
    let resp = ctl_client.lookup(&lookup(true)).await.unwrap();
    let x = resp.relay_port.expect("应分配中转");
    let poll = host_client
        .poll(&PollRequest {
            code: reg.code.clone(),
            token: reg.token.clone(),
            addr: haddr.clone(),
            base_port: 47989,
            wait_secs: 0,
        })
        .await
        .unwrap()
        .unwrap();
    let y = poll.punches[0].relay_port.expect("被控端应拿到中转端口");
    let relay = server.relay().unwrap();
    assert_eq!(relay.active_sessions(), 1);
    assert_eq!(relay.ports_in_use(), 2);
    // 会话已满：第二次查询照常回答，但不再分配。
    assert_eq!(
        ctl_client.lookup(&lookup(true)).await.unwrap().relay_port,
        None
    );

    let v4 = |p| SocketAddr::from(([127, 0, 0, 1], p));
    let v6 = |p| SocketAddr::new("::1".parse().unwrap(), p);
    let host_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let ctl_sock = UdpSocket::bind("[::1]:0").await.unwrap();
    let wrong_v4 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let wrong_v6 = UdpSocket::bind("[::1]:0").await.unwrap();
    let st = relay.stats();
    // 源 IP 不对的包被拒绝：往 X 发的必须来自 ::1，往 Y 发的必须来自 127.0.0.1。
    wrong_v4.send_to(b"bad", v4(x)).await.unwrap();
    wrong_v6.send_to(b"bad", v6(y)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(st.rejected_source.load(Ordering::Relaxed), 2);
    assert_eq!(st.forwarded_packets.load(Ordering::Relaxed), 0);
    // 正确的来源：先锁定两边，再互相转发。
    host_sock.send_to(b"h0", v4(y)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    ctl_sock.send_to(b"c1", v6(x)).await.unwrap();
    let mut buf = [0u8; 64];
    let (n, from) = tokio::time::timeout(Duration::from_secs(2), host_sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf[..n], b"c1");
    assert_eq!(from.port(), y);
    host_sock.send_to(b"h1", v4(y)).await.unwrap();
    let (n, from) = tokio::time::timeout(Duration::from_secs(2), ctl_sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf[..n], b"h1");
    assert_eq!(from.port(), x);
    // 被拒绝的包不会被转给对面。
    wrong_v4.send_to(b"bad2", v4(x)).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), host_sock.recv_from(&mut buf))
            .await
            .is_err(),
        "源 IP 不对的包不应被转发"
    );
    // 空闲 1 秒后会话结束，端口归还，又可以分配了。
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert_eq!(relay.active_sessions(), 0);
    assert_eq!(relay.ports_in_use(), 0);
    assert!(st.sessions_expired.load(Ordering::Relaxed) >= 1);
    assert!(
        ctl_client
            .lookup(&lookup(true))
            .await
            .unwrap()
            .relay_port
            .is_some()
    );
}

/// 只走中转但服务器没开中转：明确报错。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_mode_without_server_relay_is_an_error() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let (host, _hev) = Host::start(host_cfg(&server.url(), &hdir, sunshine.base))
        .await
        .unwrap();
    let cdir = TempDir::new();
    let mut cc = ctl_cfg(&server.url(), &cdir);
    cc.path_mode = PathMode::Relay;
    let (_c, mut ev) =
        vv_agent::Controller::start(cc, &host.device_code(), Some(&host.pairing_code()));
    assert_eq!(
        ev.wait_connected().await.unwrap_err(),
        Error::RelayUnavailable
    );
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// 访问密钥：缺失、错误、重放、过期一律被拒；正确的密钥可以完整走通配对与隧道。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn access_key_is_enforced() {
    let server = start_server(ServerOpts {
        access_key: Some("正确的密钥".into()),
        ..Default::default()
    })
    .await;
    let req = RegisterRequest {
        addr: fake_addr(),
        base_port: 47989,
        code: None,
        token: None,
    };
    // 缺失。
    let c = Client::new(&server.url(), None).await.unwrap();
    assert_eq!(c.register(&req).await.unwrap_err(), Error::AccessDenied);
    assert_eq!(
        c.lookup(&LookupRequest {
            code: "123456789".into(),
            controller_addr: None,
            relay: true
        })
        .await
        .unwrap_err(),
        Error::AccessDenied
    );
    // 错误。
    let c = Client::new(&server.url(), Some("错误的密钥"))
        .await
        .unwrap();
    assert_eq!(c.register(&req).await.unwrap_err(), Error::AccessDenied);
    // 正确。
    let c = Client::new(&server.url(), Some("正确的密钥"))
        .await
        .unwrap();
    assert!(c.register(&req).await.is_ok());
    // /v1/info 不需要密钥。
    assert!(
        Client::new(&server.url(), None)
            .await
            .unwrap()
            .info()
            .await
            .is_ok()
    );

    // 手工构造请求：同一个请求发两次（重放），第二次被拒；时间戳过期也被拒。
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let body = serde_json::to_vec(&req).unwrap();
    let key = auth::derive_key("正确的密钥");
    let send = |time: u64, nonce: String| {
        let mac = auth::sign(&key, "POST", "/v1/host/register", time, &nonce, &body);
        http.post(format!("{}/v1/host/register", server.url()))
            .header("content-type", "application/json")
            .header(auth::HDR_TIME, time.to_string())
            .header(auth::HDR_NONCE, nonce)
            .header(auth::HDR_MAC, mac)
            .body(body.clone())
            .send()
    };
    let nonce = "00112233445566778899aabbccddeeff".to_string();
    let t = now_unix();
    assert_eq!(send(t, nonce.clone()).await.unwrap().status(), 200);
    let r = send(t, nonce.clone()).await.unwrap();
    assert_eq!(r.status(), 401, "重放应被拒绝");
    let msg: vv_proto::api::ErrorResponse = r.json().await.unwrap();
    assert_eq!(msg.error, auth::ACCESS_DENIED_MSG);
    let r = send(
        t - auth::MAX_SKEW_SECS - 60,
        "ffeeddccbbaa99887766554433221100".into(),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 401, "过期的时间戳应被拒绝");
    // 篡改请求体（MAC 不再匹配）。
    let mac = auth::sign(
        &key,
        "POST",
        "/v1/host/register",
        t,
        "0123456789abcdef0123456789abcdef",
        &body,
    );
    let r = http
        .post(format!("{}/v1/host/register", server.url()))
        .header("content-type", "application/json")
        .header(auth::HDR_TIME, t.to_string())
        .header(auth::HDR_NONCE, "0123456789abcdef0123456789abcdef")
        .header(auth::HDR_MAC, mac)
        .body(b"{}".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // 两端都带正确的密钥：完整走通。
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.access_key = Some("正确的密钥".into());
    let (host, _hev) = Host::start(hc).await.unwrap();
    let cdir = TempDir::new();
    let mut cc = ctl_cfg(&server.url(), &cdir);
    cc.access_key = Some("正确的密钥".into());
    let (_ctl, _cev, info) =
        connect(cc.clone(), &host.device_code(), Some(&host.pairing_code())).await;
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 1000).await;
    // 被控端没带密钥：启动失败。
    let hdir2 = TempDir::new();
    let e = Host::start(host_cfg(&server.url(), &hdir2, sunshine.base))
        .await
        .unwrap_err();
    assert_eq!(e, Error::AccessDenied);
    // 主控端没带密钥：失败。
    cc.access_key = None;
    let (_c, mut ev) = vv_agent::Controller::start(cc, &host.device_code(), None);
    assert_eq!(ev.wait_connected().await.unwrap_err(), Error::AccessDenied);
}
