//! 文件互传的端到端测试：两端经真实的本机隧道（进程内的会合服务器，需要时加上本机中转）互发文件。
//!
//! 测试文件用可重现的伪随机数据生成，放在临时文件夹里，测完删除。

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use vv_agent::transfer::{mbps_to_bytes, partial};
use vv_agent::{
    Controller, ControllerEvents, Direction, Error, FileTransfer, Host, HostEvents, PathMode,
    TransferEvent, TransferId, TransferSettings, TransferState,
};

/// 生成 `size` 字节的伪随机文件（同样的种子内容相同），返回它的 BLAKE3。
fn make_file(path: &Path, size: u64, seed: u64) -> blake3::Hash {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut h = blake3::Hasher::new();
    let mut x = seed | 1;
    let mut left = size;
    let mut buf = vec![0u8; 1 << 20];
    while left > 0 {
        let n = (left as usize).min(buf.len());
        for c in buf[..n].chunks_mut(8) {
            // xorshift64
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let b = x.to_le_bytes();
            c.copy_from_slice(&b[..c.len()]);
        }
        f.write_all(&buf[..n]).unwrap();
        h.update(&buf[..n]);
        left -= n as u64;
    }
    f.flush().unwrap();
    h.finalize()
}

fn hash_file(path: &Path) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    h.update_reader(std::fs::File::open(path).unwrap()).unwrap();
    h.finalize()
}

/// 接收文件夹里剩下的临时文件（`.vvpart` 及其状态文件）。
fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(partial::PART_SUFFIX))
                .collect()
        })
        .unwrap_or_default()
}

struct Pair {
    _server: vv_server::RunningServer,
    _sunshine: FakeSunshine,
    host: Host,
    _host_events: HostEvents,
    _hdir: TempDir,
    ctl: Controller,
    _ctl_events: ControllerEvents,
    _cdir: TempDir,
    /// 被控端、主控端的文件互传。
    hft: FileTransfer,
    cft: FileTransfer,
    /// 被控端、主控端的接收文件夹。
    hrecv: PathBuf,
    crecv: PathBuf,
    /// 放源文件的地方。
    src: TempDir,
    /// 两端收到的事件。
    hevents: Arc<Mutex<Vec<TransferEvent>>>,
    cevents: Arc<Mutex<Vec<TransferEvent>>>,
    host_peer: String,
}

struct Opts {
    mode: PathMode,
    relay_limit_mbps: u32,
    server_relay_mbps: Option<f64>,
    host_transfer: bool,
    host_accepts: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            mode: PathMode::Direct,
            relay_limit_mbps: 0,
            server_relay_mbps: None,
            host_transfer: true,
            host_accepts: true,
        }
    }
}

fn ft_with(
    dir: &Path,
    accept: bool,
    relay_mbps: u32,
) -> (FileTransfer, Arc<Mutex<Vec<TransferEvent>>>) {
    let ft = FileTransfer::new(TransferSettings {
        receive_dir: dir.to_path_buf(),
        allow_receive: accept,
        relay_limit: mbps_to_bytes(relay_mbps),
    });
    let ev: Arc<Mutex<Vec<TransferEvent>>> = Arc::default();
    let e2 = ev.clone();
    ft.set_listener(move |e| {
        if !matches!(e, TransferEvent::Updated) {
            e2.lock().unwrap().push(e);
        }
    });
    (ft, ev)
}

