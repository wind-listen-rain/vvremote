//! 服务器相关的界面：首次设置和“设置”里的三选一（我有连接码 / 把这台电脑当服务器 / 手动填写）、
//! 内置服务器的状态、“添加设备”页（连接码文字和二维码）。
//!
//! 文字面向不懂网络的人：不出现 NAT、IPv6、端口这类词（“详细信息”里除外）。

use eframe::egui::{self, Align, Color32, ColorImage, RichText, TextureOptions, Ui, Vec2};

use super::theme::{heavy, palette};
use super::widgets::*;
use super::{VvApp, label_heavy, spinner_line};
use crate::core::builtin_server::{self, Reach};
use crate::core::settings::{self, Settings};
use crate::core::state::{CoreState, ServerPhase, ServerTest};

/// 服务器这一步选的是哪一种。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerChoice {
    JoinCode,
    ThisComputer,
    Manual,
}

/// 连接码的安全提示。
pub const JOIN_SAFETY: &str = "连接码里有这台服务器的访问密钥，只发给你信任的人。别人有了它也控制不了你的电脑：要控制某台电脑，仍然需要那台电脑屏幕上的配对码。";

/// 防火墙的提示（打开“把这台电脑当服务器”之前说明）。
pub fn firewall_note() -> &'static str {
    if cfg!(windows) {
        "第一次打开时，Windows 会弹出“是否允许 vv远程 访问网络”的提示，请把“专用网络”和“公用网络”都勾上，再点“允许”。点了“取消”的话，别的设备会连不上。"
    } else if cfg!(target_os = "macos") {
        "如果这台 Mac 打开了防火墙，第一次会询问“是否允许 vv远程 接受传入的网络连接”，请点“允许”。"
    } else {
        "如果这台电脑开着防火墙，请允许 vv远程 接受传入的网络连接。"
    }
}

/// 把这台电脑当服务器之前要知道的。
pub const THIS_COMPUTER_NOTE: &str = "适合家里有一台常开的电脑。打开后，这台电脑就是服务器：别的设备粘贴它生成的连接码（或扫二维码）就能加入。这台电脑关机、睡眠或断网时，别的设备就连不上了。";

/// 一句话描述一个连接码（解析成功时）。
fn describe_join(c: &vv_proto::joincode::JoinCode) -> String {
    let who = c
        .name
        .as_deref()
        .map(|n| format!("「{n}」"))
        .unwrap_or_else(|| "一台".into());
    format!(
        "已识别：{who}服务器，{} 个地址{}。",
        c.servers.len(),
        if c.access_key.is_some() {
            "，带访问密钥"
        } else {
            ""
        }
    )
}

/// 一句话描述现在用的服务器（设置页顶部）。
pub fn current_server_text(s: &Settings) -> String {
    if s.builtin_server.enabled {
        return "现在用的服务器：这台电脑".into();
    }
    let list = s.servers();
    match (list.len(), s.server_name.trim()) {
        (0, _) => "还没有设置服务器".into(),
        (n, name) if !name.is_empty() => format!("现在用的服务器：「{name}」（{n} 个地址）"),
        (1, _) => format!("现在用的服务器：{}", list[0]),
        (n, _) => format!("现在用的服务器：{}（共 {n} 个地址）", list[0]),
    }
}

/// 生成二维码图像（每个格子 `scale` 像素，四周留 4 格白边）。
pub fn qr_image(text: &str, scale: usize) -> Option<ColorImage> {
    use qrcodegen::{QrCode, QrCodeEcc};
    let qr = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let n = qr.size() as usize;
    let quiet = 4;
    let side = (n + quiet * 2) * scale;
    let mut px = vec![Color32::WHITE; side * side];
    for y in 0..n {
        for x in 0..n {
            if qr.get_module(x as i32, y as i32) {
                for dy in 0..scale {
                    let row = (y + quiet) * scale + dy;
                    let start = row * side + (x + quiet) * scale;
                    px[start..start + scale].fill(Color32::BLACK);
                }
            }
        }
    }
    Some(ColorImage::new([side, side], px))
}

