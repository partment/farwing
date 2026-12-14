use super::*;
use crate::features::stream_control::{
    DisplayResolution, DisplayTopologyAction as Action, RemoteScreen,
};

#[derive(Clone)]
struct Confirmation {
    action: Action,
    origin: i32,
    generation: u64,
    handle: StreamControlHandle,
    target: RemoteScreen,
}

fn confirmation_id() -> egui::Id {
    egui::Id::new("display-topology-confirmation")
}

pub(in crate::application::viewer) fn owns_input(ctx: &egui::Context) -> bool {
    ctx.data(|d| {
        d.get_temp::<Confirmation>(confirmation_id()).is_some()
            || d.get_temp::<String>(egui::Id::new("display-topology-local-error"))
                .is_some()
    })
}

pub(in crate::application::viewer) fn request(
    ctx: &egui::Context,
    handle: &StreamControlHandle,
    origin: i32,
    action: Action,
) {
    if let Some(target) = handle
        .snapshot()
        .screens
        .into_iter()
        .find(|s| s.id == origin)
    {
        ctx.data_mut(|d| {
            d.insert_temp(
                confirmation_id(),
                Confirmation {
                    action,
                    origin,
                    generation: handle.handshake_status().generation,
                    handle: handle.clone(),
                    target,
                },
            )
        });
        ctx.request_repaint();
    }
}

pub(in crate::application::viewer) fn local_parameters(
    ctx: &egui::Context,
    handle: &StreamControlHandle,
    size: Option<(u32, u32)>,
) -> (u32, u32, u32) {
    let display = handle.snapshot().local_display;
    let (w, h) = size.unwrap_or((display.width, display.height));
    let dpi = ctx.input(|i| i.viewport().native_pixels_per_point.unwrap_or(1.0));
    (w, h, (dpi * 100.0).round() as u32)
}

pub(super) fn resolution_needs_confirmation(
    handle: &StreamControlHandle,
    id: i32,
    choice: DisplayResolution,
) -> bool {
    handle
        .snapshot()
        .screens
        .iter()
        .find(|s| s.id == id)
        .is_some_and(|s| match choice {
            DisplayResolution::FollowLocal { width, height } => !s
                .display
                .modes
                .iter()
                .any(|m| m.width == width && m.height == height),
            DisplayResolution::Initial => s
                .display
                .initial
                .is_some_and(|m| !s.display.modes.contains(&m)),
            DisplayResolution::Mode(mode) => !s.display.modes.contains(&mode),
        })
}

pub(super) fn entries(
    ui: &mut egui::Ui,
    handle: &StreamControlHandle,
    id: i32,
    local: Option<(u32, u32)>,
) -> bool {
    let snapshot = handle.snapshot();
    let Some(screen) = snapshot.screens.iter().find(|s| s.id == id) else {
        return false;
    };
    let ready = snapshot.ready && (!snapshot.topology.pending || snapshot.topology.dismissed);
    let action = if screen.display.screen_type == 2 {
        Some(("結束超級螢幕", Action::Exit, snapshot.topology_support.exit))
    } else if screen.display.screen_type == 1 {
        Some((
            "刪除虛擬螢幕",
            Action::Remove { screen_id: id },
            snapshot.dpi_settings_supported && snapshot.screens.len() > 1,
        ))
    } else if snapshot.topology_support.enter {
        let (width, height, dpi) = local_parameters(ui.ctx(), handle, local);
        Some(("切換超級螢幕", Action::Enter { width, height, dpi }, true))
    } else {
        None
    };
    if let Some((label, action, enabled)) = action {
        section_separator(ui);
        if menu_row(ui, label, "", None, ready && enabled, false).clicked() {
            request(ui.ctx(), handle, id, action);
            return true;
        }
    }
    false
}

