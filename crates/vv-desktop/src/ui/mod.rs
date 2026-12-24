//! egui 界面。只读 [`CoreState`]、只通过 [`Core`] 的方法发指令；截图模式下用示例状态代替 `Core`。

pub mod screenshot;
mod server;
pub mod theme;
mod transfers;
mod widgets;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{
    self, Align, CentralPanel, Context, CornerRadius, FontId, Id, Layout, Margin, Modal, RichText,
    ScrollArea, Ui, Vec2,
};

use crate::core::quality::LineLevel;
use crate::core::settings::{
    BitrateMode, DisplayMode, FPS_CHOICES, Resolution, Settings, StreamSettings, now_unix,
};
use crate::core::state::{CoreState, CtlPhase, HostPhase, LogExport, ServerTest, UpdateCheck};
use crate::core::{Core, settings};
use crate::platform;
use theme::{heavy, palette};
use widgets::*;

/// 页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Home,
    Settings,
    Trusted,
    Setup,
    /// “添加设备”：显示连接码和二维码。
    AddDevice,
}

/// 用户点“关闭窗口”后的确认。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseDialog {
    Hidden,
    Asking,
}

/// 主窗口。
pub struct VvApp {
    core: Option<Core>,
    sample: Option<CoreState>,
    data_dir: PathBuf,
    pub page: Page,
    pub code_input: String,
    code_error: Option<String>,
    pub pairing_input: String,
    draft: Option<Settings>,
    show_key: bool,
    rename: Option<(String, String)>,
    forget_confirm: Option<(String, String)>,
    close_dialog: CloseDialog,
    allow_close: bool,
    started: bool,
    minimize_on_start: bool,
    /// 正在显示的提示和它开始显示的时间。
    toast_shown: Option<(String, f64)>,
    /// 上次看“别的实例请我们显示窗口”的时间（用系统时钟：窗口最小化时 egui 自己的时间不走）。
    last_show_check: Option<Instant>,
    /// 设置页打开期间上次重新列声音设备的时间。
    last_audio_refresh: Option<Instant>,
    /// 截图模式：把设置页滚动到底部。
    pub scroll_to: Option<f32>,
    /// 进程收到退出信号（SIGTERM 等）后由外面置位：不再询问，直接按正常关闭流程退出。
    quit_requested: Option<Arc<AtomicBool>>,
    /// 已经为第几次“收到文件”提醒过用户（见 `CoreState::transfers.attention`）。
    attention_seen: u64,
    /// 服务器这一步选的方式（`None` 表示按现在的设置猜）。
    pub server_choice: Option<server::ServerChoice>,
    /// “我有连接码”里粘贴的文字。
    pub join_input: String,
    /// 二维码贴图（连同它的内容，内容变了才重新生成）。
    qr: Option<(String, egui::TextureHandle)>,
    /// “对外地址”输入框（打开详细信息时取设置里的值）。
    public_addr_input: Option<String>,
    /// 正在问“不再把这台电脑当服务器？”。
    confirm_builtin_off: bool,
    /// 截图模式：内置服务器的“详细信息”默认展开。
    pub server_details_open: bool,
    /// 截图模式：“对方点不了、打不了字？”默认展开。
    pub mac_help_open: bool,
    /// 下一次连接“当作对方的副屏”（只影响这一次连接，不存进设置）。
    pub extend_next: bool,
}

impl VvApp {
    /// 正常运行。
    pub fn live(core: Core, data_dir: PathBuf, minimize_on_start: bool) -> Self {
        let setup_done = core.settings().setup_done;
        Self::new(
            Some(core),
            None,
            data_dir,
            if setup_done { Page::Home } else { Page::Setup },
            minimize_on_start,
        )
    }

    /// 截图模式：显示给定的示例状态。
    pub fn sample(state: CoreState, page: Page) -> Self {
        let mut app = Self::new(None, Some(state), PathBuf::from("."), page, false);
        app.draft = app.sample.as_ref().map(|s| s.settings.clone());
        app
    }

    fn new(
        core: Option<Core>,
        sample: Option<CoreState>,
        data_dir: PathBuf,
        page: Page,
        minimize_on_start: bool,
    ) -> Self {
        Self {
            core,
            sample,
            data_dir,
            page,
            code_input: String::new(),
            code_error: None,
            pairing_input: String::new(),
            draft: None,
            show_key: false,
            rename: None,
            forget_confirm: None,
            close_dialog: CloseDialog::Hidden,
            allow_close: false,
            started: false,
            minimize_on_start,
            toast_shown: None,
            last_show_check: None,
            last_audio_refresh: None,
            scroll_to: None,
            quit_requested: None,
            attention_seen: 0,
            server_choice: None,
            join_input: String::new(),
            qr: None,
            public_addr_input: None,
            confirm_builtin_off: false,
            server_details_open: false,
            mac_help_open: false,
            extend_next: false,
        }
    }

    /// 设置“要求退出”的标志：它被置位并请求重绘后，窗口不再询问、直接关闭，
    /// 关闭时照常在 [`eframe::App::on_exit`] 里停止子进程、断开连接。
    pub fn with_quit_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.quit_requested = Some(flag);
        self
    }

    /// 截图模式切换示例状态。
    pub fn set_sample(&mut self, state: CoreState, page: Page) {
        self.draft = Some(state.settings.clone());
        self.server_choice = None;
        self.join_input.clear();
        self.public_addr_input = None;
        self.server_details_open = false;
        self.sample = Some(state);
        self.page = page;
    }

    fn state(&self) -> CoreState {
        match (&self.core, &self.sample) {
            (Some(c), _) => c.state(),
            (None, Some(s)) => s.clone(),
            _ => CoreState::default(),
        }
    }

    fn act(&self, f: impl FnOnce(&Core)) {
        if let Some(c) = &self.core {
            f(c);
        }
    }

    fn toast(&self, text: &str) {
        self.act(|c| c.toast(text));
    }

    fn open_settings(&mut self, st: &CoreState) {
        self.draft = Some(st.settings.clone());
        self.server_choice = None;
        self.join_input.clear();
        self.public_addr_input = None;
        self.act(|c| {
            c.clear_server_test();
            c.refresh_audio_devices();
        });
        self.last_audio_refresh = Some(Instant::now());
        self.page = Page::Settings;
    }
}

impl eframe::App for VvApp {
    // 窗口隐藏或最小化时 `ui` 不会被调用，`logic` 会（只要有人请求重绘），所以退出请求在这里处理。
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        if self.allow_close {
            return;
        }
        let why = if self
            .quit_requested
            .as_ref()
            .is_some_and(|f| f.load(Ordering::SeqCst))
        {
            Some("收到退出信号")
        } else if self.core.as_ref().is_some_and(Core::quit_requested) {
            Some("已以管理员身份启动了新的 vv远程")
        } else {
            None
        };
        // 这几件事窗口最小化时也要做（那时 `ui` 不运行）；请求一秒后再来，不然最小化后就没人叫醒我们了。
        if let Some(attention) = self
            .core
            .as_ref()
            .map(|c| c.with_state(|s| s.transfers.attention))
        {
            self.poll_show_request(ctx);
            self.transfer_attention(ctx, attention);
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if let Some(why) = why {
            self.allow_close = true;
            self.close_dialog = CloseDialog::Hidden;
            tracing::info!("关闭窗口（{why}）");
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.started {
            self.started = true;
            if self.minimize_on_start {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }
        let st = self.state();
        if self.core.is_some() {
            self.handle_close(&ctx, &st);
            ctx.request_repaint_after(Duration::from_millis(1000));
        }
        let p = palette(ui);
        CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(p.bg)
                    .inner_margin(Margin::symmetric(16, 14)),
            )
            .show(ui, |ui| match self.page {
                Page::Home => self.home(ui, &st),
                Page::Settings => self.settings_page(ui, &st),
                Page::Trusted => self.trusted_page(ui, &st),
                Page::Setup => self.setup_page(ui, &st),
                Page::AddDevice => self.add_device_page(ui, &st),
            });
        self.dialogs(&ctx, &st);
        self.relay_confirm_dialog(&ctx, &st);
        if self.core.is_some() {
            self.dropped_files(&ctx, &st);
        }
        self.refresh_while_transferring(&ctx, &st);
        self.toast_area(&ctx, &st);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let p = if visuals.dark_mode {
            &theme::DARK
        } else {
            &theme::LIGHT
        };
        p.bg.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self) {
        if let Some(c) = &self.core {
            tracing::info!("窗口已关闭，正在收尾（停止子进程、断开连接）…");
            c.shutdown_blocking(Duration::from_secs(20));
            tracing::info!("收尾完成");
        }
    }
}

// ---------------------------------------------------------------- 通用

fn spaced_pairing(c: &str) -> String {
    if c.len() == 6 {
        format!("{} {}", &c[..3], &c[3..])
    } else {
        c.to_string()
    }
}

/// “3 分钟前”“昨天”这样的相对时间。
fn ago(unix: u64) -> String {
    if unix == 0 {
        return "未知".into();
    }
    let d = now_unix().saturating_sub(unix);
    match d {
        0..=59 => "刚刚".into(),
        60..=3599 => format!("{} 分钟前", d / 60),
        3600..=86_399 => format!("{} 小时前", d / 3600),
        86_400..=172_799 => "昨天".into(),
        _ => format!("{} 天前", d / 86_400),
    }
}

fn minutes_until(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::now())
        .map_or(0, |d| d.as_secs().div_ceil(60))
        .max(1)
}

fn spinner_line(ui: &mut Ui, text: &str) {
    let p = palette(ui);
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(16.0).color(p.accent));
        // 横排里的文字默认不换行，出错重试的说明很长，会伸出卡片。
        ui.add(egui::Label::new(RichText::new(text).color(p.muted)).wrap());
    });
}

/// 横排（图标后面）里的大字：放不下就换行。
fn label_heavy_wrap(ui: &mut Ui, text: &str, size: f32) {
    let p = palette(ui);
    ui.add(egui::Label::new(RichText::new(text).font(heavy(size)).color(p.text)).wrap());
}

