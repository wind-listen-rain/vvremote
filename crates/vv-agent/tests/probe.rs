//! 线路测速与送达率。

mod common;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::*;
use tokio::net::UdpSocket;
use vv_agent::{
    Confidence, ControllerEvent, Error, Host, PathKind, PathMode, StatsReport, SustainPlan,
};
use vv_proto::ports;

/// 本机回环：线路远比上限宽，测速应跑满上限。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loopback_probe_reaches_ceiling() {
    let server = start_server(ServerOpts::default()).await;
    let s = setup_with(server, PathMode::Auto).await;
    assert!(s.info.probe_supported && s.info.link_report_supported);
    let t = Instant::now();
    let r = s.ctl.probe_link(26_000).await.expect("测速");
    eprintln!("{}\n{}", r.summary(), r.steps_text());
    assert!(r.reached_ceiling && r.at_least, "{r:?}");
    assert_eq!(r.estimate_kbps, 26_000);
    assert!(!r.stopped_early);
    assert_eq!(r.confidence, Confidence::Reliable, "{}", r.notes_text());
    assert_eq!(r.path.as_ref().map(|p| p.kind), Some(PathKind::Direct));
    assert!(!r.path_changed);
    assert_eq!(r.local_dropped, Some(0));
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    let c = s.ctl.stats();
    let h = s.host.stats();
    assert!(h.probe_tx > 1000, "{h:?}");
    assert_eq!(c.probe_rx, h.probe_tx, "本机回环上测速包不该丢");
    // 测速包不经过任何 Sunshine 端口。
    assert_eq!(s.sunshine.udp_hits.load(Ordering::SeqCst), 0);
    assert_eq!(c.udp_bytes_rx + h.udp_bytes_rx, 0);
    // 隧道照常可用；再测一次也行。
    let got = udp_echo(
        s.info
            .local_addr(ports::udp_ports(s.sunshine.base)[0])
            .unwrap(),
        1040,
        50,
    )
    .await;
    assert!(got >= 48, "{got}");
    let r2 = s.ctl.probe_link(8_000).await.expect("第二次测速");
    assert!(r2.reached_ceiling, "{r2:?}");
}

/// 经会合服务器的中转，中转限速 4 Mbps：测速应找到约 4 Mbps。
///
/// 中转的限速是令牌桶，先放行至少 256 KB 的突发，之后超出的包立即丢弃（见 vv-server 的 relay.rs）。
/// 所以前几档看起来畅通，估计值取的是“开始丢包之后实际送达的速率”。
/// 速率按整个测速数据报算，中转限的是 UDP 载荷（多出 QUIC 头部约 4%），所以估计值应略低于 4。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_cap_is_found() {
    let mut relay = relay_cfg("127.0.0.1");
    relay.max_mbps = Some(4.0);
    let server = start_server(ServerOpts {
        relay: Some(relay),
        ..Default::default()
    })
    .await;
    let s = setup_with(server, PathMode::Relay).await;
    assert_eq!(s.info.path.as_ref().unwrap().kind, PathKind::Relay);
    // 等握手期间的流量过去，令牌桶回满（实际使用时测速也是在连上之后立即进行的，这里只为结果稳定）。
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r = s.ctl.probe_link(26_000).await.expect("测速");
    eprintln!("{}\n{}", r.summary(), r.steps_text());
    let dropped = s
        .server
        .relay()
        .unwrap()
        .stats()
        .dropped_rate
        .load(Ordering::Relaxed);
    eprintln!("中转因超速丢弃 {dropped} 个包");
    assert!(!r.reached_ceiling && !r.at_least, "{r:?}");
    assert!(r.stopped_early, "{r:?}");
    assert!(
        (3_000..=4_600).contains(&r.estimate_kbps),
        "估计 {} kbps（中转上限 4000）：{}",
        r.estimate_kbps,
        r.steps_text()
    );
    assert!(dropped > 0);
    // 提前停止：总共发出的远少于计划（26 Mbps 一档约 340 个包）。
    assert!(r.elapsed_ms < 2000, "{}", r.elapsed_ms);
}

