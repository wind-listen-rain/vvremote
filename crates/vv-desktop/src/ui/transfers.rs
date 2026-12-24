//! 文件互传的界面：“发送文件”按钮、传输列表、经中转时的确认框、拖进窗口的文件、收到文件时提醒用户。

use std::time::Duration;

use eframe::egui::{self, Align, Context, Id, Layout, Modal, RichText, Ui};
use vv_agent::transfer::human_bytes;
use vv_agent::{Direction, TransferInfo, TransferState};

use super::theme::{heavy, palette};
use super::widgets::*;
use super::{VvApp, label_heavy};
use crate::core::state::{CoreState, CtlPhase};
use crate::platform;

/// “发送文件”为什么点不了（`None` 表示可以点）。
fn send_block(st: &CoreState, peer_id: &str) -> Option<&'static str> {
    match st.transfers.peers.iter().find(|p| p.peer_id == peer_id) {
        None => Some("对方的 vv远程 版本较旧，不能互传文件，请对方更新到新版本"),
        Some(p) if !p.accepts => Some("对方关闭了“允许接收文件”"),
        Some(_) => None,
    }
}

/// 预计剩余时间的说法。
fn eta_text(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("还要约 {} 秒", s.max(1)),
        60..=3599 => format!("还要约 {} 分钟", s.div_ceil(60)),
        _ => format!("还要约 {:.1} 小时", s as f64 / 3600.0),
    }
}

/// 一行状态说明。
fn status_text(t: &TransferInfo) -> String {
    let size = human_bytes(t.size);
    match &t.state {
        TransferState::Queued => format!("排队中 · {size}"),
        TransferState::Waiting(w) => w.clone(),
        TransferState::Checking => "正在核对上次已经传过的部分…".into(),
        TransferState::Running => {
            let mut s = format!("{} / {size}", human_bytes(t.done));
            if t.speed > 1.0 {
                s.push_str(&format!(" · {}/秒", human_bytes(t.speed as u64)));
            }
            if let Some(e) = t.eta {
                s.push_str(&format!(" · {}", eta_text(e)));
            }
            if t.relayed {
                s.push_str(" · 经服务器中转");
            }
            s
        }
        TransferState::Done => match t.direction {
            Direction::Receive => format!("已收好 · {size}"),
            Direction::Send => format!("已发送 · {size}"),
        },
        TransferState::Failed(why) => why.clone(),
        TransferState::Cancelled { by_peer: true } => "对方取消了".into(),
        TransferState::Cancelled { by_peer: false } => "已取消".into(),
    }
}

impl VvApp {
    /// “发送文件”按钮：点了弹系统的选文件对话框，选好就发给 `peer_id`。对方不能收时按钮不可用，鼠标停在上面说明原因。
    pub(super) fn send_button(&mut self, ui: &mut Ui, st: &CoreState, peer_id: &str, width: f32) {
        let block = send_block(st, peer_id);
        let r = ui.add_enabled_ui(block.is_none(), |ui| {
            primary(ui, "发送文件", block.is_none(), width)
        });
        let resp = r.inner;
        let resp = match block {
            Some(why) => resp.on_disabled_hover_text(why),
            None => resp.on_hover_text("选择文件发给对方，也可以直接把文件拖进这个窗口"),
        };
        if resp.clicked()
            && block.is_none()
            && let Some(files) = platform::pick_files("选择要发送的文件")
        {
            let id = peer_id.to_string();
            self.act(|c| c.request_send(&id, files));
        }
    }

