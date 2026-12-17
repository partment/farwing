//! 主控端开关被控端的黑屏防护（官方 PrivateScreenSetting RPC）。
//!
//! 被控端按连接保存黑屏状态，这里的状态也跟着这条连接的句柄一起重建。
use super::wire::{
    PRIVACY_BLACK, PbPrivateScreenRequest, PbPrivateScreenResponse, PbRpcRequestPayload,
};
use super::*;

#[derive(Default)]
pub(super) struct PrivacyScreen {
    enabled: bool,
    pending: Option<(i64, bool, Instant)>,
    error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PrivacySnapshot {
    pub supported: bool,
    pub enabled: bool,
    pub pending: bool,
    pub error: Option<String>,
}

impl PrivacyScreen {
    pub(super) fn changing_or_enabled(&self) -> bool {
        self.enabled || self.pending.is_some()
    }
    pub(super) fn snapshot(&self, supported: bool) -> PrivacySnapshot {
        PrivacySnapshot {
            supported,
            enabled: self.enabled,
            pending: self.pending.is_some(),
            error: self.error.clone(),
        }
    }

    pub(super) fn disconnect(&mut self) {
        *self = Self::default();
    }

    pub(super) fn expire(&mut self) {
        // Windows 可能需要等待虛擬顯示器上線、切換配置，再重新啟動擷取。
        if self
            .pending
            .is_some_and(|(_, _, sent)| sent.elapsed() >= std::time::Duration::from_secs(20))
        {
            self.pending = None;
            self.error = Some("未收到螢幕隱私保護確認，請檢查被控端後再試一次".into());
        }
    }
    /// 被控端记住的黑屏设置（SettingMetric.private_screen）；等回执时以回执为准。
    pub(super) fn remembered(&mut self, enabled: bool) {
        if self.pending.is_none() {
            self.enabled = enabled;
        }
    }

    pub(super) fn send_failed(&mut self, sequence: i64, error: &str) -> bool {
        if !self.pending.is_some_and(|(id, ..)| id == sequence) {
            return false;
        }
        self.pending = None;
        self.error = Some(format!("螢幕隱私保護請求傳送失敗：{error}"));
        true
    }

    pub(super) fn response(&mut self, sequence: i64, bytes: &[u8]) -> Result<()> {
        let Some((_, requested, _)) = self.pending.filter(|(id, ..)| *id == sequence) else {
            return Ok(());
        };
        let reply = PbPrivateScreenResponse::decode(bytes)?;
        self.pending = None;
        // 被控端会报当前状态；没报时才按请求成败推断。
        if reply.cur_privacy_type > 0 {
            self.enabled = reply.cur_privacy_type == PRIVACY_BLACK;
        } else if reply.error_code == 0 {
            self.enabled = requested;
        }

        self.error = (reply.error_code != 0).then(|| {
            if requested && !self.enabled {
                return format!(
                    "未能隱藏遠端螢幕（錯誤碼 {}）。若被控端使用 Windows，請確認已安裝 OpenUUYC 虛擬顯示驅動程式。",
                    reply.error_code
                );
            }
            format!(
                "遠端螢幕隱私設定失敗（錯誤碼 {}），原因見被控端記錄",
                reply.error_code
            )
        });
        tracing::info!(
            request_id = sequence,
            code = reply.error_code,
            enabled = self.enabled,
            "privacy screen response received"
        );
        Ok(())
    }
}

impl StreamControlHandle {
    pub(crate) fn set_privacy_screen(&self, enable: bool) -> Result<()> {
        let mut state = lock(&self.shared);
        ensure_business_ready(&state)?;
        anyhow::ensure!(!state.assistance, "遠端協助不開放螢幕隱私保護");
        anyhow::ensure!(state.peer_private_screen >= 1, "遠端不支援螢幕隱私保護");
        anyhow::ensure!(
            !state.topology.status.pending || state.topology.status.dismissed,
            "正在切換顯示器，請稍後再試"
        );
        anyhow::ensure!(
            state.privacy.pending.is_none(),
            "正在等待被控端確認螢幕隱私保護"
        );
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.wrapping_add(1);
        let request = PbRpcRequest {
            request_header: Some(PbRequestHeader {
                request_id: sequence,
            }),
            payload: Some(PbRpcRequestPayload::PrivateScreenSetting(
                PbPrivateScreenRequest {
                    enable,
                    privacy_type: PRIVACY_BLACK,
                }
                .encode_to_vec(),
            )),
        };
        self.outgoing
            .send(OutgoingControlMessage {
                sequence,
                payload: encode_envelope(sequence, PbPayload::RpcRequest(request.encode_to_vec())),
                protocol: StreamControlProtocol::CaptureSetting,
                completion: None,
            })
            .map_err(|_| anyhow!("工作階段已結束"))?;
        state.privacy.pending = Some((sequence, enable, Instant::now()));
        state.privacy.error = None;
        tracing::info!(enable, request_id = sequence, "privacy screen requested");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};