/// 提示显示多久（秒）：至少 2.5 秒，每个字再加 0.08 秒，最多 10 秒。
fn toast_secs(text: &str) -> f64 {
    (2.5 + text.chars().count() as f64 * 0.08).min(10.0)
}

fn label_heavy(ui: &mut Ui, text: &str, size: f32) {
    let p = palette(ui);
    ui.label(RichText::new(text).font(heavy(size)).color(p.text));
}

impl VvApp {
    fn top_bar(&mut self, ui: &mut Ui, st: &CoreState, title: &str, back: bool) {
        let p = palette(ui);
        ui.horizontal(|ui| {
            ui.set_min_height(34.0);
            if back {
                if link(ui, "‹ 返回").clicked() {
                    self.page = Page::Home;
                }
                ui.add_space(4.0);
            }
            ui.label(RichText::new(title).font(heavy(20.0)).color(p.text));
            if !back {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if secondary(ui, "设置").clicked() {
                        self.open_settings(st);
                    }
                    let has_server =
                        st.settings.builtin_server.enabled || !st.settings.servers().is_empty();
                    if has_server
                        && secondary(ui, "添加设备")
                            .on_hover_text("让别的设备也用这台服务器：显示连接码和二维码")
                            .clicked()
                    {
                        self.page = Page::AddDevice;
                    }
                });
            }
        });
        ui.add_space(8.0);
    }

    fn poll_show_request(&mut self, ctx: &Context) {
        // 每次重绘都会来，只隔大约一秒看一次文件（留一点余量，免得一秒的定时重绘正好差一点点而隔次才看）。
        if self
            .last_show_check
            .is_some_and(|t| t.elapsed() < Duration::from_millis(900))
        {
            return;
        }
        self.last_show_check = Some(Instant::now());
        let f = platform::show_request_file(&self.data_dir);
        if f.exists() {
            let _ = std::fs::remove_file(&f);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn handle_close(&mut self, ctx: &Context, st: &CoreState) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.allow_close {
            return;
        }
        let busy = matches!(st.host.phase, HostPhase::Running | HostPhase::Starting(_))
            || !matches!(st.ctl.phase, CtlPhase::Idle | CtlPhase::Failed { .. });
        if busy {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_dialog = CloseDialog::Asking;
        }
    }

    fn toast_area(&mut self, ctx: &Context, st: &CoreState) {
        let Some(text) = &st.toast else {
            self.toast_shown = None;
            return;
        };
        let now = ctx.input(|i| i.time);
        // 换了一条就重新计时。
        let since = match &self.toast_shown {
            Some((t, since)) if t == text => *since,
            _ => {
                self.toast_shown = Some((text.clone(), now));
                now
            }
        };
        if now - since > toast_secs(text) {
            self.toast_shown = None;
            self.act(|c| c.clear_toast_if(text));
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(300));
        let max_width = (ctx.content_rect().width() - 72.0).max(160.0);
        let area = egui::Area::new(Id::unique("toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
            .sense(egui::Sense::click())
            .show(ctx, |ui| {
                ui.set_max_width(max_width);
                let dark = ui.visuals().dark_mode;
                egui::Frame::NONE
                    .fill(if dark {
                        egui::Color32::from_rgb(0xE8, 0xEA, 0xED)
                    } else {
                        egui::Color32::from_rgb(0x2B, 0x2F, 0x36)
                    })
                    .corner_radius(CornerRadius::same(18))
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.label(RichText::new(text).color(if dark {
                            egui::Color32::from_rgb(0x1F, 0x23, 0x29)
                        } else {
                            egui::Color32::WHITE
                        }));
                    });
            });
        // 看完了可以点一下关掉。
        if area.response.clicked() {
            self.toast_shown = None;
            self.act(|c| c.clear_toast_if(text));
        }
    }
}

// ---------------------------------------------------------------- 主页