async fn pair(o: Opts) -> Pair {
    let mut so = ServerOpts::default();
    if o.mode != PathMode::Direct {
        let mut r = relay_cfg("127.0.0.1");
        r.max_mbps = o.server_relay_mbps;
        so.relay = Some(r);
    }
    let server = start_server(so).await;
    let sunshine = start_fake_sunshine().await;
    let hdir = TempDir::new();
    let cdir = TempDir::new();
    let hrecv = hdir.0.join("收到的文件");
    let crecv = cdir.0.join("收到的文件");
    let (hft, hevents) = ft_with(&hrecv, o.host_accepts, o.relay_limit_mbps);
    let (cft, cevents) = ft_with(&crecv, true, o.relay_limit_mbps);
    let mut hc = host_cfg(&server.url(), &hdir, sunshine.base);
    hc.path_mode = o.mode;
    hc.transfer = o.host_transfer.then(|| hft.clone());
    let (host, host_events) = Host::start(hc).await.expect("启动被控端");
    let mut cc = ctl_cfg(&server.url(), &cdir);
    cc.path_mode = o.mode;
    cc.transfer = Some(cft.clone());
    let (ctl, ctl_events, info) =
        connect(cc, &host.device_code(), Some(&host.pairing_code())).await;
    let host_peer = info.host_peer_id.clone();
    assert_eq!(info.file_transfer_supported, o.host_transfer);
    Pair {
        _server: server,
        _sunshine: sunshine,
        host,
        _host_events: host_events,
        _hdir: hdir,
        ctl,
        _ctl_events: ctl_events,
        _cdir: cdir,
        hft,
        cft,
        hrecv,
        crecv,
        src: TempDir::new(),
        hevents,
        cevents,
        host_peer,
    }
}

impl Pair {
    /// 主控端看到的被控端身份；被控端看到的主控端身份。
    fn ctl_peer(&self) -> String {
        self.hft
            .peers()
            .first()
            .expect("被控端应看到主控端")
            .peer_id
            .clone()
    }
}

