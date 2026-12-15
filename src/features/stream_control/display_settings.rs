//! Per-screen display mutations. RPC acceptance and observed mode are independent.
use super::*;
use anyhow::Context;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteDisplayMode {
    pub width: u32,
    pub height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

impl RemoteDisplayMode {
    fn parse(rect: &PbWinRect) -> Option<Self> {
        Some(Self {
            width: u32::try_from(rect.width).ok().filter(|v| *v > 0)?,
            height: u32::try_from(rect.height).ok().filter(|v| *v > 0)?,
            pixel_width: u32::try_from(rect.pixel_width).unwrap_or(0),
            pixel_height: u32::try_from(rect.pixel_height).unwrap_or(0),
        })
    }
    #[cfg(target_os = "macos")]
    pub(crate) fn pixel_size(self) -> (u32, u32) {
        if self.pixel_width > 0 && self.pixel_height > 0 {
            (self.pixel_width, self.pixel_height)
        } else {
            (self.width, self.height)
        }
    }
    pub fn label(self) -> String {
        let hidpi = self.pixel_width > self.width || self.pixel_height > self.height;
        format!(
            "{} × {}{}",
            self.width,
            self.height,
            if hidpi { " (HiDPI)" } else { "" }
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteDisplayInfo {
    pub preferred: Option<(u32, u32)>,
    pub current: RemoteDisplayMode,
    pub initial: Option<RemoteDisplayMode>,
    pub modes: Vec<RemoteDisplayMode>,
    pub current_dpi: u32,
    pub recommended_dpi: u32,
    pub dpis: Vec<u32>,
    pub screen_type: i32,
    pub builtin_screen_type: i32,
    pub dpr: f64,
    pub resolution_type: i32,
    pub left: i32,
    pub top: i32,
}

impl RemoteDisplayInfo {
    pub(super) fn from_screen(screen: &PbScreen) -> Option<Self> {
        let rect = screen.current_resolution.as_ref()?;
        let mut modes: Vec<_> = screen
            .resolutions
            .iter()
            .filter_map(RemoteDisplayMode::parse)
            .collect();
        modes.sort_by_key(|m| (m.width, m.height, m.pixel_width, m.pixel_height));
        modes.dedup();
        let dpi = screen.dpi_scale.as_ref();
        let mut dpis: Vec<_> = dpi
            .into_iter()
            .flat_map(|d| &d.dpis)
            .filter_map(|v| u32::try_from(*v).ok().filter(|v| *v > 0))
            .collect();
        dpis.sort_unstable();
        dpis.dedup();
        Some(Self {
            preferred: screen
                .openuuyc_geometry
                .as_ref()
                .filter(|g| {
                    g.version == 1
                        && (1..=16384).contains(&g.width)
                        && (1..=16384).contains(&g.height)
                })
                .map(|g| (g.width, g.height)),
            current: RemoteDisplayMode::parse(rect)?,
            initial: screen
                .init_resolution
                .as_ref()
                .and_then(RemoteDisplayMode::parse),
            modes,
            current_dpi: dpi
                .and_then(|d| u32::try_from(d.current_dpi).ok())
                .unwrap_or(0),
            recommended_dpi: dpi
                .and_then(|d| u32::try_from(d.recommended_dpi).ok())
                .unwrap_or(0),
            dpis,
            screen_type: screen.screen_type,
            builtin_screen_type: screen.builtin_screen_type,
            dpr: if screen.dpr.is_finite() {
                screen.dpr
            } else {
                0.0
            },
            resolution_type: screen.resolution_type,
            left: rect.left,
            top: rect.top,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayResolution {
    Mode(RemoteDisplayMode),
    Initial,
    FollowLocal { width: u32, height: u32 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayChangeRequest {
    pub resolution: Option<DisplayResolution>,
    // An explicit percentage, including the menu's currently recommended percentage.
    pub dpi: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct DisplayChangeStatus {
    pub pending: bool,
    pub message: String,
    pub error: bool,
    pub awaiting_report: bool,
    pub requested_resolution: Option<RemoteDisplayMode>,
    pub requested_resolution_choice: Option<DisplayResolution>,
    pub requested_dpi: Option<u32>,
}

#[derive(Clone, Copy)]
enum Step {
    Resolution(RemoteDisplayMode, i32),
    Dpi(u32),
}

struct Pending {
    generation: u64,
    sequence: i64,
    screens_generation: u64,
    step: Step,
    target_mode: Option<RemoteDisplayMode>,
    target_choice: Option<DisplayResolution>,
    target_dpi: Option<u32>,
}

struct Observation {
    generation: u64,
    last_report: u64,
    sequence: i64,
    resolution: Option<RemoteDisplayMode>,
    dpi: Option<u32>,
    reason: String,
}

#[derive(Default)]
pub(super) struct DisplayChanges {
    pending: BTreeMap<i32, Pending>,
    observations: BTreeMap<i32, Observation>,
    report_generation: u64,
    pub(super) status: BTreeMap<i32, DisplayChangeStatus>,
}

impl DisplayChanges {
    fn finish(&mut self, id: i32, pending: &Pending, error: Option<String>) {
        let message = match &error {
            Some(error) => {
                let reason = error.clone();
                self.observations.insert(
                    id,
                    Observation {
                        generation: pending.generation,
                        last_report: self.report_generation,
                        sequence: pending.sequence,
                        resolution: pending.target_mode,
                        dpi: pending.target_dpi,
                        reason: reason.clone(),
                    },
                );
                tracing::warn!(screen_id = id, sequence = pending.sequence, %reason,
                    "display request ended without full confirmation; observing later reports");
                format!("{reason}。尚未收到後續螢幕狀態，這裡保留的是上次回報值。")
            }
            None => {
                self.observations.remove(&id);
                "遠端回報已達到所選顯示設定".into()
            }
        };
        self.status.insert(
            id,
            DisplayChangeStatus {
                pending: false,
                message,
                error: error.is_some(),
                awaiting_report: error.is_some(),
                requested_resolution: pending.target_mode,
                requested_resolution_choice: pending.target_choice,
                requested_dpi: pending.target_dpi,
            },
        );
    }

    // Failed/cancelled operations may have changed the desktop before failing.
    // Observe subsequent facts without reviving an RPC or sending its next stage.
    fn observe_reports(&mut self, generation: u64, report: u64, screens: &[ScreenBaseline]) {
        self.observations
            .retain(|id, o| o.generation == generation && screens.iter().any(|s| s.id == *id));
        for (id, observation) in &mut self.observations {
            if report <= observation.last_report {
                continue;
            }
            let Some(screen) = screens.iter().find(|s| s.id == *id) else {
                continue;
            };
            observation.last_report = report;
            let mode_matches = observation
                .resolution
                .is_none_or(|mode| mode == screen.display.current);
            let dpi_matches = observation
                .dpi
                .is_none_or(|dpi| dpi == screen.display.current_dpi);
            let actual = match (mode_matches, dpi_matches) {
                (true, true) => "最新回報已達到所選值",
                (true, false) if observation.resolution.is_some() => {
                    "最新回報解析度已達到所選值，DPI未達到所選值"
                }
                _ => "已收到新的螢幕狀態，尚未完整達到所選值",
            };
            if let Some(status) = self.status.get_mut(id) {
                status.awaiting_report = false;
                let message = format!("{}。{actual}。", observation.reason);
                if status.message != message {
                    tracing::info!(
                        screen_id = *id,
                        sequence = observation.sequence,
                        width = screen.width,
                        height = screen.height,
                        dpi = screen.dpi_scale,
                        "late screen state reconciled after display request failure"
                    );
                }
                status.message = message;
            }
        }
    }
    fn refresh_completed(&mut self, screens: &[ScreenBaseline]) {
        for (id, status) in &mut self.status {
            if status.pending || status.error || self.observations.contains_key(id) {
                continue;
            }
            let Some(screen) = screens.iter().find(|s| s.id == *id) else {
                continue;
            };
            let matches = status
                .requested_resolution
                .is_none_or(|mode| mode == screen.display.current)
                && status
                    .requested_dpi
                    .is_none_or(|dpi| dpi == screen.display.current_dpi);
            let message = if matches {
                "遠端回報已達到所選顯示設定"
            } else {
                "遠端顯示狀態已有新變化，目前值已更新"
            };
            if status.message != message {
                status.message = message.into();
            }
        }
    }

    pub(super) fn cancel_all(&mut self, reason: &str) {
        for (id, pending) in std::mem::take(&mut self.pending) {
            self.finish(id, &pending, Some(reason.into()));
        }
    }
    pub(super) fn send_failed(&mut self, sequence: i64, reason: &str) -> bool {
        let Some(id) = self
            .pending
            .iter()
            .find(|(_, p)| p.sequence == sequence)
            .map(|(id, _)| *id)
        else {
            return false;
        };
        let pending = self.pending.remove(&id).expect("matched display operation");
        self.finish(id, &pending, Some(format!("傳送失敗：{reason}")));
        true
    }
    pub(super) fn ack(&mut self, sequence: i64, response: &PbCaptureSettingResponse) -> bool {
        if !self.pending.values().any(|p| p.sequence == sequence) {
            return false;
        }
        // G BB6970 passes no seq output for supported modes; BB5FC0 does
        // not register the DPI seq either. G 59F3A0 only handles registered
        // special-display requests. Ordinary replies never drive a new request.
        for error in &response.errors {
            tracing::debug!(sequence, code = error.error_code, detail = %format_pb_error(error.clone()),
                "ordinary display reply; screen reports determine observed state");
        }
        true
    }
}

pub(super) fn supported(state: &StreamControlState) -> bool {
    state.features.as_ref().is_some_and(|p| p.is_windows())
        && protocol(state) == StreamControlProtocol::CaptureSetting
}

fn resolve(
    info: &RemoteDisplayInfo,
    choice: DisplayResolution,
) -> Result<(RemoteDisplayMode, i32)> {
    let (mode, kind) = expand_resolution(info, choice)?;
    anyhow::ensure!(
        info.modes.contains(&mode),
        "此解析度不受支援，需要確認切換超級螢幕"
    );
    Ok((mode, kind))
}

pub(super) fn expand_resolution(
    info: &RemoteDisplayInfo,
    choice: DisplayResolution,
) -> Result<(RemoteDisplayMode, i32)> {
    let (mode, kind) = match choice {
        DisplayResolution::Mode(mode) => (mode, 4),
        DisplayResolution::Initial => (
            info.initial
                .ok_or_else(|| anyhow!("遠端未提供初始解析度"))?,
            3,
        ),
        DisplayResolution::FollowLocal { width, height } => {
            let mode = info
                .modes
                .iter()
                .find(|m| m.width == width && m.height == height)
                .copied()
                .unwrap_or(RemoteDisplayMode {
                    width,
                    height,
                    pixel_width: 0,
                    pixel_height: 0,
                });
            (mode, 2)
        }
    };
    Ok((mode, kind))
}

fn validate_dpi(state: &StreamControlState, info: &RemoteDisplayInfo, dpi: u32) -> Result<()> {
    anyhow::ensure!(state.peer_capture_setting >= 5, "遠端未開放DPI設定");
    anyhow::ensure!(info.dpis.contains(&dpi), "此DPI已不在遠端目前支援清單中");
    Ok(())
}

impl StreamControlHandle {
    pub(crate) fn display_change_pending(&self, screen_id: i32) -> bool {
        lock(&self.shared)
            .display_changes
            .pending
            .contains_key(&screen_id)
    }

    pub(crate) fn pending_display_resolution(&self, screen_id: i32) -> Option<RemoteDisplayMode> {
        let state = lock(&self.shared);
        state.display_changes.pending.get(&screen_id)?.target_mode
    }

    /// Stop waiting locally. Already transmitted physical changes are not rolled back.
    pub(crate) fn cancel_display_change(&self, screen_id: i32) {
        let mut state = lock(&self.shared);
        if let Some(pending) = state.display_changes.pending.remove(&screen_id) {
            state.display_changes.finish(
                screen_id,
                &pending,
                Some("已停止等待這次顯示設定".into()),
            );
            if let Some(status) = state.display_changes.status.get_mut(&screen_id) {
                status.error = false;
            }
        }
    }

    pub fn apply_display_change(
        &self,
        screen_id: i32,
        request: DisplayChangeRequest,
    ) -> Result<()> {
        let mut state = lock(&self.shared);
        ensure_ready(&state)?;
        anyhow::ensure!(supported(&state), "目前僅支援Windows被控端顯示設定");
        anyhow::ensure!(
            request.resolution.is_some() || request.dpi.is_some(),
            "請選擇要修改的顯示設定"
        );
        anyhow::ensure!(
            request.resolution.is_none() || request.dpi.is_none(),
            "解析度與DPI按官方獨立操作，請分別套用"
        );
        let screen = state
            .screens
            .iter()
            .find(|s| s.id == screen_id && s.id >= 0)
            .context("顯示器已中斷連線")?;
        // Official tab menus address the clicked screen directly, without
        // selecting it or starting a capture track first (G 71E220/5E4890).
        anyhow::ensure!(
            screen_id == state.current_screen_id
                || feature_supported(
                    &state,
                    crate::account::feature_ability::Feature::MultiScreen
                ),
            "遠端未開放多螢幕顯示設定"
        );
        let resolution = request
            .resolution
            .map(|r| resolve(&screen.display, r))
            .transpose()?;
        if let Some(dpi) = request.dpi {
            validate_dpi(&state, &screen.display, dpi)?;
        }
        // An explicit choice always sends, as in the official menu helpers.
        // Comparing only a cached value could otherwise suppress a recovery.
        let step = match resolution {
            Some((mode, kind)) => Step::Resolution(mode, kind),
            None => Step::Dpi(request.dpi.expect("one display action required")),
        };
        let sequence = self.send_display_step(&mut state, screen_id, step)?;
        state.display_changes.observations.remove(&screen_id);
        let pending = Pending {
            generation: state.protocol_generation,
            sequence,
            screens_generation: state.screens_generation,
            step,
            target_mode: resolution.map(|(mode, _)| mode),
            target_choice: request.resolution,
            target_dpi: request.dpi,
        };
        if let Some(previous) = state.display_changes.pending.insert(screen_id, pending) {
            tracing::debug!(
                screen_id,
                previous_sequence = previous.sequence,
                sequence,
                "explicit display choice replaces the previous observed target"
            );
        }
        state.display_changes.status.insert(
            screen_id,
            DisplayChangeStatus {
                pending: true,
                message: match step {
                    Step::Resolution(..) => "正在切換解析度…",
                    Step::Dpi(_) => "正在切換DPI…",
                }
                .into(),
                error: false,
                awaiting_report: true,
                requested_resolution: resolution.map(|(mode, _)| mode),
                requested_resolution_choice: request.resolution,
                requested_dpi: request.dpi,
            },
        );
        Ok(())
    }

    fn send_display_step(
        &self,
        state: &mut StreamControlState,
        id: i32,
        step: Step,
    ) -> Result<i64> {
        let mut request = capture_setting_request(state.baseline)?;
        request.screen_id = id;
        // G FD93E0(screen, false) -> FD9150: both ordinary actions start
        // with the current screen rectangle, including pixel dimensions.
        let screen = state
            .screens
            .iter()
            .find(|screen| screen.id == id)
            .context("顯示器已中斷連線")?;
        request.resolution_width = i32::try_from(screen.display.current.width)?;
        request.resolution_height = i32::try_from(screen.display.current.height)?;
        request.resolution_pixel_width = i32::try_from(screen.display.current.pixel_width)?;
        request.resolution_pixel_height = i32::try_from(screen.display.current.pixel_height)?;
        match step {
            Step::Resolution(mode, kind) => {
                request.resolution_width = i32::try_from(mode.width)?;
                request.resolution_height = i32::try_from(mode.height)?;
                request.resolution_pixel_width = i32::try_from(mode.pixel_width)?;
                request.resolution_pixel_height = i32::try_from(mode.pixel_height)?;
                request.resolution_type = kind;
                #[cfg(target_os = "macos")]
                {
                    request.auto_frame_quality =
                        super::settings::mac_auto_quality(state, Some(mode));
                }
            }
            Step::Dpi(dpi) => request.dpi_scale = i32::try_from(dpi)?,
        }
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.wrapping_add(1);
        tracing::info!(
            screen_id = id,
            sequence,
            width = request.resolution_width,
            height = request.resolution_height,
            dpi = request.dpi_scale,
            resolution_type = request.resolution_type,
            "display setting requested"
        );
        self.outgoing
            .send(OutgoingControlMessage {
                sequence,
                payload: encode_capture_request(sequence, request),
                protocol: protocol(state),
                completion: None,
            })
            .map_err(|_| anyhow!("顯示設定傳送工作已結束"))?;
        Ok(sequence)
    }

    pub(super) fn drive_display_changes(&self, state: &mut StreamControlState) {
        state.display_changes.report_generation = state.screens_generation;
        let operations = std::mem::take(&mut state.display_changes.pending);
        for (id, pending) in operations {
            let screen = state.screens.iter().find(|s| s.id == id);
            let failure = if pending.generation != state.protocol_generation
                || ensure_ready(state).is_err()
            {
                Some("連線狀態已變化，顯示設定未確認".into())
            } else if screen.is_none() {
                Some("顯示器已中斷連線".into())
            } else {
                None
            };
            if let Some(failure) = failure {
                state.display_changes.finish(id, &pending, Some(failure));
                continue;
            }
            let info = &screen.expect("screen checked").display;
            let matches = match pending.step {
                Step::Resolution(mode, _) => info.current == mode,
                Step::Dpi(dpi) => info.current_dpi == dpi,
            };
            if state.screens_generation > pending.screens_generation && matches {
                tracing::info!(
                    screen_id = id,
                    sequence = pending.sequence,
                    "display setting confirmed by remote screen state"
                );
                state.display_changes.finish(id, &pending, None);
            } else {
                state.display_changes.pending.insert(id, pending);
            }
        }
        state.display_changes.observe_reports(
            state.protocol_generation,
            state.screens_generation,
            &state.screens,
        );
        state.display_changes.refresh_completed(&state.screens);
        state
            .display_changes
            .status
            .retain(|id, _| state.screens.iter().any(|s| s.id == *id));
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn mac_resolution_catalog_round_trip() {
    use crate::features::host::peer::screens::ScreenInfo;
    use crate::platform::display::topology::{Mode, Target};
    use prost::Message;
    let initial = crate::media::capture::Screen {
        id: 7,
        device_name: "42".into(),
        display_name: "OpenUUYC 4K".into(),
        width: 3840,
        height: 2160,
        left: 0,
        top: 0,
        primary: true,
        fps: 144,
        dpi_scale: Some(200),
        hdr: false,
        adapter: 0,
        render_adapter: None,
        identity: Some("mac/42".into()),
    };
    let sizes = [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];
    let target = Target {
        identity: "mac/42".into(),
        name: initial.display_name.clone(),
        source: "42".into(),
        adapter: 0,
        adapter_path: String::new(),
        target: 42,
        source_adapter: 0,
        source_id: 7,
        active: true,
        available: true,
        virtual_provider: None,
        preferred_mode: Some((3840, 2160)),
        dpi: None,
        modes: sizes
            .iter()
            .map(|&(width, height)| Mode {
                width,
                height,
                hz: initial.fps,
            })
            .collect(),
    };
    let mut info = ScreenInfo {
        modes_enumerated: true,
        screen: initial.clone(),
        initial,
        target: Some(target),
        kind: 0,
        resolution_type: 3,
    };
    let tracks = BTreeMap::from([(7, 0)]);
    for (width, height) in [
        (3840, 2160),
        (2560, 1440),
        (1920, 1080),
        (1280, 720),
        (3840, 2160),
    ] {
        info.screen.width = width;
        info.screen.height = height;
        let bytes = publisher::screen_states(std::slice::from_ref(&info), &tracks, 7, false);
        let Some(PbPayload::Screens(sources)) =
            PbControlMessage::decode(bytes.as_slice()).unwrap().payload
        else {
            panic!("missing screen catalog")
        };
        assert_eq!(sources.current_screen_id, 7);
        let screen = &sources.screens[0];
        assert_eq!((screen.id, screen.video_track_index), (7, 0));
        assert_eq!(screen.fps, 144);
        let display = RemoteDisplayInfo::from_screen(screen).unwrap();
        assert_eq!(
            display
                .modes
                .iter()
                .map(|m| (m.width, m.height))
                .collect::<Vec<_>>(),
            sizes
        );
        assert_eq!(
            (display.current.width, display.current.height),
            (width, height)
        );
        assert_eq!(
            resolve(&display, DisplayResolution::Initial).unwrap(),
            (display.modes[3], 3)
        );
        for mode in &display.modes {
            assert_eq!(
                (mode.width, mode.height),
                (mode.pixel_width, mode.pixel_height)
            );
            assert_eq!(
                resolve(&display, DisplayResolution::Mode(*mode)).unwrap(),
                (*mode, 4)
            );
        }
        assert_eq!(
            resolve(
                &display,
                DisplayResolution::FollowLocal {
                    width: 2560,
                    height: 1440
                }
            )
            .unwrap(),
            (display.modes[2], 2)
        );
        assert!(
            resolve(
                &display,
                DisplayResolution::FollowLocal {
                    width: 7680,
                    height: 4320
                }
            )
            .is_err()
        );
        info.resolution_type = 4;
    }
}
