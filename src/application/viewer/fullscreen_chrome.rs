//! Fullscreen chrome floats over video; it never changes the video/input geometry.
//! Each player draws its own caption inside the floating bar.
use crate::application::viewer_shortcuts::{self, Action};
use crate::ui::controls;
use crate::ui::theme;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "macos", test))]
use crate::ui::chrome::ViewerTop;

#[cfg(any(target_os = "macos", test))]
const REVEAL_DELAY: Duration = Duration::from_millis(200);
#[cfg(any(target_os = "macos", test))]
const LEAVE_DELAY: Duration = Duration::from_millis(450);

const AUTO_COLLAPSE: Duration = Duration::from_millis(1500);
const ENTRY_HINT: Duration = Duration::from_secs(7);

#[derive(Default)]
pub(in crate::application::viewer) struct FullscreenChrome {
    active: bool,
    expanded: bool,
    last_used: Option<Instant>,
    hint_until: Option<Instant>,
    rect: Option<egui::Rect>,
    top_inset: f32,
    #[cfg(any(target_os = "macos", test))]
    menu_zone: Option<ViewerTop>,
    #[cfg(any(target_os = "macos", test))]
    edge_since: Option<Instant>,
    ball_enabled: bool,
    touch_opened: bool,
    ball_rect: Option<egui::Rect>,
    touches: Vec<(winit::event::DeviceId, u64)>,
}

impl FullscreenChrome {
    pub(in crate::application::viewer) fn menu_inset(&self, ctx: &egui::Context) -> f32 {
        if self.active {
            (ctx.content_rect().width() - self.toolbar_width(ctx)) / 2.0
        } else {
            0.0
        }
    }

    #[cfg(any(target_os = "macos", test))]
    pub(super) fn macos_top(&mut self, ctx: &egui::Context, height: f32, zone: ViewerTop) {
        if self.menu_zone.is_none() && !self.ball_enabled {
            self.hint_until = Some(Instant::now() + Duration::from_millis(2500));
        }
        self.top_inset = (height + 6.0) / ctx.zoom_factor();
        self.menu_zone = Some(zone);
    }

    fn toolbar_width(&self, ctx: &egui::Context) -> f32 {
        let width = floating_width(ctx);
        #[cfg(any(target_os = "macos", test))]
        if self.menu_zone.is_some() {
            return mac_toolbar_width(ctx);
        }
        width
    }

    pub(super) fn stream_menu_offset(&self, ctx: &egui::Context) -> egui::Vec2 {
        #[cfg(any(target_os = "macos", test))]
        if self.menu_zone.is_some() {
            return egui::vec2(-10.0 - self.menu_inset(ctx), 52.0 + self.top_inset);
        }
        #[cfg(target_os = "macos")]
        {
            egui::vec2(-12.0, crate::ui::chrome::title_bar_height() + 6.0)
        }
        #[cfg(not(target_os = "macos"))]
        egui::vec2(-114.0 - self.menu_inset(ctx), 52.0)
    }

    fn toolbar_position(&self, ctx: &egui::Context, width: f32) -> egui::Pos2 {
        let screen = ctx.content_rect();
        egui::pos2(
            screen.center().x - width / 2.0,
            screen.top() + self.top_inset,
        )
    }

    pub(in crate::application::viewer) fn sync(&mut self, active: bool) {
        let ball_enabled = crate::media::preferences::fullscreen_floating_ball();
        self.sync_mode(active, ball_enabled);
    }

    fn sync_mode(&mut self, active: bool, ball_enabled: bool) {
        if self.active == active && self.ball_enabled == ball_enabled {
            return;
        }
        *self = Self {
            active,
            ball_enabled,
            ..Self::default()
        };
        if active && !ball_enabled {
            self.hint_until = Some(Instant::now() + ENTRY_HINT);
        }
    }

