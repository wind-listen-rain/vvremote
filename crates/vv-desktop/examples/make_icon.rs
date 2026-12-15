//! 生成程序图标（只在改图标设计时运行，产物提交进仓库）：
//!
//! ```sh
//! cargo run -p vv-desktop --example make_icon
//! iconutil -c icns crates/vv-desktop/assets/icon/AppIcon.iconset \
//!     -o crates/vv-desktop/assets/icon/AppIcon.icns
//! ```
//!
//! 设计：蓝色渐变的圆角方块上两个白色的“v”。左边的实心，代表本机；右边的半透明，
//! 代表远处的那台电脑。
//!
//! 产物（都在 `crates/vv-desktop/assets/icon/`）：
//! - `vvremote.ico`：Windows 程序和安装程序用（16 到 256 像素）；
//! - `AppIcon.iconset/`：macOS 用，按苹果的规范四周留白，再用 `iconutil` 合成 `AppIcon.icns`；
//! - `window.png`：运行时的窗口图标（256 像素）。
//!
//! 安卓应用的图标也由这里生成（产物在 `android/app/src/main/res/`）：
//! - `mipmap-*/ic_launcher.png`：Android 8 以前用的整张图标（48 到 192 像素）；
//! - `drawable-v26/vv_icon_background.xml`、`drawable-v26/vv_icon_foreground.xml`、
//!   `mipmap-anydpi-v26/ic_launcher.xml`：Android 8 起的自适应图标，背景（渐变）和前景（两个“v”）分层，
//!   都是矢量图；前景同时当作 Android 13 的单色主题图标；
//! - `android/vvlink/src/main/res/drawable/vv_ic_notification.xml`：通知栏小图标（白色，矢量）。
//!
//! 文件名用 `ic_launcher` 是有意的：这样会盖掉上游 Moonlight 同名的图标资源。

use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

/// 图标主体的画法。
#[derive(Clone, Copy)]
struct Style {
    /// 主体方块占整张画布的比例（macOS 规范是 824/1024，Windows 几乎铺满）。
    body: f32,
    /// 圆角半径占主体边长的比例。
    radius: f32,
    /// “v”的线宽占主体边长的比例（小尺寸要画粗一点才看得清）。
    stroke: f32,
}

const TOP: [f32; 3] = [0x40 as f32, 0x8E as f32, 0xFF as f32];
const BOTTOM: [f32; 3] = [0x17 as f32, 0x52 as f32, 0xD9 as f32];

/// 点到线段的距离。
fn seg_dist(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (vx, vy) = (b.0 - a.0, b.1 - a.1);
    let (wx, wy) = (px - a.0, py - a.1);
    let t = ((wx * vx + wy * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
    let (dx, dy) = (wx - t * vx, wy - t * vy);
    (dx * dx + dy * dy).sqrt()
}

/// 画一张 n×n 的图，返回 RGBA（不预乘）。
fn render(n: usize, st: Style) -> Vec<u8> {
    let mut out = vec![0u8; n * n * 4];
    let size = n as f32;
    let body = st.body * size;
    let origin = (size - body) / 2.0;
    let radius = st.radius * body;
    let half = body / 2.0;
    let centre = size / 2.0;
    // “v”的三个顶点（主体坐标 0..1）。
    let chevron = |cx: f32| {
        let p = |u: f32, v: f32| (origin + u * body, origin + v * body);
        [p(cx - 0.11, 0.385), p(cx, 0.645), p(cx + 0.11, 0.385)]
    };
    let left = chevron(0.33);
    let right = chevron(0.67);
    let hw = st.stroke * body / 2.0;
    // 距离换算成覆盖率（1 像素宽的抗锯齿边）。
    let cover = |d: f32| (0.5 - d).clamp(0.0, 1.0);
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // 圆角矩形的有符号距离。
            let qx = (fx - centre).abs() - (half - radius);
            let qy = (fy - centre).abs() - (half - radius);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let d = outside + qx.max(qy).min(0.0) - radius;
            let alpha = cover(d);
            if alpha <= 0.0 {
                continue;
            }
            let t = ((fy - origin) / body).clamp(0.0, 1.0);
            let mut rgb = [0f32; 3];
            for i in 0..3 {
                rgb[i] = TOP[i] + (BOTTOM[i] - TOP[i]) * t;
            }
            let stroke = |c: &[(f32, f32); 3]| {
                let d = seg_dist(fx, fy, c[0], c[1]).min(seg_dist(fx, fy, c[1], c[2]));
                cover(d - hw)
            };
            let white = stroke(&left).max(stroke(&right) * 0.58);
            for v in &mut rgb {
                *v += (255.0 - *v) * white;
            }
            let i = (y * n + x) * 4;
            out[i] = rgb[0].round() as u8;
            out[i + 1] = rgb[1].round() as u8;
            out[i + 2] = rgb[2].round() as u8;
            out[i + 3] = (alpha * 255.0).round() as u8;
        }
    }
    out
}

