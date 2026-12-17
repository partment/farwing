//! Initial layout policy, before capabilities are probed or media tracks start.
use super::*;
use crate::features::stream_control::publisher::{ConnectOptions, Resolution};

fn size(value: Option<&Resolution>) -> Option<(u32, u32)> {
    let value = value?;
    let (w, h) = (
        u32::try_from(value.width).ok()?,
        u32::try_from(value.height).ok()?,
    );
    (w > 0 && h > 0).then_some((w, h))
}

impl Session {
    pub(crate) async fn prepare(&self, options: ConnectOptions) -> Result<capture::Screen> {
        ensure!(
            options.kind == 1 && matches!(options.connect_type, 1 | 2),
            "不支援的被控連線類型"
        );
        ensure!(
            !options.force_virtual || self.lease.display_expansion_allowed(),
            "這次工作階段不允許強制建立虛擬螢幕"
        );
        ensure!(options.virtual_modes.len() <= 64, "虛擬螢幕模式數量過多");
        if let Some(params) = &options.params {
            ensure!((0..=4).contains(&params.resolution_type), "無效解析度策略");
            if params.resolution_type == 4 {
                validate_modes(&[
                    size(params.chosen_resolution.as_ref()).context("缺少指定解析度")?
                ])?;
            }
        }
        let modes: Vec<_> = options
            .virtual_modes
            .iter()
            .map(|m| Ok((u32::try_from(m.width)?, u32::try_from(m.height)?)))
            .collect::<Result<_>>()?;
        if !modes.is_empty() {
            validate_modes(&modes)?;
        }
        tokio::task::spawn_blocking(recovery::recover_abandoned).await??;
        self.run(move |state, lease| {
            #[cfg(windows)]
            let shield =
                if !lease.is_assistance() && super::super::privacy::private_screen_requested()? {
                    Some(crate::platform::privacy::Blackout::new()?)
                } else {
                    None
                };
            let screen = state.prepare(
                options,
                modes,
                lease,
                #[cfg(windows)]
                shield.is_some(),
            )?;
            #[cfg(windows)]
            if let Some(shield) = shield {
                return state.isolate(screen, lease, shield);
            }
            Ok(screen)
        })
        .await
    }
    pub(crate) fn initial_screen(&self, screen: &capture::Screen) -> capture::Screen {
        let state = lock(&self.state);
        #[cfg(target_os = "macos")]
        if let Some(owner) = &state.virtual_display
            && owner.initial.identity == screen.identity
        {
            return owner.initial.clone();
        }
        let mut initial = screen.clone();
        if let Some(saved) = state
            .journal
            .baseline
            .targets
            .iter()
            .find(|t| screen.identity.as_deref() == Some(t.identity.as_str()))
        {
            initial.width = saved.width;
            initial.height = saved.height;
            initial.left = saved.left;
            initial.top = saved.top;
            initial.dpi_scale = state
                .journal
                .dpi
                .iter()
                .find(|(id, _)| id == &saved.identity)
                .map(|(_, dpi)| *dpi);
        }
        initial
    }
}

