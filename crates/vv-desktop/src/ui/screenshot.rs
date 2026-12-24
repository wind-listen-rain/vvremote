//! 截图模式：`vvremote --screenshot <目录>` 用示例数据依次显示主窗口的几种典型状态，
//! 浅色、深色各截一张 PNG，然后退出。只用于审阅界面，不连接任何东西。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use eframe::egui::{self, ColorImage, Theme};

use super::server::ServerChoice;
use super::{Page, VvApp, theme};
use crate::core::builtin_server::Reach;
use crate::core::mic::AudioDevices;
use crate::core::quality::LineLevel;
use crate::core::settings::{
    BitrateMode, LinkMemo, RememberedHost, Settings, StreamSettings, now_unix,
};
use crate::core::state::{
    AdminView, ConnectedPeer, CoreState, CtlExtendView, CtlMicView, CtlPhase, ExtendDriver,
    HostExtendView, HostMicView, HostPhase, HostView, InputNotice, LineView, LogExport,
    RelayConfirm, ServerPhase, ServerTest, ServerView, TrustedPeer, UpdateBanner, UpdateCheck,
};
use vv_agent::MicState;
use vv_agent::{Direction, TransferInfo, TransferPeer, TransferState};

/// 一个要截的状态。
struct Shot {
    name: &'static str,
    state: CoreState,
    page: Page,
    pairing_input: &'static str,
    code_input: &'static str,
    scroll_to: Option<f32>,
    /// 服务器那一步的界面状态。
    server: ServerShot,
}

/// 截图时服务器那一步的界面状态（选了哪一项、粘贴了什么、详细信息是否展开）。
#[derive(Default)]
struct ServerShot {
    choice: Option<ServerChoice>,
    join_input: String,
    details: bool,
}

fn base_settings() -> Settings {
    let now = now_unix();
    let mut s = Settings {
        server: "http://203.0.113.45:7843".into(),
        access_key: "k8Jq2v-family".into(),
        device_name: "书房电脑".into(),
        setup_done: true,
        host_enabled: true,
        stream: StreamSettings::default(),
        receive_dir: r"C:\Users\xiaoli\Downloads\vv远程".into(),
        ..Default::default()
    };
    s.remembered = vec![
        RememberedHost {
            device_code: "731482096".into(),
            name: "DESKTOP-LIWEI".into(),
            custom_name: Some("公司电脑".into()),
            last_connected: now - 3 * 3600,
            last_link: Some(LinkMemo {
                estimate_kbps: 26_000,
                at_least: true,
                rtt_ms: Some(18),
                measured_at: now - 3 * 3600,
            }),
            outcomes: Vec::new(),
        },
        RememberedHost {
            device_code: "205377418".into(),
            name: "家里的台式机".into(),
            custom_name: None,
            last_connected: now - 86_400 - 7200,
            last_link: Some(LinkMemo {
                estimate_kbps: 3_900,
                at_least: false,
                rtt_ms: Some(246),
                measured_at: now - 86_400 - 7200,
            }),
            outcomes: Vec::new(),
        },
        RememberedHost {
            device_code: "568120933".into(),
            name: "爸妈家笔记本".into(),
            custom_name: None,
            last_connected: now - 9 * 86_400,
            last_link: None,
            outcomes: Vec::new(),
        },
    ];
    s
}

fn trusted() -> Vec<TrustedPeer> {
    let now = now_unix();
    vec![
        TrustedPeer {
            peer_id: "a1".into(),
            name: "小李的笔记本".into(),
            paired_at: now - 2 * 86_400,
        },
        TrustedPeer {
            peer_id: "b2".into(),
            name: "MacBook-Air".into(),
            paired_at: now - 40 * 86_400,
        },
    ]
}

fn host_running() -> HostView {
    HostView {
        phase: HostPhase::Running,
        device_code: Some("286913457".into()),
        pairing_code: Some("482913".into()),
        trusted: trusted(),
        base_port: Some(47989),
        ..Default::default()
    }
}

fn state(host: HostView, ctl: CtlPhase) -> CoreState {
    let mut s = CoreState {
        settings: base_settings(),
        host,
        device_name: "书房电脑".into(),
        ..Default::default()
    };
    s.ctl.phase = ctl;
    // 示例里的对方都是新版本、装了虚拟麦克风：麦克风那一行显示“关着”。
    s.ctl.mic = CtlMicView {
        supported: true,
        host: Some(MicState::Ready {
            device: CABLE.into(),
        }),
        ..Default::default()
    };
    s
}

/// 示例里的虚拟麦克风设备名。
const CABLE: &str = "CABLE Input (VB-Audio Virtual Cable)";

/// 示例里本机的声音设备。
fn sample_devices(with_cable: bool) -> AudioDevices {
    let mut outputs = vec![
        "扬声器 (Realtek(R) Audio)".to_string(),
        "耳机 (USB Audio Device)".to_string(),
    ];
    if with_cable {
        outputs.push(CABLE.into());
    }
    AudioDevices {
        inputs: vec![
            "麦克风阵列 (Realtek(R) Audio)".into(),
            "耳机麦克风 (USB Audio Device)".into(),
        ],
        outputs,
        default_input: Some("麦克风阵列 (Realtek(R) Audio)".into()),
        default_output: Some("扬声器 (Realtek(R) Audio)".into()),
    }
}