/// 旧版本的被控端（不声明任何功能）：测速立即返回“不支持”，隧道照常工作，统计里没有送达率。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_host_without_probe_still_works() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.legacy_peer = true;
    let (host, _hev) = Host::start(hc).await.unwrap();
    let cdir = TempDir::new();
    let mut cc = ctl_cfg(&server.url(), &cdir);
    cc.stats_interval = Some(Duration::from_millis(300));
    let (ctl, mut cev, info) = connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    assert!(!info.probe_supported && !info.link_report_supported);
    let t = Instant::now();
    assert_eq!(ctl.probe_link(26_000).await, Err(Error::ProbeUnsupported));
    assert!(t.elapsed() < Duration::from_millis(200));
    assert_eq!(
        ctl.sustain_test(SustainPlan::new(4.0, 2), |_| {}).await,
        Err(Error::SustainUnsupported)
    );
    let got = udp_echo(
        info.local_addr(ports::udp_ports(sunshine.base)[0]).unwrap(),
        1040,
        50,
    )
    .await;
    assert!(got >= 48, "{got}");
    let e = wait_ctl_event(&mut cev, 5, |e| matches!(e, ControllerEvent::Stats(_))).await;
    let ControllerEvent::Stats(r) = e else {
        unreachable!()
    };
    assert!(r.link.is_none(), "{:?}", r.link);
    assert!(ctl.link_quality().is_none());
}

/// 以大约 `mbps` 的速率向主控端本地的视频端口发 `secs` 秒 UDP（假 Sunshine 会原样回显，于是两个方向都有流量），
/// 同时收回显，返回 (发出, 收到)。
async fn pump(target: std::net::SocketAddr, mbps: f64, secs: f64) -> (u64, u64) {
    let sock = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
    socket2::SockRef::from(&sock)
        .set_recv_buffer_size(4 << 20)
        .unwrap();
    let pkt = vec![7u8; 1040];
    let pps = mbps * 1e6 / 8.0 / 1040.0;
    let t0 = Instant::now();
    let (mut sent, mut got) = (0u64, 0u64);
    let mut buf = vec![0u8; 2048];
    while t0.elapsed().as_secs_f64() < secs {
        let due = (t0.elapsed().as_secs_f64() * pps) as u64;
        while sent < due {
            sock.send_to(&pkt, target).await.unwrap();
            sent += 1;
        }
        while let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_millis(2), sock.recv_from(&mut buf)).await
        {
            got += 1;
        }
    }
    (sent, got)
}

async fn last_stats(cev: &mut vv_agent::ControllerEvents) -> StatsReport {
    let mut last = None;
    while let Some(e) = cev.try_recv() {
        if let ControllerEvent::Stats(r) = e {
            last = Some(r);
        }
    }
    match last {
        Some(r) => *r,
        None => {
            let ControllerEvent::Stats(r) =
                wait_ctl_event(cev, 5, |e| matches!(e, ControllerEvent::Stats(_))).await
            else {
                unreachable!()
            };
            *r
        }
    }
}

/// 没有丢包时送达率接近 100%；中转随机丢 10% 时两个方向都约 90%，并出现在统计行里。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delivery_ratio_reflects_injected_loss() {
    for (loss, lo, hi) in [(0.0, 0.99, 1.0), (0.10, 0.82, 0.96)] {
        let mut relay = relay_cfg("127.0.0.1");
        relay.test_loss = loss;
        let server = start_server(ServerOpts {
            relay: Some(relay),
            ..Default::default()
        })
        .await;
        let sunshine = start_fake_sunshine().await;
        let hdir = TempDir::new();
        let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
        hc.path_mode = PathMode::Relay;
        let (host, _hev) = Host::start(hc).await.unwrap();
        let cdir = TempDir::new();
        let mut cc = ctl_cfg(&server.url(), &cdir);
        cc.path_mode = PathMode::Relay;
        cc.stats_interval = Some(Duration::from_millis(500));
        let (ctl, mut cev, info) =
            connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
        let target = info.local_addr(ports::udp_ports(sunshine.base)[0]).unwrap();
        let (sent, got) = pump(target, 2.0, 4.5).await;
        let r = last_stats(&mut cev).await;
        eprintln!("注入丢包 {loss}：发 {sent} 收回 {got}；{}", r.line);
        let q = r.link.expect("应有送达率");
        let down = q.incoming_delivery.expect("画面方向有数据");
        let up = q.outgoing_delivery.expect("对方应报回上行送达率");
        assert!((lo..=hi).contains(&down), "↓{down}");
        assert!((lo..=hi).contains(&up), "↑{up}");
        assert!(r.line.contains("送达率"), "{}", r.line);
        assert!(q.incoming_sent > 300, "{q:?}");
        assert_eq!(ctl.link_quality().map(|q| q.incoming_sent > 0), Some(true));
        drop(ctl);
        drop(host);
    }
}