    /// 传输列表：每个文件一行。没有传过文件时不显示。
    pub(super) fn transfer_list(&mut self, ui: &mut Ui, st: &CoreState) {
        let items = &st.transfers.items;
        if items.is_empty() {
            return;
        }
        let p = palette(ui);
        let any_finished = items.iter().any(|t| t.state.is_finished());
        card(ui, |ui| {
            card_header(ui, "传输文件", None, |ui| {
                if any_finished && link(ui, "清除已完成").clicked() {
                    self.act(|c| c.clear_finished_transfers());
                }
                if link(ui, "打开接收文件夹").clicked() {
                    self.act(|c| c.open_receive_dir());
                }
            });
            ui.add_space(4.0);
            // 新的在上面。
            for t in items.iter().rev() {
                ui.separator();
                ui.horizontal(|ui| {
                    let arrow = match t.direction {
                        Direction::Send => "↑",
                        Direction::Receive => "↓",
                    };
                    ui.label(RichText::new(arrow).font(heavy(16.0)).color(p.accent));
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let w = ui.available_width();
                        ui.horizontal(|ui| {
                            ui.set_width(w);
                            ui.add(
                                egui::Label::new(RichText::new(&t.name).color(p.text).strong())
                                    .truncate(),
                            );
                        });
                        let who = match t.direction {
                            Direction::Send => format!("发给「{}」", t.peer_name),
                            Direction::Receive => format!("来自「{}」", t.peer_name),
                        };
                        if matches!(t.state, TransferState::Running | TransferState::Checking) {
                            let frac = if t.size == 0 {
                                1.0
                            } else {
                                t.done as f32 / t.size as f32
                            };
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_height(8.0)
                                    .desired_width(w)
                                    .fill(p.accent)
                                    .corner_radius(4),
                            );
                        }
                        let text = format!("{who} · {}", status_text(t));
                        let color = match t.state {
                            TransferState::Failed(_) => p.danger,
                            TransferState::Done => p.ok,
                            _ => p.muted,
                        };
                        ui.add(egui::Label::new(RichText::new(text).color(color).small()).wrap());
                        ui.horizontal(|ui| {
                            let id = t.id;
                            match &t.state {
                                TransferState::Queued
                                | TransferState::Waiting(_)
                                | TransferState::Checking
                                | TransferState::Running => {
                                    if small_action(ui, "取消").clicked() {
                                        self.act(|c| c.cancel_transfer(id));
                                    }
                                }
                                TransferState::Done => {
                                    if t.direction == Direction::Receive
                                        && small_action(ui, "打开所在文件夹").clicked()
                                    {
                                        self.act(|c| c.reveal_transfer(id));
                                    }
                                    if link(ui, "移除").clicked() {
                                        self.act(|c| c.dismiss_transfer(id));
                                    }
                                }
                                TransferState::Failed(_) | TransferState::Cancelled { .. } => {
                                    if t.can_retry() && small_action(ui, "重试").clicked() {
                                        self.act(|c| c.retry_transfer(id));
                                    }
                                    if !t.can_retry() {
                                        muted(ui, "请对方重新发送");
                                    }
                                    if link(ui, "移除").clicked() {
                                        self.act(|c| c.dismiss_transfer(id));
                                    }
                                }
                            }
                        });
                    });
                });
            }
        });
        ui.add_space(10.0);
    }

    /// 经服务器中转时，发送前确认一次。
    pub(super) fn relay_confirm_dialog(&mut self, ctx: &Context, st: &CoreState) {
        let Some(c) = &st.transfers.confirm else {
            return;
        };
        Modal::new(Id::unique("relay-confirm")).show(ctx, |ui| {
            ui.set_width(340.0);
            label_heavy(ui, "经服务器中转发送？", 18.0);
            let total = c.total_bytes;
            let what = if c.files.len() == 1 {
                format!(
                    "「{}」（{}）",
                    c.files[0]
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    human_bytes(total)
                )
            } else {
                format!("{} 个文件（共 {}）", c.files.len(), human_bytes(total))
            };
            note(
                ui,
                &format!("要把{what}发给「{}」。", c.peer_name),
            );
            ui.add_space(2.0);
            banner(ui, Tone::Warn, |ui| {
                ui.add(
                    egui::Label::new(format!(
                        "现在和对方之间经服务器中转。传文件会消耗服务器的流量，速度也受服务器带宽限制{}。",
                        match c.limit_mbps {
                            0 => String::new(),
                            m => format!("（最快约 {}，可在设置里改）", super::mbps_as_mb_per_sec(m)),
                        }
                    ))
                    .wrap(),
                );
            });
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if primary(ui, "发送", true, 72.0).clicked() {
                    self.act(|core| core.confirm_send(true));
                }
                if secondary(ui, "取消").clicked() {
                    self.act(|core| core.confirm_send(false));
                }
            });
        });
    }

    /// 拖进窗口的文件：连着一台能收文件的对方时发给它。拖动经过窗口时给出提示。
    pub(super) fn dropped_files(&mut self, ctx: &Context, st: &CoreState) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let dropped: Vec<std::path::PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| p.is_absolute())
                .collect()
        });
        let target = drop_target(st);
        if hovering {
            let text = match &target {
                Ok((_, name)) => format!("松开鼠标，把文件发给「{name}」"),
                Err(why) => why.to_string(),
            };
            egui::Area::new(Id::unique("drop-hint"))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(ctx, |ui| {
                    card(ui, |ui| {
                        label_heavy(ui, &text, 16.0);
                    });
                });
        }
        if dropped.is_empty() {
            return;
        }
        match target {
            Ok((peer, _)) => self.act(|c| c.request_send(&peer, dropped)),
            Err(why) => self.toast(why),
        }
    }

    /// 收到文件时请系统提醒用户（Windows 任务栏闪烁、Mac 程序坞图标跳动）：用户多半正看着远程画面的窗口。
    /// 在 `logic` 里调用：窗口最小化时 `ui` 不会运行，而那正是最需要提醒的时候。
    pub(super) fn transfer_attention(&mut self, ctx: &Context, attention: u64) {
        if attention != self.attention_seen {
            self.attention_seen = attention;
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
        }
    }

    /// 有文件在传时多刷新几次进度。
    pub(super) fn refresh_while_transferring(&self, ctx: &Context, st: &CoreState) {
        if st
            .transfers
            .items
            .iter()
            .any(|t| matches!(t.state, TransferState::Running | TransferState::Checking))
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

/// 拖进来的文件发给谁：正在控制的那台电脑；否则是唯一一台正在控制本机的设备。
fn drop_target(st: &CoreState) -> Result<(String, String), &'static str> {
    if let (CtlPhase::Connected { host_name, .. }, Some(peer)) = (&st.ctl.phase, &st.ctl.host_peer)
    {
        return match send_block(st, peer) {
            None => Ok((peer.clone(), host_name.clone())),
            Some(why) => Err(why),
        };
    }
    if st.host_service.is_some() && !st.host.connected.is_empty() {
        // 后台服务方式：连着本机的设备由后台进程负责，不能从这里发文件。
        return Err(crate::core::host_ipc::REMOTE_NO_SEND);
    }
    let candidates: Vec<_> = st
        .host
        .connected
        .iter()
        .filter(|c| st.transfers.peers.iter().any(|p| p.peer_id == c.peer_id))
        .collect();
    match candidates.as_slice() {
        [] if st.host.connected.is_empty() => Err("连上对方之后，才能把文件拖进来发送"),
        [] => Err("对方的 vv远程 版本较旧，不能互传文件，请对方更新到新版本"),
        [one] => match send_block(st, &one.peer_id) {
            None => Ok((one.peer_id.clone(), one.name.clone())),
            Some(why) => Err(why),
        },
        _ => Err("有几台设备连着本机，请点要发给的那台旁边的“发送文件”"),
    }
}
