//! 移动端主控会话的端到端测试：本机会合服务器 + 被控端 + 假 Sunshine。

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use common::*;
use vv_agent::{KeymapReply, keymap_handler, sunshine_pin_handler};
use vv_client::{Command, Event, MobileSession, PaceStatus, Stage};

fn wrong_code(right: &str) -> String {
    let n: u32 = right.parse().unwrap();
    format!("{:06}", (n + 1) % 1_000_000)
}

/// 首次连接的完整流程：要配对码 → 提供 → 隧道就绪 → 提交画面配对 PIN（对方收到）→ 测速 → 选定画质 →
/// 平滑发送码率被对方收到；隧道照常转发；关闭后对方知道主控端退出了。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_connection_full_flow() {
    let w = world().await;
    // 被控端应用：记下收到的画面配对 PIN 和键位方案请求。
    let pins: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let p2 = pins.clone();
    w.host
        .set_sunshine_pin_handler(sunshine_pin_handler(move |req| {
            let pins = p2.clone();
            async move {
                pins.lock()
                    .unwrap()
                    .push((req.pin, req.client_name, req.peer_name));
                Ok(())
            }
        }));
    let schemes: Arc<Mutex<Vec<String>>> = Arc::default();
    let s2 = schemes.clone();
    w.host.set_keymap_handler(keymap_handler(move |req| {
        let s = s2.clone();
        async move {
            s.lock().unwrap().push(req.scheme);
            KeymapReply::applied()
        }
    }));

    let dir = TempDir::new();
    let mut s = start(mobile_cfg(&w, &dir));
    let e = s
        .wait(15, |e| matches!(e, Event::PairingCodeRequired { .. }))
        .await;
    let Event::PairingCodeRequired {
        wrong_code,
        attempts_left,
        ..
    } = e
    else {
        unreachable!()
    };
    assert!(!wrong_code);
    assert_eq!(attempts_left, None);
    s.session.provide_pairing_code(&w.host.pairing_code());
    s.wait(
        15,
        |e| matches!(e, Event::Paired { host_name } if host_name == "测试被控端"),
    )
    .await;
    let Event::TunnelReady(t) = s.wait(15, |e| matches!(e, Event::TunnelReady(_))).await else {
        unreachable!()
    };
    assert_eq!(t.host_name, "测试被控端");
    assert_eq!(t.listen_ip, "127.0.0.1");
    assert_eq!(t.https_port, t.http_port - 5);
    assert_eq!(
        t.tcp_ports,
        vec![t.http_port - 5, t.http_port, t.http_port + 21]
    );
    assert_eq!(t.udp_ports.len(), 4);
    assert_eq!(t.moonlight_address, format!("127.0.0.1:{}", t.http_port));
    assert!(t.probe_supported && t.pace_supported);
    // 对方被请求按默认键位处理按键（第一版不做 Mac 键位方案）。
    assert_eq!(*schemes.lock().unwrap(), vec!["default".to_string()]);
    // 隧道照常转发（HTTP 基准端口）。
    tcp_echo(
        format!("127.0.0.1:{}", t.http_port).parse().unwrap(),
        20_000,
    )
    .await;

    // 画面配对与测速并行：测速是自动开始的，这时提交 PIN。
    s.session.submit_pin("4321", Some("我的平板"));
    let mut quality = None;
    let mut pin_ok = None;
    let mut pace = None;
    tokio::time::timeout(Duration::from_secs(30), async {
        while quality.is_none() || pin_ok.is_none() || pace.is_none() {
            match s.events.recv().await.expect("事件流结束") {
                Event::QualityChosen(q) => quality = Some(q),
                Event::PinResult { ok, .. } => pin_ok = Some(ok),
                Event::Pace {
                    status, pace_kbps, ..
                } => pace = Some((status, pace_kbps)),
                Event::Ended { .. } => panic!("会话提前结束"),
                _ => {}
            }
        }
    })
    .await
    .expect("等待画质、PIN 结果和平滑发送超时");
    assert_eq!(pin_ok, Some(true));
    assert_eq!(
        *pins.lock().unwrap(),
        vec![(
            "4321".to_string(),
            "我的平板".to_string(),
            "测试平板".to_string()
        )]
    );
    let q = quality.unwrap();
    assert_eq!(q.probe.outcome, "measured", "{q:?}");
    assert!(q.bitrate_kbps >= 1000 && q.bitrate_kbps <= 20_000, "{q:?}");
    assert!(q.width >= 1280 && q.height >= 720 && q.fps >= 30, "{q:?}");
    assert!(!q.reason.is_empty());
    let (status, pace_kbps) = pace.unwrap();
    assert_eq!(status, PaceStatus::Applied);
    assert_eq!(
        pace_kbps,
        (q.bitrate_kbps as f64 * vv_client::quality::PACE_FACTOR).round() as u32
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.host.stats().pace_kbps, pace_kbps as u64);

    // 调用方覆盖平滑发送速率。
    s.session.command(Command::SetPace {
        bitrate_kbps: None,
        pace_kbps: Some(3_000),
    });
    s.wait(5, |e| {
        matches!(
            e,
            Event::Pace {
                status: PaceStatus::Applied,
                pace_kbps: 3_000,
                ..
            }
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.host.stats().pace_kbps, 3_000);

    // 串流开始 / 停止：统计照常。
    s.session.stream_started(None);
    let e = s
        .wait(10, |e| matches!(e, Event::LinkStats(l) if l.streaming))
        .await;
    let Event::LinkStats(l) = e else {
        unreachable!()
    };
    assert!(l.path.is_some());
    s.session.stream_stopped();

    s.session.close();
    let (_, end) = s.until_end(10).await;
    assert_eq!(
        end,
        Event::Ended {
            ok: true,
            code: "closed".into(),
            message: "已断开。".into(),
            by_peer: false
        }
    );
}

/// 配对码输错：收到 `pairing_code_required`（`wrong_code`、剩余次数），再给对的就连上。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_pairing_code_then_right_one() {
    let w = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(wrong_code(&w.host.pairing_code()));
    let mut s = start(cfg);
    s.wait(10, |e| {
        matches!(
            e,
            Event::Stage {
                stage: Stage::Pairing,
                ..
            }
        )
    })
    .await;
    let e = s
        .wait(15, |e| matches!(e, Event::PairingCodeRequired { .. }))
        .await;
    let Event::PairingCodeRequired {
        wrong_code,
        attempts_left,
        message,
    } = e
    else {
        unreachable!()
    };
    assert!(wrong_code);
    let left = attempts_left.expect("应有剩余次数");
    assert!(left >= 1, "{left}");
    assert!(message.contains(&format!("再错 {left} 次")), "{message}");
    // 格式不对的配对码：同样要求重新输入（不结束会话）。
    s.session.provide_pairing_code("12");
    let e = s
        .wait(10, |e| matches!(e, Event::PairingCodeRequired { .. }))
        .await;
    assert!(
        matches!(
            e,
            Event::PairingCodeRequired {
                wrong_code: true,
                attempts_left: None,
                ..
            }
        ),
        "{e:?}"
    );
    s.session.provide_pairing_code(&w.host.pairing_code());
    s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await;
    s.session.close();
    s.until_end(10).await;
}