impl VvApp {
    /// 当前选的方式（没选过时按现在的设置猜：本机当服务器 → 这台电脑；没有服务器 → 连接码；否则手动）。
    pub(super) fn server_choice(&self, s: &Settings) -> ServerChoice {
        self.server_choice.unwrap_or(if s.builtin_server.enabled {
            ServerChoice::ThisComputer
        } else if s.servers().is_empty() || !s.server_candidates.is_empty() {
            ServerChoice::JoinCode
        } else {
            ServerChoice::Manual
        })
    }

    /// 三选一的选项（一行一个，可点）。
    fn choice_row(
        &mut self,
        ui: &mut Ui,
        me: ServerChoice,
        cur: ServerChoice,
        title: &str,
        sub: &str,
    ) {
        let p = palette(ui);
        let selected = me == cur;
        let fill = if selected { p.accent_soft } else { p.card };
        let stroke = if selected { p.accent } else { p.border };
        let resp = egui::Frame::NONE
            .fill(fill)
            .stroke(egui::Stroke::new(1.0, stroke))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if selected { "●" } else { "○" }).color(if selected {
                            p.accent
                        } else {
                            p.muted
                        }),
                    );
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new(title).font(heavy(15.0)).color(p.text));
                        ui.add(egui::Label::new(RichText::new(sub).small().color(p.muted)).wrap());
                    });
                });
            })
            .response
            .interact(egui::Sense::click());
        if resp.clicked() {
            self.server_choice = Some(me);
        }
        ui.add_space(6.0);
    }

    /// 服务器这一步（首次设置和“设置”共用）。`in_setup` 时“把这台电脑当服务器”等到点“开始使用”才打开；
    /// 在“设置”里则立刻生效。
    pub(super) fn server_section(
        &mut self,
        ui: &mut Ui,
        st: &CoreState,
        draft: &mut Settings,
        in_setup: bool,
    ) {
        let cur = self.server_choice(draft);
        if !in_setup {
            note(ui, &current_server_text(&st.settings));
            ui.add_space(6.0);
        }
        self.choice_row(
            ui,
            ServerChoice::JoinCode,
            cur,
            "我有连接码",
            "别人（或你自己的另一台电脑）已经有服务器，给了你一串以 VV1 开头的连接码。",
        );
        self.choice_row(
            ui,
            ServerChoice::ThisComputer,
            cur,
            "把这台电脑当服务器",
            "适合家里有一台常开的电脑，别的设备用它生成的连接码加入。",
        );
        self.choice_row(
            ui,
            ServerChoice::Manual,
            cur,
            "手动填写",
            "自己在云主机上部署了 vv-server 的人用：填地址和访问密钥。",
        );
        ui.add_space(2.0);
        match cur {
            ServerChoice::JoinCode => self.join_code_input(ui, st, draft, in_setup),
            ServerChoice::ThisComputer => self.this_computer(ui, st, draft, in_setup),
            ServerChoice::Manual => {
                if st.settings.builtin_server.enabled && !in_setup {
                    note(
                        ui,
                        "这台电脑现在正当服务器。要改用别的服务器，先在上面关掉“把这台电脑当服务器”。",
                    );
                } else {
                    self.server_fields(ui, st, draft);
                }
            }
        }
    }

    /// “我有连接码”：粘贴框和识别结果；在“设置”里有“使用这个连接码”按钮（立刻生效）。
    fn join_code_input(
        &mut self,
        ui: &mut Ui,
        st: &CoreState,
        draft: &mut Settings,
        in_setup: bool,
    ) {
        let p = palette(ui);
        muted(ui, "粘贴连接码（也可以连同前后的文字一起粘贴）");
        let w = ui.available_width();
        ui.add(
            egui::TextEdit::multiline(&mut self.join_input)
                .hint_text("VV1……")
                .desired_rows(3)
                .desired_width(w)
                .font(egui::TextStyle::Monospace)
                .margin(egui::Margin::symmetric(10, 8)),
        );
        let parsed = (!self.join_input.trim().is_empty())
            .then(|| vv_proto::joincode::decode(&self.join_input));
        match &parsed {
            Some(Ok(c)) => {
                ui.add(
                    egui::Label::new(RichText::new(describe_join(c)).small().color(p.ok)).wrap(),
                );
            }
            Some(Err(e)) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(vv_proto::joincode::explain(&self.join_input, *e))
                            .small()
                            .color(p.danger),
                    )
                    .wrap(),
                );
            }
            None => {}
        }
        if !in_setup {
            ui.add_space(4.0);
            let ok = matches!(parsed, Some(Ok(_)));
            if st.settings.builtin_server.enabled && ok {
                note(
                    ui,
                    "使用连接码后，这台电脑不再当服务器，之前发给别的设备的连接码会失效。",
                );
            }
            if primary(ui, "使用这个连接码", ok, 0.0).clicked() {
                let text = self.join_input.clone();
                let mut r = None;
                self.act(|c| r = Some(c.apply_join_code(&text)));
                match r {
                    Some(Ok(c)) => {
                        self.join_input.clear();
                        self.toast(&match c.name {
                            Some(n) => format!("已改用「{n}」的服务器"),
                            None => "已改用连接码里的服务器".into(),
                        });
                        sync_server_fields(draft, &self.current_settings(st));
                    }
                    Some(Err(e)) => self.toast(&e),
                    None => {}
                }
            }
        }
    }

    /// 读核心里最新的设置（截图模式下用示例状态里的）。
    pub(super) fn current_settings(&self, st: &CoreState) -> Settings {
        match &self.core {
            Some(c) => c.settings(),
            None => st.settings.clone(),
        }
    }

    /// “把这台电脑当服务器”。
    fn this_computer(&mut self, ui: &mut Ui, st: &CoreState, draft: &mut Settings, in_setup: bool) {
        if !in_setup && st.settings.builtin_server.enabled {
            self.builtin_status(ui, st, true, true);
            ui.add_space(8.0);
            if danger(ui, "不再当服务器", 0.0).clicked() {
                self.confirm_builtin_off = true;
            }
            return;
        }
        note(ui, THIS_COMPUTER_NOTE);
        ui.add_space(4.0);
        banner(ui, Tone::Warn, |ui| {
            ui.add(egui::Label::new(RichText::new(firewall_note()).small()).wrap());
        });
        if !draft.autostart {
            ui.add_space(4.0);
            note(
                ui,
                "建议同时打开“开机后自动启动 vv远程”，不然这台电脑重启后，别的设备就连不上了。",
            );
        }
        if !in_setup {
            ui.add_space(6.0);
            if !st.settings.servers().is_empty() {
                note(
                    ui,
                    "打开后，这台电脑不再用现在的服务器，原来填的服务器地址和访问密钥不会保留（想换回去要重新填或重新粘贴连接码）；本机的设备码也会变（以后换回原来的服务器，会用回原来的设备码）。",
                );
            }
            if primary(ui, "把这台电脑当服务器", true, 0.0).clicked() {
                let mut r = None;
                self.act(|c| r = Some(c.set_builtin_server(true)));
                match r {
                    Some(Ok(())) => {
                        self.toast("这台电脑已经当上服务器了");
                        sync_server_fields(draft, &self.current_settings(st));
                    }
                    Some(Err(e)) => self.toast(&e),
                    None => {}
                }
            }
        }
    }

    /// 内置服务器的状态：在运行吗、在外面能不能用；`details` 时带“详细信息”（端口、地址、对外地址）。
    pub(super) fn builtin_status(
        &mut self,
        ui: &mut Ui,
        st: &CoreState,
        details: bool,
        hint: bool,
    ) {
        let p = palette(ui);
        let b = &st.builtin;
        match &b.phase {
            ServerPhase::Off => {
                muted(ui, "服务器没有在运行");
                if secondary(ui, "启动").clicked() {
                    self.act(|c| c.start_builtin());
                }
            }
            ServerPhase::Starting => spinner_line(ui, "服务器正在启动…"),
            ServerPhase::Failed(m) => {
                banner(ui, Tone::Danger, |ui| {
                    ui.add(egui::Label::new(RichText::new(m).small()).wrap());
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if b.port_busy && primary(ui, "自动换一个", true, 0.0).clicked() {
                        let mut r = None;
                        self.act(|c| r = Some(c.builtin_use_free_ports()));
                        match r {
                            Some(Ok(port)) => self.toast(&format!("已改用端口 {port}")),
                            Some(Err(e)) => self.toast(&e),
                            None => {}
                        }
                    }
                    if secondary(ui, "重试").clicked() {
                        self.act(|c| c.start_builtin());
                    }
                });
            }
            ServerPhase::Running => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("●").color(p.ok));
                    ui.label(RichText::new("服务器正在运行").color(p.text));
                });
                let color = match b.reach {
                    Reach::LanOnly => p.warn,
                    Reach::Maybe => p.text,
                    Reach::Confirmed => p.ok,
                };
                ui.label(
                    RichText::new(b.reach.sentence())
                        .font(heavy(14.0))
                        .color(color),
                );
                if hint {
                    note(ui, b.reach.hint());
                }
            }
        }
        if !details {
            return;
        }
        ui.add_space(4.0);
        egui::CollapsingHeader::new(RichText::new("详细信息").font(heavy(14.0)))
            .default_open(self.server_details_open)
            .show(ui, |ui| self.builtin_details(ui, st));
    }

    fn builtin_details(&mut self, ui: &mut Ui, st: &CoreState) {
        let b = &st.builtin;
        let s = &st.settings.builtin_server;
        muted(
            ui,
            &format!(
                "端口：{}（TCP 和 UDP）；中转端口：{}-{}（UDP）",
                s.port,
                s.relay_start,
                s.relay_start
                    .saturating_add(builtin_server::RELAY_PORT_COUNT - 1)
            ),
        );
        if b.addresses.is_empty() {
            muted(ui, "别的设备可以用的地址：（服务器没在运行）");
        } else {
            muted(ui, "别的设备可以用的地址（连接码里就是这些，按先后顺序）：");
            for a in &b.addresses {
                ui.label(RichText::new(a).monospace().small());
            }
        }
        if let Some(t) = b.confirmed_at {
            muted(
                ui,
                &format!("最近一次有外面的设备连上来：{}", super::ago(t)),
            );
        }
        ui.add_space(6.0);
        muted(ui, "对外地址（可不填）");
        note(
            ui,
            "有域名、动态域名，或在路由器上做了端口转发的，在这里填外面用的地址（例如 home.example.com 或 203.0.113.5:7843），它会加进连接码。路由器要把上面的端口和中转端口都转发到这台电脑。",
        );
        let input = self
            .public_addr_input
            .get_or_insert_with(|| s.public_address.clone());
        let mut save = false;
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 70.0).max(120.0);
            let r = field(ui, input, "例如 home.example.com", w, false);
            save = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            save |= small_action(ui, "保存").clicked();
        });
        if save {
            let a = input.clone();
            let mut r = None;
            self.act(|c| r = Some(c.set_public_address(&a)));
            match r {
                Some(Ok(())) => self.toast("已保存对外地址"),
                Some(Err(e)) => self.toast(&e),
                None => {}
            }
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if small_action(ui, "换一个端口").clicked() {
                let mut r = None;
                self.act(|c| r = Some(c.builtin_use_free_ports()));
                match r {
                    Some(Ok(port)) => {
                        self.toast(&format!("已改用端口 {port}，请把新的连接码发给别的设备"))
                    }
                    Some(Err(e)) => self.toast(&e),
                    None => {}
                }
            }
            muted(ui, "换了端口，之前发出去的连接码就不能用了");
        });
    }

    /// 主页上的一张小卡片：这台电脑正在当服务器。
    pub(super) fn home_server_card(&mut self, ui: &mut Ui, st: &CoreState) {
        if !st.settings.builtin_server.enabled {
            return;
        }
        card(ui, |ui| {
            label_heavy(ui, "这台电脑正在当服务器", 17.0);
            ui.add_space(4.0);
            self.builtin_status(ui, st, false, false);
            if matches!(st.builtin.phase, ServerPhase::Running) {
                note(ui, "点右上角的“添加设备”，把连接码发给别的设备。");
            }
            if !st.settings.autostart {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    muted(
                        ui,
                        "建议打开开机自启，不然这台电脑重启后别的设备就连不上了。",
                    );
                    if link(ui, "打开开机自启").clicked() {
                        match crate::platform::set_autostart(true) {
                            Ok(()) => {
                                let mut s = self.current_settings(st);
                                s.autostart = true;
                                self.act(|c| {
                                    let _ = c.save_settings(s);
                                });
                                self.toast("已打开开机自启");
                            }
                            Err(e) => self.toast(&format!("设置开机自启失败：{e}")),
                        }
                    }
                });
            }
        });
        ui.add_space(10.0);
    }

    /// “添加设备”页：连接码文字（可复制）、二维码、安全提示、在外面能不能用。
    pub(super) fn add_device_page(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        self.top_bar(ui, st, "添加设备", true);
        let code = match &self.core {
            Some(c) => c.join_code_view(),
            None => Some(builtin_server::join_code(st)),
        };
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.scroll_to.is_some_and(|v| v <= 0.0) {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                let code = match code {
                    None => {
                        card(ui, |ui| spinner_line(ui, "正在读取连接码…"));
                        return;
                    }
                    Some(Ok(c)) => c,
                    Some(Err(e)) => {
                        card(ui, |ui| {
                            banner(ui, Tone::Warn, |ui| {
                                ui.add(egui::Label::new(e).wrap());
                            });
                        });
                        return;
                    }
                };
                card(ui, |ui| {
                    label_heavy(ui, "让别的设备也用这台服务器", 16.0);
                    note(
                        ui,
                        "在另一台设备上打开 vv远程，选“我有连接码”，把下面这串文字粘贴进去；手机和平板也可以直接扫二维码。",
                    );
                    ui.add_space(8.0);
                    // 二维码（按内容缓存贴图）。
                    if self.qr.as_ref().is_none_or(|(t, _)| *t != code)
                        && let Some(img) = qr_image(&code, 6)
                    {
                        let tex = ui
                            .ctx()
                            .load_texture("join-qr", img, TextureOptions::NEAREST);
                        self.qr = Some((code.clone(), tex));
                    }
                    if let Some((_, tex)) = &self.qr {
                        // 尽量大：平板的摄像头多半是定焦的，要离远一点才对得上焦，码太小就分辨不清。
                        let side = 330.0_f32.min(ui.available_width());
                        ui.vertical_centered(|ui| {
                            ui.add(egui::Image::new(tex).fit_to_exact_size(Vec2::splat(side)));
                        });
                    }
                    ui.add_space(8.0);
                    muted(ui, "连接码");
                    egui::Frame::NONE
                        .fill(p.field)
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(RichText::new(&code).monospace().color(p.text))
                                    .wrap(),
                            );
                        });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if primary(ui, "复制连接码", true, 0.0).clicked() {
                            ui.ctx().copy_text(code.clone());
                            self.toast("已复制连接码");
                        }
                    });
                });
                ui.add_space(10.0);
                banner(ui, Tone::Warn, |ui| {
                    ui.add(egui::Label::new(RichText::new(JOIN_SAFETY).small()).wrap());
                });
                ui.add_space(10.0);
                card(ui, |ui| {
                    if st.settings.builtin_server.enabled {
                        label_heavy(ui, "这台电脑是服务器", 15.0);
                        self.builtin_status(ui, st, false, true);
                    } else {
                        label_heavy(ui, "服务器", 15.0);
                        muted(ui, &current_server_text(&st.settings));
                        note(
                            ui,
                            "别的设备在外面能不能连上，取决于提供服务器的那台电脑（或云主机）。",
                        );
                    }
                });
            });
    }
}

