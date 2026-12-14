//! Local encoder constraints applied once when admitting a new connection.
use super::format::{Backend, Capability, Codec};
use serde::{Deserialize, Serialize};

pub(crate) use crate::media::selection::ProcessingMode as EncoderMode;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum EncoderCodec {
    #[default]
    Automatic,
    H264,
    H265,
    Av1,
}
impl EncoderCodec {
    pub const ALL: [Self; 4] = [Self::Automatic, Self::Av1, Self::H265, Self::H264];
    pub fn label(self) -> &'static str {
        match self {
            Self::Automatic => "自動協商 AV1 / H.265 / H.264",
            Self::H264 => "僅 H.264",
            Self::H265 => "僅 H.265",
            Self::Av1 => "僅 AV1",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum FrameRateOverride {
    Display,
    Fixed(u32),
}

impl FrameRateOverride {
    pub const ALL: [Self; 6] = [
        Self::Fixed(30),
        Self::Fixed(60),
        Self::Fixed(90),
        Self::Fixed(120),
        Self::Fixed(144),
        Self::Display,
    ];

    // Negotiate headroom for display changes. Capture caps each track at its live refresh rate.
    pub fn ceiling(self) -> u32 {
        match self {
            Self::Display => 144,
            Self::Fixed(fps) => fps,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Display => "依被控端螢幕更新率（最高 144 FPS）".into(),
            Self::Fixed(fps) => format!("{fps} FPS"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EncodingSettings {
    pub mode: EncoderMode,
    pub codec: EncoderCodec,
    #[serde(default)]
    pub preferred_codec: crate::media::CodecPreference,
    #[serde(default)]
    pub gpu: Option<crate::media::selection::GpuId>,
    /// Process-wide host GPU High instead of the default Realtime policy.
    #[serde(default)]
    pub gpu_compatibility: bool,
    /// Per-screen ceiling for controllers without OpenUUYC extensions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_bitrate_mbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_fps: Option<FrameRateOverride>,
}
impl EncodingSettings {
    pub fn accepts(self, capability: &Capability) -> bool {
        let software = capability.backend == Backend::Software;
        (match self.mode {
            EncoderMode::Automatic => true,
            EncoderMode::Hardware => !software,
            EncoderMode::Software => software,
        }) && match self.codec {
            EncoderCodec::Automatic => true,
            EncoderCodec::H264 => capability.format.codec == Codec::H264,
            EncoderCodec::H265 => capability.format.codec == Codec::H265,
            EncoderCodec::Av1 => capability.format.codec == Codec::Av1,
        }
    }
    pub fn validate(self) -> anyhow::Result<()> {
        if let Some(rate) = self.official_fps {
            anyhow::ensure!(
                FrameRateOverride::ALL.contains(&rate),
                "不支援的官方主控影格率上限"
            );
        }
        if let Some(mbps) = self.official_bitrate_mbps {
            let max = crate::features::stream_control::MAX_CUSTOM_BITRATE_MBPS;
            anyhow::ensure!(
                (1..=max).contains(&mbps),
                "視訊位元率上限應為 1 到 {max} Mbps"
            );
        }
        anyhow::ensure!(
            !self.preferred_codec.restricted(),
            "格式首選不能包含強制限制"
        );
        anyhow::ensure!(
            self.mode != EncoderMode::Software
                || matches!(self.codec, EncoderCodec::Automatic | EncoderCodec::H264),
            "軟體編碼僅支援 H.264，請選擇自動或 H.264"
        );
        Ok(())
    }
    pub fn select(self, capabilities: &[Capability]) -> anyhow::Result<Vec<Capability>> {
        self.validate()?;
        let selected: Vec<_> = capabilities
            .iter()
            .filter(|capability| self.accepts(capability))
            .cloned()
            .collect();
        anyhow::ensure!(
            !selected.is_empty(),
            "目前螢幕沒有符合本機編碼設定的可用編碼器"
        );
        Ok(selected)
    }
}

#[test]
fn official_bitrate_is_opt_in_and_validated() {
    let mut settings: EncodingSettings =
        serde_json::from_str(r#"{"mode":"Automatic","codec":"Automatic"}"#).unwrap();
    assert_eq!(settings.official_bitrate_mbps, None);
    for mbps in [1, 20, 37, 50, 100, 500] {
        settings.official_bitrate_mbps = Some(mbps);
        settings.validate().unwrap();
        let encoded = serde_json::to_vec(&settings).unwrap();
        assert_eq!(
            serde_json::from_slice::<EncodingSettings>(&encoded).unwrap(),
            settings
        );
    }
    for mbps in [0, 501, u32::MAX] {
        settings.official_bitrate_mbps = Some(mbps);
        assert!(settings.validate().is_err());
    }
}

#[test]
fn official_fps_is_optional_and_independent_of_bitrate() {
    let mut settings: EncodingSettings = serde_json::from_str(
        r#"{"mode":"Automatic","codec":"Automatic","official_bitrate_mbps":50}"#,
    )
    .unwrap();
    assert_eq!(settings.official_fps, None);
    for rate in FrameRateOverride::ALL {
        settings.official_fps = Some(rate);
        settings.validate().unwrap();
        let saved = serde_json::to_vec(&settings).unwrap();
        let loaded: EncodingSettings = serde_json::from_slice(&saved).unwrap();
        assert_eq!(loaded.official_fps, Some(rate));
        assert_eq!(loaded.official_bitrate_mbps, Some(50));
    }
    for invalid in [0, 59, 145, u32::MAX] {
        settings.official_fps = Some(FrameRateOverride::Fixed(invalid));
        assert!(settings.validate().is_err());
    }
}