/// 已信任的设备再次连接不要配对码；对方没有键位处理时直接就绪。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trusted_device_reconnects_without_code() {
    let w = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.auto_probe = false;
    let mut s = start(cfg.clone());
    s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await;
    s.session.close();
    s.until_end(10).await;

    // 第二次：同一个数据目录，不给配对码。
    cfg.pairing_code = None;
    cfg.local_base_port = Some(free_base());
    let mut s = start(cfg);
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let e = s.events.recv().await.unwrap();
            let done = matches!(e, Event::TunnelReady(_) | Event::Ended { .. });
            seen.push(e);
            if done {
                break;
            }
        }
    })
    .await
    .expect("超时");
    assert!(
        matches!(seen.last(), Some(Event::TunnelReady(_))),
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::PairingCodeRequired { .. } | Event::Paired { .. })),
        "{seen:?}"
    );
    assert!(seen.iter().any(|e| matches!(
        e,
        Event::Stage {
            stage: Stage::Connecting,
            ..
        }
    )));
    // auto_probe 关掉时由调用方发起测速。
    s.session.probe();
    s.wait(20, |e| matches!(e, Event::QualityChosen(_))).await;
    s.session.close();
    s.until_end(10).await;
}

/// 本机记得对方，但对方已经把本机从信任列表里移除：不能报错结束（那样再连还是一样，用户没处输配对码），
/// 而是像第一次连接那样要配对码；输对了就重新配对并连上。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removed_from_trust_list_asks_for_pairing_code_again() {
    let w = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.auto_probe = false;
    let mut s = start(cfg.clone());
    s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await;
    s.session.close();
    s.until_end(10).await;

    // 对方把所有已信任的设备都移除。
    for d in w.host.trusted_devices().unwrap() {
        w.host.revoke(&d.peer_id).unwrap();
    }
    assert!(w.host.trusted_devices().unwrap().is_empty());

    // 再连：同一个数据目录（本机还记得对方），不给配对码。
    cfg.pairing_code = None;
    cfg.local_base_port = Some(free_base());
    let mut s = start(cfg);
    let e = s
        .wait(20, |e| {
            matches!(e, Event::PairingCodeRequired { .. } | Event::Ended { .. })
        })
        .await;
    match e {
        Event::PairingCodeRequired {
            wrong_code,
            message,
            ..
        } => {
            assert!(!wrong_code);
            assert!(message.contains("重新配对"), "{message}");
        }
        other => panic!("应当要配对码，而不是结束：{other:?}"),
    }
    s.session.provide_pairing_code(&w.host.pairing_code());
    s.wait(20, |e| matches!(e, Event::Paired { .. })).await;
    s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await;
    assert_eq!(w.host.trusted_devices().unwrap().len(), 1);
    s.session.close();
    s.until_end(10).await;
}

