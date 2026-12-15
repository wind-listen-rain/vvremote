//! 服务器的候选地址和连接码：桌面版和安卓版共用的规则。
//!
//! - [`merge_candidates`]：连上服务器后，用服务器自己告诉的候选地址（`/v1/info` 的 `addresses`）刷新本地保存的列表；
//! - [`parse_join_code_json`]：解析连接码，结果写成 JSON（安卓的 JNI 用，Java 只需要读 JSON）；
//! - [`join_code_for`]：用本地保存的服务器设置生成连接码（“添加设备”用）；
//! - [`make_join_code_json`]：[`join_code_for`] 的 JSON 包装（安卓的 JNI 用）。

use serde::{Deserialize, Serialize};
use vv_proto::joincode::{self, JoinCode, JoinCodeError};

use crate::stream::normalize_server;

/// 最多保存几个候选地址。
pub const MAX_CANDIDATES: usize = joincode::MAX_ADDRS;

/// 规范成 `http://主机:端口`；格式不对时按 [`normalize_server`] 的结果原样保留。
pub fn canon(s: &str) -> String {
    let n = normalize_server(s);
    joincode::canonical_server(&n).unwrap_or(n)
}

/// 地址的主机部分是不是一个 IP（而不是域名）。
fn is_ip_literal(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |x| x.1);
    let host = if let Some(r) = rest.strip_prefix('[') {
        r.split_once(']').map_or(r, |x| x.0)
    } else {
        rest.rsplit_once(':').map_or(rest, |x| x.0)
    };
    host.parse::<std::net::IpAddr>().is_ok()
}

/// 主机部分是不是本机回环（`127.x`、`::1`、`localhost`）。
pub fn is_loopback(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |x| x.1);
    let host = if let Some(r) = rest.strip_prefix('[') {
        r.split_once(']').map_or(r, |x| x.0)
    } else {
        rest.rsplit_once(':').map_or(rest, |x| x.0)
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// 连上服务器后刷新候选地址。
///
/// - `current`：本地保存的列表；`chosen`：这次连上用的地址；`advertised`：服务器告诉的它自己的候选地址。
/// - 服务器没告诉（旧版服务器、或不是内置服务器）时原样返回 `current`。
/// - 否则新列表依次是：这次用的地址（不在服务器的列表里时放最前，例如本机自己的 `127.0.0.1`，或手填的地址）、
///   服务器的列表、原来列表里的域名（域名一般不会变，可能是用户自己填的；原来的 IP 地址如果服务器不再报，
///   多半已经失效，丢掉）。去重，最多 [`MAX_CANDIDATES`] 个。
pub fn merge_candidates(current: &[String], chosen: &str, advertised: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |s: String, out: &mut Vec<String>| {
        if !s.is_empty() && !out.contains(&s) && out.len() < MAX_CANDIDATES {
            out.push(s);
        }
    };
    let adv: Vec<String> = advertised
        .iter()
        .map(|s| canon(s))
        .filter(|s| !s.is_empty())
        .collect();
    if adv.is_empty() {
        let mut keep = Vec::new();
        for c in current {
            push(canon(c), &mut keep);
        }
        return keep;
    }
    let chosen = canon(chosen);
    if !adv.contains(&chosen) {
        push(chosen, &mut out);
    }
    for a in adv {
        push(a, &mut out);
    }
    for c in current {
        let c = canon(c);
        if !is_ip_literal(&c) && !is_loopback(&c) {
            push(c, &mut out);
        }
    }
    out
}

/// 用本地的服务器设置生成连接码。本机回环地址（`127.0.0.1` 之类）对别的设备没用，不放进去；
/// 一个可用的地址都没有时报错。
pub fn join_code_for(
    servers: &[String],
    access_key: Option<&str>,
    name: Option<&str>,
) -> Result<String, JoinCodeError> {
    let list: Vec<String> = servers
        .iter()
        .map(|s| canon(s))
        .filter(|s| !s.is_empty() && !is_loopback(s))
        .filter(|s| joincode::canonical_server(s).is_some())
        .take(MAX_CANDIDATES)
        .collect();
    joincode::encode(&JoinCode {
        servers: list,
        access_key: access_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string),
        name: name.map(str::to_string),
    })
}

/// [`parse_join_code_json`] 的结果。
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ParseResult {
    Ok {
        ok: bool,
        servers: Vec<String>,
        access_key: Option<String>,
        name: Option<String>,
    },
    Err {
        ok: bool,
        code: &'static str,
        message: String,
    },
}

/// 连接码解析失败的稳定代码（给 Java 判断用；给用户看的是 `message`）。
pub fn join_error_code(e: JoinCodeError) -> &'static str {
    match e {
        JoinCodeError::Empty => "empty",
        JoinCodeError::NotJoinCode => "not_join_code",
        JoinCodeError::Damaged => "damaged",
        JoinCodeError::NewerVersion => "newer_version",
        JoinCodeError::TooLong => "too_long",
        JoinCodeError::NoServer => "no_server",
        JoinCodeError::BadAddress | JoinCodeError::TooMuch => "invalid",
    }
}

