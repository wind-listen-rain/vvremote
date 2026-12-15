//! 隧道转发：TCP（含半关闭）、UDP（含分片）、丢包计数、端口白名单、会合服务器的基本行为。

mod common;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use iroh::{EndpointAddr, SecretKey};
use tokio::net::UdpSocket;
use vv_agent::Error;
use vv_agent::rendezvous::Client;
use vv_agent::tunnel::{OpenTcpError, open_tcp};
use vv_proto::api::{LookupRequest, PollRequest, RegisterRequest};
use vv_proto::frame::{Encoded, TcpStatus, encode};
use vv_proto::ports;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_echo_with_half_close() {
    let s = setup().await;
    for hp in ports::tcp_ports(s.sunshine.base) {
        tcp_echo(s.info.local_addr(hp).unwrap(), 200_000).await;
    }
    assert_eq!(s.host.stats().tcp_total, 3);
}

/// 应用通知“网络可能变了”（安卓上由 Java 层在系统网络回调里调用）：调用无害，之后隧道照常可用，
/// 连接没有断开重连。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn network_changed_notice_is_harmless() {
    let mut s = setup().await;
    for _ in 0..3 {
        s.ctl.network_changed().await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(s.ctl.is_connected());
    let http = s.info.local_addr(s.sunshine.base).unwrap();
    tcp_echo(http, 50_000).await;
    let video = ports::video_port(s.sunshine.base).unwrap();
    let got = udp_echo(s.info.local_addr(video).unwrap(), 1040, 50).await;
    assert!(got >= 48, "{got}");
    // 没有因此断线重连。
    while let Some(e) = s.ctl_events.try_recv() {
        assert!(
            !matches!(
                e,
                vv_agent::ControllerEvent::Reconnecting { .. }
                    | vv_agent::ControllerEvent::Disconnected { .. }
            ),
            "{e:?}"
        );
    }
    s.ctl.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn udp_echo_1040_without_fragmentation() {
    let s = setup().await;
    let hp = ports::udp_ports(s.sunshine.base)[0];
    let got = udp_echo(s.info.local_addr(hp).unwrap(), 1040, 200).await;
    let c = s.ctl.stats();
    let h = s.host.stats();
    assert!(got >= 190, "只收到 {got}/200；主控端 {c:?}；被控端 {h:?}");
    assert_eq!(c.frag_tx, 0);
    assert_eq!(h.frag_tx, 0);
    assert_eq!(h.drop_not_allowed, 0);
    assert_eq!(c.drop_other + h.drop_other, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn udp_echo_1408_with_fragmentation() {
    let s = setup().await;
    let hp = ports::udp_ports(s.sunshine.base)[0];
    let got = udp_echo(s.info.local_addr(hp).unwrap(), 1408, 200).await;
    let c = s.ctl.stats();
    let h = s.host.stats();
    assert!(got >= 190, "只收到 {got}/200；主控端 {c:?}；被控端 {h:?}");
    // 两个方向都必须分片并重组（测试关闭了 MTU 探测，最大数据报约 1150）。
    assert!(
        c.frag_msgs_tx >= 190 && c.frag_tx >= 2 * c.frag_msgs_tx,
        "{c:?}"
    );
    assert!(h.reassembled >= 190);
    assert!(h.frag_msgs_tx >= 190);
    assert!(c.reassembled >= 190);
    assert_eq!(c.drop_too_large + h.drop_too_large, 0);
    assert_eq!(c.drop_other + h.drop_other, 0);
}

/// 一次背靠背发出 400 个 1040 字节的包（约 416 KB，超过默认 256 KB 的数据报发送缓冲区），
/// 模拟高码率下的一帧突发。丢多少都可以，但每一个丢掉的包都必须被某个计数器记下。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn burst_loss_is_fully_accounted() {
    let s = setup().await;
    let hp = ports::udp_ports(s.sunshine.base)[0];
    let local = s.info.local_addr(hp).unwrap();
    let sock = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
    socket2::SockRef::from(&sock)
        .set_recv_buffer_size(4 << 20)
        .unwrap();
    let n = 400u32;
    for i in 0..n {
        let mut p = vec![0u8; 1040];
        p[..4].copy_from_slice(&i.to_be_bytes());
        sock.send_to(&p, local).await.unwrap();
    }
    let mut got = std::collections::HashSet::new();
    let mut buf = vec![0u8; 2048];
    while let Ok(Ok((_, _))) =
        tokio::time::timeout(Duration::from_millis(1500), sock.recv_from(&mut buf)).await
    {
        got.insert(u32::from_be_bytes(buf[..4].try_into().unwrap()));
    }
    let c = s.ctl.stats();
    let h = s.host.stats();
    eprintln!("收到 {}/{n}；主控端 {c:?}；被控端 {h:?}", got.len());
    assert_eq!(c.frag_tx + h.frag_tx, 0);
    let accounted = c.drop_buffer_full
        + h.drop_buffer_full
        + c.drop_other
        + h.drop_other
        + c.drop_too_large
        + h.drop_too_large;
    assert_eq!(got.len() as u64 + accounted, n as u64, "有未被计数的丢包");
}

/// 已信任的主控端也只能访问白名单端口（用它的密钥直接连，绕过主控端的本地端口映射）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn port_outside_allow_list_is_refused() {
    let s = setup().await;
    let key = read_key(&s.ctl_dir, "controller.key");
    let (_ep, conn) = raw_connect(&s.server.url(), &s.host.device_code(), key).await;
    let base = s.sunshine.base;
    for port in [base + 1, base + 2, 22] {
        match open_tcp(&conn, port).await {
            Err(OpenTcpError::Status(TcpStatus::NotAllowed)) => {}
            other => panic!("端口 {port} 应被拒绝，实际：{other:?}"),
        }
    }
    let max = conn.max_datagram_size().unwrap();
    let Encoded::Single(dg) = encode(base + 1, b"hello", max, 0) else {
        panic!()
    };
    for _ in 0..5 {
        conn.send_datagram(dg.clone()).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(s.sunshine.canary_tcp_hits.load(Ordering::SeqCst), 0);
    assert_eq!(s.sunshine.canary_udp_hits.load(Ordering::SeqCst), 0);
    let h = s.host.stats();
    assert_eq!(h.tcp_refused, 3);
    assert!(h.drop_not_allowed >= 1, "{h:?}");
    // 白名单端口仍然正常。
    assert!(open_tcp(&conn, base).await.is_ok());
}

fn dummy_addr() -> EndpointAddr {
    EndpointAddr::new(SecretKey::generate().public())
        .with_ip_addr(SocketAddr::from(([127, 0, 0, 1], 9)))
}

fn lookup_req(code: &str) -> LookupRequest {
    LookupRequest {
        code: code.into(),
        controller_addr: None,
        relay: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_code_is_rejected() {
    let server = start_server(ServerOpts::default()).await;
    let client = Client::new(&server.url(), None).await.unwrap();
    let r = client.lookup(&lookup_req("123456789")).await;
    assert!(matches!(r, Err(Error::DeviceNotFound)), "{r:?}");
    // 主控端也应报错结束。
    let dir = TempDir::new();
    let (_c, mut ev) =
        vv_agent::Controller::start(ctl_cfg(&server.url(), &dir), "123 456 789", None);
    let e = ev.wait_connected().await.expect_err("未知设备码应当失败");
    assert_eq!(e, Error::DeviceNotFound);
    assert!(e.to_string().contains("设备码无效或设备不在线"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_host_looks_the_same_as_unknown() {
    let server = start_server(ServerOpts {
        ttl: Duration::from_secs(1),
        ..Default::default()
    })
    .await;
    let client = Client::new(&server.url(), None).await.unwrap();
    let reg = client
        .register(&RegisterRequest {
            addr: dummy_addr(),
            base_port: 47989,
            code: None,
            token: None,
        })
        .await
        .unwrap();
    assert!(client.lookup(&lookup_req(&reg.code)).await.is_ok());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = client.lookup(&lookup_req(&reg.code)).await;
    assert!(matches!(r, Err(Error::DeviceNotFound)), "{r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_lookups_trigger_rate_limit() {
    let server = start_server(ServerOpts {
        fail_limit: 5,
        ..Default::default()
    })
    .await;
    let client = Client::new(&server.url(), None).await.unwrap();
    let reg = client
        .register(&RegisterRequest {
            addr: dummy_addr(),
            base_port: 47989,
            code: None,
            token: None,
        })
        .await
        .unwrap();
    let wrong = if reg.code == "100000000" {
        "100000001"
    } else {
        "100000000"
    };
    for i in 0..5 {
        let r = client.lookup(&lookup_req(wrong)).await;
        assert!(matches!(r, Err(Error::DeviceNotFound)), "第 {i} 次：{r:?}");
    }
    // 达到上限后，即使设备码正确也被拒绝。
    let r = client.lookup(&lookup_req(&reg.code)).await;
    assert!(matches!(r, Err(Error::RateLimited)), "{r:?}");
}

/// 某台“被控端”的身份；`addr(port)` 生成同一身份、不同 IP 地址的 EndpointAddr。
struct FakeHost(SecretKey);

impl FakeHost {
    fn new() -> Self {
        Self(SecretKey::generate())
    }
    fn addr(&self, port: u16) -> EndpointAddr {
        EndpointAddr::new(self.0.public()).with_ip_addr(SocketAddr::from(([127, 0, 0, 1], port)))
    }
}

async fn register(
    client: &Client,
    addr: EndpointAddr,
    prev: Option<(&str, &str)>,
) -> vv_proto::api::RegisterResponse {
    client
        .register(&RegisterRequest {
            addr,
            base_port: 47989,
            code: prev.map(|p| p.0.to_string()),
            token: prev.map(|p| p.1.to_string()),
        })
        .await
        .unwrap()
}

async fn lookup_addr(client: &Client, code: &str) -> Option<EndpointAddr> {
    client.lookup(&lookup_req(code)).await.ok().map(|r| r.addr)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn code_survives_reregistration() {
    let server = start_server(ServerOpts::default()).await;
    let client = Client::new(&server.url(), None).await.unwrap();
    let host = FakeHost::new();
    let first = register(&client, host.addr(1), None).await;
    // 同一台被控端换了 IP 地址后重新注册，保留设备码，查到新地址。
    let again = register(&client, host.addr(2), Some((&first.code, &first.token))).await;
    assert_eq!(again.code, first.code);
    assert_eq!(lookup_addr(&client, &first.code).await, Some(host.addr(2)));
    // 别人拿着伪造的令牌，抢不走在线的设备码。
    let thief = FakeHost::new();
    let t = register(&client, thief.addr(3), Some((&first.code, &"0".repeat(64)))).await;
    assert_ne!(t.code, first.code);
    // 偷来真令牌但身份不同（令牌绑定了被控端身份），同样抢不走。
    let t2 = register(&client, thief.addr(3), Some((&first.code, &first.token))).await;
    assert_ne!(t2.code, first.code);
    assert_eq!(lookup_addr(&client, &first.code).await, Some(host.addr(2)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forged_token_cannot_claim_unused_or_expired_code() {
    let server = start_server(ServerOpts {
        ttl: Duration::from_secs(1),
        ..Default::default()
    })
    .await;
    let client = Client::new(&server.url(), None).await.unwrap();
    let attacker = FakeHost::new();
    let forged = "ab".repeat(32);
    let r = register(&client, attacker.addr(9), Some(("123456789", &forged))).await;
    assert_ne!(r.code, "123456789");
    let victim = FakeHost::new();
    let v = register(&client, victim.addr(1), None).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(lookup_addr(&client, &v.code).await, None, "应已过期");
    let r = register(&client, attacker.addr(9), Some((&v.code, &forged))).await;
    assert_ne!(r.code, v.code);
    assert_eq!(lookup_addr(&client, &v.code).await, None);
    let back = register(&client, victim.addr(2), Some((&v.code, &v.token))).await;
    assert_eq!(back.code, v.code);
    assert_eq!(lookup_addr(&client, &v.code).await, Some(victim.addr(2)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn genuine_token_survives_server_restart_with_same_secret_file() {
    let path = std::env::temp_dir().join(format!("vv-test-secret-{}", rand::random::<u64>()));
    let secret = vv_server::load_or_create_secret(&path).unwrap();
    let host = FakeHost::new();
    let s1 = start_server(ServerOpts {
        secret,
        ..Default::default()
    })
    .await;
    let reg = register(
        &Client::new(&s1.url(), None).await.unwrap(),
        host.addr(1),
        None,
    )
    .await;
    s1.shutdown().await;

    let secret2 = vv_server::load_or_create_secret(&path).unwrap();
    assert_eq!(secret, secret2);
    let s2 = start_server(ServerOpts {
        secret: secret2,
        ..Default::default()
    })
    .await;
    let c2 = Client::new(&s2.url(), None).await.unwrap();
    let back = register(&c2, host.addr(1), Some((&reg.code, &reg.token))).await;
    assert_eq!(back.code, reg.code);
    assert_eq!(lookup_addr(&c2, &reg.code).await, Some(host.addr(1)));

    let s3 = start_server(ServerOpts::default()).await;
    let c3 = Client::new(&s3.url(), None).await.unwrap();
    let other = register(&c3, host.addr(1), Some((&reg.code, &reg.token))).await;
    assert_ne!(other.code, reg.code);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn punch_requests_are_limited_per_code() {
    let server = start_server(ServerOpts::default()).await;
    let client = Client::new(&server.url(), None).await.unwrap();
    let host = FakeHost::new();
    let reg = register(&client, host.addr(1), None).await;
    for i in 0..10u16 {
        let r = client
            .lookup(&LookupRequest {
                code: reg.code.clone(),
                controller_addr: Some(FakeHost::new().addr(1000 + i)),
                relay: false,
            })
            .await;
        assert!(r.is_ok(), "第 {i} 次查询应当成功");
    }
    let poll = |client: Client, code: String, token: String, addr: EndpointAddr| async move {
        client
            .poll(&PollRequest {
                code,
                token,
                addr,
                base_port: 47989,
                wait_secs: 0,
            })
            .await
            .unwrap()
            .expect("令牌有效")
    };
    let p = poll(
        client.clone(),
        reg.code.clone(),
        reg.token.clone(),
        host.addr(1),
    )
    .await;
    assert_eq!(p.punches.len(), 6);
    client
        .lookup(&LookupRequest {
            code: reg.code.clone(),
            controller_addr: Some(FakeHost::new().addr(2000)),
            relay: false,
        })
        .await
        .unwrap();
    let p = poll(client.clone(), reg.code, reg.token, host.addr(1)).await;
    assert!(p.punches.is_empty());
}