    pub(in crate::application::viewer) fn owns_pointer(
        &self,
        ctx: &egui::Context,
        relative: bool,
    ) -> bool {
        // Game input keeps its locked cursor: hovering never opens the bar
        // then, the release-control shortcut does. A tap on the ball or the
        // strip keeps the unlocked local pointer while the bar is open, even
        // after the finger lifts or moves away from the floating controls.
        let rect = if self.ball_enabled {
            self.ball_rect
        } else {
            self.rect
        };
        self.active
            && (((self.ball_enabled || self.touch_opened) && self.expanded)
                || (!relative
                    && rect.is_some_and(|rect| {
                        ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| rect.contains(p)))
                    })))
    }

    /// A touchscreen can reach local controls while the game owns the pointer.
    /// Consume its whole activation gesture so it cannot also click the remote.
    pub(in crate::application::viewer) fn intercept_touch(
        &mut self,
        ctx: &egui::Context,
        event: &winit::event::WindowEvent,
    ) -> bool {
        use winit::event::{TouchPhase, WindowEvent};
        if matches!(event, WindowEvent::Focused(false)) {
            self.touches.clear();
        }
        let WindowEvent::Touch(touch) = event else {
            return false;
        };
        let id = (touch.device_id, touch.id);
        if self.touches.contains(&id) {
            if matches!(touch.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                self.touches.retain(|captured| *captured != id);
            }
            return true;
        }
        let position =
            egui::pos2(touch.location.x as f32, touch.location.y as f32) / ctx.pixels_per_point();
        let activation = self.ball_rect.is_some_and(|rect| {
            if self.ball_enabled {
                rect.contains(position)
            } else {
                touch_target(rect).contains(position)
            }
        });
        let dismiss = !self.ball_enabled && self.touch_opened && outside_controls(ctx, position);
        if self.active && touch.phase == TouchPhase::Started && (activation || dismiss) {
            if self.touches.is_empty() {
                if dismiss {
                    self.expanded = false;
                    self.touch_opened = false;
                } else {
                    self.expanded = !self.expanded;
                    self.touch_opened = !self.ball_enabled && self.expanded;
                }
            }
            self.touches.push(id);
            ctx.request_repaint();
            return true;
        }
        false
    }

    /// A press on the video while a player menu is open closes the menu, so
    /// the floating bar can collapse again. The menu blocks remote input, so
    /// this press would otherwise do nothing.
    pub(in crate::application::viewer) fn dismisses_menu(&self, ctx: &egui::Context) -> bool {
        self.active
            && ctx
                .input(|i| {
                    i.pointer
                        .primary_pressed()
                        .then(|| i.pointer.interact_pos())
                        .flatten()
                })
                .is_some_and(|p| outside_controls(ctx, p))
    }

    pub(in crate::application::viewer) fn show<R: Default>(
        &mut self,
        ctx: &egui::Context,
        relative: bool,
        menu_open: bool,
        pending: bool,
        caption: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R {
        if self.ball_enabled {
            return self.show_ball(ctx, caption);
        }
        #[cfg(any(target_os = "macos", test))]
        if let Some(zone) = self.menu_zone {
            let busy =
                menu_open || pending || ctx.any_popup_open() || ctx.input(|i| i.pointer.any_down());
            let now = Instant::now();
            self.update_reveal(ctx, zone, relative, busy, now);
            if !self.expanded {
                if let Some(until) = self.hint_until.filter(|until| now < *until && !busy) {
                    let text = if relative {
                        viewer_shortcuts::binding_label(Action::ReleaseMouse).map_or_else(
                            || "請先釋放滑鼠，再將指標移到螢幕頂端".to_owned(),
                            |key| format!("按 {key} 釋放滑鼠後，將指標移到螢幕頂端"),
                        )
                    } else {
                        "將指標移到螢幕頂端，停留一下即可顯示工具列".to_owned()
                    };
                    paint_hint(ctx, ctx.content_rect().bottom() - 64.0, &text);
                    ctx.request_repaint_after(until.saturating_duration_since(Instant::now()));
                }
            }
            return self.show_toolbar(ctx, caption);
        }
        self.show_strip(ctx, relative, menu_open, pending, caption)
    }

    #[cfg(any(target_os = "macos", test))]
    fn update_reveal(
        &mut self,
        ctx: &egui::Context,
        zone: ViewerTop,
        relative: bool,
        busy: bool,
        now: Instant,
    ) {
        if relative || zone == ViewerTop::Inactive {
            self.expanded = false;
            self.edge_since = None;
            self.rect = None;
            return;
        }
        // Keep checking while the pointer crosses the safe area, even when
        // a stationary remote desktop has no new frames to present.
        let above = matches!(zone, ViewerTop::Edge | ViewerTop::Gap);
        if above {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
        // During fade-out the toolbar is still visible. Returning to it
        // reverses the animation without another dwell at the screen edge.
        if !self.expanded && self.rect.is_some() && (above || self.owns_pointer(ctx, false)) {
            self.expanded = true;
        }
        if !self.expanded {
            if zone != ViewerTop::Edge || busy {
                self.edge_since = None;
                return;
            }
            let since = *self.edge_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(since);
            if elapsed < REVEAL_DELAY {
                ctx.request_repaint_after(REVEAL_DELAY - elapsed);
                return;
            }
            self.hint_until = None;
            self.edge_since = None;
            self.expanded = true;
        }
        if above || busy || self.owns_pointer(ctx, false) {
            self.last_used = Some(now);
            return;
        }
        let idle = now.saturating_duration_since(self.last_used.unwrap_or(now));
        if idle >= LEAVE_DELAY {
            self.expanded = false;
        } else {
            ctx.request_repaint_after(LEAVE_DELAY - idle);
        }
    }
    /// Neither the activation ball nor the caption reserves video space.
    fn show_ball<R: Default>(
        &mut self,
        ctx: &egui::Context,
        caption: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R {
        let screen = ctx.content_rect();
        let size = 44.0;
        let ball = egui::Area::new(egui::Id::new("viewer-fullscreen-ball"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(
                (screen.right() - size - 12.0).max(screen.left()),
                screen.center().y - size / 2.0,
            ))
            .movable(false)
            .show(ctx, |ui| {
                let (rect, response) =
                    ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::click());
                let fill = if response.hovered() || self.expanded {
                    theme::HOVER
                } else {
                    theme::VIEWER_SCRIM
                };
                ui.painter().circle_filled(rect.center(), size / 2.0, fill);
                for y in [-5.0, 0.0, 5.0] {
                    let center = rect.center() + egui::vec2(0.0, y);
                    ui.painter().line_segment(
                        [center - egui::vec2(8.0, 0.0), center + egui::vec2(8.0, 0.0)],
                        egui::Stroke::new(1.5, theme::TEXT),
                    );
                }
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        if self.expanded {
                            "收合工具列"
                        } else {
                            "展開工具列"
                        },
                    )
                });
                if response.clicked()
                    && response
                        .interact_pointer_pos()
                        .is_some_and(|p| rect.contains(p))
                {
                    self.expanded = !self.expanded;
                    ctx.request_repaint();
                }
                rect
            });
        self.ball_rect = Some(ball.inner);
        self.show_toolbar(ctx, caption)
    }

    fn show_toolbar<R: Default>(
        &mut self,
        ctx: &egui::Context,
        caption: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R {
        let id = egui::Id::new("viewer-fullscreen-toolbar");
        let opacity = self.toolbar_opacity(ctx, id);
        if !self.expanded && opacity <= 0.0 {
            self.rect = None;
            return R::default();
        }
        let width = self.toolbar_width(ctx);
        let mut action = R::default();
        let toolbar = egui::Area::new(id)
            .fade_in(!cfg!(target_os = "macos"))
            .order(egui::Order::Foreground)
            .fixed_pos(self.toolbar_position(ctx, width + 2.0))
            .movable(false)
            .show(ctx, |ui| {
                ui.multiply_opacity(opacity);
                action = toolbar_frame(ui, width, caption);
            });
        self.rect = Some(toolbar.response.rect);
        action
    }

    fn toolbar_opacity(&self, ctx: &egui::Context, id: egui::Id) -> f32 {
        if !cfg!(target_os = "macos") {
            return if self.expanded { 1.0 } else { 0.0 };
        }
        let fade = id.with("opacity");
        if !self.expanded && self.rect.is_none() {
            // A mode change, focus loss or pointer lock clears the hit area immediately.
            return ctx.animate_bool_with_time(fade, false, 0.0);
        }
        // Use the same easing as Area's built-in fade-in in both directions.
        // Easing the progress itself also keeps reversals continuous.
        egui::emath::easing::quadratic_out(ctx.animate_bool(fade, self.expanded))
    }

    /// `menu_open` covers the player's own menus and `pending` any work the
    /// caption shows in progress; both keep the bar expanded.
    fn show_strip<R: Default>(
        &mut self,
        ctx: &egui::Context,
        relative: bool,
        menu_open: bool,
        pending: bool,
        caption: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R {
        {
            self.ball_rect = None;
            let pressed = ctx.input(|i| {
                i.pointer
                    .primary_pressed()
                    .then(|| i.pointer.interact_pos())
                    .flatten()
            });
            let dismiss = self.touch_opened && pressed.is_some_and(|p| outside_controls(ctx, p));
            if dismiss && !menu_open && !pending {
                self.expanded = false;
                self.touch_opened = false;
            }
        }
        let now = Instant::now();
        let hovering = self.owns_pointer(ctx, relative);
        let menu_open = menu_open || ctx.any_popup_open();
        let busy = menu_open || pending || ctx.input(|i| i.pointer.any_down());
        if hovering || busy {
            self.last_used = Some(now);
        }
        if self.expanded && !busy && !hovering {
            let elapsed = now.saturating_duration_since(self.last_used.unwrap_or(now));
            if elapsed >= AUTO_COLLAPSE {
                self.expanded = false;
            } else {
                ctx.request_repaint_after(AUTO_COLLAPSE - elapsed);
            }
        }
        let mut action = R::default();
        let mut caption = Some(caption);
        let width = floating_width(ctx);
        let surface_width = if self.expanded {
            width + 2.0 // popup frame stroke
        } else {
            theme::VIEWER_FULLSCREEN_HANDLE_HIT_SIZE.x
        };
        // Separate area sizes and an explicit position avoid a one-frame jump
        // when switching between the narrow handle and the full toolbar.
        let response = egui::Area::new(egui::Id::new(("viewer-fullscreen-toolbar", self.expanded)))
            .order(egui::Order::Foreground)
            .fixed_pos(self.toolbar_position(ctx, surface_width))
            .movable(false)
            .show(ctx, |ui| {
                if self.expanded {
                    egui::Frame::popup(ui.style())
                        .fill(theme::BG)
                        .corner_radius(theme::PANEL_RADIUS)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.set_width(width - 16.0);
                            if let Some(caption) = caption.take() {
                                action = caption(ui);
                            }
                        });
                } else {
                    let (expand, hit_rect) = controls::viewer_fullscreen_handle(ui);
                    {
                        self.ball_rect = Some(hit_rect);
                    }
                    // egui's nearest-widget hit tolerance must not enlarge the
                    // explicitly narrow top-edge activation strip.
                    let inside =
                        ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| hit_rect.contains(p)));
                    // 收起状态下保持沉浸，不因鼠标经过顶部而展开；点击才是明确意图。
                    if !relative && inside && expand.clicked() {
                        self.expanded = true;
                        self.last_used = Some(now);
                        ctx.request_repaint();
                    }
                }
            });
        self.rect = Some(response.response.rect);
        if let Some(until) = self.hint_until.filter(|until| now < *until && !menu_open) {
            show_hint(ctx, response.response.rect.bottom() + 12.0);
            ctx.request_repaint_after(until.saturating_duration_since(now));
        }
        action
    }
}