/// 被控端主动退出：收到 `host_quit`，会话结束（`by_peer`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_quit_ends_session() {
    let w = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.auto_probe = false;
    let mut s = start(cfg);
    s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await;
    s.session.stream_started(Some(5_000));
    w.host.shutdown_with("对方关闭了“允许控制本机”").await;
    let (seen, end) = s.until_end(10).await;
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::HostQuit { message } if message.contains("允许控制本机"))),
        "{seen:?}"
    );
    let Event::Ended {
        ok,
        code,
        by_peer,
        message,
    } = end
    else {
        unreachable!()
    };
    assert!(!ok && by_peer, "{message}");
    assert_eq!(code, "host_quit");
    assert!(
        !seen.iter().any(|e| matches!(e, Event::Reconnecting { .. })),
        "对方主动退出不应重连：{seen:?}"
    );
    assert!(s.session.is_ended());
}

/// 网络中断：收到 `reconnecting`，之后 `reconnected`，隧道照常可用；网络变化通知无害。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn network_break_reconnects() {
    let w = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.auto_probe = false;
    let mut s = start(cfg);
    let Event::TunnelReady(t) = s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await else {
        unreachable!()
    };
    s.session.network_changed();
    w.host.debug_drop_connections();
    s.wait(10, |e| matches!(e, Event::Reconnecting { .. }))
        .await;
    s.wait(25, |e| matches!(e, Event::Reconnected { .. })).await;
    s.session.network_changed();
    tcp_echo(
        format!("127.0.0.1:{}", t.http_port).parse().unwrap(),
        10_000,
    )
    .await;
    s.session.close();
    let (_, end) = s.until_end(10).await;
    assert!(matches!(end, Event::Ended { ok: true, .. }), "{end:?}");
}

