//! 连接码：把“服务器的一组候选地址 + 访问密钥 + 可选的服务器显示名”编成一串可以粘贴、也可以做成二维码的文字。
//!
//! 别的设备粘贴这串文字（或扫二维码），就能把服务器地址和访问密钥一次填好。
//!
//! # 格式（第 1 版）
//!
//! ```text
//! VV1 + Base32(正文 + 校验)
//! ```
//!
//! - 前缀 `VV1`：`VV` 表示 vv远程，`1` 是格式的大版本。将来不兼容的格式用 `VV2`……，旧程序看到会提示“请先升级”。
//! - Base32 用 Crockford 字母表（`0-9A-Z`，去掉 `I L O U`），只有大写字母和数字：微信、短信、邮件都不会改动它，
//!   而且二维码能用最省地方的“字母数字”模式。解析时不分大小写，`I`/`L` 当 `1`、`O` 当 `0`（抄写时常见的混淆）。
//! - 正文是一串“标签、长度、内容”（各 1 字节、1 字节、长度个字节）：
//!   - `0x01` 地址（可以有多个，按先后顺序就是优先顺序）：第一个字节是种类（`0x04` IPv4、`0x06` IPv6、`0x01` 主机名），
//!     最高位为 1 时后面跟 2 字节端口（大端），否则端口是默认的 7843；再后面是 4 或 16 字节的地址，或主机名的 ASCII。
//!   - `0x02` 访问密钥（UTF-8 原文）；`0x03` 访问密钥（原文是偶数位小写十六进制时，存成字节，省一半长度）。
//!   - `0x04` 服务器的显示名（UTF-8）。
//!   - 不认识的标签：小于 `0x80` 的忽略（以后加的可选字段）；`0x80` 及以上的表示“不懂就不能用”，提示升级。
//! - 校验：最后 4 个字节是 `BLAKE3("vv-join-v1" + 正文)` 的前 4 个字节，抄错一个字、少抄一截都能发现。
//!
//! 解析时容忍首尾和中间的空白、换行、全角空格、全角字母数字、各种引号和括号，以及前面的说明文字（例如“连接码：”）。
//! 任何输入都不会 panic；输入有长度上限。
//!
//! 连接码里有访问密钥，**不能写进日志**：要写日志的文字先过一遍 [`redact`]。

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// 前缀（大写）。
pub const PREFIX: &str = "VV1";
/// 地址里没写端口时的默认端口（vv-server 的默认端口）。
pub const DEFAULT_PORT: u16 = 7843;
/// 最多几个候选地址。
pub const MAX_ADDRS: usize = 8;
/// 访问密钥最长多少字节。
pub const MAX_KEY_BYTES: usize = 128;
/// 显示名最长多少个字（超出的部分编码时截掉）。
pub const MAX_NAME_CHARS: usize = 24;
/// 解析时接受的最长输入（字符数）。
pub const MAX_INPUT_CHARS: usize = 4096;

const TAG_ADDR: u8 = 0x01;
const TAG_KEY: u8 = 0x02;
const TAG_KEY_HEX: u8 = 0x03;
const TAG_NAME: u8 = 0x04;
const KIND_HOST: u8 = 0x01;
const KIND_V4: u8 = 0x04;
const KIND_V6: u8 = 0x06;
const KIND_PORT: u8 = 0x80;
const CHECK_LEN: usize = 4;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// 连接码的内容。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JoinCode {
    /// 服务器的候选地址，规范形式 `http://主机:端口`（IPv6 带方括号），按优先顺序。
    pub servers: Vec<String>,
    /// 访问密钥（服务器没设置时为 `None`）。
    pub access_key: Option<String>,
    /// 服务器的显示名（例如“书房电脑”），可省略。
    pub name: Option<String>,
}

/// 解析或生成连接码失败的原因。[`fmt::Display`] 是给普通用户看的中文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinCodeError {
    /// 什么都没填。
    Empty,
    /// 不是 vv远程 的连接码。
    NotJoinCode,
    /// 不完整或抄错了（校验不对、长度不对、有不该有的字符）。
    Damaged,
    /// 来自更新版本的 vv远程。
    NewerVersion,
    /// 太长了（不像连接码）。
    TooLong,
    /// 里面没有服务器地址。
    NoServer,
    /// 生成时：某个地址的格式不对（只支持 `http://主机:端口`）。
    BadAddress,
    /// 生成时：访问密钥太长或地址太多。
    TooMuch,
}

