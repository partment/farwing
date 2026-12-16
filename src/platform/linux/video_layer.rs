//! Linux 和 macOS 共用的視訊圖層。雙平面的 NV12、NV24、P010 由 GPU 轉換為 RGB，
//! 軟體解碼的 I444 則由解碼執行緒先轉成 RGBA。
//!
//! The quad is letterboxed into the content area and can be rotated by the
//! multiples of 90 degrees the remote display reports.
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
use wgpu::util::DeviceExt;

/// Where the video sits inside the window, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VideoPlacement {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    /// Clockwise rotation in degrees: 0, 90, 180 or 270.
    pub(crate) rotation: u16,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniform {
    /// Quad rect in clip space: offset then half-extent.
    offset: [f32; 2],
    extent: [f32; 2],
    /// Texture-space rotation matrix, column major.
    rotation: [f32; 4],
    /// 采样用的子矩形：`xy` 是原点、`zw` 是缩放（都是纹理空间的 0..1）。
    /// 零拷贝那条路拿到的纹理是解码用的 **coded** 尺寸（1080p 实际是 1088 高，
    /// 左边/上边还可能被 SPS 裁掉），可见区只是它的一块，得按这个矩形取。
    /// CPU 那条路拷出来的就是紧致的可见区，恒为 (0, 0, 1, 1)。
    source: [f32; 4],
    /// Affine YUV to RGB rows, one per colour component.
    transform: [[f32; 4]; 3],
    /// 以來源方向表示的繪製區域，單位為實體像素。
    output_size: [f32; 2],
    padding: [f32; 2],
}

/// A pipeline and the bind group layout its frames are bound with.
struct Program {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

enum Planes {
    Rgba(wgpu::Texture),
    BiPlanar {
        luma: wgpu::Texture,
        chroma: wgpu::Texture,
    },
}

struct Frame {
    planes: Planes,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
    /// 采样矩形，见 `Uniform::source`。
    source: [f32; 4],
    /// 这张帧的纹理是从解码器的 dma-buf 导进来的：只读、不能 `write_plane` 复用，
    /// 而且要一直握着 `dmabuf`——里面的 surface 租约决定了解码器什么时候能再拿这张
    /// surface 去解下一帧。
    imported: bool,
    #[cfg(target_os = "linux")]
    dmabuf: Option<crate::platform::decoder::DmaBufFrame>,
}

/// 紧致纹理的采样矩形：整张。
const FULL_SOURCE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

impl Frame {
    const fn is_biplanar(&self) -> bool {
        matches!(self.planes, Planes::BiPlanar { .. })
    }
}

pub(crate) struct VideoLayer {
    rgba: Program,
    biplanar: Program,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    frame: Option<Frame>,
}

impl VideoLayer {
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        #[cfg(target_os = "macos")]
        let sampling = include_str!("../macos/video_sampling.wgsl");
        #[cfg(not(target_os = "macos"))]
        let sampling = LINEAR;
        Self::with_sampling(device, format, sampling)
    }

