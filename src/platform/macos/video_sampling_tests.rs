//! 只畫合成圖到離屏紋理，不讀取桌面，也不需要啟動 App。
use super::{LINEAR, VideoLayer, VideoPlacement};
use crate::media::video_color::RenderColor;
use crate::platform::decoder::CpuFormat;
use std::time::Instant;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

struct Metal {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

impl Metal {
    fn new() -> Self {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::METAL,
            ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
        });
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
            ..Default::default()
        }))
        .unwrap();
        Self { device, queue }
    }

    fn target(&self, width: u32, height: u32) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    fn draw(
        &self,
        video: &VideoLayer,
        target: &wgpu::Texture,
        rotation: u16,
    ) -> wgpu::CommandEncoder {
        let view = target.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let mut pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations::default(),
                })],
                ..Default::default()
            })
            .forget_lifetime();
        video.draw(
            &self.queue,
            &mut pass,
            (target.width(), target.height()),
            VideoPlacement {
                x: 0.0,
                y: 0.0,
                width: target.width() as f32,
                height: target.height() as f32,
                rotation,
            },
            RenderColor {
                full_range: true,
                ..Default::default()
            }
            .transform(match &video.frame.as_ref().unwrap().planes {
                super::Planes::BiPlanar { luma, .. }
                    if luma.format() == wgpu::TextureFormat::R16Unorm =>
                {
                    10
                }
                _ => 8,
            }),
        );
        drop(pass);
        encoder
    }

    fn pixels(&self, video: &VideoLayer, w: u32, h: u32, rotation: u16) -> Vec<[u8; 4]> {
        let target = self.target(w, h);
        let stride = (4 * w).next_multiple_of(256);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(stride * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.draw(video, &target, rotation);
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(h),
                },
            },
            target.size(),
        );
        self.queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        let data = slice.get_mapped_range().unwrap();
        data.chunks_exact(stride as usize)
            .flat_map(|row| bytemuck::cast_slice::<u8, [u8; 4]>(&row[..4 * w as usize]))
            .copied()
            .collect()
    }
}

