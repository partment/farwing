//! Viewer-only stream settings UI. Protocol decisions stay in stream_control.
use egui::{Align, FontId, RichText, Sense, Stroke, vec2};

use crate::features::stream_control::{
    MouseMode, StreamControlHandle, StreamControlSettings, StreamQuality,
};
use crate::media::FrameRateChoice;

mod display_menu;
pub(super) mod topology_menu;

pub(super) fn tab_display_menu(
    ui: &mut egui::Ui,
    handle: &StreamControlHandle,
    screen_id: i32,
    local_size: Option<(u32, u32)>,
) -> Option<String> {
    display_menu::context_menu(ui, handle, screen_id, local_size)
}

const WIDTH: f32 = 280.0;
const ROW_HEIGHT: f32 = crate::ui::theme::MENU_HEIGHT;
const ROW_GAP: f32 = 2.0;
const SECTION_GAP: f32 = 4.0;
use crate::ui::theme::{ACCENT, HOVER, LINE, MUTED, TEXT};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Quality,
    Codec,
    Custom,
    Advanced,
    Audio,
    Microphone,
    Mouse,
    DisplayAspect,
    Display,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Quality => "畫質",
            Self::Codec => "這台裝置的編碼偏好",
            Self::Custom => "自訂位元率",
            Self::Advanced => "進階設定",
            Self::Audio => "音訊",
            Self::Microphone => "麥克風",
            Self::Mouse => "滑鼠模式",
            Self::DisplayAspect => "本機顯示比例",
            Self::Display => "顯示設定",
        }
    }
}

#[derive(Default)]
pub(super) struct StreamControlUi {
    pub(super) open: bool,
    page: Page,
    settings: Option<StreamControlSettings>,
    dirty: bool,
    display: display_menu::DisplayMenu,
    pub(super) local_error: Option<String>,
    format_confirm: Option<(i32, StreamControlSettings)>,
    #[cfg(target_os = "macos")]
    pub(super) native_pixels: bool,
    #[cfg(target_os = "macos")]
    pub(super) video_pixels: Option<((u32, u32), (u32, u32))>,
    #[cfg(target_os = "macos")]
    pub(super) full_chroma: bool,
}

pub(super) struct LocalViewSettings {
    pub performance_mode: super::PerformancePanelMode,
    pub performance_always_visible: bool,
    pub intercept_shortcuts: bool,
    pub fullscreen_toolbar: bool,
    pub send_ctrl_alt_del: bool,
}

#[cfg(target_os = "macos")]
impl StreamControlUi {
    fn pixel_controls(&mut self, ui: &mut egui::Ui) {
        let Some(((w, h), (dw, dh))) = self.video_pixels else {
            return;
        };
        let chroma = if self.full_chroma { "4:4:4" } else { "4:2:0" };
        let scale = if (w, h) == (dw, dh) {
            "1:1".to_owned()
        } else {
            format!("{:.1}%", 100.0 * dw as f32 / w as f32)
        };
        ui.add_space(crate::ui::theme::MENU_GROUP_GAP);
        ui.label(
            RichText::new(format!("串流 {w} × {h}  ·  {chroma}  ·  {scale}"))
                .size(crate::ui::theme::TINY)
                .color(MUTED),
        )
        .on_hover_text(format!("畫面在 Mac 上使用 {dw} × {dh} 個實體像素"));
        ui.horizontal(|ui| {
            for (native, label) in [(false, "符合視窗"), (true, "原始大小 1:1")] {
                if ui
                    .add_sized(
                        [(WIDTH - 6.0) / 2.0, ROW_HEIGHT],
                        egui::Button::new(label).selected(self.native_pixels == native),
                    )
                    .on_hover_text(if native {
                        "保留原始像素，視窗太小時才縮小以顯示完整桌面"
                    } else {
                        "等比例縮放，盡量填滿視窗"
                    })
                    .clicked()
                {
                    self.native_pixels = native;
                    ui.ctx().request_repaint();
                }
            }
        });
    }
}

enum Action {
    Apply,
    Color(bool),
    Hdr(bool),
}

#[derive(Clone, Copy)]
enum Icon {
    Back,
    Close,
    Info,
}

fn icon_button(ui: &mut egui::Ui, icon: Icon, hint: &str) -> egui::Response {
    if matches!(icon, Icon::Close) {
        return crate::ui::controls::close_button(ui, hint, crate::ui::controls::COMPACT_HEIGHT);
    }
    let (rect, response) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
    if response.hovered() && ui.is_enabled() {
        ui.painter().rect_filled(rect, 4.0, HOVER);
    }
    let center = rect.center();
    let stroke = Stroke::new(1.3, if response.hovered() { TEXT } else { MUTED });
    let point = |x, y| center + vec2(x, y);
    match icon {
        Icon::Back => {
            ui.painter()
                .line_segment([point(2.5, -5.0), point(-2.5, 0.0)], stroke);
            ui.painter()
                .line_segment([point(-2.5, 0.0), point(2.5, 5.0)], stroke);
        }
        Icon::Close => crate::ui::controls::paint_close(ui.painter(), rect, stroke.color),
        Icon::Info => {
            ui.painter().circle_stroke(center, 6.0, stroke);
            ui.painter()
                .circle_filled(point(0.0, -2.5), 0.8, stroke.color);
            ui.painter()
                .line_segment([point(0.0, 0.0), point(0.0, 3.0)], stroke);
        }
    }
    response.on_hover_text(hint)
}

fn separator(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, LINE),
    );
}

fn section_separator(ui: &mut egui::Ui) {
    ui.add_space(SECTION_GAP);
    separator(ui);
    ui.add_space(SECTION_GAP);
}

use crate::ui::controls::menu_row;

fn switch_row(ui: &mut egui::Ui, label: &str, value: &mut bool) -> egui::Response {
    let enabled = ui.is_enabled();
    let (row, mut response) =
        ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
    if enabled && response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *value, label)
    });
    if enabled && response.hovered() {
        ui.painter().rect_filled(row, 4.0, HOVER);
    }
    ui.painter().text(
        row.left_center() + vec2(10.0, 0.0),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(crate::ui::theme::COMPACT_TEXT),
        if enabled {
            TEXT
        } else {
            crate::ui::theme::DISABLED
        },
    );
    let size = crate::ui::theme::COMPACT_SWITCH_SIZE;
    let rect =
        egui::Rect::from_center_size(row.right_center() - vec2(8.0 + size.x / 2.0, 0.0), size);
    crate::ui::controls::paint_switch(ui, rect, *value);
    response
}

/// 关掉全屏工具栏之后，退出全屏只剩快捷键一条路，所以把当前绑定写在开关下面。
fn fullscreen_shortcut_hint() -> String {
    use crate::application::viewer_shortcuts::{self, Action};
    viewer_shortcuts::binding_label(Action::Fullscreen).map_or_else(
        || "尚未設定全螢幕快速鍵，關閉後結束不了全螢幕".to_owned(),
        |label| format!("結束全螢幕：{label}"),
    )
}

