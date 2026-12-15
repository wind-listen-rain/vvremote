//! 日志写进数据目录下的文件，并且不出现配对码和画面配对 PIN（单独一个测试程序：日志的全局订阅者每个进程只能装一次）。

mod common;

use std::time::Duration;

use common::*;
use vv_agent::sunshine_pin_handler;
use vv_client::Event;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn log_file_has_no_pairing_code_or_pin() {
    let logs = TempDir::new();
    let path = vv_client::logging::init_file_logging(&logs.0).unwrap();
    assert_eq!(path, logs.0.join("logs").join("vvremote.log"));
    // 再调用一次：返回同一个路径。
    assert_eq!(
        vv_client::logging::init_file_logging(&logs.0).unwrap(),
        path
    );

    let w = world().await;
    w.host
        .set_sunshine_pin_handler(sunshine_pin_handler(|_req| async { Ok(()) }));
    let code = w.host.pairing_code();
    let pin = "7391";
    let dir = TempDir::new();
    let mut cfg = mobile_cfg(&w, &dir);
    // 先给一个错的配对码（错的也不能进日志），再给对的。
    let n: u32 = code.parse().unwrap();
    let wrong = format!("{:06}", (n + 1) % 1_000_000);
    cfg.pairing_code = Some(wrong.clone());
    let mut s = start(cfg);
    s.wait(15, |e| matches!(e, Event::PairingCodeRequired { .. }))
        .await;
    s.session
        .command_json(&format!(r#"{{"cmd":"pairing_code","code":"{code}"}}"#))
        .unwrap();
    s.wait(20, |e| matches!(e, Event::TunnelReady(_))).await;
    s.session
        .command_json(&format!(r#"{{"cmd":"submit_pin","pin":"{pin}"}}"#))
        .unwrap();
    s.wait(10, |e| matches!(e, Event::PinResult { ok: true, .. }))
        .await;
    // 格式不对的命令：错误说明里也不带原文。
    let e = s
        .session
        .command_json(&format!(r#"{{"cmd":"submit_pin","pin":{pin}}}"#))
        .unwrap_err();
    assert!(!e.contains(pin), "{e}");
    s.session.close();
    s.until_end(10).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[控制]"), "日志里应有会话的记录：{text}");
    assert!(text.contains("画面配对码"), "{text}");
    for secret in [code.as_str(), wrong.as_str(), pin] {
        assert!(
            !contains_token(&text, secret),
            "日志里出现了配对码或 PIN（{secret}）：\n{text}"
        );
    }
}

/// `text` 里有没有单独出现的 `secret`（前后不是字母或数字）。时间戳的小数部分、身份的十六进制串里
/// 碰巧含有同样的几位数字不算。
fn contains_token(text: &str, secret: &str) -> bool {
    let b = text.as_bytes();
    text.match_indices(secret).any(|(i, _)| {
        let before = i.checked_sub(1).map(|j| b[j]);
        let after = b.get(i + secret.len()).copied();
        !before.is_some_and(|c| c.is_ascii_alphanumeric())
            && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

#[test]
fn token_matching() {
    assert!(contains_token("PIN 7391，", "7391"));
    assert!(contains_token("\"7391\"", "7391"));
    assert!(!contains_token("07:12:33.173912Z", "7391"));
    assert!(!contains_token("peer a7391f", "7391"));
}
