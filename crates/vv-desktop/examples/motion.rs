//! 测试用：打开一个不停变化的窗口（移动的彩色圆、滚动的细密“文字”），让 Sunshine 编码出高码率的画面。
//!
//! 桌面基本静止时 Sunshine 只发 2～3 Mbps，测不出“线路带不动”的情况；开着这个窗口时码率会明显升高。
//! 不用纯随机噪点：噪点无法压缩，编码器在任何码率下都远远超标（实测要 2.3 Mbps 时发出约 10 Mbps，
//! 关键帧大到 Moonlight 一帧都收不全），那不是真实使用时会遇到的情况。
//!
//! ```sh
//! cargo run --release -p vv-desktop --example motion -- 30   # 30 秒后自动关闭
//! ```

use std::time::{Duration, Instant};

use eframe::egui;

struct Motion {
    until: Instant,
    t0: Instant,
    /// 细密“文字”：固定的随机小方块，整体向上滚动。
    glyphs: Vec<(f32, f32, f32, egui::Color32)>,
}

impl eframe::App for Motion {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if Instant::now() >= self.until {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        let t = self.t0.elapsed().as_secs_f32();
        let rect = ui.max_rect();
        let painter = ui.painter();
        painter.rect_filled(rect, 0.0, egui::Color32::from_gray(18));
        // 左半边：滚动的“文字”。
        let h = rect.height();
        let scroll = (t * 240.0) % h;
        for &(x, y, w, c) in &self.glyphs {
            let yy = rect.top() + (y - scroll).rem_euclid(h);
            painter.rect_filled(
                egui::Rect::from_min_size(egui::pos2(rect.left() + x, yy), egui::vec2(w, 7.0)),
                0.0,
                c,
            );
        }
        // 右半边：移动、变色的大圆。
        for i in 0..40 {
            let f = i as f32;
            let cx =
                rect.center().x + rect.width() * 0.25 * (1.0 + (t * (0.7 + f * 0.05) + f).sin());
            let cy = rect.top() + h * 0.5 * (1.0 + (t * (0.9 + f * 0.04) + f * 1.7).cos());
            let hue = ((t * 0.3 + f * 0.025) % 1.0).abs();
            let c = egui::ecolor::Hsva::new(hue, 0.8, 0.9, 1.0);
            painter.circle_filled(
                egui::pos2(cx, cy),
                30.0 + 25.0 * (f * 0.3 + t).sin().abs(),
                c,
            );
        }
        ctx.request_repaint();
    }
}

fn main() -> eframe::Result {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("vv motion")
            .with_inner_size([1600.0, 900.0])
            .with_position([0.0, 0.0]),
        ..Default::default()
    };
    eframe::run_native(
        "vv motion",
        options,
        Box::new(move |_| {
            let glyphs = (0..6000)
                .map(|_| {
                    (
                        rand::random_range(0.0..780.0f32),
                        rand::random_range(0.0..900.0f32),
                        rand::random_range(3.0..12.0f32),
                        egui::Color32::from_gray(rand::random_range(120..255u8)),
                    )
                })
                .collect();
            Ok(Box::new(Motion {
                until: Instant::now() + Duration::from_secs(secs),
                t0: Instant::now(),
                glyphs,
            }))
        }),
    )
}