/// 等到某一方能给对方发文件（对方的“接收”开关已经告诉过来）。
async fn wait_can_send(ft: &FileTransfer, peer: &str) {
    let t = Instant::now();
    loop {
        if ft.can_send_to(peer).is_ok() {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "等不到可以发送：{:?}",
            ft.can_send_to(peer)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 等一项满足条件。
async fn wait_item(
    ft: &FileTransfer,
    id: TransferId,
    secs: u64,
    what: &str,
    mut f: impl FnMut(&vv_agent::TransferInfo) -> bool,
) -> vv_agent::TransferInfo {
    let t = Instant::now();
    loop {
        let it = ft.get(id).expect("应有这一项");
        if f(&it) {
            return it;
        }
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "等待“{what}”超时：{it:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_done(ft: &FileTransfer, id: TransferId, secs: u64) -> vv_agent::TransferInfo {
    wait_item(ft, id, secs, "传完", |i| {
        assert!(
            !matches!(
                i.state,
                TransferState::Failed(_) | TransferState::Cancelled { .. }
            ),
            "{i:?}"
        );
        i.state == TransferState::Done
    })
    .await
}

/// 接收方列表里最后一个收好的文件。
fn received(ft: &FileTransfer) -> Vec<vv_agent::TransferInfo> {
    ft.list()
        .into_iter()
        .filter(|i| i.direction == Direction::Receive && i.state == TransferState::Done)
        .collect()
}

/// 小文件、空文件、同名文件（加序号、不覆盖）、两个方向、几个文件排队；事件和进度两端都有。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_empty_queued_and_both_directions() {
    let p = pair(Opts::default()).await;
    wait_can_send(&p.cft, &p.host_peer).await;
    let a = p.src.0.join("小文件.txt");
    std::fs::write(&a, "你好，vv远程\n".repeat(1000)).unwrap();
    let empty = p.src.0.join("空文件");
    std::fs::write(&empty, b"").unwrap();
    // 和接收文件夹里已有的文件同名：不覆盖，加序号。
    std::fs::create_dir_all(&p.hrecv).unwrap();
    std::fs::write(p.hrecv.join("小文件.txt"), b"old").unwrap();
    let mid = p.src.0.join("中等.bin");
    let hm = make_file(&mid, 5_000_000, 7);
    // 三个文件一起排队。
    let ids: Vec<_> = [&a, &empty, &mid]
        .iter()
        .map(|f| p.cft.send_file(&p.host_peer, f).unwrap())
        .collect();
    for id in &ids {
        wait_done(&p.cft, *id, 30).await;
    }
    assert_eq!(std::fs::read(p.hrecv.join("小文件.txt")).unwrap(), b"old");
    assert_eq!(
        std::fs::read(p.hrecv.join("小文件 (1).txt")).unwrap(),
        std::fs::read(&a).unwrap()
    );
    assert_eq!(std::fs::read(p.hrecv.join("空文件")).unwrap(), b"");
    assert_eq!(hash_file(&p.hrecv.join("中等.bin")), hm);
    assert!(leftovers(&p.hrecv).is_empty(), "{:?}", leftovers(&p.hrecv));
    let r = received(&p.hft);
    assert_eq!(r.len(), 3);
    assert!(r.iter().any(|i| i.name == "小文件 (1).txt"));
    // 被控端收到“开始接收”和“收好了”的事件。
    let ev = p.hevents.lock().unwrap().clone();
    assert_eq!(
        ev.iter()
            .filter(|e| matches!(e, TransferEvent::ReceiveStarted { .. }))
            .count(),
        3
    );
    assert_eq!(
        ev.iter()
            .filter(|e| matches!(e, TransferEvent::Received { .. }))
            .count(),
        3
    );
    // 反方向：被控端发给主控端（传文件的连接由主控端打开，被控端经控制通道请求）。
    let back = p.src.0.join("反方向.bin");
    let hb = make_file(&back, 3_000_000, 9);
    let ctl_peer = p.ctl_peer();
    wait_can_send(&p.hft, &ctl_peer).await;
    let id = p.hft.send_file(&ctl_peer, &back).unwrap();
    wait_done(&p.hft, id, 30).await;
    assert_eq!(hash_file(&p.crecv.join("反方向.bin")), hb);
    assert!(
        p.cevents
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, TransferEvent::Received { .. }))
    );
    // 文件夹不能发。
    assert!(matches!(
        p.cft.send_file(&p.host_peer, &p.src.0),
        Err(Error::NotAFile { .. })
    ));
}

/// 几百 MB 的文件：内容一致，测一下速度（打印出来供参考），内存不随文件变大（流式，这里只看能传完）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_file_direct() {
    let p = pair(Opts::default()).await;
    wait_can_send(&p.cft, &p.host_peer).await;
    let f = p.src.0.join("大文件.bin");
    let size = 400_000_000u64;
    let h = make_file(&f, size, 42);
    let t = Instant::now();
    let id = p.cft.send_file(&p.host_peer, &f).unwrap();
    let info = wait_done(&p.cft, id, 300).await;
    let secs = t.elapsed().as_secs_f64();
    println!(
        "本机回环直连：{} MB 用时 {secs:.2} 秒，{:.0} MB/s",
        size / 1_000_000,
        size as f64 / secs / 1e6
    );
    assert_eq!(info.done, size);
    assert_eq!(hash_file(&p.hrecv.join("大文件.bin")), h);
    assert!(leftovers(&p.hrecv).is_empty());
}

/// 一端测速时的计时：给定速率上限，经中转传一个文件。
async fn send_and_wait_running(p: &Pair, f: &Path, min_done: u64) -> TransferId {
    wait_can_send(&p.cft, &p.host_peer).await;
    let id = p.cft.send_file(&p.host_peer, f).unwrap();
    wait_item(&p.cft, id, 30, "传了一部分", |i| {
        i.state == TransferState::Running && i.done >= min_done
    })
    .await;
    id
}