#[test]
fn mac_av1_metal_switches_nv12_and_p010_at_same_size() {
    let gpu = Metal::new();
    let mut video = VideoLayer::new(&gpu.device, FORMAT);
    let p010 = [0_u16, 64, 940, 1023, 512, 512].map(|n| n << 6);
    let nv12 = [40, 80, 100, 170, 128, 128];
    for format in [CpuFormat::Nv12, CpuFormat::P010, CpuFormat::Nv12] {
        let (data, expected): (&[u8], [u8; 4]) = if format == CpuFormat::P010 {
            (bytemuck::cast_slice(&p010), [0, 16, 234, 255])
        } else {
            (&nv12, [40, 80, 100, 170])
        };
        video
            .upload_biplanar(&gpu.device, &gpu.queue, 2, 2, data, format)
            .unwrap();
        for (pixel, expected) in gpu.pixels(&video, 2, 2, 0).iter().zip(expected) {
            assert!(
                pixel[..3].iter().all(|v| v.abs_diff(expected) <= 1),
                "{format:?} {pixel:?}"
            );
        }
    }
}
#[test]
#[ignore = "需要支援 AV1 與 4:4:4 的 Apple 硬體解碼器"]
fn mac_metal_matches_packed_frames_after_decoder_release() {
    use crate::media::{
        VideoCodec,
        decode_api::{DecoderMode, VideoDecoderConfig},
    };
    use crate::platform::macos::videotoolbox::Session;
    use std::sync::atomic::AtomicBool;

    let gpu = Metal::new();
    let mut video = VideoLayer::new(&gpu.device, FORMAT);
    for (codec, chroma, depth, size) in [
        (VideoCodec::H264, 1, 8, (1920, 1080)),
        (VideoCodec::Av1, 1, 10, (1920, 1080)),
        (VideoCodec::H265, 3, 8, (3840, 2160)),
        (VideoCodec::Av1, 1, 8, (1920, 1080)),
    ] {
        let stream =
            crate::media::decoder::diagnostics::sample(codec, chroma, depth, size).unwrap();
        let mut session = Session::open(&VideoDecoderConfig {
            codec,
            width: size.0,
            height: size.1,
            mode: DecoderMode::Hardware,
            gpu_device: None,
            extra_data: Default::default(),
        })
        .unwrap();
        let frame = session
            .decode_surface(stream, &AtomicBool::new(false))
            .unwrap();
        let cpu = frame.packed().unwrap();
        video
            .upload_surface(&gpu.device, &gpu.queue, &frame)
            .unwrap();
        drop(frame);
        drop(session);
        assert_eq!(
            video.frame.as_ref().unwrap().imported,
            crate::media::preferences::decoder_zero_copy()
        );
        let actual = gpu.pixels(&video, 320, 180, 0);
        video
            .upload_biplanar(
                &gpu.device,
                &gpu.queue,
                cpu.width,
                cpu.height,
                &cpu.data,
                cpu.format,
            )
            .unwrap();
        let expected = gpu.pixels(&video, 320, 180, 0);
        assert!(expected == actual, "{codec:?} {chroma} {depth}");
    }
}
#[test]
fn mac_fullscreen_video_covers_all_four_edges() {
    let gpu = Metal::new();
    let mut video = VideoLayer::new(&gpu.device, FORMAT);
    // 模擬 1440p NV12 遠端桌面在 4K 螢幕上全螢幕播放。
    let mut nv12 = vec![24; 2560 * 1440];
    nv12.resize(2560 * 2160, 128);
    video
        .upload_biplanar(&gpu.device, &gpu.queue, 2560, 1440, &nv12, CpuFormat::Nv12)
        .unwrap();
    let pixels = gpu.pixels(&video, 3840, 2160, 0);
    let center = pixels[1080 * 3840 + 1920];
    assert_eq!(center[3], 255);
    assert!(center[..3].iter().all(|c| c.abs_diff(24) <= 1));
    for row in pixels.chunks_exact(3840) {
        assert_eq!(row[0], center);
        assert_eq!(row[3839], center);
    }
    for row in [0, 2159] {
        let edge = &pixels[row * 3840..(row + 1) * 3840];
        assert!(edge.iter().all(|p| *p == center));
    }
}

