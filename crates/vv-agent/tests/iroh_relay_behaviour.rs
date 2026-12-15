//! 验证 iroh 1.5 对“端口对中转”候选地址的处理（只用 iroh、一个最小的进程内中转和我们的路径选择器）。
//!
//! 升级 iroh 时这组测试必须仍然通过，它们是“中转地址当作普通 IP 候选交给 iroh”这个设计的依据：
//! 1. 只给中转候选时，iroh 能经中转建立连接并传数据；
//! 2. 建立后 iroh 的 QUIC NAT 穿透（QNT）会探测对方公布的直连地址，打开第二条路径；
//!    我们的选择器随即选中直连，中转路径被关闭；
//! 3. `PathMode::Relay` 时直连路径虽然也被探测打开，但不会被选中，随后被关闭，数据一直走中转；
//! 4. 直连根本不可能时（一端只有 IPv6、另一端只有 IPv4），连接一直走中转。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::{Connection, PathEvent, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
use n0_future::StreamExt;
use tokio::net::UdpSocket;
use vv_agent::PathMode;
use vv_agent::net::new_path_selector;

const ALPN: &[u8] = b"vv-test/0";

/// 最小的端口对中转：第一包锁定地址，X 收到的从 Y 发给被控端，Y 收到的从 X 发给主控端。
struct MiniRelay {
    x: SocketAddr,
    y: SocketAddr,
    forwarded: Arc<AtomicU64>,
}

fn dual_stack(addr: SocketAddr) -> UdpSocket {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP)).unwrap();
    if addr.is_ipv6() {
        s.set_only_v6(false).unwrap();
    }
    s.set_nonblocking(true).unwrap();
    s.bind(&addr.into()).unwrap();
    UdpSocket::from_std(s.into()).unwrap()
}

async fn mini_relay(bind: SocketAddr) -> MiniRelay {
    let sx = Arc::new(dual_stack(bind));
    let sy = Arc::new(dual_stack(bind));
    let (x, y) = (sx.local_addr().unwrap(), sy.local_addr().unwrap());
    let forwarded = Arc::new(AtomicU64::new(0));
    let ctl: Arc<Mutex<Option<SocketAddr>>> = Default::default();
    let host: Arc<Mutex<Option<SocketAddr>>> = Default::default();
    for (from, to, me, other) in [
        (sx.clone(), sy.clone(), ctl.clone(), host.clone()),
        (sy.clone(), sx.clone(), host.clone(), ctl.clone()),
    ] {
        let cnt = forwarded.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let Ok((n, src)) = from.recv_from(&mut buf).await else {
                    continue;
                };
                *me.lock().unwrap() = Some(src);
                let dst = *other.lock().unwrap();
                if let Some(dst) = dst {
                    cnt.fetch_add(1, Ordering::Relaxed);
                    let _ = to.send_to(&buf[..n], dst).await;
                }
            }
        });
    }
    MiniRelay { x, y, forwarded }
}

async fn endpoint(bind: SocketAddr, mode: PathMode, relays: &[SocketAddr]) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr(bind)
        .unwrap()
        .alpns(vec![ALPN.to_vec()])
        .path_selector(new_path_selector(mode, relays))
        .bind()
        .await
        .unwrap()
}

fn selected(conn: &Connection) -> Option<SocketAddr> {
    conn.paths()
        .iter()
        .find(|p| p.is_selected())
        .and_then(|p| match p.remote_addr() {
            TransportAddr::Ip(a) => Some(*a),
            _ => None,
        })
}

/// 记录连接上所有“打开过”的路径的对端地址。
fn record_opened(conn: &Connection) -> Arc<Mutex<Vec<SocketAddr>>> {
    let seen: Arc<Mutex<Vec<SocketAddr>>> = Default::default();
    let s = seen.clone();
    let mut ev = conn.path_events();
    tokio::spawn(async move {
        while let Some(e) = ev.next().await {
            if let PathEvent::Opened {
                remote_addr: TransportAddr::Ip(a),
                ..
            } = e
            {
                s.lock().unwrap().push(a);
            }
        }
    });
    seen
}

