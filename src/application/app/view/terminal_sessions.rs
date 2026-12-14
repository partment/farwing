//! 终端会话页：列出被控端与本机正在跑的 shell，并接到本机终端里。
//!
//! 手机端 UU 打开「终端」时会话会出现在这里；本机也可以自己新建，不必等
//! 远程连接。页面不随本地终端关闭而结束会话。
use super::*;

impl DeviceCenterApp {
    pub(super) fn terminal_sessions_page(&mut self, ui: &mut egui::Ui) {
        use crate::features::host::terminal;
        let sessions = terminal::local_sessions();
        // 这台机器开不了本机 shell（平台没有本机接入，或以 root/SYSTEM 运行）
        // 时，页面照旧列出并结束会话，但不摆出必然失败的新建/打开按钮。
        let local_refusal = terminal::local_unavailable();
        // 被控设置的「允许主控接入本机终端会话」，决定主控能否看到本机开的会话。
        let open_to_controller = self
            .host
            .as_ref()
            .is_some_and(|host| host.terminal_local_allowed());
        // 会话可能在另一头被改名、附着、结束，前台命令也在变，页面每秒刷一次。
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        ui.horizontal(|ui| {
            ui.label(RichText::new("終端機工作階段").size(theme::TITLE).strong());
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if local_refusal.is_none() && ui.add(primary("新增工作階段")).clicked() {
                    match terminal::create_local(None) {
                        Ok(handle) => {
                            if let Err(error) = terminal::open_local_terminal(handle) {
                                self.status = StatusMessage::error(format!("{error:#}"));
                            }
                        }
                        Err(error) => self.status = StatusMessage::error(error.to_string()),
                    }
                }
                if ui
                    .add_enabled(
                        !sessions.is_empty(),
                        crate::ui::controls::secondary("結束全部"),
                    )
                    .clicked()
                {
                    terminal::end_all();
                }
            });
        });
        ui.add_space(4.0);
        let intro = match local_refusal {
            None => {
                "手機版 UU 開啟「終端機」後，shell 會出現在這裡。也可以自己新增一個。\
                 點「在本機開啟」用系統終端機接上，本機鍵盤與手機版操作的是同一個 shell。\
                 關掉本機終端機只會中斷連線這一端，工作階段繼續執行。\
                 本機和主控同時連入時，終端機按兩邊較小的尺寸顯示，較大的一端會留白。"
            }
            Some(_) => "手機版 UU 開啟「終端機」後，shell 會出現在這裡，可以在這裡結束。",
        };
        ui.label(RichText::new(intro).small().color(MUTED));
        if let Some(reason) = local_refusal {
            ui.label(RichText::new(reason).small().color(AMBER));
        } else if open_to_controller {
            ui.label(
                RichText::new("主控能看到並連入你在這裡新增的工作階段，包括螢幕內容和之後的輸入。")
                    .small()
                    .color(AMBER),
            );
        } else {
            ui.label(
                RichText::new(
                    "本機工作階段不對主控開放。要讓主控端連入，到「被控端設定 → 存取權限」\
                     開啟「終端機」下的「允許連入本機的終端機工作階段」。",
                )
                .small()
                .color(MUTED),
            );
        }
        ui.add_space(14.0);
        if sessions.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("現在沒有終端機工作階段").strong());
                ui.label(
                    RichText::new(if local_refusal.is_none() {
                        "點右上角「新增工作階段」，或在手機版連上本機後開啟終端機。"
                    } else {
                        "在手機版連上本機後開啟終端機。"
                    })
                    .small()
                    .color(MUTED),
                );
            });
            return;
        }
        for session in sessions {
            let (state, state_color) = match session.state {
                "running" => ("執行中", GREEN),
                "detached" => ("已分離", MUTED),
                _ => ("已結束", RED),
            };
            crate::ui::controls::section_frame()
                .inner_margin(egui::Margin::symmetric(16, 12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&session.name).strong());
                        ui.label(RichText::new(state).small().color(state_color));
                        if session.opened_here {
                            if session.remote {
                                ui.label(RichText::new("主控已連入").small().color(AMBER));
                            } else if open_to_controller {
                                ui.label(RichText::new("主控可見").small().color(AMBER));
                            } else {
                                ui.label(RichText::new("主控不可見").small().color(MUTED));
                            }
                        } else {
                            ui.label(RichText::new("主控開啟").small().color(MUTED));
                            if session.remote {
                                ui.label(RichText::new("主控已連線").small().color(BLUE));
                            }
                        }
                        if session.local {
                            ui.label(RichText::new("本機已連入").small().color(GREEN));
                        }
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            if local_refusal.is_none()
                                && ui
                                    .add_enabled(
                                        session.state != "exited",
                                        crate::ui::controls::secondary("在本機開啟"),
                                    )
                                    .clicked()
                                && let Err(error) = terminal::open_local_terminal(session.handle)
                            {
                                self.status = StatusMessage::error(format!("{error:#}"));
                            }
                            if ui.add(crate::ui::controls::secondary("結束")).clicked()
                                && !terminal::kill_local(session.handle, session.opened_here)
                            {
                                self.status = StatusMessage::error("工作階段已經不存在");
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} · 編號 {} · 建立於 {}",
                                session.shell,
                                session.handle,
                                stamp(session.created_ms)
                            ))
                            .small()
                            .color(MUTED),
                        );
                        if let Some(foreground) = &session.foreground {
                            ui.label(
                                RichText::new(format!("正在執行 {}", foreground.name))
                                    .small()
                                    .color(AMBER),
                            )
                            .on_hover_text(&foreground.command);
                        } else if session.state != "exited" && terminal::foreground_supported() {
                            ui.label(RichText::new("閒置").small().color(MUTED));
                        }
                    });
                });
            ui.add_space(8.0);
        }
    }
}

/// 毫秒时间戳按本地时区显示，与诊断页的写法一致。
fn stamp(milliseconds: i64) -> String {
    chrono::DateTime::from_timestamp_millis(milliseconds)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "未知".into())
}