#[test]
fn mac_video_sampling_preserves_pixels_and_text_edges() {
    let gpu = Metal::new();
    let mut video = VideoLayer::new(&gpu.device, FORMAT);
    let colors: [[u8; 4]; 6] = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [17, 19, 23, 255],
        [208, 214, 220, 255],
        [20, 80, 160, 255],
    ];
    video
        .upload_rgba(&gpu.device, &gpu.queue, 3, 2, bytemuck::cast_slice(&colors))
        .unwrap();
    for (rotation, order) in [
        (0, [0, 1, 2, 3, 4, 5]),
        (90, [3, 0, 4, 1, 5, 2]),
        (180, [5, 4, 3, 2, 1, 0]),
        (270, [2, 5, 1, 4, 0, 3]),
    ] {
        let (w, h) = if rotation % 180 == 0 { (3, 2) } else { (2, 3) };
        assert_eq!(gpu.pixels(&video, w, h, rotation), order.map(|i| colors[i]));
    }

    // 保持亮度和尺寸不變，在 NV12 和 NV24 間切換，色度紋理不能沿用舊尺寸。
    for full in [false, true, false] {
        let mut data = vec![128; 4];
        if full {
            data.extend_from_slice(&[64, 128, 192, 128, 192, 128, 64, 128]);
        } else {
            data.extend_from_slice(&[128, 128]);
        }
        video
            .upload_biplanar(
                &gpu.device,
                &gpu.queue,
                2,
                2,
                &data,
                if full {
                    CpuFormat::Nv24
                } else {
                    CpuFormat::Nv12
                },
            )
            .unwrap();
        let pixels = gpu.pixels(&video, 2, 2, 0);
        if full {
            assert!(pixels[0][2] < 32 && pixels[1][2] > 224);
            assert_eq!(pixels[0], pixels[3]);
            assert_eq!(pixels[1], pixels[2]);
        } else {
            assert!(pixels.iter().all(|p| p[2].abs_diff(128) <= 1));
        }
    }
    // 單像素寬的 E 字和垂直筆畫。模擬 1440p 到 4K 的 1.5 倍放大。
    let mut nv12 = vec![220u8; 64 * 32];
    for y in 4..28 {
        for x in 4..60 {
            let (col, row) = (x % 8, y % 8);
            if col == 0 || col == 6 || (col < 5 && matches!(row, 0 | 3 | 6)) {
                nv12[y * 64 + x] = 36;
            }
        }
    }
    nv12.resize(64 * 48, 128);
    let mut linear = VideoLayer::with_sampling(&gpu.device, FORMAT, LINEAR);
    for v in [&mut video, &mut linear] {
        v.upload_biplanar(&gpu.device, &gpu.queue, 64, 32, &nv12, CpuFormat::Nv12)
            .unwrap();
    }
    for (pixel, &y) in gpu.pixels(&video, 64, 32, 0).iter().zip(&nv12) {
        assert!(pixel[..3].iter().all(|c| c.abs_diff(y) <= 1));
    }
    let contrast = |v| {
        let pixels = gpu.pixels(v, 96, 48, 0);
        assert!(pixels.iter().all(|p| (35..=221).contains(&p[0])));
        assert!(pixels[..96].iter().all(|p| p[0].abs_diff(220) <= 1));
        pixels
            .chunks_exact(96)
            .flat_map(|row| row.windows(2))
            .map(|p| u32::from(p[0][0].abs_diff(p[1][0])))
            .sum::<u32>()
    };
    let (before, after) = (contrast(&linear), contrast(&video));
    eprintln!("合成筆畫水平相鄰像素差值總和 {before} → {after}");
    assert!(after > before);

    // 3 × 3 的單像素棋盤縮成 1 像素，平均值應為 4/9 或 5/9。
    let board: Vec<_> = (0..36)
        .flat_map(|i| {
            let v = if (i + i / 6) % 2 == 0 { 0 } else { 255 };
            [v, v, v, 255]
        })
        .collect();
    video
        .upload_rgba(&gpu.device, &gpu.queue, 6, 6, &board)
        .unwrap();
    assert_eq!(
        gpu.pixels(&video, 2, 2, 0)
            .iter()
            .map(|p| p[0])
            .collect::<Vec<_>>(),
        [113, 142, 142, 113]
    );
}

#[test]
#[ignore = "本機 Metal 離屏效能測試"]
fn mac_video_sampling_cost() {
    let gpu = Metal::new();
    let target = gpu.target(3840, 2160);
    let mut linear = VideoLayer::with_sampling(&gpu.device, FORMAT, LINEAR);
    let mut video = VideoLayer::new(&gpu.device, FORMAT);
    for (w, h, full) in [
        (2560, 1440, false),
        (3840, 2160, false),
        (2560, 1440, true),
        (3840, 2160, true),
    ] {
        let len = if full { w * h * 3 } else { w * h * 3 / 2 };
        let data: Vec<u8> = (0..len).map(|i| (i ^ (i / w)) as u8).collect();
        let chroma = if full { "4:4:4" } else { "4:2:0" };
        for (name, layer) in [("雙線性", &mut linear), ("新取樣", &mut video)] {
            layer
                .upload_biplanar(
                    &gpu.device,
                    &gpu.queue,
                    w,
                    h,
                    &data,
                    if full {
                        CpuFormat::Nv24
                    } else {
                        CpuFormat::Nv12
                    },
                )
                .unwrap();
            let mut times = Vec::new();
            for _ in 0..35 {
                let start = Instant::now();
                gpu.queue.submit([gpu.draw(layer, &target, 0).finish()]);
                gpu.device
                    .poll(wgpu::PollType::wait_indefinitely())
                    .unwrap();
                times.push(start.elapsed());
            }
            let samples = &mut times[5..];
            samples.sort_unstable();
            eprintln!(
                "{name} {chroma} {w}×{h} → 4K，繪製含等待中位數 {:?}，P95 {:?}",
                samples[15], samples[28]
            );
        }
    }
}
