use super::*;
use crate::media::decoder_pool::DecoderPool;
use crate::media::video_format::parse_stream_format;
use crate::platform::decoder::CpuFormat;

#[test]
fn mac_av1_rejects_invalid_packets_and_unavailable_formats() {
    use crate::platform::decoder::probe_hardware;
    for (depth, chroma) in [(8, 3), (10, 3), (12, 1), (8, 2)] {
        assert!(!probe_hardware(VideoCodec::Av1, 1920, 1080, depth, chroma));
    }
    assert!(!probe_hardware(VideoCodec::Av1, 0, 1080, 8, 1));
    for bytes in [
        vec![0x0a, 0x82],
        vec![0x0a, 1, 0],
        vec![0x32, 1, 4, 0x32, 1, 2],
    ] {
        let config = decoder_config(
            VideoCodec::Av1,
            1920,
            1080,
            DecoderMode::Hardware,
            None,
            bytes.into(),
        );
        assert!(matches!(
            PlatformDecoder::open(&config),
            Err(DecodeError::InvalidInput)
        ));
    }
    let data = diagnostics::sample(VideoCodec::Av1, 3, 8, (1920, 1080)).unwrap();
    let config = decoder_config(
        VideoCodec::Av1,
        1920,
        1080,
        DecoderMode::Hardware,
        None,
        Bytes::from_static(data),
    );
    assert!(matches!(
        PlatformDecoder::open(&config),
        Err(DecodeError::Unsupported)
    ));
}

#[test]
#[ignore = "需要支援 AV1 的 Mac"]
fn mac_av1_hardware_negotiation_and_rtp_decode() -> Result<()> {
    use crate::media::{CodecPreference, ConnectionMediaOptions, LocalDisplayInfo, av1};
    use crate::protocol::capability::DualCapability;
    let profile = ConnectionMediaOptions {
        codec: CodecPreference::PreferAv1,
        ..Default::default()
    }
    .resolve(LocalDisplayInfo::FALLBACK)?;
    let local = detect_native_decoder_support(profile, tokio_util::sync::CancellationToken::new())?;
    let mut remote = local.clone();
    remote
        .video_codec_capability
        .retain(|row| row.codec_impl != 37);
    let common = DualCapability::negotiate(&local, remote.clone());
    for ten_bit in [false, true] {
        let row = common.select(1, ten_bit, 4);
        assert_eq!(
            (row.result, row.video_codec, row.max_width, row.max_height),
            (0, 5, 3840, 2160)
        );
    }
    remote
        .video_codec_capability
        .retain(|row| row.video_codec != 5);
    assert_eq!(
        DualCapability::negotiate(&local, remote)
            .select(1, false, 4)
            .video_codec,
        2
    );

    let codec = VideoCodec::Av1;
    let pref = crate::media::selection::DecoderPreference::default();
    let decoder = NativeVideoDecoder::open(VideoCodec::H265, 1920, 1080, 60, pref, Bytes::new())?;
    let mut pool = DecoderPool::new(
        decoder,
        VideoCodec::H265,
        1920,
        1080,
        60,
        pref,
        Bytes::new(),
    );
    for (w, h) in QUALITY_DIMENSIONS {
        let size = (w as u32, h as u32);
        for depth in [8, 10] {
            let stream = diagnostics::sample(codec, 1, depth, size).unwrap();
            let mut records = Vec::new();
            for part in av1::payloads(71, stream, true)? {
                records.extend_from_slice(&(part.len() as u32).to_le_bytes());
                records.extend_from_slice(&part);
            }
            let payload = av1::assemble(&records)?;
            let format = parse_stream_format(codec, &payload).unwrap();
            let params = av1::parameters(&payload).unwrap();
            let transition = pool.prepare(codec, Some(format), true, params);
            assert!(transition.replaced && transition.result.is_none());
            assert!(!pool.is_software());
            let decoder = pool.decoder().unwrap();
            decoder.decoder.push_packet(&payload, 42)?;
            let frame = decoder.poll().frames.pop().expect("AV1 硬體解碼影格");
            assert_eq!((frame.width, frame.height, frame.pts), (size.0, size.1, 42));
            let RenderSurface::VideoToolbox { frame, .. } =
                frame
                    .surface
                    .prepare(size.0, size.1, RenderColor::default())?
            else {
                panic!("AV1 輸出格式錯誤")
            };
            let format = frame.format;
            let data = frame.packed()?.data;
            assert_eq!(
                format,
                if depth == 8 {
                    CpuFormat::Nv12
                } else {
                    CpuFormat::P010
                }
            );
            let pixel = |i: usize| {
                if depth == 8 {
                    data[i]
                } else {
                    (u16::from_le_bytes([data[i * 2], data[i * 2 + 1]]) >> 8) as u8
                }
            };
            let y = pixel((h / 2 * w + w / 2) as usize);
            assert!(
                y.abs_diff(if depth == 8 { 181 } else { 117 }) <= 8,
                "亮度 {y}"
            );
            for index in [w * h, w * h + 1] {
                assert!(pixel(index as usize).abs_diff(128) <= 8);
            }
            eprintln!("AV1 {w}×{h} {depth}-bit {format:?} · {} bytes", data.len());
        }
    }
    let hevc = diagnostics::sample(VideoCodec::H265, 1, 8, (1920, 1080)).unwrap();
    let transition = pool.prepare(
        VideoCodec::H265,
        parse_stream_format(VideoCodec::H265, hevc),
        true,
        Bytes::new(),
    );
    assert!(transition.replaced && transition.result.is_none());
    let decoder = pool.decoder().unwrap();
    decoder.decoder.push_packet(hevc, 43)?;
    assert_eq!(decoder.poll().frames.pop().unwrap().pts, 43);
    Ok(())
}