/// 立刻生效的操作（使用连接码、打开内置服务器）之后，把设置页草稿里与服务器有关的几项换成最新的，
/// 免得点“保存”时又把旧的写回去。
pub fn sync_server_fields(draft: &mut Settings, now: &Settings) {
    draft.server = now.server.clone();
    draft.server_candidates = now.server_candidates.clone();
    draft.server_name = now.server_name.clone();
    draft.access_key = now.access_key.clone();
    draft.builtin_server = now.builtin_server.clone();
}

/// 在设置页点“保存”之前，服务器这一步还差什么没做。
#[derive(Debug, PartialEq, Eq)]
pub enum BeforeSave {
    /// 可以直接保存。
    Ready,
    /// 粘了一个好的连接码、还没点“使用这个连接码”：先用上它，再保存。
    ApplyJoinCode,
    /// 还不能保存：留在设置页，提示这句话。
    Stay(String),
}

/// 判断点“保存”时要不要先处理服务器这一步（`builtin_on`：这台电脑现在正当服务器）。
pub fn before_save(choice: ServerChoice, join_input: &str, builtin_on: bool) -> BeforeSave {
    match choice {
        ServerChoice::JoinCode if !join_input.trim().is_empty() => {
            match vv_proto::joincode::decode(join_input) {
                Ok(_) => BeforeSave::ApplyJoinCode,
                Err(e) => BeforeSave::Stay(format!(
                    "还没有保存：{}",
                    vv_proto::joincode::explain(join_input, e)
                )),
            }
        }
        ServerChoice::ThisComputer if !builtin_on => BeforeSave::Stay(
            "还没有保存：你选了“把这台电脑当服务器”，但还没有打开，请点那一栏下面的“把这台电脑当服务器”按钮；不想打开的话，改选别的方式再保存"
                .into(),
        ),
        _ => BeforeSave::Ready,
    }
}

