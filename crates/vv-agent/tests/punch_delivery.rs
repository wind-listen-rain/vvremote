//! 打洞请求的转交不能丢，丢了也要能补救。
//!
//! 被控端要领到打洞请求、反向拨号之后，中转才锁定它那一侧的地址，NAT 后面的被控端也才放行主控端的包；
//! 打洞请求丢了，主控端以前要等满 20 秒超时。这里覆盖：
//! 1. 长轮询被客户端取消后，服务器上不会残留一次“幽灵轮询”把随后的打洞请求领走；
//! 2. 被控端重新注册（例如重启）时，服务器保留还没领走的打洞请求；
//! 3. 被控端重启期间主控端开始连接：查到的是旧地址，打洞请求在被控端重新注册后照样送到，很快连上；
//! 4. 打洞请求真的丢了：主控端 5 秒后重新查询（重发打洞请求），拿到被控端的新地址后连上。

mod common;

use std::time::{Duration, Instant};

use common::*;
use iroh::{EndpointAddr, SecretKey};
use vv_agent::rendezvous::Client;
use vv_agent::{Controller, ControllerEvent, Host};
use vv_proto::api::*;

fn fake_addr() -> EndpointAddr {
    EndpointAddr::new(SecretKey::generate().public())
        .with_ip_addr(std::net::SocketAddr::from(([127, 0, 0, 1], 9)))
}

/// 一次长轮询发出去后被丢弃（客户端取消），紧接着再发一次；这时来的打洞请求必须交给新的那次。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_poll_does_not_steal_punch() {
    let server = start_server(ServerOpts::default()).await;
    let host = Client::new(&server.url(), None).await.unwrap();
    let ctl = Client::new(&server.url(), None).await.unwrap();
    let haddr = fake_addr();
    let reg = host
        .register(&RegisterRequest {
            addr: haddr.clone(),
            base_port: 47989,
            code: None,
            token: None,
        })
        .await
        .unwrap();
    let poll = |wait| PollRequest {
        code: reg.code.clone(),
        token: reg.token.clone(),
        addr: haddr.clone(),
        base_port: 47989,
        wait_secs: wait,
    };
    let rounds = 5;
    let mut lost = 0;
    for _ in 0..rounds {
        // 第一次轮询：发出后 200 毫秒就丢弃（模拟地址变化时取消）。
        let h = host.clone();
        let p = poll(20);
        let orphan = tokio::spawn(async move { h.poll(&p).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        orphan.abort();
        let _ = orphan.await;
        // 第二次轮询：正常等待。
        let h = host.clone();
        let p = poll(20);
        let live = tokio::spawn(async move { h.poll(&p).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        ctl.lookup(&LookupRequest {
            code: reg.code.clone(),
            controller_addr: Some(fake_addr()),
            relay: false,
        })
        .await
        .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), live)
            .await
            .expect("长轮询应在打洞请求到来时立即返回")
            .unwrap()
            .unwrap()
            .unwrap();
        if got.punches.is_empty() {
            lost += 1;
        }
    }
    assert_eq!(lost, 0, "{rounds} 次里有 {lost} 次打洞请求被残留的轮询领走");
}

/// 被控端用原来的设备码和令牌重新注册（重启）时，还没领走的打洞请求要保留下来。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reregister_keeps_pending_punches() {
    let server = start_server(ServerOpts::default()).await;
    let host = Client::new(&server.url(), None).await.unwrap();
    let ctl = Client::new(&server.url(), None).await.unwrap();
    let key = SecretKey::generate();
    let old_addr = EndpointAddr::new(key.public())
        .with_ip_addr(std::net::SocketAddr::from(([127, 0, 0, 1], 9)));
    let reg = host
        .register(&RegisterRequest {
            addr: old_addr,
            base_port: 47989,
            code: None,
            token: None,
        })
        .await
        .unwrap();
    // 被控端“正在重启”：主控端查询，打洞请求排队。
    let caddr = fake_addr();
    ctl.lookup(&LookupRequest {
        code: reg.code.clone(),
        controller_addr: Some(caddr.clone()),
        relay: false,
    })
    .await
    .unwrap();
    // 重启后的被控端：同一身份、新端口，带原来的设备码和令牌重新注册。
    let new_addr = EndpointAddr::new(key.public())
        .with_ip_addr(std::net::SocketAddr::from(([127, 0, 0, 1], 10)));
    let reg2 = host
        .register(&RegisterRequest {
            addr: new_addr.clone(),
            base_port: 47989,
            code: Some(reg.code.clone()),
            token: Some(reg.token.clone()),
        })
        .await
        .unwrap();
    assert_eq!(reg2.code, reg.code);
    let got = host
        .poll(&PollRequest {
            code: reg.code.clone(),
            token: reg.token.clone(),
            addr: new_addr,
            base_port: 47989,
            wait_secs: 0,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.punches.len(), 1, "重新注册后打洞请求丢了");
    assert_eq!(got.punches[0].addr, caddr);
}

/// 先配好对、连一次，再把两端都关掉；返回服务器、假 Sunshine、两端的数据目录和设备码。
async fn paired_then_stopped() -> (
    vv_server::RunningServer,
    FakeSunshine,
    TempDir,
    TempDir,
    String,
) {
    let s = setup().await;
    let code = s.host.device_code();
    s.ctl.shutdown().await;
    s.host.shutdown().await;
    (s.server, s.sunshine, s.host_dir, s.ctl_dir, code)
}

/// 启动主控端（已配对，不用配对码）。返回事件流；本地端口恰好被占用时换一组端口重试
/// （和 `common::connect` 一样：并行测试或别的程序可能占着随机挑的端口）。
async fn start_ctl(
    url: &str,
    dir: &TempDir,
    code: &str,
) -> (
    Controller,
    vv_agent::ControllerEvents,
    Option<ControllerEvent>,
) {
    let mut cfg = ctl_cfg(url, dir);
    for _ in 0..5 {
        let (ctl, mut ev) = Controller::start(cfg.clone(), code, None);
        // 端口冲突在查询之后、开始连接之前就会报出来；等一小会儿看看。
        match tokio::time::timeout(Duration::from_millis(500), ev.recv()).await {
            Ok(Some(ControllerEvent::Disconnected {
                error: vv_agent::Error::LocalPortInUse { .. },
            })) => {
                cfg.local_base = Some(random_base());
                continue;
            }
            Ok(first) => return (ctl, ev, first),
            Err(_) => return (ctl, ev, None),
        }
    }
    panic!("本地端口一直被占用");
}

/// 等主控端连上，返回用时。
async fn wait_connected(
    ev: &mut vv_agent::ControllerEvents,
    first: Option<ControllerEvent>,
    t0: Instant,
    secs: u64,
) -> Duration {
    let done = |e: &ControllerEvent| {
        matches!(
            e,
            ControllerEvent::Connected(_) | ControllerEvent::Disconnected { .. }
        )
    };
    let e = match first.filter(|e| done(e)) {
        Some(e) => e,
        None => wait_ctl_event(ev, secs, done).await,
    };
    match e {
        ControllerEvent::Connected(_) => t0.elapsed(),
        ControllerEvent::Disconnected { error } => {
            panic!(
                "用时 {:.1} 秒后连接失败：{error}",
                t0.elapsed().as_secs_f64()
            )
        }
        _ => unreachable!(),
    }
}

/// 被控端重启期间主控端开始连接：查到的是被控端重启前的旧地址，打洞请求排在服务器上，
/// 被控端重新注册后领到它、反向拨号，主控端很快连上（不必等到重新查询）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_restart_while_controller_connects() {
    let (server, sunshine, host_dir, ctl_dir, code) = paired_then_stopped().await;
    let t0 = Instant::now();
    let (ctl, mut ev, first) = start_ctl(&server.url(), &ctl_dir, &code).await;
    // 被控端 1.5 秒后才重新上线（同一数据目录：同一身份、同一设备码）。
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (host, _hev) = Host::start(host_cfg(&server.url(), &host_dir, sunshine.base))
        .await
        .expect("重启被控端");
    assert_eq!(host.device_code(), code);
    let took = wait_connected(&mut ev, first, t0, 25).await;
    eprintln!("被控端重启期间开始连接：{:.1} 秒连上", took.as_secs_f64());
    assert!(
        took < Duration::from_secs(4),
        "应在被控端重新上线后很快连上（不必等重新查询），实际用了 {:.1} 秒",
        took.as_secs_f64()
    );
    ctl.shutdown().await;
    host.shutdown().await;
}