impl State {
    /// 建连前确认机器上有屏。没有的话，Windows 用虚拟显示驱动的常驻兜底屏，
    /// Linux 借虚拟显示器辅助程序接一路 VKMS 连接器、再让合成器认下它。
    #[cfg(windows)]
    fn ensure_fallback_screen(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<Option<capture::Screen>> {
        fallback::ensure(self.fallback_driver()?, width, height, &[], true)
    }
    #[cfg(not(windows))]
    fn ensure_fallback_screen(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<Option<capture::Screen>> {
        // 不满足条件（不是 niri、内核太旧、辅助程序没启用）时，原因本身说的是虚拟屏，
        // 先说清楚真正的问题是本机没有屏。
        fallback::ensure(&self.journal.token, width, height, true).map_err(|error| {
            anyhow::anyhow!("本機沒有可用的顯示器，也無法自動新增備援螢幕：{error:#}")
        })
    }

    fn initial_resolution(
        &mut self,
        target: &Target,
        width: u32,
        height: u32,
        lease: &Lease,
    ) -> Result<bool> {
        let previous = self.journal.mode_changes.clone();
        self.intend_mode(&target.identity, width, height)?;
        match target.set_resolution(width, height, || lease.requested()) {
            Ok(()) => Ok(true),
            Err(error)
                if error
                    .downcast_ref::<display::topology::ModeTestRejected>()
                    .is_some() =>
            {
                ensure!(lease.requested(), "顯示操作已取消");
                // Preflight did not modify Windows. Do not leave a fictitious
                // desired mode for cleanup, or persist it as successfully applied.
                self.journal.desired = None;
                self.journal.mode_changes = previous;
                self.save()?;
                tracing::warn!(width, height, %error,
                    "initial display mode rejected; retaining current mode for connection");
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn prepare(
        &mut self,
        options: ConnectOptions,
        modes: Vec<(u32, u32)>,
        lease: &Lease,
        #[cfg(windows)] private: bool,
    ) -> Result<capture::Screen> {
        #[cfg(windows)]
        if self.fallback_pin.is_none() {
            self.fallback_pin = fallback::pin().unwrap_or_else(|error| {
                tracing::warn!(error=%format!("{error:#}"), "optional display driver unavailable");
                None
            });
        }
        #[cfg(target_os = "macos")]
        let mut options = options;
        #[cfg(target_os = "macos")]
        {
            // Only an admitted video request reaches this point. Do not wake
            // on device discovery, file/terminal access or audio-only sessions.
            let locked = capture::session_locked() == Some(true);
            ensure!(
                capture::console_active() && (!locked || lease.mac_lock_screen_allowed()),
                "目前無法觀看這個 Mac 使用者的鎖定畫面"
            );
            if lease.requested() && !capture::needs_consent() {
                crate::platform::power_request::wake(0);
            }
        }
        #[cfg(target_os = "macos")]
        if !options.force_virtual && lease.display_expansion_allowed() {
            let screens = capture::screens()?;
            if let [source] = screens.as_slice()
                && (options.screen_id == -1 || options.screen_id == source.id)
            {
                match crate::platform::virtual_display::Session::headless(source, || {
                    lease.requested()
                }) {
                    Ok(Some(owner)) => {
                        options.screen_id = owner.initial.id;
                        self.virtual_display = Some(owner);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        ensure!(lease.requested(), "顯示操作已取消");
                        // The restored placeholder can be assigned a new ID.
                        options.screen_id = -1;
                        tracing::warn!(%error,"using the original Mac desktop");
                    }
                }
            }
        }
        // Linux 上零输出时枚举会直接报错（`capture::screens` 把「一块屏都没有」当
        // 异常），而兜底屏要的正是这个状态，所以先按拓扑判断有没有屏。
        let targets = Topology::query(true)?.metadata()?;
        let has_display = targets.iter().any(|t| {
            // Linux 的连接但没启用的输出采集不到，不算「有屏」。
            (t.available && (cfg!(windows) || t.active))
                && t.virtual_provider != Some(display::topology::VirtualProvider::Uu)
        });
        #[cfg(windows)]
        let mut screens = capture::screens()?;
        #[cfg(not(windows))]
        let mut screens = if has_display {
            capture::screens()?
        } else {
            Vec::new()
        };
        tracing::info!(
            screens = screens.len(),
            forced_virtual = options.force_virtual,
            saved_virtual = self.preferences.default_virtual,
            "host initial display selection"
        );
        let choice = options.params.as_ref().map_or(0, |p| p.resolution_type);
        let local = size(
            options
                .params
                .as_ref()
                .and_then(|p| p.local_resolution.as_ref()),
        );
        let virtual_size = if choice == 0 {
            size(options.virtual_initial.as_ref())
        } else {
            local
        }
        .unwrap_or((1920, 1080));
        let mut automatic = None;
        if !options.force_virtual
            && !self.preferences.default_virtual
            && !self.preferences.super_enabled
            && !has_display
        {
            automatic = self.ensure_fallback_screen(virtual_size.0, virtual_size.1)?;
            screens = capture::screens()?;
        }
        if !options.force_virtual && self.preferences.super_enabled {
            return self.enter_super(virtual_size.0, virtual_size.1, 0, true, lease);
        }
        if options.force_virtual || self.preferences.default_virtual {
            // 「只用虚拟屏启动」在 Linux 上还没做：它要的是本机屏幕不再显示操作内容，
            // 做不到就照常把物理屏留着等于骗人。主控这次明确要，就带着原因失败；
            // 本机存下来的偏好只降级处理——那可能是从 Windows 带过来的偏好文件，
            // 为它把连接挡死会让这台机器再也连不上。
            #[cfg(not(windows))]
            ensure!(
                !options.force_virtual,
                if cfg!(target_os = "macos") {
                    "Mac 不支援只用虛擬螢幕啟動，請使用一般連線"
                } else {
                    "Linux 被控端還不支援「只用虛擬螢幕啟動」：實體顯示器沒法下線，請改用普通連線"
                }
            );
            let result = validate_modes(&[virtual_size]).and_then(|()| {
                self.create(
                    Virtual {
                        guid: uuid::Uuid::new_v4().to_string(),
                        identity: None,
                        width: virtual_size.0,
                        height: virtual_size.1,
                        hz: 144,
                        dpi: self.preferences.default_virtual_dpi,
                        kind: 3,
                        resolution_type: choice.max(1),
                        modes,
                        layout: None,
                    },
                    lease,
                    options.force_virtual || self.preferences.default_virtual,
                )
            });
            // 走到这里的在 Linux 上只剩存下来的偏好（主控明确要的上面已经挡掉了）。
            // 那块屏要靠辅助程序、内核和当时那个合成器，换了桌面（niri 换成 GNOME）
            // 或者辅助程序没启用就建不出来；和 `restore_virtual` 一样记一条警告、
            // 退回物理屏接着连，而不是让这台机器从此连不上。Windows 的虚拟屏驱动是
            // 装好的，建不出来说明环境坏了，照旧报错。
            #[cfg(not(windows))]
            let result = match result {
                Err(error) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "按儲存的偏好在連線時建虛擬螢幕失敗，改用實體顯示器"
                    );
                    None
                }
                created => Some(created),
            };
            #[cfg(windows)]
            let result = Some(result);
            if let Some(result) = result {
                if result.is_ok() && options.force_virtual && !self.has_saved_preferences {
                    self.preferences.default_virtual = true;
                    self.save_preferences()?;
                }
                return result;
            }
        }
        let saved = self.preferences.manual.clone();
        ensure!(
            saved.len() <= 3 && saved.len() + screens.len() <= 5,
            "已儲存設定超出螢幕數量上限"
        );
        self.restoring = true;
        let restore = (|| -> Result<()> {
            for mut spec in saved {
                spec.identity = None;
                self.restore_virtual(spec, lease)?;
            }
            // Physical modes belong to the current desktop owner. Previous
            // connections may remember virtual resources, but must not replay
            // a physical resolution/DPI over a game or a local user's choice.
            Ok(())
        })();
        self.restoring = false;
        restore?;
        let mut screens = capture::screens()?;
        for screen in &mut screens {
            if let Some(owned) =
                self.journal.owned.iter().find(|o| {
                    o.identity.is_some() && o.identity.as_ref() == screen.identity.as_ref()
                })
            {
                screen.id = display::source_id(&format!("openuuyc-virtual/{}", owned.guid))?;
                screen.render_adapter = self.render_adapter;
            }
        }
        let selected = if let Some(automatic) = automatic.as_ref() {
            screens.iter().find(|s| s.identity == automatic.identity)
        } else if options.screen_id == -1 {
            screens.iter().find(|s| s.primary).or(screens.first())
        } else {
            screens.iter().find(|s| s.id == options.screen_id)
        }
        .cloned()
        .context("請求的顯示器不可用")?;
        // The saved controller layout owns initial physical/virtual modes.
        // Incoming resolution choices apply only when no layout was saved.
        if self.has_saved_preferences {
            return Ok(selected);
        }
        let requested = match choice {
            2 => local,
            4 => size(
                options
                    .params
                    .as_ref()
                    .and_then(|p| p.chosen_resolution.as_ref()),
            ),
            _ => None,
        };
        if let Some((width, height)) = requested {
            validate_modes(&[(width, height)])?;
            if (selected.width, selected.height) == (width, height) {
                // Preserve the explicit preference without starting a recovery
                // guard or writing mutation intent for an unchanged mode.
                self.remember_physical(
                    selected.identity.as_deref().context("缺少初始顯示目標")?,
                    Some(choice),
                )?;
                return Ok(selected);
            }
            let target = Topology::query(true)?
                .targets()?
                .into_iter()
                .find(|t| selected.identity.as_deref() == Some(t.identity.as_str()))
                .context("缺少初始顯示目標")?;
            #[cfg(windows)]
            if private && target.virtual_provider.is_none() {
                // 這份資料只用來建立隱私螢幕。保留原本的顯示器 ID 供還原，
                // 將要求的尺寸直接交給 isolate，避免先更動遊戲所在的實體螢幕。
                return Ok(capture::Screen {
                    width,
                    height,
                    ..selected
                });
            }
            if !target
                .modes
                .iter()
                .any(|m| m.width == width && m.height == height)
            {
                #[cfg(target_os = "macos")]
                {
                    tracing::warn!(
                        width,
                        height,
                        "initial resolution unavailable on Mac, retaining the current desktop"
                    );
                    return Ok(selected);
                }
                #[cfg(not(target_os = "macos"))]
                return self.enter_super(width, height, 0, false, lease);
            }
            #[cfg(target_os = "macos")]
            if self
                .virtual_display
                .as_ref()
                .is_some_and(|owner| owner.display_id() == target.target)
            {
                if let Err(error) = target.set_resolution(width, height, || lease.requested()) {
                    ensure!(lease.requested(), "顯示操作已取消");
                    tracing::warn!(%error, width, height, "retaining current Mac desktop mode");
                    return find_screen(&target.identity);
                }
                self.remember_physical(&target.identity, Some(choice))?;
                return find_screen(&target.identity);
            }
            self.begin()?;
            let changed = self.initial_resolution(&target, width, height, lease)?;
            self.applied()?;
            if changed {
                self.remember_physical(&target.identity, Some(choice))?;
            }
            return find_screen(&target.identity);
        }
        Ok(selected)
    }
}