/// 关闭后再发命令是无害的空操作；可以在别的线程关闭；drop 也会干净收尾。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commands_after_close_are_harmless() {
    let w = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.auto_probe = false;
    let s = start(cfg.clone());
    let common::Sess {
        session,
        mut events,
    } = s;
    let session = Arc::new(session);
    // 等就绪。
    tokio::time::timeout(Duration::from_secs(20), async {
        while !matches!(events.recv().await, Some(Event::TunnelReady(_))) {}
    })
    .await
    .unwrap();
    // 在另一个（非 tokio）线程关闭。
    let s2 = session.clone();
    std::thread::spawn(move || s2.close()).join().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(events.recv().await, Some(Event::Ended { .. })) {}
    })
    .await
    .unwrap();
    // 之后的命令什么也不做，也不再有事件。
    session.probe();
    session.submit_pin("1234", None);
    session.close();
    assert!(session.command_json(r#"{"cmd":"network_changed"}"#).is_ok());
    assert!(session.command_json("不是 JSON").is_err());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(events.try_recv().is_err());
    assert!(session.is_ended());

    // drop（不调用 close）：照样告别、收尾，最后发 ended。
    cfg.local_base_port = Some(free_base());
    let mut s = start(cfg);
    s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await;
    let common::Sess {
        session,
        mut events,
    } = s;
    drop(session);
    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(e @ Event::Ended { .. }) = events.recv().await {
                return e;
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(end, Event::Ended { ok: true, .. }), "{end:?}");
}

/// 回调里再发命令不会死锁：就绪时在回调里发测速、网络变化，选好画质时在回调里关闭。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commands_from_callback_do_not_deadlock() {
    let w = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.auto_probe = false;
    let slot: Arc<OnceLock<Arc<MobileSession>>> = Arc::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let (slot2, calls2) = (slot.clone(), calls.clone());
    let session = MobileSession::start(cfg, move |e| {
        calls2.fetch_add(1, Ordering::SeqCst);
        // 回调可能在 slot 填好之前就来了（例如很快的 stage 事件），那时什么也不做。
        if let Some(s) = slot2.get() {
            match &e {
                Event::TunnelReady(_) => {
                    s.network_changed();
                    s.probe();
                    s.probe();
                    s.submit_pin("0000", None);
                }
                Event::QualityChosen(_) => s.close(),
                _ => {}
            }
        }
        let _ = tx.send(e);
    })
    .unwrap();
    let _ = slot.set(Arc::new(session));
    let end = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            match rx.recv().await {
                Some(e @ Event::Ended { .. }) => return e,
                Some(_) => {}
                None => panic!("事件流在 ended 之前结束"),
            }
        }
    })
    .await
    .expect("回调里发命令后会话没有结束（死锁？）");
    assert!(matches!(end, Event::Ended { ok: true, .. }), "{end:?}");
    assert!(calls.load(Ordering::SeqCst) > 3);
}

/// 配置有误时很快结束，代码稳定。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_config_ends_quickly() {
    let dir = TempDir::new();
    let mut s = start(vv_client::MobileConfig::new(
        "http://127.0.0.1:1",
        dir.0.clone(),
        "12345",
    ));
    let (_, end) = s.until_end(5).await;
    assert!(
        matches!(&end, Event::Ended { ok: false, code, .. } if code == "invalid_device_code"),
        "{end:?}"
    );
    let mut s = start(vv_client::MobileConfig::new("", dir.0.clone(), "123456789"));
    let (_, end) = s.until_end(5).await;
    assert!(
        matches!(&end, Event::Ended { code, .. } if code == "invalid_config"),
        "{end:?}"
    );
    // 服务器连不上。
    let mut s = start(vv_client::MobileConfig::new(
        "http://127.0.0.1:9",
        dir.0.clone(),
        "123456789",
    ));
    let (_, end) = s.until_end(30).await;
    assert!(
        matches!(&end, Event::Ended { code, .. } if code == "server_unreachable"),
        "{end:?}"
    );
    assert!(MobileSession::start_json("{", |_| {}).is_err());
}

