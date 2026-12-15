//! 键位方案：主控端的请求经控制通道交给被控端应用的回调，回复原样回到主控端；
//! 回调能查到“别的主控端是否正在串流”（隧道里有没有数据报在走）。

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use tokio::net::UdpSocket;
use vv_agent::{Error, KeymapReply, keymap_handler};
use vv_proto::ports;
use vv_proto::session::keymap_reason;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keymap_request_sees_other_streams() {
    let s = setup().await;
    assert!(s.info.keymap_supported);
    // 被控端应用：别的主控端在串流时拒绝，否则应用；记下每次请求。
    let seen: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::default();
    let seen2 = seen.clone();
    s.host.set_keymap_handler(keymap_handler(move |req| {
        let seen = seen2.clone();
        async move {
            let busy = req.activity.others_streaming().await;
            seen.lock()
                .unwrap()
                .push((req.scheme.clone(), req.peer_name.clone(), busy));
            if busy {
                KeymapReply::refused(keymap_reason::BUSY, "另一台设备正在使用")
            } else {
                KeymapReply::applied()
            }
        }
    }));
    let w = Duration::from_secs(10);
    // 只有一台主控端：没有“别人”在串流。
    assert_eq!(s.ctl.set_keymap("mac", w).await, Ok(KeymapReply::applied()));

    // 第二台主控端连上。第一台不停地往画面端口发包（像在串流），第二台请求时应被拒绝。
    let dir2 = TempDir::new();
    let mut cfg2 = ctl_cfg(&s.server.url(), &dir2);
    cfg2.device_name = "第二台".into();
    let (ctl2, _ev2, _info2) =
        connect(cfg2, &s.host.device_code(), Some(&s.host.pairing_code())).await;
    let video = ports::video_port(s.sunshine.base).unwrap();
    let target = s.info.local_addr(video).unwrap();
    let pump = tokio::spawn(async move {
        let sock = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
        loop {
            let _ = sock.send_to(&[7u8; 600], target).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r = ctl2.set_keymap("default", w).await.unwrap();
    assert!(r.is_busy(), "{r:?}");
    // 发请求的那一台自己在走数据，不算“别人”。
    assert_eq!(
        s.ctl.set_keymap("default", w).await,
        Ok(KeymapReply::applied())
    );
    pump.abort();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // 停下之后再请求：没人在串流了。
    assert_eq!(
        ctl2.set_keymap("default", w).await,
        Ok(KeymapReply::applied())
    );
    let v = seen.lock().unwrap().clone();
    assert_eq!(
        v,
        vec![
            ("mac".to_string(), "测试主控端".to_string(), false),
            ("default".to_string(), "第二台".to_string(), true),
            ("default".to_string(), "测试主控端".to_string(), false),
            ("default".to_string(), "第二台".to_string(), false),
        ]
    );
    ctl2.shutdown().await;
    s.ctl.shutdown().await;
}

/// 旧版本的被控端（不声明任何功能）：请求立即返回“不支持”，连接照常。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keymap_unsupported_on_old_host() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.legacy_peer = true;
    let (host, _hev) = vv_agent::Host::start(hc).await.unwrap();
    let dir = TempDir::new();
    let (ctl, _ev, info) = connect(
        ctl_cfg(&server.url(), &dir),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    assert!(!info.keymap_supported);
    let t = std::time::Instant::now();
    assert_eq!(
        ctl.set_keymap("mac", Duration::from_secs(10)).await,
        Err(Error::KeymapUnsupported)
    );
    assert!(t.elapsed() < Duration::from_millis(200));
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 1000).await;
    ctl.shutdown().await;
    host.shutdown().await;
}