impl VvApp {
    fn home(&mut self, ui: &mut Ui, st: &CoreState) {
        self.top_bar(ui, st, "vv远程", false);
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 截图模式：0 表示滚到最上面。
                if self.scroll_to.is_some_and(|v| v <= 0.0) {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                self.update_card(ui, st);
                self.home_server_card(ui, st);
                self.host_card(ui, st);
                ui.add_space(10.0);
                self.ctl_card(ui, st);
                ui.add_space(10.0);
                self.transfer_list(ui, st);
                if let Some(n) = &st.local_net {
                    ui.add(
                        egui::Label::new(RichText::new(n).small().color(palette(ui).muted)).wrap(),
                    );
                    ui.add_space(4.0);
                }
                self.log_export_result(ui, st);
                ui.horizontal(|ui| {
                    if matches!(st.log_export, Some(LogExport::Working)) {
                        let p = palette(ui);
                        ui.add(egui::Spinner::new().size(14.0).color(p.accent));
                        muted(ui, "正在导出日志…");
                    } else if link(ui, "导出日志")
                        .on_hover_text("遇到问题时，把日志打成一个压缩包，发给开发者")
                        .clicked()
                    {
                        self.act(|c| c.export_logs());
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let p = palette(ui);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("本机名称：{}", st.device_name))
                                    .small()
                                    .color(p.muted),
                            )
                            .truncate(),
                        );
                    });
                });
                if self.scroll_to.is_some_and(|v| v > 0.0) {
                    ui.scroll_to_cursor(Some(Align::BOTTOM));
                }
            });
    }

    /// “有新版本”的提示（见 `core::update`）：去下载（用浏览器打开固定的下载页）、这个版本不再提醒、关闭、
    /// 复制下载地址（国内有时打不开 GitHub，可以复制到别处打开）。
    fn update_card(&mut self, ui: &mut Ui, st: &CoreState) {
        let Some(b) = &st.update.banner else {
            return;
        };
        let p = palette(ui);
        card(ui, |ui| {
            ui.horizontal(|ui| {
                label_heavy(ui, &b.title, 16.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("关闭").small().color(p.muted))
                                .frame(false),
                        )
                        .on_hover_text("这次运行不再显示")
                        .clicked()
                    {
                        self.act(|c| c.close_update_banner());
                    }
                });
            });
            ui.add_space(2.0);
            if b.below_min {
                banner(ui, Tone::Warn, |ui| {
                    ui.add(egui::Label::new(&b.message).wrap());
                });
            } else {
                ui.add(egui::Label::new(RichText::new(&b.message).color(p.text)).wrap());
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if primary(ui, "去下载", true, 0.0)
                    .on_hover_text(vv_client::update::DOWNLOAD_PAGE)
                    .clicked()
                {
                    self.act(|c| c.open_download_page());
                }
                if secondary(ui, "这个版本不再提醒").clicked() {
                    let v = b.version.clone();
                    self.act(|c| c.ignore_update(&v));
                }
                if link(ui, "复制下载地址")
                    .on_hover_text("打不开 GitHub 时，可以把地址复制到别的浏览器或设备上打开")
                    .clicked()
                {
                    ui.ctx()
                        .copy_text(vv_client::update::DOWNLOAD_PAGE.to_string());
                    self.toast("已复制下载地址");
                }
            });
        });
        ui.add_space(10.0);
    }

    /// 导出日志的结果：成功时说明文件在哪、发给谁；失败时说原因。用户点“关闭”才消失。
    fn log_export_result(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        match &st.log_export {
            Some(LogExport::Done {
                zip,
                folder,
                service_zip,
                note: service_note,
            }) => {
                card(ui, |ui| {
                    label_heavy(ui, "日志已导出", 15.0);
                    ui.add_space(2.0);
                    let text = match service_zip {
                        Some(s) => format!(
                            "已导出到 {}，后台服务那边的日志在同一个文件夹里的 {}。把这两个文件都发给开发者即可。",
                            zip.display(),
                            s.file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default()
                        ),
                        None => format!("已导出到 {}，把这个文件发给开发者即可。", zip.display()),
                    };
                    ui.add(egui::Label::new(RichText::new(text).color(p.text)).wrap());
                    if let Some(n) = service_note {
                        ui.add_space(2.0);
                        banner(ui, Tone::Warn, |ui| {
                            ui.add(egui::Label::new(n.as_str()).wrap());
                        });
                    }
                    note(
                        ui,
                        "文件里有你的设备码、网络地址和电脑名，只发给你信任的人。",
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if small_action(ui, "打开所在文件夹").clicked() {
                            platform::open_folder(folder);
                        }
                        if small_action(ui, "关闭").clicked() {
                            self.act(|c| c.dismiss_log_export());
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("打开日志文件夹").small().color(p.muted),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                self.open_logs_folder();
                            }
                        });
                    });
                });
                ui.add_space(10.0);
            }
            Some(LogExport::Failed(msg)) => {
                banner(ui, Tone::Danger, |ui| {
                    ui.add(egui::Label::new(format!("没能导出日志：{msg}")).wrap());
                    ui.horizontal(|ui| {
                        if small_action(ui, "知道了").clicked() {
                            self.act(|c| c.dismiss_log_export());
                        }
                        if small_action(ui, "打开日志文件夹").clicked() {
                            self.open_logs_folder();
                        }
                    });
                });
                ui.add_space(10.0);
            }
            _ => {}
        }
    }

    fn open_logs_folder(&self) {
        let dir = self.data_dir.join("logs");
        let _ = std::fs::create_dir_all(&dir);
        platform::open_folder(&dir);
    }

    fn host_card(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        let h = &st.host;
        let on = !matches!(h.phase, HostPhase::Off | HostPhase::Failed(_));
        let compact = !matches!(st.ctl.phase, CtlPhase::Idle | CtlPhase::Failed { .. });
        let subtitle = match &h.phase {
            HostPhase::Off => "已关闭".to_string(),
            HostPhase::Starting(_) => "正在开启…".into(),
            HostPhase::Stopping => "正在关闭…".into(),
            HostPhase::Failed(_) => "出现问题，已停止".into(),
            HostPhase::Running if h.connected.is_empty() => "已开启，等待连接".into(),
            HostPhase::Running => format!("{} 台设备正在控制本机", h.connected.len()),
        };
        card(ui, |ui| {
            card_header(ui, "允许控制本机", Some(&subtitle), |ui| {
                let enabled = h.phase != HostPhase::Stopping;
                if toggle(ui, on, enabled).clicked() && enabled {
                    self.act(|c| c.set_host_enabled(!on));
                }
            });
            if st.admin.running_as_admin {
                muted(ui, "正以管理员身份运行");
            }
            ui.add_space(8.0);
            match &h.phase {
                HostPhase::Off => {
                    note(
                        ui,
                        "打开后，别人用本机的设备码和配对码就能连接并控制这台电脑。",
                    );
                    self.trusted_link(ui, st);
                }
                HostPhase::Starting(step) => spinner_line(ui, step),
                HostPhase::Stopping => spinner_line(ui, "正在关闭…"),
                HostPhase::Failed(msg) => {
                    banner(ui, Tone::Danger, |ui| {
                        ui.add(egui::Label::new(msg.as_str()).wrap());
                    });
                    ui.add_space(4.0);
                    // 后台服务方式下连不上后台进程：程序自己会每隔几秒重连，“重试”没有用。
                    let service_down = st.host_service.as_ref().is_some_and(|h| !h.connected);
                    if !service_down && secondary(ui, "重试").clicked() {
                        self.act(|c| c.set_host_enabled(true));
                    }
                    if platform::HOST_NEEDS_PRIVACY_SETUP {
                        ui.add_space(4.0);
                        privacy_buttons(ui);
                    }
                }
                HostPhase::Running if compact => {
                    // 正在控制别的电脑时收起：只留设备码、配对码和正在连接本机的设备。
                    let code = h.device_code.clone().unwrap_or_default();
                    let pc = h.pairing_code.clone().unwrap_or_default();
                    row(
                        ui,
                        |ui| {
                            muted(ui, "设备码");
                            ui.label(
                                RichText::new(vv_proto::format_code(&code))
                                    .font(heavy(18.0))
                                    .color(p.text),
                            );
                        },
                        |ui| {
                            ui.label(
                                RichText::new(spaced_pairing(&pc))
                                    .font(heavy(16.0))
                                    .color(p.accent),
                            );
                            muted(ui, "配对码");
                        },
                    );
                    self.input_notice(ui, st);
                    host_mic_notice(ui, st);
                    self.host_extend_notice(ui, st);
                    self.connected_rows(ui, st);
                }
                HostPhase::Running => {
                    muted(ui, "本机设备码");
                    let code = h.device_code.clone().unwrap_or_default();
                    row(
                        ui,
                        |ui| {
                            ui.label(
                                RichText::new(vv_proto::format_code(&code))
                                    .font(heavy(32.0))
                                    .color(p.text),
                            );
                        },
                        |ui| {
                            if small_action(ui, "复制").clicked() {
                                ui.ctx().copy_text(code.clone());
                                self.toast("设备码已复制");
                            }
                        },
                    );
                    muted(ui, "配对码（对方第一次连接本机时需要）");
                    let pc = h.pairing_code.clone().unwrap_or_default();
                    row(
                        ui,
                        |ui| {
                            ui.label(
                                RichText::new(spaced_pairing(&pc))
                                    .font(heavy(24.0))
                                    .color(p.accent),
                            );
                        },
                        |ui| {
                            if small_action(ui, "换一个").clicked() {
                                self.act(|c| c.regenerate_pairing_code());
                                self.toast("已更换配对码，旧的配对码立即失效");
                            }
                            if small_action(ui, "复制").clicked() {
                                ui.ctx().copy_text(pc.clone());
                                self.toast("配对码已复制");
                            }
                        },
                    );
                    if let Some(until) = h.paused_until {
                        ui.add_space(4.0);
                        banner(ui, Tone::Warn, |ui| {
                            ui.add(
                                egui::Label::new(format!(
                                    "有人多次输错配对码，已暂停新设备配对，约 {} 分钟后自动恢复。已信任的设备不受影响。",
                                    minutes_until(until)
                                ))
                                .wrap(),
                            );
                            if small_action(ui, "立即恢复配对").clicked() {
                                self.act(|c| c.resume_pairing());
                            }
                        });
                    }
                    for n in [&h.server_notice, &h.notice].into_iter().flatten() {
                        ui.add_space(4.0);
                        banner(ui, Tone::Warn, |ui| {
                            ui.add(egui::Label::new(n.as_str()).wrap());
                        });
                    }
                    self.input_notice(ui, st);
                    host_mic_notice(ui, st);
                    self.host_extend_notice(ui, st);
                    ui.separator();
                    if h.connected.is_empty() {
                        muted(ui, "暂时没有设备连接本机");
                    } else {
                        self.connected_rows(ui, st);
                    }
                    self.trusted_link(ui, st);
                    if st.host_service.is_some() {
                        // 后台服务方式：别人发到本机的文件由后台进程收在固定的位置。
                        if link(ui, "打开别人发到本机的文件 ›").clicked() {
                            self.act(|c| c.open_host_receive_dir());
                        }
                    }
                    if platform::HOST_NEEDS_PRIVACY_SETUP {
                        egui::CollapsingHeader::new(
                            RichText::new(MAC_HOST_HELP_TITLE).color(p.muted),
                        )
                        .id_salt(("mac-host-help", self.mac_help_open))
                        .default_open(self.mac_help_open)
                        .show(ui, |ui| {
                            note(ui, MAC_HOST_NOTE);
                            ui.add_space(2.0);
                            privacy_buttons(ui);
                        });
                        note(ui, MAC_HOST_SLEEP_NOTE);
                    } else if st.host_service.is_some() {
                        // 后台服务方式：被控由高权限的后台进程负责，下面那句“确认框、锁屏会卡住”的提醒不再适用。
                    } else {
                        note(
                            ui,
                            "注意：出现“用户账户控制”确认框、锁屏或登录界面时，对方的画面会卡住或变黑；管理员权限的窗口不响应对方的操作。",
                        );
                    }
                }
            }
        });
    }

    /// 副屏：某台设备正在当这台电脑的副屏（带“结束副屏”），或正在准备。
    fn host_extend_notice(&mut self, ui: &mut Ui, st: &CoreState) {
        let e = &st.host.extend;
        if let Some((name, mode)) = &e.active {
            ui.add_space(4.0);
            banner(ui, Tone::Info, |ui| {
                ui.label(
                    RichText::new(format!("「{name}」正在当这台电脑的副屏")).font(heavy(14.0)),
                );
                ui.add(
                    egui::Label::new(format!(
                        "副屏 {mode}。{}",
                        crate::core::extend::SHARED_POINTER_NOTE
                    ))
                    .wrap(),
                );
                if small_action(ui, "结束副屏")
                    .on_hover_text("删掉虚拟屏，画面服务改回原来的屏；对方的远程画面会关闭")
                    .clicked()
                {
                    self.act(|c| c.end_extend());
                }
            });
        } else if let Some(name) = &e.starting {
            ui.add_space(4.0);
            spinner_line(ui, &format!("正在为「{name}」准备副屏…"));
        }
    }

    /// 远程的键盘鼠标被系统拦住时的提示；能靠管理员身份解决时带按钮。
    fn input_notice(&mut self, ui: &mut Ui, st: &CoreState) {
        let Some(n) = &st.host.input_notice else {
            return;
        };
        ui.add_space(4.0);
        banner(ui, Tone::Warn, |ui| {
            ui.add(egui::Label::new(n.text.as_str()).wrap());
            if n.offer_admin
                && st.admin.can_relaunch
                && !st.admin.running_as_admin
                && small_action(ui, "以管理员身份重新启动")
                    .on_hover_text("会弹出系统的权限确认框，需要在这台电脑上点“是”")
                    .clicked()
            {
                self.act(|c| c.relaunch_as_admin());
            }
        });
    }

    /// 正在连接本机的设备，每台一行，带“断开并移除”。
    fn connected_rows(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        let h = &st.host;
        if h.connected.is_empty() {
            return;
        }
        label_heavy(ui, "正在控制本机", 14.0);
        for c in &h.connected {
            row(
                ui,
                |ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new(&c.name).color(p.text));
                        let mut detail = c.path_label.clone().unwrap_or("线路未知".into());
                        if let Some(r) = c.rtt_ms {
                            detail.push_str(&format!(" · 延迟 {r:.0} 毫秒"));
                        }
                        muted(ui, &detail);
                    });
                },
                |ui| {
                    if danger(ui, "断开并移除", 0.0)
                        .on_hover_text(
                            "断开这台设备，并取消对它的信任；它下次连接需要重新输入配对码",
                        )
                        .clicked()
                    {
                        let id = c.peer_id.clone();
                        self.act(|core| core.revoke(&id));
                    }
                    if st.host_service.is_none() {
                        self.send_button(ui, st, &c.peer_id, 0.0);
                    } else {
                        // 后台服务方式：不能从这里给连着本机的设备发文件（见 core::host_ipc）。
                        ui.add_enabled_ui(false, |ui| secondary(ui, "发送文件"))
                            .inner
                            .on_disabled_hover_text(crate::core::host_ipc::REMOTE_NO_SEND);
                    }
                },
            );
        }
    }

    /// “已连接”卡片上的麦克风一行：开关、状态，出问题时的提示。
    fn mic_row(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        let m = &st.ctl.mic;
        ui.add_space(6.0);
        row(
            ui,
            |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.horizontal(|ui| {
                        if m.on && m.sending {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), 4.0, p.danger);
                        }
                        label_heavy(ui, "麦克风", 14.0);
                    });
                    let color = if m.on && m.sending { p.text } else { p.muted };
                    ui.add(egui::Label::new(RichText::new(m.status_text()).color(color)).wrap());
                });
            },
            |ui| {
                let enabled = m.can_toggle();
                let r = toggle(ui, m.on, enabled);
                if r.clicked() && enabled {
                    let on = !m.on;
                    self.act(|c| c.set_mic(on));
                }
            },
        );
        if let Some(e) = &m.error {
            ui.add_space(2.0);
            banner(ui, Tone::Warn, |ui| {
                ui.add(egui::Label::new(e.as_str()).wrap());
            });
        }
    }

    fn trusted_link(&mut self, ui: &mut Ui, st: &CoreState) {
        if link(ui, &format!("已信任的设备（{}）›", st.host.trusted.len())).clicked() {
            self.page = Page::Trusted;
        }
    }

    fn ctl_card(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        card(ui, |ui| {
            let idle = matches!(st.ctl.phase, CtlPhase::Idle);
            card_header(
                ui,
                "控制远程电脑",
                idle.then_some("输入对方的设备码即可连接"),
                |_| {},
            );
            ui.add_space(8.0);
            match &st.ctl.phase {
                CtlPhase::Idle => self.idle_body(ui, st),
                CtlPhase::Failed {
                    device_code,
                    message,
                    ended_by_peer,
                } => {
                    let (tone, title, again) = if *ended_by_peer {
                        (Tone::Warn, "连接已结束", "重新连接")
                    } else if st.ctl.extend.refused.is_some() {
                        (Tone::Warn, "没能当对方的副屏", "重试")
                    } else {
                        (Tone::Danger, "没能连上", "重试")
                    };
                    banner(ui, tone, |ui| {
                        ui.label(RichText::new(title).font(heavy(15.0)));
                        ui.add(egui::Label::new(message.as_str()).wrap());
                    });
                    ui.add_space(4.0);
                    let extend_refused = st.ctl.extend.refused.is_some();
                    ui.horizontal(|ui| {
                        if extend_refused {
                            // 对方没能当副屏：改为普通控制（对方的画面服务没有改动）。
                            if primary(ui, "改为普通控制", true, 110.0).clicked() {
                                let code = device_code.clone();
                                self.act(|c| {
                                    c.dismiss_error();
                                    c.connect(&code, None);
                                });
                            }
                        } else if primary(ui, again, true, if *ended_by_peer { 96.0 } else { 72.0 })
                            .clicked()
                        {
                            let code = device_code.clone();
                            let ext = st.ctl.extend.requested;
                            self.act(|c| {
                                c.dismiss_error();
                                c.connect_with(&code, None, ext);
                            });
                        }
                        if secondary(ui, "知道了").clicked() {
                            self.act(|c| c.dismiss_error());
                        }
                    });
                    ui.add_space(6.0);
                    self.recent_list(ui, st, false);
                }
                CtlPhase::Connecting {
                    device_code, name, ..
                }
                | CtlPhase::NeedPairingCode {
                    device_code, name, ..
                } => {
                    let who = name
                        .clone()
                        .unwrap_or_else(|| vv_proto::format_code(device_code));
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(18.0).color(p.accent));
                        label_heavy_wrap(ui, &format!("正在连接「{who}」"), 16.0);
                    });
                    muted(ui, &step_text(&st.ctl.phase));
                    if let CtlPhase::Connecting { hint, net_hint, .. } = &st.ctl.phase {
                        for h in [hint, net_hint].into_iter().flatten() {
                            ui.add(egui::Label::new(RichText::new(h).color(p.muted)).wrap());
                        }
                    }
                    ui.add_space(6.0);
                    if secondary(ui, "取消").clicked() {
                        self.act(|c| c.disconnect());
                    }
                }
                CtlPhase::Connected {
                    host_name,
                    path_label,
                    rtt_ms,
                    bitrate_mbps,
                    note: n,
                    line,
                    stream,
                    advice,
                    offer_lower,
                    keyboard,
                    net_hint,
                    remote_input,
                    ..
                } => {
                    ui.horizontal(|ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
                        ui.painter().circle_filled(rect.center(), 5.0, p.ok);
                        label_heavy_wrap(ui, &format!("正在控制「{host_name}」"), 16.0);
                    });
                    ui.add_space(2.0);
                    // 线路好坏：彩色圆点 + 文字（对方版本较旧时没有）。
                    if let Some(l) = line {
                        ui.horizontal(|ui| {
                            let c = match l.level {
                                LineLevel::Good => p.ok,
                                LineLevel::Unstable => p.warn,
                                LineLevel::Congested => p.danger,
                            };
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), 4.0, c);
                            ui.label(RichText::new(l.text()).color(p.text));
                        });
                    }
                    if *offer_lower {
                        ui.add_space(4.0);
                        banner(ui, Tone::Danger, |ui| {
                            ui.add(
                                egui::Label::new(
                                    "线路持续拥堵，画面会卡。降低画质可以让画面恢复流畅（连接不会断开）。",
                                )
                                .wrap(),
                            );
                            if small_action(ui, "降低画质并重连").clicked() {
                                self.act(|c| c.lower_quality());
                            }
                        });
                    }
                    ui.add_space(6.0);
                    ui.columns(3, |cols| {
                        stat_tile(&mut cols[0], "线路", path_label.as_deref().unwrap_or("—"));
                        stat_tile(
                            &mut cols[1],
                            "延迟",
                            &rtt_ms.map_or("—".into(), |r| format!("{r:.0} 毫秒")),
                        );
                        stat_tile(
                            &mut cols[2],
                            "画面码率",
                            &bitrate_mbps.map_or("—".into(), |b| format!("{b:.1} Mbps")),
                        );
                    });
                    ui.add_space(4.0);
                    if let Some(m) = &st.ctl.extend.mode {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "当作对方的副屏（{m}）。{}",
                                    crate::core::extend::SHARED_POINTER_NOTE
                                ))
                                .color(p.accent),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(sm) = stream {
                        muted(ui, &format!("画质：{sm}"));
                    }
                    if let Some(h) = net_hint {
                        ui.add(egui::Label::new(RichText::new(h).color(p.muted)).wrap());
                    }
                    if let Some(n) = n {
                        ui.add_space(4.0);
                        banner(ui, Tone::Warn, |ui| {
                            ui.label(n.as_str());
                        });
                    }
                    for a in [remote_input, advice, keyboard].into_iter().flatten() {
                        ui.add_space(4.0);
                        banner(ui, Tone::Warn, |ui| {
                            ui.add(egui::Label::new(a.as_str()).wrap());
                        });
                    }
                    self.mic_row(ui, st);
                    ui.add_space(4.0);
                    note(
                        ui,
                        "远程画面显示在 Moonlight 窗口里。关闭那个窗口，或点下面的“断开”，即可结束控制。",
                    );
                    ui.add_space(4.0);
                    match st.ctl.host_peer.clone() {
                        Some(peer) => {
                            ui.columns(2, |cols| {
                                let w = cols[0].available_width();
                                self.send_button(&mut cols[0], st, &peer, w);
                                if danger(&mut cols[1], "断开", w).clicked() {
                                    self.act(|c| c.disconnect());
                                }
                            });
                        }
                        None => {
                            let w = ui.available_width();
                            if danger(ui, "断开", w).clicked() {
                                self.act(|c| c.disconnect());
                            }
                        }
                    }
                }
                CtlPhase::Disconnecting { .. } => spinner_line(ui, "正在断开…"),
            }
        });
    }

    fn idle_body(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        let mut go = false;
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 88.0).max(120.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.code_input)
                    .hint_text("对方的 9 位设备码")
                    .font(FontId::proportional(18.0))
                    .char_limit(13)
                    .desired_width(w)
                    .margin(Margin::symmetric(10, 7)),
            );
            if resp.changed() {
                self.code_input.retain(|c| c.is_ascii_digit() || c == ' ');
                self.code_error = None;
            }
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let valid = vv_proto::normalize_code(&self.code_input).is_some();
            if primary(ui, "连接", !self.code_input.trim().is_empty(), 80.0).clicked() || enter {
                go = true;
                if !valid {
                    self.code_error = Some("设备码应为 9 位数字".into());
                    go = false;
                }
            }
        });
        if let Some(e) = &self.code_error {
            ui.label(RichText::new(e).small().color(p.danger));
        }
        // 只影响这一次连接（连上之后自动取消勾选）。
        ui.checkbox(&mut self.extend_next, "当作对方的副屏")
            .on_hover_text("请对方建一块虚拟屏，Moonlight 窗口显示那块新屏（对方原来的屏照常用）。对方要是新版本；Windows 电脑要先装虚拟显示器驱动。");
        if go {
            let code = vv_proto::normalize_code(&self.code_input).unwrap_or_default();
            let ext = std::mem::take(&mut self.extend_next);
            self.act(|c| c.connect_with(&code, None, ext));
            self.code_input.clear();
        }
        ui.horizontal_wrapped(|ui| {
            muted(ui, &format!("画质：{}", st.settings.stream.summary()));
            if ui
                .add(egui::Button::new(RichText::new("修改").small().color(p.accent)).frame(false))
                .clicked()
            {
                self.open_settings(st);
            }
        });
        self.recent_list(ui, st, true);
    }

    fn recent_list(&mut self, ui: &mut Ui, st: &CoreState, can_connect: bool) {
        let p = palette(ui);
        if st.settings.remembered.is_empty() {
            return;
        }
        ui.add_space(6.0);
        label_heavy(ui, "最近连接", 14.0);
        for h in &st.settings.remembered {
            egui::Frame::NONE
                .fill(p.field)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    row(
                        ui,
                        |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.label(RichText::new(h.display_name()).color(p.text));
                                muted(
                                    ui,
                                    &format!(
                                        "{} · {}",
                                        vv_proto::format_code(&h.device_code),
                                        ago(h.last_connected)
                                    ),
                                );
                                if let Some(m) = h.last_link {
                                    muted(ui, &m.short_text());
                                }
                            });
                        },
                        |ui| {
                            egui::containers::menu::MenuButton::from_button(
                                egui::Button::new(RichText::new("···").strong().color(p.muted))
                                    .frame(false),
                            )
                            .ui(ui, |ui| {
                                if ui.button("重命名").clicked() {
                                    self.rename =
                                        Some((h.device_code.clone(), h.display_name().to_string()));
                                    ui.close();
                                }
                                if ui.button("忘记这台电脑").clicked() {
                                    self.forget_confirm =
                                        Some((h.device_code.clone(), h.display_name().to_string()));
                                    ui.close();
                                }
                            });
                            if can_connect && small_action(ui, "连接").clicked() {
                                let code = h.device_code.clone();
                                let ext = std::mem::take(&mut self.extend_next);
                                self.act(|c| c.connect_with(&code, None, ext));
                            }
                        },
                    );
                });
            ui.add_space(2.0);
        }
    }
}