/// 解析失败时给用户看的说明。比 [`JoinCodeError`] 自带的多一步：用户把 6 位配对码或 9 位设备码
/// 填进了连接码的位置时（这三种码容易混），直接告诉他填错了地方。
pub fn explain(input: &str, e: JoinCodeError) -> String {
    if e == JoinCodeError::NotJoinCode {
        let t: String = input
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-' && *c != '\u{3000}')
            .collect();
        if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
            match t.len() {
                6 => {
                    return "这是 6 位的配对码，不是连接码。连接码是以 VV1 开头的一长串，在提供服务器的那台电脑上点“添加设备”就能看到；配对码要等到连接某台电脑时才输入。".into();
                }
                9 => {
                    return "这是 9 位的设备码，不是连接码。连接码是以 VV1 开头的一长串，在提供服务器的那台电脑上点“添加设备”就能看到；设备码请回到主界面的“连接电脑”里输入。".into();
                }
                _ => {}
            }
        }
    }
    e.to_string()
}

impl fmt::Display for JoinCodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "请先粘贴连接码。",
            Self::NotJoinCode => {
                "这不是 vv远程 的连接码。连接码以 VV1 开头，请在提供服务器的那台电脑上点“添加设备”复制。"
            }
            Self::Damaged => {
                "连接码不完整或有抄错的地方。请直接复制粘贴整段连接码，或者扫二维码，不要手抄。"
            }
            Self::NewerVersion => "这个连接码来自更新版本的 vv远程，请先把本机的 vv远程 升级到最新版。",
            Self::TooLong => "粘贴的内容太长了，不像连接码。请只复制连接码那一段。",
            Self::NoServer => "这个连接码里没有服务器地址，请让对方重新生成一个。",
            Self::BadAddress => "服务器地址的格式不对，生成不了连接码。",
            Self::TooMuch => "服务器地址太多或访问密钥太长，生成不了连接码。",
        })
    }
}

impl std::error::Error for JoinCodeError {}

// ---------------------------------------------------------------- 地址

/// 一个解析好的地址。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Host {
    V4(Ipv4Addr),
    V6(Ipv6Addr),
    Name(String),
}

/// 主机名是否只含字母、数字、`-`、`.`，长度合适。
fn valid_hostname(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        && !h.starts_with('.')
        && !h.starts_with('-')
}

/// 解析 `http://主机:端口`（也接受不带 `http://`、不带端口、末尾带 `/` 的写法）。
fn parse_server(s: &str) -> Option<(Host, u16)> {
    let s = s.trim().trim_end_matches('/');
    let rest = match s.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
        Some(_) => return None,
        None => s,
    };
    if rest.contains('/') || rest.contains('@') || rest.is_empty() {
        return None;
    }
    let (host, port) = if let Some(r) = rest.strip_prefix('[') {
        let (h, tail) = r.split_once(']')?;
        let port = match tail {
            "" => DEFAULT_PORT,
            t => t.strip_prefix(':')?.parse().ok()?,
        };
        (Host::V6(h.parse().ok()?), port)
    } else {
        let (h, port) = match rest.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (rest, DEFAULT_PORT),
        };
        match h.parse::<IpAddr>() {
            Ok(IpAddr::V4(a)) => (Host::V4(a), port),
            Ok(IpAddr::V6(_)) => return None, // IPv6 必须带方括号
            Err(_) if valid_hostname(h) => (Host::Name(h.to_ascii_lowercase()), port),
            Err(_) => return None,
        }
    };
    (port != 0).then_some((host, port))
}

fn format_server(h: &Host, port: u16) -> String {
    match h {
        Host::V4(a) => format!("http://{a}:{port}"),
        Host::V6(a) => format!("http://[{a}]:{port}"),
        Host::Name(n) => format!("http://{n}:{port}"),
    }
}