    fn with_sampling(device: &wgpu::Device, format: wgpu::TextureFormat, sampling: &str) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("openuuyc-video"),
            source: wgpu::ShaderSource::Wgsl(format!("{SHADER}\n{sampling}").into()),
        });
        let rgba = Program::new(device, &module, format, "fs_rgba", 1);
        let biplanar = Program::new(device, &module, format, "fs_biplanar", 2);
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("openuuyc-video"),
            contents: bytemuck::bytes_of(&Uniform {
                offset: [0.0, 0.0],
                extent: [1.0, 1.0],
                rotation: [1.0, 0.0, 0.0, 1.0],
                source: FULL_SOURCE,
                transform: [[0.0; 4]; 3],
                output_size: [1.0, 1.0],
                padding: [0.0; 2],
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("openuuyc-video"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            rgba,
            biplanar,
            sampler,
            uniform,
            frame: None,
        }
    }

    pub(crate) fn has_frame(&self) -> bool {
        self.frame.is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.frame = None;
    }

    /// `pixels` is tightly packed RGBA8, `width * height` entries.
    pub(crate) fn upload_rgba(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<()> {
        anyhow::ensure!(
            width > 0 && height > 0 && pixels.len() >= (width as usize * height as usize * 4),
            "視訊影格尺寸與資料不相符"
        );
        let reuse = matches!(
            &self.frame,
            Some(frame) if !frame.is_biplanar() && frame.width == width && frame.height == height
        );
        if !reuse {
            let texture = plane(device, width, height, wgpu::TextureFormat::Rgba8Unorm);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("openuuyc-video-rgba"),
                layout: &self.rgba.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniform.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.frame = Some(Frame {
                planes: Planes::Rgba(texture),
                bind_group,
                width,
                height,
                source: FULL_SOURCE,
                imported: false,
                #[cfg(target_os = "linux")]
                dmabuf: None,
            });
        }
        let Some(Frame {
            planes: Planes::Rgba(texture),
            ..
        }) = self.frame.as_ref()
        else {
            anyhow::bail!("視訊紋理不可用");
        };
        write_plane(queue, texture, width, height, 4, pixels);
        Ok(())
    }

    fn set_biplanar(
        &mut self,
        device: &wgpu::Device,
        luma: wgpu::Texture,
        chroma: wgpu::Texture,
        imported: bool,
    ) {
        let (width, height) = (luma.width(), luma.height());
        let luma_view = luma.create_view(&wgpu::TextureViewDescriptor::default());
        let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("openuuyc-video-biplanar"),
            layout: &self.biplanar.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&luma_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&chroma_view),
                },
            ],
        });
        self.frame = Some(Frame {
            planes: Planes::BiPlanar { luma, chroma },
            bind_group,
            width,
            height,
            source: FULL_SOURCE,
            imported,
            #[cfg(target_os = "linux")]
            dmabuf: None,
        });
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn upload_surface(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &super::videotoolbox::Surface,
    ) -> Result<()> {
        if crate::media::preferences::decoder_zero_copy()
            && let Some((luma, chroma)) = frame.textures(device)
        {
            self.set_biplanar(device, luma, chroma, true);
            return Ok(());
        }
        let cpu = frame.packed()?;
        self.upload_biplanar(device, queue, cpu.width, cpu.height, &cpu.data, cpu.format)
    }
    /// 緊密排列的亮度平面，後接交錯 CbCr。
    pub(crate) fn upload_biplanar(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        data: &[u8],
        format: super::decoder::CpuFormat,
    ) -> Result<()> {
        anyhow::ensure!(
            format.packed_size(width, height) == Some(data.len()),
            "視訊影格尺寸與資料不相符"
        );
        let (chroma_width, chroma_height) = format.chroma_size(width, height);
        let (y_format, uv_format, bytes) = if format.depth() == 10 {
            anyhow::ensure!(
                device
                    .features()
                    .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM),
                "顯示裝置不支援 P010 紋理"
            );
            (
                wgpu::TextureFormat::R16Unorm,
                wgpu::TextureFormat::Rg16Unorm,
                2,
            )
        } else {
            (
                wgpu::TextureFormat::R8Unorm,
                wgpu::TextureFormat::Rg8Unorm,
                1,
            )
        };
        let luma_bytes = width as usize * height as usize * bytes as usize;
        // 导入进来的帧只读，不能当上传目标复用。
        let reuse = matches!(
            &self.frame,
            Some(frame)
                if matches!(&frame.planes, Planes::BiPlanar { chroma, .. }
                    if chroma.width() == chroma_width && chroma.height() == chroma_height
                        && chroma.format() == uv_format)
                    && !frame.imported
                    && frame.width == width
                    && frame.height == height
        );
        if !reuse {
            let luma = plane(device, width, height, y_format);
            let chroma = plane(device, chroma_width, chroma_height, uv_format);
            self.set_biplanar(device, luma, chroma, false);
        }
        let Some(Frame {
            planes: Planes::BiPlanar { luma, chroma },
            ..
        }) = self.frame.as_ref()
        else {
            anyhow::bail!("視訊紋理不可用");
        };
        write_plane(queue, luma, width, height, bytes, &data[..luma_bytes]);
        write_plane(
            queue,
            chroma,
            chroma_width,
            chroma_height,
            2 * bytes,
            &data[luma_bytes..],
        );
        Ok(())
    }

    /// 直接把解码器给的 dma-buf 导成两张 NV12 纹理，不再经 CPU。
    ///
    /// 平面 0（Y）是 `R8`、平面 1（色度）是 `R8G8`，各自的偏移与行距照搬驱动给的
    /// 描述；纹理尺寸是 **coded** 尺寸，可见区只是其中一块，所以 `source` 按
    /// 原点/缩放算出来，采样时由顶点着色器套上（见 `Uniform::source`）。
    ///
    /// `initial_state` 必须填与用途相同的值：填 `UNINITIALIZED` 会被当成「内容可以
    /// 丢弃」，第一次转换就把 VA-API 已经写好的画面丢了。
    #[cfg(target_os = "linux")]
    pub(crate) fn import_nv12(
        &mut self,
        device: &wgpu::Device,
        frame: crate::platform::decoder::DmaBufFrame,
    ) -> Result<()> {
        anyhow::ensure!(
            frame.width > 0 && frame.height > 0 && frame.origin.0 % 2 == 0 && frame.origin.1 % 2 == 0,
            "零複製影格的尺寸或裁剪原點不合法"
        );
        let coded = (frame.planes[0].width, frame.planes[0].height);
        anyhow::ensure!(coded.0 > 0 && coded.1 > 0, "零複製影格的 coded 尺寸不合法");
        let plane = |index: usize, format: wgpu::TextureFormat| -> Result<wgpu::Texture> {
            let plane = &frame.planes[index];
            let size = wgpu::Extent3d {
                width: plane.width,
                height: plane.height,
                depth_or_array_layers: 1,
            };
            let descriptor = wgpu::hal::TextureDescriptor {
                label: Some("openuuyc-video-dmabuf"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUses::RESOURCE,
                memory_flags: wgpu::hal::MemoryFlags::empty(),
                view_formats: Vec::new(),
            };
            let handle = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }
                .context("匯入 dma-buf 需要 Vulkan 裝置")?;
            let imported = unsafe {
                handle.texture_from_dmabuf_fd(
                    plane.fd.try_clone().context("複製 dma-buf 描述元失敗")?,
                    &descriptor,
                    plane.modifier,
                    plane.pitch,
                    plane.offset,
                )
            }
            .map_err(|error| anyhow::anyhow!("匯入 dma-buf 失敗：{error:?}"))?;
            Ok(unsafe {
                device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                    imported,
                    &wgpu::TextureDescriptor {
                        label: Some("openuuyc-video-dmabuf"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    },
                    wgpu::TextureUses::RESOURCE,
                )
            })
        };
        let luma = plane(0, wgpu::TextureFormat::R8Unorm)?;
        let chroma = plane(1, wgpu::TextureFormat::Rg8Unorm)?;
        let luma_view = luma.create_view(&wgpu::TextureViewDescriptor::default());
        let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("openuuyc-video-biplanar"),
            layout: &self.biplanar.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&luma_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&chroma_view),
                },
            ],
        });
        self.frame = Some(Frame {
            planes: Planes::BiPlanar { luma, chroma },
            bind_group,
            width: frame.width,
            height: frame.height,
            source: [
                frame.origin.0 as f32 / coded.0 as f32,
                frame.origin.1 as f32 / coded.1 as f32,
                frame.width as f32 / coded.0 as f32,
                frame.height as f32 / coded.1 as f32,
            ],
            imported: true,
            dmabuf: Some(frame),
        });
        Ok(())
    }

    pub(crate) fn draw(
        &self,
        queue: &wgpu::Queue,
        pass: &mut wgpu::RenderPass<'static>,
        target: (u32, u32),
        placement: VideoPlacement,
        transform: [[f32; 4]; 3],
    ) {
        let (Some(frame), true) = (self.frame.as_ref(), target.0 > 0 && target.1 > 0) else {
            return;
        };
        let width = target.0 as f32;
        let height = target.1 as f32;
        // Clip space is [-1, 1] with y up; the placement is in pixels with y down.
        let center_x = (placement.x + placement.width / 2.0) / width * 2.0 - 1.0;
        let center_y = 1.0 - (placement.y + placement.height / 2.0) / height * 2.0;
        let rotation = uv_rotation(placement.rotation);
        queue.write_buffer(
            &self.uniform,
            0,
            bytemuck::bytes_of(&Uniform {
                offset: [center_x, center_y],
                extent: [placement.width / width, placement.height / height],
                rotation,
                source: frame.source,
                transform,
                output_size: if matches!(placement.rotation % 360, 90 | 270) {
                    [placement.height, placement.width]
                } else {
                    [placement.width, placement.height]
                },
                padding: [0.0; 2],
            }),
        );
        let program = if frame.is_biplanar() {
            &self.biplanar
        } else {
            &self.rgba
        };
        pass.set_pipeline(&program.pipeline);
        pass.set_bind_group(0, &frame.bind_group, &[]);
        pass.draw(0..4, 0..1);
    }
}