/// 一个正在控制别人、线路良好的状态（麦克风截图用）。
fn connected_sample() -> CoreState {
    state(
        HostView::default(),
        CtlPhase::Connected {
            device_code: "731482096".into(),
            host_name: "公司电脑".into(),
            path_label: Some("直连".into()),
            rtt_ms: Some(18.0),
            bitrate_mbps: Some(19.6),
            note: None,
            line: Some(LineView {
                level: LineLevel::Good,
                loss_pct: 0.0,
            }),
            stream: Some("1080P · 60 帧 · 20 Mbps".into()),
            advice: None,
            offer_lower: false,
            keyboard: None,
            net_hint: None,
            remote_input: None,
        },
    )
}

/// 麦克风的几种状态。
fn mic_shots() -> Vec<Shot> {
    let shot = |name: &'static str, state: CoreState, page: Page, scroll: Option<f32>| Shot {
        name,
        state,
        page,
        pairing_input: "",
        code_input: "",
        scroll_to: scroll,
        server: ServerShot::default(),
    };
    let bottom = Some(10_000.0);
    let mut on = connected_sample();
    on.ctl.mic.on = true;
    on.ctl.mic.sending = true;
    on.ctl.mic.input = Some("麦克风阵列 (Realtek(R) Audio)".into());
    let mut no_device = connected_sample();
    no_device.ctl.mic.host = Some(MicState::NoDevice);
    let mut auto_off = connected_sample();
    auto_off.ctl.mic.host = Some(MicState::Busy);
    auto_off.ctl.mic.error = Some(format!(
        "麦克风已自动关闭：{}",
        MicState::Busy.controller_text()
    ));
    let mut old = connected_sample();
    old.ctl.mic = CtlMicView::default();
    let mut host_active = state(
        {
            let mut h = host_running();
            h.connected = vec![ConnectedPeer {
                peer_id: "a1".into(),
                name: "小李的笔记本".into(),
                path_label: Some("直连".into()),
                rtt_ms: Some(12.0),
            }];
            h.mic = HostMicView {
                checked: true,
                device: Some(CABLE.into()),
                default_output: false,
                active: Some(("小李的笔记本".into(), CABLE.into())),
            };
            h
        },
        CtlPhase::Idle,
    );
    host_active.audio_devices = Some(sample_devices(true));
    let mut host_default = state(
        {
            let mut h = host_running();
            h.mic = HostMicView {
                checked: true,
                device: Some(CABLE.into()),
                default_output: true,
                active: None,
            };
            h
        },
        CtlPhase::Idle,
    );
    host_default.audio_devices = None;
    let mut settings_found = state(host_running(), CtlPhase::Idle);
    settings_found.audio_devices = Some(sample_devices(true));
    let mut settings_missing = state(host_running(), CtlPhase::Idle);
    settings_missing.audio_devices = Some(sample_devices(false));
    let mic = Some(super::SCROLL_TO_MIC);
    vec![
        shot("39-connected-mic-on", on, Page::Home, bottom),
        shot("40-connected-mic-no-device", no_device, Page::Home, bottom),
        shot("41-connected-mic-auto-off", auto_off, Page::Home, bottom),
        shot("42-connected-mic-old-peer", old, Page::Home, bottom),
        shot("43-host-mic-active", host_active, Page::Home, None),
        shot("44-host-mic-default-output", host_default, Page::Home, None),
        shot("45-settings-mic-found", settings_found, Page::Settings, mic),
        shot(
            "46-settings-mic-missing",
            settings_missing,
            Page::Settings,
            mic,
        ),
    ]
}