/// 把一个服务器地址规范成连接码里用的形式 `http://主机:端口`；格式不对时为 `None`。
pub fn canonical_server(s: &str) -> Option<String> {
    parse_server(s).map(|(h, p)| format_server(&h, p))
}

// ---------------------------------------------------------------- Base32

fn b32_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() * 8 / 5 + 1);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &b in data {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((acc >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// 一个字符在字母表里的值（不分大小写；`I`/`L` 当 `1`，`O` 当 `0`）。
fn b32_value(c: u8) -> Option<u8> {
    let c = c.to_ascii_uppercase();
    match c {
        b'O' => Some(0),
        b'I' | b'L' => Some(1),
        _ => ALPHABET.iter().position(|&a| a == c).map(|i| i as u8),
    }
}

fn b32_decode(s: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 5 / 8);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &c in s {
        acc = (acc << 5) | b32_value(c)? as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
        acc &= 0xFF;
    }
    // 末尾凑不满一个字节的位必须是 0（多抄、少抄一个字时通常不是）。
    if bits >= 5 || (acc & ((1 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

// ---------------------------------------------------------------- 编码

fn checksum(body: &[u8]) -> [u8; CHECK_LEN] {
    let mut h = blake3::Hasher::new();
    h.update(b"vv-join-v1");
    h.update(body);
    let d = h.finalize();
    let mut out = [0u8; CHECK_LEN];
    out.copy_from_slice(&d.as_bytes()[..CHECK_LEN]);
    out
}

fn push_field(out: &mut Vec<u8>, tag: u8, value: &[u8]) -> Result<(), JoinCodeError> {
    let len = u8::try_from(value.len()).map_err(|_| JoinCodeError::TooMuch)?;
    out.push(tag);
    out.push(len);
    out.extend_from_slice(value);
    Ok(())
}

fn is_lower_hex(s: &str) -> bool {
    !s.is_empty()
        && s.len().is_multiple_of(2)
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 显示名：去掉控制字符、首尾空白，最多 [`MAX_NAME_CHARS`] 个字。
fn clean_name(n: &str) -> String {
    n.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME_CHARS)
        .collect()
}

/// 生成连接码。地址按给出的顺序（去重）；没有地址、地址格式不对、太多太长时报错。
pub fn encode(code: &JoinCode) -> Result<String, JoinCodeError> {
    let mut body = Vec::with_capacity(96);
    let mut seen = Vec::new();
    for s in &code.servers {
        let (host, port) = parse_server(s).ok_or(JoinCodeError::BadAddress)?;
        if seen.contains(&(host.clone(), port)) {
            continue;
        }
        seen.push((host.clone(), port));
        let mut v = Vec::with_capacity(20);
        let kind = match &host {
            Host::V4(_) => KIND_V4,
            Host::V6(_) => KIND_V6,
            Host::Name(_) => KIND_HOST,
        };
        if port == DEFAULT_PORT {
            v.push(kind);
        } else {
            v.push(kind | KIND_PORT);
            v.extend_from_slice(&port.to_be_bytes());
        }
        match &host {
            Host::V4(a) => v.extend_from_slice(&a.octets()),
            Host::V6(a) => v.extend_from_slice(&a.octets()),
            Host::Name(n) => v.extend_from_slice(n.as_bytes()),
        }
        push_field(&mut body, TAG_ADDR, &v)?;
    }
    if seen.is_empty() {
        return Err(JoinCodeError::NoServer);
    }
    if seen.len() > MAX_ADDRS {
        return Err(JoinCodeError::TooMuch);
    }
    if let Some(k) = code.access_key.as_deref().filter(|k| !k.is_empty()) {
        if k.len() > MAX_KEY_BYTES {
            return Err(JoinCodeError::TooMuch);
        }
        if is_lower_hex(k) {
            let bytes: Vec<u8> = (0..k.len() / 2)
                .map(|i| u8::from_str_radix(&k[i * 2..i * 2 + 2], 16).unwrap_or(0))
                .collect();
            push_field(&mut body, TAG_KEY_HEX, &bytes)?;
        } else {
            push_field(&mut body, TAG_KEY, k.as_bytes())?;
        }
    }
    if let Some(n) = code.name.as_deref() {
        let n = clean_name(n);
        if !n.is_empty() {
            push_field(&mut body, TAG_NAME, n.as_bytes())?;
        }
    }
    let sum = checksum(&body);
    body.extend_from_slice(&sum);
    Ok(format!("{PREFIX}{}", b32_encode(&body)))
}

// ---------------------------------------------------------------- 解析

/// 解析时要去掉的引号、括号和不可见字符。
fn is_noise(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\''
                | '`'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '「'
                | '」'
                | '『'
                | '』'
                | '《'
                | '》'
                | '〈'
                | '〉'
                | '<'
                | '>'
                | '('
                | ')'
                | '（'
                | '）'
                | '【'
                | '】'
                | '['
                | ']'
                | '\u{200B}'
                | '\u{200C}'
                | '\u{200D}'
                | '\u{2060}'
                | '\u{FEFF}'
        )
}

/// 全角字母数字换成半角，去掉空白、引号等，得到一串紧凑的文字。
fn clean(input: &str) -> String {
    input
        .chars()
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .filter(|c| !is_noise(*c))
        .collect()
}

/// 在紧凑的文字里找 `VV<数字>` 前缀（不分大小写）。返回 (位置, 版本数字)。
fn find_prefix(s: &[u8]) -> Option<(usize, u8)> {
    let mut i = 0;
    while i + 2 < s.len() {
        if s[i].eq_ignore_ascii_case(&b'v')
            && s[i + 1].eq_ignore_ascii_case(&b'v')
            && s[i + 2].is_ascii_digit()
            // 前面不能紧挨着字母或数字（避免在别的长串里误认）。
            && (i == 0 || !s[i - 1].is_ascii_alphanumeric())
        {
            return Some((i, s[i + 2] - b'0'));
        }
        i += 1;
    }
    None
}

/// 粗看一段文字是不是连接码（以 `VV` 加数字开头，可带引号、空白）。界面用它判断“粘贴进服务器地址框的是不是连接码”。
pub fn looks_like(input: &str) -> bool {
    if input.chars().count() > MAX_INPUT_CHARS {
        return false;
    }
    let c = clean(input);
    let b = c.as_bytes();
    b.len() >= 3
        && b[0].eq_ignore_ascii_case(&b'v')
        && b[1].eq_ignore_ascii_case(&b'v')
        && b[2].is_ascii_digit()
}

/// 解析连接码。容忍空白、换行、引号、全角字符和前面的说明文字；任何输入都不会 panic。
pub fn decode(input: &str) -> Result<JoinCode, JoinCodeError> {
    if input.chars().count() > MAX_INPUT_CHARS {
        return Err(JoinCodeError::TooLong);
    }
    let c = clean(input);
    if c.is_empty() {
        return Err(JoinCodeError::Empty);
    }
    let b = c.as_bytes();
    let (at, ver) = find_prefix(b).ok_or(JoinCodeError::NotJoinCode)?;
    if ver != 1 {
        return Err(if ver > 1 {
            JoinCodeError::NewerVersion
        } else {
            JoinCodeError::NotJoinCode
        });
    }
    let start = at + PREFIX.len();
    let run = b[start..]
        .iter()
        .take_while(|&&x| x.is_ascii_alphanumeric())
        .count();
    let text = &b[start..start + run];
    let raw = b32_decode(text).ok_or(JoinCodeError::Damaged)?;
    if raw.len() < CHECK_LEN + 2 {
        return Err(JoinCodeError::Damaged);
    }
    let (body, sum) = raw.split_at(raw.len() - CHECK_LEN);
    if checksum(body) != sum {
        return Err(JoinCodeError::Damaged);
    }
    parse_body(body)
}

fn parse_body(body: &[u8]) -> Result<JoinCode, JoinCodeError> {
    let mut out = JoinCode::default();
    let mut i = 0;
    while i < body.len() {
        let tag = body[i];
        let len = *body.get(i + 1).ok_or(JoinCodeError::Damaged)? as usize;
        let v = body.get(i + 2..i + 2 + len).ok_or(JoinCodeError::Damaged)?;
        i += 2 + len;
        match tag {
            TAG_ADDR => {
                // 校验通过、但地址本身不认识（例如以后加的新种类）：跳过这一个。
                if let Some(s) = parse_addr(v)
                    && !out.servers.contains(&s)
                    && out.servers.len() < MAX_ADDRS
                {
                    out.servers.push(s);
                }
            }
            TAG_KEY => {
                let k = std::str::from_utf8(v).map_err(|_| JoinCodeError::Damaged)?;
                out.access_key = (!k.is_empty()).then(|| k.to_string());
            }
            TAG_KEY_HEX => {
                let k: String = v.iter().map(|b| format!("{b:02x}")).collect();
                out.access_key = (!k.is_empty()).then_some(k);
            }
            TAG_NAME => {
                let n = clean_name(&String::from_utf8_lossy(v));
                out.name = (!n.is_empty()).then_some(n);
            }
            t if t >= 0x80 => return Err(JoinCodeError::NewerVersion),
            _ => {} // 以后加的可选字段
        }
    }
    if out.servers.is_empty() {
        return Err(JoinCodeError::NoServer);
    }
    Ok(out)
}

fn parse_addr(v: &[u8]) -> Option<String> {
    let (&kind, mut rest) = v.split_first()?;
    let port = if kind & KIND_PORT != 0 {
        let (p, r) = rest.split_at_checked(2)?;
        rest = r;
        u16::from_be_bytes([p[0], p[1]])
    } else {
        DEFAULT_PORT
    };
    if port == 0 {
        return None;
    }
    let host = match kind & !KIND_PORT {
        KIND_V4 => Host::V4(Ipv4Addr::from(<[u8; 4]>::try_from(rest).ok()?)),
        KIND_V6 => Host::V6(Ipv6Addr::from(<[u8; 16]>::try_from(rest).ok()?)),
        KIND_HOST => {
            let n = std::str::from_utf8(rest).ok()?;
            if !valid_hostname(n) || n.parse::<IpAddr>().is_ok() {
                return None;
            }
            Host::Name(n.to_ascii_lowercase())
        }
        _ => return None,
    };
    Some(format_server(&host, port))
}

// ---------------------------------------------------------------- 遮盖

/// 把文字里的连接码换成 `VV1…（连接码已隐藏）`（写日志、导出日志前用）。
/// 认法：`VV` 加一位数字（不分大小写），前面不紧挨字母数字，后面紧跟至少 12 个字母或数字。
pub fn redact(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut i = 0;
    while i + 2 < b.len() {
        if b[i].eq_ignore_ascii_case(&b'v')
            && b[i + 1].eq_ignore_ascii_case(&b'v')
            && b[i + 2].is_ascii_digit()
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
        {
            let run = b[i + 3..]
                .iter()
                .take_while(|x| x.is_ascii_alphanumeric())
                .count();
            if run >= 12 {
                // i 和 i+3+run 都落在 ASCII 字符上，是合法的切分位置。
                out.push_str(&text[last..i]);
                out.push_str(&text[i..i + 3]);
                out.push_str("…（连接码已隐藏）");
                i += 3 + run;
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> JoinCode {
        JoinCode {
            servers: vec![
                "http://192.168.1.23:7843".into(),
                "http://[2001:db8:1:2::23]:7843".into(),
                "http://vv.example.com:9000".into(),
            ],
            access_key: Some("0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4".into()),
            name: Some("书房电脑".into()),
        }
    }

    /// 简单的伪随机数（测试不依赖 rand）。
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn pairing_code_or_device_code_in_the_wrong_place_is_explained() {
        let e = |t: &str| explain(t, decode(t).unwrap_err());
        assert!(e("482913").contains("配对码"));
        assert!(e(" 482 913 ").contains("配对码"));
        assert!(e("286 913 457").contains("设备码"));
        assert!(e("286913457").contains("设备码"));
        // 其它情况还是原来的说明。
        assert_eq!(e("你好"), JoinCodeError::NotJoinCode.to_string());
        assert_eq!(e("12345"), JoinCodeError::NotJoinCode.to_string());
        assert_eq!(e(""), JoinCodeError::Empty.to_string());
    }

    #[test]
    fn round_trip_and_shape() {
        let c = sample();
        let s = encode(&c).unwrap();
        assert!(s.starts_with("VV1"), "{s}");
        assert!(
            s.bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
        );
        // 三个地址（含一个主机名）、16 字节密钥、四个汉字的名字：一百三十来个字。
        assert!(s.len() <= 140, "{} {s}", s.len());
        assert_eq!(decode(&s).unwrap(), c);
        // 只有一个局域网地址和密钥时很短。
        let short = JoinCode {
            servers: vec!["192.168.1.5".into()],
            access_key: Some("0123456789abcdef0123456789abcdef".into()),
            name: None,
        };
        let s2 = encode(&short).unwrap();
        assert!(s2.len() <= 60, "{} {s2}", s2.len());
        let back = decode(&s2).unwrap();
        assert_eq!(back.servers, vec!["http://192.168.1.5:7843".to_string()]);
        assert_eq!(back.access_key, short.access_key);
    }

    #[test]
    fn keys_of_any_form_survive() {
        for k in [
            "a",
            "ABCDEF",
            "0f3a9c2b7d1e4f60a5b8c9d0",
            "abc",
            "密钥 key-1",
            "k8Jq2v-family",
        ] {
            let c = JoinCode {
                servers: vec!["http://203.0.113.7:7843".into()],
                access_key: Some(k.into()),
                name: None,
            };
            assert_eq!(
                decode(&encode(&c).unwrap()).unwrap().access_key.as_deref(),
                Some(k)
            );
        }
        // 没有密钥。
        let c = JoinCode {
            servers: vec!["http://203.0.113.7:7843".into()],
            ..Default::default()
        };
        assert_eq!(decode(&encode(&c).unwrap()).unwrap().access_key, None);
        // 太长的密钥。
        let c = JoinCode {
            servers: vec!["http://203.0.113.7".into()],
            access_key: Some("x".repeat(MAX_KEY_BYTES + 1)),
            name: None,
        };
        assert_eq!(encode(&c), Err(JoinCodeError::TooMuch));
    }

    #[test]
    fn tolerant_parsing() {
        let s = encode(&sample()).unwrap();
        let lower = s.to_lowercase();
        let mid = s.len() / 2;
        let variants = [
            format!("  {s}\n"),
            format!("“{s}”"),
            format!("「{s}」"),
            format!("'{s}'"),
            format!("连接码：{s}"),
            format!("{s}。"),
            format!("{}\n{}", &s[..mid], &s[mid..]),
            format!("{}\u{3000}{}", &s[..mid], &s[mid..]),
            format!("{} {}", &s[..20], &s[20..]),
            lower.clone(),
            // 全角。
            s.chars()
                .map(|c| char::from_u32(c as u32 + 0xFEE0).unwrap())
                .collect::<String>(),
            // 抄写时常见的混淆：0 写成 O、1 写成 I 或 L。
            format!(
                "VV1{}",
                s[3..]
                    .replace('0', "O")
                    .replacen('1', "I", 2)
                    .replace('1', "l")
            ),
        ];
        for v in &variants {
            assert_eq!(decode(v).unwrap(), sample(), "{v}");
            assert!(looks_like(v) || v.starts_with("连接码"), "{v}");
        }
    }

    #[test]
    fn bad_inputs_have_plain_reasons() {
        let s = encode(&sample()).unwrap();
        assert_eq!(decode(""), Err(JoinCodeError::Empty));
        assert_eq!(decode("  \n\u{3000} "), Err(JoinCodeError::Empty));
        assert_eq!(
            decode("http://1.2.3.4:7843"),
            Err(JoinCodeError::NotJoinCode)
        );
        assert_eq!(decode("你好"), Err(JoinCodeError::NotJoinCode));
        // 截断。
        assert_eq!(decode(&s[..s.len() - 5]), Err(JoinCodeError::Damaged));
        assert_eq!(decode(&s[..10]), Err(JoinCodeError::Damaged));
        assert_eq!(decode("VV1"), Err(JoinCodeError::Damaged));
        // 更新的版本。
        assert_eq!(
            decode(&format!("VV2{}", &s[3..])),
            Err(JoinCodeError::NewerVersion)
        );
        // 太长。
        assert_eq!(
            decode(&"A".repeat(MAX_INPUT_CHARS + 1)),
            Err(JoinCodeError::TooLong)
        );
        // 有不该有的字符（U 不在字母表里）。
        let mut bad = s.clone().into_bytes();
        bad[10] = b'U';
        assert_eq!(
            decode(std::str::from_utf8(&bad).unwrap()),
            Err(JoinCodeError::Damaged)
        );
        // 每个原因都是中文、没有技术词。
        for e in [
            JoinCodeError::Empty,
            JoinCodeError::NotJoinCode,
            JoinCodeError::Damaged,
            JoinCodeError::NewerVersion,
            JoinCodeError::TooLong,
            JoinCodeError::NoServer,
        ] {
            let t = e.to_string();
            assert!(
                !t.contains("NAT") && !t.contains("IPv6") && !t.contains("端口"),
                "{t}"
            );
        }
    }

    #[test]
    fn every_single_character_change_is_caught() {
        let s = encode(&sample()).unwrap();
        let b = s.as_bytes();
        for i in 3..b.len() {
            for &c in ALPHABET {
                if c == b[i] {
                    continue;
                }
                let mut m = b.to_vec();
                m[i] = c;
                let m = String::from_utf8(m).unwrap();
                assert!(
                    decode(&m).is_err(),
                    "改第 {i} 个字为 {} 没被发现",
                    c as char
                );
            }
        }
        // 少一个字、多一个字。
        for i in 3..b.len() {
            let mut m = b.to_vec();
            m.remove(i);
            assert!(
                decode(std::str::from_utf8(&m).unwrap()).is_err(),
                "少第 {i} 个字"
            );
            let mut m = b.to_vec();
            m.insert(i, b'7');
            assert!(
                decode(std::str::from_utf8(&m).unwrap()).is_err(),
                "多一个字在 {i}"
            );
        }
    }

    #[test]
    fn unknown_fields() {
        // 手工拼一个正文：地址 + 未知的可选字段 + 密钥。
        let mut body = Vec::new();
        push_field(&mut body, TAG_ADDR, &[KIND_V4, 192, 168, 0, 9]).unwrap();
        push_field(&mut body, 0x33, b"future").unwrap();
        push_field(&mut body, TAG_KEY, b"k").unwrap();
        let mut raw = body.clone();
        raw.extend_from_slice(&checksum(&body));
        let s = format!("VV1{}", b32_encode(&raw));
        let c = decode(&s).unwrap();
        assert_eq!(c.servers, vec!["http://192.168.0.9:7843".to_string()]);
        assert_eq!(c.access_key.as_deref(), Some("k"));
        // 必须理解的未知字段：提示升级。
        push_field(&mut body, 0x90, b"x").unwrap();
        let mut raw = body.clone();
        raw.extend_from_slice(&checksum(&body));
        let s = format!("VV1{}", b32_encode(&raw));
        assert_eq!(decode(&s), Err(JoinCodeError::NewerVersion));
        // 只有不认识的地址种类：没有服务器地址。
        let mut body = Vec::new();
        push_field(&mut body, TAG_ADDR, &[0x09, 1, 2, 3]).unwrap();
        let mut raw = body.clone();
        raw.extend_from_slice(&checksum(&body));
        assert_eq!(
            decode(&format!("VV1{}", b32_encode(&raw))),
            Err(JoinCodeError::NoServer)
        );
    }

    #[test]
    fn address_forms() {
        assert_eq!(
            canonical_server("1.2.3.4").as_deref(),
            Some("http://1.2.3.4:7843")
        );
        assert_eq!(
            canonical_server("http://[2001:DB8::1]/").as_deref(),
            Some("http://[2001:db8::1]:7843")
        );
        assert_eq!(
            canonical_server("Home.Example.com:80").as_deref(),
            Some("http://home.example.com:80")
        );
        assert_eq!(canonical_server("https://a.example"), None);
        assert_eq!(canonical_server("2001:db8::1"), None);
        assert_eq!(canonical_server("a b"), None);
        assert_eq!(canonical_server("1.2.3.4:0"), None);
        assert_eq!(canonical_server("http://a/x"), None);
        let bad = JoinCode {
            servers: vec!["https://x".into()],
            ..Default::default()
        };
        assert_eq!(encode(&bad), Err(JoinCodeError::BadAddress));
        assert_eq!(encode(&JoinCode::default()), Err(JoinCodeError::NoServer));
        let many = JoinCode {
            servers: (1..=9).map(|i| format!("10.0.0.{i}")).collect(),
            ..Default::default()
        };
        assert_eq!(encode(&many), Err(JoinCodeError::TooMuch));
        // 重复的地址只留一个。
        let dup = JoinCode {
            servers: vec!["10.0.0.1".into(), "http://10.0.0.1:7843".into()],
            ..Default::default()
        };
        assert_eq!(decode(&encode(&dup).unwrap()).unwrap().servers.len(), 1);
    }

    #[test]
    fn names_are_cleaned() {
        let c = JoinCode {
            servers: vec!["10.0.0.1".into()],
            access_key: None,
            name: Some("  一个\n非常非常非常非常非常非常非常非常非常非常长的名字  ".into()),
        };
        let n = decode(&encode(&c).unwrap()).unwrap().name.unwrap();
        assert!(n.chars().count() <= MAX_NAME_CHARS);
        assert!(!n.contains('\n') && n.starts_with("一个"));
    }

    /// 模糊测试：随机字节、随机字符、对合法连接码的随机改动，都不能 panic。
    #[test]
    fn fuzz_never_panics() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let valid = encode(&sample()).unwrap();
        let pool: Vec<char> = "VVvv1230456789ABCDEFGHJKMNPQRSTWXYZIOLU \n\t\u{3000}“”「」：。中文😀\u{FF36}\u{FEFF}-_/:[]"
            .chars()
            .collect();
        for round in 0..20_000 {
            let s: String = match round % 4 {
                0 => {
                    let n = rng.below(200);
                    (0..n).map(|_| pool[rng.below(pool.len())]).collect()
                }
                1 => {
                    let n = rng.below(120);
                    format!(
                        "VV1{}",
                        (0..n)
                            .map(|_| ALPHABET[rng.below(32)] as char)
                            .collect::<String>()
                    )
                }
                2 => {
                    let mut b: Vec<char> = valid.chars().collect();
                    for _ in 0..1 + rng.below(4) {
                        let i = rng.below(b.len());
                        match rng.below(3) {
                            0 => b[i] = pool[rng.below(pool.len())],
                            1 => {
                                b.remove(i);
                            }
                            _ => b.insert(i, pool[rng.below(pool.len())]),
                        }
                    }
                    b.into_iter().collect()
                }
                _ => {
                    let n = rng.below(64);
                    let bytes: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                    // 随机正文配上正确的校验：解析逻辑本身也不能 panic。
                    let mut raw = bytes.clone();
                    raw.extend_from_slice(&checksum(&bytes));
                    format!("VV1{}", b32_encode(&raw))
                }
            };
            let _ = decode(&s);
            let _ = looks_like(&s);
            let _ = redact(&s);
        }
    }

    #[test]
    fn redaction() {
        let s = encode(&sample()).unwrap();
        let line = format!("用户粘贴了 {s}，然后又贴了 {}。", s.to_lowercase());
        let r = redact(&line);
        assert!(!r.contains(&s[3..]), "{r}");
        assert!(!r.contains(&s.to_lowercase()[3..]), "{r}");
        assert!(r.contains("VV1…（连接码已隐藏）"), "{r}");
        assert!(r.contains("用户粘贴了 ") && r.ends_with("。"), "{r}");
        // 不像连接码的不动。
        for t in ["vv1 版本", "VV1ABC", "版本 vv1.2.0", "xVV1ABCDEFGHJKMNPQ"] {
            assert_eq!(redact(t), t);
        }
    }
}
