//! 剪贴板文字互通的端到端测试：被控端和主控端各用一个假剪贴板，经真实的本机隧道（进程内的会合服务器）互通。
//! 真的系统剪贴板在同一台电脑上只有一个，两端会互相看到对方写入的内容，所以这里不用它。

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use vv_agent::{ClipRead, ClipboardAccess, ClipboardSync};

/// 假剪贴板。
#[derive(Default)]
struct Fake {
    st: Mutex<(u64, Option<String>, u32, u32)>,
}

impl Fake {
    fn copy(&self, t: &str) {
        let mut s = self.st.lock().unwrap();
        s.0 += 1;
        s.1 = Some(t.to_string());
    }
    fn text(&self) -> Option<String> {
        self.st.lock().unwrap().1.clone()
    }
    /// （读的次数，写的次数）。
    fn io(&self) -> (u32, u32) {
        let s = self.st.lock().unwrap();
        (s.2, s.3)
    }
}

impl ClipboardAccess for Fake {
    fn change_count(&self) -> Option<u64> {
        Some(self.st.lock().unwrap().0)
    }
    fn read_text(&self) -> Result<ClipRead, String> {
        let mut s = self.st.lock().unwrap();
        s.2 += 1;
        Ok(s.1.clone().map_or(ClipRead::NotText, ClipRead::Text))
    }
    fn write_text(&self, text: &str) -> Result<(), String> {
        let mut s = self.st.lock().unwrap();
        s.0 += 1;
        s.1 = Some(text.to_string());
        s.3 += 1;
        Ok(())
    }
}

const POLL: Duration = Duration::from_millis(30);

fn clip(enabled: bool) -> (Arc<Fake>, ClipboardSync) {
    let f = Arc::new(Fake::default());
    f.copy("连接之前就在剪贴板里的");
    let s = ClipboardSync::with_poll(f.clone(), enabled, POLL);
    (f, s)
}

async fn wait(what: &str, f: impl Fn() -> bool) {
    let t = tokio::time::Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(10), "等待“{what}”超时");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 双方都开着：两个方向都通；一台被控端连着两台主控端时，被控端的变化发给两台，
/// 一台主控端发来的只写进被控端、不转给另一台；大段文字（分段发送）原样到达。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_flows_both_ways_and_to_every_controller() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let (hclip, hsync) = clip(true);
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.clipboard = Some(hsync.clone());
    let (host, _hev) = vv_agent::Host::start(hc).await.unwrap();

    let d1 = TempDir::new();
    let (c1clip, c1sync) = clip(true);
    let mut cc1 = ctl_cfg(&server.url(), &d1);
    cc1.clipboard = Some(c1sync.clone());
    let (ctl1, _e1, info1) = connect(cc1, &host.device_code(), Some(&host.pairing_code())).await;
    assert!(info1.clipboard_supported);
    wait("双方都知道对方开着", || {
        hsync.active_peers() == 1 && c1sync.active_peers() == 1
    })
    .await;
    // 连上之前就在剪贴板里的内容不会被发过去。
    tokio::time::sleep(POLL * 5).await;
    assert_eq!(c1clip.text().as_deref(), Some("连接之前就在剪贴板里的"));
    assert_eq!(c1clip.io(), (0, 0));

    // 被控端 → 主控端。
    hclip.copy("被控端复制的");
    wait("主控端收到", || {
        c1clip.text().as_deref() == Some("被控端复制的")
    })
    .await;
    // 主控端 → 被控端（大段文字，要分很多段）。
    let big: String = "中文😀\"\\\n\u{1}".repeat(40_000);
    assert!(big.len() > 500_000 && big.len() <= vv_agent::clipboard::CLIPBOARD_MAX_BYTES);
    c1clip.copy(&big);
    wait("被控端收到大段文字", || {
        hclip.text().as_deref() == Some(big.as_str())
    })
    .await;
    // 不回声：双方都只写了一次，读也各只一次（各自复制的那一次）。
    tokio::time::sleep(POLL * 6).await;
    assert_eq!(hclip.io(), (1, 1));
    assert_eq!(c1clip.io(), (1, 1));

    // 第二台主控端。
    let d2 = TempDir::new();
    let (c2clip, c2sync) = clip(true);
    let mut cc2 = ctl_cfg(&server.url(), &d2);
    cc2.device_name = "第二台".into();
    cc2.clipboard = Some(c2sync.clone());
    let (ctl2, _e2, _i2) = connect(cc2, &host.device_code(), Some(&host.pairing_code())).await;
    wait("被控端知道两台都开着", || {
        hsync.active_peers() == 2
    })
    .await;
    hclip.copy("发给两台");
    wait("两台都收到", || {
        c1clip.text().as_deref() == Some("发给两台") && c2clip.text().as_deref() == Some("发给两台")
    })
    .await;
    c1clip.copy("只给被控端");
    wait("被控端收到", || {
        hclip.text().as_deref() == Some("只给被控端")
    })
    .await;
    tokio::time::sleep(POLL * 8).await;
    assert_eq!(
        c2clip.text().as_deref(),
        Some("发给两台"),
        "不转给另一台主控端"
    );

    // 断开后立即停止：第一台断开，被控端再复制的只到第二台。
    ctl1.shutdown().await;
    wait("被控端只剩一台", || hsync.active_peers() == 1).await;
    hclip.copy("断开之后");
    wait("第二台收到", || {
        c2clip.text().as_deref() == Some("断开之后")
    })
    .await;
    assert_eq!(c1clip.text().as_deref(), Some("只给被控端"));
    let before = c1clip.io();
    c1clip.copy("主控端断开后复制的");
    tokio::time::sleep(POLL * 8).await;
    assert_eq!(c1clip.io(), before, "断开后不再读本机剪贴板");
    ctl2.shutdown().await;
    host.shutdown().await;
}