fn speaker_button(ui: &mut egui::Ui, volume: u8, muted: &mut bool) {
    let (rect, mut response) = ui.allocate_exact_size(vec2(ROW_HEIGHT, ROW_HEIGHT), Sense::click());
    if response.clicked() {
        *muted = !*muted;
        response.mark_changed();
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *muted, "靜音")
    });
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 4.0, HOVER);
    }
    let stage = if *muted || volume == 0 {
        0
    } else if volume <= 33 {
        1
    } else if volume <= 66 {
        2
    } else {
        3
    };
    let color = if stage == 0 { MUTED } else { TEXT };
    let stroke = Stroke::new(1.3, color);
    let center = rect.center();
    ui.painter().add(egui::Shape::closed_line(
        [
            (-9.0, -3.0),
            (-6.0, -3.0),
            (-2.0, -7.0),
            (-2.0, 7.0),
            (-6.0, 3.0),
            (-9.0, 3.0),
        ]
        .into_iter()
        .map(|(x, y)| center + vec2(x, y))
        .collect(),
        stroke,
    ));
    if stage == 0 {
        ui.painter()
            .line_segment([center + vec2(3.0, -3.0), center + vec2(9.0, 3.0)], stroke);
        ui.painter()
            .line_segment([center + vec2(3.0, 3.0), center + vec2(9.0, -3.0)], stroke);
    } else {
        for arc in 0..stage {
            let radius = 6.0 + arc as f32 * 3.0;
            let points = (0..=10)
                .map(|step| {
                    let angle = -0.8 + step as f32 * 0.16;
                    center + vec2(-4.0 + radius * angle.cos(), radius * angle.sin())
                })
                .collect();
            ui.painter().add(egui::Shape::line(points, stroke));
        }
    }
    response.on_hover_text(if *muted { "取消靜音" } else { "靜音" });
}

#[derive(Clone, Copy)]
struct VolumeMeterMotion {
    levels: [f32; 2],
    time: f64,
}

fn volume_bar(
    ui: &mut egui::Ui,
    volume: &mut u8,
    muted: &mut bool,
    audio: &crate::media::audio::AudioPlayback,
) -> (egui::Response, bool) {
    ui.horizontal(|ui| {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(33));
        speaker_button(ui, *volume, muted);
        ui.spacing_mut().slider_width =
            (ui.available_width() - ROW_HEIGHT - ui.spacing().item_spacing.x - 4.0).max(40.0);
        ui.spacing_mut().interact_size.y = ROW_HEIGHT;
        // Reserve a short extension for amplification; 100% remains a clear stop.
        let gain_span = 25.0_f32;
        let gain_range = f32::from(crate::media::audio::MAX_VOLUME - 100);
        let mut position = if *volume <= 100 {
            f32::from(*volume)
        } else {
            100.0 + f32::from(*volume - 100) / gain_range * gain_span
        };
        let response = ui.add(
            egui::Slider::new(&mut position, 0.0..=100.0 + gain_span)
                .show_value(false)
                .step_by(1.0)
                .smart_aim(false)
                .handle_shape(egui::style::HandleShape::Rect { aspect_ratio: 0.0 }),
        );
        // Slider allocates Sense::drag(), which never reports double clicks.
        let changed = response.changed();
        let mut response = response.interact(Sense::click_and_drag());
        let snap_id = response.id.with("volume-unity-snap");
        let pointer_action = response.is_pointer_button_down_on()
            || response.dragged()
            || response.drag_stopped()
            || response.clicked();
        if pointer_action && let Some(pointer) = response.interact_pointer_pos() {
            let unity_x =
                response.rect.left() + response.rect.width() * 100.0 / (100.0 + gain_span);
            let was_snapped = ui
                .ctx()
                .data(|data| data.get_temp::<bool>(snap_id).unwrap_or(false));
            let snapped = (pointer.x - unity_x).abs() <= if was_snapped { 8.0 } else { 4.0 };
            ui.ctx().data_mut(|data| data.insert_temp(snap_id, snapped));
            if snapped {
                position = 100.0;
            }
        } else {
            ui.ctx().data_mut(|data| data.remove::<bool>(snap_id));
        }
        if response.double_clicked() {
            position = 100.0;
            ui.ctx().data_mut(|data| data.remove::<bool>(snap_id));
        }
        if changed || pointer_action || response.double_clicked() {
            let next = if position <= 100.0 {
                position.round() as u8
            } else {
                (100.0 + (position - 100.0) / gain_span * gain_range).round() as u8
            }
            .min(crate::media::audio::MAX_VOLUME);
            if *volume != next {
                *volume = next;
                response.mark_changed();
            }
        }
        let input = audio.input_levels().into_iter().fold(0.0_f32, f32::max);
        let output = if *muted || *volume == 0 {
            0.0
        } else {
            audio.output_levels().into_iter().fold(0.0_f32, f32::max)
        };
        let target = [input, output].map(|amplitude| {
            if amplitude > 0.0 {
                ((20.0 * amplitude.log10() + 60.0) / 60.0).clamp(0.0, 1.0)
            } else {
                0.0
            }
        });
        let now = ui.input(|input| input.time);
        let levels = ui.ctx().data_mut(|data| {
            let id = response.id.with("volume-meter-motion");
            let mut motion = data
                .get_temp::<VolumeMeterMotion>(id)
                .unwrap_or(VolumeMeterMotion {
                    levels: target,
                    time: now,
                });
            let elapsed = now - motion.time;
            if !(0.0..=0.5).contains(&elapsed) {
                motion.levels = target;
            } else {
                for (shown, target) in motion.levels.iter_mut().zip(target) {
                    // Display-only ballistics. Gain and the audio callback do
                    // not wait for this visual attack/release.
                    let tau = if target > *shown { 0.12 } else { 0.45 };
                    *shown += (target - *shown) * (1.0 - (-elapsed / tau).exp()) as f32;
                    if target == 0.0 && *shown < 0.002 {
                        *shown = 0.0;
                    }
                }
            }
            if *muted || *volume == 0 {
                motion.levels[1] = 0.0;
            }
            motion.time = now;
            data.insert_temp(id, motion);
            motion.levels
        });
        let rect = response.rect;
        // Keep the full row as the hit target, but draw only a slim rail.
        ui.painter().rect_filled(rect, 0.0, crate::ui::theme::BG);
        let track = egui::Rect::from_center_size(rect.center(), vec2(rect.width(), 6.0));
        ui.painter()
            .rect_filled(track, 3.0, crate::ui::theme::SIDEBAR);
        let normal_width = track.width() * 100.0 / (100.0 + gain_span);
        let unity_x = track.left() + normal_width;
        let gain_track = egui::Rect::from_min_max(egui::pos2(unity_x, track.top()), track.max);
        ui.painter().rect_filled(
            gain_track,
            3.0,
            crate::ui::theme::AMBER.gamma_multiply(0.18),
        );
        if *volume > 100 && !*muted {
            let boost_width = gain_track.width() * f32::from(*volume - 100) / gain_range;
            ui.painter().rect_filled(
                egui::Rect::from_min_size(gain_track.min, vec2(boost_width, gain_track.height())),
                2.0,
                crate::ui::theme::AMBER,
            );
        }
        for (level, color) in [
            (levels[0], crate::ui::theme::MUTED),
            (levels[1], crate::ui::theme::GREEN),
        ] {
            if level > 0.0 {
                let fill = egui::Rect::from_min_max(
                    track.min,
                    egui::pos2(track.left() + normal_width * level, track.bottom()),
                );
                ui.painter()
                    .with_clip_rect(fill.intersect(ui.clip_rect()))
                    .rect_filled(track, 3.0, color);
            }
        }
        ui.painter().line_segment(
            [
                egui::pos2(unity_x, track.top() - 2.0),
                egui::pos2(unity_x, track.bottom() + 2.0),
            ],
            Stroke::new(1.0, MUTED),
        );
        let handle_x = (rect.left() + rect.width() * position / (100.0 + gain_span))
            .clamp(rect.left() + 2.0, rect.right() - 2.0);
        ui.painter().rect_filled(
            egui::Rect::from_center_size(egui::pos2(handle_x, rect.center().y), vec2(2.5, 14.0)),
            1.0,
            if *volume > 100 {
                crate::ui::theme::AMBER
            } else {
                TEXT
            },
        );
        if response.hovered() || response.dragged() || response.has_focus() {
            ui.painter().rect_stroke(
                track,
                3.0,
                Stroke::new(1.0, ACCENT),
                egui::StrokeKind::Inside,
            );
        }
        ui.add_space(4.0);
        let choose_output =
            crate::ui::controls::audio_output_button(ui, "音訊設定（音質與輸出裝置）", ROW_HEIGHT)
                .clicked();
        let hint = if *volume > 100 {
            format!(
                "音量 {}% · 增益 +{:.1} dB\n按兩下恢復 100%",
                *volume,
                20.0 * (f32::from(*volume) / 100.0).log10()
            )
        } else {
            format!("音量 {}%\n按兩下恢復 100%", *volume)
        };
        (response.on_hover_text(hint), choose_output)
    })
    .inner
}