/// 中转限速 2 Mbps，往里灌 6 Mbps：上行（主控端 → 被控端）的送达率应约为 1/3，主控端从被控端的报告里看到它。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delivery_ratio_under_rate_cap() {
    let mut relay = relay_cfg("127.0.0.1");
    relay.max_mbps = Some(2.0);
    let server = start_server(ServerOpts {
        relay: Some(relay),
        ..Default::default()
    })
    .await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.path_mode = PathMode::Relay;
    let (host, _hev) = Host::start(hc).await.unwrap();
    let cdir = TempDir::new();
    let mut cc = ctl_cfg(&server.url(), &cdir);
    cc.path_mode = PathMode::Relay;
    cc.stats_interval = Some(Duration::from_millis(500));
    let (_ctl, mut cev, info) = connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    let target = info.local_addr(ports::udp_ports(sunshine.base)[0]).unwrap();
    // 先灌 2 秒把突发额度用完，再看后面几秒的送达率。
    let _ = pump(target, 6.0, 5.0).await;
    let r = last_stats(&mut cev).await;
    eprintln!("{}", r.line);
    let q = r.link.expect("应有送达率");
    let up = q.outgoing_delivery.expect("上行有数据");
    assert!((0.2..=0.5).contains(&up), "↑{up}");
    // 回显的量本来就只有上行送达的那些，下行不超速，应几乎全部送达。
    let down = q.incoming_delivery.expect("下行有数据");
    assert!(down > 0.95, "↓{down}");
}

/// 持续发送测试经限速 4 Mbps 的中转：8 Mbps 持续 3 秒，突发额度用完之后每秒只送达约 4 Mbps；
/// 2 Mbps 时全程畅通。每秒的结果都按时报出来。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sustain_over_capped_relay() {
    let mut relay = relay_cfg("127.0.0.1");
    relay.max_mbps = Some(4.0);
    let server = start_server(ServerOpts {
        relay: Some(relay),
        ..Default::default()
    })
    .await;
    let s = setup_with(server, PathMode::Relay).await;
    assert!(s.info.sustain_supported);
    let t = Instant::now();
    let mut seen = Vec::new();
    let rep = s
        .ctl
        .sustain_test(SustainPlan::new(8.0, 3), |x| {
            eprintln!("{:.1}s {}", t.elapsed().as_secs_f64(), x.line());
            seen.push((t.elapsed(), x.clone()));
        })
        .await
        .expect("持续发送测试");
    eprintln!("{}", rep.summary());
    assert_eq!(rep.seconds.len(), 3);
    assert_eq!(seen.len(), 3);
    // 每秒的结果在那一秒结束后不久就报出来，而不是最后一起报。
    assert!(seen[0].0 < Duration::from_millis(1600), "{:?}", seen[0].0);
    for x in &rep.seconds[1..] {
        assert!((3_000..=4_800).contains(&x.delivered_kbps), "{}", x.line());
        assert!((0.3..=0.65).contains(&x.loss), "{}", x.line());
    }
    assert_eq!(rep.local_dropped, Some(0));
    assert!(rep.sent.is_some_and(|n| n > 2500), "{rep:?}");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());

    // 2 Mbps：全程畅通。等令牌桶回满。
    tokio::time::sleep(Duration::from_millis(500)).await;
    let rep = s
        .ctl
        .sustain_test(SustainPlan::new(2.0, 2), |_| {})
        .await
        .expect("第二次");
    eprintln!("{}", rep.summary());
    assert!(rep.loss() < 0.02, "{}", rep.summary());
    assert!(rep.verdict().starts_with("全程畅通"), "{}", rep.verdict());
    // 参数不合理时本端直接拒绝。
    assert!(matches!(
        s.ctl.sustain_test(SustainPlan::new(8.0, 120), |_| {}).await,
        Err(Error::InvalidConfig(_))
    ));
}