#[test]
#[ignore = "需要支援 AV1 的 Mac"]
fn mac_av1_recovers_and_removes_encoder_padding() -> Result<()> {
    use openuuyc_codec::syntax::av1::visible;
    let sample = diagnostics::sample(VideoCodec::Av1, 1, 10, (1920, 1080)).unwrap();
    let config = decoder_config(
        VideoCodec::Av1,
        1920,
        1080,
        DecoderMode::Hardware,
        None,
        Bytes::new(),
    );
    let mut decoder = PlatformDecoder::open(&config)?;
    assert!(matches!(
        decoder.push_packet(&[0x32, 1, 0], 0),
        Err(DecodeError::NeedKeyframe)
    ));
    let cropped = visible::declare(sample.to_vec(), (1904, 1072));
    decoder.push_packet(&cropped, 1)?;
    let Some(crate::platform::decoder::PlatformDecodedFrame::VideoToolbox { pts, frame }) =
        decoder.poll_owned_frame()?
    else {
        panic!()
    };
    assert_eq!((frame.width, frame.height), (1904, 1072));
    assert_eq!(pts, 1);
    assert_eq!(frame.packed()?.data.len(), 1904 * 1072 * 3);
    decoder.reset_for_keyframe()?;
    decoder.push_packet(sample, 2)?;
    let Some(crate::platform::decoder::PlatformDecodedFrame::VideoToolbox { pts, frame }) =
        decoder.poll_owned_frame()?
    else {
        panic!()
    };
    assert_eq!((frame.width, frame.height, pts), (1920, 1080, 2));

    // 解碼器重設後，序列資訊仍可供未重送標頭的關鍵影格使用。
    decoder.reset_for_keyframe()?;
    let picture: Vec<_> = crate::media::av1::units(sample)?
        .map(|unit| unit.unwrap())
        .filter(|unit| !matches!(unit.kind, 1 | 2))
        .flat_map(|unit| unit.bytes.iter().copied())
        .collect();
    decoder.push_packet(&picture, 3)?;
    let Some(crate::platform::decoder::PlatformDecodedFrame::VideoToolbox { pts, frame }) =
        decoder.poll_owned_frame()?
    else {
        panic!("缺少重設後的 AV1 影格")
    };
    assert_eq!((frame.width, frame.height, pts), (1920, 1080, 3));
    Ok(())
}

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
    assert!(
        !local
            .video_codec_capability
            .iter()
            .any(|cap| { cap.video_codec == 5 && cap.chroma_sampling == 3 })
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
            diagnostics::sample(VideoCodec::H264, 3, 8, (3840, 2160)).unwrap(),
        ),
        (
            VideoCodec::H265,
            diagnostics::sample(VideoCodec::H265, 3, 8, (3840, 2160)).unwrap(),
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
        let RenderSurface::VideoToolbox { frame, .. } =
            frame.surface.prepare(3840, 2160, RenderColor::default())?
        else {
            panic!("未傳回雙平面影格");
        };
        let format = frame.format;
        let data = frame.packed()?.data;
        let full_chroma = format == CpuFormat::Nv24;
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
