//! 一台服务器有多个候选地址时的选择：第一个不通时用第二个、都通时按顺序优先、全都不通时报错、
//! 用着用着第一个不通了自动换；以及服务器在 `/v1/info` 里告诉的候选地址（新字段）。

mod common;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use vv_agent::{
    ControllerEvent, Error, Host, HostEvent, PickOptions, pick_server_with, server_list,
};
use vv_server::{ExtraConfig, ServerConfig};

/// 一个已经关掉的本机端口（连上去立刻被拒绝）。
async fn dead_url() -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    drop(l);
    format!("http://{a}")
}

/// 接受连接但永远不回答（像一个在别的网络里、包被丢掉的地址）。
async fn silent_url() -> (String, tokio::task::JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    let h = tokio::spawn(async move {
        let mut keep = Vec::new();
        while let Ok((s, _)) = l.accept().await {
            keep.push(s);
        }
    });
    (format!("http://{a}"), h)
}

/// 回答 `/v1/info` 之前先等 `delay` 的假服务器。
async fn slow_info_url(
    delay: Duration,
    version: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    let h = tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                tokio::time::sleep(delay).await;
                let body = format!(
                    r#"{{"version":"{version}","reflect_id":null,"reflect_port":null,"relay":false}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{a}"), h)
}

/// 一个可以随时关掉的 TCP 转发（把 `127.0.0.1:随机端口` 转到 `target`）。关掉时连已有的连接一起断。
struct Proxy {
    url: String,
    tasks: JoinSet<()>,
}

impl Proxy {
    async fn start(target: SocketAddr) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut conns = JoinSet::new();
            while let Ok((mut a, _)) = l.accept().await {
                conns.spawn(async move {
                    if let Ok(mut b) = TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                    }
                });
            }
        });
        Self { url, tasks }
    }

    fn kill(&mut self) {
        self.tasks.abort_all();
    }
}

fn fast() -> PickOptions {
    PickOptions {
        per_try: Duration::from_millis(1500),
        grace: Duration::from_millis(300),
    }
}