/// 对方的键鼠受阻状态：连上之前就受阻的，连上后补发一次；恢复时再发一次。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_input_state_is_passed_through() {
    let w = world().await;
    w.host
        .set_input_block(Some(vv_agent::InputBlock::SecureDesktop));
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.auto_probe = false;
    let mut s = start(cfg);
    let e = s.wait(20, |e| matches!(e, Event::HostInput { .. })).await;
    assert!(
        matches!(&e, Event::HostInput { blocked: true, reason: Some(r), message: Some(_) } if r == "secure_desktop"),
        "{e:?}"
    );
    w.host.set_input_block(None);
    let e = s.wait(10, |e| matches!(e, Event::HostInput { .. })).await;
    assert_eq!(
        e,
        Event::HostInput {
            blocked: false,
            reason: None,
            message: None
        }
    );
    s.session.close();
    let (seen, _) = s.until_end(10).await;
    assert!(
        !seen.iter().any(|e| matches!(e, Event::HostInput { .. })),
        "状态没变时不应重复发：{seen:?}"
    );
}

/// 麦克风：隧道就绪时报一次状态（对方可以用、关着）；打开后把声音交进来，对方收到并写进文件；
/// 关掉后对方停止；对方不支持麦克风时打开会报原因。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mic_on_mobile() {
    let wav_dir = TempDir::new();
    let wav = wav_dir.0.join("mic.wav");
    let w = world_with_mic(Some(Arc::new(vv_agent::mic::wav::WavBackend::new(&wav)))).await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.auto_probe = false;
    let mut s = start(cfg);
    s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await;
    // 隧道就绪时的状态，以及之后对方说“可以用”。
    let e = s
        .wait(
            10,
            |e| matches!(e, Event::Mic { state: Some(st), .. } if st == "ready"),
        )
        .await;
    let Event::Mic {
        supported,
        on,
        sending,
        device,
        message,
        ..
    } = e
    else {
        unreachable!()
    };
    assert!(supported && !on && !sending && message.is_none());
    assert!(device.unwrap().contains("mic.wav"));
    // 关着时交进来的声音丢掉。
    s.session.push_mic_pcm(&[1000i16; 960]);
    s.session.set_mic(true);
    s.wait(10, |e| matches!(e, Event::Mic { sending: true, .. }))
        .await;
    // 像 AudioRecord 那样每 10 毫秒交一段，交 1 秒。
    let mut ph = 0;
    for _ in 0..50 {
        let f = vv_agent::mic::pcm::voice_frame(440.0, 0.3, &mut ph);
        s.session.push_mic_pcm(&f[..480]);
        tokio::time::sleep(Duration::from_millis(10)).await;
        s.session.push_mic_pcm(&f[480..]);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let act = w.host.mic_active().expect("对方正在播放");
    assert!(act.stats.jitter.packets >= 45, "{:?}", act.stats);
    s.session.set_mic(false);
    s.wait(10, |e| {
        matches!(
            e,
            Event::Mic {
                on: false,
                sending: false,
                ..
            }
        )
    })
    .await;
    let t0 = std::time::Instant::now();
    while w.host.mic_active().is_some() && t0.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(w.host.mic_active().is_none());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let pcm = vv_agent::mic::wav::read_wav(&wav).unwrap();
    let hz = vv_agent::mic::pcm::dominant_hz(&pcm, 300, 600);
    assert!((435.0..445.0).contains(&hz), "主频 {hz} Hz");
    s.session.close();
    s.until_end(10).await;

    // 对方不支持麦克风：打开时报原因，`on` 仍为假。
    let w2 = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w2, &dir);
    cfg.pairing_code = Some(w2.host.pairing_code());
    cfg.auto_probe = false;
    let mut s = start(cfg);
    let e = s.wait(20, |e| matches!(e, Event::Mic { .. })).await;
    assert!(
        matches!(
            e,
            Event::Mic {
                supported: false,
                on: false,
                ..
            }
        ),
        "{e:?}"
    );
    s.session.set_mic(true);
    let e = s
        .wait(10, |e| {
            matches!(
                e,
                Event::Mic {
                    message: Some(_),
                    ..
                }
            )
        })
        .await;
    let Event::Mic {
        on,
        message: Some(m),
        ..
    } = e
    else {
        unreachable!()
    };
    assert!(!on && m.contains("版本较旧"), "{m}");
    s.session.close();
    s.until_end(10).await;
}

