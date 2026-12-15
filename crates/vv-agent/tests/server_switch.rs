//! 被控端在几台服务器之间换来换去：设备码按服务器分别记住，换回原来的服务器时拿回同一个设备码；
//! 旧格式的状态文件（只记一份设备码）读进来时不丢现有的设备码。

mod common;

use common::*;
use vv_agent::Host;

async fn code_on(url: &str, dir: &TempDir) -> String {
    let (host, _ev) = Host::start(host_cfg(url, dir, random_base()))
        .await
        .expect("启动被控端");
    let code = host.device_code();
    host.shutdown().await;
    code
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switching_back_to_a_server_restores_its_device_code() {
    let a = start_server(ServerOpts::default()).await;
    let b = start_server(ServerOpts::default()).await;
    let (ua, ub) = (a.url(), b.url());
    let dir = TempDir::new();

    let on_a = code_on(&ua, &dir).await;
    let on_b = code_on(&ub, &dir).await;
    assert_ne!(on_a, on_b, "两台服务器各自给码");
    assert_eq!(code_on(&ua, &dir).await, on_a, "换回 A 应拿回 A 给的设备码");
    assert_eq!(code_on(&ub, &dir).await, on_b, "再换回 B 也一样");

    // 状态文件里两台服务器各一条，现在用的是 B。
    let st: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.0.join("host-state.json")).unwrap())
            .unwrap();
    assert_eq!(st["code"], on_b.as_str());
    let regs = st["registrations"].as_array().unwrap();
    assert_eq!(regs.len(), 2, "{st}");
    assert_eq!(regs[0]["code"], on_b.as_str(), "最近用的在前");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_state_file_keeps_its_device_code() {
    let a = start_server(ServerOpts::default()).await;
    let b = start_server(ServerOpts::default()).await;
    let (ua, ub) = (a.url(), b.url());
    let dir = TempDir::new();
    let on_a = code_on(&ua, &dir).await;

    // 改写成 0.3.0 及以前的格式：只有一份设备码和令牌。
    let path = dir.0.join("host-state.json");
    let mut st: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    st.as_object_mut().unwrap().remove("registrations");
    std::fs::write(&path, serde_json::to_string_pretty(&st).unwrap()).unwrap();

    // 旧文件直接启动：设备码不变。
    assert_eq!(code_on(&ua, &dir).await, on_a);
    // 再改回旧格式，换到 B 再换回 A：A 的设备码仍然在。
    let mut st: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    st.as_object_mut().unwrap().remove("registrations");
    std::fs::write(&path, serde_json::to_string_pretty(&st).unwrap()).unwrap();
    let on_b = code_on(&ub, &dir).await;
    assert_ne!(on_b, on_a);
    assert_eq!(code_on(&ua, &dir).await, on_a);
}