/// 副屏的几种状态。
fn extend_shots() -> Vec<Shot> {
    let shot = |name: &'static str, state: CoreState, page: Page, scroll: Option<f32>| Shot {
        name,
        state,
        page,
        pairing_input: "",
        code_input: "",
        scroll_to: scroll,
        server: ServerShot::default(),
    };
    let idle = state(HostView::default(), CtlPhase::Idle);
    let mut option = shot("47-idle-extend-option", idle, Page::Home, None);
    option.code_input = "731 482 096";
    let mut connecting = state(
        HostView::default(),
        CtlPhase::Connecting {
            device_code: "731482096".into(),
            name: Some("公司电脑".into()),
            step: "对方正在建虚拟屏并重启画面服务，请稍候（约几秒到半分钟）…".into(),
            hint: None,
            net_hint: None,
        },
    );
    connecting.ctl.extend = CtlExtendView {
        requested: true,
        ..Default::default()
    };
    let mut connected = connected_sample();
    connected.ctl.extend = CtlExtendView {
        requested: true,
        mode: Some("1920×1080 · 60 帧".into()),
        refused: None,
    };
    if let CtlPhase::Connected { stream, .. } = &mut connected.ctl.phase {
        *stream = Some("1080P · 60 帧 · 20 Mbps".into());
    }
    let why = format!(
        "对方电脑还没有装虚拟显示器驱动，不能当它的副屏。（对方说：{}）",
        crate::core::extend::VDD_HELP
    );
    let mut refused = state(
        HostView::default(),
        CtlPhase::Failed {
            device_code: "731482096".into(),
            message: why.clone(),
            ended_by_peer: false,
        },
    );
    refused.ctl.extend = CtlExtendView {
        requested: true,
        mode: None,
        refused: Some(why),
    };
    let host_active = state(
        {
            let mut h = host_running();
            h.connected = vec![ConnectedPeer {
                peer_id: "a1".into(),
                name: "小李的平板".into(),
                path_label: Some("直连".into()),
                rtt_ms: Some(9.0),
            }];
            h.extend = HostExtendView {
                driver: Some(ExtendDriver::Ready("Virtual Display Driver".into())),
                active: Some(("小李的平板".into(), "2560×1440 · 60 帧".into())),
                starting: None,
            };
            h
        },
        CtlPhase::Idle,
    );
    let host_starting = state(
        {
            let mut h = host_running();
            h.extend = HostExtendView {
                driver: Some(ExtendDriver::Ready("Virtual Display Driver".into())),
                active: None,
                starting: Some("小李的平板".into()),
            };
            h.notice = Some("正在为「小李的平板」准备副屏，画面服务马上重启…".into());
            h
        },
        CtlPhase::Idle,
    );
    let mut missing = state(host_running(), CtlPhase::Idle);
    missing.host.extend.driver = Some(ExtendDriver::Missing(crate::core::extend::VDD_HELP.into()));
    let mut ready = state(host_running(), CtlPhase::Idle);
    ready.host.extend.driver = Some(ExtendDriver::Ready("Virtual Display Driver".into()));
    let ext = Some(super::SCROLL_TO_EXTEND);
    // 与服务器失去联系；同时画面服务也有话要说（两条都在，互不覆盖）。
    let mut lost = state(host_running(), CtlPhase::Idle);
    lost.host.server_notice = Some(crate::core::errors::server_lost(None));
    let mut lost_denied = lost.clone();
    lost_denied.host.server_notice = Some(crate::core::errors::server_lost(Some(
        &vv_agent::Error::AccessDenied,
    )));
    lost_denied.host.notice =
        Some(crate::core::sunshine::SunshineIssue::NoDisplayOrEncoder.message());
    // 很长的名字（最多 64 字）不能把按钮挤出窗口。
    let long = "研发中心三楼靠窗第二排左数第四个工位的那台备用测试电脑（请勿关机，有问题联系值班同学）DESKTOP-9F8E7D6C5B4A";
    let mut long_host = host_running();
    long_host.connected = vec![ConnectedPeer {
        peer_id: "a1".into(),
        name: long.into(),
        path_label: Some("直连".into()),
        rtt_ms: Some(12.0),
    }];
    long_host.trusted[0].name = long.into();
    let mut long_names = state(long_host, CtlPhase::Idle);
    long_names.settings.remembered[0].custom_name = Some(long.into());
    long_names.device_name = long.into();
    let mut long_connected = connected.clone();
    if let CtlPhase::Connected { host_name, .. } = &mut long_connected.ctl.phase {
        *host_name = long.into();
    }
    // 正在启动时的长说明（会一直自动重试）。
    let retrying = state(
        HostView {
            phase: HostPhase::Starting(format!(
                "{} 30 秒后自动重试…",
                crate::core::errors::friendly(&vv_agent::Error::AccessDenied)
            )),
            ..Default::default()
        },
        CtlPhase::Idle,
    );
    let mut long_toast = state(host_running(), CtlPhase::Idle);
    long_toast.toast = Some(crate::core::host_ipc::SERVER_MOVED.into());
    vec![
        shot("55-host-server-lost", lost, Page::Home, Some(0.0)),
        shot("56-host-server-denied", lost_denied, Page::Home, Some(0.0)),
        shot("57-long-names", long_names.clone(), Page::Home, Some(0.0)),
        shot(
            "57b-long-names-trusted",
            long_names.clone(),
            Page::Trusted,
            Some(0.0),
        ),
        shot("57c-long-names-bottom", long_names, Page::Home, Some(1.0)),
        shot(
            "57d-long-name-connected",
            long_connected,
            Page::Home,
            Some(0.0),
        ),
        shot("58-host-retrying-denied", retrying, Page::Home, Some(0.0)),
        shot("59-long-toast", long_toast, Page::Home, Some(0.0)),
        shot(
            "60-host-mac-help-open",
            state(host_running(), CtlPhase::Idle),
            Page::Home,
            Some(0.0),
        ),
        option,
        shot("48-connecting-extend", connecting, Page::Home, None),
        shot("49-connected-extend", connected, Page::Home, None),
        shot("50-extend-refused-no-driver", refused, Page::Home, None),
        shot("51-host-extend-active", host_active, Page::Home, None),
        shot("52-host-extend-starting", host_starting, Page::Home, None),
        shot(
            "53-settings-extend-driver-missing",
            missing,
            Page::Settings,
            ext,
        ),
        shot("54-settings-extend-ready", ready, Page::Settings, ext),
    ]
}

