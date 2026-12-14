use super::wire::PbRpcRequestPayload;
use super::*;

#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct PolicyRequest {
    #[prost(int32, tag = "1")]
    pub(super) policy: i32,
}
#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct PolicyResponse {
    #[prost(int32, tag = "1")]
    pub error_code: i32,
}

impl StreamControlHandle {
    pub(crate) fn microphone(&self) -> &crate::media::microphone::Microphone {
        &self.microphone
    }

    pub(crate) fn microphone_available(&self) -> bool {
        let state = lock(&self.shared);
        state.features.as_ref().is_some_and(|p| {
            p.is_windows() && p.supports(crate::account::feature_ability::Feature::Microphone)
        }) && self.microphone.configured()
    }

    pub(crate) fn set_microphone_enabled(&self, enabled: bool) -> Result<()> {
        let mut state = lock(&self.shared);
        if enabled {
            ensure_ready(&state)?;
            if !state.features.as_ref().is_some_and(|p| {
                p.is_windows() && p.supports(crate::account::feature_ability::Feature::Microphone)
            }) {
                bail!("遠端未開放麥克風功能");
            }
            if !state.viewing_enabled || state.mouse.mode() == MouseMode::View {
                bail!("請先開啟鍵盤與滑鼠控制，再開啟麥克風");
            }
            if !self.microphone.configured() {
                bail!("遠端未協商可接收的Opus麥克風軌道");
            }
            self.microphone.start()?;
        }
        self.request_microphone_locked(&mut state, enabled)
    }

    fn request_microphone_locked(
        &self,
        state: &mut StreamControlState,
        enabled: bool,
    ) -> Result<()> {
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.wrapping_add(1);
        self.microphone.request(sequence, enabled);
        if !state.pb_connected || !state.text_channel_open {
            self.microphone.disconnect();
            if enabled {
                bail!("麥克風控制通道尚未準備好");
            }
            return Ok(());
        }
        let payload = encode_envelope(
            sequence,
            PbPayload::RpcRequest(
                PbRpcRequest {
                    request_header: Some(PbRequestHeader {
                        request_id: sequence,
                    }),
                    payload: Some(PbRpcRequestPayload::VirtualAudioDriverPolicy(
                        PolicyRequest {
                            policy: i32::from(enabled),
                        },
                    )),
                }
                .encode_to_vec(),
            ),
        );
        if self
            .outgoing
            .send(OutgoingControlMessage {
                annotation_generation: None,
                sequence,
                payload,
                protocol: StreamControlProtocol::CaptureSetting,
                completion: None,
            })
            .is_err()
        {
            self.microphone.send_failed(sequence, "工作階段已結束");
            bail!("工作階段已結束");
        }
        Ok(())
    }

    pub(super) fn disable_microphone_locked(&self, state: &mut StreamControlState) {
        if self.microphone.snapshot().enabled
            || (self.microphone.needs_cleanup()
                && state.mouse_transport_connected
                && state.pb_connected
                && state.text_channel_open)
        {
            if let Err(e) = self.request_microphone_locked(state, false) {
                tracing::debug!(%e,"microphone revoked locally");
            }
        }
    }
}
