//! JSON 约定：配置、命令、事件的字段名和取值固定在这里。Java 侧照着 `JAVA接口说明.md` 解析，
//! **这些测试失败说明对外约定变了**——除非同时改了 Java 侧和说明文件，否则不要改测试去迁就代码。

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use serde_json::{Value, json};
use vv_client::stream::{BitrateMode, Resolution};
use vv_client::{
    Command, Event, LineLevelName, LinkStats, MobileConfig, PaceStatus, PathLabel, ProbeSummary,
    QualityInfo, QualityPrefs, Stage, TunnelInfo,
};

fn to_value(e: &Event) -> Value {
    serde_json::from_str(&e.to_json()).unwrap()
}

/// 序列化成约定的样子，再读回来不变。
fn check_event(e: Event, want: Value) {
    assert_eq!(to_value(&e), want, "{}", e.to_json());
    let back: Event = serde_json::from_value(want).unwrap();
    assert_eq!(back, e);
}

#[test]
fn config_full_and_minimal() {
    let full = r#"{
        "server": "1.2.3.4",
        "access_key": "密钥",
        "data_dir": "/data/user/0/com.vvremote.android/files/vv",
        "device_name": "我的平板",
        "device_code": "123 456 789",
        "pairing_code": "654321",
        "quality": {
            "bitrate": {"mode": "auto", "max_mbps": 30},
            "max_resolution": "1440p",
            "max_fps": 120,
            "screen_width": 2560,
            "screen_height": 1600,
            "screen_refresh_hz": 120.0
        },
        "listen_ip": "127.0.0.1",
        "auto_probe": true
    }"#;
    let c: MobileConfig = serde_json::from_str(full).unwrap();
    assert_eq!(c.server, "1.2.3.4");
    assert_eq!(c.access_key.as_deref(), Some("密钥"));
    assert_eq!(
        c.data_dir,
        PathBuf::from("/data/user/0/com.vvremote.android/files/vv")
    );
    assert_eq!(c.device_name, "我的平板");
    assert_eq!(c.device_code, "123 456 789");
    assert_eq!(c.pairing_code.as_deref(), Some("654321"));
    assert_eq!(
        c.quality,
        QualityPrefs {
            bitrate: BitrateMode::Auto { max_mbps: 30 },
            max_resolution: Some(Resolution::P1440),
            max_fps: Some(120),
            screen_width: 2560,
            screen_height: 1600,
            screen_refresh_hz: 120.0,
        }
    );
    assert_eq!(c.listen_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert!(c.auto_probe);
    assert_eq!(c.local_base_port, None);
    // 往返。
    let back: MobileConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
    assert_eq!(back, c);

    // 最少的写法：其余取默认值。
    let min: MobileConfig = serde_json::from_str(
        r#"{"server":"http://a:7843","data_dir":"/x","device_code":"123456789"}"#,
    )
    .unwrap();
    assert_eq!(min.access_key, None);
    assert_eq!(min.device_name, "");
    assert_eq!(min.pairing_code, None);
    assert_eq!(min.quality, QualityPrefs::default());
    assert_eq!(min.quality.bitrate, BitrateMode::Auto { max_mbps: 20 });
    assert_eq!(min.listen_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert!(min.auto_probe);
    // 其它写法：固定码率、分辨率自动（null）、4k。
    let q: QualityPrefs = serde_json::from_value(json!({
        "bitrate": {"mode": "fixed", "mbps": 12},
        "max_resolution": null,
        "max_fps": null
    }))
    .unwrap();
    assert_eq!(q.bitrate, BitrateMode::Fixed { mbps: 12 });
    assert_eq!(q.max_resolution, None);
    for (s, r) in [
        ("720p", Resolution::P720),
        ("1080p", Resolution::P1080),
        ("1440p", Resolution::P1440),
        ("4k", Resolution::P2160),
    ] {
        let q: QualityPrefs = serde_json::from_value(json!({ "max_resolution": s })).unwrap();
        assert_eq!(q.max_resolution, Some(r));
    }
    // 缺必填项时报错。
    assert!(serde_json::from_str::<MobileConfig>(r#"{"server":"a","data_dir":"/x"}"#).is_err());
    // 没有 servers 时是空的，序列化时也不写（与旧版本的配置一模一样）。
    assert!(min.servers.is_empty());
    assert!(!serde_json::to_string(&min).unwrap().contains("servers"));
    // 副屏：默认不是；为 false 时不写；写了 true 能读出来。
    assert!(!min.extend_display);
    assert!(
        !serde_json::to_string(&min)
            .unwrap()
            .contains("extend_display")
    );
    let ext: MobileConfig = serde_json::from_str(
        r#"{"server":"http://a:7843","data_dir":"/x","device_code":"123456789","extend_display":true}"#,
    )
    .unwrap();
    assert!(ext.extend_display);
}

/// 新增的候选地址数组 `servers`（一般来自连接码）：可以和 `server` 一起给，也可以只给它。
#[test]
fn config_with_server_candidates() {
    let c: MobileConfig = serde_json::from_str(
        r#"{"server":"http://192.168.1.23:7843",
            "servers":["http://192.168.1.23:7843","http://[2001:db8::23]:7843","vv.example.com:9000"],
            "data_dir":"/x","device_code":"123456789"}"#,
    )
    .unwrap();
    assert_eq!(c.servers.len(), 3);
    assert_eq!(c.servers[2], "vv.example.com:9000");
    let back: MobileConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
    assert_eq!(back, c);
    // 只给 servers（server 省略）。
    let only: MobileConfig = serde_json::from_str(
        r#"{"servers":["http://192.168.1.23:7843"],"data_dir":"/x","device_code":"123456789"}"#,
    )
    .unwrap();
    assert_eq!(only.server, "");
    assert_eq!(only.servers, vec!["http://192.168.1.23:7843".to_string()]);
}

/// 解析连接码的 JSON（JNI `nativeParseJoinCode` 的返回值）。
#[test]
fn join_code_json() {
    let code = vv_client::servers::join_code_for(
        &[
            "http://192.168.1.23:7843".into(),
            "http://[2001:db8::23]:7843".into(),
        ],
        Some("0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4"),
        Some("书房电脑"),
    )
    .unwrap();
    let v: Value = serde_json::from_str(&vv_client::servers::parse_join_code_json(&format!(
        "  “{code}”\n"
    )))
    .unwrap();
    assert_eq!(
        v,
        json!({
            "ok": true,
            "servers": ["http://192.168.1.23:7843", "http://[2001:db8::23]:7843"],
            "access_key": "0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4",
            "name": "书房电脑"
        })
    );
    let v: Value = serde_json::from_str(&vv_client::servers::parse_join_code_json(
        &code[..code.len() - 4],
    ))
    .unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["code"], "damaged");
    assert!(v["message"].is_string());
    assert_eq!(v.as_object().unwrap().len(), 3, "{v}");
    for (input, code) in [
        ("", "empty"),
        ("http://1.2.3.4:7843", "not_join_code"),
        ("VV9ABCDEFGHJKMNPQRST", "newer_version"),
    ] {
        let v: Value =
            serde_json::from_str(&vv_client::servers::parse_join_code_json(input)).unwrap();
        assert_eq!(
            (v["ok"].as_bool(), v["code"].as_str()),
            (Some(false), Some(code)),
            "{input}"
        );
    }
}

#[test]
fn commands() {
    let cases: Vec<(&str, Command)> = vec![
        (
            r#"{"cmd":"pairing_code","code":"123456"}"#,
            Command::PairingCode {
                code: "123456".into(),
            },
        ),
        (
            r#"{"cmd":"submit_pin","pin":"1234"}"#,
            Command::SubmitPin {
                pin: "1234".into(),
                client_name: None,
            },
        ),
        (
            r#"{"cmd":"submit_pin","pin":"1234","client_name":"我的平板"}"#,
            Command::SubmitPin {
                pin: "1234".into(),
                client_name: Some("我的平板".into()),
            },
        ),
        (r#"{"cmd":"probe"}"#, Command::Probe),
        (
            r#"{"cmd":"set_pace","bitrate_kbps":8000}"#,
            Command::SetPace {
                bitrate_kbps: Some(8000),
                pace_kbps: None,
            },
        ),
        (
            r#"{"cmd":"set_pace","pace_kbps":0}"#,
            Command::SetPace {
                bitrate_kbps: None,
                pace_kbps: Some(0),
            },
        ),
        (
            r#"{"cmd":"stream_started","bitrate_kbps":8000}"#,
            Command::StreamStarted {
                bitrate_kbps: Some(8000),
            },
        ),
        (
            r#"{"cmd":"stream_started"}"#,
            Command::StreamStarted { bitrate_kbps: None },
        ),
        (r#"{"cmd":"stream_stopped"}"#, Command::StreamStopped),
        (r#"{"cmd":"network_changed"}"#, Command::NetworkChanged),
        (r#"{"cmd":"mic","on":true}"#, Command::Mic { on: true }),
        (r#"{"cmd":"mic","on":false}"#, Command::Mic { on: false }),
        (r#"{"cmd":"close"}"#, Command::Close),
    ];
    for (text, cmd) in cases {
        assert_eq!(Command::from_json(text).unwrap(), cmd, "{text}");
        // 往返。
        let again = serde_json::to_string(&cmd).unwrap();
        assert_eq!(Command::from_json(&again).unwrap(), cmd);
    }
    assert!(Command::from_json(r#"{"cmd":"self_destruct"}"#).is_err());
    assert!(Command::from_json(r#"{"code":"123456"}"#).is_err());
}

#[test]
fn events() {
    check_event(
        Event::Stage {
            stage: Stage::Connecting,
            text: "正在查找并连接对方电脑…".into(),
        },
        json!({"type":"stage","stage":"connecting","text":"正在查找并连接对方电脑…"}),
    );
    for (s, name) in [
        (Stage::Pairing, "pairing"),
        (Stage::PreparingRemote, "preparing_remote"),
        (Stage::Probing, "probing"),
    ] {
        assert_eq!(serde_json::to_value(s).unwrap(), json!(name));
    }
    check_event(
        Event::PairingCodeRequired {
            wrong_code: true,
            attempts_left: Some(2),
            message: "配对码不对".into(),
        },
        json!({"type":"pairing_code_required","wrong_code":true,"attempts_left":2,"message":"配对码不对"}),
    );
    check_event(
        Event::PairingCodeRequired {
            wrong_code: false,
            attempts_left: None,
            message: "第一次连接".into(),
        },
        json!({"type":"pairing_code_required","wrong_code":false,"attempts_left":null,"message":"第一次连接"}),
    );
    check_event(
        Event::Paired {
            host_name: "书房电脑".into(),
        },
        json!({"type":"paired","host_name":"书房电脑"}),
    );
    check_event(
        Event::TunnelReady(TunnelInfo {
            host_name: "书房电脑".into(),
            host_id: "abcdef".into(),
            listen_ip: "127.0.0.1".into(),
            http_port: 47989,
            https_port: 47984,
            tcp_ports: vec![47984, 47989, 48010],
            udp_ports: vec![47998, 47999, 48000, 48001],
            moonlight_address: "127.0.0.1:47989".into(),
            path: Some(PathLabel::Direct),
            rtt_ms: Some(12.5),
            probe_supported: true,
            pace_supported: true,
        }),
        json!({
            "type":"tunnel_ready",
            "host_name":"书房电脑",
            "host_id":"abcdef",
            "listen_ip":"127.0.0.1",
            "http_port":47989,
            "https_port":47984,
            "tcp_ports":[47984,47989,48010],
            "udp_ports":[47998,47999,48000,48001],
            "moonlight_address":"127.0.0.1:47989",
            "path":"direct",
            "rtt_ms":12.5,
            "probe_supported":true,
            "pace_supported":true
        }),
    );
    check_event(
        Event::QualityChosen(QualityInfo {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 2600,
            summary: "720P · 60 帧 · 2.6 Mbps".into(),
            reason: "测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps".into(),
            notice: Some("测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps".into()),
            detail: "细节".into(),
            probe: ProbeSummary {
                outcome: "measured".into(),
                estimate_kbps: Some(3900),
                at_least: false,
                clean_kbps: Some(3900),
                rtt_ms: Some(250.0),
                text: "摘要".into(),
            },
        }),
        json!({
            "type":"quality_chosen",
            "width":1280,"height":720,"fps":60,"bitrate_kbps":2600,
            "summary":"720P · 60 帧 · 2.6 Mbps",
            "reason":"测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps",
            "notice":"测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps",
            "detail":"细节",
            "probe":{"outcome":"measured","estimate_kbps":3900,"at_least":false,"clean_kbps":3900,"rtt_ms":250.0,"text":"摘要"}
        }),
    );
    check_event(
        Event::Pace {
            status: PaceStatus::Applied,
            pace_kbps: 3900,
            message: None,
        },
        json!({"type":"pace","status":"applied","pace_kbps":3900,"message":null}),
    );
    for (s, name) in [
        (PaceStatus::Unsupported, "unsupported"),
        (PaceStatus::Pending, "pending"),
        (PaceStatus::Failed, "failed"),
    ] {
        assert_eq!(serde_json::to_value(s).unwrap(), json!(name));
    }
    check_event(
        Event::PinResult {
            ok: false,
            message: Some("对方电脑没能完成画面配对".into()),
        },
        json!({"type":"pin_result","ok":false,"message":"对方电脑没能完成画面配对"}),
    );
    check_event(
        Event::LinkStats(LinkStats {
            path: Some(PathLabel::Relay),
            rtt_ms: Some(80.0),
            down_mbps: 7.5,
            up_mbps: 0.25,
            loss_pct: Some(3.0),
            level: Some(LineLevelName::Unstable),
            level_text: Some("线路不稳".into()),
            streaming: true,
            advice: None,
        }),
        json!({
            "type":"link_stats","path":"relay","rtt_ms":80.0,"down_mbps":7.5,"up_mbps":0.25,
            "loss_pct":3.0,"level":"unstable","level_text":"线路不稳","streaming":true,"advice":null
        }),
    );
    for (l, name) in [
        (LineLevelName::Good, "good"),
        (LineLevelName::Congested, "congested"),
    ] {
        assert_eq!(serde_json::to_value(l).unwrap(), json!(name));
    }
    assert_eq!(
        serde_json::to_value(PathLabel::IrohRelay).unwrap(),
        json!("iroh_relay")
    );
    check_event(
        Event::PathChanged {
            path: Some(PathLabel::Direct),
            rtt_ms: Some(10.0),
        },
        json!({"type":"path_changed","path":"direct","rtt_ms":10.0}),
    );
    check_event(
        Event::HostInput {
            blocked: true,
            reason: Some("secure_desktop".into()),
            message: Some("对方电脑上正在显示权限确认框或锁屏".into()),
        },
        json!({"type":"host_input","blocked":true,"reason":"secure_desktop","message":"对方电脑上正在显示权限确认框或锁屏"}),
    );
    check_event(
        Event::HostInput {
            blocked: false,
            reason: None,
            message: None,
        },
        json!({"type":"host_input","blocked":false,"reason":null,"message":null}),
    );
    check_event(
        Event::Reconnecting {
            reason: "连接断开".into(),
            message: "网络不稳定，正在重新连接…".into(),
        },
        json!({"type":"reconnecting","reason":"连接断开","message":"网络不稳定，正在重新连接…"}),
    );
    check_event(
        Event::Reconnected {
            path: None,
            rtt_ms: None,
        },
        json!({"type":"reconnected","path":null,"rtt_ms":null}),
    );
    check_event(
        Event::HostQuit {
            message: "对方退出了".into(),
        },
        json!({"type":"host_quit","message":"对方退出了"}),
    );
    check_event(
        Event::Warning {
            message: "注意".into(),
        },
        json!({"type":"warning","message":"注意"}),
    );
    check_event(
        Event::Server {
            url: "http://192.168.1.23:7843".into(),
            servers: vec![
                "http://192.168.1.23:7843".into(),
                "http://[2001:db8::23]:7843".into(),
            ],
            changed: true,
        },
        json!({"type":"server","url":"http://192.168.1.23:7843",
               "servers":["http://192.168.1.23:7843","http://[2001:db8::23]:7843"],"changed":true}),
    );
    check_event(
        Event::Mic {
            supported: true,
            on: true,
            sending: true,
            state: Some("ready".into()),
            device: Some("CABLE Input (VB-Audio Virtual Cable)".into()),
            message: None,
        },
        json!({"type":"mic","supported":true,"on":true,"sending":true,"state":"ready",
               "device":"CABLE Input (VB-Audio Virtual Cable)","message":null}),
    );
    check_event(
        Event::Mic {
            supported: true,
            on: false,
            sending: false,
            state: Some("no_device".into()),
            device: None,
            message: Some("对方电脑还没有虚拟麦克风设备".into()),
        },
        json!({"type":"mic","supported":true,"on":false,"sending":false,"state":"no_device",
               "device":null,"message":"对方电脑还没有虚拟麦克风设备"}),
    );
    check_event(
        Event::Extend {
            state: "ready".into(),
            width: 1920,
            height: 1080,
            fps: 60,
            message: None,
        },
        json!({"type":"extend","state":"ready","width":1920,"height":1080,"fps":60,"message":null}),
    );
    check_event(
        Event::Extend {
            state: "driver_missing".into(),
            width: 2560,
            height: 1440,
            fps: 120,
            message: Some("对方电脑还没有装虚拟显示器驱动，不能当它的副屏。".into()),
        },
        json!({"type":"extend","state":"driver_missing","width":2560,"height":1440,"fps":120,
               "message":"对方电脑还没有装虚拟显示器驱动，不能当它的副屏。"}),
    );
    check_event(
        Event::Stage {
            stage: Stage::PreparingRemote,
            text: "对方正在建虚拟屏".into(),
        },
        json!({"type":"stage","stage":"preparing_remote","text":"对方正在建虚拟屏"}),
    );
    check_event(
        Event::Ended {
            ok: false,
            code: "device_not_found".into(),
            message: "找不到这台电脑".into(),
            by_peer: false,
        },
        json!({"type":"ended","ok":false,"code":"device_not_found","message":"找不到这台电脑","by_peer":false}),
    );
    check_event(
        Event::Ended {
            ok: false,
            code: "captive_portal".into(),
            message: "这个网络要先登录才能上网".into(),
            by_peer: false,
        },
        json!({"type":"ended","ok":false,"code":"captive_portal","message":"这个网络要先登录才能上网","by_peer":false}),
    );
}

/// `ended` 事件里的错误代码（`JAVA接口说明.md` 的代码表）：新加的 `captive_portal`；
/// 连不上“别人电脑当的服务器”仍是 `server_unreachable`，只是说明不同。
#[test]
fn error_codes() {
    use vv_agent::Error;
    use vv_client::mobile::errors::{error_code, user_message};
    assert_eq!(error_code(&Error::CaptivePortal), "captive_portal");
    assert_eq!(
        user_message(&Error::CaptivePortal),
        "这个网络要先登录才能上网（学校、酒店的 Wi-Fi 常这样）。请先打开浏览器完成登录，再回来重试。"
    );
    assert_eq!(
        error_code(&Error::PeerServerUnreachable("x".into())),
        "server_unreachable"
    );
    assert_eq!(
        error_code(&Error::ServerUnreachable("x".into())),
        "server_unreachable"
    );
    assert_ne!(
        user_message(&Error::PeerServerUnreachable("x".into())),
        user_message(&Error::ServerUnreachable("x".into()))
    );
    assert_eq!(error_code(&Error::DeviceNotFound), "device_not_found");
}

/// 生成连接码的 JSON（JNI `nativeMakeJoinCode` 的输入和返回值）。
#[test]
fn make_join_code_json() {
    let out: Value = serde_json::from_str(&vv_client::servers::make_join_code_json(
        r#"{"servers":["http://192.168.1.23:7843","http://[2001:db8::23]:7843"],"access_key":"0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4","name":"书房电脑"}"#,
    ))
    .unwrap();
    assert_eq!(out["ok"], true);
    assert_eq!(out.as_object().unwrap().len(), 2, "{out}");
    let back: Value = serde_json::from_str(&vv_client::servers::parse_join_code_json(
        out["join_code"].as_str().unwrap(),
    ))
    .unwrap();
    assert_eq!(
        back,
        json!({
            "ok": true,
            "servers": ["http://192.168.1.23:7843", "http://[2001:db8::23]:7843"],
            "access_key": "0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4",
            "name": "书房电脑"
        })
    );
    let bad: Value = serde_json::from_str(&vv_client::servers::make_join_code_json(
        r#"{"servers":["http://127.0.0.1:7843"],"access_key":null,"name":null}"#,
    ))
    .unwrap();
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["code"], "no_server");
    assert!(bad["message"].is_string());
    assert_eq!(bad.as_object().unwrap().len(), 3, "{bad}");
}

/// 新版本提醒的 JSON（JNI `nativeUpdateSources` 和 `nativeCheckUpdate` 的返回值，接口说明第 11 节）。
#[test]
fn update_json() {
    use vv_client::update::{DOWNLOAD_PAGE, MANIFEST_URLS, decide_json, sources_json};
    let s: Value = serde_json::from_str(&sources_json()).unwrap();
    assert_eq!(
        s,
        json!({
            "sources": MANIFEST_URLS,
            "download_page": DOWNLOAD_PAGE,
            "check_interval_secs": 86400,
            "timeout_secs": 8,
            "max_bytes": 65536
        })
    );

    let manifest = r#"{"schema":1,"latest":{"android":{"version":"0.4.0","notes":"新功能"},"windows":{"version":"0.3.1"}},"min_supported":"0.3.0"}"#;
    let ask = |current: &str, ignored: Value| -> Value {
        let req = json!({"manifest": manifest, "current": current, "ignored": ignored});
        serde_json::from_str(&decide_json(&req.to_string())).unwrap()
    };
    assert_eq!(
        ask("0.3.2", Value::Null),
        json!({
            "result": "available",
            "version": "0.4.0",
            "current": "0.3.2",
            "notes": "新功能",
            "below_min": false,
            "title": "有新版本 0.4.0（当前 0.3.2）",
            "message": "新功能\n到下载页下载新的安装包，装在原来的位置即可，设置和配对关系都会保留。",
            "download_page": DOWNLOAD_PAGE
        })
    );
    assert_eq!(
        ask("0.4.0", Value::Null),
        json!({"result": "up_to_date", "latest": "0.4.0", "current": "0.4.0"})
    );
    assert_eq!(
        ask("0.3.2", json!("0.4.0")),
        json!({"result": "ignored", "version": "0.4.0"})
    );
    let old = ask("0.2.0", json!("0.4.0"));
    assert_eq!(old["result"], "available");
    assert_eq!(old["below_min"], true);
    let none: Value = serde_json::from_str(&decide_json("不是 JSON")).unwrap();
    assert_eq!(none["result"], "no_info");
    assert!(none["reason"].is_string());
    assert_eq!(none.as_object().unwrap().len(), 2);
    // 指定平台
    let req =
        json!({"manifest": manifest, "platform": "windows", "current": "0.3.1", "ignored": null});
    let w: Value = serde_json::from_str(&decide_json(&req.to_string())).unwrap();
    assert_eq!(w["result"], "up_to_date");
}