fn bitrate_editor(ui: &mut egui::Ui, value: &mut u32, multi_screen: bool, limit: u32) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(if multi_screen {
            "每個螢幕位元率"
        } else {
            "視訊位元率"
        });
        icon_button(
            ui,
            Icon::Info,
            if multi_screen {
                "同一上限分別套用到各螢幕。實際位元率隨內容和頻寬變化，音訊與重傳另計。"
            } else {
                "拖曳滑桿快速選擇，或用加減按鈕每次調整 1 Mbps。實際位元率會隨畫面內容和網路變化。"
            },
        );
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(*value < limit, egui::Button::new("＋"))
                .on_hover_text("增加 1 Mbps")
                .clicked()
            {
                *value += 1;
                changed = true;
            }
            ui.label(format!("{value} Mbps"));
            if ui
                .add_enabled(*value > 1, egui::Button::new("－"))
                .on_hover_text("減少 1 Mbps")
                .clicked()
            {
                *value -= 1;
                changed = true;
            }
        });
    });
    ui.add_space(6.0);
    changed |= ui
        .scope(|ui| {
            ui.spacing_mut().slider_width = ui.available_width();
            ui.spacing_mut().slider_rail_height = 3.0;
            ui.spacing_mut().interact_size.y = 18.0;
            let choices = crate::features::stream_control::custom_bitrate_choices(limit);
            let mut index = choices.iter().rposition(|n| *n <= *value).unwrap_or(0);
            let response = ui.add(
                egui::Slider::new(&mut index, 0..=choices.len() - 1)
                    .show_value(false)
                    .trailing_fill(true)
                    .handle_shape(egui::style::HandleShape::Circle),
            );
            if response.changed() {
                *value = choices[index];
            }
            response.changed()
        })
        .inner;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("1")
                .size(crate::ui::theme::MICRO)
                .color(MUTED),
        );
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("上限 {limit} Mbps"))
                    .size(crate::ui::theme::MICRO)
                    .color(MUTED),
            );
        });
    });
    changed
}

pub(super) fn menu_style(ui: &mut egui::Ui) {
    let style = ui.style_mut();
    style.override_text_style = Some(egui::TextStyle::Body);
    style.spacing.item_spacing = vec2(6.0, ROW_GAP);
    crate::ui::controls::configure(style, ROW_HEIGHT);
    style.interaction.selectable_labels = false;
}