fn toolbar_frame<R>(ui: &mut egui::Ui, width: f32, caption: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::popup(ui.style())
        .fill(theme::BG)
        .corner_radius(theme::PANEL_RADIUS)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(width - 16.0);
            caption(ui)
        })
        .inner
}

#[cfg(any(target_os = "macos", test))]
fn mac_toolbar_width(ctx: &egui::Context) -> f32 {
    floating_width(ctx).min(900.0)
}

// Only fullscreen floats. In a window the entire title bar is draggable,
// and the video starts immediately below it.
#[cfg(any(target_os = "macos", test))]
pub(super) fn windowed_toolbar(
    ui: &mut egui::Ui,
    id: &'static str,
    drag: impl FnOnce(&mut egui::Ui, egui::Rect),
    caption: impl FnOnce(&mut egui::Ui),
) {
    egui::Panel::top(id)
        .frame(
            egui::Frame::new()
                .fill(theme::BG)
                .inner_margin(egui::Margin::symmetric(8, 4)),
        )
        .show_separator_line(false)
        .exact_size(crate::ui::chrome::title_bar_height())
        .show(ui, |ui| {
            let row = ui.available_rect_before_wrap();
            drag(ui, row);
            ui.set_width(row.width());
            caption(ui);
        });
}

fn floating_width(ctx: &egui::Context) -> f32 {
    (ctx.content_rect().width() - 24.0).clamp(32.0, theme::VIEWER_FLOATING_WIDTH)
}