/// 传输列表里的一项（示例数据）。
#[allow(clippy::too_many_arguments)]
fn xfer(
    id: u64,
    direction: Direction,
    peer: &str,
    name: &str,
    size: u64,
    done: u64,
    speed: f64,
    state: TransferState,
    relayed: bool,
) -> TransferInfo {
    TransferInfo {
        id,
        direction,
        peer_id: "h1".into(),
        peer_name: peer.into(),
        name: name.into(),
        path: Some(PathBuf::from(format!(
            r"C:\Users\xiaoli\Downloads\vv远程\{name}"
        ))),
        size,
        done,
        speed,
        eta: (speed > 0.0).then(|| Duration::from_secs_f64((size - done) as f64 / speed)),
        state,
        resumed_from: 0,
        relayed,
    }
}

/// 正在控制「公司电脑」，带传输列表。
fn connected_with_transfers(relayed: bool, items: Vec<TransferInfo>) -> CoreState {
    let mut st = state(
        HostView::default(),
        CtlPhase::Connected {
            device_code: "731482096".into(),
            host_name: "公司电脑".into(),
            path_label: Some(if relayed { "中转" } else { "直连" }.into()),
            rtt_ms: Some(if relayed { 46.0 } else { 18.0 }),
            bitrate_mbps: Some(9.8),
            note: None,
            line: Some(LineView {
                level: LineLevel::Good,
                loss_pct: 0.0,
            }),
            stream: Some("1080P · 60 帧 · 20 Mbps".into()),
            advice: None,
            offer_lower: false,
            keyboard: None,
            net_hint: None,
            remote_input: None,
        },
    );
    st.ctl.host_peer = Some("h1".into());
    st.transfers.peers = vec![TransferPeer {
        peer_id: "h1".into(),
        name: "公司电脑".into(),
        accepts: true,
        relayed,
    }];
    st.transfers.items = items;
    st
}

/// 示例的访问密钥（不是任何真实服务器的）。
const SAMPLE_KEY: &str = "0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4";

/// 本机正当服务器的示例状态。
fn builtin_state(reach: Reach, addresses: &[&str]) -> CoreState {
    let mut s = state(host_running(), CtlPhase::Idle);
    s.settings.builtin_server.enabled = true;
    s.settings
        .set_servers(&["http://127.0.0.1:7843".to_string()]);
    s.settings.access_key = SAMPLE_KEY.into();
    s.settings.server_name.clear();
    if reach == Reach::Confirmed {
        s.settings.builtin_server.outside_confirmed_at = now_unix() - 2 * 3600;
    }
    s.builtin = ServerView {
        phase: ServerPhase::Running,
        port: 7843,
        addresses: addresses.iter().map(|a| a.to_string()).collect(),
        reach,
        confirmed_at: (reach == Reach::Confirmed).then(|| now_unix() - 2 * 3600),
        port_busy: false,
    };
    s
}

/// 用连接码加入了别人服务器的示例状态。
fn client_state() -> CoreState {
    let mut s = state(host_running(), CtlPhase::Idle);
    s.settings.set_servers(&[
        "http://192.168.1.23:7843".to_string(),
        "http://[2001:db8:1:2::23]:7843".to_string(),
    ]);
    s.settings.access_key = SAMPLE_KEY.into();
    s.settings.server_name = "书房电脑".into();
    s
}

/// 示例连接码。
fn sample_join_code() -> String {
    vv_proto::joincode::encode(&vv_proto::joincode::JoinCode {
        servers: vec![
            "http://192.168.1.23:7843".into(),
            "http://[2001:db8:1:2::23]:7843".into(),
        ],
        access_key: Some(SAMPLE_KEY.into()),
        name: Some("书房电脑".into()),
    })
    .unwrap_or_default()
}

