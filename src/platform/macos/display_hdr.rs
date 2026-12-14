use crate::protocol::capability::DisplayCapability;
pub(crate) fn capabilities(fallback: u32) -> Vec<DisplayCapability> {
    let mut all: Vec<_> = super::display::screens()
        .unwrap_or_default()
        .into_iter()
        .map(|s| DisplayCapability {
            id: s.id,
            fps: s.fps,
            kind: 0,
            hdr: -1,
        })
        .collect();
    if all.is_empty() {
        all.push(DisplayCapability {
            id: 0,
            fps: fallback,
            kind: 0,
            hdr: -1,
        });
    }
    all
}
pub(crate) fn monitor_is_hdr(_: isize) -> bool {
    false
}
