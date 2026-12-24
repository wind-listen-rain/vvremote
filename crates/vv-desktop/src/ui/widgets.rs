//! 小部件：卡片、开关、主按钮、提示条、状态点。

use eframe::egui::{
    self, Button, Color32, CornerRadius, Margin, Response, RichText, Sense, Stroke, Ui, Vec2,
};

use super::theme::{Palette, heavy, palette};

/// 白底圆角卡片，占满宽度。
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = palette(ui);
    egui::Frame::NONE
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// 左右两块：先排右边（按钮、开关），左边用剩下的宽度，放不下就换行。
///
/// 不能用 `Sides` 默认的方式：它先排左边，左边占满整行时会把右边（和之后所有内容）挤到卡片外面。
/// 注意右边的闭包先执行。
fn sides() -> egui::containers::Sides {
    egui::containers::Sides::new().shrink_left().wrap()
}

/// 卡片标题行：左边标题和说明，右边放 `right` 的内容。
pub fn card_header(ui: &mut Ui, title: &str, subtitle: Option<&str>, right: impl FnOnce(&mut Ui)) {
    let p = palette(ui);
    sides().show(
        ui,
        |ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new(title).font(heavy(17.0)).color(p.text));
                if let Some(s) = subtitle {
                    ui.label(RichText::new(s).small().color(p.muted));
                }
            });
        },
        right,
    );
}

/// 一行：左边内容，右边按钮（垂直居中）。
pub fn row<L, R>(ui: &mut Ui, left: impl FnOnce(&mut Ui) -> L, right: impl FnOnce(&mut Ui) -> R) {
    sides().show(ui, left, right);
}

/// iOS 风格的开关。
pub fn toggle(ui: &mut Ui, on: bool, enabled: bool) -> Response {
    let p = palette(ui);
    let size = Vec2::new(46.0, 26.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if !enabled {
        resp = resp.on_hover_text("请稍候");
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, on);
    if ui.is_rect_visible(rect) {
        let off_bg = if ui.visuals().dark_mode {
            Color32::from_rgb(0x44, 0x49, 0x52)
        } else {
            Color32::from_rgb(0xC9, 0xCE, 0xD6)
        };
        let bg = lerp_color(off_bg, p.accent, t);
        let bg = if enabled { bg } else { bg.gamma_multiply(0.55) };
        ui.painter().rect_filled(rect, CornerRadius::same(13), bg);
        let cx = egui::lerp((rect.left() + 13.0)..=(rect.right() - 13.0), t);
        ui.painter()
            .circle_filled(egui::pos2(cx, rect.center().y), 10.0, Color32::WHITE);
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, enabled, on, ""));
    resp
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// 主按钮（强调色底、白字）。
pub fn primary(ui: &mut Ui, text: &str, enabled: bool, min_width: f32) -> Response {
    let p = palette(ui);
    let fill = if enabled {
        p.accent
    } else {
        p.accent.gamma_multiply(0.45)
    };
    let b = Button::new(RichText::new(text).color(p.accent_text).size(15.0))
        .fill(fill)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(min_width, 36.0));
    add_maybe_wide(ui, min_width, |ui| ui.add_enabled(enabled, b))
}

/// 占满整行的按钮：文字居中。
fn add_maybe_wide(ui: &mut Ui, min_width: f32, add: impl FnOnce(&mut Ui) -> Response) -> Response {
    if min_width > 0.0 && min_width >= ui.available_width() - 1.0 {
        ui.with_layout(
            egui::Layout::top_down(egui::Align::Center).with_cross_justify(true),
            add,
        )
        .inner
    } else {
        add(ui)
    }
}

/// 次要按钮（描边）。
pub fn secondary(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.add(
        Button::new(RichText::new(text).color(p.text))
            .fill(p.card)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(0.0, 32.0)),
    )
}

/// 危险操作按钮（红字描边）。
pub fn danger(ui: &mut Ui, text: &str, min_width: f32) -> Response {
    let p = palette(ui);
    let b = Button::new(RichText::new(text).color(p.danger))
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.danger.gamma_multiply(0.6)))
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(min_width, 32.0));
    add_maybe_wide(ui, min_width, |ui| ui.add(b))
}

/// 文字链接样式的按钮。
pub fn link(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.add(Button::new(RichText::new(text).color(p.accent)).frame(false))
}

/// 小号文字按钮（例如“复制”）。
pub fn small_action(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.add(
        Button::new(RichText::new(text).small().color(p.accent))
            .fill(p.accent_soft)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(0.0, 26.0)),
    )
}

/// 提示条。
#[derive(Clone, Copy)]
pub enum Tone {
    Warn,
    Danger,
    /// 一般的说明（不是问题），用主题色。
    Info,
}

pub fn banner(ui: &mut Ui, tone: Tone, add: impl FnOnce(&mut Ui)) {
    let p = palette(ui);
    let (bg, fg) = tone_colors(p, tone);
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.visuals_mut().override_text_color = Some(fg);
            add(ui);
        });
}

pub fn tone_colors(p: &Palette, tone: Tone) -> (Color32, Color32) {
    match tone {
        Tone::Warn => (p.warn_soft, p.warn),
        Tone::Danger => (p.danger_soft, p.danger),
        Tone::Info => (p.accent_soft, p.accent),
    }
}

/// 灰色小字。
pub fn muted(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.label(RichText::new(text).small().color(p.muted))
}

/// 一段可换行的灰色说明。
pub fn note(ui: &mut Ui, text: &str) {
    let p = palette(ui);
    ui.add(egui::Label::new(RichText::new(text).small().color(p.muted)).wrap());
}

/// 输入框外观：圆角、较高。
pub fn field(ui: &mut Ui, text: &mut String, hint: &str, width: f32, password: bool) -> Response {
    ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(hint)
            .password(password)
            .desired_width(width)
            .margin(Margin::symmetric(10, 8)),
    )
}
