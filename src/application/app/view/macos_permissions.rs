//! Status checks are read-only. The native permission dialogs and the
//! short screen test run only after separate, explicit clicks.
use super::*;
use crate::platform::macos::permissions::{Permission, Status};
use crate::ui::controls;
use std::thread::JoinHandle;

const RECHECK: Duration = Duration::from_secs(3);
type CheckResult = Result<String, String>;
type Grants = [Status; Permission::ALL.len()];

#[derive(Default)]
pub(super) struct ViewState {
    checked: Option<(Instant, Grants)>,
    focused: bool,
    test: Option<JoinHandle<CheckResult>>,
    result: Option<CheckResult>,
    notice: Option<(Instant, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Refresh,
    Manage(Permission),
    Test,
}

impl ViewState {
    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        let focused = ui.input(|input| input.focused);
        if self
            .checked
            .is_none_or(|(at, _)| focused && (!self.focused || at.elapsed() >= RECHECK))
        {
            self.refresh();
        }
        self.focused = focused;
        if focused {
            ui.ctx().request_repaint_after(RECHECK);
        }
        if self.test.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(test) = self.test.take()
        {
            self.result = Some(
                test.join()
                    .unwrap_or_else(|_| Err("畫面測試中斷，請再試一次。".into())),
            );
            self.refresh();
        }
        if self.test.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
        let (_, states) = self.checked.expect("permissions refreshed before drawing");
        match panel(ui, states, self.test.is_some(), self.result.as_ref()) {
            Some(Action::Refresh) => {
                self.refresh();
                self.notice = Some((Instant::now(), "已重新檢查 macOS 權限".into()));
                ui.ctx().request_repaint();
            }
            Some(Action::Manage(permission)) => {
                if permission == Permission::Screen {
                    self.result = None;
                }
                self.notice = if permission.manage() {
                    None
                } else {
                    Some((
                        Instant::now(),
                        format!(
                            "請開啟「系統設定 → 隱私權與安全性 → {}」，找到 OpenUUYC。",
                            label(permission)
                        ),
                    ))
                };
                self.checked = None;
                ui.ctx().request_repaint();
            }
            Some(Action::Test) => {
                self.result = None;
                match std::thread::Builder::new()
                    .name("mac-display-check".into())
                    .spawn(|| {
                        crate::application::mac_display_result().map_err(|e| format!("{e:#}"))
                    }) {
                    Ok(task) => self.test = Some(task),
                    Err(error) => self.result = Some(Err(format!("無法啟動畫面測試，{error}"))),
                }
                ui.ctx().request_repaint();
            }
            None => {}
        }
        if let Some((at, text)) = &self.notice {
            let remaining = Duration::from_secs(5).saturating_sub(at.elapsed());
            if !remaining.is_zero() {
                ui.label(RichText::new(text).small().color(MUTED));
                ui.ctx().request_repaint_after(remaining);
            }
        }
    }

    fn refresh(&mut self) {
        let states = Permission::ALL.map(Permission::status);
        if states[0] != Status::Allowed {
            self.result = None;
        }
        self.checked = Some((Instant::now(), states));
    }
}

fn label(permission: Permission) -> &'static str {
    match permission {
        Permission::Screen => "螢幕與系統音訊錄製",
        Permission::Accessibility => "輔助使用",
        Permission::Microphone => "麥克風",
        Permission::LocalNetwork => "區域網路",
        Permission::Clipboard => "剪貼簿",
    }
}

fn row(ui: &mut egui::Ui, permission: Permission, status: Status) -> Option<Action> {
    let hint = match permission {
        Permission::Screen => "讓遠端裝置看見這台 Mac 的螢幕並聽到系統聲音。",
        Permission::Accessibility => "讓遠端裝置操作這台 Mac 的鍵盤和滑鼠。",
        Permission::Microphone if status == Status::Restricted => {
            "系統已限制麥克風存取，請洽裝置管理員。"
        }
        Permission::Microphone => "選用。從這台 Mac 傳送語音到遠端電腦時才需要。",
        Permission::LocalNetwork => "選用。要和同一網路的裝置直接連線，請確認已允許 OpenUUYC。",
        Permission::Clipboard if status == Status::NotRequested => {
            "選用。連線後開啟「剪貼簿同步」，複製文字時依系統提示授權。"
        }
        Permission::Clipboard => "選用。同步文字、圖片或檔案時，讓 OpenUUYC 讀取剪貼簿。",
    };
    let (state, color, button) = match status {
        Status::Allowed => ("已允許", GREEN, "管理權限"),
        Status::NotRequested if permission == Permission::Clipboard => {
            ("首次同步時詢問", MUTED, "")
        }
        Status::Ask => ("每次詢問", MUTED, "管理權限"),
        Status::NotRequested => ("尚未要求", MUTED, "要求授權"),
        Status::Restricted => ("受系統限制", AMBER, "查看設定"),
        Status::Manual => ("手動確認", MUTED, "開啟設定"),
        Status::Missing if matches!(permission, Permission::Microphone | Permission::Clipboard) => {
            ("未允許", MUTED, "開啟設定")
        }
        Status::Missing => ("未允許", AMBER, "前往授權"),
        Status::Unavailable => return None,
    };
    let mut action = None;
    form_row_content(ui, label(permission), hint, |ui| {
        if !button.is_empty() {
            let control = if status == Status::Missing
                && matches!(permission, Permission::Screen | Permission::Accessibility)
            {
                controls::centered_primary(button)
            } else {
                controls::centered_button(button)
            };
            if ui
                .add(control.min_size(vec2(100.0, theme::CONTROL_HEIGHT)))
                .clicked()
            {
                action = Some(Action::Manage(permission));
            }
            ui.add_space(8.0);
        }
        ui.label(RichText::new(state).color(color).size(theme::COMPACT_TEXT));
    });
    action
}

