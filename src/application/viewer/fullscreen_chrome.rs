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

#[cfg(any(target_os = "macos", test))]
struct ToolbarGrab {
    pointer_x: f32,
    horizontal: f32,
}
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
    /// 相對可移動範圍的水平位置，-1 靠左，0 置中，1 靠右。
    #[cfg(any(target_os = "macos", test))]
    horizontal: f32,
    #[cfg(any(target_os = "macos", test))]
    grab: Option<ToolbarGrab>,
    #[cfg(any(target_os = "macos", test))]
    pending_offset: Option<i16>,
    ball_enabled: bool,
    touch_opened: bool,
    ball_rect: Option<egui::Rect>,
    touches: Vec<(winit::event::DeviceId, u64)>,
}

impl FullscreenChrome {
    pub(in crate::application::viewer) fn menu_inset(&self, ctx: &egui::Context) -> f32 {
        if self.active {
            ctx.content_rect().right() - self.toolbar_center(ctx) - self.toolbar_width(ctx) / 2.0
        } else {
            0.0
        }
    }

    #[cfg(any(target_os = "macos", test))]
    pub(super) fn macos_top(
        &mut self,
        ctx: &egui::Context,
        height: f32,
        zone: ViewerTop,
        pointer_x: f32,
    ) {
        if self.menu_zone.is_none() && !self.ball_enabled {
            self.hint_until = Some(Instant::now() + Duration::from_millis(2500));
        }
        self.top_inset = (height + 6.0) / ctx.zoom_factor();
        // AppKit 回報相對於所在螢幕的點數，與上方相機安全區使用同一座標系。
        self.menu_zone = Some(zone);
        let width = self.toolbar_width(ctx) + 2.0; // 左右各 1 點的外框
        let left = self.toolbar_position(ctx, width).x;
        if matches!(zone, ViewerTop::Edge | ViewerTop::Gap)
            && !(left..left + width).contains(&(pointer_x / ctx.zoom_factor()))
        {
            self.menu_zone = Some(ViewerTop::Desktop);
        }
        if zone == ViewerTop::Inactive {
            self.grab = None;
        }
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

    #[cfg(target_os = "macos")]
    pub(super) fn restore_toolbar_offset(&mut self, offset: Option<i16>) {
        if self.grab.is_none() {
            self.horizontal =
                (f32::from(offset.unwrap_or_default()) / f32::from(i16::MAX)).clamp(-1.0, 1.0);
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn take_toolbar_offset(&mut self) -> Option<i16> {
        self.pending_offset.take()
    }

    #[cfg(any(target_os = "macos", test))]
    fn travel(&self, ctx: &egui::Context) -> f32 {
        ((ctx.content_rect().width() - self.toolbar_width(ctx)) / 2.0 - 12.0).max(0.0)
    }

    fn toolbar_center(&self, ctx: &egui::Context) -> f32 {
        let center = ctx.content_rect().center().x;
        #[cfg(any(target_os = "macos", test))]
        if self.menu_zone.is_some() {
            return center + self.horizontal * self.travel(ctx);
        }
        center
    }
    fn toolbar_position(&self, ctx: &egui::Context, width: f32) -> egui::Pos2 {
        let screen = ctx.content_rect();
        egui::pos2(
            self.toolbar_center(ctx) - width / 2.0,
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
            #[cfg(any(target_os = "macos", test))]
            horizontal: self.horizontal,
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
        #[cfg(any(target_os = "macos", test))]
        if self.active && self.grab.is_some() {
            return true;
        }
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
                    let where_to = match self.horizontal {
                        x if x < -0.1 => "螢幕頂端偏左的工具列位置",
                        x if x > 0.1 => "螢幕頂端偏右的工具列位置",
                        _ => "螢幕頂端中央",
                    };
                    let text = if relative {
                        viewer_shortcuts::binding_label(Action::ReleaseMouse).map_or_else(
                            || format!("請先釋放滑鼠，再將指標移到{where_to}"),
                            |key| format!("按 {key} 釋放滑鼠後，將指標移到{where_to}"),
                        )
                    } else {
                        format!("在{where_to}停一下即可展開，拖曳空白處可移動，按兩下可置中")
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
            self.grab = None;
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
        // egui 在本幀開始時就完成命中測試。先套用位移，再排版，工具列才不會落後一幀。
        #[cfg(any(target_os = "macos", test))]
        if self.menu_zone.is_some() {
            self.drag_toolbar(ctx);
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
        #[cfg(any(target_os = "macos", test))]
        if self.grab.is_some() {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        }
        action
    }

    #[cfg(any(target_os = "macos", test))]
    pub(super) fn drag_space(ui: &egui::Ui, tabs: egui::Rect, tabs_end: f32, metrics_left: f32) {
        // 頁籤超出可見範圍時，從捲動區外側開始留白。兩側再各避開 3 點。
        let start = tabs_end.clamp(tabs.left(), tabs.right());
        let space = egui::Rect::from_min_max(
            egui::pos2(start + 3.0, tabs.top()),
            egui::pos2(metrics_left - 3.0, tabs.bottom()),
        );
        if space.is_positive() {
            ui.interact(
                space,
                egui::Id::new("viewer-toolbar-gap"),
                egui::Sense::click_and_drag(),
            )
            .on_hover_cursor(egui::CursorIcon::Grab);
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn drag_toolbar(&mut self, ctx: &egui::Context) {
        // 只有頁籤與串流資訊之間的空白處能啟動拖曳。按鈕和頁籤不共用此區域。
        let Some(drag) = ctx.read_response(egui::Id::new("viewer-toolbar-gap")) else {
            self.grab = None;
            return;
        };
        if drag.double_clicked()
            && drag
                .interact_pointer_pos()
                .is_some_and(|p| drag.rect.contains(p))
        {
            self.horizontal = 0.0;
            self.grab = None;
            self.pending_offset = Some(0);
            return;
        }
        let travel = self.travel(ctx);
        if travel <= 0.0 {
            self.grab = None;
            return;
        }
        // 按下時就記住起點，避免等到超過 egui 的點擊容許距離才突然跳動。
        if drag.is_pointer_button_down_on() && ctx.input(|i| i.pointer.primary_pressed()) {
            self.grab = ctx
                .input(|i| i.pointer.press_origin())
                .filter(|p| drag.rect.contains(*p))
                .map(|p| ToolbarGrab {
                    pointer_x: p.x,
                    horizontal: self.horizontal,
                });
        }
        let Some(grab) = &self.grab else {
            return;
        };
        // 移動和放開可能落在同一幀，這時 egui 不一定送出拖曳事件。
        // 以放開當下的位置收尾，忽略之後的滑鼠移動。
        let released = ctx.input(|i| {
            i.events.iter().rev().find_map(|event| match event {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    pos,
                    ..
                } => Some(*pos),
                _ => None,
            })
        });
        if let Some(pos) = released.or_else(|| drag.interact_pointer_pos()) {
            let dx = pos.x - grab.pointer_x;
            self.horizontal = (grab.horizontal + dx / travel).clamp(-1.0, 1.0);
        }
        if released.is_some() && self.horizontal != grab.horizontal {
            self.pending_offset = Some((self.horizontal * f32::from(i16::MAX)).round() as i16);
        }
        if released.is_some() || !drag.is_pointer_button_down_on() {
            self.grab = None;
        }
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
                            chrome.macos_top(
                                ui.ctx(),
                                0.0,
                                ViewerTop::Edge,
                                ui.ctx().content_rect().center().x * ui.ctx().zoom_factor(),
                            );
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
    fn mac_drag_moves_the_toolbar_menu_and_reveal_zone_together() {
        use egui::{Event, PointerButton, Pos2, pos2, vec2};
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, false);
        chrome.expanded = true;
        let draw = |chrome: &mut FullscreenChrome,
                    pos: Pos2,
                    press: Option<bool>,
                    next: Option<Pos2>| {
            let mut events = vec![Event::PointerMoved(pos)];
            if let Some(pressed) = press {
                events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            if let Some(next) = next {
                events.push(Event::PointerMoved(next));
            }
            let mut clicked = false;
            let mut raw = egui::RawInput::default();
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(2.0);
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, vec2(1920.0, 1080.0))),
                    events,
                    ..raw
                },
                |ui| {
                    chrome.macos_top(ui.ctx(), 0.0, ViewerTop::Desktop, pos.x);
                    chrome.show(ui.ctx(), false, false, false, |ui| {
                        ui.set_min_height(theme::WINDOW_TITLE_CONTENT_HEIGHT);
                        let row = ui.min_rect();
                        let (content, buttons) = crate::ui::chrome::title_regions(row, true);
                        let mut controls = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(buttons.shrink2(vec2(4.0, 0.0)))
                                .layout(egui::Layout::left_to_right(egui::Align::Center)),
                        );
                        controls.spacing_mut().item_spacing.x = 4.0;
                        use crate::ui::controls::ViewerCaptionIcon::{Close, Minimize, Restore};
                        for icon in [Close, Minimize, Restore] {
                            let response = crate::ui::controls::viewer_caption_button(
                                &mut controls,
                                icon,
                                false,
                                "視窗控制",
                            );
                            if matches!(icon, Minimize) {
                                assert!(!response.dragged());
                                clicked |= response.clicked();
                            }
                        }
                        let tab_rect = egui::Rect::from_min_max(
                            content.left_top() + vec2(90.0, 0.0),
                            content.right_bottom() - vec2(346.0, 0.0),
                        );
                        let mut tabs = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(tab_rect)
                                .layout(egui::Layout::left_to_right(egui::Align::Center)),
                        );
                        crate::ui::controls::screen_tab(
                            &mut tabs, "螢幕 1", true, false, true, false,
                        );
                        let _ = crate::ui::controls::screen_add(&mut tabs, false);
                        FullscreenChrome::drag_space(
                            ui,
                            tab_rect,
                            tabs.next_widget_position().x,
                            content.right() - 310.0,
                        );
                    });
                },
            );
            output.textures_delta.clear();
            clicked
        };
        let frame = |chrome: &mut FullscreenChrome, pos, press| draw(chrome, pos, press, None);
        let button = pos2(571.0, 29.0);
        for _ in 0..4 {
            frame(&mut chrome, button, None);
        }
        frame(&mut chrome, button, Some(true));
        assert!(frame(&mut chrome, button, Some(false)));
        frame(&mut chrome, button, Some(true));
        frame(&mut chrome, button + vec2(2.0, 1.0), None);
        assert!(frame(&mut chrome, button + vec2(2.0, 1.0), Some(false)));
        assert_eq!(chrome.horizontal, 0.0);
        // 從控制項按下後滑向空白區，仍然不能拖走工具列。
        for x in [537.0, 571.0, 605.0, 730.0, 1200.0, 1360.0] {
            let pos = pos2(x, 29.0);
            frame(&mut chrome, pos, None);
            frame(&mut chrome, pos, Some(true));
            frame(&mut chrome, pos2(1000.0, 29.0), None);
            assert!(chrome.grab.is_none());
            frame(&mut chrome, pos2(1000.0, 29.0), Some(false));
            assert_eq!(chrome.horizontal, 0.0);
        }

        let grab = pos2(1000.0, 28.0);
        frame(&mut chrome, grab, None);
        frame(&mut chrome, grab, Some(true));
        // 每次只送一次滑鼠移動，當次繪製就要跟上，包含慢移與快速反向。
        let offsets = [
            0.5, 1.0, 1.5, 2.0, 4.0, 6.0, 8.0, 20.0, 50.0, 120.0, 80.0, -26.0, -230.0,
        ];
        let drawn = offsets.map(|dx| {
            frame(&mut chrome, grab + vec2(dx, 0.0), None);
            chrome.rect.unwrap().center().x - 960.0
        });
        assert_eq!(drawn, offsets);
        frame(&mut chrome, grab + vec2(230.0, 185.0), None);
        assert!(chrome.grab.is_some() && chrome.owns_pointer(&ctx, false));
        assert_eq!(chrome.take_toolbar_offset(), None);
        chrome.restore_toolbar_offset(None);
        assert!(chrome.horizontal > 0.0);
        assert_eq!(chrome.rect.unwrap().center().x, 1190.0);
        assert_eq!(chrome.rect.unwrap().top(), 6.0);
        assert_eq!(chrome.stream_menu_offset(&ctx).x, -290.0);
        for x in [0.0, 1919.0] {
            frame(&mut chrome, pos2(x, 28.0), None);
            let rect = chrome.rect.unwrap();
            assert!(rect.left() >= 10.0 && rect.right() <= 1910.0);
            assert_eq!(chrome.horizontal, if x == 0.0 { -1.0 } else { 1.0 });
        }
        frame(&mut chrome, grab, None);
        assert_eq!(chrome.rect.unwrap().center().x, 960.0);
        frame(&mut chrome, pos2(1919.0, 28.0), Some(false));
        assert!(chrome.grab.is_none());
        assert_eq!(chrome.rect.unwrap().center().x, 960.0 + chrome.travel(&ctx));
        let saved = chrome.take_toolbar_offset();
        assert_eq!(saved, Some(i16::MAX));
        assert_eq!(chrome.take_toolbar_offset(), None);
        let rect = chrome.rect.unwrap();
        let moved_button = button + vec2(rect.center().x - 960.0, 0.0);
        frame(&mut chrome, moved_button, None);
        frame(&mut chrome, moved_button, Some(true));
        assert!(frame(&mut chrome, moved_button, Some(false)));
        assert_eq!(chrome.take_toolbar_offset(), None);
        chrome = FullscreenChrome::default();
        chrome.restore_toolbar_offset(saved);
        chrome.sync_mode(false, false);
        chrome.sync_mode(true, false);
        for (x, expected) in [
            (0.0, ViewerTop::Desktop),
            (960.0, ViewerTop::Desktop),
            (rect.left() - 1.0, ViewerTop::Desktop),
            (rect.left(), ViewerTop::Edge),
            (rect.center().x, ViewerTop::Edge),
            (rect.right() - 1.0, ViewerTop::Edge),
            (rect.right(), ViewerTop::Desktop),
            (1919.0, ViewerTop::Desktop),
        ] {
            chrome.macos_top(&ctx, 0.0, ViewerTop::Edge, x);
            assert_eq!(chrome.menu_zone, Some(expected));
        }
        chrome.expanded = true;
        let gap = rect.center();
        // 讓先前點擊最小化按鈕的時間超過 egui 的連按判定範圍。
        ctx.input_mut(|i| i.time += 1.0);
        for _ in 0..4 {
            frame(&mut chrome, gap, None);
        }
        assert_eq!(chrome.rect.unwrap(), rect);
        frame(&mut chrome, gap, Some(true));
        frame(&mut chrome, gap, Some(false));
        assert_eq!(chrome.take_toolbar_offset(), None);
        assert_eq!(chrome.horizontal, 1.0);
        frame(&mut chrome, gap, Some(true));
        frame(&mut chrome, gap, Some(false));
        assert_eq!(chrome.take_toolbar_offset(), Some(0));
        assert_eq!(chrome.rect.unwrap().center().x, 960.0);
        assert_eq!(chrome.stream_menu_offset(&ctx).x, -520.0);
        chrome.macos_top(&ctx, 0.0, ViewerTop::Edge, 960.0);
        assert_eq!(chrome.menu_zone, Some(ViewerTop::Edge));

        // 下一次重繪前已拖完並放開，仍要使用放開時的座標。
        let start = pos2(1000.0, 28.0);
        frame(&mut chrome, start, None);
        frame(&mut chrome, start, Some(true));
        draw(
            &mut chrome,
            start - vec2(42.5, 0.0),
            Some(false),
            Some(start),
        );
        assert_eq!(chrome.rect.unwrap().center().x, 917.5);
        assert!(chrome.take_toolbar_offset().is_some_and(|x| x < 0));
    }

    #[test]
    fn mac_reveal_dwell_does_not_carry_across_the_rest_of_the_top_edge() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, false);
        let now = Instant::now();
        let center = ctx.content_rect().center().x;
        for (x, elapsed) in [(center, 0), (center + 460.0, 210), (center, 220)] {
            chrome.macos_top(&ctx, 0.0, ViewerTop::Edge, x);
            chrome.update_reveal(
                &ctx,
                chrome.menu_zone.unwrap(),
                false,
                false,
                now + Duration::from_millis(elapsed),
            );
            assert!(!chrome.expanded);
        }
        chrome.update_reveal(
            &ctx,
            ViewerTop::Edge,
            false,
            false,
            now + Duration::from_millis(421),
        );
        assert!(chrome.expanded);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_toolbar_fades_out_and_can_reverse_before_it_disappears() {
        let ctx = egui::Context::default();
        let mut chrome = FullscreenChrome::default();
        chrome.sync_mode(true, false);
        chrome.macos_top(
            &ctx,
            0.0,
            ViewerTop::Desktop,
            ctx.content_rect().center().x * ctx.zoom_factor(),
        );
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
        chrome.macos_top(
            &ctx,
            0.0,
            ViewerTop::Edge,
            ctx.content_rect().center().x * ctx.zoom_factor(),
        );
        chrome.edge_since = Some(Instant::now() - REVEAL_DELAY);
        frame(&mut chrome, vec![]);
        let opening = frame(&mut chrome, vec![]);
        assert!(opening > 0.0 && opening < 1.0);
        for _ in 0..12 {
            frame(&mut chrome, vec![]);
        }
        assert_eq!(frame(&mut chrome, vec![]), 1.0);
        let center = chrome.rect.unwrap().center();
        chrome.macos_top(
            &ctx,
            0.0,
            ViewerTop::Desktop,
            ctx.content_rect().center().x * ctx.zoom_factor(),
        );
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
        chrome.macos_top(
            &ctx,
            0.0,
            Edge,
            ctx.content_rect().center().x * ctx.zoom_factor(),
        );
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
        chrome.macos_top(
            &ctx,
            0.0,
            Gap,
            ctx.content_rect().center().x * ctx.zoom_factor(),
        );
        draw_strip(&ctx, &mut chrome, vec![], false);
        let toolbar = chrome.rect.unwrap();
        assert_eq!(toolbar.top(), 6.0);
        assert!(outside_controls(&ctx, egui::pos2(400.0, 4.0)));
        assert_eq!(chrome.stream_menu_offset(&ctx), egui::vec2(-22.0, 58.0));
        chrome.macos_top(
            &ctx,
            0.0,
            Desktop,
            ctx.content_rect().center().x * ctx.zoom_factor(),
        );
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
                    chrome.macos_top(
                        ui.ctx(),
                        height,
                        ViewerTop::Desktop,
                        ui.ctx().content_rect().center().x * ui.ctx().zoom_factor(),
                    );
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
