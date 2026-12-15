//! 副屏：主控端的请求经控制通道交给被控端应用的回调，回复（含实际模式）原样回到主控端；
//! 对方发“结束副屏”、或者请求过副屏的连接断了时，被控端发出 `ExtendEnded` 事件让应用收拾。

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use vv_agent::{Error, ExtendMode, ExtendReply, Host, HostEvent, extend_handler};
use vv_proto::session::extend_state;

const MODE: ExtendMode = ExtendMode {
    width: 2560,
    height: 1440,
    fps: 60,
};

async fn host_with_extend() -> (
    vv_agent::Host,
    vv_agent::HostEvents,
    TempDir,
    FakeSunshine,
    vv_server::RunningServer,
) {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.extend_display = true;
    let (host, hev) = Host::start(hc).await.unwrap();
    (host, hev, hdir, sunshine, server)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_request_and_end_events() {
    let (host, mut hev, _hdir, _sun, server) = host_with_extend().await;
    let seen: Arc<Mutex<Vec<(ExtendMode, String, u64)>>> = Arc::default();
    let seen2 = seen.clone();
    host.set_extend_handler(extend_handler(move |req| {
        let seen = seen2.clone();
        async move {
            seen.lock()
                .unwrap()
                .push((req.mode, req.peer_name.clone(), req.conn));
            // 只能建 1920×1080。
            ExtendReply::ready(ExtendMode {
                width: 1920,
                height: 1080,
                fps: req.mode.fps,
            })
        }
    }));
    let dir = TempDir::new();
    let (ctl, _ev, info) = connect(
        ctl_cfg(&server.url(), &dir),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    assert!(info.extend_supported);
    let r = ctl
        .extend_start(MODE, Duration::from_secs(10))
        .await
        .unwrap();
    assert!(r.is_ready(), "{r:?}");
    assert_eq!((r.mode.width, r.mode.height, r.mode.fps), (1920, 1080, 60));
    let conn = {
        let v = seen.lock().unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, MODE);
        assert_eq!(v[0].1, "测试主控端");
        v[0].2
    };
    // 结束副屏：被控端发 ExtendEnded（同一条连接）。
    ctl.extend_stop();
    let e = wait_host_event(&mut hev, 10, |e| matches!(e, HostEvent::ExtendEnded { .. })).await;
    match e {
        HostEvent::ExtendEnded {
            conn: c, reason, ..
        } => {
            assert_eq!(c, conn);
            assert_eq!(reason, "对方结束了副屏");
        }
        _ => unreachable!(),
    }
    // 没有再请求就再说一次“结束”：不再发事件。再请求一次，然后直接断开：也发 ExtendEnded。
    ctl.extend_stop();
    let r = ctl
        .extend_start(MODE, Duration::from_secs(10))
        .await
        .unwrap();
    assert!(r.is_ready());
    ctl.shutdown().await;
    let e = wait_host_event(&mut hev, 15, |e| matches!(e, HostEvent::ExtendEnded { .. })).await;
    match e {
        HostEvent::ExtendEnded {
            conn: c, reason, ..
        } => {
            assert_eq!(c, conn);
            assert_eq!(reason, "连接已断开");
        }
        _ => unreachable!(),
    }
    host.shutdown().await;
}

/// 没有请求过副屏的连接断开：不发 ExtendEnded。被控端没打开副屏功能：主控端立即得到“不支持”。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_end_event_without_request_and_unsupported_without_feature() {
    let (host, mut hev, _hdir, _sun, server) = host_with_extend().await;
    host.set_extend_handler(extend_handler(|req| async move {
        ExtendReply::refused(extend_state::DRIVER_MISSING, req.mode, "没装驱动")
    }));
    let dir = TempDir::new();
    let (ctl, _ev, _info) = connect(
        ctl_cfg(&server.url(), &dir),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    let r = ctl
        .extend_start(MODE, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(r.state, extend_state::DRIVER_MISSING);
    assert_eq!(r.message.as_deref(), Some("没装驱动"));
    // 请求过（虽然没成）：断开时照样通知应用，由应用判断有没有要收拾的。
    ctl.shutdown().await;
    wait_host_event(&mut hev, 15, |e| matches!(e, HostEvent::ExtendEnded { .. })).await;
    // 再连一次，不请求，直接断开：之后不应再有 ExtendEnded。
    let (ctl, _ev, _info) = connect(ctl_cfg(&server.url(), &dir), &host.device_code(), None).await;
    ctl.shutdown().await;
    wait_host_event(&mut hev, 15, |e| {
        assert!(
            !matches!(e, HostEvent::ExtendEnded { .. }),
            "没请求过副屏的连接不应发 ExtendEnded"
        );
        matches!(e, HostEvent::ControllerDisconnected { .. })
    })
    .await;
    host.shutdown().await;

    // 没打开副屏功能的被控端（例如命令行的 vv host、旧版本）。
    let s = setup().await;
    assert!(!s.info.extend_supported);
    assert_eq!(
        s.ctl.extend_start(MODE, Duration::from_secs(10)).await,
        Err(Error::ExtendUnsupported)
    );
    s.ctl.shutdown().await;
}
