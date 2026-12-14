use super::{Card, TransferCard, clean};
use crate::features::file_transfer::host::notices::*;
pub(super) fn cards(notices: Vec<Notice>, now: i64) -> Vec<(String, Card)> {
    notices
        .into_iter()
        .filter(|n| n.state == RUNNING || n.updated.saturating_add(25) > now)
        .map(|n| {
            let title = match (n.receiving, n.state) {
                (true, RUNNING) => "正在接收檔案",
                (false, RUNNING) => "正在傳送檔案",
                (true, COMPLETE) => "檔案接收完成",
                (false, COMPLETE) => "檔案傳送完成",
                (_, FAILED) => "檔案傳輸失敗",
                (_, PAUSED) => "檔案傳輸已暫停",
                (_, CANCELLED) => "檔案傳輸已取消",
                _ => "檔案傳輸已中斷",
            };
            let detail = if !n.error.is_empty() {
                clean(&n.error)
            } else {
                match n.state {
                    RUNNING => format!("{} / {}", bytes(n.done), bytes(n.total)),
                    COMPLETE if n.saved == 0 => "已處理，未新增檔案".into(),
                    COMPLETE => format!("{} · {} 個檔案", bytes(n.done), n.saved),
                    PAUSED => "可從傳輸端繼續工作".into(),
                    CANCELLED => "傳輸已取消".into(),
                    _ => "連線或接收權限已中斷".into(),
                }
            };
            let progress = if n.state == RUNNING {
                Some(if n.total == 0 {
                    0
                } else {
                    ((n.done.min(n.total) as u128 * 1000) / n.total as u128) as u16
                })
            } else {
                None
            };
            let folder = (!n.folder.is_empty() && (n.state == COMPLETE || n.saved > 0))
                .then(|| std::path::PathBuf::from(&n.folder));
            (
                format!("file:{}:{}", n.id, n.state),
                Card {
                    disconnect: None,
                    ticket: String::new(),
                    title: title.into(),
                    body: clean(&n.name),
                    detail,
                    expires_at: if n.state == RUNNING {
                        0
                    } else {
                        n.updated.saturating_add(25)
                    },
                    kind: match n.state {
                        RUNNING => super::Kind::Progress,
                        COMPLETE => super::Kind::Complete,
                        _ => super::Kind::Problem,
                    },
                    busy: false,
                    connected: false,
                    terminal: false,
                    local_terminal: false,
                    transfer: Some(TransferCard { progress, folder }),
                },
            )
        })
        .collect()
}
fn bytes(n: u64) -> String {
    if n >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", n as f64 / (1024. * 1024. * 1024.))
    } else if n >= 1024 * 1024 {
        format!("{:.1} MiB", n as f64 / (1024. * 1024.))
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.)
    } else {
        format!("{n} B")
    }
}
