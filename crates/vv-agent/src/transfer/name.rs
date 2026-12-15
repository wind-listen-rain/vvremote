//! 对方给的文件名一律当作不可信：只取文件名本身，清理成在 Windows、macOS、Linux 上都安全的名字；
//! 保存时不覆盖已有文件（同名时加序号）。

use std::io;
use std::path::{Path, PathBuf};

/// 清理后的文件名最多多少字节（UTF-8）。留出余量给“ (123)”序号和临时文件的后缀
/// （macOS 和多数 Linux 文件系统的上限是 255 字节，Windows 是 255 个 UTF-16 单位）。
pub const MAX_NAME_BYTES: usize = 180;

/// 名字清理后什么都不剩时用的名字。
pub const FALLBACK_NAME: &str = "未命名文件";

/// Windows 的保留设备名（不分大小写；带扩展名也不行，例如 `CON.txt`）。
const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM0", "COM1", "COM2", "COM3", "COM4",
    "COM5", "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²", "COM³", "LPT0", "LPT1", "LPT2", "LPT3",
    "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// 会改变文字显示方向或看不见的格式字符：例如在“图片”和“gpj.exe”之间插一个 U+202E，
/// 文件名会显示成“图片exe.jpg”骗人点开。一律去掉。
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// 把对方给的名字清理成安全的文件名：
///
/// - 只取最后一个 `/` 或 `\` 之后的部分（去掉任何路径成分，包括 `..`、盘符）；
/// - 去掉控制字符和改变文字方向的不可见字符；把 Windows 不允许的 `<>:"|?*` 换成 `_`；
/// - 去掉开头的空格、结尾的空格和点（Windows 会悄悄去掉它们）；开头的点换成 `_`（不生成隐藏文件，也不会是 `.`、`..`）；
/// - Windows 保留名（`CON`、`NUL`、`COM1`……，带扩展名也算）前面加 `_`；
/// - 太长时截短（尽量保留扩展名）；什么都不剩时用 [`FALLBACK_NAME`]。
pub fn sanitize_file_name(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = last
        .chars()
        .filter(|c| !c.is_control() && !is_invisible_format(*c))
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c => c,
        })
        .collect();
    // 结尾的空格和点、开头的空格。
    let trimmed = s.trim_end_matches([' ', '.']).trim_start_matches(' ');
    s = trimmed.to_string();
    // 开头的点。
    let dots = s.len() - s.trim_start_matches('.').len();
    if dots > 0 {
        s = format!("{}{}", "_".repeat(dots), &s[dots..]);
    }
    if s.is_empty() {
        return FALLBACK_NAME.to_string();
    }
    let stem = s.split('.').next().unwrap_or("").trim_end_matches(' ');
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        s = format!("_{s}");
    }
    truncate_name(&s, MAX_NAME_BYTES)
}

