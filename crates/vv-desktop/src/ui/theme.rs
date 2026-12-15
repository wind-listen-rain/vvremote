//! 颜色、字号、间距和中文字体。浅色与深色都定义一遍，跟随系统切换。

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontFamily, FontId, Stroke, TextStyle, Theme, Visuals,
};

/// 粗体字族的名字（标题、设备码用）。
pub const HEAVY: &str = "heavy";

/// 一套配色。
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub card: Color32,
    pub border: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_text: Color32,
    pub accent_soft: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,
    pub warn: Color32,
    pub warn_soft: Color32,
    pub ok: Color32,
    pub field: Color32,
    /// 输入框、复选框的边框（比卡片边框深一些）。
    pub field_border: Color32,
}

pub const LIGHT: Palette = Palette {
    bg: Color32::from_rgb(0xF2, 0xF4, 0xF7),
    card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    border: Color32::from_rgb(0xDD, 0xE2, 0xE9),
    text: Color32::from_rgb(0x1F, 0x23, 0x29),
    muted: Color32::from_rgb(0x64, 0x6A, 0x73),
    accent: Color32::from_rgb(0x1E, 0x66, 0xE6),
    accent_text: Color32::WHITE,
    accent_soft: Color32::from_rgb(0xE8, 0xF0, 0xFE),
    danger: Color32::from_rgb(0xD0, 0x36, 0x36),
    danger_soft: Color32::from_rgb(0xFD, 0xEC, 0xEC),
    warn: Color32::from_rgb(0x9A, 0x5B, 0x00),
    warn_soft: Color32::from_rgb(0xFF, 0xF4, 0xE0),
    ok: Color32::from_rgb(0x1A, 0x8F, 0x52),
    field: Color32::from_rgb(0xF6, 0xF7, 0xF9),
    field_border: Color32::from_rgb(0xC5, 0xCB, 0xD4),
};

pub const DARK: Palette = Palette {
    bg: Color32::from_rgb(0x14, 0x16, 0x1A),
    card: Color32::from_rgb(0x1F, 0x22, 0x28),
    border: Color32::from_rgb(0x3A, 0x40, 0x4A),
    text: Color32::from_rgb(0xE8, 0xEA, 0xED),
    muted: Color32::from_rgb(0xA0, 0xA6, 0xAF),
    accent: Color32::from_rgb(0x4A, 0x8B, 0xF7),
    accent_text: Color32::WHITE,
    accent_soft: Color32::from_rgb(0x1C, 0x2B, 0x45),
    danger: Color32::from_rgb(0xF2, 0x6D, 0x6D),
    danger_soft: Color32::from_rgb(0x3A, 0x20, 0x22),
    warn: Color32::from_rgb(0xF0, 0xB2, 0x4E),
    warn_soft: Color32::from_rgb(0x38, 0x2C, 0x16),
    ok: Color32::from_rgb(0x4C, 0xC7, 0x87),
    field: Color32::from_rgb(0x16, 0x18, 0x1C),
    field_border: Color32::from_rgb(0x4A, 0x51, 0x5C),
};

/// 当前界面用的配色。
pub fn palette(ui: &egui::Ui) -> &'static Palette {
    if ui.visuals().dark_mode {
        &DARK
    } else {
        &LIGHT
    }
}

/// 配置字号、间距、两套配色。
pub fn apply_style(ctx: &egui::Context) {
    for (theme, p) in [(Theme::Light, &LIGHT), (Theme::Dark, &DARK)] {
        ctx.style_mut_of(theme, |s| {
            s.text_styles = [
                (TextStyle::Small, FontId::proportional(12.5)),
                (TextStyle::Body, FontId::proportional(14.5)),
                (TextStyle::Button, FontId::proportional(14.5)),
                (TextStyle::Heading, FontId::proportional(19.0)),
                (TextStyle::Monospace, FontId::monospace(13.0)),
            ]
            .into();
            s.spacing.item_spacing = egui::vec2(8.0, 8.0);
            s.spacing.button_padding = egui::vec2(14.0, 6.0);
            s.spacing.interact_size.y = 30.0;
            s.spacing.text_edit_width = 240.0;
            s.visuals = visuals(theme, p);
        });
    }
}

fn visuals(theme: Theme, p: &Palette) -> Visuals {
    let mut v = match theme {
        Theme::Light => Visuals::light(),
        Theme::Dark => Visuals::dark(),
    };
    let r = CornerRadius::same(8);
    v.panel_fill = p.bg;
    v.window_fill = p.card;
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_corner_radius = CornerRadius::same(14);
    v.extreme_bg_color = p.field;
    v.faint_bg_color = p.field;
    v.override_text_color = Some(p.text);
    v.hyperlink_color = p.accent;
    v.selection.bg_fill = p.accent.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.text_cursor.stroke = Stroke::new(2.0, p.accent);
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = r;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.inactive.weak_bg_fill = p.field;
    v.widgets.inactive.bg_fill = p.field;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.field_border);
    v.widgets.hovered.weak_bg_fill = p.accent_soft;
    v.widgets.hovered.bg_fill = p.accent_soft;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent.gamma_multiply(0.6));
    v.widgets.active.weak_bg_fill = p.accent_soft;
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
    v
}

/// 加载系统中文字体。返回 `false` 表示一个都没找到（界面上的中文会显示成方框）。
pub fn install_fonts(ctx: &egui::Context) -> bool {
    let mut fonts = egui::FontDefinitions::default();
    let mut regular: Option<String> = None;
    let mut heavy: Option<String> = None;
    let mut extra: Vec<String> = Vec::new();
    for c in crate::platform::cjk_fonts() {
        if !c.fallback && ((c.bold && heavy.is_some()) || (!c.bold && regular.is_some())) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&c.path) else {
            continue;
        };
        let name = format!("{}#{}", c.path.display(), c.index);
        let mut data = FontData::from_owned(bytes);
        data.index = c.index;
        data.tweak.y_offset_factor = c.y_offset_factor;
        fonts.font_data.insert(name.clone(), Arc::new(data));
        tracing::info!("加载字体 {name}");
        if c.fallback {
            extra.push(name);
        } else if c.bold {
            heavy = Some(name);
        } else {
            regular = Some(name);
        }
    }
    let Some(regular) = regular else {
        tracing::warn!("没有找到系统中文字体，中文可能显示为方框");
        fonts.families.insert(
            FontFamily::Name(HEAVY.into()),
            fonts.families[&FontFamily::Proportional].clone(),
        );
        ctx.set_fonts(fonts);
        return false;
    };
    // 中文字体放在最前面：中英文用同一种字体，基线一致。
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, regular.clone());
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .push(regular.clone());
    for e in &extra {
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push(e.clone());
    }
    let mut heavy_list = vec![heavy.unwrap_or_else(|| regular.clone())];
    heavy_list.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name(HEAVY.into()), heavy_list);
    ctx.set_fonts(fonts);
    true
}

/// 粗体字。
pub fn heavy(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(HEAVY.into()))
}

/// 程序图标（窗口和任务栏上的）。图片由 `examples/make_icon.rs` 生成，和安装包里的图标是同一套。
pub fn icon() -> egui::IconData {
    let decoder = png::Decoder::new(std::io::Cursor::new(
        &include_bytes!("../../assets/icon/window.png")[..],
    ));
    let mut reader = decoder.read_info().expect("内置图标是合法的 PNG");
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    reader.next_frame(&mut rgba).expect("内置图标是 RGBA 格式");
    egui::IconData {
        rgba,
        width,
        height,
    }
}
