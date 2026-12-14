//! Capture activation and negotiated video-track registration.
use super::wire::{
    PbControlMessage, PbPayload, PbRequestHeader, PbRpcRequest, PbRpcRequestPayload,
    PbSendVideoTrackRequest, PbSimpleAction, encode_envelope,
};
use super::{
    OutgoingControlMessage, StreamControlHandle, StreamControlState, ensure_business_ready,
    ensure_ready, feature_supported, lock, protocol,
};
use anyhow::{Result, anyhow, bail};
use prost::Message as _;

impl StreamControlHandle {
    pub(crate) async fn set_video_enabled(&self, enabled: bool) -> Result<()> {
        if !enabled {
            self.mouse.disable();
            self.set_viewing_enabled(false);
        }
        if enabled {
            self.set_viewing_enabled(true);
            self.ensure_video_tracks_registered().await?;
        }
        self.media_action(if enabled { 8 } else { 7 }).await?;
        if enabled {
            self.set_viewing_enabled(true);
        }
        Ok(())
    }

    /// End both media sources while an attachment still needs the data channels.
    pub(crate) async fn quit_capture(&self) -> Result<()> {
        self.media_action(21).await
    }

    async fn media_action(&self, action: i32) -> Result<()> {
        let (complete, done) = tokio::sync::oneshot::channel();
        {
            let mut state = lock(&self.shared);
            anyhow::ensure!(
                state.pb_connected && state.text_channel_open,
                "媒體控制通道尚未準備好"
            );
            let sequence = state.next_sequence;
            state.next_sequence += 1;
            self.outgoing
                .send(OutgoingControlMessage {
                    annotation_generation: None,
                    sequence,
                    payload: encode_envelope(
                        sequence,
                        PbPayload::SimpleAction(PbSimpleAction {
                            action,
                            args: match action {
                                21 => String::new(),
                                // Signal an explicit return to audio after a shared
                                // viewer quit. Legacy peers keep their existing wire format.
                                7 if state.peer_clipboard_reports_ready
                                    || state
                                        .capability
                                        .as_ref()
                                        .is_some_and(|c| c.openuuyc_host) =>
                                {
                                    serde_json::json!({"screen_id":-1,"audio_only":true})
                                        .to_string()
                                }
                                _ => serde_json::json!({"screen_id":-1}).to_string(),
                            },
                            params: None,
                        }),
                    ),
                    protocol: protocol(&state),
                    completion: Some(complete),
                })
                .map_err(|_| anyhow!("媒體連線已關閉"))?;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), done)
            .await
            .map_err(|_| anyhow!("畫面切換請求傳送逾時"))?
            .map_err(|_| anyhow!("媒體連線已關閉"))?
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }
    pub(crate) async fn wait_media_control(&self) -> Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                {
                    let state = lock(&self.shared);
                    if state.pb_connected && state.text_channel_open {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| anyhow!("媒體控制通道握手逾時"))
    }
    pub(crate) async fn stop_acquire_update(&self) -> Result<()> {
        let (complete, done) = tokio::sync::oneshot::channel();
        {
            let mut state = lock(&self.shared);
            ensure_ready(&state)?;
            if state.remote_upgrade.is_none() {
                bail!("目前工作階段不支援被控端更新");
            }
            let sequence = state.next_sequence;
            state.next_sequence += 1;
            self.outgoing
                .send(OutgoingControlMessage {
                    annotation_generation: None,
                    sequence,
                    payload: PbControlMessage {
                        seq: 0,
                        timestamp: 0,
                        payload: Some(PbPayload::SimpleAction(PbSimpleAction {
                            action: 20,
                            args: String::new(),
                            params: None,
                        })),
                    }
                    .encode_to_vec(),
                    protocol: protocol(&state),
                    completion: Some(complete),
                })
                .map_err(|_| anyhow!("觀看連線已關閉"))?;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), done)
            .await
            .map_err(|_| anyhow!("延後安裝請求傳送逾時"))?
            .map_err(|_| anyhow!("觀看連線已關閉"))?
            .map_err(anyhow::Error::msg)
    }

    /// Ordinary desktop capture only. Negative IDs include all-screen actions
    /// and are never accepted from a single monitor/window operation.
    pub async fn set_screen_capture(&self, screen_id: i32, active: bool) -> Result<()> {
        if active {
            let state = lock(&self.shared);
            if screen_id != state.current_screen_id
                && !feature_supported(
                    &state,
                    crate::account::feature_ability::Feature::MultiScreen,
                )
            {
                bail!("官方目前能力設定未開放多螢幕觀看");
            }
        }
        if screen_id < 0
            || !self
                .snapshot()
                .screens
                .iter()
                .any(|screen| screen.id == screen_id)
        {
            bail!("顯示器已不可用");
        }
        if active {
            self.ensure_video_tracks_registered().await?;
        }
        let (complete, done) = tokio::sync::oneshot::channel();
        {
            let mut state = lock(&self.shared);
            ensure_business_ready(&state)?;
            if screen_id < 0 || !state.screens.iter().any(|screen| screen.id == screen_id) {
                bail!("顯示器已不可用");
            }
            let sequence = state.next_sequence;
            state.next_sequence += 1;
            let payload = PbControlMessage {
                seq: sequence,
                timestamp: 0,
                payload: Some(PbPayload::SimpleAction(PbSimpleAction {
                    action: if active { 8 } else { 7 },
                    args: serde_json::json!({"screen_id":screen_id}).to_string(),
                    params: None,
                })),
            }
            .encode_to_vec();
            self.outgoing
                .send(OutgoingControlMessage {
                    annotation_generation: None,
                    sequence,
                    payload,
                    protocol: protocol(&state),
                    completion: Some(complete),
                })
                .map_err(|_| anyhow!("觀看連線已關閉"))?;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), done)
            .await
            .map_err(|_| anyhow!("螢幕擷取請求傳送逾時"))?
            .map_err(|_| anyhow!("觀看連線已關閉"))?
            .map_err(anyhow::Error::msg)
    }

    pub(crate) fn set_available_video_tracks(&self, mut tracks: Vec<i32>) {
        tracks.retain(|index| *index >= 0);
        tracks.sort_unstable();
        tracks.dedup();
        let mut state = lock(&self.shared);
        if state.available_video_tracks != tracks {
            tracing::info!(
                ?tracks,
                "negotiated remote video tracks available for capture registration"
            );
            state.available_video_tracks = tracks;
            state.track_registration_error = None;
        }
        self.maybe_register_video_tracks(&mut state);
    }

    pub(super) async fn ensure_video_tracks_registered(&self) -> Result<()> {
        {
            let mut state = lock(&self.shared);
            anyhow::ensure!(
                state.pb_connected && state.text_channel_open,
                "媒體控制通道尚未準備好"
            );
            if state.available_video_tracks.is_empty() {
                bail!("被控端未協商可用的視訊軌道");
            }
            state.track_registration_error = None;
            self.maybe_register_video_tracks(&mut state);
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                {
                    let state = lock(&self.shared);
                    if let Some(error) = &state.track_registration_error {
                        bail!("{error}");
                    }
                    if state.available_video_tracks == state.registered_video_tracks {
                        return Ok(());
                    }
                    if !state.pb_connected {
                        bail!("觀看連線已中斷");
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| {
            let mut state = lock(&self.shared);
            state.track_registration = None;
            state.track_registration_error = Some("視訊軌道註冊未收到確認".into());
            anyhow!("視訊軌道註冊未收到確認")
        })?
    }

    pub(super) fn maybe_register_video_tracks(&self, state: &mut StreamControlState) {
        if !state.viewing_enabled
            || !state.pb_connected
            || !state.text_channel_open
            || state.available_video_tracks.is_empty()
            || state.available_video_tracks == state.registered_video_tracks
            || state.track_registration.is_some()
            || state.track_registration_error.is_some()
        {
            return;
        }
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.wrapping_add(1);
        let tracks = state.available_video_tracks.clone();
        let request = PbRpcRequest {
            request_header: Some(PbRequestHeader {
                request_id: sequence,
            }),
            payload: Some(PbRpcRequestPayload::SendVideoTrack(
                PbSendVideoTrackRequest {
                    video_track_index: tracks.clone(),
                },
            )),
        };
        let payload = encode_envelope(sequence, PbPayload::RpcRequest(request.encode_to_vec()));
        if self
            .outgoing
            .send(OutgoingControlMessage {
                annotation_generation: None,
                sequence,
                payload,
                protocol: protocol(state),
                completion: None,
            })
            .is_ok()
        {
            state.track_registration = Some((sequence, tracks));
        } else {
            state.track_registration_error = Some("視訊軌道註冊傳送失敗".into());
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn closing_viewer_stops_both_sources_but_listening_only_stops_video() -> Result<()> {
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
    let (handle, mut outgoing, _) =
        StreamControlHandle::new(profile, PerformanceMonitor::new("shared"));
    {
        let mut s = lock(&handle.shared);
        s.control_channel_open = true;
        s.text_channel_open = true;
        s.pb_connected = true;
        s.peer_capture_setting = 4;
        s.peer_clipboard_reports_ready = true;
    }
    let close = handle.quit_capture();
    let receive = async {
        let sent = outgoing.recv().await.unwrap();
        let Some(PbPayload::SimpleAction(request)) =
            PbControlMessage::decode(sent.payload.as_slice())
                .unwrap()
                .payload
        else {
            panic!("missing quit")
        };
        assert_eq!(request.action, 21);
        sent.completion.unwrap().send(Ok(())).unwrap();
    };
    let (result, _) = tokio::join!(close, receive);
    result?;
    let listen = handle.set_video_enabled(false);
    let receive = async {
        let sent = outgoing.recv().await.unwrap();
        let Some(PbPayload::SimpleAction(request)) =
            PbControlMessage::decode(sent.payload.as_slice())
                .unwrap()
                .payload
        else {
            panic!("missing audio intent")
        };
        assert_eq!(request.action, 7);
        let args: serde_json::Value = serde_json::from_str(&request.args).unwrap();
        assert_eq!(args["audio_only"], true);
        assert_eq!(args["screen_id"], -1);
        sent.completion.unwrap().send(Ok(())).unwrap();
    };
    let (result, _) = tokio::join!(listen, receive);
    result
}