/// 这一轮新加的界面（服务器三选一、内置服务器、添加设备）。
fn server_shots() -> Vec<Shot> {
    let shot = |name: &'static str, state: CoreState, page: Page, server: ServerShot| Shot {
        name,
        state,
        page,
        pairing_input: "",
        code_input: "",
        scroll_to: Some(0.0),
        server,
    };
    let mut first_run = state(HostView::default(), CtlPhase::Idle);
    first_run.settings.server = String::new();
    first_run.settings.access_key = String::new();
    first_run.settings.setup_done = false;
    first_run.device_name = "书房电脑".into();
    let code = sample_join_code();
    let lan_only = ["http://192.168.1.23:7843"];
    let maybe = ["http://192.168.1.23:7843", "http://[2001:db8:1:2::23]:7843"];
    let mut busy = state(HostView::default(), CtlPhase::Idle);
    busy.settings.builtin_server.enabled = true;
    busy.builtin = ServerView {
        phase: ServerPhase::Failed(crate::core::builtin_server::PortBusy { port: 7843 }.message()),
        port: 7843,
        port_busy: true,
        ..Default::default()
    };
    let mut first_run_manual = first_run.clone();
    first_run_manual.settings.server = "203.0.113.45".into();
    vec![
        shot(
            "25-first-run-join-code",
            first_run.clone(),
            Page::Setup,
            ServerShot {
                choice: Some(ServerChoice::JoinCode),
                join_input: format!("连接码：{code}"),
                details: false,
            },
        ),
        shot(
            "25b-first-run-join-code-damaged",
            first_run.clone(),
            Page::Setup,
            ServerShot {
                choice: Some(ServerChoice::JoinCode),
                join_input: code[..code.len() - 6].to_string(),
                details: false,
            },
        ),
        shot(
            "26-first-run-this-computer",
            first_run,
            Page::Setup,
            ServerShot {
                choice: Some(ServerChoice::ThisComputer),
                ..Default::default()
            },
        ),
        shot(
            "27-first-run-manual",
            first_run_manual,
            Page::Setup,
            ServerShot {
                choice: Some(ServerChoice::Manual),
                ..Default::default()
            },
        ),
        shot(
            "28-settings-this-computer-details",
            builtin_state(Reach::Maybe, &maybe),
            Page::Settings,
            ServerShot {
                details: true,
                ..Default::default()
            },
        ),
        shot(
            "29-add-device-lan-only",
            builtin_state(Reach::LanOnly, &lan_only),
            Page::AddDevice,
            ServerShot::default(),
        ),
        shot(
            "30-add-device-confirmed",
            builtin_state(Reach::Confirmed, &maybe),
            Page::AddDevice,
            ServerShot::default(),
        ),
        shot(
            "31-home-this-computer-server",
            builtin_state(Reach::Maybe, &maybe),
            Page::Home,
            ServerShot::default(),
        ),
        shot(
            "32-home-server-port-busy",
            busy,
            Page::Home,
            ServerShot::default(),
        ),
        shot(
            "33-add-device-on-client",
            client_state(),
            Page::AddDevice,
            ServerShot::default(),
        ),
        shot(
            "34-settings-client-join-code",
            client_state(),
            Page::Settings,
            ServerShot {
                choice: Some(ServerChoice::JoinCode),
                ..Default::default()
            },
        ),
    ]
}

/// 新版本提醒：主界面的提示条（普通 / 版本太旧）、设置里的开关和“现在检查”的结果。
fn update_shots() -> Vec<Shot> {
    let shot = |name: &'static str, state: CoreState, page: Page| Shot {
        name,
        state,
        page,
        pairing_input: "",
        code_input: "",
        scroll_to: Some(0.0),
        server: ServerShot::default(),
    };
    let new = vv_client::update::Version::parse("0.4.0").expect("示例版本号");
    let cur = crate::core::update::current_version();
    let notes = "平板可以用外接手柄了；连接更快。";
    let mut available = state(host_running(), CtlPhase::Idle);
    available.update.banner = Some(UpdateBanner::new(&new, notes, false, cur));
    let mut too_old = state(host_running(), CtlPhase::Idle);
    too_old.update.banner = Some(UpdateBanner::new(&new, notes, true, cur));
    let mut settings = client_state();
    settings.update.check = Some(UpdateCheck::Available("0.4.0".into()));
    let mut latest = client_state();
    latest.settings.auto_check_update = false;
    latest.update.check = Some(UpdateCheck::Failed);
    let local = |mut s: Shot| {
        s.scroll_to = Some(super::SCROLL_TO_LOCAL);
        s
    };
    vec![
        shot("35-home-update-available", available, Page::Home),
        shot("36-home-update-too-old", too_old, Page::Home),
        local(shot(
            "37-settings-update-available",
            settings,
            Page::Settings,
        )),
        local(shot("38-settings-update-failed", latest, Page::Settings)),
    ]
}