/// “按 Mac 的习惯使用快捷键”的说明。
/// 设置页的“文件互传”一栏。
fn file_fields(ui: &mut Ui, st: &CoreState, draft: &mut Settings) {
    let p = palette(ui);
    label_heavy(ui, "文件互传", 16.0);
    ui.add_space(4.0);
    ui.checkbox(&mut draft.allow_receive_files, "允许接收文件");
    note(ui, FILES_NOTE);
    ui.add_space(4.0);
    if let Some(hs) = &st.host_service {
        // 后台服务方式：别人连到本机时发来的文件由后台进程收，位置固定，这里改不了。
        let fixed = hs.receive_dir.as_ref().map_or(
            "后台服务的数据目录下的 received 文件夹".to_string(),
            |d| d.display().to_string(),
        );
        note(
            ui,
            &format!(
                "别人连到本机时发来的文件由后台服务接收，固定放在：{fixed}。下面的位置只用于你控制别的电脑时、对方发给你的文件。"
            ),
        );
        ui.add_space(4.0);
    }
    muted(ui, "收到的文件放在");
    let dir = draft.receive_dir_path();
    ui.add(egui::Label::new(RichText::new(dir.display().to_string()).color(p.text)).wrap());
    ui.horizontal(|ui| {
        if small_action(ui, "更改…").clicked()
            && let Some(d) = platform::pick_folder("选择收到的文件放在哪里", &dir)
        {
            draft.receive_dir = d.display().to_string();
        }
        if !draft.receive_dir.trim().is_empty() && link(ui, "恢复默认").clicked() {
            draft.receive_dir.clear();
        }
    });
    ui.add_space(4.0);
    muted(ui, "经服务器中转时，传文件最快");
    let label = |m: u32| match m {
        0 => "不限".to_string(),
        m => format!("{m} Mbps（约 {}）", mbps_as_mb_per_sec(m)),
    };
    egui::ComboBox::from_id_salt("relay-file-mbps")
        .selected_text(label(draft.relay_file_mbps))
        .show_ui(ui, |ui| {
            for m in settings::RELAY_FILE_MBPS_CHOICES {
                ui.selectable_value(&mut draft.relay_file_mbps, m, label(m));
            }
        });
    note(ui, FILES_RELAY_NOTE);
}

