//! Native file dragging isn't negotiated on macOS. Use the separate transfer channel.
use anyhow::{Result, bail};
use std::{path::PathBuf, sync::Arc};
#[path = "../linux/drag_drop/original.rs"]
pub(crate) mod original;
pub(crate) struct Files {
    pub paths: Vec<PathBuf>,
    pub _hold: Arc<dyn std::any::Any + Send + Sync>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Position {
    pub x: i32,
    pub y: i32,
}
/// Whether this side can hand a file drag back to its original gesture
/// when it re-enters the viewer (`NATIVE_RETURN`). The Windows side does it
/// through OLE; XDND has no counterpart here yet, so it is not offered and
/// both ends treat a drag out as final.
pub(crate) const RETURN_CAPABLE: bool = false;
pub(crate) fn left_held() -> bool {
    false
}
pub(crate) fn wake_viewer(_owner: u64) {}
#[derive(Debug)]
pub(crate) enum Event {
    Feedback(u32),
    Released,
    Finished {
        accepted: bool,
        effect: u32,
        error: Option<String>,
    },
}
pub(crate) enum Session {}
const UNAVAILABLE: &str = "請使用獨立檔案傳輸";
impl Session {
    pub fn start(
        _point: Position,
        _allowed: Arc<dyn Fn() -> bool + Send + Sync>,
        _object: impl FnOnce() -> Result<Files> + Send + 'static,
        _notify: Arc<dyn Fn(Event) + Send + Sync>,
    ) -> Result<Self> {
        bail!(UNAVAILABLE)
    }
    pub fn physical(
        _allowed: Arc<dyn Fn() -> bool + Send + Sync>,
        _object: impl FnOnce() -> Result<Files> + Send + 'static,
        _notify: Arc<dyn Fn(Event) + Send + Sync>,
    ) -> Result<Self> {
        bail!(UNAVAILABLE)
    }
    pub fn commit(&self, _: Position) -> Result<()> {
        match *self {}
    }
    pub fn position(&self, _: Position) {
        match *self {}
    }
    pub fn cancel(&self) {
        match *self {}
    }
}
pub(crate) fn own_drag() -> bool {
    false
}
pub(crate) mod portal {
    use super::*;
    pub(crate) enum Event {
        Unavailable,
        /// The paths, and whether the original drag is kept for a return. It
        /// never is: this side does not offer `NATIVE_RETURN`.
        Captured(Vec<PathBuf>, bool),
        /// Never sent, as `Original` has no values.
        #[allow(dead_code, reason = "Linux does not offer the drag return.")]
        Resumed(super::original::Original),
        Released,
        Failed(String),
    }
    pub(crate) enum Portal {}
    impl Portal {
        pub fn start(
            _: Position,
            _: bool,
            _: Arc<dyn Fn() -> bool + Send + Sync>,
            _: Arc<dyn Fn(Event) + Send + Sync>,
        ) -> Result<Self> {
            bail!(UNAVAILABLE)
        }
        pub fn resume(&self, _: Position) {
            match *self {}
        }
    }
}
pub(crate) enum Catcher {}
impl Catcher {
    pub fn start(
        _: &str,
        _: Arc<dyn Fn() -> bool + Send + Sync>,
        _: Arc<dyn Fn(portal::Event) + Send + Sync>,
    ) -> Result<Self> {
        bail!(UNAVAILABLE)
    }
    pub fn cancel(&self) {
        match *self {}
    }
}
pub(crate) mod appearance {
    use super::*;
    use crate::protocol::drag_drop::DragImage;
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Identity {
        pub token: u64,
        pub drag: u64,
    }
    pub fn identify(_: &Files, _: Identity) -> Result<()> {
        bail!(UNAVAILABLE)
    }
    pub fn decorate(_: &Files, _: &DragImage) -> Result<()> {
        bail!(UNAVAILABLE)
    }
    pub fn selection(_: &[PathBuf]) -> Result<DragImage> {
        bail!(UNAVAILABLE)
    }
}
pub(crate) mod send_target {
    use super::*;
    #[derive(Clone, Default, PartialEq)]
    pub(crate) struct Model {
        pub epoch: u64,
        pub revision: u64,
        pub acknowledged: u64,
        pub enabled: bool,
        pub can_send: bool,
        pub status: Option<String>,
        pub items: Vec<Row>,
    }
    #[derive(Clone, PartialEq)]
    pub(crate) struct Row {
        pub id: u64,
        pub name: String,
    }
    pub(crate) struct Action {
        pub epoch: u64,
        pub revision: u64,
        pub sequence: u64,
        pub kind: ActionKind,
    }
    pub(crate) enum ActionKind {
        Add(Vec<PathBuf>),
        Remove(u64),
        Clear,
        Send,
    }
    pub(crate) enum SendTarget {}
    impl SendTarget {
        pub fn start(_: std::sync::mpsc::SyncSender<Action>) -> Result<Self> {
            bail!(UNAVAILABLE)
        }
        pub fn update(&self, _: Model) {
            match *self {}
        }
    }
}
