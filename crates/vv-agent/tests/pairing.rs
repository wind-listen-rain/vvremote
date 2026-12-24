//! 配对与信任：配对码、失败计数与换码、未配对连接的限制、重连免码、身份固定、移除信任、
//! 控制通道（Sunshine PIN、告别）。

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use iroh::SecretKey;
use vv_agent::tunnel::open_tcp;
use vv_agent::{
    Controller, ControllerEvent, Error, Host, HostEvent, PairingCodeReason, PairingLimits,
    PairingResumeReason, sunshine_pin_handler,
};
use vv_proto::frame::{Encoded, encode};
use vv_proto::ports;
use vv_proto::session::close;

struct Pair {
    server: vv_server::RunningServer,
    sunshine: FakeSunshine,
    host: Host,
    host_events: vv_agent::HostEvents,
    _host_dir: TempDir,
}

async fn host_only() -> Pair {
    host_with_limits(PairingLimits::default()).await
}

async fn host_with_limits(limits: PairingLimits) -> Pair {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let dir = TempDir::new();
    let mut cfg = host_cfg(&server.url(), &dir, sunshine.base);
    cfg.pairing_limits = limits;
    let (host, host_events) = Host::start(cfg).await.unwrap();
    Pair {
        server,
        sunshine,
        host,
        host_events,
        _host_dir: dir,
    }
}

