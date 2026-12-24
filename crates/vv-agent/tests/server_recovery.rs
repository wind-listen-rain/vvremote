//! 会合服务器重启、换 IP、失联之后，两端都要能自己恢复，不用重启“允许控制本机”。

mod common;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use common::*;
use vv_agent::rendezvous::override_host_for_tests;
use vv_agent::{ControllerEvent, Error, Host, HostEvent};
use vv_server::RunningServer;

/// 在同一个地址、用同一份令牌密钥重新启动服务器（刚关掉的端口可能要等一下）。
async fn start_at(addr: SocketAddr, secret: [u8; 32]) -> RunningServer {
    for _ in 0..100 {
        match std::net::TcpListener::bind(addr) {
            Ok(l) => {
                drop(l);
                return start_server(ServerOpts {
                    http_bind: addr,
                    secret,
                    ..Default::default()
                })
                .await;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    panic!("{addr} 一直被占着");
}

async fn wait_reflected(host: &Host, port: u16, secs: u64) {
    let t = Instant::now();
    while host.debug_reflected_port() != port {
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "地址反射没有恢复：{}，应为 {port}",
            host.debug_reflected_port()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 服务器重启后反射端点的身份（和这里的端口）都变了：被控端重新注册后马上按新的重建，设备码不变。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reflection_recovers_after_server_restart() {
    let secret = rand::random();
    let s1 = start_server(ServerOpts {
        secret,
        ..Default::default()
    })
    .await;
    let addr = s1.http_addr;
    let dir = TempDir::new();
    let (host, _ev) = Host::start(host_cfg(&s1.url(), &dir, random_base()))
        .await
        .unwrap();
    let code = host.device_code();
    wait_reflected(&host, s1.reflect_addr.unwrap().port(), 5).await;
    s1.shutdown().await;
    let s2 = start_at(addr, secret).await;
    // 被控端正挂着的那次长轮询最多要 20 秒才结束，之后马上重新注册、重建反射。
    wait_reflected(&host, s2.reflect_addr.unwrap().port(), 35).await;
    assert_eq!(host.device_code(), code);
    host.shutdown().await;
}

/// 服务器用域名，域名换了 IP（动态域名、宽带重拨）：只有这一个地址，被控端和主控端也都会重新解析、连到新的 IP。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_domain_moving_to_a_new_ip() {
    if std::net::TcpListener::bind("[::1]:0").is_err() {
        eprintln!("本机没有 IPv6 回环地址，跳过");
        return;
    }
    const NAME: &str = "moving-server.test";
    let secret = rand::random();
    let s1 = start_server(ServerOpts {
        secret,
        ..Default::default()
    })
    .await;
    let port = s1.http_addr.port();
    override_host_for_tests(NAME, s1.http_addr.ip());
    let url = format!("http://{NAME}:{port}");
    let sunshine = start_fake_sunshine().await;
    let (hdir, cdir) = (TempDir::new(), TempDir::new());
    let (host, mut ev) = Host::start(host_cfg(&url, &hdir, sunshine.base))
        .await
        .unwrap();
    let code = host.device_code();
    let (ctl, mut cev, _) = connect(ctl_cfg(&url, &cdir), &code, Some(&host.pairing_code())).await;
    while ev.try_recv().is_some() {}

    // 旧 IP 上的服务器没了，同一台服务器出现在新的 IP 上，域名指过去。
    s1.shutdown().await;
    let v6: SocketAddr = format!("[::1]:{port}").parse().unwrap();
    let s2 = start_at(v6, secret).await;
    override_host_for_tests(NAME, v6.ip());
    let e = wait_host_event(&mut ev, 30, |e| matches!(e, HostEvent::Server { .. })).await;
    assert!(
        matches!(&e, HostEvent::Server { url: u, .. } if *u == url),
        "{e:?}"
    );
    wait_reflected(&host, s2.reflect_addr.unwrap().port(), 15).await;
    assert_eq!(host.device_code(), code, "还是同一台服务器，设备码不变");

    // 主控端断线重连：先用旧 IP 查询失败，再重新解析。
    host.debug_drop_connections();
    let e = wait_ctl_event(&mut cev, 40, |e| {
        matches!(
            e,
            ControllerEvent::Connected(_) | ControllerEvent::Disconnected { .. }
        )
    })
    .await;
    assert!(
        matches!(&e, ControllerEvent::Connected(i) if i.reconnect),
        "{e:?}"
    );
    ctl.shutdown().await;
    host.shutdown().await;
}

/// 服务器没了约半分钟：说一声“失去联系”；回来后清除。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn losing_and_regaining_contact_is_reported() {
    let secret = rand::random();
    let s1 = start_server(ServerOpts {
        secret,
        ..Default::default()
    })
    .await;
    let addr = s1.http_addr;
    let dir = TempDir::new();
    let (host, mut ev) = Host::start(host_cfg(&s1.url(), &dir, random_base()))
        .await
        .unwrap();
    s1.shutdown().await;
    let t = Instant::now();
    let is_contact = |e: &HostEvent| {
        matches!(
            e,
            HostEvent::ServerContact { .. } | HostEvent::NetworkLogin { .. }
        )
    };
    let e = wait_host_event(&mut ev, 60, is_contact).await;
    assert!(
        matches!(
            &e,
            HostEvent::ServerContact {
                lost: true,
                error: Some(Error::ServerUnreachable(_))
            }
        ),
        "{e:?}"
    );
    assert!(t.elapsed() >= Duration::from_secs(29), "{:?}", t.elapsed());
    let _s2 = start_at(addr, secret).await;
    let e = wait_host_event(&mut ev, 15, is_contact).await;
    assert!(
        matches!(
            e,
            HostEvent::ServerContact {
                lost: false,
                error: None
            }
        ),
        "{e:?}"
    );
    host.shutdown().await;
}