/// 把用户粘贴进“服务器地址”框里的连接码认出来：是连接码时返回它（原文），并把地址框恢复成 `before`。
pub fn take_join_code_from_field(field_text: &mut String, before: &str) -> Option<String> {
    if vv_proto::joincode::looks_like(field_text) {
        let t = std::mem::replace(field_text, before.to_string());
        return Some(t);
    }
    None
}

/// 手动填写的服务器地址改了没有（规范化后比较）。
pub fn manual_server_changed(draft: &Settings, before: &Settings) -> bool {
    settings::normalize_server(&draft.server) != before.normalized_server()
}

/// “测试连接”结果的显示。
pub fn server_test_line(ui: &mut Ui, st: &CoreState) {
    let p = palette(ui);
    match &st.server_test {
        Some(ServerTest::Ok(t)) => {
            ui.add(egui::Label::new(RichText::new(t).small().color(p.ok)).wrap());
        }
        Some(ServerTest::Failed(t)) => {
            ui.add(egui::Label::new(RichText::new(t).small().color(p.danger)).wrap());
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_has_quiet_zone_and_is_square() {
        let img = qr_image("VV10123456789ABCDEFGHJKMNPQRSTVWXYZ", 3).unwrap();
        let [w, h] = img.resolution();
        assert_eq!(w, h);
        // 四周 4 格（12 像素）是白的。
        assert!(img.pixels()[..w * 12].iter().all(|c| *c == Color32::WHITE));
        assert!(img.pixels().contains(&Color32::BLACK));
    }

    #[test]
    fn join_code_pasted_into_address_field() {
        let mut f = "  “VV1ABCDEF”".to_string();
        assert_eq!(
            take_join_code_from_field(&mut f, "http://203.0.113.7:7843").as_deref(),
            Some("  “VV1ABCDEF”")
        );
        assert_eq!(f, "http://203.0.113.7:7843");
        let mut g = "203.0.113.8".to_string();
        assert_eq!(take_join_code_from_field(&mut g, "x"), None);
        assert_eq!(g, "203.0.113.8");
    }

    /// 点“保存”时：粘了连接码要先用上，连接码有错、“当服务器”没打开时留在设置页说明原因。
    #[test]
    fn saving_does_not_drop_the_join_code() {
        let code = vv_client::servers::join_code_for(
            &["http://203.0.113.7:7843".to_string()],
            Some("abcd"),
            None,
        )
        .unwrap();
        use ServerChoice::*;
        assert_eq!(before_save(JoinCode, "  ", false), BeforeSave::Ready);
        assert_eq!(
            before_save(JoinCode, &format!("“{code}”"), false),
            BeforeSave::ApplyJoinCode
        );
        let broken = &code[..code.len() - 3];
        match before_save(JoinCode, broken, false) {
            BeforeSave::Stay(m) => {
                assert!(m.starts_with("还没有保存"), "{m}");
                assert!(!m.contains(broken), "提示里不带连接码");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            before_save(ThisComputer, "", false),
            BeforeSave::Stay(_)
        ));
        assert_eq!(before_save(ThisComputer, "", true), BeforeSave::Ready);
        // 选了别的方式时，粘贴框里剩下的内容不管。
        assert_eq!(before_save(Manual, &code, false), BeforeSave::Ready);
    }

    #[test]
    fn plain_words() {
        for t in [JOIN_SAFETY, THIS_COMPUTER_NOTE, firewall_note()] {
            assert!(
                !t.contains("NAT") && !t.contains("IPv6") && !t.contains("端口"),
                "{t}"
            );
        }
    }
}
