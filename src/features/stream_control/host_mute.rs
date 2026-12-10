//! 主控端开关被控端静音：官方 SimpleAction 14 静音、16 恢复，被控端按主控设备记住。
//!
//! SimpleAction 没有回复。连上后用 SystemMetrics 读一次 SettingMetric.keep_mute 当初始
//! 状态，之后照自己发出的开关更新。
use super::*;

const ACTION_MUTE_SYSTEM: i32 = 14;
const ACTION_MUTE_RESTORE: i32 = 16;
const METRIC_SETTING: i32 = 2;

#[derive(Default)]
pub(super) struct HostMute {
    queried: bool,
    pub(super) enabled: bool,
}

impl HostMute {
    pub(super) fn disconnect(&mut self) {
        self.queried = false;
    }

    /// 带设置项的 SystemMetrics 才是 METRIC_SETTING 的回复。
    pub(super) fn metrics(&mut self, bytes: &[u8]) -> Result<()> {
        #[derive(Clone, PartialEq, prost::Message)]
        struct Metrics {
            #[prost(message, optional, tag = "4")]
            setting: Option<Setting>,
        }
        #[derive(Clone, PartialEq, prost::Message)]
        struct Setting {
            #[prost(bool, tag = "1")]
            keep_mute: bool,
        }
        if let Some(setting) = Metrics::decode(bytes)?.setting {
            self.enabled = setting.keep_mute;
        }
        Ok(())
    }
}

/// 对端握手时报了 FF_SIMPLE_ACTION_MUTING 以上。
pub(super) fn supported(state: &StreamControlState) -> bool {
    state.peer_simple_action >= 1 && ensure_business_ready(state).is_ok()
}

impl StreamControlHandle {
    /// 每条连接问一次被控端记住的静音设置。
    pub(super) fn query_host_mute(&self, state: &mut StreamControlState) {
        if state.host_mute.queried || !supported(state) {
            return;
        }
        #[derive(Clone, PartialEq, prost::Message)]
        struct Request {
            #[prost(int32, repeated, tag = "1")]
            metrics: Vec<i32>,
        }
        let request = Request {
            metrics: vec![METRIC_SETTING],
        };
        state.host_mute.queried = self
            .send_unanswered(state, PbPayload::SystemMetrics(request.encode_to_vec()))
            .is_ok();
    }

    pub(crate) fn set_host_mute(&self, enable: bool) -> Result<()> {
        let mut state = lock(&self.shared);
        anyhow::ensure!(supported(&state), "对端不支持被控端静音");
        let action = PbSimpleAction {
            action: if enable {
                ACTION_MUTE_SYSTEM
            } else {
                ACTION_MUTE_RESTORE
            },
            args: String::new(),
            params: None,
        };
        self.send_unanswered(&mut state, PbPayload::SimpleAction(action))?;
        state.host_mute.enabled = enable;
        tracing::info!(enable, "host speaker mute requested");
        Ok(())
    }

    fn send_unanswered(&self, state: &mut StreamControlState, payload: PbPayload) -> Result<()> {
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.wrapping_add(1);
        self.outgoing
            .send(OutgoingControlMessage {
                annotation_generation: None,
                sequence,
                payload: encode_envelope(sequence, payload),
                protocol: StreamControlProtocol::CaptureSetting,
                completion: None,
            })
            .map_err(|_| anyhow!("会话已结束"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::performance::PerformanceMonitor;
    use crate::media::{ConnectionMediaOptions, LocalDisplayInfo};
    use anyhow::Context as _;

    fn sent_payload(sent: OutgoingControlMessage) -> Result<PbPayload> {
        PbControlMessage::decode(sent.payload.as_slice())?
            .payload
            .context("expected a payload")
    }

    #[test]
    fn host_mute_starts_from_the_setting_metric() -> Result<()> {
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
        assert!(handle.set_host_mute(true).is_err());
        assert_eq!(handle.snapshot().host_mute, None);
        {
            let mut state = lock(&handle.shared);
            state.peer_simple_action = 1;
            handle.query_host_mute(&mut state);
            handle.query_host_mute(&mut state);
        }
        let PbPayload::SystemMetrics(request) = sent_payload(outgoing.try_recv()?)? else {
            bail!("expected a metrics request");
        };
        assert!(outgoing.try_recv().is_err(), "每条连接只问一次");
        // 本项目的被控端认得这个请求。
        assert!(crate::features::file_transfer::host::settings_requested(
            &encode_envelope(1, PbPayload::SystemMetrics(request))
        )?);

        #[derive(Clone, PartialEq, prost::Message)]
        struct Setting {
            #[prost(bool, tag = "1")]
            keep_mute: bool,
        }
        #[derive(Clone, PartialEq, prost::Message)]
        struct Metrics {
            #[prost(int32, repeated, tag = "1")]
            requested: Vec<i32>,
            #[prost(message, optional, tag = "4")]
            setting: Option<Setting>,
        }
        let reply = Metrics {
            requested: vec![METRIC_SETTING],
            setting: Some(Setting { keep_mute: true }),
        };
        handle.handle_protocol_message(
            &encode_envelope(2, PbPayload::SystemMetrics(reply.encode_to_vec())),
            PbMessageSource::Text,
        )?;
        assert_eq!(handle.snapshot().host_mute, Some(true));

        handle.set_host_mute(false)?;
        let PbPayload::SimpleAction(action) = sent_payload(outgoing.try_recv()?)? else {
            bail!("expected a simple action");
        };
        assert_eq!(action.action, ACTION_MUTE_RESTORE);
        // iOS 从 CONTROL 发这类动作，被控端要当成会话请求交给连接处理。
        assert_eq!(
            crate::features::stream_control::publisher::session_request(&encode_envelope(
                3,
                PbPayload::SimpleAction(action)
            ))?,
            Some("MuteRestore")
        );
        assert_eq!(handle.snapshot().host_mute, Some(false));
        Ok(())
    }
}
