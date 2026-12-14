use super::*;
use crate::media::decoder_pool::DecoderPool;
use crate::media::video_format::parse_stream_format;

#[test]
#[ignore = "需要支援 4K 4:4:4 的 Apple 硬體解碼器"]
fn mac_hardware_444_switches_without_chroma_loss() -> Result<()> {
    use crate::media::{CodecPreference, ConnectionMediaOptions, LocalDisplayInfo};
    use crate::protocol::capability::DualCapability;
    let profile = ConnectionMediaOptions {
        codec: CodecPreference::PreferAv1,
        ..Default::default()
    }
    .resolve(LocalDisplayInfo::FALLBACK)?;
    let local = detect_native_decoder_support(profile, tokio_util::sync::CancellationToken::new())?;
    #[cfg(target_arch = "aarch64")]
    assert!(
        !local
            .video_codec_capability
            .iter()
            .any(|cap| cap.video_codec == 5)
    );
    let mut remote = local.clone();
    remote
        .video_codec_capability
        .retain(|cap| cap.codec_impl != 37);
    let common = DualCapability::negotiate(&local, remote);
    for codec in [1, 2] {
        let row = common.exact(codec, 3, false).unwrap();
        assert_eq!((row.result, row.max_width, row.max_height), (0, 3840, 2160));
    }
    assert_eq!(common.select(3, false, 4).video_codec, 2);
    assert_ne!(common.select(3, true, 4).result, 0);
    let preference = crate::media::selection::DecoderPreference::default();
    let decoder =
        NativeVideoDecoder::open(VideoCodec::H264, 3840, 2160, 60, preference, Bytes::new())?;
    let mut pool = DecoderPool::new(
        decoder,
        VideoCodec::H264,
        3840,
        2160,
        60,
        preference,
        Bytes::new(),
    );
    for (codec, sample) in [
        (
            VideoCodec::H264,
            include_bytes!("fixtures/matrix/h264_3840x2160.annexb").as_slice(),
        ),
        (
            VideoCodec::H264,
            diagnostics::sample_444(VideoCodec::H264, (3840, 2160)).unwrap(),
        ),
        (
            VideoCodec::H265,
            diagnostics::sample_444(VideoCodec::H265, (3840, 2160)).unwrap(),
        ),
        (
            VideoCodec::H265,
            include_bytes!("fixtures/matrix/hevc_3840x2160.annexb").as_slice(),
        ),
    ] {
        let format = parse_stream_format(codec, sample).unwrap();
        let full = format.chroma_format_idc == 3;
        let transition = pool.prepare(codec, Some(format), true, Bytes::new());
        assert!(transition.replaced && transition.result.is_none());
        assert!(!pool.is_software());
        let decoder = pool.decoder().unwrap();
        decoder.decoder.push_packet(sample, 42)?;
        let mut batch = decoder.poll();
        let frame = batch.frames.pop().expect("硬體解碼影格");
        assert_eq!((frame.width, frame.height, frame.pts), (3840, 2160, 42));
        let RenderSurface::CpuBiPlanar {
            data, full_chroma, ..
        } = frame.surface.prepare(3840, 2160, RenderColor::default())?
        else {
            panic!("未傳回雙平面影格");
        };
        assert_eq!(full_chroma, full);
        assert_eq!(
            data.len(),
            if full {
                3840 * 2160 * 3
            } else {
                3840 * 2160 * 3 / 2
            }
        );
        let chroma = if full_chroma { "4:4:4" } else { "4:2:0" };
        eprintln!("{codec:?} 4K {chroma} · {} bytes", data.len());
    }
    Ok(())
}

#[test]
fn mac_h264_444_decodes_all_three_full_resolution_planes() -> Result<()> {
    use crate::media::selection::{DecoderPreference, ProcessingMode};

    let stream = Bytes::from_static(include_bytes!("fixtures/matrix/h264_444_3840x2160.annexb"));
    let mut parameters = Vec::new();
    for unit in crate::media::video_format::annex_b_units(&stream) {
        if matches!(unit[0] & 31, 7 | 8) {
            parameters.extend_from_slice(&[0, 0, 0, 1]);
            parameters.extend_from_slice(unit);
        }
    }
    let parameters = Bytes::from(parameters);
    let mut decoder = NativeVideoDecoder::open(
        VideoCodec::H264,
        3840,
        2160,
        60,
        DecoderPreference {
            mode: ProcessingMode::Software,
            gpu: None,
        },
        parameters,
    )?;
    assert!(decoder.is_software());
    decoder.decoder.push_packet(&stream, 7)?;
    let mut result = decoder.poll();
    assert!(result.output_issues.is_empty());
    let frame = result.frames.pop().expect("4:4:4 測試影格");
    assert_eq!((frame.width, frame.height, frame.pts), (3840, 2160, 7));
    let DecodedSurface::CpuI444(data) = frame.surface else {
        panic!("4:4:4 遭降採樣");
    };
    assert_eq!(data.len(), 3840 * 2160 * 3);

    // 相鄰像素有相反色度，任何 4:2:0 中間轉換都會讓兩者混色。
    let patch = DecodedSurface::CpuI444(Bytes::from_static(&[
        128, 128, 128, 128, 64, 192, 192, 64, 128, 128, 128, 128,
    ]));
    let RenderSurface::CpuRgba8(pixels) = patch.prepare(2, 2, RenderColor::default())? else {
        panic!("未保留完整色度");
    };
    assert!(pixels[0].0[2] < 32 && pixels[1].0[2] > 224);
    assert_eq!(pixels[0].0, pixels[3].0);
    assert_eq!(pixels[1].0, pixels[2].0);
    Ok(())
}