fn shots() -> Vec<Shot> {
    const GB: u64 = 1 << 30;
    const MB: u64 = 1 << 20;
    let transfers_running = connected_with_transfers(
        false,
        vec![
            xfer(
                1,
                Direction::Send,
                "公司电脑",
                "项目录像-2026-12-01.mp4",
                3 * GB + 300 * MB,
                1_480 * MB,
                86.0e6,
                TransferState::Running,
                false,
            ),
            xfer(
                2,
                Direction::Send,
                "公司电脑",
                "设计稿（最终版）.psd",
                420 * MB,
                0,
                0.0,
                TransferState::Queued,
                false,
            ),
            xfer(
                3,
                Direction::Receive,
                "公司电脑",
                "周报.xlsx",
                2 * MB,
                2 * MB / 3,
                1.2e6,
                TransferState::Running,
                false,
            ),
        ],
    );
    let transfers_done = connected_with_transfers(
        false,
        vec![
            xfer(
                4,
                Direction::Send,
                "公司电脑",
                "合同扫描件.pdf",
                18 * MB,
                18 * MB,
                0.0,
                TransferState::Done,
                false,
            ),
            xfer(
                5,
                Direction::Receive,
                "公司电脑",
                "项目资料 (1).zip",
                760 * MB,
                760 * MB,
                0.0,
                TransferState::Done,
                false,
            ),
        ],
    );
    let transfers_failed = connected_with_transfers(
        false,
        vec![
            xfer(
                6,
                Direction::Send,
                "公司电脑",
                "系统镜像.iso",
                5 * GB,
                2 * GB,
                0.0,
                TransferState::Failed("对方的磁盘空间不够（需要 3.00 GB，只剩 1.10 GB）".into()),
                false,
            ),
            xfer(
                7,
                Direction::Receive,
                "公司电脑",
                "照片备份.zip",
                900 * MB,
                310 * MB,
                0.0,
                TransferState::Cancelled { by_peer: true },
                false,
            ),
            xfer(
                8,
                Direction::Send,
                "公司电脑",
                "会议录音.m4a",
                96 * MB,
                40 * MB,
                0.0,
                TransferState::Waiting("连接断开了，恢复后自动继续".into()),
                false,
            ),
        ],
    );
    let mut relay_confirm = connected_with_transfers(true, Vec::new());
    relay_confirm.transfers.confirm = Some(RelayConfirm {
        peer_id: "h1".into(),
        peer_name: "公司电脑".into(),
        files: vec![PathBuf::from("/不存在/项目录像-2026-12-01.mp4")],
        total_bytes: 3 * GB + 300 * MB,
        limit_mbps: 8,
    });
    let mut host_receiving = state(
        {
            let mut h = host_running();
            h.connected = vec![ConnectedPeer {
                peer_id: "h1".into(),
                name: "小李的笔记本".into(),
                path_label: Some("中转".into()),
                rtt_ms: Some(46.0),
            }];
            h
        },
        CtlPhase::Idle,
    );
    host_receiving.transfers.peers = vec![TransferPeer {
        peer_id: "h1".into(),
        name: "小李的笔记本".into(),
        accepts: true,
        relayed: true,
    }];
    host_receiving.transfers.items = vec![xfer(
        9,
        Direction::Receive,
        "小李的笔记本",
        "安装包.exe",
        180 * MB,
        64 * MB,
        0.98e6,
        TransferState::Running,
        true,
    )];
    let mut first_run = CoreState {
        device_name: "书房电脑".into(),
        ..Default::default()
    };
    first_run.settings.server = String::new();
    let mut settings_state = state(host_running(), CtlPhase::Idle);
    settings_state.settings.autostart = true;
    settings_state.settings.stream.bitrate = BitrateMode::Auto { max_mbps: 30 };
    settings_state.server_test = Some(ServerTest::Ok(
        "连接成功（服务器版本 0.0.1，已开启中转）。本机网络：普通家用网络（一般能直连），有 IPv6。"
            .into(),
    ));
    let mut idle_with_net = state(host_running(), CtlPhase::Idle);
    idle_with_net.local_net = Some("这个网络不容易直连，连接多半会经服务器中转。".into());
    let peer_quit = state(
        HostView::default(),
        CtlPhase::Failed {
            device_code: "731482096".into(),
            message: "对方关闭了“允许控制本机”或退出了 vv远程，连接已结束。".into(),
            ended_by_peer: true,
        },
    );
    let mut paused = host_running();
    paused.paused_until = Some(SystemTime::now() + Duration::from_secs(9 * 60 + 30));
    let mut connected_host = host_running();
    connected_host.connected = vec![ConnectedPeer {
        peer_id: "a1".into(),
        name: "小李的笔记本".into(),
        path_label: Some("中转".into()),
        rtt_ms: Some(46.0),
    }];
    let mut exported = state(HostView::default(), CtlPhase::Idle);
    exported.log_export = Some(LogExport::Done {
        zip: PathBuf::from(r"C:\Users\xiaoli\.vv\exports\vv远程-日志-20261204-153012.zip"),
        folder: PathBuf::from(r"C:\Users\xiaoli\.vv\exports"),
        service_zip: None,
        note: None,
    });
    // 键盘鼠标被系统拦住（Windows 被控端）。
    let windows = AdminView {
        can_relaunch: true,
        running_as_admin: false,
    };
    let mut blocked_host = connected_host.clone();
    blocked_host.input_notice = Some(InputNotice {
        text: crate::core::input_guard::Blocked::Elevated {
            exe: Some("Taskmgr.exe".into()),
        }
        .host_text(),
        offer_admin: true,
    });
    let mut input_elevated = state(blocked_host, CtlPhase::Idle);
    input_elevated.admin = windows;
    let mut secure_host = connected_host.clone();
    secure_host.input_notice = Some(InputNotice {
        text: crate::core::input_guard::Blocked::SecureDesktop.host_text(),
        offer_admin: false,
    });
    let mut input_secure = state(secure_host, CtlPhase::Idle);
    input_secure.admin = windows;
    let mut as_admin = state(connected_host.clone(), CtlPhase::Idle);
    as_admin.admin = AdminView {
        can_relaunch: true,
        running_as_admin: true,
    };
    let remote_blocked = state(
        HostView::default(),
        CtlPhase::Connected {
            device_code: "731482096".into(),
            host_name: "公司电脑".into(),
            path_label: Some("直连".into()),
            rtt_ms: Some(18.0),
            bitrate_mbps: Some(19.6),
            note: None,
            line: Some(LineView {
                level: LineLevel::Good,
                loss_pct: 0.0,
            }),
            stream: Some("1080P · 60 帧 · 20 Mbps".into()),
            advice: None,
            offer_lower: false,
            keyboard: None,
            net_hint: None,
            remote_input: Some(crate::core::input_guard::controller_text(
                vv_agent::InputBlock::ElevatedWindow,
            )),
        },
    );
    let mut settings_windows = settings_state.clone();
    settings_windows.admin = windows;
    let mut export_failed = state(HostView::default(), CtlPhase::Idle);
    export_failed.log_export = Some(LogExport::Failed(
        "无法创建文件夹 C:\\Users\\xiaoli\\.vv\\exports：拒绝访问。 (os error 5)".into(),
    ));
    vec![
        Shot {
            name: "01-first-run",
            state: first_run,
            page: Page::Setup,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "02-idle-host-on",
            state: state(host_running(), CtlPhase::Idle),
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "03-pairing-code-prompt",
            state: state(
                host_running(),
                CtlPhase::NeedPairingCode {
                    device_code: "913204785".into(),
                    name: None,
                    message: Some(
                        "配对码不对，请核对对方屏幕上的 6 位配对码。再错 3 次，对方的配对码会自动更换。"
                            .into(),
                    ),
                },
            ),
            page: Page::Home,
            pairing_input: "48291",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "04-connecting",
            state: state(
                HostView::default(),
                CtlPhase::Connecting {
                    device_code: "205377418".into(),
                    name: Some("家里的台式机".into()),
                    step: "对方正在改用「Mac 快捷键习惯」，需要重启画面服务，请稍候（约几秒到半分钟）…".into(),
                    hint: Some("上次测得网速约 3.9 Mbps，延迟 246 毫秒".into()),
                    net_hint: Some("双方网络有机会直连，打不通时经服务器中转。".into()),
                },
            ),
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "05-connected",
            state: state(
                connected_host,
                CtlPhase::Connected {
                    device_code: "731482096".into(),
                    host_name: "公司电脑".into(),
                    path_label: Some("直连".into()),
                    rtt_ms: Some(18.0),
                    bitrate_mbps: Some(19.6),
                    note: None,
                    line: Some(LineView {
                        level: LineLevel::Good,
                        loss_pct: 0.0,
                    }),
                    stream: Some("1080P · 60 帧 · 20 Mbps".into()),
                    advice: None,
                    offer_lower: false,
                    keyboard: None,
                    net_hint: None,
                    remote_input: None,
                },
            ),
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "05b-connected-narrow-link",
            state: state(
                HostView::default(),
                CtlPhase::Connected {
                    device_code: "205377418".into(),
                    host_name: "家里的台式机".into(),
                    path_label: Some("直连".into()),
                    rtt_ms: Some(246.0),
                    bitrate_mbps: Some(2.1),
                    note: None,
                    line: Some(LineView {
                        level: LineLevel::Unstable,
                        loss_pct: 2.7,
                    }),
                    stream: Some("720P · 60 帧 · 2.6 Mbps".into()),
                    advice: Some("测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps".into()),
                    offer_lower: false,
                    keyboard: Some(
                        "对方电脑正被另一台设备使用，这次没能按 Mac 的习惯处理快捷键：Command 键会被当作 Windows 徽标键。"
                            .into(),
                    ),
                    net_hint: None,
                    remote_input: None,
                },
            ),
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "05c-connected-congested",
            state: state(
                HostView::default(),
                CtlPhase::Connected {
                    device_code: "205377418".into(),
                    host_name: "家里的台式机".into(),
                    path_label: Some("中转".into()),
                    rtt_ms: Some(281.0),
                    bitrate_mbps: Some(8.7),
                    note: None,
                    line: Some(LineView {
                        level: LineLevel::Congested,
                        loss_pct: 31.4,
                    }),
                    stream: Some("1080P · 60 帧 · 20 Mbps".into()),
                    advice: Some(
                        "测得网速约 3.9 Mbps，可能带不动设定的 20 Mbps，画面会卡。可以在“设置”里把码率改为“自动”。"
                            .into(),
                    ),
                    offer_lower: true,
                    keyboard: None,
                    net_hint: Some("双方网络都不容易直连，画面会经服务器中转。".into()),
                    remote_input: None,
                },
            ),
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "06-error",
            state: state(
                HostView {
                    phase: HostPhase::Failed(
                        "画面服务反复退出，已停止尝试。没有找到可用的显示器或显卡编码器，对方可能看不到画面。请确认显示器已连接、显卡驱动已正常安装。"
                            .into(),
                    ),
                    trusted: trusted(),
                    ..Default::default()
                },
                CtlPhase::Failed {
                    device_code: "913204785".into(),
                    message: vv_client::mobile::errors::DEVICE_NOT_FOUND.into(),
                    ended_by_peer: false,
                },
            ),
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "07-pairing-paused",
            state: state(paused, CtlPhase::Idle),
            page: Page::Home,
            pairing_input: "",
            code_input: "913 204",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "08-trusted-devices",
            state: state(host_running(), CtlPhase::Idle),
            page: Page::Trusted,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "09-settings",
            state: settings_state.clone(),
            page: Page::Settings,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "10-settings-bottom",
            state: settings_state,
            page: Page::Settings,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "11-logs-exported",
            state: exported,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "13-idle-network-line",
            state: idle_with_net,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "14-peer-quit",
            state: peer_quit,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "15-host-input-elevated",
            state: input_elevated,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(0.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "16-host-input-secure-desktop",
            state: input_secure,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(0.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "17-host-running-as-admin",
            state: as_admin,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(0.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "18-connected-remote-input-blocked",
            state: remote_blocked,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "19a-settings-clipboard",
            state: settings_windows.clone(),
            page: Page::Settings,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(super::SCROLL_TO_CLIPBOARD),
            server: ServerShot::default(),
        },
        Shot {
            name: "19-settings-windows-bottom",
            state: settings_windows,
            page: Page::Settings,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "20-transfers-running",
            state: transfers_running,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "21-transfers-done",
            state: transfers_done,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "22-transfers-failed",
            state: transfers_failed,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "23-transfers-relay-confirm",
            state: relay_confirm,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "24-host-receiving",
            state: host_receiving.clone(),
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: None,
            server: ServerShot::default(),
        },
        Shot {
            name: "24b-host-receiving-list",
            state: host_receiving,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
        Shot {
            name: "12-logs-export-failed",
            state: export_failed,
            page: Page::Home,
            pairing_input: "",
            code_input: "",
            scroll_to: Some(10_000.0),
            server: ServerShot::default(),
        },
    ]
    .into_iter()
    .chain(server_shots())
    .chain(update_shots())
    .chain(mic_shots())
    .chain(extend_shots())
    .collect()
}

struct ShotApp {
    app: VvApp,
    shots: Vec<Shot>,
    idx: usize,
    dark: bool,
    frames: u32,
    requested: bool,
    slot: Arc<Mutex<Option<Arc<ColorImage>>>>,
    dir: PathBuf,
    written: Arc<Mutex<Vec<PathBuf>>>,
}

impl ShotApp {
    fn load_current(&mut self, ctx: &egui::Context) {
        let s = &self.shots[self.idx];
        self.app.set_sample(s.state.clone(), s.page);
        self.app.pairing_input = s.pairing_input.into();
        self.app.code_input = s.code_input.into();
        self.app.scroll_to = s.scroll_to;
        self.app.server_choice = s.server.choice;
        self.app.join_input = s.server.join_input.clone();
        self.app.server_details_open = s.server.details;
        self.app.mac_help_open = s.name == "60-host-mac-help-open";
        // “当作对方的副屏”勾上的样子。
        self.app.extend_next = s.name == "47-idle-extend-option";
        ctx.set_theme(if self.dark { Theme::Dark } else { Theme::Light });
    }
}

impl eframe::App for ShotApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.idx >= self.shots.len() {
            return;
        }
        let taken = self.slot.lock().expect("锁中毒").take();
        if let Some(img) = taken {
            let name = format!(
                "{}-{}.png",
                self.shots[self.idx].name,
                if self.dark { "dark" } else { "light" }
            );
            let path = self.dir.join(name);
            match save_png(&path, &img) {
                Ok(()) => self.written.lock().expect("锁中毒").push(path),
                Err(e) => eprintln!("保存 {} 失败：{e}", path.display()),
            }
            if self.dark {
                self.dark = false;
                self.idx += 1;
            } else {
                self.dark = true;
            }
            self.frames = 0;
            self.requested = false;
            if self.idx >= self.shots.len() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }
        if self.frames == 0 {
            self.load_current(&ctx);
        }
        self.app.ui(ui, frame);
        self.frames += 1;
        // 多画几帧，等布局、动画和字体都稳定。
        if self.frames >= 30 && !self.requested {
            self.requested = true;
            let slot = self.slot.clone();
            let c = ctx.clone();
            ctx.request_screenshot(move |img| {
                *slot.lock().expect("锁中毒") = Some(img);
                c.request_repaint();
            });
        }
        ctx.request_repaint();
    }
}

fn save_png(path: &Path, img: &ColorImage) -> Result<(), String> {
    let f = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(
        std::io::BufWriter::new(f),
        img.width() as u32,
        img.height() as u32,
    );
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().map_err(|e| e.to_string())?;
    w.write_image_data(img.as_raw()).map_err(|e| e.to_string())
}

/// 运行截图模式，返回写出的文件。
pub fn run(dir: &Path, options: eframe::NativeOptions) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("无法创建 {}：{e}", dir.display()))?;
    let written = Arc::new(Mutex::new(Vec::new()));
    let w2 = written.clone();
    let dir = dir.to_path_buf();
    eframe::run_native(
        "vv远程",
        options,
        Box::new(move |cc| {
            if !theme::install_fonts(&cc.egui_ctx) {
                eprintln!("警告：没有找到系统中文字体");
            }
            theme::apply_style(&cc.egui_ctx);
            let shots = shots();
            let first = &shots[0];
            let app = VvApp::sample(first.state.clone(), first.page);
            Ok(Box::new(ShotApp {
                app,
                shots,
                idx: 0,
                dark: false,
                frames: 0,
                requested: false,
                slot: Arc::default(),
                dir,
                written: w2,
            }))
        }),
    )
    .map_err(|e| format!("无法打开窗口：{e}"))?;
    let v = written.lock().expect("锁中毒").clone();
    Ok(v)
}