/// 被控端卡片上的麦克风提示：对方的麦克风开着；虚拟麦克风设备同时是默认播放设备。
/// 设置页的“副屏”一节：本机能不能当副屏的被控端；Windows 上没装驱动时说明、给下载地址。
fn extend_fields(ui: &mut Ui, st: &CoreState) {
    use crate::core::extend::{SHARED_POINTER_NOTE, VDD_HELP, VDD_URL};
    use crate::core::state::ExtendDriver;
    label_heavy(ui, "副屏（允许控制本机时）", 16.0);
    note(
        ui,
        "别的设备（平板或另一台电脑）连接时可以选“当作对方的副屏”：这台电脑多出一块扩展屏，显示在对方的设备上，原来的屏照常用。",
    );
    ui.add_space(4.0);
    let missing = match &st.host.extend.driver {
        Some(ExtendDriver::Ready(n)) => {
            muted(ui, &format!("本机可以当副屏的被控端（{n}）"));
            false
        }
        Some(ExtendDriver::Unsupported(m)) => {
            muted(ui, m);
            false
        }
        Some(ExtendDriver::Missing(_)) => true,
        // 还没查过（“允许控制本机”没开过）：Windows 上把说明先摆出来。
        None => platform::EXTEND_NEEDS_DRIVER,
    };
    if missing {
        banner(ui, Tone::Warn, |ui| {
            ui.add(egui::Label::new(VDD_HELP).wrap());
            ui.add(
                egui::Label::new(
                    "装好后这一页不会马上变：把“允许控制本机”关掉再打开一次，这里就会更新。",
                )
                .wrap(),
            );
            ui.add_space(2.0);
            ui.label(RichText::new(VDD_URL).small());
            ui.horizontal(|ui| {
                if small_action(ui, "打开下载页").clicked() {
                    platform::open_url(VDD_URL);
                }
                if small_action(ui, "复制地址").clicked() {
                    ui.ctx().copy_text(VDD_URL.to_string());
                }
            });
        });
    }
    ui.add_space(2.0);
    note(ui, SHARED_POINTER_NOTE);
}

fn host_mic_notice(ui: &mut Ui, st: &CoreState) {
    let m = &st.host.mic;
    if let Some((name, device)) = &m.active {
        ui.add_space(4.0);
        banner(ui, Tone::Warn, |ui| {
            ui.add(
                egui::Label::new(format!(
                    "「{name}」的麦克风开启中：对方说的话正放进「{device}」，本机的会议、语音软件把它的另一头选作麦克风就能听到。"
                ))
                .wrap(),
            );
        });
    }
    if m.default_output && st.settings.mic_allow {
        ui.add_space(4.0);
        banner(ui, Tone::Warn, |ui| {
            ui.add(egui::Label::new(MIC_DEFAULT_OUTPUT_WARN).wrap());
        });
    }
}

/// 设置里的“麦克风”：控制远程电脑时用哪个麦克风；允许控制本机时允不允许对方用麦克风、用哪个虚拟麦克风设备。
fn mic_fields(ui: &mut Ui, st: &CoreState, draft: &mut Settings) {
    let p = palette(ui);
    label_heavy(ui, "麦克风", 16.0);
    ui.add_space(4.0);
    muted(ui, "控制远程电脑时，用本机的哪个麦克风");
    let follow = "跟随系统默认".to_string();
    let shown = if draft.mic_input.trim().is_empty() {
        match st
            .audio_devices
            .as_ref()
            .and_then(|d| d.default_input.clone())
        {
            Some(d) => format!("{follow}（现在是 {d}）"),
            None => follow.clone(),
        }
    } else {
        draft.mic_input.clone()
    };
    egui::ComboBox::from_id_salt("mic-input")
        .selected_text(shown)
        .width(ui.available_width().min(360.0))
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut draft.mic_input, String::new(), follow);
            if let Some(d) = &st.audio_devices {
                for n in &d.inputs {
                    ui.selectable_value(&mut draft.mic_input, n.clone(), n);
                }
            }
        });
    if st
        .audio_devices
        .as_ref()
        .is_some_and(|d| d.inputs.is_empty())
    {
        muted(ui, "这台电脑上没有找到麦克风。");
    }
    note(ui, MIC_CONTROLLER_NOTE);
    ui.add_space(8.0);
    ui.checkbox(&mut draft.mic_allow, "允许控制本机时，允许对方使用麦克风");
    let m = &st.host.mic;
    // 设备找得怎样：用设置页打开时刚列出的设备按输入框里的名字算（还没保存也能看到效果）。
    let found = st.audio_devices.as_ref().map(|d| {
        vv_agent::mic::device::pick_cable(&d.outputs, Some(&draft.mic_output))
            .map(|i| d.outputs[i].clone())
    });
    let found = found.unwrap_or_else(|| m.device.clone());
    match &found {
        Some(d) => {
            ui.add(
                egui::Label::new(RichText::new(format!("已找到虚拟麦克风设备：{d}")).color(p.ok))
                    .wrap(),
            );
        }
        None => {
            ui.add(
                egui::Label::new(
                    RichText::new("没有找到虚拟麦克风设备，对方现在用不了麦克风。").color(p.warn),
                )
                .wrap(),
            );
            note(ui, platform::MIC_CABLE_HELP);
        }
    }
    let is_default = match (&found, st.audio_devices.as_ref()) {
        (Some(f), Some(d)) => {
            vv_agent::mic::device::is_default_output(f, d.default_output.as_deref())
        }
        _ => m.default_output,
    };
    if is_default {
        banner(ui, Tone::Warn, |ui| {
            ui.add(egui::Label::new(MIC_DEFAULT_OUTPUT_WARN).wrap());
        });
    }
    ui.add_space(4.0);
    muted(ui, "虚拟麦克风设备名（一般留空，自动识别）");
    let w = ui.available_width();
    field(ui, &mut draft.mic_output, "例如 CABLE Input", w, false);
    note(ui, MIC_HOST_NOTE);
}

/// 把 Mbps 换成普通人熟悉的“MB/秒”，例如 8 Mbps → “1 MB/秒”，2 Mbps → “0.25 MB/秒”。
pub(crate) fn mbps_as_mb_per_sec(m: u32) -> String {
    let v = format!("{:.2}", f64::from(m) / 8.0);
    let v = v.trim_end_matches('0').trim_end_matches('.');
    format!("{v} MB/秒")
}

pub const FILES_NOTE: &str = "远程控制连着时，两台电脑可以互相发文件（点“发送文件”，或把文件拖进 vv远程 的窗口）。已配对的设备发来的文件会直接收下，不逐个询问；收到的文件只保存，不会自动打开。关掉后对方不能给你发文件。";
pub const FILES_RELAY_NOTE: &str = "直连时不限速。经服务器中转时，传文件会消耗服务器的流量，所以默认限一下速度；切到直连后自动不限。";