impl Program {
    fn new(
        device: &wgpu::Device,
        module: &wgpu::ShaderModule,
        format: wgpu::TextureFormat,
        entry_point: &str,
        planes: u32,
    ) -> Self {
        let mut entries = vec![
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ];
        if planes > 1 {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
        }
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("openuuyc-video"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("openuuyc-video"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("openuuyc-video"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some(entry_point),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        Self { pipeline, layout }
    }
}

fn plane(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("openuuyc-video"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
    bytes_per_texel: u32,
    data: &[u8],
) {
    let needed = (width * bytes_per_texel) as usize * height as usize;
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &data[..needed],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * bytes_per_texel),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

/// 屏幕方向 → 纹理坐标的旋转矩阵（列主序，和着色器里 `mat2x2` 的写法一致）。
///
/// 这里的角度是「把画面顺时针转这么多」（CVO/WebRTC 的约定，Windows 那条路就是这么
/// 用的）；而着色器算的是**采样**用的 uv，也就是画面变换的逆，所以 90 度对应的是逆时针
/// 那个矩阵。写成顺时针会让转过 90°/270° 的被控屏在 Linux 主控上整体差 180°——
/// 0°/180° 两个方向一样，所以只有那两档会看出来。
fn uv_rotation(degrees: u16) -> [f32; 4] {
    match degrees % 360 {
        90 => [0.0, -1.0, 1.0, 0.0],
        180 => [-1.0, 0.0, 0.0, -1.0],
        270 => [0.0, 1.0, -1.0, 0.0],
        _ => [1.0, 0.0, 0.0, 1.0],
    }
}

#[cfg(any(not(target_os = "macos"), test))]
const LINEAR: &str = r#"
fn sample_plane(plane: texture_2d<f32>, uv: vec2<f32>, luma: vec3<f32>) -> vec4<f32> {
    return textureSample(plane, plane_sampler, uv);
}
"#;
const SHADER: &str = r#"
struct Uniform {
    offset: vec2<f32>,
    extent: vec2<f32>,
    rotation: vec4<f32>,
    source: vec4<f32>,
    transform0: vec4<f32>,
    transform1: vec4<f32>,
    transform2: vec4<f32>,
    output_size: vec2<f32>,
};

@group(0) @binding(0) var<uniform> settings: Uniform;
@group(0) @binding(1) var plane0: texture_2d<f32>;
@group(0) @binding(2) var plane_sampler: sampler;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    // Triangle strip over the unit quad: (0,0) (1,0) (0,1) (1,1).
    let corner = vec2<f32>(f32(index & 1u), f32((index >> 1u) & 1u));
    // Clip space has y up while the placement and the texture have y down.
    let centered = vec2<f32>(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0);
    var out: VertexOutput;
    out.position = vec4<f32>(settings.offset + centered * settings.extent, 0.0, 1.0);
    // Rotate around the texture centre, then move back into [0, 1].
    let matrix = mat2x2<f32>(
        settings.rotation.x, settings.rotation.y,
        settings.rotation.z, settings.rotation.w,
    );
    let rotated = matrix * (corner - vec2<f32>(0.5, 0.5));
    let unit = rotated + vec2<f32>(0.5, 0.5);
    // coded 紋理上只取可見的那一塊（見 Rust 側 `Uniform::source`）。
    out.uv = settings.source.xy + unit * settings.source.zw;
    return out;
}

@fragment
fn fs_rgba(in: VertexOutput) -> @location(0) vec4<f32> {
    return sample_plane(plane0, in.uv, vec3<f32>(0.2126, 0.7152, 0.0722));
}

@group(0) @binding(3) var plane1: texture_2d<f32>;

@fragment
fn fs_biplanar(in: VertexOutput) -> @location(0) vec4<f32> {
    let luma = sample_plane(plane0, in.uv, vec3<f32>(1.0, 0.0, 0.0)).r;
    let chroma = sample_plane(plane1, in.uv, vec3<f32>(0.0)).rg;
    let yuv = vec4<f32>(luma, chroma.r, chroma.g, 1.0);
    let rgb = vec3<f32>(
        dot(settings.transform0, yuv),
        dot(settings.transform1, yuv),
        dot(settings.transform2, yuv),
    );
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

#[cfg(all(test, target_os = "macos"))]
#[path = "../macos/video_sampling_tests.rs"]
mod video_sampling_tests;
#[cfg(test)]
mod tests {
    use super::uv_rotation;

    /// 屏幕四角的 `corner`（和顶点着色器里一样：左上、右上、左下、右下）各采到纹理的哪一点。
    fn sampled_corners(degrees: u16) -> [(f32, f32); 4] {
        let matrix = uv_rotation(degrees);
        [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].map(|(x, y)| {
            let (dx, dy) = (x - 0.5, y - 0.5);
            (
                matrix[0] * dx + matrix[2] * dy + 0.5,
                matrix[1] * dx + matrix[3] * dy + 0.5,
            )
        })
    }

    fn same(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6
    }

    /// 报的是「顺时针转多少」，画面就得顺时针转：90 度时屏幕左上角采到的是纹理左下角
    /// （顺时针转 90° 正是把左下角转到左上角），270 度反过来。写反了整幅画差 180°。
    #[test]
    fn a_clockwise_angle_turns_the_picture_clockwise() {
        let corners = sampled_corners(90);
        assert!(same(corners[0], (0.0, 1.0)), "{corners:?}");
        assert!(same(corners[1], (0.0, 0.0)), "{corners:?}");
        let corners = sampled_corners(270);
        assert!(same(corners[0], (1.0, 0.0)), "{corners:?}");
        assert!(same(corners[1], (1.0, 1.0)), "{corners:?}");
        // 0 和 180 两个方向一样，只钉住它们的落点。
        assert!(same(sampled_corners(0)[0], (0.0, 0.0)));
        assert!(same(sampled_corners(180)[0], (1.0, 1.0)));
    }
}