pub(super) fn show_stream_control_window(
    ctx: &egui::Context,
    handle: &StreamControlHandle,
    state: &mut StreamControlUi,
    view: &mut LocalViewSettings,
    screen_id: i32,
    local_size: Option<(u32, u32)>,
    anchor_offset: egui::Vec2,
) {
    topology_menu::show(ctx, handle, local_size);
    topology_menu::show_error(ctx, handle);
    let mic = handle.microphone().snapshot();
    crate::ui::controls::observe_notice(
        ctx,
        "microphone-error",
        "麥克風",
        crate::ui::controls::DialogIcon::Error,
        mic.error.as_deref(),
    );
    let audio = handle.audio();
    crate::ui::controls::progress_notice(
        ctx,
        "audio-device-query",
        "音訊裝置",
        (state.open && state.page == Page::Audio && !audio.output_devices().loaded)
            .then_some("正在讀取輸出裝置…"),
    );
    let audio_error = audio.snapshot().notice_error;
    if audio_error.is_none() {
        // A recovered device must not leave a stale modal queued behind another
        // notice. This is specific to the live audio failure, not operation results.
        crate::ui::controls::clear_notice(ctx, "audio-output-error");
    }
    if crate::ui::controls::observe_notice_action(
        ctx,
        "audio-output-error",
        "音訊輸出異常",
        crate::ui::controls::DialogIcon::Error,
        audio_error.as_deref(),
        "再試一次",
    ) == Some(true)
    {
        crate::ui::controls::clear_notice(ctx, "audio-output-error");
        audio.retry();
        let _ = audio.refresh_output_devices();
    }
    if crate::ui::controls::observe_notice_action(
        ctx,
        "audio-device-query-error",
        "音訊裝置檢查失敗",
        crate::ui::controls::DialogIcon::Error,
        audio
            .output_devices()
            .error
            .as_deref()
            .filter(|_| state.open && state.page == Page::Audio),
        "重新檢查",
    ) == Some(true)
    {
        crate::ui::controls::clear_notice(ctx, "audio-device-query-error");
        state.local_error = audio
            .refresh_output_devices()
            .err()
            .map(|error| error.to_string());
    }
    let snapshot = handle.snapshot();
    crate::ui::controls::observe_notice(
        ctx,
        "remote-input-error",
        "控制已停止",
        crate::ui::controls::DialogIcon::Error,
        snapshot.mouse_error.as_deref(),
    );
    crate::ui::controls::observe_notice(
        ctx,
        "privacy-screen-error",
        "隱藏遠端螢幕",
        crate::ui::controls::DialogIcon::Error,
        snapshot.privacy.error.as_deref(),
    );
    crate::ui::controls::observe_notice(
        ctx, "host-setting-error", "被控端隱私權設定", crate::ui::controls::DialogIcon::Error,
        snapshot.host_setting_error.as_deref(),
    );
    state.display.select_screen(screen_id);
    crate::ui::controls::progress_notice(
        ctx,
        "network-switch-progress",
        "切換連線方式",
        (state.open && snapshot.network.pending).then_some("正在切換連線路徑…"),
    );
    crate::ui::controls::observe_notice(
        ctx,
        "network-switch-result",
        "連線方式",
        crate::ui::controls::DialogIcon::Info,
        snapshot.network.notice.as_deref().filter(|_| state.open),
    );

    crate::ui::controls::observe_notice(
        ctx,
        "remote-session-notice",
        "遠端提示",
        crate::ui::controls::DialogIcon::Info,
        snapshot.remote_notice.as_deref(),
    );
    let multi_screen = snapshot.screens.len() > 1;
    if !state.open {
        state.page = Page::Quality;
        state.settings = None;
        state.dirty = false;
        state.local_error = None;
        state.display.reset();
        state.format_confirm = None;
        return;
    }
    if !state.dirty && state.local_error.is_none() {
        state.settings = Some(snapshot.settings);
    }
    let mut settings = state.settings.unwrap_or(snapshot.settings);
    let mut open = state.open;
    let mut action = None;
    let mut back = false;
    let mut close = false;
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        open = false;
    }
    let menu_width = if state.page == Page::Microphone {
        crate::ui::theme::AUDIO_MENU_WIDTH
    } else {
        WIDTH
    };
    // Reserve the actual space above the menu, including the macOS menu bar.
    // Keep the header, other fixed controls and bottom margin outside the lists.
    let below_anchor = ctx.content_rect().height() - anchor_offset.y;
    let page_height = (below_anchor - 98.0).max(140.0);
    let devices_height = (below_anchor - 198.0).clamp(100.0, 360.0);
    egui::Window::new("串流畫質")
        .id(egui::Id::new("runtime-stream-settings-window"))
        .open(&mut open)
        .collapsible(false)
        .auto_sized()
        .title_bar(false)
        .anchor(egui::Align2::RIGHT_TOP, anchor_offset)
        .default_width(menu_width + 24.0)
        .frame(
            egui::Frame::new()
                .fill(crate::ui::theme::BG)
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(crate::ui::theme::PANEL_RADIUS)
                .inner_margin(egui::Margin::symmetric(12, 6)),
        )
        .show(ctx, |ui| {
            menu_style(ui);
            ui.set_width(menu_width);
            ui.horizontal(|ui| {
                if state.page != Page::Quality {
                    back =
                        icon_button(ui, Icon::Back, if matches!(state.page, Page::Mouse | Page::Microphone | Page::DisplayAspect) { "返回進階設定" } else { "返回畫質選單。未套用的修改會取消" }).clicked();
                }
                let title = if state.page == Page::Display {
                    "顯示設定".to_owned()
                } else if multi_screen && matches!(state.page, Page::Quality | Page::Custom) {
                    format!("{} · 全部螢幕", state.page.title())
                } else {
                    state.page.title().to_owned()
                };
                ui.label(
                    RichText::new(title)
                        .size(crate::ui::theme::COMPACT_TEXT)
                        .strong(),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    close = icon_button(ui, Icon::Close, "關閉").clicked();
                });
            });
            ui.add_space(SECTION_GAP);
            ui.scope(|ui| {
                ui.set_width(menu_width);
                match state.page {
                    Page::Display => {
                        egui::ScrollArea::vertical()
                            .max_height(page_height)
                            .show(ui, |ui| {
                                state
                                    .display
                                    .draw(ui, handle, &snapshot, screen_id, local_size);
                            });
                    }
                    Page::Quality => {
                        egui::ScrollArea::vertical()
                            .id_salt("stream-settings-root")
                            .max_height(page_height)
                            .show(ui, |ui| {
                                let codec = handle.device_preferences().codec;
                                if menu_row(ui, "這台裝置的編碼偏好", codec.map_or("使用共用設定", |value| value.label()), None, true, true).clicked() {
                                    state.page = Page::Codec;
                                }
                                section_separator(ui);
                                for (quality, label, detail) in [
                                    (
                                        StreamQuality::Auto,
                                        snapshot.auto_quality_label.as_str(),
                                        String::new(),
                                    ),
                                    (
                                        StreamQuality::Original,
                                        if cfg!(target_os = "macos") { "原畫質（最高 4K）" } else { "原畫質" },
                                        "30M".into(),
                                    ),
                                    (StreamQuality::High, "極高畫質", "14M".into()),
                                    (StreamQuality::Clear, "高畫質", "8M".into()),
                                    (
                                        StreamQuality::Custom,
                                        "自訂位元率",
                                        if snapshot.custom_bitrate_limit == 0 {
                                            "帳號未開放".into()
                                        } else {
                                            format!("{} Mbps", settings.custom_bitrate_mbps.min(snapshot.custom_bitrate_limit))
                                        },
                                    ),
                                ] {
                                    let more = matches!(quality, StreamQuality::Custom);
                                    let enabled = snapshot.ready
                                        && (!more || snapshot.custom_bitrate_supported);
                                    let response = menu_row(
                                        ui,
                                        label,
                                        &detail,
                                        Some(settings.quality == quality),
                                        enabled,
                                        more,
                                    );
                                    if response.clicked() {
                                        if more {
                                            state.page = Page::Custom;
                                            settings.quality = StreamQuality::Custom;
                                            settings.custom_bitrate_mbps = settings
                                                .custom_bitrate_mbps
                                                .min(snapshot.custom_bitrate_limit);
                                            state.dirty = settings != snapshot.settings;
                                        }
                                        if !more
                                            && (settings.quality != quality
                                                || state.local_error.is_some()
                                                || snapshot.last_error.is_some())
                                        {
                                            settings.quality = quality;
                                            action = Some(Action::Apply);
                                        }
                                    }
                                    if more && !snapshot.custom_bitrate_supported {
                                        response.on_hover_text(if snapshot.custom_bitrate_limit == 0 {
                                            "目前帳號未開放自訂位元率"
                                        } else {
                                            "此被控端不支援自訂位元率"
                                        });
                                    }
                                }
                                #[cfg(target_os = "macos")]
                                state.pixel_controls(ui);
                                ui.add_space(crate::ui::theme::MENU_GROUP_GAP);
                                if menu_row(
                                    ui,
                                    "顯示器解析度與 DPI",
                                    #[cfg(target_os = "macos")]
                                    &snapshot.screens.iter().find(|screen| screen.id == screen_id)
                                        .map_or_else(|| "目前螢幕".into(), |screen| {
                                            let (w, h) = screen.display.current.pixel_size();
                                            format!("{w} × {h}")
                                        }),
                                    #[cfg(not(target_os = "macos"))]
                                    "目前螢幕",
                                    None,
                                    snapshot.display_settings_supported,
                                    true,
                                )
                                .clicked()
                                {
                                    state.page = Page::Display;
                                }
                                ui.add_space(crate::ui::theme::MENU_GROUP_GAP);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("影格率上限")
                                            .size(crate::ui::theme::TINY)
                                            .color(MUTED),
                                    )
                                    .on_hover_text(
                                        snapshot
                                            .last_notice
                                            .as_deref()
                                            .unwrap_or("實際影格率受被控端更新率和畫面內容影響"),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new("FPS")
                                                    .size(crate::ui::theme::MICRO)
                                                    .color(MUTED),
                                            );
                                        },
                                    );
                                });
                                ui.add_space(ROW_GAP);
                                let choices = FrameRateChoice::available(snapshot.local_display)
                                    .into_iter()
                                    .filter(|choice| *choice != FrameRateChoice::Auto)
                                    .collect::<Vec<_>>();
                                let width = (WIDTH
                                    - 6.0 * (choices.len().saturating_sub(1)) as f32)
                                    / choices.len().max(1) as f32;
                                ui.add_enabled_ui(snapshot.ready, |ui| {
                                    ui.horizontal(|ui| {
                                        for choice in choices {
                                            if ui
                                                .add_sized(
                                                    [width, ROW_HEIGHT],
                                                    egui::Button::new(
                                                        choice
                                                            .value(snapshot.local_display)
                                                            .to_string(),
                                                    )
                                                    .selected(
                                                        settings
                                                            .frame_rate
                                                            .value(snapshot.local_display)
                                                            == choice.value(snapshot.local_display),
                                                    ),
                                                )
                                                .on_hover_text("影格率上限。實際影格率受雙方螢幕更新率和編解碼能力限制")
                                                .clicked()
                                                && settings.frame_rate != choice
                                            {
                                                settings.frame_rate = choice;
                                                action = Some(Action::Apply);
                                            }
                                        }
                                    });
                                });
                                if snapshot.true_color_supported {
                                    ui.add_space(crate::ui::theme::MENU_GROUP_GAP);
                                    ui.label(
                                        RichText::new("色度取樣")
                                            .size(crate::ui::theme::TINY)
                                            .color(MUTED),
                                    );
                                    ui.add_space(ROW_GAP);
                                    ui.add_enabled_ui(
                                        snapshot.ready && snapshot.pending_sequence.is_none(),
                                        |ui| {
                                            ui.horizontal(|ui| {
                                                for (enabled, label, hint) in [
                                                    (
                                                        true,
                                                        "YUV 4:4:4",
                                                        if cfg!(target_os = "macos") {
                                                            "保留完整色度，適合彩色文字。優先使用硬體解碼，軟體解碼可能降低影格率"
                                                        } else {
                                                            "保留完整色度細節，適合文字與圖形"
                                                        },
                                                    ),
                                                    (
                                                        false,
                                                        "YUV 4:2:0",
                                                        "對色度降取樣，減少傳輸與解碼開銷",
                                                    ),
                                                ] {
                                                    if ui
                                                        .add_sized(
                                                            [(WIDTH - 6.0) / 2.0, ROW_HEIGHT],
                                                            egui::Button::new(label).selected(
                                                                settings.true_color == enabled,
                                                            ),
                                                        )
                                                        .on_hover_text(hint)
                                                        .clicked()
                                                        && settings.true_color != enabled
                                                    {
                                                        action = Some(Action::Color(enabled));
                                                    }
                                                }
                                            });
                                        },
                                    );
                                }
                                if snapshot.hdr_supported {
                                    ui.add_space(SECTION_GAP);
                                    let mut hdr = settings.hdr;
                                    let enabled = snapshot.ready
                                        && snapshot.pending_sequence.is_none()
                                        && (hdr || snapshot.hdr_unavailable.is_none());
                                    let response = ui
                                        .add_enabled_ui(enabled, |ui| {
                                            switch_row(ui, "HDR", &mut hdr)
                                        })
                                        .inner;
                                    if response.changed() {
                                        action = Some(Action::Hdr(hdr));
                                    }
                                    response.on_hover_text(
                                        snapshot
                                            .hdr_unavailable
                                            .as_deref()
                                            .unwrap_or("高動態範圍。需要雙方螢幕已開啟 HDR"),
                                    );
                                }
                                section_separator(ui);
                                if menu_row(ui, "進階設定", "", None, true, true).clicked() {
                                    state.page = Page::Advanced;
                                }
                                let audio = handle.audio();
                                let mut audio_settings = audio.settings();
                                let audio_status = audio.snapshot();
                                let (volume_response, choose_output) = volume_bar(
                                    ui,
                                    &mut audio_settings.volume,
                                    &mut audio_settings.muted,
                                    &audio,
                                );
                                if choose_output {
                                    state.page = Page::Audio;
                                    state.local_error = audio.refresh_output_devices().err().map(|error| error.to_string());
                                }
                                if audio_status.device.is_empty() && !audio_status.receiving {
                                    volume_response.on_hover_text("等待音訊");
                                } else if !audio_status.device.is_empty() {
                                    volume_response.on_hover_text(format!("輸出：{}", audio_status.device));
                                }
                                audio.set_settings(audio_settings);
                            });
                    }
                    Page::Codec => {
                        let codec = handle.device_preferences().codec;
                        for value in std::iter::once(None)
                            .chain(crate::media::CodecPreference::PREFERRED.into_iter().map(Some)) {
                            if menu_row(ui, value.map_or("使用共用設定", |value| value.label()), "", Some(codec == value), true, false).clicked()
                                && codec != value {
                                handle.set_codec_preference(value);
                            }
                        }
                        section_separator(ui);
                        ui.add(egui::Label::new(
                            RichText::new("僅為這台裝置儲存，重新連線後生效。")
                                .size(crate::ui::theme::TINY).color(MUTED),
                        ).wrap());
                    }
                    Page::Audio => {
                        crate::ui::controls::remote_audio_quality(ui,handle);
                        section_separator(ui);
                        let audio = handle.audio();
                        let selected = audio.selected_output();
                        let outputs = audio.output_devices();
                        ctx.request_repaint_after(std::time::Duration::from_millis(250));
                        if menu_row(ui, "使用系統預設值", "", Some(selected.is_none()), true, false).clicked() {
                            audio.set_output_device(None);
                        }
                        section_separator(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("audio-output-devices")
                            .max_height(devices_height)
                            .show(ui, |ui| {
                                for output in &outputs.devices {
                                    if menu_row(ui, &output.name, "", Some(selected.as_ref() == Some(&output.id)), true, false)
                                        .on_hover_text(&output.name).clicked() {
                                        audio.set_output_device(Some(output.id.clone()));
                                    }
                                }
                                if outputs.loaded && outputs.devices.is_empty() && outputs.error.is_none() {
                                    ui.label(RichText::new("找不到輸出裝置").color(MUTED));
                                }
crate::ui::controls::observe_notice(ui.ctx(), "audio-output-disconnected", "音訊裝置已中斷連線", crate::ui::controls::DialogIcon::Warning, (outputs.loaded && selected.as_ref().is_some_and(|id| !outputs.devices.iter().any(|device| &device.id == id))).then_some("所選裝置已中斷連線，請選擇其他輸出裝置"));
                            });
                    }
                    Page::Advanced => {
                        egui::ScrollArea::vertical()
                            .id_salt("stream-settings-advanced")
                            .max_height(page_height)
                            .show(ui, |ui| {
                                let aspect = handle.device_preferences().display_aspect;
                                let label = match aspect {
                                    crate::media::geometry::DisplayAspect::Video => "保持畫面比例",
                                    crate::media::geometry::DisplayAspect::Display => "與遠端螢幕相同",
                                    crate::media::geometry::DisplayAspect::Wide => "16:9",
                                    crate::media::geometry::DisplayAspect::WideTen => "16:10",
                                    crate::media::geometry::DisplayAspect::Standard => "4:3",
                                    crate::media::geometry::DisplayAspect::UltraWide => "21:9",
                                };
                                if menu_row(ui, "本機顯示比例", label, None, true, true).clicked() {
                                    state.page = Page::DisplayAspect;
                                }
                                if menu_row(ui, "僅音訊模式", "關閉畫面", None, true, false).on_hover_text("關閉這台裝置工作階段的所有畫面，繼續播放聲音").clicked() {
                                    handle.request_audio_only(true);
                                    state.open = false;
                                }
                                section_separator(ui);
                                let mut relay = snapshot.network.relay_enabled;
                                let response = ui
                                    .add_enabled_ui(snapshot.network.available, |ui| {
                                        switch_row(ui, "高速轉送連線 Beta", &mut relay)
                                    })
                                    .inner;
                                if response.changed() {
                                    state.local_error = handle
                                        .set_relay_enabled(relay)
                                        .err()
                                        .map(|e| e.to_string());
                                }
                                response.on_hover_text(
                                    snapshot.network.unavailable_reason.unwrap_or(
                                        "僅這次連線生效。關閉後恢復自動選路，不保證一定直連",
                                    ),
                                );
                                switch_row(ui, "效能監控常駐", &mut view.performance_always_visible)
                                    .on_hover_text("關閉後僅在異常時臨時顯示");
                                ui.horizontal(|ui| {
                                    for (mode, label) in [
                                        (super::PerformancePanelMode::Compact, "精簡"),
                                        (super::PerformancePanelMode::Detailed, "詳細"),
                                    ] {
                                        if ui.add_sized(
                                            [(WIDTH - 6.0) / 2.0, ROW_HEIGHT],
                                            egui::Button::new(label).selected(view.performance_mode == mode),
                                        ).clicked() {
                                            view.performance_mode = mode;
                                        }
                                    }
                                });
                                let mode_label = match snapshot.mouse_preference {
                                    MouseMode::Smart | MouseMode::View => "智慧滑鼠",
                                    MouseMode::Remote => "被控端滑鼠",
                                    MouseMode::Local => "主控端滑鼠",
                                };
                                if menu_row(ui, "滑鼠模式", mode_label, None, true, true).clicked()
                                {
                                    state.page = Page::Mouse;
                                }
                                switch_row(ui, "攔截本機快速鍵", &mut view.intercept_shortcuts)
                                    .on_hover_text("為這台裝置儲存，同一裝置的播放視窗共用。開啟後，控制時優先將按鍵交給遠端。關閉後允許本機快速鍵回應。播放器自身快速鍵始終保留。");
                                switch_row(ui, "全螢幕工具列", &mut view.fullscreen_toolbar)
                                    .on_hover_text("關閉後會隱藏全螢幕工具列和浮動按鈕。請使用快速鍵進出全螢幕。");
                                ui.label(
                                    RichText::new(fullscreen_shortcut_hint())
                                        .size(crate::ui::theme::SMALL)
                                        .color(MUTED),
                                );
                                let clipboard = handle.clipboard();
                                let input=handle.microphone().selected_input();
                                let devices=handle.microphone().input_devices();
                                let name=input.as_ref().map(|id|devices.devices.iter().find(|d|&d.id==id).map(|d|d.name.as_str()).unwrap_or(if devices.error.is_some() {"所選麥克風"}else{"所選裝置已中斷連線"})).unwrap_or("使用系統預設值");
                                if menu_row(ui,"麥克風",name,None,true,true)
                                    .on_hover_text(name).clicked() {
                                    state.page=Page::Microphone;
                                    state.local_error=handle.microphone().refresh_input_devices().err().map(|e|e.to_string());
                                }
                                if mic.enabled {
                                    let label=if mic.pending {"等待遠端確認"}else if mic.capturing {"麥克風正在傳送"}else if mic.remote_active {"正在開啟本機麥克風"}else{"等待遠端應用程式使用麥克風"};
                                    ui.label(RichText::new(label).color(MUTED));
                                    if mic.capturing {
                                        ui.add(egui::ProgressBar::new(mic.level.clamp(0.0,1.0)).text(&mic.device));
                                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                                    }
                                    if mic.error.is_some() && menu_row(ui,"重新連接麥克風","",None,true,false).clicked() {handle.microphone().retry();}
                                }
                                let clip = clipboard.snapshot();
                                let mut enabled = clip.enabled;
                                if switch_row(ui, "剪貼簿同步", &mut enabled)
                                    .on_hover_text("為這台裝置記住開關。鍵盤與滑鼠控制準備完成且遠端允許時同步，不儲存剪貼簿內容")
                                    .changed() {
                                    if let Err(error) = handle.set_clipboard_enabled(enabled) {
                                        state.local_error = Some(error.to_string());
                                    }
                                }
                                if enabled {
                                    let mut files = clip.files;
                                    if switch_row(ui, "檔案複製", &mut files)
                                        .on_hover_text("為這台裝置記住檔案複製開關")
                                        .changed() {
                                        handle.set_clipboard_files(files);
                                    }
                                    #[cfg(target_os = "macos")]
                                    if files && clip.active {
                                        if !clip.files_allowed {
                                            ui.label(RichText::new("遠端尚未允許檔案複製").color(MUTED));
                                        } else if matches!(clip.file_copy, Some(crate::features::clipboard::FileCopy::Receiving { .. })) {
                                            ui.label(RichText::new("正在接收檔案，完成後即可在 Finder 貼上").color(MUTED));
                                            ctx.request_repaint_after(std::time::Duration::from_millis(200));
                                        }
                                    }
                                    if let Some(reason) = snapshot.clipboard_wait {
                                        ui.label(RichText::new(reason).color(MUTED));
                                    }
                                    crate::ui::controls::observe_notice(ui.ctx(), "clipboard-error", "剪貼簿同步失敗", crate::ui::controls::DialogIcon::Error, clip.error.as_deref());
                                }
                                let privacy = &snapshot.privacy;
                                let mut black = privacy.enabled;
                                let response = ui
                                    .add_enabled_ui(privacy.supported && !privacy.pending, |ui| {
                                        switch_row(ui, "隱藏遠端螢幕", &mut black)
                                    })
                                    .inner;
                                if response.changed() {
                                    state.local_error = handle
                                        .set_privacy_screen(black)
                                        .err()
                                        .map(|e| e.to_string());
                                }
                                response.on_hover_text(if !privacy.supported {
                                    "遠端不支援螢幕隱私保護"
                                } else if privacy.pending {
                                    "等待被控端確認"
                                } else {
                                    "隱藏遠端電腦的螢幕內容，只有你能在此查看。之後連線時會自動套用，連線結束後恢復顯示。"
                                });
                                if snapshot.host_setting_pending || privacy.pending {
                                    ui.label(RichText::new("正在等待被控端確認隱私權設定").color(MUTED));
                                }
                                let mut mute = snapshot.host_mute.unwrap_or(false);
                                let response = ui
                                    .add_enabled_ui(snapshot.host_mute.is_some() && !snapshot.host_setting_pending, |ui| {
                                        switch_row(ui, "遠端電腦靜音", &mut mute)
                                    })
                                    .inner;
                                if response.changed() {
                                    state.local_error = handle
                                        .set_host_mute(mute)
                                        .err()
                                        .map(|e| e.to_string());
                                }
                                response.on_hover_text(if snapshot.host_mute.is_none() {
                                    "遠端電腦不支援靜音"
                                } else {
                                    "只將遠端電腦的喇叭靜音，本機仍能聽到聲音。連線結束後會恢復原本的音量。"
                                });
                                let mut auto_lock = snapshot.host_auto_lock.unwrap_or(false);
                                let response = ui
                                    .add_enabled_ui(snapshot.host_auto_lock.is_some() && !snapshot.host_setting_pending, |ui| {
                                        switch_row(ui, "連線結束後鎖定螢幕", &mut auto_lock)
                                    })
                                    .inner;
                                if response.changed() {
                                    state.local_error = handle
                                        .set_host_auto_lock(auto_lock)
                                        .err()
                                        .map(|e| e.to_string());
                                }
                                response.on_hover_text(if snapshot.host_auto_lock.is_none() {
                                    "遠端裝置不支援在連線結束後鎖定螢幕"
                                } else {
                                    "連線結束時自動鎖定遠端電腦。下次連線時會沿用這項設定。"
                                });
                                let can_send = snapshot.ready
                                    && !snapshot.mouse_pending
                                    && snapshot.mouse_mode != MouseMode::View
                                    && handle.mouse().supports_ctrl_alt_del()
                                    && !handle.mouse().waiting_for_neutral();
                                if menu_row(ui, "傳送 Ctrl+Alt+Del", "", None, can_send, false)
                                    .on_hover_text(if can_send {
                                        "開啟遠端 Windows 安全選項"
                                    } else {
                                        "請先開啟 Windows 裝置的鍵盤與滑鼠控制並鬆開按鍵"
                                    })
                                    .clicked()
                                {
                                    view.send_ctrl_alt_del = true;
                                }
                            });
                    }
                    Page::DisplayAspect => {
                        let aspect = handle.device_preferences().display_aspect;
                        let preferred = snapshot.screens.iter()
                            .find(|screen| screen.id == screen_id)
                            .and_then(|screen| screen.display.preferred);
                        for value in crate::media::geometry::DisplayAspect::ALL {
                            let available = value != crate::media::geometry::DisplayAspect::Display
                                || preferred.is_some();
                            if menu_row(ui, value.label(), "", Some(aspect == value), available, false).clicked() {
                                handle.set_display_aspect(value);
                            }
                        }
                        section_separator(ui);
                        ui.add(egui::Label::new(
                            RichText::new("僅調整本機畫面比例，不修改遠端解析度。")
                                .size(crate::ui::theme::TINY).color(MUTED),
                        ).wrap());
                        let description = if let Some((width, height)) = preferred {
                            format!("目標顯示器原始尺寸：{width} × {height}")
                        } else if aspect == crate::media::geometry::DisplayAspect::Display {
                            "遠端未提供顯示器原始比例，目前保持畫面比例，可手動選擇。".to_owned()
                        } else {
                            "遠端未提供顯示器原始比例，可手動選擇。".to_owned()
                        };
                        ui.add(egui::Label::new(
                            RichText::new(description)
                                .size(crate::ui::theme::TINY).color(MUTED),
                        ).wrap());
                    }
                    Page::Microphone => {
                        let microphone=handle.microphone();
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("音質").size(crate::ui::theme::SMALL).color(MUTED));
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new("kbps").size(crate::ui::theme::SMALL).color(MUTED));
                            });
                        });
                        let mut quality=microphone.quality();
                        if crate::ui::controls::audio_quality_segments(ui,&mut quality) {
                            if let Err(error)=microphone.set_quality(quality) {state.local_error=Some(error.to_string());}
                        }
                        if let Some(bitrate)=microphone.target_bitrate() {
                            if bitrate<quality.kbps*1000 {ui.label(RichText::new(format!("這次連線目標位元率：{} kbps",bitrate/1000)).color(MUTED));}
                        }
                        ui.add_space(crate::ui::theme::MENU_GROUP_GAP);
                        ui.label(RichText::new("輸入裝置").size(crate::ui::theme::SMALL).color(MUTED));
                        let selected=microphone.selected_input();
                        let inputs=microphone.input_devices();
                        ctx.request_repaint_after(std::time::Duration::from_millis(250));
                        egui::ScrollArea::vertical().id_salt("microphone-input-devices")
                            .max_height(devices_height)
                            .show(ui,|ui| {
                                if menu_row(ui,"使用系統預設值","",Some(selected.is_none()),true,false).clicked() {
                                    microphone.set_input_device(None);
                                }
                                if inputs.updated.is_none() {ui.label(RichText::new("正在讀取麥克風裝置…").color(MUTED));}
                                for input in &inputs.devices {
                                    if menu_row(ui,&input.name,"",Some(selected.as_ref()==Some(&input.id)),true,false)
                                        .on_hover_text(&input.name).clicked() {
                                        microphone.set_input_device(Some(input.id.clone()));
                                    }
                                }
                                if inputs.updated.is_some() && inputs.devices.is_empty() && inputs.error.is_none() {
                                    ui.label(RichText::new("找不到麥克風裝置").color(MUTED));
                                }
                                if inputs.error.is_none() && selected.as_ref().is_some_and(|id| inputs.updated.is_some() && !inputs.devices.iter().any(|d|&d.id==id)) {
                                    ui.label(RichText::new("所選麥克風已中斷連線，請重新連線或選擇其他裝置").color(MUTED));
                                }
                            });
                        crate::ui::controls::observe_notice(ui.ctx(),"microphone-device-query","麥克風裝置",crate::ui::controls::DialogIcon::Error,inputs.error.as_deref());
                    }
                    Page::Mouse => {
                        for (mode, label, description) in [
                            (
                                MouseMode::Smart,
                                "智慧滑鼠",
                                #[cfg(target_os = "macos")]
                                "游標移入畫面就能操作，移出即可回到 Mac。",
                                #[cfg(not(target_os = "macos"))]
                                "根據遠端游標和應用程式狀態切換輸入方式。",
                            ),
                            (
                                MouseMode::Remote,
                                "使用被控端滑鼠",
                                #[cfg(target_os = "macos")]
                                "遊戲用，會鎖定 Mac 游標並傳送相對位移。使用「結束鍵盤與滑鼠控制」快速鍵解除。",
                                #[cfg(not(target_os = "macos"))]
                                "更好的相容性，游標隨視訊顯示，受網路延遲影響。",
                            ),
                            (
                                MouseMode::Local,
                                "使用主控端滑鼠",
                                "本機游標即時回應，部分遊戲或軟體可能不相容。",
                            ),
                        ] {
                            if menu_row(
                                ui,
                                label,
                                "",
                                Some(snapshot.mouse_preference == mode),
                                snapshot.ready
                                    && snapshot.mouse_modes_supported
                                    && !snapshot.mouse_pending,
                                false,
                            )
                            .clicked()
                            {
                                crate::ui::controls::clear_notice(ctx, "remote-input-error");
                                state.local_error = handle
                                    .set_mouse_mode(mode)
                                    .err()
                                    .map(|error| error.to_string());
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(description)
                                        .size(crate::ui::theme::TINY)
                                        .color(MUTED),
                                )
                                .wrap(),
                            );
                            ui.add_space(7.0);
                        }
                        if snapshot.mouse_preference == MouseMode::Local {
                            let mut force = handle.device_preferences().force_local_cursor;
                            if switch_row(ui, "強制顯示本機滑鼠游標", &mut force)
                                .on_hover_text("即使遠端電腦暫時隱藏游標，本機仍會顯示滑鼠游標。")
                                .changed()
                            {
                                handle.set_force_local_cursor(force);
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new("遠端的游標形狀與隱藏狀態一概不看，本機指標一直顯示。")
                                        .size(crate::ui::theme::TINY)
                                        .color(MUTED),
                                )
                                .wrap(),
                            );
                            ui.add_space(7.0);
                        }
                        separator(ui);
                        let preferences = handle.device_preferences();
                        let mut throttle = preferences.mouse_throttle;
                        let mut rate = preferences.mouse_throttle_rate;
                        let mut changed = switch_row(ui, "限制滑鼠回報頻率", &mut throttle).changed();
                        ui.add_enabled_ui(throttle, |ui| {
                            ui.horizontal(|ui| {
                                for choice in crate::features::remote_input::MouseThrottleRate::ALL {
                                    if ui.add_sized(
                                        [(WIDTH - 12.0) / 3.0, ROW_HEIGHT],
                                        egui::Button::new(choice.label()).selected(rate == choice),
                                    ).clicked() {
                                        changed |= rate != choice;
                                        rate = choice;
                                    }
                                }
                            });
                        });
                        if changed {
                            state.local_error = handle.set_mouse_throttle(throttle, rate).err().map(|e|format!("{e:#}"));
                        }
                        ui.add(egui::Label::new(RichText::new(
                            "降低高回報率滑鼠的輸入負擔。開啟滑鼠加速度時，手感可能變化。"
                        ).size(crate::ui::theme::TINY).color(MUTED)).wrap());
                        separator(ui);
                        ui.add_space(7.0);
                        ui.label(
                            RichText::new(format!(
                                "結束控制快速鍵：{}",
                                crate::application::viewer_shortcuts::label(
                                    crate::application::viewer_shortcuts::Action::ReleaseMouse
                                )
                            ))
                            .size(crate::ui::theme::TINY)
                            .color(MUTED),
                        );
                    }
                    Page::Custom => {
                        if !snapshot.custom_bitrate_supported {
                            state.page = Page::Quality;
                            state.dirty = false;
                            settings = snapshot.settings;
                            return;
                        }
                        settings.custom_bitrate_mbps = settings.custom_bitrate_mbps.min(snapshot.custom_bitrate_limit);
                        ui.add_enabled_ui(snapshot.ready, |ui| {
                            state.dirty |= bitrate_editor(
                                ui,
                                &mut settings.custom_bitrate_mbps,
                                multi_screen,
                                snapshot.custom_bitrate_limit,
                            );
                            ui.add_space(16.0);
                            let can_apply = state.dirty
                                || state.local_error.is_some()
                                || snapshot.last_error.is_some();
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(if state.dirty { "尚未套用" } else { "" })
                                        .size(crate::ui::theme::TINY)
                                        .color(MUTED),
                                );
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add_enabled(
                                            can_apply,
                                            egui::Button::new("套用")
                                                .fill(if can_apply { ACCENT } else { HOVER })
                                                .stroke(Stroke::NONE)
                                                .min_size(vec2(76.0, 30.0)),
                                        )
                                        .clicked()
                                    {
                                        action = Some(Action::Apply);
                                    }
                                });
                            });
                        });
                    }
                }
                if state.page != Page::Display {
                    crate::ui::controls::observe_notice(ui.ctx(), "stream-settings-error", "設定未生效", crate::ui::controls::DialogIcon::Error, state.local_error.as_deref().or(snapshot.cursor_error.as_deref()).or(snapshot.last_error.as_deref()).or(snapshot.network.error.as_deref()));
                    crate::ui::controls::observe_notice(ui.ctx(), "stream-settings-save", "設定未儲存", crate::ui::controls::DialogIcon::Error, snapshot.persistence_error.as_deref());
                }
            });
        });
    if let Some((target, proposed)) = state.format_confirm {
        let current = handle.snapshot().settings;
        let response = egui::Modal::new(egui::Id::new("stream-format-confirmation"))
            .frame(crate::ui::controls::dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(340.0);
                let close = crate::ui::controls::dialog_header(
                    ui,
                    "調整顯示效果？",
                    crate::ui::controls::DialogIcon::Info,
                    true,
                );
                ui.label("雙方裝置需要使用以下組合：");
                ui.label(format!(
                    "{} · {} · {}",
                    proposed.quality.label(),
                    if proposed.true_color {
                        "YUV 4:4:4"
                    } else {
                        "YUV 4:2:0"
                    },
                    if proposed.hdr { "HDR" } else { "SDR" }
                ));
                if proposed.quality != current.quality {
                    ui.label("畫質會一併調整。");
                }
                let (apply, cancel) = crate::ui::controls::dialog_actions(
                    ui,
                    Some(crate::ui::controls::DialogAction::new("套用")),
                    Some("取消"),
                );
                {
                    if close || cancel {
                        state.format_confirm = None;
                    }
                    if apply {
                        state.local_error = handle
                            .apply_format(target, proposed)
                            .err()
                            .map(|e| e.to_string());
                        state.format_confirm = None;
                        settings = handle.snapshot().settings;
                        state.dirty = false;
                    }
                }
            });
        if response.should_close() {
            state.format_confirm = None;
        }
    }
    if back {
        state.page = if matches!(
            state.page,
            Page::Mouse | Page::Microphone | Page::DisplayAspect
        ) {
            Page::Advanced
        } else {
            Page::Quality
        };
        state.display.reset();
        state.dirty = false;
        state.local_error = None;
        settings = snapshot.settings;
    } else if let Some(action) = action {
        let result = match action {
            Action::Apply if handle.frame_rate_needs_super_screen(screen_id, settings) => {
                let (width, height, dpi) = topology_menu::local_parameters(ctx, handle, local_size);
                topology_menu::request(
                    ctx,
                    handle,
                    screen_id,
                    crate::features::stream_control::DisplayTopologyAction::FrameRate {
                        settings,
                        width,
                        height,
                        dpi,
                    },
                );
                settings = snapshot.settings;
                Ok(0)
            }
            Action::Apply => handle.apply(settings),
            Action::Color(enabled) | Action::Hdr(enabled) => {
                let hdr_change = matches!(action, Action::Hdr(_));
                match handle.propose_format(
                    (!hdr_change).then_some(enabled),
                    hdr_change.then_some(enabled),
                ) {
                    Ok(proposed) => {
                        let current = handle.snapshot().settings;
                        let extra_change = proposed.quality != current.quality
                            || (hdr_change && proposed.true_color != current.true_color)
                            || (!hdr_change && proposed.hdr != current.hdr);
                        if extra_change {
                            state.format_confirm = Some((screen_id, proposed));
                            Ok(0)
                        } else {
                            let result = handle.apply_format(screen_id, proposed);
                            settings = handle.snapshot().settings;
                            result
                        }
                    }
                    Err(error) => Err(error),
                }
            }
        };
        match result {
            Ok(sequence) => {
                state.local_error = None;
                state.dirty = false;
                tracing::info!(
                    sequence,
                    ?settings,
                    "runtime stream settings requested from GUI"
                );
            }
            Err(error) => state.local_error = Some(error.to_string()),
        }
    }
    state.settings = Some(settings);
    state.open = open && !close;
}