/// 打洞请求真的丢了（这里由测试冒充被控端把它领走），主控端手里又只有被控端的旧地址：
/// 5 秒后重新查询，拿到新地址并重发打洞请求，随后连上；以前要等满 20 秒超时。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_punch_is_resent() {
    let (server, sunshine, host_dir, ctl_dir, code) = paired_then_stopped().await;
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(host_dir.0.join("host-state.json")).unwrap())
            .unwrap();
    let token = state["token"].as_str().unwrap().to_string();
    let host_id = read_key(&host_dir, "host.key").public();
    let thief = Client::new(&server.url(), None).await.unwrap();

    let t0 = Instant::now();
    let (ctl, mut ev, first) = start_ctl(&server.url(), &ctl_dir, &code).await;
    // 冒充被控端把打洞请求领走。
    let mut stolen = 0;
    for _ in 0..30 {
        let r = thief
            .poll(&PollRequest {
                code: code.clone(),
                token: token.clone(),
                addr: EndpointAddr::new(host_id),
                base_port: sunshine.base,
                wait_secs: 0,
            })
            .await
            .unwrap()
            .unwrap();
        stolen += r.punches.len();
        if stolen > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(stolen, 1, "没能领走打洞请求");
    // 被控端重新上线（新端口）。它领不到那个打洞请求，主控端手里也只有旧地址。
    let (host, _hev) = Host::start(host_cfg(&server.url(), &host_dir, sunshine.base))
        .await
        .expect("重启被控端");
    let took = wait_connected(&mut ev, first, t0, 25).await;
    eprintln!("打洞请求丢失后：{:.1} 秒连上", took.as_secs_f64());
    assert!(
        took >= Duration::from_secs(4) && took < Duration::from_secs(9),
        "应在第一次重新查询（5 秒）后不久连上，实际用了 {:.1} 秒",
        took.as_secs_f64()
    );
    ctl.shutdown().await;
    host.shutdown().await;
}