fn wrong_code(right: &str) -> String {
    let n: u32 = right.parse().unwrap();
    format!("{:06}", (n + 1) % 1_000_000)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pairing_with_right_code_succeeds() {
    let mut p = host_only().await;
    let dir = TempDir::new();
    let (ctl, mut ev, info) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    assert_eq!(info.host_name, "测试被控端");
    assert!(!info.reconnect);
    // 双方都记住了对方。
    let trusted = p.host.trusted_devices().unwrap();
    assert_eq!(trusted.len(), 1);
    assert_eq!(trusted[0].name, "测试主控端");
    let known = vv_agent::known_hosts(&dir.0).unwrap();
    assert_eq!(known.len(), 1);
    assert_eq!(known[0].device_code, p.host.device_code());
    assert_eq!(known[0].peer_id, p.host.peer_id());
    wait_host_event(
        &mut p.host_events,
        5,
        |e| matches!(e, HostEvent::Paired { name, .. } if name == "测试主控端"),
    )
    .await;
    wait_host_event(
        &mut p.host_events,
        5,
        |e| matches!(e, HostEvent::ControllerConnected { name, .. } if name == "测试主控端"),
    )
    .await;
    // 隧道可用。
    tcp_echo(info.local_addr(p.sunshine.base).unwrap(), 1000).await;
    // 正常退出：被控端很快知道主控端走了。
    ctl.shutdown().await;
    let e = wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::ControllerDisconnected { .. })
    })
    .await;
    match e {
        HostEvent::ControllerDisconnected { reason, .. } => assert_eq!(reason, "对方已退出"),
        _ => unreachable!(),
    }
    let last = wait_ctl_event(&mut ev, 5, |e| {
        matches!(e, ControllerEvent::Disconnected { .. })
    })
    .await;
    assert!(matches!(
        last,
        ControllerEvent::Disconnected {
            error: Error::Shutdown
        }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_code_means_pairing_code_required() {
    let p = host_only().await;
    let dir = TempDir::new();
    let (_c, mut ev) =
        Controller::start(ctl_cfg(&p.server.url(), &dir), &p.host.device_code(), None);
    wait_ctl_event(&mut ev, 10, |e| {
        matches!(e, ControllerEvent::PairingCodeRequired)
    })
    .await;
    let e = ev.wait_connected().await.unwrap_err();
    assert_eq!(e, Error::PairingCodeRequired);
    assert!(p.host.trusted_devices().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_code_fails_and_counts_and_five_failures_regenerate() {
    let mut p = host_only().await;
    let dir = TempDir::new();
    let original = p.host.pairing_code();
    let wrong = wrong_code(&original);
    for i in 1..=5u32 {
        let (_c, mut ev) = Controller::start(
            ctl_cfg(&p.server.url(), &dir),
            &p.host.device_code(),
            Some(&wrong),
        );
        let mut seen = Vec::new();
        let e = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let e = ev.recv().await.expect("事件流结束");
                if matches!(e, ControllerEvent::PairingFailed { .. }) {
                    return e;
                }
                seen.push(format!("{e:?}"));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("第 {i} 次没等到配对失败，收到的事件：{seen:?}"));
        let ControllerEvent::PairingFailed { attempts_left } = e else {
            unreachable!()
        };
        assert_eq!(attempts_left, 5 - i, "第 {i} 次");
        assert_eq!(
            ev.wait_connected().await.unwrap_err(),
            Error::PairingFailed { attempts_left }
        );
        let e = wait_host_event(&mut p.host_events, 10, |e| {
            matches!(e, HostEvent::PairingFailed { .. })
        })
        .await;
        let HostEvent::PairingFailed {
            consecutive_failures,
            ..
        } = e
        else {
            unreachable!()
        };
        assert_eq!(consecutive_failures, i);
    }
    // 第 5 次失败后自动换码，并发出事件。
    let e = wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::PairingCodeChanged { .. })
    })
    .await;
    let HostEvent::PairingCodeChanged {
        pairing_code,
        reason,
    } = e
    else {
        unreachable!()
    };
    assert_eq!(reason, PairingCodeReason::TooManyFailures);
    assert_ne!(pairing_code, original);
    assert_eq!(pairing_code, p.host.pairing_code());
    assert!(p.host.trusted_devices().unwrap().is_empty());
    // 10 分钟内失败 5 次：同时暂停接受新设备配对。
    let e = wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::PairingPaused { .. })
    })
    .await;
    let HostEvent::PairingPaused { until } = e else {
        unreachable!()
    };
    let left = until
        .duration_since(std::time::SystemTime::now())
        .unwrap()
        .as_secs();
    assert!((590..=600).contains(&left), "{left}");
    assert_eq!(p.host.pairing_paused_until(), Some(until));
    // 暂停期间即使配对码正确也被立即拒绝，且不计入失败。
    let t0 = std::time::Instant::now();
    let (_c, mut ev) = Controller::start(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&pairing_code),
    );
    let e = ev.wait_connected().await.unwrap_err();
    assert!(
        matches!(e, Error::PairingPaused { retry_after_secs: Some(s) } if (590..=600).contains(&s)),
        "{e:?}"
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert!(e.to_string().contains("对方暂时不接受新设备配对"), "{e}");
    wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::PairingRefusedWhilePaused { .. })
    })
    .await;
    assert!(p.host.trusted_devices().unwrap().is_empty());
    // 本机用户手动恢复。
    p.host.resume_pairing();
    wait_host_event(&mut p.host_events, 5, |e| {
        matches!(
            e,
            HostEvent::PairingResumed {
                reason: PairingResumeReason::Manual
            }
        )
    })
    .await;
    assert_eq!(p.host.pairing_paused_until(), None);
    // 旧码失效，新码可用。
    let (_c, mut ev) = Controller::start(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&original),
    );
    assert!(matches!(
        ev.wait_connected().await,
        Err(Error::PairingFailed { attempts_left: 4 })
    ));
    let (_c, _ev, _info) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&pairing_code),
    )
    .await;
    assert_eq!(p.host.trusted_devices().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unpaired_controller_cannot_use_the_tunnel() {
    let p = host_only().await;
    let (_ep, conn) = raw_connect(
        &p.server.url(),
        &p.host.device_code(),
        SecretKey::generate(),
    )
    .await;
    // 数据报：发往白名单 UDP 端口，被控端不应转给 Sunshine。
    let port = ports::udp_ports(p.sunshine.base)[0];
    if let Some(max) = conn.max_datagram_size()
        && let Encoded::Single(dg) = encode(port, b"hello", max, 0)
    {
        for _ in 0..5 {
            let _ = conn.send_datagram(dg.clone());
        }
    }
    // TCP 流：被控端直接以“未被信任”关闭连接。
    let r = open_tcp(&conn, p.sunshine.base).await;
    assert!(r.is_err(), "未配对的主控端不应能打开 TCP 通道");
    let reason = tokio::time::timeout(Duration::from_secs(5), conn.closed())
        .await
        .unwrap();
    match reason {
        iroh::endpoint::ConnectionError::ApplicationClosed(c) => {
            assert_eq!(u64::from(c.error_code), close::NOT_TRUSTED as u64);
        }
        other => panic!("意外的关闭原因：{other}"),
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        p.sunshine
            .tcp_hits
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        p.sunshine
            .udp_hits
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let h = p.host.stats();
    assert_eq!(h.dgram_rx, 0, "未配对连接的数据报不应被处理：{h:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paired_controller_reconnects_without_code() {
    let mut p = host_only().await;
    let dir = TempDir::new();
    let (ctl, _ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    ctl.shutdown().await;
    // 被控端换了配对码也不影响已配对的设备。
    p.host.regenerate_pairing_code();
    let (_ctl2, _ev2, info) =
        connect(ctl_cfg(&p.server.url(), &dir), &p.host.device_code(), None).await;
    tcp_echo(info.local_addr(p.sunshine.base).unwrap(), 1000).await;
    let paired = std::iter::from_fn(|| p.host_events.try_recv())
        .filter(|e| matches!(e, HostEvent::Paired { .. }))
        .count();
    assert_eq!(paired, 1, "第二次连接不应再配对");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pinned_identity_mismatch_is_refused() {
    let p = host_only().await;
    let dir = TempDir::new();
    let code = p.host.device_code();
    // 模拟“服务器返回了另一个身份”：本机记住的身份与服务器给的不同。
    let fake = SecretKey::generate().public().to_string();
    std::fs::write(
        dir.0.join("known-hosts.json"),
        format!(
            r#"{{"version":1,"hosts":[{{"device_code":"{code}","peer_id":"{fake}","name":"旧电脑","paired_at":0}}]}}"#
        ),
    )
    .unwrap();
    // 即使带了正确的配对码也拒绝：重新配对必须先明确“忘记”。
    let (_c, mut ev) = Controller::start(
        ctl_cfg(&p.server.url(), &dir),
        &code,
        Some(&p.host.pairing_code()),
    );
    let e = ev.wait_connected().await.unwrap_err();
    assert!(matches!(e, Error::HostIdentityChanged { .. }), "{e:?}");
    let text = e.to_string();
    assert!(
        text.contains("篡改") && text.contains("重装") && text.contains("vv forget"),
        "{text}"
    );
    assert!(p.host.trusted_devices().unwrap().is_empty());
    // 忘记之后用配对码可以重新配对。
    assert!(vv_agent::forget_host(&dir.0, &code).unwrap());
    let _ = connect(
        ctl_cfg(&p.server.url(), &dir),
        &code,
        Some(&p.host.pairing_code()),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_closes_connection_and_blocks_reconnect() {
    let mut p = host_only().await;
    let dir = TempDir::new();
    let (_ctl, mut ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    let peer = p.host.trusted_devices().unwrap()[0].peer_id.clone();
    let removed = p.host.revoke(&peer).unwrap().expect("应在列表里");
    assert_eq!(removed.name, "测试主控端");
    wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::Revoked { .. })
    })
    .await;
    let e = wait_ctl_event(&mut ev, 10, |e| {
        matches!(e, ControllerEvent::Disconnected { .. })
    })
    .await;
    assert!(
        matches!(
            e,
            ControllerEvent::Disconnected {
                error: Error::Revoked
            }
        ),
        "{e:?}"
    );
    // 再连（不带配对码）被拒绝。
    let (_c, mut ev) =
        Controller::start(ctl_cfg(&p.server.url(), &dir), &p.host.device_code(), None);
    let e = ev.wait_connected().await.unwrap_err();
    assert_eq!(e, Error::NotTrusted, "实际错误：{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_from_another_process_takes_effect() {
    let p = host_only().await;
    let dir = TempDir::new();
    let (_ctl, mut ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    // 直接改信任列表文件（相当于另一个进程运行了 vv revoke）。
    let peer = p.host.trusted_devices().unwrap()[0].peer_id.clone();
    vv_agent::revoke_trusted_device(&p._host_dir.0, &peer[..12]).unwrap();
    let e = wait_ctl_event(&mut ev, 10, |e| {
        matches!(e, ControllerEvent::Disconnected { .. })
    })
    .await;
    assert!(
        matches!(
            e,
            ControllerEvent::Disconnected {
                error: Error::Revoked
            }
        ),
        "{e:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sunshine_pin_reaches_callback_and_returns_result() {
    let mut p = host_only().await;
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let seen2 = seen.clone();
    p.host
        .set_sunshine_pin_handler(sunshine_pin_handler(move |req| {
            let seen = seen2.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push((req.pin.clone(), req.client_name, req.peer_name));
                if req.pin == "1234" {
                    Ok(())
                } else {
                    Err("Sunshine 拒绝了这个 PIN".to_string())
                }
            }
        }));
    let dir = TempDir::new();
    let (ctl, _ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    ctl.submit_sunshine_pin("1234", "我的 Moonlight")
        .await
        .unwrap();
    assert_eq!(
        ctl.submit_sunshine_pin("5678", "我的 Moonlight").await,
        Err(Error::SunshinePinRejected("Sunshine 拒绝了这个 PIN".into()))
    );
    assert_eq!(
        ctl.submit_sunshine_pin("12a4", "x").await,
        Err(Error::InvalidSunshinePin)
    );
    let v = seen.lock().unwrap().clone();
    assert_eq!(
        v,
        vec![
            ("1234".into(), "我的 Moonlight".into(), "测试主控端".into()),
            ("5678".into(), "我的 Moonlight".into(), "测试主控端".into()),
        ]
    );
    wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::SunshinePinRequested { client_name, .. } if client_name == "我的 Moonlight")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_learns_promptly_that_host_quit() {
    let mut p = host_only().await;
    let dir = TempDir::new();
    let (_ctl, mut ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    // 等被控端也登记好控制通道：在那之前退出，告别发不出去，主控端只能看到笼统的“被控端已退出”。
    wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::ControllerConnected { .. })
    })
    .await;
    // 收尾放到一边做：它还要等 QUIC 端点把关闭的包送完（正常很快，机器忙时最多约 3 秒），
    // 这段时间与主控端多快得知无关，不能算进去。
    let t0 = std::time::Instant::now();
    let host = p.host;
    let stop = tokio::spawn(async move {
        host.shutdown_with("对方关闭了“允许控制本机”").await;
        t0.elapsed()
    });
    // 被控端主动、正常退出：主控端很快结束会话（不重连），并带上对方给的原因。
    let e = wait_ctl_event(&mut ev, 5, |e| {
        matches!(
            e,
            ControllerEvent::Reconnecting { .. } | ControllerEvent::Disconnected { .. }
        )
    })
    .await;
    let ControllerEvent::Disconnected { error } = e else {
        panic!("被控端正常退出后主控端不应重连：{e:?}")
    };
    assert_eq!(
        error,
        Error::HostQuit {
            reason: "对方关闭了“允许控制本机”".into()
        }
    );
    let learned = t0.elapsed();
    let stopped = stop.await.unwrap();
    eprintln!("主控端得知 {learned:?}，被控端收完尾 {stopped:?}");
    assert!(learned < Duration::from_secs(2), "{learned:?}");
}

/// 旧版本的被控端（不声明任何功能）退出时只说“被控端已退出”：新版本的主控端同样结束会话。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_ends_when_old_host_quits() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.legacy_peer = true;
    let (host, _hev) = Host::start(hc).await.unwrap();
    let dir = TempDir::new();
    let (_ctl, mut ev, info) = connect(
        ctl_cfg(&server.url(), &dir),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    assert!(!info.keymap_supported);
    host.shutdown().await;
    let e = wait_ctl_event(&mut ev, 5, |e| {
        matches!(
            e,
            ControllerEvent::Reconnecting { .. } | ControllerEvent::Disconnected { .. }
        )
    })
    .await;
    assert!(
        matches!(&e, ControllerEvent::Disconnected { error: Error::HostQuit { reason } } if reason == "被控端已退出"),
        "{e:?}"
    );
}

/// 网络中断（不是对方主动退出）：主控端照旧自动重连，连上后隧道照常可用。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controller_reconnects_after_network_break() {
    let p = host_only().await;
    let dir = TempDir::new();
    let (ctl, mut ev, info) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    assert!(info.keymap_supported);
    p.host.debug_drop_connections();
    let e = wait_ctl_event(&mut ev, 5, |e| {
        matches!(
            e,
            ControllerEvent::Reconnecting { .. } | ControllerEvent::Disconnected { .. }
        )
    })
    .await;
    assert!(
        matches!(e, ControllerEvent::Reconnecting { .. }),
        "网络中断后应当重连：{e:?}"
    );
    let e = wait_ctl_event(&mut ev, 20, |e| {
        matches!(
            e,
            ControllerEvent::Connected(_) | ControllerEvent::Disconnected { .. }
        )
    })
    .await;
    let ControllerEvent::Connected(again) = e else {
        panic!("没有重连上：{e:?}")
    };
    assert!(again.reconnect);
    tcp_echo(again.local_addr(p.sunshine.base).unwrap(), 2000).await;
    ctl.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_expires_and_trusted_devices_are_unaffected() {
    let mut p = host_with_limits(PairingLimits {
        max_failures: 2,
        window: Duration::from_secs(60),
        pause: Duration::from_secs(3),
    })
    .await;
    // 先配对一台设备。
    let good = TempDir::new();
    let (ctl, _ev, _) = connect(
        ctl_cfg(&p.server.url(), &good),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    ctl.shutdown().await;
    // 陌生设备猜错 2 次：暂停。
    let bad = TempDir::new();
    let wrong = wrong_code(&p.host.pairing_code());
    for _ in 0..2 {
        let (_c, mut ev) = Controller::start(
            ctl_cfg(&p.server.url(), &bad),
            &p.host.device_code(),
            Some(&wrong),
        );
        let r = ev.wait_connected().await;
        assert!(matches!(r, Err(Error::PairingFailed { .. })), "{r:?}");
    }
    wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::PairingPaused { .. })
    })
    .await;
    assert!(p.host.pairing_paused_until().is_some());
    // 暂停期间，已信任的设备照常免码连接。
    let (_ctl2, _ev2, info) =
        connect(ctl_cfg(&p.server.url(), &good), &p.host.device_code(), None).await;
    tcp_echo(info.local_addr(p.sunshine.base).unwrap(), 500).await;
    // 新设备被拒绝。
    let (_c, mut ev) = Controller::start(
        ctl_cfg(&p.server.url(), &bad),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    );
    assert!(matches!(
        ev.wait_connected().await,
        Err(Error::PairingPaused { .. })
    ));
    // 到期自动恢复，之后正确的配对码可用。
    wait_host_event(&mut p.host_events, 6, |e| {
        matches!(
            e,
            HostEvent::PairingResumed {
                reason: PairingResumeReason::Expired
            }
        )
    })
    .await;
    assert_eq!(p.host.pairing_paused_until(), None);
    let _ = connect(
        ctl_cfg(&p.server.url(), &bad),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    assert_eq!(p.host.trusted_devices().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failures_outside_the_window_do_not_pause() {
    let mut p = host_with_limits(PairingLimits {
        max_failures: 2,
        window: Duration::from_millis(1000),
        pause: Duration::from_secs(600),
    })
    .await;
    let dir = TempDir::new();
    let wrong = wrong_code(&p.host.pairing_code());
    for i in 0..2 {
        if i > 0 {
            // 留足余量：被控端记下失败的时刻可能比主控端看到失败稍晚（并行测试负载高时）。
            tokio::time::sleep(Duration::from_millis(3000)).await;
        }
        let (_c, mut ev) = Controller::start(
            ctl_cfg(&p.server.url(), &dir),
            &p.host.device_code(),
            Some(&wrong),
        );
        let e = ev.wait_connected().await.unwrap_err();
        // 窗口里每次都只剩 1 次机会（2 - 0 - 1）。
        assert_eq!(e, Error::PairingFailed { attempts_left: 1 }, "第 {i} 次");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(p.host.pairing_paused_until(), None);
    let paused = std::iter::from_fn(|| p.host_events.try_recv())
        .filter(|e| matches!(e, HostEvent::PairingPaused { .. }))
        .count();
    assert_eq!(paused, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_server_reports_access_key_problems() {
    let server = start_server(ServerOpts {
        access_key: Some("对的密钥".into()),
        ..Default::default()
    })
    .await;
    let ok = vv_agent::check_server(&server.url(), Some("对的密钥"))
        .await
        .unwrap();
    assert!(ok.reflect);
    assert!(!ok.relay);
    assert_eq!(
        vv_agent::check_server(&server.url(), Some("错的密钥")).await,
        Err(Error::AccessDenied)
    );
    assert_eq!(
        vv_agent::check_server(&server.url(), None).await,
        Err(Error::AccessDenied)
    );
    // 没有服务器在听的端口。
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    assert!(matches!(
        vv_agent::check_server(&format!("http://127.0.0.1:{dead}"), None).await,
        Err(Error::ServerUnreachable(_))
    ));
    assert!(matches!(
        vv_agent::check_server("https://example.com", None).await,
        Err(Error::InvalidConfig(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_not_yet_accepting_says_it_is_starting() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut cfg = host_cfg(&server.url(), &hdir, sunshine.base);
    cfg.accept_controllers = false;
    let (host, _ev) = Host::start(cfg).await.unwrap();
    // 第一次连接（带配对码）：明确告知“对方正在启动”，不计配对失败。
    let dir = TempDir::new();
    let t0 = std::time::Instant::now();
    let (_c, mut ev) = Controller::start(
        ctl_cfg(&server.url(), &dir),
        &host.device_code(),
        Some(&host.pairing_code()),
    );
    let e = ev.wait_connected().await.unwrap_err();
    assert_eq!(e, Error::HostStarting, "{e:?}");
    assert_eq!(e.to_string(), "对方正在启动，请稍后再试");
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    assert!(host.trusted_devices().unwrap().is_empty());
    // 准备好之后可以配对。
    host.set_accepting(true);
    let (ctl, _ev, _) = connect(
        ctl_cfg(&server.url(), &dir),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    ctl.shutdown().await;
    // 已信任的设备在“正在启动”期间同样被告知稍后再试。
    host.set_accepting(false);
    let (_c, mut ev) = Controller::start(ctl_cfg(&server.url(), &dir), &host.device_code(), None);
    assert_eq!(ev.wait_connected().await.unwrap_err(), Error::HostStarting);
}

/// 直接用 iroh 当主控端，开一条配对流并发出 `Start`，读到 `Reply` 后把流留着不回应。
async fn start_pairing_and_stall(
    conn: &iroh::endpoint::Connection,
    code: &str,
) -> (iroh::endpoint::SendStream, iroh::endpoint::RecvStream) {
    use vv_proto::session::{PAIR_VERSION, PairMsg, STREAM_PAIR, encode_msg, to_hex};
    let (_st, msg) = spake2::Spake2::<spake2::Ed25519Group>::start_a(
        &spake2::Password::new(b"guess"),
        &spake2::Identity::new(b"a"),
        &spake2::Identity::new(b"b"),
    );
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&[STREAM_PAIR]).await.unwrap();
    let start = PairMsg::Start {
        version: PAIR_VERSION,
        device_code: code.into(),
        spake: to_hex(&msg),
    };
    send.write_all(&encode_msg(&start)).await.unwrap();
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await.unwrap();
    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
    recv.read_exact(&mut body).await.unwrap();
    let reply: PairMsg = serde_json::from_slice(&body).unwrap();
    assert!(matches!(reply, PairMsg::Reply { .. }), "{reply:?}");
    (send, recv)
}

/// 拖到“未配对连接”的时限快到时才开流，收到 `Reply`（已经能自己判断猜得对不对）后不回应：照样计一次失败。
/// 以前总时限会把整个握手掐断，不计失败，可以不受限制地一直猜。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_start_without_answer_still_counts_as_failure() {
    let mut p = host_only().await;
    p.host.debug_set_untrusted_timeout(Duration::from_secs(3));
    let code = p.host.device_code();
    let (_ep, conn) = raw_connect(&p.server.url(), &code, SecretKey::generate()).await;
    let t0 = std::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let _streams = start_pairing_and_stall(&conn, &code).await;
    let e = wait_host_event(&mut p.host_events, 25, |e| {
        matches!(e, HostEvent::PairingFailed { .. })
    })
    .await;
    let HostEvent::PairingFailed {
        consecutive_failures,
        ..
    } = e
    else {
        unreachable!()
    };
    assert_eq!(consecutive_failures, 1);
    assert!(
        t0.elapsed() > Duration::from_secs(4),
        "应当是等回应超时（而不是时限到了）才计的失败：{:?}",
        t0.elapsed()
    );
    // 立刻断开也一样计。
    let (_ep2, conn2) = raw_connect(&p.server.url(), &code, SecretKey::generate()).await;
    let _streams2 = start_pairing_and_stall(&conn2, &code).await;
    conn2.close(0u32.into(), b"bye");
    let e = wait_host_event(&mut p.host_events, 25, |e| {
        matches!(e, HostEvent::PairingFailed { .. })
    })
    .await;
    assert!(matches!(
        e,
        HostEvent::PairingFailed {
            consecutive_failures: 2,
            ..
        }
    ));
}

/// 连上后什么都不做：时限一到就断开，不计失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn silent_unpaired_connection_is_closed_without_counting() {
    let mut p = host_only().await;
    p.host.debug_set_untrusted_timeout(Duration::from_secs(1));
    let (_ep, conn) = raw_connect(
        &p.server.url(),
        &p.host.device_code(),
        SecretKey::generate(),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(8), conn.closed())
        .await
        .expect("应当被断开");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !std::iter::from_fn(|| p.host_events.try_recv())
            .any(|e| matches!(e, HostEvent::PairingFailed { .. }))
    );
}

/// 有人占着配对（收到 `Reply` 后不回应）时，后来的人不会一直干等：排队有上限，得到“正忙”，也不计他失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_pairing_is_told_busy() {
    let mut p = host_only().await;
    let code = p.host.device_code();
    let (_ep, conn) = raw_connect(&p.server.url(), &code, SecretKey::generate()).await;
    let _streams = start_pairing_and_stall(&conn, &code).await;
    let dir = TempDir::new();
    let t0 = std::time::Instant::now();
    let (_c, mut ev) = Controller::start(
        ctl_cfg(&p.server.url(), &dir),
        &code,
        Some(&p.host.pairing_code()),
    );
    assert_eq!(ev.wait_connected().await.unwrap_err(), Error::HostBusy);
    assert!(t0.elapsed() < Duration::from_secs(15), "{:?}", t0.elapsed());
    // 前一个最终只计一次失败；之后正确的配对码照常可用。
    wait_host_event(&mut p.host_events, 20, |e| {
        matches!(e, HostEvent::PairingFailed { .. })
    })
    .await;
    let (ctl, _ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &code,
        Some(&p.host.pairing_code()),
    )
    .await;
    ctl.shutdown().await;
}

/// 信任列表文件坏了：正在控制的连接不受影响；新设备照样能配对上（坏文件留作备份），之后免码重连。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupted_trust_list_does_not_lock_everyone_out() {
    let p = host_only().await;
    let file = p._host_dir.0.join("trusted-devices.json");
    let first = TempDir::new();
    let (ctl, _ev, info) = connect(
        ctl_cfg(&p.server.url(), &first),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    std::fs::write(&file, b"{\"devices\":[{").unwrap();
    // 定期检查每 2 秒一次：坏文件说明不了谁被移除了，连接和新的通道都照常。
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(ctl.is_connected());
    tcp_echo(info.local_addr(p.sunshine.base).unwrap(), 500).await;
    ctl.shutdown().await;

    let dir = TempDir::new();
    let (ctl, _ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    ctl.shutdown().await;
    assert_eq!(p.host.trusted_devices().unwrap().len(), 1);
    let (ctl, _ev, _) = connect(ctl_cfg(&p.server.url(), &dir), &p.host.device_code(), None).await;
    ctl.shutdown().await;
    let kept = std::fs::read_dir(&p._host_dir.0)
        .unwrap()
        .filter(|e| {
            let n = e.as_ref().unwrap().file_name();
            n.to_string_lossy()
                .starts_with("trusted-devices.json.损坏-")
        })
        .count();
    assert_eq!(kept, 1);
}

/// 被控端存不下信任列表：主控端得到明确的说明，不会以为配对成功；配对码是对的，也不计失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsaved_trust_is_reported_to_the_controller() {
    let mut p = host_only().await;
    // 用同名文件夹占住位置：读和写都会失败。
    std::fs::create_dir(p._host_dir.0.join("trusted-devices.json")).unwrap();
    let dir = TempDir::new();
    let (_c, mut ev) = Controller::start(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    );
    assert_eq!(ev.wait_connected().await.unwrap_err(), Error::HostStorage);
    assert!(vv_agent::known_hosts(&dir.0).unwrap().is_empty());
    let evs: Vec<_> = std::iter::from_fn(|| p.host_events.try_recv()).collect();
    assert!(
        evs.iter()
            .any(|e| matches!(e, HostEvent::Warning(w) if w.contains("保存信任列表失败")))
    );
    assert!(!evs.iter().any(|e| matches!(
        e,
        HostEvent::PairingFailed { .. } | HostEvent::Paired { .. }
    )));
}

/// 主控端记住的电脑列表坏了：说明一声、备份，重新输入配对码就能连，而不是连哪台都报读写文件失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupted_known_hosts_only_needs_pairing_again() {
    let p = host_only().await;
    let dir = TempDir::new();
    let code = p.host.device_code();
    let (ctl, _ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &code,
        Some(&p.host.pairing_code()),
    )
    .await;
    ctl.shutdown().await;
    std::fs::write(dir.0.join("known-hosts.json"), b"garbage").unwrap();
    let (_c, mut ev) = Controller::start(ctl_cfg(&p.server.url(), &dir), &code, None);
    wait_ctl_event(
        &mut ev,
        10,
        |e| matches!(e, ControllerEvent::Warning(w) if w.contains("损坏")),
    )
    .await;
    assert_eq!(
        ev.wait_connected().await.unwrap_err(),
        Error::PairingCodeRequired
    );
    let (ctl, _ev, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &code,
        Some(&p.host.pairing_code()),
    )
    .await;
    ctl.shutdown().await;
}

/// 主控端突然消失（应用被系统杀掉，来不及告别）：在它自己的运行时里启动，然后把运行时整个扔掉。
fn doomed_controller(
    cfg: vv_agent::ControllerConfig,
    code: &str,
    pairing: Option<&str>,
) -> (tokio::runtime::Runtime, Controller) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let ctl = rt.block_on(async {
        let (c, _ev, _) = connect(cfg, code, pairing).await;
        c
    });
    (rt, ctl)
}

/// 主控端不告别地消失、同一身份马上重新连上：旧连接立即作废，过了它的超时时间也不会误报“已断开”；
/// 新的那条真正断开时才报，而且只报一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vanished_controller_reconnecting_is_not_reported_as_gone() {
    let mut p = host_only().await;
    let dir = TempDir::new();
    let (cfg, code, pcode) = (
        ctl_cfg(&p.server.url(), &dir),
        p.host.device_code(),
        p.host.pairing_code(),
    );
    let (rt, first) =
        tokio::task::spawn_blocking(move || doomed_controller(cfg, &code, Some(&pcode)))
            .await
            .unwrap();
    wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::ControllerConnected { .. })
    })
    .await;
    rt.shutdown_background();
    std::mem::forget(first); // 不让它的 drop 去关连接
    let (ctl, _ev, info) =
        connect(ctl_cfg(&p.server.url(), &dir), &p.host.device_code(), None).await;
    // 旧连接自己的超时是 15 秒：等它过去。
    tokio::time::sleep(Duration::from_secs(17)).await;
    let evs: Vec<_> = std::iter::from_fn(|| p.host_events.try_recv()).collect();
    assert!(
        !evs.iter()
            .any(|e| matches!(e, HostEvent::ControllerDisconnected { .. })),
        "{evs:?}"
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, HostEvent::ControllerConnected { .. }))
    );
    tcp_echo(info.local_addr(p.sunshine.base).unwrap(), 500).await;
    ctl.shutdown().await;
    wait_host_event(&mut p.host_events, 5, |e| {
        matches!(e, HostEvent::ControllerDisconnected { .. })
    })
    .await;
}

/// 同一个数据目录上开了两个主控程序连同一台电脑：先来的那个带着原因结束，不重连，两边不会互相挤来挤去。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_controller_with_same_identity_ends_the_first_for_good() {
    let mut p = host_only().await;
    let dir = TempDir::new();
    let (_first, mut ev1, _) = connect(
        ctl_cfg(&p.server.url(), &dir),
        &p.host.device_code(),
        Some(&p.host.pairing_code()),
    )
    .await;
    let (second, mut ev2, info) =
        connect(ctl_cfg(&p.server.url(), &dir), &p.host.device_code(), None).await;
    let e = wait_ctl_event(&mut ev1, 5, |e| {
        matches!(
            e,
            ControllerEvent::Reconnecting { .. } | ControllerEvent::Disconnected { .. }
        )
    })
    .await;
    assert!(
        matches!(&e, ControllerEvent::Disconnected { error: Error::HostQuit { reason } }
            if reason.contains("另一个 vv远程")),
        "{e:?}"
    );
    tokio::time::sleep(Duration::from_secs(4)).await;
    while let Some(e) = ev2.try_recv() {
        assert!(
            !matches!(
                e,
                ControllerEvent::Reconnecting { .. } | ControllerEvent::Disconnected { .. }
            ),
            "{e:?}"
        );
    }
    tcp_echo(info.local_addr(p.sunshine.base).unwrap(), 500).await;
    assert_eq!(
        std::iter::from_fn(|| p.host_events.try_recv())
            .filter(|e| matches!(e, HostEvent::ControllerDisconnected { .. }))
            .count(),
        0
    );
    second.shutdown().await;
}
