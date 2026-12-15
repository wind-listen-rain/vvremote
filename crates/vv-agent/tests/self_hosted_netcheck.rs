//! 本机自己当服务器（服务器地址是回环地址）时不做网络诊断：NAT 类型报“无法判断”，不出现
//! “没有 NAT（公网地址）”“对称型”这类结论。单独一个测试程序，因为 `tests/netcheck.rs` 打开了
//! “回环地址上也照常判断”的测试开关（进程内全局）。

mod common;

use common::*;
use vv_agent::{Host, HostEvent, NatMapping, NetworkReport};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_on_loopback_server_does_not_guess() {
    let server = start_server(ServerOpts::default()).await;
    let dir = TempDir::new();
    let (host, mut ev) = Host::start(host_cfg(&server.url(), &dir, random_base()))
        .await
        .unwrap();
    let HostEvent::NetworkReport(r) =
        wait_host_event(&mut ev, 15, |e| matches!(e, HostEvent::NetworkReport(_))).await
    else {
        unreachable!()
    };
    check(&r);
    // 命令行 `vv netcheck` / “测试连接”用的那条路也一样。
    check(&vv_agent::check_network(&server.url()).await.unwrap());
    host.shutdown().await;
}

fn check(r: &NetworkReport) {
    assert!(r.self_hosted, "{r:?}");
    assert_eq!(r.nat, NatMapping::Unknown);
    assert!(r.public_addr.is_none() && r.public_addr_alt.is_none());
    let text = format!("{} {}", r.summary(), r.details());
    assert!(text.contains(vv_agent::SELF_HOSTED_NOTE), "{text}");
    for bad in ["没有 NAT", "公网地址", "对称型", "锥形"] {
        assert!(!text.contains(bad), "{text}");
    }
}