/// 被控端关着同步：主控端不发（也不读自己的剪贴板），被控端也不发；被控端打开后才开始互通。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switched_off_side_gets_nothing() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let (hclip, hsync) = clip(false);
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.clipboard = Some(hsync.clone());
    let (host, _hev) = vv_agent::Host::start(hc).await.unwrap();
    let d = TempDir::new();
    let (cclip, csync) = clip(true);
    let mut cc = ctl_cfg(&server.url(), &d);
    cc.clipboard = Some(csync.clone());
    let (ctl, _e, _i) = connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    wait("被控端知道主控端开着", || {
        hsync.active_peers() == 1
    })
    .await;
    tokio::time::sleep(POLL * 5).await;
    assert_eq!(csync.active_peers(), 0, "被控端说了关着");
    cclip.copy("主控端复制的");
    hclip.copy("被控端复制的");
    tokio::time::sleep(POLL * 10).await;
    assert_eq!(cclip.io(), (0, 0), "对方关着，主控端连读都不读");
    assert_eq!(hclip.io(), (0, 0), "本机关着，被控端不读也不写");
    assert_eq!(cclip.text().as_deref(), Some("主控端复制的"));
    // 被控端打开同步：之后的复制才互通。
    hsync.set_enabled(true);
    wait("主控端知道被控端开着", || {
        csync.active_peers() == 1
    })
    .await;
    cclip.copy("打开后复制的");
    wait("被控端收到", || {
        hclip.text().as_deref() == Some("打开后复制的")
    })
    .await;
    // 主控端关掉：被控端复制的不再过去。
    csync.set_enabled(false);
    wait("被控端知道主控端关了", || {
        hsync.active_peers() == 0
    })
    .await;
    hclip.copy("主控端关掉之后");
    tokio::time::sleep(POLL * 10).await;
    assert_eq!(cclip.text().as_deref(), Some("打开后复制的"));
    ctl.shutdown().await;
    host.shutdown().await;
}

/// 对方是旧版本（不声明任何功能）：不发任何剪贴板消息，连接和转发照常。
/// 新版被控端 + 没有剪贴板的主控端（例如命令行 `vv connect`）也一样。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_peer_gets_no_clipboard_messages() {
    let server = start_server(ServerOpts::default()).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.legacy_peer = true;
    let (host, _hev) = vv_agent::Host::start(hc).await.unwrap();
    let d = TempDir::new();
    let (cclip, csync) = clip(true);
    let mut cc = ctl_cfg(&server.url(), &d);
    cc.clipboard = Some(csync.clone());
    let (ctl, _e, info) = connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    assert!(!info.clipboard_supported);
    cclip.copy("复制给旧版本");
    tokio::time::sleep(POLL * 10).await;
    assert_eq!(cclip.io(), (0, 0));
    assert_eq!(csync.active_peers(), 0);
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 1000).await;
    ctl.shutdown().await;
    host.shutdown().await;

    // 新版被控端开着同步，主控端没有剪贴板（不声明）：被控端不把它当作对方。
    let hdir = TempDir::new();
    let (hclip, hsync) = clip(true);
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.clipboard = Some(hsync.clone());
    let (host, _hev) = vv_agent::Host::start(hc).await.unwrap();
    let d = TempDir::new();
    let (ctl, _e, info) = connect(
        ctl_cfg(&server.url(), &d),
        &host.device_code(),
        Some(&host.pairing_code()),
    )
    .await;
    hclip.copy("没人要");
    tokio::time::sleep(POLL * 10).await;
    assert_eq!(hclip.io(), (0, 0));
    assert_eq!(hsync.active_peers(), 0);
    tcp_echo(info.local_addr(sunshine.base).unwrap(), 1000).await;
    ctl.shutdown().await;
    host.shutdown().await;
}
