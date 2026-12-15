//! 平滑发送：被控端把画面端口的包按主控端下发的速率均匀送进隧道。

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use vv_agent::{Error, Host, PathMode, SustainPlan};
use vv_proto::ports;

/// 画面端口的包经过平滑队列，其它端口（音频、控制）不排队；没有下发速率时不平滑。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_video_port_is_paced() {
    let s = setup().await;
    assert!(s.info.pace_supported);
    let video = ports::video_port(s.sunshine.base).unwrap();
    let audio = ports::port_at(s.sunshine.base, ports::AUDIO_OFFSET).unwrap();
    // 没有下发速率：画面端口照常回显，不经过队列。
    let got = udp_echo(s.info.local_addr(video).unwrap(), 1040, 50).await;
    assert!(got >= 48, "{got}");
    assert_eq!(s.host.stats().pace_sent, 0);
    s.ctl.set_pace(2_000).unwrap();
    assert_eq!(s.ctl.pace_kbps(), 2_000);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.host.stats().pace_kbps, 2_000);
    // 画面端口：50 个 1040 字节的包（约 52 KB）按 2 Mbps 发出要约 0.2 秒，全部送到、都经过队列。
    let got = udp_echo(s.info.local_addr(video).unwrap(), 1040, 50).await;
    assert!(got >= 48, "{got}");
    let h = s.host.stats();
    assert!(h.pace_sent >= 48, "{h:?}");
    assert_eq!(h.pace_dropped, 0);
    assert!(h.pace_wait_us_sum > 0, "{h:?}");
    // 音频端口不排队。
    let before = h.pace_sent;
    let got = udp_echo(s.info.local_addr(audio).unwrap(), 300, 50).await;
    assert!(got >= 48, "{got}");
    assert_eq!(s.host.stats().pace_sent, before);
    // 关闭：之后不再经过队列。
    s.ctl.set_pace(0).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before = s.host.stats().pace_sent;
    let got = udp_echo(s.info.local_addr(video).unwrap(), 1040, 20).await;
    assert!(got >= 19, "{got}");
    assert_eq!(s.host.stats().pace_sent, before);
    assert_eq!(s.host.stats().pace_kbps, 0);
}

/// 中转加测试用的瞬时限速（8 Mbps，突发额度约 10 KB）模拟“成批突发就丢包”的线路：
/// 按帧突发的持续发送测试（6 Mbps、60 帧，每帧约 11 个包一次涌出）不平滑时明显丢包；
/// 请被控端按 9 Mbps 平滑之后几乎不丢。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pacing_removes_burst_loss_on_burst_limited_relay() {
    let mut relay = relay_cfg("127.0.0.1");
    relay.test_burst_mbps = Some(8.0);
    let server = start_server(ServerOpts {
        relay: Some(relay),
        ..Default::default()
    })
    .await;
    let s = setup_with(server, PathMode::Relay).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let plan = SustainPlan::new(6.0, 3).frames(60);
    let off = s.ctl.sustain_test(plan, |_| {}).await.expect("不平滑");
    eprintln!("不平滑：{}", off.summary());
    s.ctl.set_pace(9_000).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let on = s.ctl.sustain_test(plan, |_| {}).await.expect("平滑");
    eprintln!("平滑 9 Mbps：{}", on.summary());
    let burst_drops = s
        .server
        .relay()
        .unwrap()
        .stats()
        .dropped_test_burst
        .load(Ordering::Relaxed);
    eprintln!("中转因瞬时超速丢弃 {burst_drops} 个包");
    assert!(off.loss() > 0.05, "不平滑时应明显丢包：{}", off.summary());
    assert!(on.loss() < 0.01, "平滑之后应几乎不丢：{}", on.summary());
    assert_eq!(
        on.local_dropped,
        Some(0),
        "平滑队列不该丢：{}",
        on.summary()
    );
    assert!(s.host.stats().pace_sent > 1000);
    // 测速自己控制节奏，不经过平滑队列。
    let before = s.host.stats().pace_sent;
    let _ = s.ctl.probe_link(8_000).await;
    assert_eq!(s.host.stats().pace_sent, before);
}

/// 旧版本的被控端：平滑发送和按帧突发都返回“不支持”，隧道照常工作。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_host_without_pace() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.legacy_peer = true;
    let (host, _hev) = Host::start(hc).await.unwrap();
    let cdir = TempDir::new();
    let (ctl, _cev, info) = connect(
        ctl_cfg(&server.url(), &cdir),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    assert!(!info.pace_supported);
    assert_eq!(ctl.set_pace(9_000), Err(Error::PaceUnsupported));
    assert_eq!(ctl.pace_kbps(), 0, "对方不支持时不记下");
    let video = ports::video_port(sunshine.base).unwrap();
    let got = udp_echo(info.local_addr(video).unwrap(), 1040, 30).await;
    assert!(got >= 29, "{got}");
    assert_eq!(host.stats().pace_sent, 0);
}
