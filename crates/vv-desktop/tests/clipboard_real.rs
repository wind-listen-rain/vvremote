//! 手工验证用（默认不运行）：被控端用本机**真正的**剪贴板，主控端用假剪贴板，经真实的本机隧道互通。
//! 一台电脑上只有一个真剪贴板，两端都用真的会互相看到对方的写入，所以另一端只能是假的。
//! 会改动剪贴板：运行前后要自己保存、恢复剪贴板的内容。不打印剪贴板内容。
//!
//! `cargo test -p vv-desktop --test clipboard_real -- --ignored --nocapture`

#![cfg(target_os = "macos")]

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vv_agent::{
    ClipRead, ClipboardAccess, ClipboardSync, Controller, ControllerConfig, Host, HostConfig,
};

#[derive(Default)]
struct Fake(Mutex<(u64, Option<String>)>);

impl ClipboardAccess for Fake {
    fn change_count(&self) -> Option<u64> {
        Some(self.0.lock().unwrap().0)
    }
    fn read_text(&self) -> Result<ClipRead, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .1
            .clone()
            .map_or(ClipRead::NotText, ClipRead::Text))
    }
    fn write_text(&self, t: &str) -> Result<(), String> {
        let mut s = self.0.lock().unwrap();
        s.0 += 1;
        s.1 = Some(t.into());
        Ok(())
    }
}

fn pbcopy(t: &str) {
    let mut p = std::process::Command::new("/usr/bin/pbcopy")
        .env("LANG", "en_US.UTF-8")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    p.stdin.take().unwrap().write_all(t.as_bytes()).unwrap();
    assert!(p.wait().unwrap().success());
}

fn pbpaste() -> String {
    let o = std::process::Command::new("/usr/bin/pbpaste")
        .env("LANG", "en_US.UTF-8")
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned()
}

async fn wait(what: &str, f: impl Fn() -> bool) {
    let t = tokio::time::Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(10), "等待“{what}”超时");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "会改动本机真正的剪贴板，只在手工验证时运行"]
async fn real_pasteboard_on_host_side() {
    let server = vv_server::start(vv_server::ServerConfig {
        http_bind: "127.0.0.1:0".parse().unwrap(),
        reflect_bind: Some("127.0.0.1:0".parse().unwrap()),
        ttl: Duration::from_secs(60),
        fail_limit: 50,
        fail_window: Duration::from_secs(600),
        fail_delay: Duration::from_millis(10),
        max_poll_wait: Duration::from_secs(25),
        secret: rand::random(),
        punch_limit: 30,
        punch_window: Duration::from_secs(60),
        access_key: None,
        relay: None,
    })
    .await
    .unwrap();
    let base = 20000 + rand::random_range(0u16..80) * 300;
    let dir = std::env::temp_dir().join(format!("vvd-realclip-{:016x}", rand::random::<u64>()));
    let real = vv_desktop::platform::system_clipboard().unwrap();
    let hsync = ClipboardSync::with_poll(real, true, Duration::from_millis(100));
    let mut hc = HostConfig::new(server.url());
    hc.data_dir = dir.join("host");
    hc.base_port = base;
    hc.stats_interval = None;
    hc.clipboard = Some(hsync.clone());
    let (host, _hev) = Host::start(hc).await.unwrap();
    let fake = Arc::new(Fake::default());
    let csync = ClipboardSync::with_poll(fake.clone(), true, Duration::from_millis(100));
    let mut cc = ControllerConfig::new(server.url());
    cc.data_dir = dir.join("ctl");
    cc.listen_ip = std::net::IpAddr::from([127, 0, 0, 1]);
    cc.local_base = Some(base + 100);
    cc.stats_interval = None;
    cc.clipboard = Some(csync.clone());
    let (ctl, mut ev) = Controller::start(cc, &host.device_code(), Some(&host.pairing_code()));
    tokio::time::timeout(Duration::from_secs(20), ev.wait_connected())
        .await
        .unwrap()
        .unwrap();
    wait("双方都开着", || {
        hsync.active_peers() == 1 && csync.active_peers() == 1
    })
    .await;
    // 别的程序（pbcopy）在“被控端”复制：只看计数发现变化，读一次，发到主控端。
    let t = std::time::Instant::now();
    pbcopy("真剪贴板里复制的 ✓");
    wait("主控端收到", || {
        fake.0.lock().unwrap().1.as_deref() == Some("真剪贴板里复制的 ✓")
    })
    .await;
    println!("pbcopy → 主控端收到，用时 {:?}", t.elapsed());
    // 主控端复制：写进真剪贴板，别的程序（pbpaste）读得到；不会被当成本机新复制的再发回去。
    {
        let mut s = fake.0.lock().unwrap();
        s.0 += 1;
        s.1 = Some("主控端复制的 😀\n第二行".into());
    }
    wait("真剪贴板里出现", || {
        pbpaste() == "主控端复制的 😀\n第二行"
    })
    .await;
    let before = fake.0.lock().unwrap().0;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(fake.0.lock().unwrap().0, before, "没有回声");
    ctl.shutdown().await;
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
