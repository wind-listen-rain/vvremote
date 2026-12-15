//! 网络诊断在桌面程序里的样子：把连接库的判断（NAT 类型、IPv6、双方合起来能不能直连）换成普通人看得懂的
//! 一句话，并把最近一次的结论存成一个小文件，导出日志时写进 `说明.txt`。

use std::path::{Path, PathBuf};

use vv_agent::{DirectOutlook, NatMapping, NetworkReport};

/// 最近一次网络诊断的结论（数据目录里），导出日志时读它。
pub const LATEST_FILE: &str = "network-latest.txt";

/// 主界面上关于本机网络的一句话；判断不出来时为 `None`（不显示）。
pub fn local_sentence(r: &NetworkReport) -> Option<String> {
    if r.self_hosted {
        // 本机当服务器时，服务器看到的是本机自己，判断不了；照实说。
        return Some(
            "这台电脑自己当服务器，看不出本机网络是否容易直连；别的设备连上来时会自动选能用的线路。"
                .into(),
        );
    }
    match (r.nat, r.outlook()) {
        (NatMapping::Unknown, _) | (_, DirectOutlook::Unknown) => None,
        (_, DirectOutlook::Good) => Some("本机网络容易直连，画面一般不用经服务器中转。".into()),
        (NatMapping::EndpointDependent, _) => {
            Some("这个网络不容易直连，但本机有 IPv6，对方也有 IPv6 时仍能直连。".into())
        }
        (_, DirectOutlook::Fair) => {
            Some("本机网络一般能直连；对方网络较差时会经服务器中转。".into())
        }
        (_, DirectOutlook::Poor) => Some("这个网络不容易直连，连接多半会经服务器中转。".into()),
    }
}

/// 连接时关于双方网络的一句话（只在还没直连时显示）；判断不出来时为 `None`。
pub fn pair_sentence(o: DirectOutlook) -> Option<String> {
    match o {
        DirectOutlook::Good => Some("双方网络应该能直连，正在尝试；打通前先经服务器中转。".into()),
        DirectOutlook::Fair => Some("双方网络有机会直连，打不通时经服务器中转。".into()),
        DirectOutlook::Poor => Some("双方网络都不容易直连，画面会经服务器中转。".into()),
        DirectOutlook::Unknown => None,
    }
}

/// “测试连接”结果后面附的网络类型；判断不出来（例如服务器是旧版本）时为 `None`。
pub fn test_sentence(r: &NetworkReport) -> Option<String> {
    let kind = match r.nat {
        NatMapping::None => "有公网地址",
        NatMapping::EndpointIndependent => "普通家用网络（一般能直连）",
        NatMapping::EndpointDependent => "不容易直连的网络（多半经服务器中转）",
        NatMapping::Unknown => return None,
    };
    Some(format!(
        "本机网络：{kind}{}。",
        if r.has_ipv6() { "，有 IPv6" } else { "" }
    ))
}

fn latest_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LATEST_FILE)
}

/// 记下最近一次的诊断结论（覆盖原来的）。`who` 是谁做的诊断，例如“允许控制本机”“控制远程电脑”。
/// `pair` 是双方合起来的判断（连上新版本的对方之后才有）。
pub fn save_latest(data_dir: &Path, who: &str, r: &NetworkReport, pair: Option<&str>) {
    let now = super::log_export::LocalTime::now().display();
    let mut t = format!(
        "时间：{now}（{who}时诊断）\n结论：{}\n详细：{}\n",
        r.summary(),
        r.details()
    );
    if let Some(p) = pair {
        t.push_str(&format!("双方合起来：{p}\n"));
    }
    let p = latest_path(data_dir);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Err(e) = std::fs::write(&p, t) {
        tracing::debug!("没能记下网络诊断结论：{e}");
    }
}

/// 在已经记下的结论后面补一行“双方合起来”（主控端连上新版本的对方之后）。
pub fn append_pair(data_dir: &Path, pair: &str) {
    let p = latest_path(data_dir);
    let Ok(text) = std::fs::read_to_string(&p) else {
        return;
    };
    let mut kept: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with("双方合起来："))
        .collect();
    let line = format!("双方合起来：{pair}");
    kept.push(&line);
    let _ = std::fs::write(&p, kept.join("\n") + "\n");
}

/// 读出最近一次的结论（导出日志用）；没有时为 `None`。
pub fn read_latest(data_dir: &Path) -> Option<String> {
    std::fs::read_to_string(latest_path(data_dir))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(nat: NatMapping, v6: bool) -> NetworkReport {
        NetworkReport {
            nat,
            public_addr: Some("1.2.3.4:5".parse().unwrap()),
            public_addr_alt: None,
            local_ip: None,
            ipv6: if v6 {
                vec!["2408::1".parse().unwrap()]
            } else {
                vec![]
            },
            note: None,
            self_hosted: false,
        }
    }

    #[test]
    fn sentences_are_plain() {
        let all = [
            local_sentence(&rep(NatMapping::None, false)),
            local_sentence(&rep(NatMapping::EndpointIndependent, false)),
            local_sentence(&rep(NatMapping::EndpointDependent, false)),
            local_sentence(&rep(NatMapping::EndpointDependent, true)),
            pair_sentence(DirectOutlook::Good),
            pair_sentence(DirectOutlook::Fair),
            pair_sentence(DirectOutlook::Poor),
        ];
        for s in all.iter() {
            let s = s.as_deref().unwrap();
            assert!(
                !s.contains("NAT") && !s.contains("对称") && !s.contains("锥形"),
                "{s}"
            );
        }
        assert!(
            all[2].as_deref().unwrap().contains("不容易直连"),
            "{:?}",
            all[2]
        );
        assert_eq!(local_sentence(&rep(NatMapping::Unknown, true)), None);
        // 本机当服务器：一句老实话，不下结论。
        let me = NetworkReport {
            self_hosted: true,
            public_addr: None,
            ..rep(NatMapping::Unknown, false)
        };
        let t = local_sentence(&me).unwrap();
        assert!(
            t.contains("自己当服务器") && !t.contains("容易直连，"),
            "{t}"
        );
        assert_eq!(test_sentence(&me), None);
        assert_eq!(pair_sentence(DirectOutlook::Unknown), None);
        // 旧服务器判断不出：“测试连接”不显示网络类型。
        assert_eq!(test_sentence(&rep(NatMapping::Unknown, false)), None);
        assert!(
            test_sentence(&rep(NatMapping::EndpointDependent, true))
                .unwrap()
                .contains("IPv6")
        );
    }

    #[test]
    fn latest_file_round_trip() {
        let d = std::env::temp_dir().join(format!("vv-net-{:x}", rand::random::<u64>()));
        assert_eq!(read_latest(&d), None);
        save_latest(
            &d,
            "允许控制本机",
            &rep(NatMapping::EndpointDependent, false),
            None,
        );
        append_pair(&d, "不容易直连，双方都是对称型 NAT");
        append_pair(&d, "容易直连，有一方是公网地址");
        let t = read_latest(&d).unwrap();
        assert!(t.contains("允许控制本机时诊断"), "{t}");
        assert!(t.contains("对称型"), "{t}");
        assert_eq!(t.matches("双方合起来：").count(), 1, "{t}");
        assert!(t.contains("有一方是公网地址"), "{t}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
