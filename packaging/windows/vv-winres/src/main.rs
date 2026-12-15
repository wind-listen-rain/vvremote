//! vv-winres：在 Mac 上给交叉编译出来的 Windows 程序（PE 文件）写入图标和版本信息，并能读回来核对。
//!
//! 为什么不在链接时嵌入：`x86_64-pc-windows-gnu` 目标嵌资源要靠 windres 或 llvm-rc
//! 把 .rc 编成 COFF 目标文件，这台 Mac 上都没有；`zig rc` 只能产出 .res，要让
//! cargo-zigbuild 的链接器接收 .res 没有可靠的办法。所以改成链接之后用纯 Rust 的
//! editpe 库直接改 exe 的资源节（.rsrc）。exe 剥离了符号、没有签名，追加/替换资源节是安全的。
//! 以后如果要做代码签名，必须先写资源、再签名（本工具会破坏已有签名）。
//!
//! 用法：
//!   vv-winres set  <exe> --icon <ico> --version <x.y.z> --name <产品名> --description <说明>
//!                  --copyright <版权> --original-filename <文件名>
//!   vv-winres show <exe>        打印 exe 里的图标数量与尺寸、版本信息
//!   vv-winres check <exe> --version <x.y.z> --name <产品名>
//!                              读回核对：没有图标、版本号或产品名不符时以非零退出码结束

use std::collections::BTreeMap;
use std::process::ExitCode;

use editpe::types::{FixedFileInfo, VersionU16, VersionU32};
use editpe::{Image, ResourceDirectory, VersionInfo, VersionStringTable};

/// 版本信息字符串表的键：简体中文（0x0804）+ Unicode 代码页（1200 = 0x04B0）。
const LANG_ZH_CN: u16 = 0x0804;
const CODEPAGE_UNICODE: u16 = 0x04B0;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("set") => cmd_set(&args[1..]),
        Some("show") => cmd_show(&args[1..]),
        Some("check") => cmd_check(&args[1..]),
        _ => Err("用法：vv-winres set|show|check <exe> [选项]（详见源码开头的说明）".into()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vv-winres：{e}");
            ExitCode::FAILURE
        }
    }
}

/// 解析 `<exe> --键 值 ...`。
fn parse(args: &[String]) -> Result<(String, BTreeMap<String, String>), String> {
    let exe = args.first().ok_or("缺少 exe 路径")?.clone();
    let mut opts = BTreeMap::new();
    let mut it = args[1..].iter();
    while let Some(k) = it.next() {
        let key = k.strip_prefix("--").ok_or_else(|| format!("无法识别的参数：{k}"))?;
        let v = it.next().ok_or_else(|| format!("--{key} 缺少值"))?;
        opts.insert(key.to_string(), v.clone());
    }
    Ok((exe, opts))
}

fn need<'a>(opts: &'a BTreeMap<String, String>, key: &str) -> Result<&'a str, String> {
    opts.get(key).map(String::as_str).ok_or_else(|| format!("缺少 --{key}"))
}

/// "0.1.0" → (0, 1, 0, 0)；允许 1 到 4 段数字，不允许预发布后缀。
fn parse_version(s: &str) -> Result<[u16; 4], String> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return Err(format!("版本号格式不对：{s}"));
    }
    let mut v = [0u16; 4];
    for (i, p) in parts.iter().enumerate() {
        v[i] = p.parse().map_err(|_| format!("版本号格式不对：{s}（只支持纯数字，如 0.1.0）"))?;
    }
    Ok(v)
}

fn cmd_set(args: &[String]) -> Result<(), String> {
    let (exe, opts) = parse(args)?;
    let icon_path = need(&opts, "icon")?;
    let version_text = need(&opts, "version")?;
    let v = parse_version(version_text)?;

    let mut image = Image::parse_file(&exe).map_err(|e| format!("读取 {exe} 失败：{e}"))?;
    // 保留 exe 里已有的资源（例如清单），只覆盖图标和版本信息。
    let mut res: ResourceDirectory = image.resource_directory().cloned().unwrap_or_default();

    let icon = std::fs::read(icon_path).map_err(|e| format!("读取 {icon_path} 失败：{e}"))?;
    // 先删掉旧的主图标，重复运行时不会越堆越多。
    res.remove_main_icon().map_err(|e| format!("删除旧图标失败：{e}"))?;
    res.set_main_icon(icon).map_err(|e| format!("写入图标失败：{e}"))?;

    let mut info = FixedFileInfo::default();
    // dwFileVersionMS = 主版本<<16 | 次版本，dwFileVersionLS = 修订<<16 | 构建号。
    let ver = VersionU32 {
        major: (u32::from(v[0]) << 16) | u32::from(v[1]),
        minor: (u32::from(v[2]) << 16) | u32::from(v[3]),
    };
    info.file_version = ver;
    info.product_version = ver;
    let four = format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3]);

    let mut table = VersionStringTable {
        key: format!("{LANG_ZH_CN:04x}{CODEPAGE_UNICODE:04x}"),
        ..Default::default()
    };
    let s = &mut table.strings;
    // 注意：不写 CompanyName（我们没有公司，不编造）。
    s.insert("FileDescription".into(), need(&opts, "description")?.into());
    s.insert("FileVersion".into(), four.clone());
    s.insert("InternalName".into(), need(&opts, "original-filename")?.trim_end_matches(".exe").into());
    s.insert("LegalCopyright".into(), need(&opts, "copyright")?.into());
    s.insert("OriginalFilename".into(), need(&opts, "original-filename")?.into());
    s.insert("ProductName".into(), need(&opts, "name")?.into());
    s.insert("ProductVersion".into(), version_text.into());

    let vi = VersionInfo {
        info,
        strings: vec![table],
        vars: vec![VersionU16 { major: LANG_ZH_CN, minor: CODEPAGE_UNICODE }],
    };
    res.remove_version_info().map_err(|e| format!("删除旧版本信息失败：{e}"))?;
    res.set_version_info(&vi).map_err(|e| format!("写入版本信息失败：{e}"))?;

    image.set_resource_directory(res).map_err(|e| format!("写入资源节失败：{e}"))?;
    // 先写临时文件再改名，失败时不留下半个 exe。
    let tmp = format!("{exe}.vv-winres.tmp");
    image.write_file(&tmp).map_err(|e| format!("写入 {tmp} 失败：{e}"))?;
    std::fs::rename(&tmp, &exe).map_err(|e| format!("替换 {exe} 失败：{e}"))?;
    Ok(())
}