/// 传到一半网络断开：主控端自动重连后，从已经确认的位置接着传（不从头来），最终内容一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumes_after_connection_drop() {
    let p = pair(Opts {
        mode: PathMode::Relay,
        relay_limit_mbps: 80,
        ..Default::default()
    })
    .await;
    let f = p.src.0.join("断线续传.bin");
    let size = 120_000_000u64;
    let h = make_file(&f, size, 3);
    let id = send_and_wait_running(&p, &f, 30_000_000).await;
    let before = p.cft.get(id).unwrap().done;
    // 模拟网络突然中断。
    p.host.debug_drop_connections();
    wait_item(&p.cft, id, 30, "转为等待重连", |i| {
        matches!(i.state, TransferState::Waiting(_))
    })
    .await;
    let info = wait_done(&p.cft, id, 120).await;
    assert!(
        info.resumed_from > 0 && info.resumed_from <= size,
        "应当接着传：{info:?}（中断前 {before}）"
    );
    println!(
        "断开时已传 {} MB，重连后从 {} MB 接着传",
        before / 1_000_000,
        info.resumed_from / 1_000_000
    );
    assert_eq!(hash_file(&p.hrecv.join("断线续传.bin")), h);
    assert!(leftovers(&p.hrecv).is_empty());
    // 接收方：同一项从“等对方接着发”变成完成。
    let r = received(&p.hft);
    assert_eq!(r.len(), 1, "{:?}", p.hft.list());
}

/// 传到一半取消（任一端）：已收到的部分保留；再发同一个文件时接着传。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_then_resend_resumes() {
    let p = pair(Opts {
        mode: PathMode::Relay,
        relay_limit_mbps: 80,
        ..Default::default()
    })
    .await;
    let f = p.src.0.join("取消后重发.bin");
    let size = 100_000_000u64;
    let h = make_file(&f, size, 11);
    // 发送方取消。
    let id = send_and_wait_running(&p, &f, 20_000_000).await;
    p.cft.cancel(id);
    wait_item(&p.cft, id, 10, "已取消", |i| {
        i.state == TransferState::Cancelled { by_peer: false }
    })
    .await;
    // 接收方看到“对方取消了”，临时文件还在。
    let rid = p.hft.list().first().unwrap().id;
    wait_item(&p.hft, rid, 10, "对方取消", |i| {
        i.state == TransferState::Cancelled { by_peer: true }
    })
    .await;
    assert_eq!(leftovers(&p.hrecv).len(), 2, "{:?}", leftovers(&p.hrecv));
    // 重发：接着传。
    let id2 = p.cft.send_file(&p.host_peer, &f).unwrap();
    let info = wait_done(&p.cft, id2, 60).await;
    assert!(info.resumed_from >= 10_000_000, "{info:?}");
    assert_eq!(hash_file(&p.hrecv.join("取消后重发.bin")), h);
    // 接收方取消，再由发送方“重试”。
    let g = p.src.0.join("接收方取消.bin");
    let hg = make_file(&g, 60_000_000, 12);
    let id3 = send_and_wait_running(&p, &g, 10_000_000).await;
    let rid = p
        .hft
        .list()
        .into_iter()
        .find(|i| i.name == "接收方取消.bin")
        .unwrap()
        .id;
    p.hft.cancel(rid);
    wait_item(&p.cft, id3, 10, "对方取消", |i| {
        i.state == TransferState::Cancelled { by_peer: true }
    })
    .await;
    assert!(p.cft.get(id3).unwrap().can_retry());
    p.cft.retry(id3);
    let info = wait_done(&p.cft, id3, 60).await;
    assert!(info.resumed_from > 0, "{info:?}");
    assert_eq!(hash_file(&p.hrecv.join("接收方取消.bin")), hg);
    assert!(leftovers(&p.hrecv).is_empty());
}