/// 截图模式：设置页滚到“剪贴板”那一栏。
pub(crate) const SCROLL_TO_CLIPBOARD: f32 = 1.0;
/// 截图模式：设置页滚到“本机”那一节（`scroll_to` 取这个值；比 [`SCROLL_TO_CLIPBOARD`] 小，不会被当成“滚到底部”）。
pub(crate) const SCROLL_TO_LOCAL: f32 = 0.5;
/// 截图模式：设置页滚到“麦克风”那一栏（同样比 [`SCROLL_TO_CLIPBOARD`] 小）。
pub(crate) const SCROLL_TO_MIC: f32 = 0.75;
/// 截图模式：设置页滚动到“副屏”那一节。
pub(crate) const SCROLL_TO_EXTEND: f32 = 0.76;
pub const MIC_CONTROLLER_NOTE: &str = "连上之后，在“正在控制”的卡片上打开麦克风，你说的话就会进到对方电脑的麦克风里（对方电脑要有虚拟麦克风设备）。每次连接默认关着。这台电脑没有回声消除，建议戴耳机，免得对方听到回声。";
pub const MIC_HOST_NOTE: &str = "对方打开麦克风时，vv远程 把对方的声音放进上面这个设备；本机的会议、语音软件里把麦克风选成它的另一头（VB-CABLE 是“CABLE Output”，BlackHole 就是“BlackHole 2ch”）。vv远程 不会把对方的声音放到扬声器里。认不出你装的设备时，把它的名字（播放设备里显示的）填在这里。";
pub const MIC_DEFAULT_OUTPUT_WARN: &str = "虚拟麦克风设备现在是系统的默认播放设备：电脑的所有声音都会进到这个“麦克风”里，扬声器也没有声音了。请在系统的声音设置里把默认播放设备改回扬声器或耳机。";
pub const CLIPBOARD_NOTE: &str = "远程控制时，在一台电脑上复制的文字，可以在另一台电脑上直接粘贴。只传文字（最多 1 MB），图片和文件不传；密码管理器里复制的密码不传。两台电脑都打开这一项才会同步。";
pub const CLIPBOARD_MAC_NOTE: &str =
    "Mac 第一次同步时，系统可能会询问是否允许 vv远程 读取剪贴板（粘贴），请选“允许”。";
/// Mac 当被控端时，卡片上折叠着的一行；点开是 [`MAC_HOST_NOTE`]。
pub const MAC_HOST_HELP_TITLE: &str = "对方点不了、打不了字？";
/// Sunshine 没有“辅助功能”权限时系统不报错、Sunshine 也不记日志（它移动指针用的接口不需要权限，点击和键盘用的需要），
/// 程序没法自己发现，所以只能说“多半是”，把办法放在这里。
pub const MAC_HOST_NOTE: &str = "如果对方能看到画面、鼠标指针也会动，但点不了、打不了字，多半是这台 Mac 还没有允许画面服务 Sunshine 控制电脑。请点下面的“打开‘辅助功能’设置”，把列表里的 Sunshine 打开（列表里没有时，点“在访达中显示 Sunshine”，把它拖进列表），然后把“允许控制本机”关掉再打开一次。";
/// Mac 当被控端时一直显示的一句。
pub const MAC_HOST_SLEEP_NOTE: &str = "Mac 锁屏或睡眠后，对方看不到画面。";

/// Mac 上给画面服务开权限用的几个按钮：打开系统设置里对应的页面、在访达里找到 Sunshine。
fn privacy_buttons(ui: &mut Ui) {
    ui.horizontal_wrapped(|ui| {
        if small_action(ui, "打开“辅助功能”设置").clicked() {
            platform::open_privacy_settings(platform::PrivacyPane::Accessibility);
        }
        if small_action(ui, "打开“录屏”设置").clicked() {
            platform::open_privacy_settings(platform::PrivacyPane::ScreenCapture);
        }
        if let Some(app) = platform::installed_host_service()
            && small_action(ui, "在访达中显示 Sunshine")
                .on_hover_text("把它拖进系统设置的权限列表里")
                .clicked()
        {
            platform::reveal_file(&app);
        }
    });
}

pub const ADMIN_NOTE: &str = "对方控制不了需要管理员权限的窗口（例如任务管理器）时，主界面会提示，可以点“以管理员身份重新启动”。这样每次都要在这台电脑上点一次权限确认；权限确认框和锁屏仍然控制不了；开机自启时不会自动以管理员身份运行。想让这些情况都能远程操作，请重新运行 vv远程 的安装程序，选“完整安装”。";
pub const MAC_SHORTCUTS_NOTE: &str = "对方是 Windows 电脑时，Command 当作 Ctrl，Control 当作 Windows 徽标键。远程窗口在前面时，Command+Tab 这类系统快捷键会发给远程电脑；切换远程电脑上的窗口用 Option+Tab。想回到这台 Mac，用鼠标点别的窗口，或按 Control+Option+Shift+Z。";

fn step_text(phase: &CtlPhase) -> String {
    match phase {
        CtlPhase::Connecting { step, .. } => step.clone(),
        CtlPhase::NeedPairingCode { .. } => "等待输入配对码…".into(),
        _ => String::new(),
    }
}

fn stat_tile(ui: &mut Ui, title: &str, value: &str) {
    let p = palette(ui);
    egui::Frame::NONE
        .fill(p.field)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).small().color(p.muted));
            ui.label(RichText::new(value).font(heavy(16.0)).color(p.text));
        });
}

// ---------------------------------------------------------------- 对话框

impl VvApp {
    fn dialogs(&mut self, ctx: &Context, st: &CoreState) {
        if let CtlPhase::NeedPairingCode {
            device_code,
            name,
            message,
        } = &st.ctl.phase
            && self.page == Page::Home
        {
            self.pairing_dialog(ctx, device_code, name.as_deref(), message.as_deref());
        }
        if let Some((code, mut name)) = self.rename.clone() {
            let mut close = false;
            Modal::new(Id::unique("rename")).show(ctx, |ui| {
                ui.set_width(300.0);
                label_heavy(ui, "重命名", 18.0);
                muted(ui, &format!("设备码 {}", vv_proto::format_code(&code)));
                ui.add_space(4.0);
                let w = ui.available_width();
                field(ui, &mut name, "名称", w, false);
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, "保存", true, 72.0).clicked() {
                        let (c2, n2) = (code.clone(), name.clone());
                        self.act(|c| c.rename_host(&c2, &n2));
                        close = true;
                    }
                    if secondary(ui, "取消").clicked() {
                        close = true;
                    }
                });
            });
            self.rename = if close { None } else { Some((code, name)) };
        }
        if let Some((code, name)) = self.forget_confirm.clone() {
            let mut close = false;
            Modal::new(Id::unique("forget")).show(ctx, |ui| {
                ui.set_width(300.0);
                label_heavy(ui, &format!("忘记「{name}」？"), 18.0);
                note(
                    ui,
                    "这台电脑会从“最近连接”里移除，下次连接时需要重新输入对方的配对码。",
                );
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if danger(ui, "忘记", 72.0).clicked() {
                        self.act(|c| c.forget_host(&code));
                        close = true;
                    }
                    if secondary(ui, "取消").clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.forget_confirm = None;
            }
        }
        if self.confirm_builtin_off {
            Modal::new(Id::unique("builtin-off")).show(ctx, |ui| {
                ui.set_width(320.0);
                label_heavy(ui, "不再把这台电脑当服务器？", 18.0);
                note(
                    ui,
                    "关掉后，用这台电脑的连接码加入的其它设备将连不上；这台电脑自己也要另选一个服务器（粘贴别人的连接码，或手动填写）。",
                );
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if danger(ui, "关掉", 72.0).clicked() {
                        let mut r = None;
                        self.act(|c| r = Some(c.set_builtin_server(false)));
                        if let Some(Err(e)) = r {
                            self.toast(&e);
                        } else {
                            self.toast("这台电脑不再当服务器了，请另选一个服务器");
                        }
                        let now = self.current_settings(st);
                        if let Some(d) = self.draft.as_mut() {
                            server::sync_server_fields(d, &now);
                        }
                        self.server_choice = Some(server::ServerChoice::JoinCode);
                        self.confirm_builtin_off = false;
                    }
                    if secondary(ui, "取消").clicked() {
                        self.confirm_builtin_off = false;
                    }
                });
            });
        }
        if self.close_dialog == CloseDialog::Asking {
            Modal::new(Id::unique("close")).show(ctx, |ui| {
                ui.set_width(320.0);
                label_heavy(ui, "关闭 vv远程？", 18.0);
                note(
                    ui,
                    if cfg!(target_os = "macos") {
                        "“允许控制本机”或远程控制正在进行。可以让 vv远程 在后台继续运行（窗口最小化到程序坞），也可以完全退出。"
                    } else {
                        "“允许控制本机”或远程控制正在进行。可以让 vv远程 在后台继续运行（窗口最小化到任务栏），也可以完全退出。"
                    },
                );
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, "在后台运行", true, 0.0).clicked() {
                        self.close_dialog = CloseDialog::Hidden;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                    if danger(ui, "退出", 0.0).clicked() {
                        self.close_dialog = CloseDialog::Hidden;
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if secondary(ui, "取消").clicked() {
                        self.close_dialog = CloseDialog::Hidden;
                    }
                });
            });
        }
    }

    fn pairing_dialog(
        &mut self,
        ctx: &Context,
        device_code: &str,
        name: Option<&str>,
        message: Option<&str>,
    ) {
        Modal::new(Id::unique("pairing")).show(ctx, |ui| {
            ui.set_width(320.0);
            label_heavy(ui, "第一次连接这台电脑", 18.0);
            let who = name
                .map(str::to_string)
                .unwrap_or_else(|| vv_proto::format_code(device_code));
            note(
                ui,
                &format!(
                    "请输入「{who}」屏幕上显示的 6 位配对码。配对成功后，以后连接这台电脑就不再需要配对码。"
                ),
            );
            ui.add_space(6.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.pairing_input)
                    .hint_text("6 位配对码")
                    .font(heavy(26.0))
                    .char_limit(7)
                    .align(egui::Align2::CENTER_CENTER)
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(10, 8)),
            );
            if resp.changed() {
                self.pairing_input.retain(|c| c.is_ascii_digit() || c == ' ');
            }
            if let Some(m) = message {
                ui.add_space(4.0);
                banner(ui, Tone::Danger, |ui| {
                    ui.add(egui::Label::new(RichText::new(m).small()).wrap());
                });
            }
            let valid = vv_agent::normalize_pairing_code(&self.pairing_input).is_some();
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if (primary(ui, "确定", valid, 80.0).clicked() || (enter && valid))
                    && let Some(c) = vv_agent::normalize_pairing_code(&self.pairing_input)
                {
                    self.act(|core| core.submit_pairing_code(&c));
                    self.pairing_input.clear();
                }
                if secondary(ui, "取消").clicked() {
                    self.pairing_input.clear();
                    self.act(|c| c.disconnect());
                }
            });
        });
    }
}

