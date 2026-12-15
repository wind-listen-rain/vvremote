//! 被控端的键盘鼠标被系统拦住时告诉主控端：状态变化经控制通道到达，后连上的主控端也能拿到，
//! 断线重连时先清掉、重连后再收到；旧版本的被控端什么也不发。

mod common;

use std::time::Duration;

use common::*;
use vv_agent::{ControllerEvent, ControllerEvents, InputBlock};

/// 等下一个 `HostInput` 事件（其它事件丢掉）。
async fn next_input(ev: &mut ControllerEvents) -> Option<InputBlock> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match ev.recv().await {
                Some(ControllerEvent::HostInput(b)) => return b,
                Some(_) => {}
                None => panic!("事件流结束了"),
            }
        }
    })
    .await
    .expect("等 HostInput 超时")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_block_reaches_controllers() {
    let mut s = setup().await;
    assert_eq!(s.ctl.host_input_block(), None);
    s.host.set_input_block(Some(InputBlock::ElevatedWindow));
    assert_eq!(
        next_input(&mut s.ctl_events).await,
        Some(InputBlock::ElevatedWindow)
    );
    assert_eq!(s.ctl.host_input_block(), Some(InputBlock::ElevatedWindow));
    // 同样的状态再说一次：不重复发。
    s.host.set_input_block(Some(InputBlock::ElevatedWindow));
    s.host.set_input_block(Some(InputBlock::SecureDesktop));
    assert_eq!(
        next_input(&mut s.ctl_events).await,
        Some(InputBlock::SecureDesktop)
    );
    // 受阻期间连上的第二台主控端，一连上就知道。
    let dir2 = TempDir::new();
    let (ctl2, mut ev2, _i2) = connect(
        ctl_cfg(&s.server.url(), &dir2),
        &s.host.device_code(),
        Some(&s.host.pairing_code()),
    )
    .await;
    assert_eq!(next_input(&mut ev2).await, Some(InputBlock::SecureDesktop));
    // 解除：两台都收到。
    s.host.set_input_block(None);
    assert_eq!(next_input(&mut s.ctl_events).await, None);
    assert_eq!(next_input(&mut ev2).await, None);
    assert_eq!(ctl2.host_input_block(), None);
    // 断线：主控端先清掉（不再显示过时的提示），重连后被控端再告诉它。
    s.host.set_input_block(Some(InputBlock::ElevatedWindow));
    assert_eq!(
        next_input(&mut s.ctl_events).await,
        Some(InputBlock::ElevatedWindow)
    );
    s.host.debug_drop_connections();
    assert_eq!(next_input(&mut s.ctl_events).await, None);
    assert_eq!(
        next_input(&mut s.ctl_events).await,
        Some(InputBlock::ElevatedWindow)
    );
    ctl2.shutdown().await;
    s.ctl.shutdown().await;
    s.host.shutdown().await;
}

/// 旧版本的被控端（不声明任何功能、不发新消息）：主控端一直是“没有受阻”，连接照常。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_host_never_reports_input_state() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.legacy_peer = true;
    let (host, _hev) = vv_agent::Host::start(hc).await.unwrap();
    let d = TempDir::new();
    let (ctl, mut ev, info) = connect(
        ctl_cfg(&server.url(), &d),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    host.set_input_block(Some(InputBlock::ElevatedWindow));
    let got = tokio::time::timeout(Duration::from_millis(800), async {
        loop {
            if let Some(ControllerEvent::HostInput(b)) = ev.recv().await {
                return b;
            }
        }
    })
    .await;
    assert!(got.is_err(), "不应收到：{got:?}");
    assert_eq!(ctl.host_input_block(), None);
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 1000).await;
    ctl.shutdown().await;
    host.shutdown().await;
}