fn windows_style(n: usize) -> Style {
    Style {
        body: if n <= 32 { 1.0 } else { 0.94 },
        radius: 0.225,
        stroke: if n <= 24 {
            0.115
        } else if n <= 48 {
            0.095
        } else {
            0.08
        },
    }
}

fn mac_style(n: usize) -> Style {
    Style {
        body: 824.0 / 1024.0,
        radius: 0.2237,
        stroke: if n <= 32 { 0.11 } else { 0.08 },
    }
}

/// 安卓旧式（整张）启动图标：48dp 画布里主体约 44dp。
fn android_style(n: usize) -> Style {
    Style {
        body: 44.0 / 48.0,
        radius: 0.2237,
        stroke: if n <= 48 { 0.095 } else { 0.08 },
    }
}

/// 两个“v”的三个顶点（主体坐标 0..1），与 `render` 里的一致。
fn chevron_points(cx: f32) -> [(f32, f32); 3] {
    [(cx - 0.11, 0.385), (cx, 0.645), (cx + 0.11, 0.385)]
}

/// 把“v”写成矢量图的路径：主体映射到 `origin..origin+size`（dp）。
fn vector_path(cx: f32, origin: f32, size: f32) -> String {
    let p = chevron_points(cx);
    let f = |(u, v): (f32, f32)| format!("{:.2},{:.2}", origin + u * size, origin + v * size);
    format!("M{} L{} L{}", f(p[0]), f(p[1]), f(p[2]))
}

/// 安卓矢量图里的两个“v”（右边的半透明）。
fn vector_chevrons(origin: f32, size: f32, stroke: f32, color: &str, right_alpha: f32) -> String {
    let mut s = String::new();
    for (cx, alpha) in [(0.33f32, 1.0f32), (0.67, right_alpha)] {
        s.push_str(&format!(
            "    <path\n        android:pathData=\"{}\"\n        android:strokeColor=\"{color}\"\n        android:strokeAlpha=\"{alpha:.2}\"\n        android:strokeWidth=\"{stroke:.2}\"\n        android:strokeLineCap=\"round\"\n        android:strokeLineJoin=\"round\" />\n",
            vector_path(cx, origin, size)
        ));
    }
    s
}

fn hex(c: [f32; 3]) -> String {
    format!("#FF{:02X}{:02X}{:02X}", c[0] as u8, c[1] as u8, c[2] as u8)
}

/// 安卓的图标资源。`res` 是 `android/app/src/main/res`，`link_res` 是 `android/vvlink/src/main/res`。
fn write_android(res: &Path, link_res: &Path) {
    const HEADER: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!-- 由 crates/vv-desktop/examples/make_icon.rs 生成，不要手改。 -->\n";
    for (dir, n) in [
        ("mipmap-mdpi", 48),
        ("mipmap-hdpi", 72),
        ("mipmap-xhdpi", 96),
        ("mipmap-xxhdpi", 144),
        ("mipmap-xxxhdpi", 192),
    ] {
        let d = res.join(dir);
        fs::create_dir_all(&d).expect("建目录");
        fs::write(
            d.join("ic_launcher.png"),
            png_bytes(n, &render(n, android_style(n))),
        )
        .expect("写 ic_launcher.png");
    }
    // 自适应图标：108dp 画布，系统按形状裁出中间约 72dp，所以主体对应中间的 72dp。
    let v26 = res.join("drawable-v26");
    fs::create_dir_all(&v26).expect("建目录");
    fs::write(
        v26.join("vv_icon_background.xml"),
        format!(
            "{HEADER}<vector xmlns:android=\"http://schemas.android.com/apk/res/android\"\n    xmlns:aapt=\"http://schemas.android.com/aapt\"\n    android:width=\"108dp\"\n    android:height=\"108dp\"\n    android:viewportWidth=\"108\"\n    android:viewportHeight=\"108\">\n    <path android:pathData=\"M0,0h108v108h-108z\">\n        <aapt:attr name=\"android:fillColor\">\n            <gradient\n                android:type=\"linear\"\n                android:startX=\"54\"\n                android:startY=\"18\"\n                android:endX=\"54\"\n                android:endY=\"90\"\n                android:startColor=\"{}\"\n                android:endColor=\"{}\" />\n        </aapt:attr>\n    </path>\n</vector>\n",
            hex(TOP),
            hex(BOTTOM)
        ),
    )
    .expect("写背景");
    fs::write(
        v26.join("vv_icon_foreground.xml"),
        format!(
            "{HEADER}<vector xmlns:android=\"http://schemas.android.com/apk/res/android\"\n    android:width=\"108dp\"\n    android:height=\"108dp\"\n    android:viewportWidth=\"108\"\n    android:viewportHeight=\"108\">\n{}</vector>\n",
            vector_chevrons(18.0, 72.0, 0.08 * 72.0, "#FFFFFFFF", 0.58)
        ),
    )
    .expect("写前景");
    let any = res.join("mipmap-anydpi-v26");
    fs::create_dir_all(&any).expect("建目录");
    fs::write(
        any.join("ic_launcher.xml"),
        format!(
            "{HEADER}<adaptive-icon xmlns:android=\"http://schemas.android.com/apk/res/android\">\n    <background android:drawable=\"@drawable/vv_icon_background\" />\n    <foreground android:drawable=\"@drawable/vv_icon_foreground\" />\n    <monochrome android:drawable=\"@drawable/vv_icon_foreground\" />\n</adaptive-icon>\n"
        ),
    )
    .expect("写自适应图标");
    // 通知栏小图标：24dp，只用白色（系统按透明度着色），线条加粗一点。
    let dr = link_res.join("drawable");
    fs::create_dir_all(&dr).expect("建目录");
    fs::write(
        dr.join("vv_ic_notification.xml"),
        format!(
            "{HEADER}<vector xmlns:android=\"http://schemas.android.com/apk/res/android\"\n    android:width=\"24dp\"\n    android:height=\"24dp\"\n    android:viewportWidth=\"24\"\n    android:viewportHeight=\"24\">\n{}</vector>\n",
            vector_chevrons(-3.0, 30.0, 2.6, "#FFFFFFFF", 0.6)
        ),
    )
    .expect("写通知图标");
}