// ---------------------------------------------------------------- 设置

impl VvApp {
    fn settings_page(&mut self, ui: &mut Ui, st: &CoreState) {
        self.top_bar(ui, st, "设置", true);
        // 开着这一页去装虚拟音频设备的，装好后这里自己会变。
        if self.core.is_some()
            && self
                .last_audio_refresh
                .is_none_or(|t| t.elapsed() >= AUDIO_REFRESH)
        {
            self.last_audio_refresh = Some(Instant::now());
            self.act(|c| c.refresh_audio_devices());
        }
        let mut draft = self.draft.clone().unwrap_or_else(|| st.settings.clone());
        let mut save = false;
        let mut cancel = false;
        let scroll_bottom = self.scroll_to.is_some_and(|v| v > SCROLL_TO_CLIPBOARD);
        let scroll_local = self.scroll_to == Some(SCROLL_TO_LOCAL);
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.scroll_to.is_some_and(|v| v <= 0.0) {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                card(ui, |ui| {
                    label_heavy(ui, "服务器", 16.0);
                    ui.add_space(4.0);
                    self.server_section(ui, st, &mut draft, false);
                });
                ui.add_space(10.0);
                if scroll_local {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                card(ui, |ui| {
                    label_heavy(ui, "本机", 16.0);
                    ui.add_space(4.0);
                    muted(ui, "本机名称（连接时对方看到的名字）");
                    let w = ui.available_width();
                    field(
                        ui,
                        &mut draft.device_name,
                        &platform::computer_name(),
                        w,
                        false,
                    );
                    ui.add_space(4.0);
                    ui.checkbox(&mut draft.autostart, "开机后自动启动 vv远程");
                    if st.host_service.is_some() {
                        note(
                            ui,
                            "“允许控制本机”由后台服务负责，开机后不用登录就会运行。这一项只决定登录后要不要自动打开 vv远程 的窗口。",
                        );
                    }
                    ui.checkbox(&mut draft.start_minimized, "自动启动时不弹出窗口（最小化）");
                    ui.add_space(4.0);
                    self.update_settings(ui, st, &mut draft);
                });
                ui.add_space(10.0);
                card(ui, |ui| {
                    label_heavy(ui, "画质（控制远程电脑时）", 16.0);
                    ui.add_space(4.0);
                    stream_fields(ui, &mut draft);
                    ui.add_space(4.0);
                    ui.checkbox(&mut draft.auto_lower_quality, "线路变差时自动降低画质");
                    note(
                        ui,
                        "串流中线路持续拥堵时，自动降低画质并重新打开远程画面（每次连接最多两次，不会自动调高）。不勾选时只提示。",
                    );
                });
                ui.add_space(10.0);
                if self.scroll_to == Some(SCROLL_TO_CLIPBOARD) {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                card(ui, |ui| {
                    label_heavy(ui, "剪贴板", 16.0);
                    ui.add_space(4.0);
                    ui.checkbox(&mut draft.clipboard_sync, "同步剪贴板文字");
                    note(ui, CLIPBOARD_NOTE);
                    if cfg!(target_os = "macos") {
                        note(ui, CLIPBOARD_MAC_NOTE);
                    }
                });
                ui.add_space(10.0);
                card(ui, |ui| file_fields(ui, st, &mut draft));
                ui.add_space(10.0);
                if self.scroll_to == Some(SCROLL_TO_MIC) {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                card(ui, |ui| mic_fields(ui, st, &mut draft));
                ui.add_space(10.0);
                if self.scroll_to == Some(SCROLL_TO_EXTEND) {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                card(ui, |ui| extend_fields(ui, st));
                if st.admin.can_relaunch {
                    ui.add_space(10.0);
                    card(ui, |ui| {
                        label_heavy(ui, "管理员权限", 16.0);
                        ui.add_space(4.0);
                        if st.admin.running_as_admin {
                            muted(ui, "现在正以管理员身份运行。");
                        }
                        note(ui, ADMIN_NOTE);
                    });
                }
                if cfg!(target_os = "macos") {
                    ui.add_space(10.0);
                    card(ui, |ui| {
                        label_heavy(ui, "键盘（控制远程电脑时）", 16.0);
                        ui.add_space(4.0);
                        ui.checkbox(&mut draft.mac_shortcuts, "按 Mac 的习惯使用快捷键");
                        note(ui, MAC_SHORTCUTS_NOTE);
                    });
                }
                ui.add_space(10.0);
                card(ui, |ui| {
                    egui::CollapsingHeader::new(
                        RichText::new("程序位置（一般不用改）").font(heavy(15.0)),
                    )
                    .default_open(false)
                    .show(ui, |ui| {
                        let w = ui.available_width();
                        muted(ui, "画面服务 Sunshine（允许控制本机时使用）");
                        field(
                            ui,
                            &mut draft.sunshine_path,
                            &platform::default_sunshine_path().display().to_string(),
                            w,
                            false,
                        );
                        muted(ui, "画面客户端 Moonlight（控制远程电脑时使用）");
                        field(
                            ui,
                            &mut draft.moonlight_path,
                            &platform::default_moonlight_path().display().to_string(),
                            w,
                            false,
                        );
                        note(ui, "留空表示使用 vv远程 自带的程序。");
                    });
                });
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    save = primary(ui, "保存", true, 96.0).clicked();
                    cancel = secondary(ui, "取消").clicked();
                });
                ui.add_space(8.0);
                if scroll_bottom {
                    ui.scroll_to_cursor(Some(Align::BOTTOM));
                }
            });
        if cancel {
            self.page = Page::Home;
            self.draft = None;
            return;
        }
        if save {
            // 服务器：本机当服务器、用了连接码（立刻生效的操作）时以核心里最新的为准；手动填写时按输入框。
            let mut joined = false;
            match server::before_save(
                self.server_choice(&draft),
                &self.join_input,
                self.current_settings(st).builtin_server.enabled,
            ) {
                server::BeforeSave::Ready => {}
                server::BeforeSave::Stay(why) => {
                    self.toast(&why);
                    self.draft = Some(draft);
                    return;
                }
                server::BeforeSave::ApplyJoinCode => {
                    let text = self.join_input.clone();
                    let mut r = None;
                    self.act(|c| r = Some(c.apply_join_code(&text)));
                    if let Some(Err(e)) = r {
                        self.toast(&format!("还没有保存：{e}"));
                        self.draft = Some(draft);
                        return;
                    }
                    self.join_input.clear();
                    joined = true;
                }
            }
            let now = self.current_settings(st);
            draft.keep_runtime_fields(&now);
            let manual = self.server_choice(&draft) == server::ServerChoice::Manual
                && !now.builtin_server.enabled;
            if !manual {
                server::sync_server_fields(&mut draft, &now);
            } else if server::manual_server_changed(&draft, &now) {
                let one = settings::normalize_server(&draft.server);
                draft.set_servers(&[one]);
                draft.server_name.clear();
            } else {
                draft.server = now.server.clone();
                draft.server_candidates = now.server_candidates.clone();
            }
            draft.builtin_server = now.builtin_server.clone();
            draft.access_key = draft.access_key.trim().to_string();
            draft.device_name = draft.device_name.trim().to_string();
            let server_changed = draft.servers() != now.servers()
                || draft.access_key != now.access_key
                || draft.device_name != now.device_name;
            let mut autostart_error = None;
            if draft.autostart != st.settings.autostart
                && let Err(e) = platform::set_autostart(draft.autostart)
            {
                tracing::warn!("设置开机自启失败：{e}");
                autostart_error = Some(e.to_string());
                draft.autostart = st.settings.autostart;
            }
            let host_on = matches!(st.host.phase, HostPhase::Running | HostPhase::Starting(_));
            let draft2 = draft.clone();
            let mut err = None;
            self.act(|c| err = c.save_settings(draft2).err());
            match err {
                Some(e) => self.toast(&e),
                None => self.toast(&saved_text(
                    joined,
                    server_changed,
                    host_on,
                    !st.host.connected.is_empty(),
                    autostart_error.as_deref(),
                )),
            }
            self.page = Page::Home;
            self.draft = None;
            return;
        }
        self.draft = Some(draft);
    }

    /// 设置里的“自动检查新版本”开关、“现在检查”按钮和结果。
    fn update_settings(&mut self, ui: &mut Ui, st: &CoreState, draft: &mut Settings) {
        ui.checkbox(&mut draft.auto_check_update, "自动检查新版本");
        ui.horizontal_wrapped(|ui| {
            let checking = matches!(st.update.check, Some(UpdateCheck::Checking));
            if checking {
                let p = palette(ui);
                ui.add(egui::Spinner::new().size(14.0).color(p.accent));
            } else if small_action(ui, "现在检查").clicked() {
                self.act(|c| c.check_update_now());
            }
            match &st.update.check {
                Some(c) => {
                    muted(ui, &c.text());
                }
                None => {
                    muted(
                        ui,
                        &format!("当前版本 {}", crate::core::update::current_version()),
                    );
                }
            }
        });
        note(
            ui,
            "只是去取一个公开的小文件，看看有没有新版本，不发送任何信息；有新版本时只提醒，不会自动下载安装。",
        );
    }

    fn server_fields(&mut self, ui: &mut Ui, st: &CoreState, draft: &mut Settings) {
        let p = palette(ui);
        let w = ui.available_width();
        muted(ui, "服务器地址");
        let before = draft.server.clone();
        if field(
            ui,
            &mut draft.server,
            "例如 http://203.0.113.5:7843",
            w,
            false,
        )
        .changed()
            && let Some(code) = server::take_join_code_from_field(&mut draft.server, &before)
        {
            // 把连接码粘进了地址框：改到“我有连接码”那一项。
            self.join_input = code;
            self.server_choice = Some(server::ServerChoice::JoinCode);
            self.toast("这是一个连接码，已经放到“我有连接码”里了");
        }
        ui.add_space(2.0);
        muted(ui, "访问密钥（服务器设置了才需要填）");
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 64.0).max(100.0);
            field(ui, &mut draft.access_key, "没有可以不填", w, !self.show_key);
            ui.checkbox(&mut self.show_key, "显示");
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if secondary(ui, "测试连接").clicked() {
                // 地址没改时把所有候选地址都试一遍；改了只试新填的。
                let list = if server::manual_server_changed(draft, &st.settings) {
                    vec![draft.server.clone()]
                } else {
                    st.settings.servers()
                };
                let k = draft.access_key.clone();
                self.act(|c| c.test_server(&list, &k));
            }
            if let Some(ServerTest::Testing) = &st.server_test {
                ui.add(egui::Spinner::new().size(14.0).color(p.accent));
                muted(ui, "正在测试…");
            }
        });
        server::server_test_line(ui, st);
    }

    fn setup_page(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        let mut draft = self.draft.clone().unwrap_or_else(|| st.settings.clone());
        let mut done = false;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 截图模式：0 表示滚到最上面。
                if self.scroll_to.is_some_and(|v| v <= 0.0) {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                ui.add_space(18.0);
                ui.label(
                    RichText::new("欢迎使用 vv远程")
                        .font(heavy(26.0))
                        .color(p.text),
                );
                ui.add_space(6.0);
                ui.add(
                egui::Label::new(
                    RichText::new(
                        "两台设备要通过一台“服务器”互相找到。vv远程 没有公共服务器，请选一种方式：",
                    )
                    .color(p.text),
                )
                .wrap(),
            );
                ui.add_space(10.0);
                card(ui, |ui| {
                    self.server_section(ui, st, &mut draft, true);
                });
                ui.add_space(10.0);
                card(ui, |ui| {
                    muted(ui, "本机名称（连接时对方看到的名字）");
                    let w = ui.available_width();
                    field(
                        ui,
                        &mut draft.device_name,
                        &platform::computer_name(),
                        w,
                        false,
                    );
                });
                ui.add_space(14.0);
                let ready = match self.server_choice(&draft) {
                    server::ServerChoice::JoinCode => {
                        vv_proto::joincode::decode(&self.join_input).is_ok()
                    }
                    server::ServerChoice::ThisComputer => true,
                    server::ServerChoice::Manual => !draft.server.trim().is_empty(),
                };
                let w = ui.available_width();
                done = primary(ui, "开始使用", ready, w).clicked();
            });
        if done {
            let choice = self.server_choice(&draft);
            draft.access_key = draft.access_key.trim().to_string();
            draft.device_name = draft.device_name.trim().to_string();
            draft.keep_runtime_fields(&self.current_settings(st));
            draft.setup_done = true;
            match choice {
                server::ServerChoice::JoinCode => {
                    if let Ok(c) = vv_proto::joincode::decode(&self.join_input) {
                        crate::core::builtin_server::apply_join_code(&mut draft, &c);
                    }
                }
                server::ServerChoice::Manual => {
                    let one = settings::normalize_server(&draft.server);
                    draft.set_servers(&[one]);
                    draft.server_name.clear();
                }
                server::ServerChoice::ThisComputer => {}
            }
            let mut err = None;
            self.act(|c| err = c.save_settings(draft.clone()).err());
            if err.is_none() && choice == server::ServerChoice::ThisComputer {
                self.act(|c| err = c.set_builtin_server(true).err());
            }
            if let Some(e) = err {
                self.toast(&e);
            } else {
                self.join_input.clear();
                self.page = Page::Home;
                self.draft = None;
                return;
            }
        }
        self.draft = Some(draft);
    }

    fn trusted_page(&mut self, ui: &mut Ui, st: &CoreState) {
        let p = palette(ui);
        self.top_bar(ui, st, "已信任的设备", true);
        note(
            ui,
            "这些设备以后连接本机不需要配对码。移除后，对方需要重新输入配对码才能连接；正在连接的会被立即断开。",
        );
        ui.add_space(8.0);
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if st.host.trusted.is_empty() {
                    card(ui, |ui| {
                        muted(ui, "还没有信任的设备");
                    });
                }
                for d in &st.host.trusted {
                    card(ui, |ui| {
                        row(
                            ui,
                            |ui| {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.label(
                                        RichText::new(&d.name).font(heavy(15.0)).color(p.text),
                                    );
                                    let online =
                                        st.host.connected.iter().any(|c| c.peer_id == d.peer_id);
                                    muted(
                                        ui,
                                        &format!(
                                            "{}配对{}",
                                            ago(d.paired_at),
                                            if online { " · 正在连接" } else { "" }
                                        ),
                                    );
                                });
                            },
                            |ui| {
                                if danger(ui, "移除", 0.0).clicked() {
                                    let id = d.peer_id.clone();
                                    self.act(|c| c.revoke(&id));
                                }
                            },
                        );
                    });
                    ui.add_space(8.0);
                }
            });
    }
}