/// 读回 exe 里的资源：(图标尺寸列表, 版本信息)。
fn read_back(exe: &str) -> Result<(Vec<String>, Option<VersionInfo>), String> {
    let image = Image::parse_file(exe).map_err(|e| format!("读取 {exe} 失败：{e}"))?;
    let Some(res) = image.resource_directory() else {
        return Ok((Vec::new(), None));
    };
    let mut sizes = Vec::new();
    // 从图标组（RT_GROUP_ICON）的目录里读出每个图标的宽高（0 表示 256）。
    if let Some(group) = res.root().get(editpe::ResourceEntryName::ID(14)).and_then(|e| e.as_table()) {
        for name in group.entries() {
            let Some(inner) = group.get(name).and_then(|e| e.as_table()) else { continue };
            for lang in inner.entries() {
                let Some(d) = inner.get(lang).and_then(|e| e.as_data()) else { continue };
                let data = d.data();
                if data.len() < 6 {
                    continue;
                }
                let count = u16::from_le_bytes([data[4], data[5]]) as usize;
                for i in 0..count {
                    let off = 6 + i * 14;
                    if data.len() < off + 14 {
                        break;
                    }
                    let w = if data[off] == 0 { 256 } else { u32::from(data[off]) };
                    let h = if data[off + 1] == 0 { 256 } else { u32::from(data[off + 1]) };
                    sizes.push(format!("{w}x{h}"));
                }
            }
        }
    }
    // 主图标的第一幅图要真的能取出来（核对图标组与图标数据的引用关系）。
    if !sizes.is_empty() {
        match res.get_main_icon() {
            Ok(Some(d)) if !d.is_empty() => {}
            _ => return Err("图标组存在，但取不出主图标的数据".into()),
        }
    }
    let vi = res.get_version_info().map_err(|e| format!("解析版本信息失败：{e}"))?;
    Ok((sizes, vi))
}

fn cmd_show(args: &[String]) -> Result<(), String> {
    let (exe, _) = parse(args)?;
    let (sizes, vi) = read_back(&exe)?;
    println!("{exe}");
    println!("  图标：{} 幅（{}）", sizes.len(), sizes.join("、"));
    match vi {
        None => println!("  版本信息：无"),
        Some(vi) => {
            let ms = vi.info.file_version.major;
            let ls = vi.info.file_version.minor;
            println!("  文件版本（数字）：{}.{}.{}.{}", ms >> 16, ms & 0xffff, ls >> 16, ls & 0xffff);
            for t in &vi.strings {
                println!("  字符串表 {}：", t.key);
                for (k, v) in &t.strings {
                    println!("    {k} = {v}");
                }
            }
        }
    }
    Ok(())
}

fn cmd_check(args: &[String]) -> Result<(), String> {
    let (exe, opts) = parse(args)?;
    let want_version = need(&opts, "version")?;
    let want_name = need(&opts, "name")?;
    let (sizes, vi) = read_back(&exe)?;
    if sizes.is_empty() {
        return Err(format!("{exe} 里没有图标"));
    }
    let vi = vi.ok_or_else(|| format!("{exe} 里没有版本信息"))?;
    let strings = vi.strings.first().ok_or("版本信息里没有字符串表")?;
    let get = |k: &str| strings.strings.get(k).map(String::as_str).unwrap_or("");
    if get("ProductVersion") != want_version {
        return Err(format!("版本号不符：exe 里是 {:?}，应为 {want_version}", get("ProductVersion")));
    }
    if get("ProductName") != want_name || get("FileDescription") != want_name {
        return Err(format!("产品名不符：exe 里是 {:?} / {:?}", get("ProductName"), get("FileDescription")));
    }
    let v = parse_version(want_version)?;
    let ms = (u32::from(v[0]) << 16) | u32::from(v[1]);
    if vi.info.file_version.major != ms {
        return Err("数字版本号不符".into());
    }
    println!("已核对 {exe}：{} 幅图标，版本 {want_version}，产品名 {want_name}", sizes.len());
    Ok(())
}
