use std::num::NonZeroU32;
use std::sync::mpsc;

use crate::error::YtbError;
use crate::model::{RgbaFrame, Yuv420Frame};

const SHADER: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var v_tex: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var out: VertexOutput;
    out.position = vec4<f32>(positions[index], 0.0, 1.0);
    return out;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let xy = vec2<i32>(floor(input.position.xy));
    let cxy = xy / 2;
    let y = textureLoad(y_tex, xy, 0).r;
    let u = textureLoad(u_tex, cxy, 0).r;
    let v = textureLoad(v_tex, cxy, 0).r;

    // BT.601 limited range。Phase 0 の生成映像は FFmpeg 既定変換を使う。
    let yy = 1.164383 * (y - 0.0625);
    let uu = u - 0.5;
    let vv = v - 0.5;
    let r = yy + 1.596027 * vv;
    let g = yy - 0.391762 * uu - 0.812968 * vv;
    let b = yy + 2.017232 * uu;
    return vec4<f32>(clamp(r, 0.0, 1.0), clamp(g, 0.0, 1.0), clamp(b, 0.0, 1.0), 1.0);
}
"#;

/// YUV420P フレームを wgpu オフスクリーンテクスチャで RGBA8 へ変換する。
pub fn render_yuv420_offscreen(frame: &Yuv420Frame) -> Result<RgbaFrame, YtbError> {
    frame.validate()?;
    pollster::block_on(render_yuv420_offscreen_async(frame))
}

async fn render_yuv420_offscreen_async(frame: &Yuv420Frame) -> Result<RgbaFrame, YtbError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::all(),
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: true,
            compatible_surface: None,
            apply_limit_buckets: false,
        })
        .await
        .map_err(|e| YtbError::Render(format!("wgpu adapter を取得できません: {e}")))?;
    let (device, queue) = adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("ytb-player-phase0-device"),
            ..Default::default()
        })
        .await
        .map_err(|e| YtbError::Render(format!("wgpu device を取得できません: {e}")))?;

    let width = frame.width;
    let height = frame.height;
    let chroma_width = frame.chroma_width();
    let chroma_height = frame.chroma_height();
    let y_texture = create_plane_texture(&device, "y", width, height);
    let u_texture = create_plane_texture(&device, "u", chroma_width, chroma_height);
    let v_texture = create_plane_texture(&device, "v", chroma_width, chroma_height);
    write_plane(&queue, &y_texture, &frame.y, width, height);
    write_plane(&queue, &u_texture, &frame.u, chroma_width, chroma_height);
    write_plane(&queue, &v_texture, &frame.v, chroma_width, chroma_height);

    let output_size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let output_texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rgba-output"),
        size: output_size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let output_view = output_texture.create_view(&wgpu::TextureViewDescriptor::default());

    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("yuv420-bt601-shader"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("yuv420-bind-group-layout"),
        entries: &[
            plane_layout_entry(0),
            plane_layout_entry(1),
            plane_layout_entry(2),
        ],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("yuv420-pipeline-layout"),
        bind_group_layouts: &[Some(&bind_group_layout)],
        immediate_size: 0,
    });
    let color_target = Some(wgpu::ColorTargetState {
        format: wgpu::TextureFormat::Rgba8Unorm,
        blend: None,
        write_mask: wgpu::ColorWrites::ALL,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("yuv420-render-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[color_target],
        }),
        multiview_mask: None,
        cache: None,
    });

    let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let u_view = u_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let v_view = v_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("yuv420-bind-group"),
        layout: &bind_group_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&y_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&u_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&v_view),
            },
        ],
    });

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("yuv420-render-encoder"),
    });
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("yuv420-render-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &output_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }

    let bytes_per_row = width
        .checked_mul(4)
        .ok_or_else(|| YtbError::InvalidInput("RGBA 行バイト数が u32 に収まりません".into()))?;
    let padded_bytes_per_row_u64 = u64::from(bytes_per_row).div_ceil(256) * 256;
    let padded_bytes_per_row = u32::try_from(padded_bytes_per_row_u64)
        .map_err(|_| YtbError::InvalidInput("RGBA 行バイト数が大きすぎます".into()))?;
    let output_buffer_size = padded_bytes_per_row_u64
        .checked_mul(u64::from(height))
        .ok_or_else(|| YtbError::InvalidInput("RGBA 出力寸法が大きすぎます".into()))?;
    let output_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rgba-readback-buffer"),
        size: output_buffer_size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &output_texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &output_buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bytes_per_row),
                rows_per_image: Some(height),
            },
        },
        output_size,
    );
    queue.submit([encoder.finish()]);

    let slice = output_buffer.slice(..);
    let (sender, receiver) = mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = sender.send(result);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| YtbError::Render(format!("wgpu poll に失敗しました: {e}")))?;
    receiver
        .recv()
        .map_err(|e| YtbError::Render(format!("map 通知を受信できません: {e}")))?
        .map_err(|e| YtbError::Render(format!("readback buffer を map できません: {e}")))?;

    let mapped = slice
        .get_mapped_range()
        .map_err(|e| YtbError::Render(format!("readback buffer の範囲を取得できません: {e}")))?;
    let pixel_len_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| YtbError::InvalidInput("RGBA ピクセル数が大きすぎます".into()))?;
    let pixel_len = usize::try_from(pixel_len_u64)
        .map_err(|_| YtbError::InvalidInput("RGBA ピクセル数が usize に収まりません".into()))?;
    let mut pixels = Vec::with_capacity(pixel_len);
    for row in 0..height {
        let start = usize::try_from(u64::from(row) * padded_bytes_per_row_u64).map_err(|_| {
            YtbError::InvalidInput("RGBA readback 位置が usize に収まりません".into())
        })?;
        let end = start + bytes_per_row as usize;
        pixels.extend_from_slice(&mapped[start..end]);
    }
    drop(mapped);
    output_buffer.unmap();

    Ok(RgbaFrame {
        width,
        height,
        pixels,
    })
}

fn create_plane_texture(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(queue: &wgpu::Queue, texture: &wgpu::Texture, data: &[u8], width: u32, height: u32) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

fn plane_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None::<NonZeroU32>,
    }
}

/// RGBA8 フレームを PNG として保存する。
pub fn write_png(frame: &RgbaFrame, path: &std::path::Path) -> Result<(), YtbError> {
    let file = std::fs::File::create(path)?;
    let writer = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| YtbError::Render(format!("PNG header を書けません: {e}")))?;
    writer
        .write_image_data(&frame.pixels)
        .map_err(|e| YtbError::Render(format!("PNG データを書けません: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_dimension_frame_before_creating_texture() {
        let frame = Yuv420Frame {
            width: 0,
            height: 0,
            y: vec![],
            u: vec![],
            v: vec![],
        };
        assert!(render_yuv420_offscreen(&frame).is_err());
    }

    #[test]
    fn renders_primary_red_offscreen() {
        let width = 4;
        let height = 4;
        // BT.601 limited range の純赤に近い YUV 値。
        let frame = Yuv420Frame {
            width,
            height,
            y: vec![81; (width * height) as usize],
            u: vec![90; ((width / 2) * (height / 2)) as usize],
            v: vec![240; ((width / 2) * (height / 2)) as usize],
        };
        let rgba = render_yuv420_offscreen(&frame).unwrap();
        let center = rgba.pixel(2, 2);
        assert!(center[0] > 180, "red channel: {center:?}");
        assert!(center[1] < 80, "green channel: {center:?}");
        assert!(center[2] < 80, "blue channel: {center:?}");
    }
}