/// 接收方的临时文件被改坏（或状态文件损坏）：再发时核对不一致，从头传，最终内容正确。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupted_partial_is_detected_and_restarted() {
    let p = pair(Opts {
        mode: PathMode::Relay,
        relay_limit_mbps: 80,
        ..Default::default()
    })
    .await;
    let f = p.src.0.join("会被改坏.bin");
    let size = 80_000_000u64;
    let h = make_file(&f, size, 21);
    let id = send_and_wait_running(&p, &f, 20_000_000).await;
    p.cft.cancel(id);
    wait_item(&p.cft, id, 10, "已取消", |i| {
        matches!(i.state, TransferState::Cancelled { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // 把临时文件开头的一个字节改掉。
    let part = std::fs::read_dir(&p.hrecv)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|x| x.to_string_lossy().ends_with(partial::PART_SUFFIX))
        .expect("应有临时文件");
    {
        let mut b = std::fs::read(&part).unwrap();
        assert!(b.len() > 1000);
        b[100] ^= 0xff;
        std::fs::write(&part, &b).unwrap();
    }
    let id2 = p.cft.send_file(&p.host_peer, &f).unwrap();
    let info = wait_done(&p.cft, id2, 60).await;
    assert_eq!(info.resumed_from, 0, "改坏的部分不能接着用：{info:?}");
    assert_eq!(hash_file(&p.hrecv.join("会被改坏.bin")), h);
    assert!(leftovers(&p.hrecv).is_empty());

    // 状态文件损坏：也从头来。
    let g = p.src.0.join("状态文件坏了.bin");
    let hg = make_file(&g, 50_000_000, 22);
    let id3 = send_and_wait_running(&p, &g, 10_000_000).await;
    p.cft.cancel(id3);
    wait_item(&p.cft, id3, 10, "已取消", |i| {
        matches!(i.state, TransferState::Cancelled { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let state = std::fs::read_dir(&p.hrecv)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|x| x.to_string_lossy().ends_with(".vvpart.json"))
        .expect("应有状态文件");
    std::fs::write(&state, b"{ broken").unwrap();
    let id4 = p.cft.send_file(&p.host_peer, &g).unwrap();
    let info = wait_done(&p.cft, id4, 60).await;
    assert_eq!(info.resumed_from, 0);
    assert_eq!(hash_file(&p.hrecv.join("状态文件坏了.bin")), hg);
    assert!(leftovers(&p.hrecv).is_empty());
}

/// 对方是旧版本（不支持）或关闭了接收：发送入口不可用、给出原因；会话中途关掉接收，发过去的被拒绝；
/// 连接和隧道不受影响。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsupported_or_receive_off() {
    // 被控端没有文件互传（相当于旧版本）。
    let p = pair(Opts {
        host_transfer: false,
        ..Default::default()
    })
    .await;
    let f = p.src.0.join("a.txt");
    std::fs::write(&f, b"x").unwrap();
    assert_eq!(
        p.cft.send_file(&p.host_peer, &f),
        Err(Error::FileTransferUnsupported)
    );
    assert!(p.cft.peers().is_empty());
    assert!(p.ctl.is_connected());
    tcp_echo(
        p.ctl
            .connected_info()
            .unwrap()
            .local_addr(vv_proto::ports::tcp_ports(p._sunshine.base)[0])
            .unwrap(),
        10_000,
    )
    .await;

    // 被控端关闭了接收。
    let p = pair(Opts {
        host_accepts: false,
        ..Default::default()
    })
    .await;
    let f = p.src.0.join("a.txt");
    std::fs::write(&f, b"x").unwrap();
    // 对方的开关传过来之前和之后都不能发。
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        p.cft.send_file(&p.host_peer, &f),
        Err(Error::FileReceiveOff)
    );
    assert_eq!(p.cft.peers().len(), 1);
    assert!(!p.cft.peers()[0].accepts);
    // 打开后可以发。
    let mut s = p.hft.settings();
    s.allow_receive = true;
    p.hft.set_settings(s.clone());
    wait_can_send(&p.cft, &p.host_peer).await;
    let id = p.cft.send_file(&p.host_peer, &f).unwrap();
    wait_done(&p.cft, id, 20).await;
    // 加入队列后对方又关掉：被拒绝，给出原因。
    s.allow_receive = false;
    let g = p.src.0.join("b.txt");
    std::fs::write(&g, b"y").unwrap();
    let id = p.cft.send_file(&p.host_peer, &g).unwrap();
    p.hft.set_settings(s);
    let info = wait_item(&p.cft, id, 20, "结束", |i| i.state.is_finished()).await;
    // 关得够快就被拒绝；关得慢了可能已经传完——两种都可以，但不能卡住。
    if let TransferState::Failed(why) = &info.state {
        assert!(why.contains("允许接收文件"), "{why}");
    }
    assert!(p.ctl.is_connected());
}

/// 经中转：按设置的上限限速（在服务器自己的限速之内），界面能知道“经中转”；改设置立即生效（切到直连时
/// 解除限速走的也是这条路）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_is_rate_limited() {
    let p = pair(Opts {
        mode: PathMode::Relay,
        relay_limit_mbps: 16,
        server_relay_mbps: Some(200.0),
        ..Default::default()
    })
    .await;
    wait_can_send(&p.cft, &p.host_peer).await;
    assert!(p.cft.peers()[0].relayed, "主控端应知道经中转");
    let f = p.src.0.join("中转限速.bin");
    let size = 16_000_000u64;
    let h = make_file(&f, size, 5);
    let t = Instant::now();
    let id = p.cft.send_file(&p.host_peer, &f).unwrap();
    let mid = wait_item(&p.cft, id, 30, "传了一会儿", |i| {
        i.state == TransferState::Running && i.done > 4_000_000
    })
    .await;
    assert!(mid.relayed, "{mid:?}");
    wait_done(&p.cft, id, 60).await;
    let secs = t.elapsed().as_secs_f64();
    let mbps = size as f64 * 8.0 / secs / 1e6;
    println!(
        "中转限速 16 Mbps：{} MB 用时 {secs:.2} 秒，平均 {mbps:.1} Mbps",
        size / 1_000_000
    );
    assert!(mbps < 19.0, "应被限在约 16 Mbps：{mbps:.1}");
    assert!(mbps > 10.0, "也不应慢太多：{mbps:.1}");
    assert_eq!(hash_file(&p.hrecv.join("中转限速.bin")), h);

    // 中途放开限速：立即变快。
    let g = p.src.0.join("中途放开.bin");
    make_file(&g, 60_000_000, 6);
    let id = p.cft.send_file(&p.host_peer, &g).unwrap();
    wait_item(&p.cft, id, 30, "开始传", |i| {
        i.state == TransferState::Running && i.done > 2_000_000
    })
    .await;
    let mut s = p.cft.settings();
    s.relay_limit = 0;
    let t = Instant::now();
    let d0 = p.cft.get(id).unwrap().done;
    p.cft.set_settings(s);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let d1 = p.cft.get(id).unwrap().done;
    let fast = (d1 - d0) as f64 * 8.0 / t.elapsed().as_secs_f64() / 1e6;
    println!("放开限速后约 {fast:.0} Mbps");
    assert!(fast > 30.0, "放开后应明显变快：{fast:.1} Mbps");
    wait_done(&p.cft, id, 60).await;
}

/// 慢线路：发送方把数据全交给本机的发送缓冲区之后，还要很久才送完。只要对方确认的位置还在前进就继续等，
/// 不会误判“等对方保存文件超时”而重来。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_line_does_not_time_out_while_progressing() {
    let p = pair(Opts {
        mode: PathMode::Relay,
        relay_limit_mbps: 8,
        server_relay_mbps: Some(200.0),
        ..Default::default()
    })
    .await;
    wait_can_send(&p.cft, &p.host_peer).await;
    // 10 MB 按 8 Mbps 要约 10 秒，远超过 3 秒的“没有进展”时限；整个文件都装得进 32 MB 的发送缓冲区。
    p.cft.debug_set_saved_timeout(Duration::from_secs(3));
    let f = p.src.0.join("慢线路.bin");
    let h = make_file(&f, 10_000_000, 11);
    let t = Instant::now();
    let id = p.cft.send_file(&p.host_peer, &f).unwrap();
    let mut running = false;
    let done = wait_item(&p.cft, id, 60, "传完", |i| {
        running |= i.state == TransferState::Running;
        assert!(
            !running || matches!(i.state, TransferState::Running | TransferState::Done),
            "中途不该重来：{i:?}"
        );
        i.state == TransferState::Done
    })
    .await;
    assert!(t.elapsed() > Duration::from_secs(6), "{:?}", t.elapsed());
    assert_eq!(done.resumed_from, 0);
    assert_eq!(hash_file(&p.hrecv.join("慢线路.bin")), h);
}