pub(super) fn show(
    ctx: &egui::Context,
    handle: &StreamControlHandle,
    local_size: Option<(u32, u32)>,
) {
    let pending = ctx.data(|d| d.get_temp::<Confirmation>(confirmation_id()));
    let Some(pending) = pending else { return };
    let snapshot = handle.snapshot();
    let valid = snapshot.ready
        && pending.handle.mouse().same_session(handle.mouse())
        && pending.generation == handle.handshake_status().generation
        && snapshot.screens.iter().any(|s| {
            s.id == pending.target.id
                && s.name == pending.target.name
                && s.display.screen_type == pending.target.display.screen_type
        });
    let mut close = false;
    egui::Modal::new(egui::Id::new("display-topology-modal")).frame(crate::ui::controls::dialog_frame()).show(ctx, |ui| {
        crate::ui::controls::configure(ui.style_mut(), crate::ui::theme::CONTROL_HEIGHT);
        ui.set_width(340.0);
        close = crate::ui::controls::dialog_header(ui,pending.action.label(),crate::ui::controls::DialogIcon::Warning,true);
        let description = match pending.action {
            Action::Create { .. } => "將在遠端新增一個UU虛擬顯示器，並開啟新增螢幕。".to_owned(),
            Action::Remove { .. } => format!("刪除遠端的「{}」？該螢幕上的視窗可能移到其他顯示器。", pending.target.label(&snapshot.screens)),
            Action::Exit => "結束超級螢幕並恢復遠端顯示設定，畫面會短暫中斷。".into(),
            Action::Resolution { .. } => "此螢幕不支援所選解析度。繼續將切換為超級螢幕，影響遠端全部顯示器及這次多視窗觀看。".into(),
            Action::FrameRate { .. } => "遠端螢幕更新率低於所選影格率。繼續將切換為超級螢幕，影響遠端全部顯示器及這次多視窗觀看。".into(),
            Action::Enter { .. } => "切換為超級螢幕將暫時停用遠端其他顯示目標，並調整這次多視窗觀看。結束後由遠端恢復顯示設定。".into(),
        };
        ui.label(description);
        if !valid { ui.add_space(8.0); ui.label(RichText::new("顯示狀態或連線已變化，請重新選擇操作").color(crate::ui::theme::MUTED)); }
        let (apply,cancel) = crate::ui::controls::dialog_actions(ui,Some(crate::ui::controls::DialogAction::new("確認").enabled(valid)),Some("取消"));
        close |= cancel;
        {
            if apply {
                if let Err(error) = handle.apply_display_topology(pending.origin, {
                        let (width, height, dpi) = local_parameters(ctx, handle, local_size);
                        match pending.action {
                            Action::Enter { .. } => Action::Enter { width, height, dpi },
                            Action::FrameRate { settings, .. } => Action::FrameRate { settings, width, height, dpi },
                            Action::Resolution { screen_id, choice: DisplayResolution::FollowLocal { .. } } => Action::Resolution { screen_id, choice: DisplayResolution::FollowLocal { width, height } },
                            action => action,
                        }
                    }) {
                    ctx.data_mut(|d| d.insert_temp(egui::Id::new("display-topology-local-error"), error.to_string()));
                }
                close = true;
            }
        }
    });
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        close = true;
    }
    if close {
        ctx.data_mut(|d| d.remove::<Confirmation>(confirmation_id()));
    }
}

pub(super) fn show_error(ctx: &egui::Context, handle: &StreamControlHandle) {
    let status = handle.snapshot().topology;
    let local_id = egui::Id::new("display-topology-local-error");
    let local: Option<String> = ctx.data(|d| d.get_temp(local_id));
    let error = local.as_deref().or_else(|| {
        (status.error && !status.dismissed && ctx.input(|i| i.viewport().focused.unwrap_or(false)))
            .then_some(status.message.as_str())
    });
    if let Some(error) = error {
        egui::Modal::new(egui::Id::new("display-topology-error"))
            .frame(crate::ui::controls::dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(340.0);
                let close = crate::ui::controls::dialog_header(
                    ui,
                    "顯示器操作",
                    crate::ui::controls::DialogIcon::Error,
                    true,
                );
                ui.label(error);
                let accept = crate::ui::controls::dialog_actions(
                    ui,
                    Some(crate::ui::controls::DialogAction::new("確定")),
                    None,
                )
                .0;
                if close || accept {
                    handle.dismiss_display_topology();
                    ctx.data_mut(|d| d.remove::<String>(local_id));
                }
            });
    }
}
