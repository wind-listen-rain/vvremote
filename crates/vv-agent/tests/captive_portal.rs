//! 网络要先登录（学校、酒店的 Wi-Fi）：访问服务器被重定向到别的主机的网页，或者直接回来一张网页。
//! 都应报成 `Error::CaptivePortal`，而不是“服务器回复格式不对”。另有“连不上别人电脑当的服务器”的说法。

mod common;

use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vv_agent::{Error, Host, PickOptions, check_server, pick_server, pick_server_with};

/// 读完一个 HTTP 请求（请求头加 content-length 那么长的正文），返回请求行。
async fn read_request(s: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = s.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let len: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            while buf.len() < end + 4 + len {
                let n = s.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            return head.lines().next().unwrap_or("").to_string();
        }
    }
    String::new()
}

/// 一个按请求行决定回答的假 HTTP 服务器。
async fn fake_http(answer: fn(&str, u16) -> String, other_port: u16) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let line = read_request(&mut s).await;
                let _ = s.write_all(answer(&line, other_port).as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });
    url
}

fn html_page(_: &str, _: u16) -> String {
    let body = "<!DOCTYPE html><html><body>请登录校园网</body></html>";
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// 什么请求都重定向到另一个端口上的登录页。
fn redirect_all(_: &str, port: u16) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{port}/portal?from=vv\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    )
}

/// `/v1/info` 正常回答，其它请求（注册、长轮询）回来的是网页（登录页只拦了一部分请求的情形）。
fn info_ok_post_html(line: &str, port: u16) -> String {
    if line.starts_with("GET /v1/info") {
        let body = r#"{"version":"0.3.1","reflect_id":null,"reflect_port":null,"relay":false}"#;
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    } else {
        html_page(line, port)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redirect_to_another_host_is_a_login_page() {
    let portal = fake_http(html_page, 0).await;
    let portal_port: u16 = portal.rsplit(':').next().unwrap().parse().unwrap();
    let server = fake_http(redirect_all, portal_port).await;
    match pick_server(std::slice::from_ref(&server), None).await {
        Err(Error::CaptivePortal) => {}
        other => panic!("应判为要先登录网络：{:?}", other.map(|p| p.url)),
    }
    assert_eq!(
        check_server(&server, None).await.unwrap_err(),
        Error::CaptivePortal
    );
    let dir = TempDir::new();
    let e = Host::start(host_cfg(&server, &dir, random_base()))
        .await
        .unwrap_err();
    assert_eq!(e, Error::CaptivePortal);
    let text = e.to_string();
    assert!(
        text.contains("先登录") && !text.contains("格式不对"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_page_instead_of_answer_is_a_login_page() {
    let server = fake_http(html_page, 0).await;
    assert_eq!(
        check_server(&server, None).await.unwrap_err(),
        Error::CaptivePortal
    );
    // 读服务器信息没被拦、注册被拦：被控端启动时也报“要先登录”。
    let server = fake_http(info_ok_post_html, 0).await;
    let dir = TempDir::new();
    let e = Host::start(host_cfg(&server, &dir, random_base()))
        .await
        .unwrap_err();
    assert_eq!(e, Error::CaptivePortal);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_server_is_not_mistaken_for_a_login_page() {
    let s = start_server(ServerOpts::default()).await;
    check_server(&s.url(), None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreachable_peer_hosted_server_says_so() {
    // 连接码里的地址（局域网地址、IPv6）全都连不上：换成“连不上当服务器的那台电脑”。
    // 10.255.255.1 和 2001:db8:: 都是不会有回答的地址，每个只等 0.5 秒。
    let opts = PickOptions {
        per_try: Duration::from_millis(500),
        grace: Duration::from_millis(100),
    };
    let peer = vec![
        "http://10.255.255.1:7843".to_string(),
        "http://[2001:db8::1]:7843".to_string(),
    ];
    match pick_server_with(&peer, None, opts).await {
        Err(Error::PeerServerUnreachable(_)) => {}
        other => panic!("{:?}", other.map(|p| p.url)),
    }
    // 有域名或公网地址时（多半是云主机）：仍是原来的说法。
    let cloud = vec![
        "http://10.255.255.1:7843".to_string(),
        "http://203.0.113.1:7843".to_string(),
    ];
    match pick_server_with(&cloud, None, opts).await {
        Err(Error::ServerUnreachable(_)) => {}
        other => panic!("{:?}", other.map(|p| p.url)),
    }
}