/// 解析连接码，结果写成 JSON：
///
/// - 成功：`{"ok":true,"servers":["http://192.168.1.23:7843",…],"access_key":"…"或null,"name":"书房电脑"或null}`；
/// - 失败：`{"ok":false,"code":"damaged","message":"连接码不完整或有抄错的地方…"}`。
///
/// 任何输入都返回合法的 JSON，不会 panic。
pub fn parse_join_code_json(text: &str) -> String {
    let r = match joincode::decode(text) {
        Ok(c) => ParseResult::Ok {
            ok: true,
            servers: c.servers,
            access_key: c.access_key,
            name: c.name,
        },
        Err(e) => ParseResult::Err {
            ok: false,
            code: join_error_code(e),
            message: joincode::explain(text, e),
        },
    };
    serde_json::to_string(&r).unwrap_or_else(|_| {
        r#"{"ok":false,"code":"internal","message":"解析连接码时出了意外。"}"#.to_string()
    })
}

/// [`make_join_code_json`] 的输入。
#[derive(Debug, Deserialize)]
struct MakeRequest {
    #[serde(default)]
    servers: Vec<String>,
    #[serde(default)]
    access_key: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// [`make_join_code_json`] 的结果。
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum MakeResult {
    Ok {
        ok: bool,
        join_code: String,
    },
    Err {
        ok: bool,
        code: &'static str,
        message: String,
    },
}

/// 用 JSON 描述的服务器设置生成连接码（安卓“添加设备”用；规则与 [`join_code_for`] 相同）。
///
/// - 输入：`{"servers":["http://192.168.1.23:7843",…],"access_key":"…"或null,"name":"书房电脑"或null}`；
///   `access_key`、`name` 可省略，空字符串视为没有。
/// - 成功：`{"ok":true,"join_code":"VV1…"}`；
/// - 失败：`{"ok":false,"code":"no_server","message":"给用户看的中文原因"}`（`code` 的取值与
///   [`join_error_code`] 相同；输入的 JSON 本身不对时为 `invalid`）。
///
/// 任何输入都返回合法的 JSON，不会 panic。
pub fn make_join_code_json(request: &str) -> String {
    let r = match serde_json::from_str::<MakeRequest>(request) {
        Err(_) => MakeResult::Err {
            ok: false,
            code: "invalid",
            message: "生成连接码时出了意外（参数格式不对）。".to_string(),
        },
        Ok(req) => {
            let name = req.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
            match join_code_for(&req.servers, req.access_key.as_deref(), name) {
                Ok(join_code) => MakeResult::Ok {
                    ok: true,
                    join_code,
                },
                Err(e) => MakeResult::Err {
                    ok: false,
                    code: join_error_code(e),
                    message: match e {
                        // 生成时的“没有地址”与解析时的说法不同：是本机保存的地址对别的设备没用。
                        JoinCodeError::NoServer => {
                            "现在保存的服务器地址只能在本机上用（例如 127.0.0.1），\
                             生成不了给别的设备用的连接码。"
                                .to_string()
                        }
                        e => e.to_string(),
                    },
                },
            }
        }
    };
    serde_json::to_string(&r).unwrap_or_else(|_| {
        r#"{"ok":false,"code":"internal","message":"生成连接码时出了意外。"}"#.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn merge_rules() {
        // 旧服务器：不变（只规范一下写法）。
        assert_eq!(
            merge_candidates(
                &v(&["192.168.1.5", "http://a.example:7843/"]),
                "192.168.1.5",
                &[]
            ),
            v(&["http://192.168.1.5:7843", "http://a.example:7843"])
        );
        // 家里的地址变了：用服务器的新列表；旧 IP 丢掉，域名保留。
        assert_eq!(
            merge_candidates(
                &v(&[
                    "http://192.168.1.5:7843",
                    "http://[2001:db8::5]:7843",
                    "http://home.example:7843"
                ]),
                "http://192.168.1.5:7843",
                &v(&["http://192.168.1.6:7843", "http://[2001:db8::6]:7843"])
            ),
            v(&[
                "http://192.168.1.5:7843",
                "http://192.168.1.6:7843",
                "http://[2001:db8::6]:7843",
                "http://home.example:7843"
            ])
        );
        // 服务器那台电脑自己：127.0.0.1 留在最前。
        assert_eq!(
            merge_candidates(
                &v(&["http://127.0.0.1:7843"]),
                "http://127.0.0.1:7843",
                &v(&["http://192.168.1.6:7843"])
            ),
            v(&["http://127.0.0.1:7843", "http://192.168.1.6:7843"])
        );
        // 用的就是服务器列表里的地址：按服务器的顺序。
        assert_eq!(
            merge_candidates(
                &v(&["http://[2001:db8::6]:7843"]),
                "http://[2001:db8::6]:7843",
                &v(&["http://192.168.1.6:7843", "http://[2001:db8::6]:7843"])
            ),
            v(&["http://192.168.1.6:7843", "http://[2001:db8::6]:7843"])
        );
        // 最多 8 个。
        let many: Vec<String> = (1..=12)
            .map(|i| format!("http://10.0.0.{i}:7843"))
            .collect();
        assert_eq!(
            merge_candidates(&[], "http://10.0.0.1:7843", &many).len(),
            MAX_CANDIDATES
        );
    }

    #[test]
    fn join_code_skips_loopback() {
        let c = join_code_for(
            &v(&[
                "http://127.0.0.1:7843",
                "192.168.1.6",
                "http://[2001:db8::6]:7843",
            ]),
            Some("0123456789abcdef0123456789abcdef"),
            Some("书房电脑"),
        )
        .unwrap();
        let back = joincode::decode(&c).unwrap();
        assert_eq!(
            back.servers,
            v(&["http://192.168.1.6:7843", "http://[2001:db8::6]:7843"])
        );
        assert_eq!(back.name.as_deref(), Some("书房电脑"));
        assert_eq!(
            join_code_for(&v(&["http://127.0.0.1:7843"]), None, None),
            Err(JoinCodeError::NoServer)
        );
        assert!(is_loopback("http://localhost:1") && is_loopback("http://[::1]:7843"));
        assert!(!is_loopback("http://192.168.1.1:7843"));
    }

    #[test]
    fn parse_json_shapes() {
        let code = join_code_for(&v(&["192.168.1.6"]), Some("k"), None).unwrap();
        let ok: serde_json::Value = serde_json::from_str(&parse_join_code_json(&code)).unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["servers"][0], "http://192.168.1.6:7843");
        assert_eq!(ok["access_key"], "k");
        assert!(ok["name"].is_null());
        let bad: serde_json::Value =
            serde_json::from_str(&parse_join_code_json("http://1.2.3.4")).unwrap();
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["code"], "not_join_code");
        assert!(bad["message"].as_str().unwrap().contains("连接码"));
        for junk in ["", "VV1", "\"\\\u{0}", &"Z".repeat(10_000)] {
            let j: serde_json::Value = serde_json::from_str(&parse_join_code_json(junk)).unwrap();
            assert_eq!(j["ok"], false, "{junk}");
        }
    }

