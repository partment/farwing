//! macOS reserves system shortcuts. Normal key events still pass through winit.
pub(super) enum Shortcuts {}
impl Shortcuts {
    pub(super) fn new(_: &winit::window::Window) -> Option<Self> {
        None
    }
    pub(super) fn update(&mut self, _: super::input_gate::InputGate, _: &egui::Context, _: bool) {
        match *self {}
    }
    pub(super) fn release(&mut self) {
        match *self {}
    }
}