    fn reply(request_id: i64, error_code: i32, current: i32) -> Vec<u8> {
        PbControlMessage {
            payload: Some(PbPayload::RpcResponse(PbRpcResponse {
                response_header: Some(PbResponseHeader { request_id }),
                payload: Some(PbRpcResponsePayload::PrivateScreenSetting(
                    PbPrivateScreenResponse {
                        error_code,
                        req_privacy_type: PRIVACY_BLACK,
                        cur_privacy_type: current,
                    }
                    .encode_to_vec(),
                )),
            })),
            ..Default::default()
        }
        .encode_to_vec()
    }

    #[test]
    fn privacy_screen_follows_the_host_reply() -> Result<()> {
        let profile = ConnectionMediaOptions::default().resolve(LocalDisplayInfo::FALLBACK)?;
        let (handle, mut outgoing, _) =
            StreamControlHandle::new(profile, PerformanceMonitor::new("test"));
        {
            let mut state = lock(&handle.shared);
            state.control_channel_open = true;
            state.text_channel_open = true;
            state.pb_connected = true;
            state.peer_capture_setting = 6;
        }
        assert!(handle.set_privacy_screen(true).is_err());
        assert!(!handle.snapshot().privacy.supported);
        lock(&handle.shared).peer_private_screen = 1;
        assert!(handle.snapshot().privacy.supported);
        lock(&handle.shared).topology.status.pending = true;
        assert!(handle.set_privacy_screen(true).is_err());
        lock(&handle.shared).topology.status.pending = false;

        handle.set_privacy_screen(true)?;
        let failed = outgoing.try_recv()?;
        handle.handle_protocol_message(
            &reply(failed.sequence, -1, super::super::wire::PRIVACY_OFF),
            PbMessageSource::Text,
        )?;
        let rejected = handle.snapshot().privacy;
        assert!(!rejected.enabled && !rejected.pending);
        assert!(rejected.error.unwrap().contains("未能隱藏"));

        handle.set_privacy_screen(true)?;
        let sent = outgoing.try_recv()?;
        let Some(PbPayload::RpcRequest(bytes)) =
            PbControlMessage::decode(sent.payload.as_slice())?.payload
        else {
            bail!("expected an RPC request");
        };
        let Some(PbRpcRequestPayload::PrivateScreenSetting(bytes)) =
            PbRpcRequest::decode(bytes.as_slice())?.payload
        else {
            bail!("expected a privacy screen request");
        };
        assert_eq!(
            PbPrivateScreenRequest::decode(bytes.as_slice())?,
            PbPrivateScreenRequest {
                enable: true,
                privacy_type: PRIVACY_BLACK,
            }
        );
        assert!(handle.snapshot().privacy.pending);
        assert!(handle.set_privacy_screen(false).is_err());
        handle.handle_protocol_message(
            &reply(sent.sequence + 1, 0, PRIVACY_BLACK),
            PbMessageSource::Text,
        )?;
        assert!(handle.snapshot().privacy.pending);
        handle.handle_protocol_message(
            &reply(sent.sequence, 0, PRIVACY_BLACK),
            PbMessageSource::Text,
        )?;
        let privacy = handle.snapshot().privacy;
        assert!(privacy.enabled && !privacy.pending && privacy.error.is_none());

        handle.set_privacy_screen(false)?;
        let sent = outgoing.try_recv()?;
        handle.handle_protocol_message(
            &reply(sent.sequence, -1, PRIVACY_BLACK),
            PbMessageSource::Text,
        )?;
        let privacy = handle.snapshot().privacy;
        assert!(privacy.enabled && privacy.error.is_some());

        handle.set_privacy_screen(false)?;
        let sent = outgoing.try_recv()?;
        handle.mark_send_failed(sent.sequence, "test send failure");
        let privacy = handle.snapshot().privacy;
        assert!(privacy.enabled && !privacy.pending && privacy.error.is_some());
        handle.set_privacy_screen(false)?;
        lock(&handle.shared).privacy.pending.as_mut().unwrap().2 -=
            std::time::Duration::from_secs(21);
        handle.poll_timeouts();
        assert!(!handle.snapshot().privacy.pending);
        assert!(handle.snapshot().privacy.error.unwrap().contains("未收到"));
        lock(&handle.shared).assistance = true;
        assert!(!handle.snapshot().privacy.supported);
        assert!(handle.set_privacy_screen(true).is_err());
        Ok(())
    }
}
