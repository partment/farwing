use super::{
    capture::{Device, Image},
    encoder::Encoder,
    videotoolbox::{Output, Session},
};
use crate::media::{
    decode_api::{DecoderMode, VideoDecoderConfig},
    encoding::{Backend, Codec, Color, Format, QualityTarget, Rate},
};
use std::sync::{Arc, atomic::AtomicBool};

// Use real two-plane buffers without starting a capture or reading the desktop.
fn nv12_patch(luma: u8, uv: [u8; 2]) -> Image {
    use std::{ffi::c_void, ptr};
    unsafe extern "C" {
        fn CVPixelBufferCreate(
            alloc: *const c_void,
            width: usize,
            height: usize,
            format: u32,
            attrs: *const c_void,
            out: *mut *mut c_void,
        ) -> i32;
        fn CVPixelBufferLockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(buffer: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddressOfPlane(buffer: *mut c_void, plane: usize) -> *mut u8;
        fn CVPixelBufferGetBytesPerRowOfPlane(buffer: *mut c_void, plane: usize) -> usize;
    }
    let (w, h) = (320, 192);
    let mut raw = ptr::null_mut();
    // SAFETY: PixelBuffer owns the create retain. Write only the active
    // columns of the Y and interleaved CbCr planes while exclusively locked.
    let buffer = unsafe {
        assert_eq!(
            CVPixelBufferCreate(
                ptr::null(),
                w,
                h,
                u32::from_be_bytes(*b"420v"),
                ptr::null(),
                &mut raw
            ),
            0
        );
        let pixel = super::stream::PixelBuffer::owned(raw).unwrap();
        assert!(pixel.nv12());
        assert_eq!(CVPixelBufferLockBaseAddress(raw, 0), 0);
        for plane in 0..2 {
            let base = CVPixelBufferGetBaseAddressOfPlane(raw, plane);
            let stride = CVPixelBufferGetBytesPerRowOfPlane(raw, plane);
            assert!(!base.is_null() && stride >= w);
            for y in 0..(h >> plane) {
                let row = std::slice::from_raw_parts_mut(base.add(y * stride), w);
                if plane == 0 {
                    row.fill(luma);
                } else {
                    for pair in row.chunks_exact_mut(2) {
                        pair.copy_from_slice(&uv);
                    }
                }
            }
        }
        assert_eq!(CVPixelBufferUnlockBaseAddress(raw, 0), 0);
        pixel
    };
    Image::Surface {
        buffer: Arc::new(buffer),
        width: w as u32,
        height: h as u32,
    }
}

#[test]
fn video_range_black_ignores_chroma_and_rejects_packed_reads() {
    let image = nv12_patch(16, [128, 128]);
    assert!(image.nv12());
    assert!(image.pixels().is_err());
    let Image::Surface { buffer, .. } = image else {
        unreachable!()
    };
    assert!(!buffer.has_content());
    let Image::Surface { buffer, .. } = nv12_patch(63, [102, 240]) else {
        unreachable!()
    };
    assert!(buffer.has_content());
    assert!(Encoder::hardware_images(Backend::VideoToolbox));
    assert!(!Encoder::hardware_images(Backend::Software));
}

#[test]
#[ignore = "requires Apple hardware video codecs"]
fn nv12_motion_resumes_after_idle_and_decodes_after_forced_refresh() {
    let images = [nv12_patch(63, [102, 240]), nv12_patch(180, [128, 128])];
    for codec in [Codec::H264, Codec::H265] {
        let mut rate = Rate {
            target: 2_000_000,
            peak: 2_000_000,
            fps: 30,
            quality: 1,
            quality_target: QualityTarget {
                bitrate: 2_000_000,
                fps: 60,
            },
        };
        let mut encoder = Encoder::hardware_format_from_frame(
            Backend::VideoToolbox,
            &Device,
            (320, 192),
            Format {
                codec,
                ..Format::AVC
            },
            rate,
            Color::Sdr,
            &images[0],
        )
        .unwrap();
        let mut decoder = Session::open(&VideoDecoderConfig {
            codec: codec.media(),
            width: 320,
            height: 192,
            mode: DecoderMode::Hardware,
            gpu_device: None,
            extra_data: Default::default(),
        })
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut expected = std::collections::VecDeque::new();
        for tick in (0..120i64).step_by(2).chain(120..180) {
            let index = usize::from(tick >= 120 && tick % 2 != 0);
            let pts = if tick < 120 {
                tick * 10_000_000 / 60
            } else {
                20_000_000 + (tick - 120) * 10_000_000 / 144
            };
            let refresh = matches!(tick, 0 | 151);
            if tick == 120 {
                rate.fps = 144;
            }
            if tick == 130 {
                rate.target = 1_500_000;
                rate.peak = rate.target;
            }
            assert!(!encoder.configure_rate(rate).unwrap());
            expected.push_back((pts, index, refresh));
            if refresh {
                let packet = encoder.encode(&images[index], pts, true).unwrap().remove(0);
                tx.send(Some(packet)).unwrap();
            } else {
                let Encoder::Hardware(hw) = &mut encoder else {
                    unreachable!()
                };
                assert!(hw.asynchronous());
                let reply = tx.clone();
                hw.submit_delta(&images[index], pts, move |packet| {
                    let _ = reply.send(packet);
                })
                .unwrap();
            }
            while expected.len() >= 2 || tick == 179 && !expected.is_empty() {
                let (pts, index, refresh) = expected.pop_front().unwrap();
                let packet = rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap()
                    .unwrap();
                assert_eq!(packet.timestamp_100ns, pts);
                if refresh {
                    assert!(packet.keyframe);
                    decoder.reset();
                }
                let Output::Cpu(frame) = decoder
                    .decode(&packet.data, &AtomicBool::new(false))
                    .unwrap();
                let n = 320 * 192;
                let yuv = [frame.data[n / 2], frame.data[n], frame.data[n + 1]];
                let target = [[63u8, 102, 240], [180, 128, 128]][index];
                assert!(
                    yuv.iter().zip(target).all(|(v, t)| v.abs_diff(t) < 6),
                    "{codec:?} at {pts} decoded {yuv:?}"
                );
            }
        }
        assert!(expected.is_empty());
    }
}

fn roundtrip(codec: Codec) {
    let (width, height) = (320u32, 192u32);
    let rate = Rate {
        target: 2_000_000,
        peak: 2_000_000,
        fps: 30,
        quality: 1,
        quality_target: QualityTarget {
            bitrate: 2_000_000,
            fps: 30,
        },
    };
    let format = Format {
        codec,
        ..Format::AVC
    };
    let mut encoder = Encoder::hardware_format(
        Backend::VideoToolbox,
        &Device,
        (width, height),
        format,
        rate,
        Color::Sdr,
    )
    .unwrap();
    let mut decoder = Session::open(&VideoDecoderConfig {
        codec: codec.media(),
        width,
        height,
        mode: DecoderMode::Hardware,
        gpu_device: None,
        extra_data: Default::default(),
    })
    .unwrap();
    for (index, level) in [0u8, 225, 90].into_iter().enumerate() {
        let image = Image::Cpu {
            width,
            height,
            pixels: Arc::new([level, level, level, 255].repeat((width * height) as usize)),
        };
        let image = if index <= 1 {
            let surface = encoder.synthetic_surface(&image.pixels().unwrap());
            let Image::Surface { buffer, .. } = &surface else {
                panic!("expected a native frame")
            };
            assert_eq!(buffer.has_content(), index == 1);
            surface
        } else {
            image
        };
        if index == 2 {
            decoder.reset();
        }
        let encoded = encoder
            .encode(&image, index as i64 * 333333, index != 1)
            .unwrap();
        assert_eq!(encoded.len(), 1);
        if index != 1 {
            assert!(encoded[0].keyframe);
        }
        let Output::Cpu(frame) = decoder
            .decode(&encoded[0].data, &AtomicBool::new(false))
            .unwrap();
        assert_eq!((frame.width, frame.height), (width, height));
        assert_eq!(frame.data.len(), (width * height * 3 / 2) as usize);
        let expected = 16 + u32::from(level) * 219 / 255;
        assert!(u32::from(frame.data[0]).abs_diff(expected) < 12);
    }
    // Keep one red patch fixed while other pixels move and an IDR crosses
    // the stream. Its decoded limited-range BT.709 values must stay steady.
    let mut colors = Vec::new();
    for i in 0..18 {
        let mut pixels = [0u8, 0, 255, 255].repeat((width * height) as usize);
        pixels[(i + 4) * 128..(i + 5) * 128].fill(255);
        let image = encoder.synthetic_surface(&pixels);
        let packet = encoder
            .encode(&image, (i as i64 + 3) * 333333, i == 9)
            .unwrap()
            .remove(0);
        assert_eq!(
            (
                packet.color.matrix,
                packet.color.transfer,
                packet.color.range
            ),
            (1, 13, 1)
        );
        let Output::Cpu(decoded) = decoder
            .decode(&packet.data, &AtomicBool::new(false))
            .unwrap();
        let n = (width * height) as usize;
        let yuv = [
            decoded.data[n / 2],
            decoded.data[n + n / 4],
            decoded.data[n + n / 4 + 1],
        ];
        colors.push(yuv);
    }
    eprintln!(
        "{codec:?} red patch {:?}..{:?}",
        colors.iter().min(),
        colors.iter().max()
    );
    assert!(colors.iter().all(|pixel| {
        pixel
            .iter()
            .zip([63u8, 102, 240])
            .all(|(v, target)| v.abs_diff(target) < 6)
    }));
}
#[test]
#[ignore = "requires an Apple hardware video encoder"]
fn h264_hardware_roundtrip() {
    roundtrip(Codec::H264)
}
#[test]
#[ignore = "requires an Apple hardware video encoder"]
fn hevc_hardware_roundtrip() {
    roundtrip(Codec::H265)
}
#[test]
fn invalid_annex_b_cannot_produce_a_frame() {
    let config = VideoDecoderConfig {
        codec: Codec::H264.media(),
        width: 640,
        height: 480,
        mode: DecoderMode::Hardware,
        gpu_device: None,
        extra_data: Default::default(),
    };
    if let Ok(mut session) = Session::open(&config) {
        assert!(
            session
                .decode(&[0, 0, 1, 0x65, 0], &AtomicBool::new(false))
                .is_err()
        );
    }
}

#[test]
fn probe_does_not_start_screen_recording() {
    let screen = super::capture::screens().unwrap().into_iter().next();
    let Some(screen) = screen else { return };
    let mut desktop = super::capture::Desktop::open_selected(&screen).unwrap();
    let codecs = super::encoder::probe(&mut desktop, || true).unwrap();
    assert!(codecs.iter().any(|c| c.format == Format::AVC));
    assert!(!desktop.available);
    assert!(super::encoder::probe(&mut desktop, || false).is_err());
}

#[test]
#[ignore = "requires an Apple hardware video encoder"]
fn motion_does_not_force_a_keyframe_on_each_rate_check() {
    let size = (1920u32, 1080u32);
    let mut pixels = vec![0u8; (size.0 * size.1 * 4) as usize];
    for (index, p) in pixels.chunks_exact_mut(4).enumerate() {
        let (x, y) = (index % 1920, index / 1920);
        p.copy_from_slice(&[(x ^ y) as u8, (x / 3 + y) as u8, (x * y / 125) as u8, 255]);
    }
    let mut results = Vec::new();
    for codec in [Codec::H264, Codec::H265] {
        let mut rate = Rate {
            target: 20_000_000,
            peak: 20_000_000,
            fps: 60,
            quality: 1,
            quality_target: QualityTarget {
                bitrate: 20_000_000,
                fps: 60,
            },
        };
        let mut encoder = Encoder::hardware_format(
            Backend::VideoToolbox,
            &Device,
            size,
            Format {
                codec,
                ..Format::AVC
            },
            rate,
            Color::Sdr,
        )
        .unwrap();
        let mut moving = pixels.clone();
        let (mut forced, mut keys, mut bytes) = (0, 0, 0);
        let mut elapsed = std::time::Duration::ZERO;
        for i in 0..90 {
            moving.rotate_left(1920 * 4 * 3);
            let frame = encoder.synthetic_surface(&moving);
            if i == 0 {
                let cached = frame.clone();
                assert_eq!(cached.pixels().unwrap().as_ref(), moving.as_slice());
            }
            if i == 45 {
                rate.target = 15_000_000;
                rate.peak = rate.target;
            }
            let start = std::time::Instant::now();
            let force = encoder.configure_rate(rate).unwrap() || i == 0;
            let encoded = encoder.encode(&frame, i * 10_000_000 / 60, force).unwrap();
            elapsed += start.elapsed();
            assert_eq!(encoded.len(), 1);
            forced += u32::from(force);
            keys += u32::from(encoded[0].keyframe);
            bytes += encoded[0].data.len();
        }
        eprintln!(
            "motion sample {codec:?} forced={forced} keys={keys} bytes={bytes} mean_ms={:.2}",
            elapsed.as_secs_f64() * 1000.0 / 90.0
        );
        results.push((forced, keys));
    }
    for (forced, keys) in results {
        assert_eq!(forced, 1);
        assert!(keys < 10);
    }
}

#[test]
#[ignore = "requires an Apple hardware video encoder"]
fn retina_capture_can_send_4k_at_original_quality() {
    // Query only display geometry. Feed synthetic pixels through both actual
    // hardware codecs and verify the dimensions encoded in the bitstream.
    let screen = super::capture::screens()
        .unwrap()
        .into_iter()
        .find(|s| s.primary)
        .unwrap();
    let layout = super::display::compositor_layout().unwrap();
    let logical = layout.output(&screen.device_name).unwrap();
    eprintln!(
        "Mac primary {}x{} points, {}x{} pixels",
        logical.width, logical.height, screen.width, screen.height
    );
    let (w, h) = (3840u32, 2160u32);
    let mut bgra = vec![0xff; (w * h * 4) as usize];
    for (index, p) in bgra.chunks_exact_mut(4).enumerate() {
        let (x, y) = (index % w as usize, index / w as usize);
        p.copy_from_slice(&[
            (x ^ (y * 3)) as u8,
            ((x + y * 2) / 7) as u8,
            ((x / 4) ^ (y / 6)) as u8,
            255,
        ]);
    }
    let rate = Rate {
        target: 100_000_000,
        peak: 100_000_000,
        fps: 60,
        quality: 6,
        quality_target: QualityTarget {
            bitrate: 100_000_000,
            fps: 60,
        },
    };
    for codec in [Codec::H264, Codec::H265] {
        let mut encoder = Encoder::hardware_format(
            Backend::VideoToolbox,
            &Device,
            (w, h),
            Format {
                codec,
                ..Format::AVC
            },
            rate,
            Color::Sdr,
        )
        .unwrap();
        let mut elapsed = std::time::Duration::ZERO;
        let mut keys = 0;
        for i in 0..48 {
            bgra.rotate_left(5 * 4);
            let image = encoder.synthetic_surface(&bgra);
            let start = std::time::Instant::now();
            let key = encoder.configure_rate(rate).unwrap() || i == 0;
            let frames = encoder
                .encode(&image, i as i64 * 10_000_000 / 60, key)
                .unwrap();
            elapsed += start.elapsed();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].timestamp_100ns, i as i64 * 10_000_000 / 60);
            keys += usize::from(frames[0].keyframe);
            if i == 0 {
                let format =
                    crate::media::video_format::parse_stream_format(codec.media(), &frames[0].data)
                        .unwrap();
                assert_eq!((format.visible_width, format.visible_height), (w, h));
                if codec == Codec::H264 {
                    use openuuyc_codec::syntax::h264::{nal::parse_nal_unit, sps::Sps};
                    let sps = &frames[0].data[4..];
                    let end = sps.windows(4).position(|b| b == [0, 0, 0, 1]).unwrap();
                    let unit = parse_nal_unit(&sps[..end]).unwrap();
                    let sps = Sps::parse(&unit.rbsp).unwrap();
                    let restriction = sps.vui.and_then(|v| v.bitstream_restriction);
                    if let Some(limit) = restriction {
                        assert_eq!(limit.max_num_reorder_frames, 0);
                    }
                }
            }
        }
        assert_eq!(keys, 1);
        eprintln!(
            "4K {codec:?} verified {w}x{h}, mean encode {:.2} ms",
            elapsed.as_secs_f64() * 1000.0 / 48.0
        );
        // Match the live sender: two shared slots for callbacks and ready
        // packets, without accumulating a backlog behind a slow recipient.
        use std::time::{Duration, Instant};
        let mut images = Vec::new();
        for _ in 0..4 {
            bgra.rotate_left(5 * 4);
            images.push(encoder.synthetic_surface(&bgra));
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let begin = Instant::now();
        let mut elapsed = Duration::ZERO;
        let mut received = 0;
        let mut receive = |expected: i64| {
            let (packet, duration): (Option<super::encoder::Encoded>, Duration) =
                rt.block_on(async {
                    tokio::time::timeout(Duration::from_secs(2), rx.recv())
                        .await
                        .unwrap()
                        .unwrap()
                });
            let output = packet.unwrap();
            assert_eq!(output.timestamp_100ns, expected * 10_000_000 / 60);
            assert!(!output.data.is_empty());
            elapsed += duration;
        };
        for i in 48..108 {
            if tx.capacity() == 0 {
                assert!(tx.clone().try_reserve_owned().is_err());
                receive(48 + received);
                received += 1;
            }
            let slot = tx.clone().try_reserve_owned().unwrap();
            let Encoder::Hardware(hw) = &mut encoder else {
                unreachable!()
            };
            let submitted = Instant::now();
            hw.submit_delta(
                &images[i as usize % images.len()],
                i * 10_000_000 / 60,
                move |packet| {
                    slot.send((packet, submitted.elapsed()));
                },
            )
            .unwrap();
        }
        // A forced frame must drain all earlier deltas before it is delivered.
        let forced = encoder
            .encode(&images[0], 108 * 10_000_000 / 60, true)
            .unwrap();
        assert!(forced[0].keyframe);
        assert_eq!(tx.capacity(), 0);
        for i in received..60 {
            receive(48 + i);
        }
        eprintln!(
            "4K {codec:?} bounded completed=60 wall={:.2}ms/frame mean_callback={:.2}ms",
            begin.elapsed().as_secs_f64() * 1000.0 / 61.0,
            elapsed.as_secs_f64() * 1000.0 / 60.0
        );
        // Disconnect while two inputs are outstanding. Both permits must
        // return, even if VideoToolbox retires a block without a sample.
        let Encoder::Hardware(hw) = &mut encoder else {
            unreachable!()
        };
        for i in 109..111 {
            let slot = tx.clone().try_reserve_owned().unwrap();
            hw.submit_delta(&images[0], i * 10_000_000 / 60, move |_| {
                drop(slot);
            })
            .unwrap();
        }
        drop(encoder);
        drop(tx);
        rt.block_on(async {
            assert!(
                tokio::time::timeout(Duration::from_secs(2), rx.recv())
                    .await
                    .unwrap()
                    .is_none()
            );
        });
        // Some Apple AVC sessions prepare successfully at 4K/144 but
        // reject the first actual frame. Check output, not just creation.
        let high_rate = Rate { fps: 144, ..rate };
        let mut high = Encoder::hardware_format(
            Backend::VideoToolbox,
            &Device,
            (w, h),
            Format {
                codec,
                ..Format::AVC
            },
            high_rate,
            Color::Sdr,
        )
        .unwrap();
        for i in 0..3 {
            let packet = high
                .encode(&images[i], i as i64 * 10_000_000 / 144, i == 0)
                .unwrap();
            assert_eq!(packet.len(), 1);
            assert!(!packet[0].data.is_empty());
        }
        drop(high);
    }
}