/// 设置页打开期间多久重新列一次本机的声音设备。
const AUDIO_REFRESH: Duration = Duration::from_secs(5);

/// 保存设置之后的一句话。
fn saved_text(
    joined: bool,
    host_input_changed: bool,
    host_on: bool,
    someone_connected: bool,
    autostart_error: Option<&str>,
) -> String {
    let mut t = String::from(if joined {
        "已保存，并改用了连接码里的服务器"
    } else {
        "已保存"
    });
    if host_input_changed && host_on {
        t.push_str(if someone_connected {
            "。现在有设备正在控制本机，关掉再打开“允许控制本机”后，新的设置才生效"
        } else {
            "，正在按新的设置重新打开“允许控制本机”"
        });
    }
    if let Some(e) = autostart_error {
        t.push_str(&format!("。但没能设置开机自启：{e}"));
    }
    t
}

fn stream_fields(ui: &mut Ui, draft: &mut Settings) {
    let s = &mut draft.stream;
    // 自动码率的最高值还是按分辨率和帧率的默认值时，跟着分辨率和帧率一起变。
    let follows_default = s.bitrate
        == BitrateMode::Auto {
            max_mbps: StreamSettings::default_bitrate_mbps(s.resolution, s.fps),
        };
    let before = (s.resolution, s.fps);
    egui::Grid::new("stream")
        .num_columns(2)
        .spacing([12.0, 10.0])
        .show(ui, |ui| {
            ui.label("分辨率");
            egui::ComboBox::from_id_salt("res")
                .selected_text(s.resolution.label())
                .width(150.0)
                .show_ui(ui, |ui| {
                    for r in Resolution::ALL {
                        ui.selectable_value(&mut s.resolution, r, r.label());
                    }
                });
            ui.end_row();
            ui.label("帧率");
            egui::ComboBox::from_id_salt("fps")
                .selected_text(format!("{} 帧/秒", s.fps))
                .width(150.0)
                .show_ui(ui, |ui| {
                    for f in FPS_CHOICES {
                        ui.selectable_value(&mut s.fps, f, format!("{f} 帧/秒"));
                    }
                });
            ui.end_row();
            ui.label("码率");
            ui.horizontal(|ui| {
                let limit = s.limit_mbps();
                let mut auto = s.is_auto();
                if ui.radio(auto, "自动").clicked() && !auto {
                    auto = true;
                    s.bitrate = BitrateMode::Auto { max_mbps: limit };
                }
                if ui.radio(!auto, "固定").clicked() && auto {
                    s.bitrate = BitrateMode::Fixed { mbps: limit };
                }
            });
            ui.end_row();
            ui.label(if s.is_auto() {
                "最高码率"
            } else {
                "固定码率"
            });
            let mut v = s.limit_mbps();
            if ui
                .add(egui::DragValue::new(&mut v).range(1..=300).suffix(" Mbps"))
                .changed()
            {
                s.bitrate = match s.bitrate {
                    BitrateMode::Auto { .. } => BitrateMode::Auto { max_mbps: v },
                    BitrateMode::Fixed { .. } => BitrateMode::Fixed { mbps: v },
                };
            }
            ui.end_row();
            ui.label("显示方式");
            egui::ComboBox::from_id_salt("mode")
                .selected_text(s.display_mode.label())
                .width(150.0)
                .show_ui(ui, |ui| {
                    for m in DisplayMode::ALL {
                        ui.selectable_value(&mut s.display_mode, m, m.label());
                    }
                });
            ui.end_row();
        });
    if follows_default && before != (s.resolution, s.fps) {
        s.bitrate = BitrateMode::Auto {
            max_mbps: StreamSettings::default_bitrate_mbps(s.resolution, s.fps),
        };
    }
    note(
        ui,
        "码率越高画面越清晰，但需要更快的网络。选“自动”时，每次连接先花一两秒测一下线路，找出不丢数据的最高速度，按它留出余量选码率（不超过最高码率）；线路窄或容易丢数据时还会自动降低分辨率和帧率。选“固定”时总用设定的码率，线路带不动时会提醒。",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_time_depends_on_length() {
        assert!((toast_secs("已复制") - 2.74).abs() < 0.001);
        assert!(toast_secs(&"字".repeat(40)) > 5.0);
        assert_eq!(toast_secs(&"字".repeat(500)), 10.0);
    }

    /// 保存之后的话：自启没设成时说得出来；换服务器时说清会不会自动生效。
    #[test]
    fn saved_texts() {
        assert_eq!(saved_text(false, false, true, true, None), "已保存");
        assert_eq!(saved_text(false, true, false, false, None), "已保存");
        assert!(saved_text(false, true, true, false, None).contains("正在按新的设置重新打开"));
        assert!(saved_text(false, true, true, true, None).contains("有设备正在控制本机"));
        let t = saved_text(false, false, false, false, Some("请先拖进应用程序"));
        assert_eq!(t, "已保存。但没能设置开机自启：请先拖进应用程序");
        assert!(saved_text(true, false, false, false, None).contains("连接码里的服务器"));
    }
}