fn png_bytes(n: usize, rgba: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(BufWriter::new(&mut buf), n as u32, n as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().expect("png 头");
        w.write_image_data(rgba).expect("png 数据");
    }
    buf
}

/// ICO 里的一张图：256 像素用 PNG，其余用 32 位位图（老工具只认这种）。
fn ico_image(n: usize, rgba: &[u8]) -> Vec<u8> {
    if n >= 256 {
        return png_bytes(n, rgba);
    }
    let mut v = Vec::new();
    let mask_row = n.div_ceil(32) * 4;
    v.extend_from_slice(&40u32.to_le_bytes());
    v.extend_from_slice(&(n as i32).to_le_bytes());
    v.extend_from_slice(&(2 * n as i32).to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&32u16.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&((n * n * 4 + mask_row * n) as u32).to_le_bytes());
    v.extend_from_slice(&[0u8; 16]);
    for y in (0..n).rev() {
        for x in 0..n {
            let i = (y * n + x) * 4;
            v.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
        }
    }
    v.resize(v.len() + mask_row * n, 0);
    v
}

fn write_ico(path: &Path, sizes: &[usize]) {
    let images: Vec<(usize, Vec<u8>)> = sizes
        .iter()
        .map(|&n| (n, ico_image(n, &render(n, windows_style(n)))))
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len();
    for (n, data) in &images {
        let dim = if *n >= 256 { 0u8 } else { *n as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += data.len();
    }
    for (_, data) in &images {
        out.extend_from_slice(data);
    }
    fs::write(path, out).expect("写 ico");
}

fn main() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/icon");
    let iconset = dir.join("AppIcon.iconset");
    fs::create_dir_all(&iconset).expect("建目录");

    write_ico(&dir.join("vvremote.ico"), &[16, 24, 32, 48, 64, 128, 256]);
    fs::write(
        dir.join("window.png"),
        png_bytes(256, &render(256, windows_style(256))),
    )
    .expect("写 window.png");

    // macOS 的 iconset：名字和尺寸是 iconutil 规定的。
    for (name, n) in [
        ("icon_16x16.png", 16),
        ("icon_16x16@2x.png", 32),
        ("icon_32x32.png", 32),
        ("icon_32x32@2x.png", 64),
        ("icon_128x128.png", 128),
        ("icon_128x128@2x.png", 256),
        ("icon_256x256.png", 256),
        ("icon_256x256@2x.png", 512),
        ("icon_512x512.png", 512),
        ("icon_512x512@2x.png", 1024),
    ] {
        fs::write(iconset.join(name), png_bytes(n, &render(n, mac_style(n)))).expect("写 iconset");
    }
    println!("已生成 {}", dir.display());

    let android = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../android");
    write_android(
        &android.join("app/src/main/res"),
        &android.join("vvlink/src/main/res"),
    );
    println!("已生成 {}", android.display());
}