    #[test]
    fn make_json_round_trip() {
        let req = serde_json::json!({
            "servers": ["http://127.0.0.1:7843", "192.168.1.6", "http://[2001:db8::6]:7843"],
            "access_key": "0123456789abcdef0123456789abcdef",
            "name": "书房电脑"
        });
        let out: serde_json::Value =
            serde_json::from_str(&make_join_code_json(&req.to_string())).unwrap();
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out.as_object().unwrap().len(), 2, "{out}");
        let code = out["join_code"].as_str().unwrap();
        assert!(code.starts_with("VV1"));
        let back: serde_json::Value = serde_json::from_str(&parse_join_code_json(code)).unwrap();
        assert_eq!(
            back,
            serde_json::json!({
                "ok": true,
                "servers": ["http://192.168.1.6:7843", "http://[2001:db8::6]:7843"],
                "access_key": "0123456789abcdef0123456789abcdef",
                "name": "书房电脑"
            })
        );
        // 可省略的字段、空字符串、null。
        for req in [
            r#"{"servers":["192.168.1.6"]}"#,
            r#"{"servers":["192.168.1.6"],"access_key":null,"name":null}"#,
            r#"{"servers":["192.168.1.6"],"access_key":" ","name":""}"#,
        ] {
            let out: serde_json::Value = serde_json::from_str(&make_join_code_json(req)).unwrap();
            let back: serde_json::Value =
                serde_json::from_str(&parse_join_code_json(out["join_code"].as_str().unwrap()))
                    .unwrap();
            assert!(
                back["access_key"].is_null() && back["name"].is_null(),
                "{req}"
            );
        }
    }

    #[test]
    fn make_json_errors() {
        for (req, code) in [
            (r#"{"servers":["http://127.0.0.1:7843"]}"#, "no_server"),
            (r#"{"servers":[]}"#, "no_server"),
            (r#"{}"#, "no_server"),
            ("", "invalid"),
            ("不是 JSON", "invalid"),
            (r#"{"servers":"192.168.1.6"}"#, "invalid"),
        ] {
            let out: serde_json::Value = serde_json::from_str(&make_join_code_json(req)).unwrap();
            assert_eq!(
                (out["ok"].as_bool(), out["code"].as_str()),
                (Some(false), Some(code)),
                "{req}"
            );
            assert!(!out["message"].as_str().unwrap().is_empty());
        }
    }
}
