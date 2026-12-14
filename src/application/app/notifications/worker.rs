//! Serial notification I/O, coalesced outside the UI and media threads.
use super::{Action, Card, Mode, Settings};
use crate::platform::notifications::{Native, Toast, ToastAction};
use anyhow::{Context, Result};
use std::sync::{Arc, Mutex, mpsc};

pub(super) enum Event {
    Settings(Settings, u64),
    Error(Option<String>),
}
#[derive(Default)]
struct Latest {
    settings: Option<(Settings, u64)>,
    cards: Vec<Card>,
    closed: bool,
    folder: Option<std::path::PathBuf>,
}
pub(super) struct Worker {
    latest: Arc<Mutex<Latest>>,
    wake: mpsc::SyncSender<()>,
    pub events: mpsc::Receiver<Event>,
    thread: Option<std::thread::JoinHandle<()>>,
}
fn path() -> Result<std::path::PathBuf> {
    let base = crate::platform::paths::local_app_data().context("無法確定通知設定資料夾")?;
    Ok(base.join("OpenUUYC").join("notifications.json"))
}
pub(super) fn decode(bytes: &[u8]) -> Result<Settings> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Legacy(Mode),
        Current(Settings),
    }
    let settings = match serde_json::from_slice(bytes)? {
        Stored::Legacy(mode) => Settings {
            mode,
            ..Settings::default()
        },
        Stored::Current(settings) => settings,
    };
    // macOS uses the actionable in-app window. A legacy system-only
    // preference must never make approval requests disappear.
    #[cfg(target_os = "macos")]
    let settings = Settings {
        mode: Mode::Gui,
        ..settings
    };
    Ok(settings)
}
fn load() -> Result<Settings> {
    match std::fs::read(path()?) {
        Ok(bytes) => decode(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(e.into()),
    }
}
fn save(settings: Settings) -> Result<()> {
    let p = path()?;
    std::fs::create_dir_all(p.parent().unwrap())?;
    let tmp = p.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&tmp, serde_json::to_vec(&settings)?)?;
    if let Err(e) = std::fs::rename(&tmp, &p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}
impl Worker {
    pub fn new(ctx: egui::Context) -> Self {
        let latest = Arc::new(Mutex::new(Latest::default()));
        let state = latest.clone();
        let (wake, rx) = mpsc::sync_channel(1);
        let (tx, events) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut settings = match load() {
                Ok(settings) => settings,
                Err(e) => {
                    let _ = tx.send(Event::Error(Some(format!("通知設定：{e}"))));
                    Settings::default()
                }
            };
            {
                let mut s = super::lock(&state);
                s.settings.get_or_insert((settings, 0));
            }
            let _ = tx.send(Event::Settings(settings, 0));
            ctx.request_repaint();
            let mut native: Option<Native> = None;
            let mut previous = Vec::<Toast>::new();
            let mut last_error = None;
            let mut initialization_error: Option<String> = None;
            let mut attempted_revision = 0;
            while rx.recv().is_ok() {
                let ((wanted, revision), cards, closed, folder) = {
                    let mut s = super::lock(&state);
                    (
                        s.settings.unwrap_or((settings, 0)),
                        s.cards.clone(),
                        s.closed,
                        s.folder.take(),
                    )
                };
                if closed {
                    if wanted != settings
                        && let Err(error) = save(wanted)
                    {
                        tracing::warn!(%error, "無法儲存通知設定");
                    }
                    break;
                }
                if attempted_revision != revision {
                    initialization_error = None;
                    attempted_revision = revision;
                }
                let result = (|| -> Result<()> {
                    if let Some(folder) = folder {
                        #[cfg(windows)]
                        anyhow::ensure!(
                            matches!(folder.components().next(),
                            Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_))),
                            "無法開啟網路資料夾"
                        );
                        anyhow::ensure!(
                            folder.is_absolute() && folder.is_dir(),
                            "檔案所在資料夾已不可用"
                        );
                        crate::diagnostics::logging::open_folder(&folder)?;
                    }
                    if wanted != settings {
                        save(wanted)?;
                        settings = wanted;
                        let _ = tx.send(Event::Settings(settings, revision));
                    }
                    if !settings.mode.windows() {
                        if let Some(n) = native.as_mut() {
                            n.clear()?;
                        }
                        native = None;
                        previous.clear();
                        return Ok(());
                    }
                    if cards.is_empty() && native.is_none() {
                        return Ok(());
                    }
                    if native.is_none() {
                        if let Some(error) = &initialization_error {
                            anyhow::bail!("{error}");
                        }
                        match Native::new() {
                            Ok(value) => native = Some(value),
                            Err(error) => {
                                let message = format!("{error:#}");
                                initialization_error = Some(message.clone());
                                anyhow::bail!("{message}");
                            }
                        }
                    }
                    let toasts = cards
                        .iter()
                        .map(|c| {
                            let buttons = c
                                .actions()
                                .into_iter()
                                .filter(|a| a.enabled)
                                .map(|a| ToastAction {
                                    label: a.label.into(),
                                    uri: Action::uri(&c.ticket, a.verb),
                                })
                                .collect();
                            Toast {
                                progress: c.transfer.as_ref().and_then(|t| t.progress),
                                key: c.ticket.clone(),
                                title: if c.connected && c.local_terminal {
                                    "對方連入了你本機的終端機工作階段".into()
                                } else if c.connected && c.terminal {
                                    "終端機連線已建立".into()
                                } else if c.connected {
                                    "遠端連線已建立".into()
                                } else {
                                    c.title.clone()
                                },
                                body: format!(
                                    "{}\n{}",
                                    c.body,
                                    if c.local_terminal && c.connected {
                                        "對方能看到並操作你在本機開啟的終端機，開啟控制中心可中斷連線。"
                                    } else if c.terminal && c.connected {
                                        "對方可在本機執行指令，開啟控制中心可中斷連線。"
                                    } else if c.expires_at == 0 && c.transfer.is_none() {
                                        "開啟控制中心查看目前連線狀態。"
                                    } else {
                                        &c.detail
                                    }
                                ),
                                expires_at: c.expires_at,
                                buttons,
                            }
                        })
                        .collect::<Vec<_>>();
                    if toasts != previous {
                        native.as_mut().unwrap().synchronize(&toasts)?;
                        previous = toasts;
                    }
                    Ok(())
                })();
                let error = result.err().map(|e| format!("通知：{e:#}"));
                if error != last_error {
                    let _ = tx.send(Event::Error(error.clone()));
                    ctx.request_repaint();
                    last_error = error;
                }
            }
            if let Some(mut native) = native {
                let _ = native.clear();
            }
        });
        Self {
            latest,
            wake,
            events,
            thread: Some(thread),
        }
    }
    pub fn open_folder(&self, folder: std::path::PathBuf) {
        super::lock(&self.latest).folder = Some(folder);
        let _ = self.wake.try_send(());
    }
    pub fn set_settings(&self, settings: Settings, revision: u64) {
        super::lock(&self.latest).settings = Some((settings, revision));
        let _ = self.wake.try_send(());
    }
    pub fn update(&self, cards: &[Card]) {
        let mut s = super::lock(&self.latest);
        if s.cards != cards {
            s.cards = cards.to_vec();
            drop(s);
            let _ = self.wake.try_send(());
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        super::lock(&self.latest).closed = true;
        let _ = self.wake.try_send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