fn panel(
    ui: &mut egui::Ui,
    states: Grants,
    testing: bool,
    result: Option<&CheckResult>,
) -> Option<Action> {
    let mut action = None;
    let allowed = states[..2]
        .iter()
        .filter(|s| **s == Status::Allowed)
        .count();
    ui.horizontal(|ui| {
        ui.label(RichText::new("macOS 權限").size(theme::SECTION).strong());
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("遠端控制已允許 {allowed} / 2 項"))
                .size(theme::COMPACT_TEXT)
                .color(if allowed == 2 { GREEN } else { AMBER }),
        );
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if ui.add(controls::secondary("重新檢查")).clicked() {
                action = Some(Action::Refresh);
            }
        });
    });
    controls::section_frame()
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (permission, status) in Permission::ALL.into_iter().zip(states) {
                if status == Status::Unavailable {
                    continue;
                }
                if permission != Permission::Screen {
                    ui.separator();
                }
                if let Some(selected) = row(ui, permission, status) {
                    action = Some(selected);
                }
            }
        });
    if allowed < 2 {
        ui.label(RichText::new("在「系統設定 → 隱私權與安全性」允許 OpenUUYC。若已開啟但仍顯示未允許，請完整結束並重開程式。").size(theme::COMPACT_TEXT).color(AMBER));
    }
    if states[0] == Status::Allowed {
        form_row_content(
            ui,
            "測試螢幕擷取",
            "短暫擷取主螢幕，不會儲存或傳送影像。",
            |ui| {
                if ui
                    .add_enabled(
                        !testing,
                        controls::secondary(if testing {
                            "測試中…"
                        } else {
                            "測試畫面"
                        }),
                    )
                    .clicked()
                {
                    action = Some(Action::Test);
                }
            },
        );
        if let Some(result) = result {
            match result {
                Ok(text) => ui.colored_label(GREEN, format!("上次測試成功。{text}。")),
                Err(error) => ui.colored_label(
                    AMBER,
                    format!("測試失敗。{error}。請確認系統授權後再試一次。"),
                ),
            };
        }
    }
    ui.label(RichText::new("若 macOS 詢問是否略過「系統私密視窗選擇器」，確認是 OpenUUYC 且願意分享整個螢幕和系統聲音後，再選「允許」。").size(theme::COMPACT_TEXT).color(MUTED));
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use Status::*;
    use egui::{Context, Event, Pos2, Rect};

    // Draw the real panel with synthetic grants. Return actions instead of
    // executing them so the tests can never prompt or start a real recording.
    fn draw(
        ctx: &Context,
        states: Grants,
        testing: bool,
        events: Vec<Event>,
    ) -> (Option<Action>, egui::FullOutput) {
        let mut action = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(740., 580.))),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    action = panel(ui, states, testing, None);
                    assert!(ui.min_rect().right() <= 740.0);
                });
            },
        );
        output.textures_delta.clear();
        (action, output)
    }

    fn text_positions(output: &egui::FullOutput, label: &str) -> Vec<Pos2> {
        output
            .shapes
            .iter()
            .filter_map(|s| {
                if let egui::Shape::Text(t) = &s.shape
                    && t.galley.text() == label
                {
                    return Some(t.visual_bounding_rect().center());
                }
                None
            })
            .collect()
    }

    fn click(ctx: &Context, states: Grants, testing: bool, pos: Pos2) -> Option<Action> {
        let button = |pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        draw(
            ctx,
            states,
            testing,
            vec![Event::PointerMoved(pos), button(true)],
        );
        draw(ctx, states, testing, vec![button(false)]).0
    }

    #[test]
    fn missing_permissions_route_each_button_to_its_own_setting() {
        let ctx = Context::default();
        configure_visuals(&ctx);
        crate::ui::fonts::install(&ctx);
        let states = [Missing, Missing, NotRequested, Manual, Ask];
        let (action, output) = draw(&ctx, states, false, vec![]);
        assert_eq!(action, None);
        assert!(text_positions(&output, "測試畫面").is_empty());
        let buttons = text_positions(&output, "前往授權");
        assert_eq!(buttons.len(), 2);
        for (permission, pos) in Permission::ALL.into_iter().zip([
            buttons[0],
            buttons[1],
            text_positions(&output, "要求授權")[0],
            text_positions(&output, "開啟設定")[0],
            text_positions(&output, "管理權限")[0],
        ]) {
            assert_eq!(
                click(&ctx, states, false, pos),
                Some(Action::Manage(permission))
            );
        }
        assert_eq!(
            click(&ctx, states, false, text_positions(&output, "重新檢查")[0]),
            Some(Action::Refresh)
        );
    }

    #[test]
    fn optional_grants_do_not_block_testing_or_allow_duplicate_tests() {
        let ctx = Context::default();
        configure_visuals(&ctx);
        crate::ui::fonts::install(&ctx);
        let states = [Allowed, Allowed, Restricted, Unavailable, NotRequested];
        let (_, output) = draw(&ctx, states, false, vec![]);
        assert!(text_positions(&output, "區域網路").is_empty());
        assert_eq!(text_positions(&output, "首次同步時詢問").len(), 1);
        assert_eq!(text_positions(&output, "遠端控制已允許 2 / 2 項").len(), 1);
        let test = text_positions(&output, "測試畫面")[0];
        assert_eq!(click(&ctx, states, false, test), Some(Action::Test));
        draw(&ctx, states, true, vec![]);
        assert_eq!(click(&ctx, states, true, test), None);
    }
}
