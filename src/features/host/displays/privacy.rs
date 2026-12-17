//! 隱私模式只在 Windows 確認桌面完全移到虛擬螢幕後生效。
//! 沿用超級螢幕的還原記錄，保留使用者原本的螢幕偏好。
use super::*;
use crate::platform::privacy::{Blackout, isolated};

pub(super) struct PrivateScreen {
    shield: Blackout,
    // 原本就只有虛擬輸出時，關閉隱私保護不能順便結束它。
    pub(super) previous: Option<i32>,
}

impl Session {
    pub(crate) fn privacy_enabled(&self) -> bool {
        lock(&self.state).privacy.is_some()
    }

    pub(crate) fn temporary_privacy(&self) -> bool {
        lock(&self.state)
            .privacy
            .as_ref()
            .is_some_and(|p| p.previous.is_some())
    }

    pub(crate) async fn enable_privacy(&self, screen: capture::Screen) -> Result<capture::Screen> {
        self.run(move |state, lease| state.isolate(screen, lease, Blackout::new()?))
            .await
    }

    pub(crate) async fn disable_privacy(&self) -> Result<Option<i32>> {
        self.run(|state, lease| {
            let Some(private) = state.take_privacy() else {
                return Ok(None);
            };
            if private.previous.is_some()
                && let Err(error) = state.quit_super(false)
            {
                // 還原到一半時不能再把這次連線當成已受保護。
                if let Some(cancel) = lease.display_cancellation() {
                    cancel.cancel();
                }
                return Err(error);
            }
            Ok(private.previous)
        })
        .await
    }
}

impl State {
    pub(super) fn take_privacy(&mut self) -> Option<PrivateScreen> {
        let private = self.privacy.take()?;
        private.shield.disarm();
        Some(private)
    }

    pub(super) fn isolate(
        &mut self,
        screen: capture::Screen,
        lease: &Lease,
        shield: Blackout,
    ) -> Result<capture::Screen> {
        ensure!(
            lease.display_expansion_allowed(),
            "此工作階段無法使用隱私顯示器"
        );
        ensure!(self.privacy.is_none(), "螢幕隱私保護已開啟");
        let cancel = lease
            .display_cancellation()
            .context("缺少顯示工作階段的取消通知")?;
        let identity = screen.identity.as_deref().context("無法辨識目前的顯示器")?;
        let previous = (!isolated(identity)?).then_some(screen.id);
        if previous.is_some() {
            ensure!(
                self.journal.super_baseline.is_none(),
                "超級螢幕仍有其他輸出，無法啟用隱私保護"
            );
            validate_modes(&[(screen.width, screen.height)])?;
        }
        // 呼叫端持有顯示器鎖，直到輸出檢查通過才會對外回報成功。
        self.privacy = Some(PrivateScreen { shield, previous });
        let result = (|| {
            let screen = if previous.is_some() {
                self.create_super(
                    (screen.width, screen.height),
                    screen.dpi_scale.unwrap_or(0),
                    false,
                    lease,
                )
                .context("無法切換到隱私顯示器，請檢查 OpenUUYC 虛擬顯示驅動程式")?
            } else {
                screen
            };
            let identity = screen.identity.clone().context("無法辨識隱私顯示器")?;
            self.privacy
                .as_ref()
                .context("螢幕隱私保護已取消")?
                .shield
                .watch(identity, cancel.clone())?;
            Ok(screen)
        })();
        if result.is_err() {
            let _shield = self.take_privacy();
            if previous.is_some()
                && let Err(restore) = self.quit_super(false)
            {
                tracing::error!(%restore, "private display rollback failed");
                cancel.cancel();
            }
        }
        result
    }
}