/// 觸控熱區比滑鼠點擊區寬，兩者都對齊收合橫條。
fn touch_target(handle: egui::Rect) -> egui::Rect {
    let size = theme::VIEWER_FULLSCREEN_HANDLE_TOUCH_SIZE;
    egui::Rect::from_min_size(
        egui::pos2(handle.center().x - size.x / 2.0, handle.top()),
        size,
    )
}

fn show_hint(ctx: &egui::Context, top: f32) {
    let fullscreen = viewer_shortcuts::label(Action::Fullscreen);
    let release = viewer_shortcuts::label(Action::ReleaseMouse);
    let mut text = String::from("已進入全螢幕 · 按一下頂端的橫條即可展開工具列並結束全螢幕");
    if fullscreen != "未設定" {
        text.push_str(&format!("\n結束全螢幕：{fullscreen}"));
    }
    text.push_str("\n點一下頂端橫條展開工具列，點一下畫面即可收合");
    if release != "未設定" {
        text.push_str(&format!("\n遊戲滑鼠鎖定時，先按 {release} 釋放鍵盤與滑鼠"));
    }
    paint_hint(ctx, top, &text);
}

fn paint_hint(ctx: &egui::Context, top: f32, text: &str) {
    // Paint only: this reminder must never intercept desktop input or focus.
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        egui::Id::new("viewer-fullscreen-hint"),
    ));
    let galley = painter.layout(
        text.to_owned(),
        egui::FontId::proportional(theme::SMALL),
        theme::TEXT,
        (ctx.content_rect().width() - 48.0).max(1.0),
    );
    let rect = egui::Rect::from_min_size(
        egui::pos2(
            ctx.content_rect().center().x - galley.size().x / 2.0 - 12.0,
            top,
        ),
        galley.size() + egui::vec2(24.0, 16.0),
    );
    painter.rect_filled(rect, theme::PANEL_RADIUS, theme::VIEWER_SCRIM);
    painter.galley(rect.min + egui::vec2(12.0, 8.0), galley, theme::TEXT);
}