#[test]
fn candidate_list_rules() {
    let c = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(server_list("http://a:1", &[]), c(&["http://a:1"]));
    assert_eq!(
        server_list(
            "http://a:1",
            &c(&["http://b:1", " ", "http://b:1", "http://c:1"])
        ),
        c(&["http://b:1", "http://c:1"])
    );
    assert_eq!(server_list(" ", &c(&["", " "])), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_dead_second_used() {
    let server = start_server(ServerOpts::default()).await;
    let list = vec![dead_url().await, server.url()];
    let p = pick_server_with(&list, None, fast()).await.unwrap();
    assert_eq!(p.index, 1);
    assert_eq!(p.url, server.url());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_silent_second_used_after_timeout() {
    let server = start_server(ServerOpts::default()).await;
    let (silent, h) = silent_url().await;
    let list = vec![silent, server.url()];
    let t = Instant::now();
    let p = pick_server_with(&list, None, fast()).await.unwrap();
    // 第一个一直没回答：等 grace 之后用第二个，不用等满 per_try。
    assert_eq!(p.index, 1);
    assert!(
        t.elapsed() < Duration::from_millis(1200),
        "{:?}",
        t.elapsed()
    );
    h.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn earlier_candidate_preferred() {
    let a = start_server(ServerOpts::default()).await;
    let b = start_server(ServerOpts::default()).await;
    // 两个都很快：用第一个。
    let p = pick_server_with(&[a.url(), b.url()], None, fast())
        .await
        .unwrap();
    assert_eq!(p.index, 0);
    // 第一个稍慢（在 grace 之内）：仍然用第一个。
    let (slow, h) = slow_info_url(Duration::from_millis(120), "slow").await;
    let p = pick_server_with(&[slow.clone(), b.url()], None, fast())
        .await
        .unwrap();
    assert_eq!((p.index, p.info.version.as_str()), (0, "slow"));
    // 第一个太慢（超过 grace）：用第二个。
    let (slower, h2) = slow_info_url(Duration::from_millis(900), "slower").await;
    let p = pick_server_with(&[slower, b.url()], None, fast())
        .await
        .unwrap();
    assert_eq!(p.index, 1);
    h.abort();
    h2.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_dead_is_a_clear_error() {
    let (silent, h) = silent_url().await;
    let list = vec![
        dead_url().await,
        silent,
        "http://不存在的主机.invalid:7843".into(),
    ];
    let t = Instant::now();
    let e = pick_server_with(&list, None, fast()).await.unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    match e {
        Error::ServerUnreachable(m) => assert!(m.contains("3 个地址都连不上"), "{m}"),
        other => panic!("{other:?}"),
    }
    // 空列表。
    assert!(matches!(
        pick_server_with(&[], None, fast()).await,
        Err(Error::InvalidConfig(_))
    ));
    h.abort();
}

/// 内置服务器那样的启动方式：双栈、带候选地址；`/v1/info` 里有地址，运行中可以改；
/// 本机回环来的请求不算“外网来过”。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn advertised_addresses_and_dual_stack() {
    let server = vv_server::start_ext(
        ServerConfig {
            http_bind: "0.0.0.0:0".parse().unwrap(),
            reflect_bind: Some("0.0.0.0:0".parse().unwrap()),
            access_key: Some("k".into()),
            ..Default::default()
        },
        ExtraConfig {
            dual_stack: true,
            advertised: vec!["http://192.168.1.23:7843".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let url = server.url();
    let p = pick_server_with(std::slice::from_ref(&url), Some("k"), fast())
        .await
        .unwrap();
    assert_eq!(
        p.info.addresses,
        vec!["http://192.168.1.23:7843".to_string()]
    );
    server.set_advertised(vec![
        "http://192.168.1.24:7843".into(),
        "http://[2001:db8::24]:7843".into(),
    ]);
    let p = pick_server_with(std::slice::from_ref(&url), Some("k"), fast())
        .await
        .unwrap();
    assert_eq!(p.info.addresses.len(), 2);
    // 双栈：IPv6 回环也能访问（本机没有 IPv6 时跳过这一步）。
    if std::net::TcpListener::bind("[::1]:0").is_ok() && server.http_addr.is_ipv6() {
        let v6 = url_with_host(&server, "[::1]");
        let p = pick_server_with(&[v6], Some("k"), fast()).await.unwrap();
        assert_eq!(p.info.addresses.len(), 2);
    }
    // 带密钥的请求成功了，但来自本机：不算外网来过。
    let (_c, picked) = vv_agent::check_servers(&[url], Some("k")).await.unwrap();
    assert_eq!(picked.index, 0);
    assert_eq!(server.public_seen(), vv_server::PublicSeen::default());
    server.shutdown().await;
}

/// 被控端：第一个地址不通时用第二个；用着用着第一个（正在用的）断了，自动换到另一个，设备码不变，
/// 主控端照样能用设备码连上。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_picks_and_reselects() {
    let server = start_server(ServerOpts::default()).await;
    let direct = server.url();
    let mut proxy = Proxy::start(server.http_addr).await;

    // 1. 第一个不通：用第二个，事件里说的是第二个。
    let sunshine = start_fake_sunshine().await;
    let dir = TempDir::new();
    let mut hc = host_cfg("http://不用这个:1", &dir, sunshine.base);
    hc.server_candidates = vec![dead_url().await, direct.clone()];
    let (host, mut ev) = Host::start(hc).await.expect("启动被控端");
    match wait_host_event(&mut ev, 10, |e| matches!(e, HostEvent::Server { .. })).await {
        HostEvent::Server { url, addresses } => {
            assert_eq!(url, direct);
            assert!(addresses.is_empty(), "命令行版服务器不告诉候选地址");
        }
        _ => unreachable!(),
    }
    let code = host.device_code();
    host.shutdown().await;

    // 2. 用代理地址（排第一）启动；把代理关掉后，自动换到直连地址，设备码不变。
    let mut hc = host_cfg("http://不用这个:1", &dir, sunshine.base);
    hc.server_candidates = vec![proxy.url.clone(), direct.clone()];
    let (host, mut ev) = Host::start(hc).await.expect("启动被控端");
    match wait_host_event(&mut ev, 10, |e| matches!(e, HostEvent::Server { .. })).await {
        HostEvent::Server { url, .. } => assert_eq!(url, proxy.url),
        _ => unreachable!(),
    }
    assert_eq!(host.device_code(), code, "换候选地址不应换设备码");
    proxy.kill();
    match wait_host_event(&mut ev, 20, |e| matches!(e, HostEvent::Server { .. })).await {
        HostEvent::Server { url, .. } => assert_eq!(url, direct),
        _ => unreachable!(),
    }
    assert_eq!(host.device_code(), code);

    // 3. 主控端：候选地址里第一个不通，照样连上（配对码、隧道）。
    let cdir = TempDir::new();
    let mut cc = ctl_cfg("http://不用这个:1", &cdir);
    cc.server_candidates = vec![dead_url().await, direct.clone()];
    let pcode = host.pairing_code();
    let (ctl, mut cev, info) = connect(cc, &code, Some(&pcode)).await;
    assert!(!info.host_name.is_empty());
    // 连上之前已经发过“选定服务器”的事件（被 connect 读掉了），这里只确认之后不会再换。
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(50), cev.recv()).await {
        assert!(!matches!(e, ControllerEvent::Server { .. }), "不该换服务器");
    }
    ctl.shutdown().await;
    host.shutdown().await;
}