/// 副屏：连上后先请对方准备副屏（`extend` 事件在 `tunnel_ready` 之前），准备好时选定的画质按虚拟屏的模式；
/// 关闭时告诉对方结束副屏。对方没装驱动时说明原因，隧道照常就绪（调用方可以改为普通控制）；
/// 对方版本较旧时说“不支持”。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extend_display_on_mobile() {
    use vv_agent::{ExtendMode, ExtendReply, HostEvent, extend_handler};
    let mut w = world_with(|hc| hc.extend_display = true).await;
    let seen: Arc<Mutex<Vec<ExtendMode>>> = Arc::default();
    let s2 = seen.clone();
    w.host.set_extend_handler(extend_handler(move |req| {
        let s = s2.clone();
        async move {
            s.lock().unwrap().push(req.mode);
            // 被控端只能建 1920×1080。
            ExtendReply::ready(ExtendMode {
                width: 1920,
                height: 1080,
                fps: req.mode.fps,
            })
        }
    }));
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.extend_display = true;
    cfg.quality.screen_width = 2800;
    cfg.quality.screen_height = 2000;
    cfg.quality.screen_refresh_hz = 144.0;
    cfg.quality.max_fps = Some(60);
    let mut s = start(cfg);
    let mut order = Vec::new();
    let q = s
        .wait(30, |e| {
            match e {
                Event::Extend { .. } => order.push("extend"),
                Event::TunnelReady(_) => order.push("tunnel_ready"),
                _ => {}
            }
            matches!(e, Event::QualityChosen(_))
        })
        .await;
    assert_eq!(order, vec!["extend", "tunnel_ready"]);
    // 请求按平板屏幕在标准档里选（2K）、帧率按设置的上限（60）。
    assert_eq!(
        *seen.lock().unwrap(),
        vec![ExtendMode {
            width: 2560,
            height: 1440,
            fps: 60
        }]
    );
    let Event::QualityChosen(q) = q else {
        unreachable!()
    };
    assert_eq!((q.width, q.height, q.fps), (1920, 1080, 60));
    assert!(
        q.summary.starts_with("副屏 1920×1080 · 60 帧"),
        "{}",
        q.summary
    );
    s.session.close();
    s.until_end(10).await;
    let e = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(HostEvent::ExtendEnded { reason, .. }) = w.host_events.recv().await {
                return reason;
            }
        }
    })
    .await
    .unwrap();
    assert!(e == "对方结束了副屏" || e == "连接已断开", "{e}");

    // 对方没装驱动。
    w.host.set_extend_handler(extend_handler(|req| async move {
        ExtendReply::refused("driver_missing", req.mode, "没有装 Virtual Display Driver")
    }));
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    cfg.pairing_code = Some(w.host.pairing_code());
    cfg.extend_display = true;
    cfg.auto_probe = false;
    let mut s = start(cfg);
    let e = s.wait(30, |e| matches!(e, Event::Extend { .. })).await;
    let Event::Extend { state, message, .. } = e else {
        unreachable!()
    };
    assert_eq!(state, "driver_missing");
    let m = message.unwrap();
    assert!(
        m.contains("没有装虚拟显示器驱动") && m.contains("Virtual Display Driver"),
        "{m}"
    );
    s.wait(10, |e| matches!(e, Event::TunnelReady(_))).await;
    s.session.close();
    s.until_end(10).await;

    // 旧版本的被控端（不声明副屏）。
    let old = world().await;
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&old, &dir);
    cfg.pairing_code = Some(old.host.pairing_code());
    cfg.extend_display = true;
    cfg.auto_probe = false;
    let mut s = start(cfg);
    let e = s.wait(30, |e| matches!(e, Event::Extend { .. })).await;
    let Event::Extend { state, .. } = e else {
        unreachable!()
    };
    assert_eq!(state, "unsupported");
    s.wait(10, |e| matches!(e, Event::TunnelReady(_))).await;
    s.session.close();
    s.until_end(10).await;
}