fn outside_controls(ctx: &egui::Context, position: egui::Pos2) -> bool {
    !ctx.any_popup_open()
        && ctx.memory(|memory| memory.top_modal_layer().is_none())
        && ctx
            .layer_id_at(position)
            .is_none_or(|layer| layer.order == egui::Order::Background)
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::event::{DeviceId, Touch, TouchPhase, WindowEvent};

    fn touch(id: u64, phase: TouchPhase, x: f64, y: f64) -> WindowEvent {
        WindowEvent::Touch(Touch {
            device_id: DeviceId::dummy(),
            phase,
            location: winit::dpi::PhysicalPosition::new(x, y),
            force: None,
            id,
        })
    }

    #[test]
    fn a_ball_tap_unlocks_local_controls_until_explicitly_collapsed() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, true);
        assert!(!chrome.expanded);
        chrome.ball_rect = Some(egui::Rect::from_min_size(
            egui::pos2(100.0, 100.0),
            egui::Vec2::splat(44.0),
        ));
        assert!(!chrome.intercept_touch(&ctx, &touch(1, TouchPhase::Started, 40.0, 40.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Started, 120.0, 120.0)));
        assert!(chrome.expanded);
        assert!(chrome.owns_pointer(&ctx, true));
        assert!(chrome.intercept_touch(&ctx, &touch(4, TouchPhase::Started, 120.0, 120.0)));
        assert!(chrome.expanded);
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Moved, 80.0, 80.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Ended, 80.0, 80.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(4, TouchPhase::Cancelled, 120.0, 120.0)));
        assert!(chrome.owns_pointer(&ctx, true));
        assert!(chrome.intercept_touch(&ctx, &touch(3, TouchPhase::Started, 120.0, 120.0)));
        assert!(!chrome.expanded);
        assert!(chrome.intercept_touch(&ctx, &touch(3, TouchPhase::Ended, 120.0, 120.0)));
        assert!(!chrome.owns_pointer(&ctx, true));
        chrome.sync_mode(false, true);
        assert!(chrome.ball_rect.is_none());
        assert!(chrome.touches.is_empty());
    }

    #[test]
    fn switching_fullscreen_controls_clears_hits_and_touch_capture() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, false);
        assert!(!chrome.expanded);
        assert!(!chrome.ball_enabled);
        chrome.expanded = false;
        chrome.ball_rect = Some(egui::Rect::from_min_size(
            egui::pos2(100.0, 0.0),
            egui::vec2(72.0, 16.0),
        ));
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Started, 120.0, 8.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Ended, 120.0, 8.0)));
        assert!(chrome.owns_pointer(&ctx, true));
        assert!(chrome.intercept_touch(&ctx, &touch(3, TouchPhase::Started, 300.0, 300.0)));
        assert!(!chrome.expanded);
        assert!(!chrome.owns_pointer(&ctx, true));
        assert!(chrome.intercept_touch(&ctx, &touch(3, TouchPhase::Ended, 300.0, 300.0)));
        chrome.touches.push((DeviceId::dummy(), 1));
        chrome.touch_opened = true;
        chrome.ball_rect = Some(egui::Rect::EVERYTHING);
        chrome.sync_mode(true, true);
        assert!(!chrome.expanded);
        assert!(chrome.ball_enabled);
        assert!(chrome.touches.is_empty());
        assert!(chrome.ball_rect.is_none());
        assert!(!chrome.touch_opened);
        chrome.sync_mode(true, false);
        assert!(!chrome.expanded);
        assert!(!chrome.ball_enabled);
    }

    #[test]
    fn entering_fullscreen_starts_collapsed_and_hovering_does_not_expand() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, false);
        assert!(!chrome.expanded);
        for _ in 0..3 {
            draw_strip(
                &ctx,
                &mut chrome,
                vec![egui::Event::PointerMoved(egui::pos2(400.0, 5.0))],
                false,
            );
            assert!(!chrome.expanded);
        }
        assert!(chrome.ball_rect.unwrap().width() <= 96.0);
        assert!(!chrome.ball_rect.unwrap().contains(egui::pos2(500.0, 5.0)));
    }

    fn draw_strip(
        ctx: &egui::Context,
        chrome: &mut FullscreenChrome,
        events: Vec<egui::Event>,
        relative: bool,
    ) {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                chrome.show(ui.ctx(), relative, false, false, |ui| {
                    ui.label("toolbar");
                });
            },
        );
        output.textures_delta.clear();
    }

    fn click(ctx: &egui::Context, chrome: &mut FullscreenChrome, at: egui::Pos2, relative: bool) {
        for pressed in [true, false] {
            draw_strip(
                ctx,
                chrome,
                vec![egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
                relative,
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_windowed_toolbar_fills_the_window_and_only_fullscreen_floats() {
        for width in [760.0, 1280.0, 1920.0] {
            let ctx = egui::Context::default();
            let mut chrome = FullscreenChrome::default();
            let mut row = egui::Rect::NOTHING;
            let mut video_top = 0.0;
            let mut draw = |fullscreen| {
                for _ in 0..3 {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 600.0),
                        )),
                        ..Default::default()
                    };
                    let mut output = ctx.run_ui(input, |ui| {
                        let caption = |ui: &mut egui::Ui| {
                            ui.set_min_height(theme::WINDOW_TITLE_CONTENT_HEIGHT);
                            row = ui.min_rect();
                        };
                        chrome.sync_mode(fullscreen, false);
                        if fullscreen {
                            chrome.macos_top(ui.ctx(), 0.0, ViewerTop::Edge);
                            chrome.expanded = true;
                            chrome.show(ui.ctx(), false, false, false, caption);
                        } else {
                            windowed_toolbar(ui, "viewer", |_, _| {}, caption);
                        }
                        video_top = ui.available_rect_before_wrap().top();
                    });
                    output.textures_delta.clear();
                }
                (row, chrome.stream_menu_offset(&ctx), video_top)
            };
            let (windowed, settings, top) = draw(false);
            let (fullscreen, popup, overlay_top) = draw(true);
            assert_eq!(windowed.left(), 8.0);
            assert_eq!(windowed.right(), width - 8.0);
            assert_eq!(windowed.height(), fullscreen.height());
            assert_eq!(top, 44.0);
            assert_eq!(settings, egui::vec2(-12.0, top + 6.0));
            assert_eq!(fullscreen.center().x, width / 2.0);
            assert_eq!(fullscreen.width(), (width - 24.0).min(900.0) - 16.0);
            assert_eq!(popup.x, fullscreen.right() - width - 2.0);
            assert_eq!(overlay_top, 0.0);
            let (caption, buttons) = crate::ui::chrome::title_regions(windowed, true);
            assert_eq!(buttons.left(), windowed.left());
            assert_eq!(buttons.right(), caption.left());
            assert!(caption.width() >= 580.0);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_toolbar_buttons_take_clicks_before_the_window_drag_region() {
        let ctx = egui::Context::default();
        let mut button = egui::Pos2::ZERO;
        let mut clicked = false;
        let mut dragged = false;
        for step in 0..5 {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(760.0, 520.0),
                )),
                ..Default::default()
            };
            if step >= 2 {
                input.events.push(egui::Event::PointerMoved(button));
            }
            if step >= 3 {
                input.events.push(egui::Event::PointerButton {
                    pos: button,
                    button: egui::PointerButton::Primary,
                    pressed: step == 3,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut output = ctx.run_ui(input, |ui| {
                windowed_toolbar(
                    ui,
                    "viewer",
                    |ui, rect| {
                        let drag =
                            ui.interact(rect, ui.id().with("drag"), egui::Sense::click_and_drag());
                        dragged |= drag.clicked() || drag.dragged();
                    },
                    |ui| {
                        ui.set_min_height(theme::WINDOW_TITLE_CONTENT_HEIGHT);
                        let (_, buttons) = crate::ui::chrome::title_regions(ui.min_rect(), true);
                        let mut controls = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(buttons.shrink2(egui::vec2(4.0, 0.0)))
                                .layout(egui::Layout::left_to_right(egui::Align::Center)),
                        );
                        let response = controls::viewer_caption_button(
                            &mut controls,
                            controls::ViewerCaptionIcon::Close,
                            false,
                            "關閉",
                        );
                        button = response.rect.center();
                        clicked |= response.clicked();
                    },
                );
            });
            output.textures_delta.clear();
        }
        assert!(clicked && !dragged);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_toolbar_fades_out_and_can_reverse_before_it_disappears() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, false);
        chrome.macos_top(&ctx, 0.0, ViewerTop::Desktop);
        let mut time = 0.0;
        let mut frame = |chrome: &mut FullscreenChrome, events| {
            time += 0.02;
            let mut opacity = 0.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    predicted_dt: 0.02,
                    events,
                    ..Default::default()
                },
                |ui| {
                    chrome.show(ui.ctx(), false, false, false, |ui| {
                        opacity = ui.opacity();
                        ui.set_min_height(theme::WINDOW_TITLE_CONTENT_HEIGHT);
                    });
                },
            );
            output.textures_delta.clear();
            opacity
        };
        assert_eq!(frame(&mut chrome, vec![]), 0.0);
        chrome.macos_top(&ctx, 0.0, ViewerTop::Edge);
        chrome.edge_since = Some(Instant::now() - REVEAL_DELAY);
        frame(&mut chrome, vec![]);
        let opening = frame(&mut chrome, vec![]);
        assert!(opening > 0.0 && opening < 1.0);
        for _ in 0..12 {
            frame(&mut chrome, vec![]);
        }
        assert_eq!(frame(&mut chrome, vec![]), 1.0);
        let center = chrome.rect.unwrap().center();
        chrome.macos_top(&ctx, 0.0, ViewerTop::Desktop);
        chrome.last_used = Some(Instant::now() - LEAVE_DELAY);
        let first = frame(&mut chrome, vec![]);
        let second = frame(&mut chrome, vec![]);
        assert!(1.0 > first && first > second && second > 0.0);
        assert!(!chrome.expanded && !outside_controls(&ctx, center));
        let returning = frame(&mut chrome, vec![egui::Event::PointerMoved(center)]);
        assert!(chrome.expanded && returning > second && returning < 1.0);
        chrome.last_used = Some(Instant::now() - LEAVE_DELAY);
        frame(&mut chrome, vec![egui::Event::PointerGone]);
        for _ in 0..12 {
            frame(&mut chrome, vec![]);
        }
        assert!(chrome.rect.is_none() && outside_controls(&ctx, center));
    }
    #[test]
    fn mac_toolbar_reveals_on_dwell_and_leaves_no_handle() {
        use ViewerTop::*;
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, false);
        chrome.macos_top(&ctx, 0.0, Edge);
        draw_strip(&ctx, &mut chrome, vec![], false);
        assert!(!chrome.expanded && chrome.rect.is_none() && chrome.ball_rect.is_none());
        let now = Instant::now();
        for (zone, locked, busy) in [
            (Desktop, false, false),
            (Edge, true, false),
            (Edge, false, true),
        ] {
            chrome.update_reveal(&ctx, Edge, false, false, now);
            chrome.update_reveal(&ctx, zone, locked, busy, now + REVEAL_DELAY);
            assert!(!chrome.expanded && chrome.edge_since.is_none());
        }
        chrome.edge_since = Some(now - REVEAL_DELAY);
        draw_strip(&ctx, &mut chrome, vec![], false);
        chrome.macos_top(&ctx, 0.0, Gap);
        draw_strip(&ctx, &mut chrome, vec![], false);
        let toolbar = chrome.rect.unwrap();
        assert_eq!(toolbar.top(), 6.0);
        assert!(outside_controls(&ctx, egui::pos2(400.0, 4.0)));
        assert_eq!(chrome.stream_menu_offset(&ctx), egui::vec2(-22.0, 58.0));
        chrome.macos_top(&ctx, 0.0, Desktop);
        draw_strip(
            &ctx,
            &mut chrome,
            vec![egui::Event::PointerMoved(toolbar.center())],
            false,
        );
        assert!(chrome.owns_pointer(&ctx, false));
        draw_strip(&ctx, &mut chrome, vec![egui::Event::PointerGone], false);
        chrome.update_reveal(&ctx, Desktop, false, true, now + LEAVE_DELAY);
        assert!(chrome.expanded);
        chrome.last_used = Some(now - LEAVE_DELAY);
        draw_strip(&ctx, &mut chrome, vec![], false);
        for _ in 0..20 {
            if chrome.rect.is_none() {
                break;
            }
            draw_strip(&ctx, &mut chrome, vec![], false);
        }
        assert!(!chrome.expanded && chrome.rect.is_none());
        assert!(outside_controls(&ctx, toolbar.center()));
        chrome.expanded = true;
        chrome.update_reveal(&ctx, Inactive, false, false, now);
        assert!(!chrome.expanded);
        chrome.sync_mode(false, false);
        let offset = if cfg!(target_os = "macos") {
            egui::vec2(-12.0, 50.0)
        } else {
            egui::vec2(-114.0, 52.0)
        };
        assert_eq!(chrome.stream_menu_offset(&ctx), offset);
    }

    #[test]
    fn floating_ball_toolbar_clears_the_safe_area_at_different_scales() {
        for (retina, zoom, height) in [(1.0, 1.0, 24.0), (2.0, 1.0, 30.0), (2.0, 1.5, 38.0)] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let mut chrome = FullscreenChrome::default();
            chrome.sync_mode(true, true);
            chrome.expanded = true;
            for _ in 0..3 {
                let mut input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280.0, 800.0),
                    )),
                    ..Default::default()
                };
                input
                    .viewports
                    .get_mut(&egui::ViewportId::ROOT)
                    .unwrap()
                    .native_pixels_per_point = Some(retina);
                let mut output = ctx.run_ui(input, |ui| {
                    chrome.macos_top(ui.ctx(), height, ViewerTop::Desktop);
                    chrome.show(ui.ctx(), false, false, false, |ui| {
                        ui.set_min_height(theme::WINDOW_TITLE_CONTENT_HEIGHT);
                    });
                });
                output.textures_delta.clear();
            }
            let toolbar = chrome.rect.unwrap();
            let physical_top = toolbar.top() * ctx.pixels_per_point();
            assert!((physical_top - (height + 6.0) * retina).abs() <= 1.0);
            assert!(toolbar.bottom() < chrome.stream_menu_offset(&ctx).y);
            assert_eq!(
                chrome.ball_rect.unwrap().center().y,
                ctx.content_rect().center().y
            );
        }
    }

    #[test]
    fn only_a_deliberate_click_expands_the_handle_with_an_unlocked_pointer() {
        for relative in [false, true] {
            let ctx = egui::Context::default();
            let mut chrome = FullscreenChrome::default();
            chrome.sync_mode(true, false);
            let at = egui::pos2(400.0, 5.0);
            for _ in 0..3 {
                draw_strip(
                    &ctx,
                    &mut chrome,
                    vec![egui::Event::PointerMoved(at)],
                    relative,
                );
            }
            click(&ctx, &mut chrome, at, relative);
            assert_eq!(chrome.expanded, !relative);
        }
    }

    #[test]
    fn a_tap_keeps_the_wide_touch_target_on_the_small_handle() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, false);
        draw_strip(&ctx, &mut chrome, Vec::new(), false);
        let handle = chrome.ball_rect.unwrap();
        // Outside the 96-point pointer strip, inside the 340-point touch target.
        let x = handle.center().x + 150.0;
        assert!(!handle.contains(egui::pos2(x, 5.0)));
        assert!(chrome.intercept_touch(&ctx, &touch(1, TouchPhase::Started, x as f64, 5.0)));
        assert!(chrome.expanded);
        assert!(chrome.intercept_touch(&ctx, &touch(1, TouchPhase::Ended, x as f64, 5.0)));
        // Below the strip's 14 points a tap still reaches the remote.
        chrome.expanded = false;
        chrome.touch_opened = false;
        assert!(!chrome.intercept_touch(&ctx, &touch(2, TouchPhase::Started, x as f64, 30.0)));
        assert!(!chrome.expanded);
    }

    #[test]
    fn a_press_on_the_video_closes_menus_but_not_one_on_the_controls() {
        fn menu(ui: &mut egui::Ui) {
            egui::Window::new("settings")
                .fixed_pos(egui::pos2(500.0, 40.0))
                .show(ui.ctx(), |ui| ui.label("menu"));
        }
        fn press(ctx: &egui::Context, chrome: &FullscreenChrome, at: egui::Pos2) -> bool {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            input.events = vec![
                egui::Event::PointerMoved(at),
                egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let mut dismissed = false;
            let mut output = ctx.run_ui(input, |ui| {
                dismissed = chrome.dismisses_menu(ui.ctx());
                menu(ui);
            });
            output.textures_delta.clear();
            // Release so the next frame starts a fresh press.
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events: vec![egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                menu,
            );
            output.textures_delta.clear();
            dismissed
        }
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        assert!(!press(&ctx, &chrome, egui::pos2(100.0, 400.0)));
        chrome.sync_mode(true, false);
        assert!(press(&ctx, &chrome, egui::pos2(100.0, 400.0)));
        assert!(!press(&ctx, &chrome, egui::pos2(510.0, 50.0)));
    }
}
