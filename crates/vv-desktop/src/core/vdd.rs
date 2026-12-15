//! Windows 上的虚拟显示器驱动 Virtual Display Driver（VDD，github.com/VirtualDrivers/Virtual-Display-Driver，
//! MIT 许可）：与系统调用无关的部分（编码命令、解析回复和设置文件、从显示器列表里认出虚拟屏、
//! 算怎样摆放）。写成纯函数，在 Mac 上也能测。真正调系统接口的部分在 `platform/display_windows.rs`。
//!
//! 下面的事实都来自驱动源码（`Virtual Display Driver (HDR)/MttVDD/Driver.cpp`，提交 dc71c43，2026-12-03）：
//! - 命名管道 `\\.\pipe\MTTVirtualDisplayPipe`，安全描述符 `D:(A;;GA;;;WD)`：普通用户就能连。
//!   消息模式；每次连接只处理**一条**命令（`HandleClient` 读一次、处理完就断开）。
//! - 命令是 UTF-16（`wchar_t`）字符串，驱动最多读 127 个字符。
//! - 回复：`PING` 回窄字符（UTF-8）的 `PONG`（`SendToPipe`，不受日志开关影响）；`GETSETTINGS` 回宽字符的
//!   `SETTINGS DEBUG=… LOG=…`；其它命令没有专门的回复，只在设置文件里 `SendLogsThroughPipe` 和日志都开着时
//!   把日志行（窄字符）写回管道。所以除了 `PING`，**不能靠回复判断成功**，要看显示器列表。
//! - `SETDISPLAYCOUNT n`：改设置文件里的屏数（`<monitors><count>`）并重新初始化驱动，**已有的虚拟屏会短暂消失**。
//!   设置文件在注册表 `HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver` 的 `VDDPATH` 指的目录，默认
//!   `C:\VirtualDisplayDriver\vdd_settings.xml`；装好后默认就有 1 块虚拟屏。
//! - 分辨率只能从设置文件的 `<resolutions>` 里选；`<global>` 里的 `g_refresh_rate` 对每个分辨率都适用。
//! - 虚拟屏的 EDID：厂商代码 `MTT`（字节 0x36 0x94）、产品代码 0x1337、显示器名称“VDD by MTT”
//!   （只有用户自己换了 EDID 并打开 `PreventSpoof` 时才会不同）。

/// 驱动的命名管道。
pub const PIPE_NAME: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
/// 设置文件的默认目录。
pub const DEFAULT_DIR: &str = r"C:\VirtualDisplayDriver";
/// 设置文件名。
pub const SETTINGS_FILE: &str = "vdd_settings.xml";
/// 注册表里设置目录的位置。
pub const REG_KEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";
pub const REG_VALUE: &str = "VDDPATH";

/// 驱动的默认分辨率列表（读不到设置文件时按它）。
pub const DEFAULT_SIZES: [(u32, u32); 3] = [(1920, 1080), (2560, 1440), (3840, 2160)];
pub const DEFAULT_RATES: [u32; 6] = [60, 90, 120, 144, 165, 240];

/// 把命令编成驱动读的样子（UTF-16LE，不带结尾的 0，驱动自己补）。太长（超过 120 个字符）时返回 `None`。
pub fn encode_command(cmd: &str) -> Option<Vec<u8>> {
    let units: Vec<u16> = cmd.encode_utf16().collect();
    if units.is_empty() || units.len() > 120 {
        return None;
    }
    Some(units.iter().flat_map(|u| u.to_le_bytes()).collect())
}

/// 读回复：驱动有时写窄字符（UTF-8）、有时写宽字符（UTF-16LE），按内容判断；去掉结尾的 0 和空白。
pub fn decode_reply(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    // 宽字符的 ASCII 文本：奇数位置几乎全是 0。
    let odd_zero = bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
    let pairs = bytes.len() / 2;
    let text = if pairs > 0 && odd_zero * 10 >= pairs * 9 {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    text.trim_matches(|c: char| c == '\0' || c.is_whitespace())
        .to_string()
}

/// `PING` 的回复是否说明驱动在工作。
pub fn is_pong(reply: &str) -> bool {
    reply
        .lines()
        .any(|l| l.trim_end_matches('\0').trim() == "PONG")
        || reply.contains("PONG")
}

/// 从设置文件里读到的东西。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// `<monitors><count>`。
    pub count: Option<u32>,
    /// `<resolutions>` 里的分辨率（去重，按出现顺序）。
    pub sizes: Vec<(u32, u32)>,
    /// 可用的刷新率：`<global>` 里的加上各分辨率自己的（去重、从小到大）。
    pub rates: Vec<u32>,
}