/// 被控端先向 Y 发起（反向拨号，同时让中转锁定被控端地址），主控端再只向 X 连接。
async fn connect_via_relay_only(
    h: &Endpoint,
    c: &Endpoint,
    relay: &MiniRelay,
    x: SocketAddr,
    y: SocketAddr,
) -> (Connection, Connection) {
    let h2 = h.clone();
    let acc = tokio::spawn(async move { h2.accept().await.unwrap().await.unwrap() });
    let h3 = h.clone();
    let cid = c.id();
    tokio::spawn(async move {
        let a = EndpointAddr::from_parts(cid, [TransportAddr::Ip(y)]);
        let _ = tokio::time::timeout(Duration::from_secs(5), h3.connect(a, ALPN)).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let a = EndpointAddr::from_parts(h.id(), [TransportAddr::Ip(x)]);
    let conn = tokio::time::timeout(Duration::from_secs(10), c.connect(a, ALPN))
        .await
        .expect("经中转连接超时")
        .unwrap();
    let hc = acc.await.unwrap();
    let _ = relay;
    (conn, hc)
}

async fn ping_pong(conn: &Connection, hc: &Connection) {
    let (mut s, mut r) = conn.open_bi().await.unwrap();
    s.write_all(b"ping").await.unwrap();
    s.finish().unwrap();
    let (mut hs, mut hr) = hc.accept_bi().await.unwrap();
    assert_eq!(hr.read_to_end(100).await.unwrap(), b"ping");
    hs.write_all(b"pong").await.unwrap();
    hs.finish().unwrap();
    assert_eq!(r.read_to_end(100).await.unwrap(), b"pong");
}

async fn wait_selected(conn: &Connection, want: SocketAddr, secs: u64) -> bool {
    for _ in 0..secs * 10 {
        if selected(conn) == Some(want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_first_then_switches_to_direct() {
    let relay = mini_relay("127.0.0.1:0".parse().unwrap()).await;
    let rs = [relay.x, relay.y];
    let h = endpoint("127.0.0.1:0".parse().unwrap(), PathMode::Auto, &rs).await;
    let c = endpoint("127.0.0.1:0".parse().unwrap(), PathMode::Auto, &rs).await;
    let (conn, hc) = connect_via_relay_only(&h, &c, &relay, relay.x, relay.y).await;
    let opened = record_opened(&conn);
    // 连接最初只能走中转（只给了中转候选）。
    assert!(relay.forwarded.load(Ordering::Relaxed) > 0);
    ping_pong(&conn, &hc).await;
    // QNT 探测到直连并切换过去。
    let direct = h.bound_sockets()[0];
    assert!(
        wait_selected(&conn, direct, 10).await,
        "没有切换到直连；当前 {:?}，打开过 {:?}",
        selected(&conn),
        opened.lock().unwrap()
    );
    // 中转路径随后被关闭（客户端只保留一条 IP 路径）。
    tokio::time::sleep(Duration::from_millis(500)).await;
    let remotes: Vec<_> = conn
        .paths()
        .iter()
        .map(|p| p.remote_addr().clone())
        .collect();
    assert_eq!(remotes, vec![TransportAddr::Ip(direct)], "{remotes:?}");
    ping_pong(&conn, &hc).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_mode_probes_direct_but_stays_on_relay() {
    let relay = mini_relay("127.0.0.1:0".parse().unwrap()).await;
    let rs = [relay.x, relay.y];
    let h = endpoint("127.0.0.1:0".parse().unwrap(), PathMode::Relay, &rs).await;
    let c = endpoint("127.0.0.1:0".parse().unwrap(), PathMode::Relay, &rs).await;
    let (conn, hc) = connect_via_relay_only(&h, &c, &relay, relay.x, relay.y).await;
    let opened = record_opened(&conn);
    let direct = h.bound_sockets()[0];
    // 等 QNT 打开直连路径（证明两条路径都被探测过）。
    for _ in 0..50 {
        if opened.lock().unwrap().contains(&direct) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        opened.lock().unwrap().contains(&direct),
        "QNT 没有探测直连：{:?}",
        opened.lock().unwrap()
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(selected(&conn), Some(relay.x));
    let before = relay.forwarded.load(Ordering::Relaxed);
    ping_pong(&conn, &hc).await;
    assert!(
        relay.forwarded.load(Ordering::Relaxed) > before,
        "数据没有经过中转"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_and_relay_candidates_prefer_direct() {
    let relay = mini_relay("127.0.0.1:0".parse().unwrap()).await;
    let rs = [relay.x, relay.y];
    let h = endpoint("127.0.0.1:0".parse().unwrap(), PathMode::Auto, &rs).await;
    let c = endpoint("127.0.0.1:0".parse().unwrap(), PathMode::Auto, &rs).await;
    let direct = h.bound_sockets()[0];
    let h2 = h.clone();
    let acc = tokio::spawn(async move { h2.accept().await.unwrap().await.unwrap() });
    let h3 = h.clone();
    let cid = c.id();
    let y = relay.y;
    tokio::spawn(async move {
        let a = EndpointAddr::from_parts(cid, [TransportAddr::Ip(y)]);
        let _ = tokio::time::timeout(Duration::from_secs(5), h3.connect(a, ALPN)).await;
    });
    let a = EndpointAddr::from_parts(
        h.id(),
        [TransportAddr::Ip(direct), TransportAddr::Ip(relay.x)],
    );
    let conn = c.connect(a, ALPN).await.unwrap();
    let hc = acc.await.unwrap();
    assert!(
        wait_selected(&conn, direct, 5).await,
        "{:?}",
        selected(&conn)
    );
    ping_pong(&conn, &hc).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_impossible_stays_on_relay() {
    let relay = mini_relay("[::]:0".parse().unwrap()).await;
    // 主控端经 IPv4 访问 X，被控端经 IPv6 访问 Y。
    let x = SocketAddr::from(([127, 0, 0, 1], relay.x.port()));
    let y: SocketAddr = format!("[::1]:{}", relay.y.port()).parse().unwrap();
    let rs = [x, y];
    let h = endpoint("[::1]:0".parse().unwrap(), PathMode::Auto, &rs).await;
    let c = endpoint("127.0.0.1:0".parse().unwrap(), PathMode::Auto, &rs).await;
    let (conn, hc) = connect_via_relay_only(&h, &c, &relay, x, y).await;
    ping_pong(&conn, &hc).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(selected(&conn), Some(x));
    assert_eq!(selected(&hc), Some(y));
    ping_pong(&conn, &hc).await;
}

/// 同时绑定 IPv4 和 IPv6 的端点。
async fn dual_endpoint(mode: PathMode, relays: &[SocketAddr]) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind_addr("[::1]:0")
        .unwrap()
        .alpns(vec![ALPN.to_vec()])
        .path_selector(new_path_selector(mode, relays))
        .bind()
        .await
        .unwrap()
}

/// 5. 连接经 IPv4 的中转建立（服务器只有 IPv4，现实中正是这样），之后 QNT 照样会探测对方公布的
///    IPv6 地址并打开 IPv6 直连路径。这是“两端都有全球 IPv6 时能经 IPv6 直连”的依据：
///    IPv6 地址不需要服务器支持 IPv6，只要作为候选交换出去。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ipv6_candidates_are_probed_on_ipv4_relay_connection() {
    let relay = mini_relay("127.0.0.1:0".parse().unwrap()).await;
    let rs = [relay.x, relay.y];
    let h = dual_endpoint(PathMode::Auto, &rs).await;
    let c = dual_endpoint(PathMode::Auto, &rs).await;
    let h_v6 = h
        .bound_sockets()
        .into_iter()
        .find(|a| a.is_ipv6())
        .expect("被控端应绑定了 IPv6");
    // 候选里有 IPv6 地址（绑定在具体地址上时 iroh 直接把它当作候选）。
    assert!(h.addr().ip_addrs().any(|a| a.is_ipv6()), "{:?}", h.addr());
    let (conn, hc) = connect_via_relay_only(&h, &c, &relay, relay.x, relay.y).await;
    let opened = record_opened(&conn);
    ping_pong(&conn, &hc).await;
    let mut saw_v6 = false;
    for _ in 0..100 {
        if opened.lock().unwrap().contains(&h_v6) || selected(&conn) == Some(h_v6) {
            saw_v6 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        saw_v6,
        "没有打开到对方 IPv6 地址 {h_v6} 的路径；打开过 {:?}，当前 {:?}",
        opened.lock().unwrap(),
        selected(&conn)
    );
    ping_pong(&conn, &hc).await;
}

/// 带固定延迟的端口对中转（模拟现实中经云主机绕一圈的几十毫秒）。
async fn slow_relay(bind: SocketAddr, delay: Duration) -> MiniRelay {
    let sx = Arc::new(dual_stack(bind));
    let sy = Arc::new(dual_stack(bind));
    let (x, y) = (sx.local_addr().unwrap(), sy.local_addr().unwrap());
    let forwarded = Arc::new(AtomicU64::new(0));
    let ctl: Arc<Mutex<Option<SocketAddr>>> = Default::default();
    let host: Arc<Mutex<Option<SocketAddr>>> = Default::default();
    for (from, to, me, other) in [
        (sx.clone(), sy.clone(), ctl.clone(), host.clone()),
        (sy.clone(), sx.clone(), host.clone(), ctl.clone()),
    ] {
        let cnt = forwarded.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let Ok((n, src)) = from.recv_from(&mut buf).await else {
                    continue;
                };
                *me.lock().unwrap() = Some(src);
                let dst = *other.lock().unwrap();
                if let Some(dst) = dst {
                    cnt.fetch_add(1, Ordering::Relaxed);
                    let data = buf[..n].to_vec();
                    let to = to.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = to.send_to(&data, dst).await;
                    });
                }
            }
        });
    }
    MiniRelay { x, y, forwarded }
}

/// 一个可以开关的“门”：IPv4 的 `outer` 收到的包转给 `inner`（IPv6），回来的包原路送回。关着时全部丢弃。
/// 用来模拟“一开始打不通、过一阵子网络条件变了才打得通”的直连。
async fn gate(inner: SocketAddr, open: Arc<std::sync::atomic::AtomicBool>) -> SocketAddr {
    let outer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let side = Arc::new(UdpSocket::bind("[::1]:0").await.unwrap());
    let client: Arc<Mutex<Option<SocketAddr>>> = Default::default();
    let addr = outer.local_addr().unwrap();
    {
        let (outer, side, client, open) =
            (outer.clone(), side.clone(), client.clone(), open.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, src)) = outer.recv_from(&mut buf).await {
                if open.load(Ordering::Relaxed) {
                    *client.lock().unwrap() = Some(src);
                    let _ = side.send_to(&buf[..n], inner).await;
                }
            }
        });
    }
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65536];
        while let Ok((n, _)) = side.recv_from(&mut buf).await {
            let c = *client.lock().unwrap();
            if let (true, Some(c)) = (open.load(Ordering::Relaxed), c) {
                let _ = outer.send_to(&buf[..n], c).await;
            }
        }
    });
    addr
}