/// 截到不超过 `max` 字节（只在字符边界上截），尽量保留不太长的扩展名。
fn truncate_name(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let (stem, ext) = split_ext(s);
    let ext = if ext.len() <= 24 { ext } else { "" };
    let room = max - ext.len();
    let mut end = room.min(stem.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    let out = format!("{}{ext}", stem[..end].trim_end_matches([' ', '.']));
    if out.is_empty() || out == ext {
        FALLBACK_NAME.to_string()
    } else {
        out
    }
}

/// 拆成（主名, 扩展名含点）。没有扩展名、或点在开头时扩展名为空。
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// 第 `n` 个候选名：0 是原名，之后是 `名字 (1).扩展名`、`名字 (2).扩展名`……
pub fn numbered(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    format!("{stem} ({n}){ext}")
}

/// 最多试多少个序号。
const MAX_NUMBER: u32 = 9999;

/// 把临时文件 `tmp` 改成 `dir` 下的 `name`；同名文件已存在时依次试 `name (1)`、`name (2)`……，
/// **绝不覆盖**已有文件。返回最终的路径。
///
/// 先用硬链接（目标已存在时系统会拒绝，没有“先检查再改名”之间被别人抢先的问题），成功后删掉临时文件；
/// 文件系统不支持硬链接（例如 U 盘常见的 exFAT、FAT32）时退回“检查不存在再改名”。
pub fn finalize(tmp: &Path, dir: &Path, name: &str) -> io::Result<PathBuf> {
    for n in 0..=MAX_NUMBER {
        let cand = dir.join(numbered(name, n));
        // 名字被截过之后也不能逃出接收文件夹（numbered 只加“ (n)”，不会引入路径分隔符）。
        debug_assert_eq!(cand.parent(), Some(dir));
        match std::fs::hard_link(tmp, &cand) {
            Ok(()) => {
                let _ = std::fs::remove_file(tmp);
                return Ok(cand);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                if std::fs::symlink_metadata(&cand).is_ok() {
                    continue;
                }
                std::fs::rename(tmp, &cand)?;
                return Ok(cand);
            }
        }
    }
    Err(io::Error::other("同名文件太多"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_paths_and_traversal() {
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("..\\..\\Windows\\win.ini"), "win.ini");
        assert_eq!(sanitize_file_name("C:\\a\\b.txt"), "b.txt");
        assert_eq!(sanitize_file_name("C:b.txt"), "C_b.txt");
        assert_eq!(sanitize_file_name("/abs/path/x"), "x");
        assert_eq!(sanitize_file_name(".."), FALLBACK_NAME);
        assert_eq!(sanitize_file_name("."), FALLBACK_NAME);
        assert_eq!(sanitize_file_name("dir/"), FALLBACK_NAME);
        assert_eq!(sanitize_file_name(""), FALLBACK_NAME);
        assert_eq!(sanitize_file_name("   "), FALLBACK_NAME);
        assert_eq!(sanitize_file_name("\\\\server\\share\\f.doc"), "f.doc");
    }

    #[test]
    fn illegal_and_invisible_characters() {
        assert_eq!(
            sanitize_file_name("a<b>c:d\"e|f?g*h.txt"),
            "a_b_c_d_e_f_g_h.txt"
        );
        assert_eq!(sanitize_file_name("a\nb\r\tc\u{0}.txt"), "abc.txt");
        assert_eq!(sanitize_file_name("x\u{7f}y"), "xy");
        // 方向控制字符：显示成 “图片exe.jpg”，实际是 .exe。
        assert_eq!(sanitize_file_name("图片\u{202E}gpj.exe"), "图片gpj.exe");
        assert_eq!(sanitize_file_name("a\u{200B}b\u{FEFF}c"), "abc");
        assert_eq!(
            sanitize_file_name("正常的 中文 名字.docx"),
            "正常的 中文 名字.docx"
        );
    }

    #[test]
    fn leading_and_trailing_dots_and_spaces() {
        assert_eq!(sanitize_file_name(".bashrc"), "_bashrc");
        assert_eq!(sanitize_file_name("...hidden.txt"), "___hidden.txt");
        assert_eq!(sanitize_file_name("name.txt."), "name.txt");
        assert_eq!(sanitize_file_name("name.txt . . "), "name.txt");
        assert_eq!(sanitize_file_name("  lead.txt"), "lead.txt");
        assert_eq!(sanitize_file_name(". .x"), "_ .x");
    }

    #[test]
    fn windows_reserved_names() {
        for n in [
            "CON",
            "con",
            "Nul",
            "aux.txt",
            "COM1.tar.gz",
            "lpt9",
            "CON .txt",
            "conin$",
        ] {
            let s = sanitize_file_name(n);
            assert!(s.starts_with('_'), "{n} → {s}");
        }
        assert_eq!(sanitize_file_name("CON"), "_CON");
        assert_eq!(sanitize_file_name("nul.txt"), "_nul.txt");
        // 只是以保留名开头的普通名字不动。
        assert_eq!(sanitize_file_name("CONTRACT.pdf"), "CONTRACT.pdf");
        assert_eq!(sanitize_file_name("com10.txt"), "com10.txt");
        assert_eq!(sanitize_file_name("console.log"), "console.log");
    }

    #[test]
    fn long_names_are_truncated_keeping_extension() {
        let s = sanitize_file_name(&format!("{}.mp4", "很".repeat(200)));
        assert!(s.len() <= MAX_NAME_BYTES, "{}", s.len());
        assert!(s.ends_with(".mp4"));
        assert!(s.starts_with("很很"));
        let s = sanitize_file_name(&"a".repeat(1000));
        assert_eq!(s.len(), MAX_NAME_BYTES);
        // 扩展名本身太长时不保留。
        let s = sanitize_file_name(&format!("x.{}", "e".repeat(400)));
        assert!(s.len() <= MAX_NAME_BYTES);
        // 截短后结尾是点或空格的也去掉。
        let s = truncate_name(&format!("{}. .txt", "b".repeat(20)), 24);
        assert_eq!(s, format!("{}.txt", "b".repeat(20)));
    }

    #[test]
    fn numbering() {
        assert_eq!(numbered("a.txt", 0), "a.txt");
        assert_eq!(numbered("a.txt", 1), "a (1).txt");
        assert_eq!(numbered("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered("README", 3), "README (3)");
        assert_eq!(numbered("_bashrc", 1), "_bashrc (1)");
    }

    #[test]
    fn finalize_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("vv-name-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"old").unwrap();
        std::fs::write(dir.join("a (1).txt"), b"old1").unwrap();
        let tmp = dir.join("tmp.vvpart");
        std::fs::write(&tmp, b"new").unwrap();
        let p = finalize(&tmp, &dir, "a.txt").unwrap();
        assert_eq!(p, dir.join("a (2).txt"));
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"old");
        assert_eq!(std::fs::read(dir.join("a (1).txt")).unwrap(), b"old1");
        assert_eq!(std::fs::read(&p).unwrap(), b"new");
        assert!(!tmp.exists());
        // 目标是一个文件夹也不会被动到。
        std::fs::create_dir(dir.join("b.txt")).unwrap();
        std::fs::write(&tmp, b"x").unwrap();
        assert_eq!(
            finalize(&tmp, &dir, "b.txt").unwrap(),
            dir.join("b (1).txt")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