/// 设置文件可能是 UTF-8 或 UTF-16（带 BOM），转成文字。
pub fn decode_settings_file(bytes: &[u8]) -> String {
    match bytes {
        [0xFF, 0xFE, rest @ ..] => {
            let u: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16_lossy(&u)
        }
        [0xFE, 0xFF, rest @ ..] => {
            let u: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            String::from_utf16_lossy(&u)
        }
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// 去掉 XML 注释。
fn strip_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(i) = rest.find("<!--") {
        out.push_str(&rest[..i]);
        match rest[i..].find("-->") {
            Some(j) => rest = &rest[i + j + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// `<tag>…</tag>` 的所有内容（不处理嵌套同名标签，设置文件里没有）。
fn all_tags<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut v = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        match after.find(&close) {
            Some(j) => {
                v.push(&after[..j]);
                rest = &after[j + close.len()..];
            }
            None => break,
        }
    }
    v
}

fn num(s: &str) -> Option<u32> {
    let t = s.trim();
    // 刷新率可能写成小数（59.94）：取整。
    t.parse::<u32>()
        .ok()
        .or_else(|| t.parse::<f64>().ok().map(|f| f.round() as u32))
}

/// 解析设置文件（只读我们关心的几项；格式不对的项跳过）。
pub fn parse_settings(xml: &str) -> Settings {
    let xml = strip_comments(xml);
    let count = all_tags(&xml, "monitors")
        .first()
        .and_then(|m| all_tags(m, "count").first().and_then(|c| num(c)));
    let mut sizes = Vec::new();
    let mut rates: Vec<u32> = Vec::new();
    for g in all_tags(&xml, "global") {
        rates.extend(all_tags(g, "g_refresh_rate").into_iter().filter_map(num));
    }
    for block in all_tags(&xml, "resolutions") {
        for r in all_tags(block, "resolution") {
            let w = all_tags(r, "width").first().and_then(|x| num(x));
            let h = all_tags(r, "height").first().and_then(|x| num(x));
            if let (Some(w), Some(h)) = (w, h)
                && w > 0
                && h > 0
                && !sizes.contains(&(w, h))
            {
                sizes.push((w, h));
            }
            rates.extend(all_tags(r, "refresh_rate").into_iter().filter_map(num));
        }
    }
    rates.retain(|r| (10..=500).contains(r));
    rates.sort_unstable();
    rates.dedup();
    Settings {
        count,
        sizes,
        rates,
    }
}

/// 显示器的 EDID 厂商代码是否是 `MTT`。Windows 报的值字节序不定，两种都认。
fn is_mtt(mfg: u16) -> bool {
    mfg == 0x3694 || mfg == 0x9436
}

/// 从显示器的设备路径、名称、EDID 厂商和产品代码认出 VDD 的虚拟屏。
pub fn is_vdd_target(device_path: &str, friendly: &str, mfg: u16, product: u16) -> bool {
    let p = device_path.to_ascii_uppercase();
    p.contains("MTT1337")
        || friendly.trim().eq_ignore_ascii_case("VDD by MTT")
        || (is_mtt(mfg) && product == 0x1337)
}

/// 一块屏现在的状态（只看活动的显示路径）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetState {
    /// 没有活动的路径（屏在“断开”状态）。
    Inactive,
    /// 和别的屏共用一个源（复制模式）。
    Cloned,
    /// 自己一个源（扩展模式）。
    Extended,
}

/// 活动路径的要点（与 Windows 的结构无关）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePath {
    /// 源：(适配器, 源编号)。
    pub source: (u64, u32),
    /// 目标：(适配器, 目标编号)。
    pub target: (u64, u32),
}

/// 目标 `target` 现在的状态。
pub fn target_state(paths: &[ActivePath], target: (u64, u32)) -> TargetState {
    let Some(p) = paths.iter().find(|p| p.target == target) else {
        return TargetState::Inactive;
    };
    if paths
        .iter()
        .any(|o| o.target != target && o.source == p.source)
    {
        TargetState::Cloned
    } else {
        TargetState::Extended
    }
}

/// 一块桌面区域（源模式的位置和大小）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// 虚拟屏应放的位置：紧挨着其它所有屏最右边的那条边，顶边与主屏（位于 0,0 的那块）对齐。
/// `others` 为空时放在 (0, 0)。
pub fn right_of(others: &[Area]) -> (i32, i32) {
    let right = others
        .iter()
        .map(|a| a.x.saturating_add(a.w as i32))
        .max()
        .unwrap_or(0);
    let top = others
        .iter()
        .find(|a| a.x == 0 && a.y == 0)
        .map(|a| a.y)
        .unwrap_or(0);
    (right, top)
}

/// 在同一个适配器上找一个没被活动路径占用的源编号（`candidates` 是这个目标所有可能的源编号，按优先顺序）。
pub fn free_source(used: &[(u64, u32)], adapter: u64, candidates: &[u32]) -> Option<u32> {
    candidates
        .iter()
        .copied()
        .find(|id| !used.contains(&(adapter, *id)))
}

/// 删掉一些路径之后整理模式表：只保留还被引用的模式，返回“旧序号 → 新序号”（不再引用的为 `None`）。
/// `refs` 是留下的路径引用的模式序号（`u32::MAX` 表示没有引用）。
pub fn compact_modes(refs: &[u32], n_modes: usize) -> Vec<Option<u32>> {
    let mut used = vec![false; n_modes];
    for r in refs {
        if (*r as usize) < n_modes {
            used[*r as usize] = true;
        }
    }
    let mut map = vec![None; n_modes];
    let mut next = 0u32;
    for (i, u) in used.iter().enumerate() {
        if *u {
            map[i] = Some(next);
            next += 1;
        }
    }
    map
}

/// 写进崩溃恢复记号的东西：建屏时改过什么。正常删屏后删掉记号；下次启动时还在就按它恢复。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Undo {
    /// 把驱动的屏数从这个值改大了（结束时改回去）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_count: Option<u32>,
    /// 把原来“断开”的虚拟屏打开了（结束时再断开它）。值是虚拟屏的设备路径（目标编号会变，按路径认）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deactivate_path: Option<String>,
}

