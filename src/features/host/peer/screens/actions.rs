//! Screen mutations keep media owners separate from the native topology owner.
use super::*;

#[derive(Clone)]
pub(super) struct Running {
    streams: Vec<(usize, i32, VideoConfig)>,
    selected: i32,
}

impl Screens {
    fn running(&self) -> Running {
        let streams = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                slot.screen
                    .as_ref()
                    .map(|s| (index, s.id, *lock(&slot.config)))
            })
            .collect();
        Running {
            streams,
            selected: self.reports.current.load(Ordering::Acquire),
        }
    }
    async fn resume(&mut self, running: Running) -> Result<()> {
        for (index, id, config) in running.streams {
            if let Ok(info) = self.info(id) {
                self.start_at(index, info.screen, config).await?;
            }
        }
        if self.active_slot(running.selected).is_some() {
            self.reports
                .current
                .store(running.selected, Ordering::Release);
            self.reports.notify();
        }
        Ok(())
    }
    async fn fallback(&mut self) -> Result<()> {
        if self.slots.iter().any(|s| s.screen.is_some()) {
            if self
                .active_slot(self.reports.current.load(Ordering::Acquire))
                .is_none()
            {
                if let Some(screen) = self
                    .slots
                    .iter()
                    .filter_map(|s| s.screen.as_ref())
                    .min_by_key(|s| !s.primary)
                {
                    self.reports.current.store(screen.id, Ordering::Release);
                    self.reports.notify();
                }
            }
            return Ok(());
        }
        let id = {
            let catalog = lock(&self.reports.catalog);
            catalog
                .iter()
                .find(|s| s.screen.primary)
                .or(catalog.first())
                .map(|s| s.screen.id)
                .context("沒有可用的顯示器")?
        };
        let id = self.prepare_video().await?.unwrap_or(id);
        self.start_from_catalog(id).await
    }

    fn check_topology_change(&self) -> Result<()> {
        #[cfg(windows)]
        ensure!(
            !self.privacy_enabled(),
            "請先關閉螢幕隱私保護再變更顯示器配置"
        );
        Ok(())
    }

    #[cfg(windows)]
    pub(super) async fn switch_privacy(&mut self, enable: bool) -> Result<()> {
        if self.privacy_enabled() == enable {
            return Ok(());
        }
        ensure!(self.deferred.is_none(), "請先開始觀看螢幕");
        let before = self.running();
        if !enable {
            // 已在使用超級螢幕或無螢幕備援時，只解除保護，保留原本的顯示模式。
            if !self.displays.temporary_privacy() {
                self.displays.disable_privacy().await?;
                return Ok(());
            }
            self.stop(-1).await?;
            let previous = self.displays.disable_privacy().await?;
            self.refresh()?;
            for slot in &mut self.slots {
                slot.suspended = None;
            }
            let original = self.before_super.take();
            if before.streams.is_empty() {
                // 主控可能已切到純音訊。只還原下次要看的來源，等主控要求才啟動擷取。
                if let Some(original) = original {
                    for (index, id, config) in original.streams {
                        if let Ok(info) = self.info(id) {
                            self.slots[index].suspended = Some(info.screen);
                            *lock(&self.slots[index].config) = config;
                        }
                    }
                }
                return Ok(());
            }
            if let Some(original) = original {
                self.resume(original).await?;
            } else if let Some(id) = previous
                && self.info(id).is_ok()
            {
                self.start_from_catalog(id).await?;
            }
            return self.fallback().await;
        }
        let selected = self.info(before.selected)?.screen;
        ensure!(self.active_slot(selected.id).is_some(), "請先開始觀看螢幕");
        self.stop(-1).await?;
        let result = async {
            let screen = self.displays.enable_privacy(selected).await?;
            self.refresh()?;
            if self.displays.temporary_privacy() {
                self.start_from_catalog(screen.id).await?;
                self.before_super = Some(before.clone());
            } else {
                self.resume(before.clone()).await?;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            if self.privacy_enabled() {
                self.displays.disable_privacy().await?;
            }
            self.refresh()?;
            self.resume(before).await?;
        }
        result
    }

    pub(crate) async fn create_virtual(&mut self, resolutions: Vec<(u32, u32)>) -> Result<()> {
        self.check_topology_change()?;
        ensure!(
            self.available_slot().is_some() || self.registered.len() == 1,
            "沒有閒置的已登記視訊軌道"
        );
        let before = self.running();
        let screen = self.displays.create(resolutions).await?;
        if let Err(error) = self.start(screen.id).await {
            if let Some(identity) = screen.identity {
                if let Err(cleanup) = self.displays.remove(identity).await {
                    tracing::error!(%cleanup,"new screen rollback failed");
                }
            }
            self.refresh()?;
            self.resume(before).await?;
            return Err(error);
        }
        Ok(())
    }
    pub(crate) async fn remove_virtual(&mut self, id: i32) -> Result<()> {
        self.check_topology_change()?;
        let info = self.info(id)?;
        ensure!(info.kind == 1, "目標不是擴展虛擬螢幕");
        let identity = info.screen.identity.context("缺少顯示目標身分")?;
        // A virtual-screen wire type is not a lease on another driver's screen.
        // Reject unsupported removal before interrupting its active capture.
        ensure!(
            self.displays.owns(&identity),
            "此虛擬螢幕由其他工作階段或驅動程式管理，請透過建立它的程式刪除"
        );
        let before = self.running();
        self.stop(id).await?;
        if let Err(error) = self.displays.remove(identity).await {
            self.refresh()?;
            self.resume(before).await?;
            return Err(error);
        }
        for slot in &mut self.slots {
            if slot.suspended.as_ref().is_some_and(|s| s.id == id) {
                slot.suspended = None;
            }
        }
        self.refresh()?;
        self.fallback().await
    }
    pub(crate) async fn enter_super(
        &mut self,
        width: u32,
        height: u32,
        dpi: u32,
        saved: bool,
    ) -> Result<i32> {
        self.check_topology_change()?;
        ensure!(!self.registered.is_empty(), "沒有已登記視訊軌道");
        let before = self.running();
        self.stop(-1).await?;
        let result = self.displays.enter_super(width, height, dpi, saved).await;
        let screen = match result {
            Ok(screen) => screen,
            Err(error) => {
                self.refresh()?;
                self.resume(before).await?;
                return Err(error);
            }
        };
        if self.before_super.is_none() {
            self.before_super = Some(before);
        }
        self.refresh()?;
        self.start(screen.id).await?;
        Ok(screen.id)
    }
    pub(crate) async fn quit_super(&mut self) -> Result<()> {
        self.check_topology_change()?;
        let before = self.running();
        let started = std::time::Instant::now();
        self.stop(-1).await?;
        let stop_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        if let Err(error) = self.displays.quit_super().await {
            self.refresh()?;
            self.resume(before).await?;
            return Err(error);
        }
        let restore_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        let inventory = Inventory::collect(&self.cancel, ModeList::Defer)
            .await?
            .context("恢復顯示器清單已取消")?;
        if inventory.screens.is_empty() {
            self.refresh()?;
        } else {
            self.apply_inventory(inventory)?;
        }
        let inventory_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        for slot in &mut self.slots {
            slot.suspended = None;
        }
        if let Some(before) = self.before_super.take() {
            self.resume(before).await?;
        }
        self.fallback().await?;
        tracing::debug!(
            stop_ms,
            restore_ms,
            inventory_ms,
            restart_ms = started.elapsed().as_millis(),
            "host super screen capture restored"
        );
        Ok(())
    }
    pub(crate) async fn set_resolution(
        &mut self,
        info: ScreenInfo,
        width: u32,
        height: u32,
    ) -> Result<i32> {
        let target = info.target.context("缺少真實顯示目標")?;
        // ScreenCaptureKit can stop the stream during a mode change.
        // Reopen it on the same track after the new desktop is visible.
        #[cfg(target_os = "macos")]
        ensure!(
            target
                .modes
                .iter()
                .any(|m| (m.width, m.height) == (width, height)),
            "Mac 顯示器不支援這個解析度"
        );
        if !cfg!(target_os = "macos") && !self.displays.owns(&target.identity) {
            self.displays.set_resolution(target, width, height).await?;
            self.refresh()?;
            return Ok(info.screen.id);
        }
        let mut running = self.running();
        running.streams.retain(|(_, id, _)| *id == info.screen.id);
        // Resizing the current temporary screen is not a new screen selection.
        self.stop_media(info.screen.id).await?;
        let result = self.displays.set_resolution(target, width, height).await;
        self.refresh()?;
        self.resume(running).await?;
        Ok(result?.id)
    }
}