/// 6. 走上中转以后，iroh 仍会定期（约每 60 秒，见 iroh 的 `UPGRADE_INTERVAL`；只在最好的 IP 路径
///    往返超过 10 毫秒时）重新打洞；直连在会话中途变得可行时，会自动从中转切到直连。
///
/// 要等一分多钟，平时不跑：`cargo test -p vv-agent --test iroh_relay_behaviour -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "要等一分多钟"]
async fn relay_upgrades_to_direct_when_it_becomes_possible() {
    // 主控端只有 IPv4，被控端只有 IPv6，直连本来不可能；被控端额外公布一个 IPv4 候选 G，
    // G 是一扇门，后面通向被控端的 IPv6 地址。门一开始关着。
    let relay = slow_relay("[::]:0".parse().unwrap(), Duration::from_millis(15)).await;
    let x = SocketAddr::from(([127, 0, 0, 1], relay.x.port()));
    let y: SocketAddr = format!("[::1]:{}", relay.y.port()).parse().unwrap();
    let rs = [x, y];
    let h = endpoint("[::1]:0".parse().unwrap(), PathMode::Auto, &rs).await;
    let c = endpoint("127.0.0.1:0".parse().unwrap(), PathMode::Auto, &rs).await;
    let open = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let g = gate(h.bound_sockets()[0], open.clone()).await;
    h.add_external_addr(g).await;
    let (conn, hc) = connect_via_relay_only(&h, &c, &relay, x, y).await;
    let opened = record_opened(&conn);
    ping_pong(&conn, &hc).await;
    let t0 = std::time::Instant::now();
    // 第一轮打洞的探测包要发约 6 秒（9 次，间隔指数增长、最长 2 秒），等它彻底结束再开门。
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(selected(&conn), Some(x), "门关着时应一直走中转");
    open.store(true, Ordering::Relaxed);
    eprintln!("第 10 秒打开了门，等 iroh 下一轮打洞");
    assert!(
        wait_selected(&conn, g, 90).await,
        "90 秒内没有切到直连；打开过 {:?}，当前 {:?}",
        opened.lock().unwrap(),
        selected(&conn)
    );
    eprintln!(
        "连接建立后第 {:.0} 秒切到了直连 {g}",
        t0.elapsed().as_secs_f64()
    );
    ping_pong(&conn, &hc).await;
}