impl Undo {
    pub fn is_empty(&self) -> bool {
        self.restore_count.is_none() && self.deactivate_path.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_and_replies() {
        assert_eq!(
            encode_command("PING").unwrap(),
            vec![b'P', 0, b'I', 0, b'N', 0, b'G', 0]
        );
        assert_eq!(encode_command("SETDISPLAYCOUNT 2").unwrap().len(), 34);
        assert!(encode_command("").is_none());
        assert!(encode_command(&"X".repeat(200)).is_none());
        // PING 回的是窄字符。
        assert_eq!(decode_reply(b"PONG"), "PONG");
        assert!(is_pong(&decode_reply(b"PONG")));
        // 之后可能跟着日志行。
        let r = decode_reply(b"PONG2026-12-15 10:00:00 [PIPE] Heartbeat Ping\n");
        assert!(is_pong(&r));
        // GETSETTINGS 回的是宽字符，带结尾的 0。
        let wide: Vec<u8> = "SETTINGS DEBUG=false LOG=false\0"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(decode_reply(&wide), "SETTINGS DEBUG=false LOG=false");
        assert!(!is_pong(&decode_reply(&wide)));
        assert_eq!(decode_reply(&[]), "");
    }

    /// 驱动仓库里自带的设置文件（节选，含注释）。
    const SAMPLE: &str = r#"<?xml version='1.0' encoding='utf-8'?>
<!-- 说明 <count>9</count> 注释里的不算 -->
<vdd_settings>
    <monitors>
        <count>1</count>
    </monitors>
    <gpu>
        <friendlyname>default</friendlyname>
    </gpu>
    <global>
        <g_refresh_rate>60</g_refresh_rate>
        <g_refresh_rate>90</g_refresh_rate>
        <g_refresh_rate>120</g_refresh_rate>
        <g_refresh_rate>144</g_refresh_rate>
        <g_refresh_rate>165</g_refresh_rate>
        <g_refresh_rate>240</g_refresh_rate>
    </global>
    <resolutions>
        <resolution>
            <width>1920</width>
            <height>1080</height>
            <refresh_rate>60</refresh_rate>
        </resolution>
        <resolution>
            <width>2560</width>
            <height>1440</height>
            <refresh_rate>59.94</refresh_rate>
        </resolution>
        <resolution>
            <width>3840</width>
            <height>2160</height>
            <refresh_rate>60</refresh_rate>
        </resolution>
        <resolution>
            <width>abc</width>
            <height>1</height>
        </resolution>
    </resolutions>
    <logging>
        <SendLogsThroughPipe>true</SendLogsThroughPipe>
    </logging>
</vdd_settings>"#;

    #[test]
    fn settings_file() {
        let s = parse_settings(SAMPLE);
        assert_eq!(s.count, Some(1));
        assert_eq!(s.sizes, vec![(1920, 1080), (2560, 1440), (3840, 2160)]);
        assert_eq!(s.rates, vec![60, 90, 120, 144, 165, 240]);
        // 屏数是 0、没有分辨率列表。
        let s =
            parse_settings("<vdd_settings><monitors><count> 0 </count></monitors></vdd_settings>");
        assert_eq!(s.count, Some(0));
        assert!(s.sizes.is_empty());
        // 乱的内容不 panic。
        let s = parse_settings("<monitors><count>");
        assert_eq!(s.count, None);
        // UTF-16 带 BOM 的文件。
        let mut b = vec![0xFF, 0xFE];
        b.extend(SAMPLE.encode_utf16().flat_map(|u| u.to_le_bytes()));
        assert_eq!(parse_settings(&decode_settings_file(&b)).count, Some(1));
        let mut b = vec![0xEF, 0xBB, 0xBF];
        b.extend(SAMPLE.as_bytes());
        assert_eq!(parse_settings(&decode_settings_file(&b)).sizes.len(), 3);
    }

    #[test]
    fn recognize_vdd() {
        assert!(is_vdd_target(
            r"\\?\DISPLAY#MTT1337#5&2b5f4b3e&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}",
            "",
            0,
            0
        ));
        assert!(is_vdd_target("", "VDD by MTT", 0, 0));
        assert!(is_vdd_target("", "", 0x3694, 0x1337));
        assert!(is_vdd_target("", "", 0x9436, 0x1337));
        // 真的显示器。
        assert!(!is_vdd_target(
            r"\\?\DISPLAY#BOE0A1D#4&1c3b9a1&0&UID8388688#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}",
            "",
            0x09E5,
            0x0A1D
        ));
        assert!(!is_vdd_target("", "DELL U2720Q", 0x10AC, 0x1337));
    }

    #[test]
    fn states_and_layout() {
        let main = ActivePath {
            source: (1, 0),
            target: (1, 100),
        };
        let vdd = (9, 7);
        assert_eq!(target_state(&[main], vdd), TargetState::Inactive);
        let ext = ActivePath {
            source: (9, 0),
            target: vdd,
        };
        assert_eq!(target_state(&[main, ext], vdd), TargetState::Extended);
        // 复制：和主屏共用同一个源。
        let clone = ActivePath {
            source: (1, 0),
            target: vdd,
        };
        assert_eq!(target_state(&[main, clone], vdd), TargetState::Cloned);

        // 主屏 1920×1080 在 (0,0)，左边还有一块 1280×1024：虚拟屏放在主屏右边 (1920, 0)。
        let a = [
            Area {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            Area {
                x: -1280,
                y: 100,
                w: 1280,
                h: 1024,
            },
        ];
        assert_eq!(right_of(&a), (1920, 0));
        assert_eq!(right_of(&[]), (0, 0));

        assert_eq!(free_source(&[(9, 0)], 9, &[0, 1, 2]), Some(1));
        assert_eq!(free_source(&[(1, 0)], 9, &[0, 1]), Some(0));
        assert_eq!(free_source(&[(9, 0), (9, 1)], 9, &[0, 1]), None);
    }

    #[test]
    fn compact() {
        // 5 个模式，删掉一条路径后只剩 0、3、4 被引用。
        let map = compact_modes(&[0, 3, 4, u32::MAX], 5);
        assert_eq!(map, vec![Some(0), None, None, Some(1), Some(2)]);
        // 越界的引用忽略。
        assert_eq!(compact_modes(&[9], 2), vec![None, None]);
        let u = Undo {
            restore_count: Some(0),
            deactivate_path: None,
        };
        let s = serde_json::to_string(&u).unwrap();
        assert_eq!(s, r#"{"restore_count":0}"#);
        assert_eq!(serde_json::from_str::<Undo>(&s).unwrap(), u);
        assert!(Undo::default().is_empty());
    }
}
