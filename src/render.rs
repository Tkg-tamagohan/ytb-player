use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::mpsc;
use std::sync::Mutex;

use crate::error::YtbError;
use crate::hdr::{HdrSurfaceOutput, ToneMapping, VideoColorMetadata};
use crate::model::{RgbaFrame, Yuv420Frame};

const SHADER: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

struct ColorParams {
    matrix_kind: u32,
    transfer_kind: u32,
    tone_mapping: u32,
    output_kind: u32,
    source_peak_nits: f32,
    target_peak_nits: f32,
    range_full: u32,
    bit_depth: u32,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var v_tex: texture_2d<f32>;
@group(0) @binding(3) var plane_sampler: sampler;
@group(0) @binding(4) var<uniform> color_params: ColorParams;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var out: VertexOutput;
    let position = positions[index];
    out.position = vec4<f32>(position, 0.0, 1.0);
    out.uv = vec2<f32>((position.x + 1.0) * 0.5, (1.0 - position.y) * 0.5);
    return out;
}

fn pq_eotf_channel(encoded: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let powered = pow(clamp(encoded, 0.0, 1.0), 1.0 / m2);
    return pow(max(powered - c1, 0.0) / max(c2 - c3 * powered, 0.0000001), 1.0 / m1);
}

fn pq_encode_channel(linear: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let powered = pow(clamp(linear, 0.0, 1.0), m1);
    return pow((c1 + c2 * powered) / (1.0 + c3 * powered), m2);
}

fn hlg_inverse_channel(encoded: f32) -> f32 {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    if encoded <= 0.5 {
        return encoded * encoded / 3.0;
    }
    return (exp((encoded - c) / a) + b) / 12.0;
}

fn hlg_oetf_channel(linear: f32) -> f32 {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    if linear <= 1.0 / 12.0 {
        return sqrt(max(3.0 * linear, 0.0));
    }
    return a * log(max(12.0 * linear - b, 0.0000001)) + c;
}

fn bt2020_to_bt709(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        1.660491 * rgb.x - 0.587641 * rgb.y - 0.072850 * rgb.z,
        -0.124551 * rgb.x + 1.132900 * rgb.y - 0.008349 * rgb.z,
        -0.018151 * rgb.x - 0.100579 * rgb.y + 1.118730 * rgb.z,
    );
}

fn srgb_encode_channel(linear: f32) -> f32 {
    if linear <= 0.0031308 {
        return 12.92 * linear;
    }
    return 1.055 * pow(max(linear, 0.0), 1.0 / 2.4) - 0.055;
}

fn hable_curve(x: f32) -> f32 {
    return ((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14));
}

fn bt2390_tone_channel(sig: f32, sig_peak: f32, dst_peak: f32) -> f32 {
    // BT.2390 の EETF。PQ 符号へ写してから、mpv と同じ区分的 Hermite spline を適用する。
    let encoded_sig = pq_encode_channel(sig * 203.0 / 10000.0);
    let encoded_peak = max(pq_encode_channel(sig_peak * 203.0 / 10000.0), 0.0000001);
    let scale = 1.0 / encoded_peak;
    let normalized_sig = encoded_sig * scale;
    let max_lum = pq_encode_channel(dst_peak * 203.0 / 10000.0) * scale;
    let ks = 1.5 * max_lum - 0.5;
    var mapped = normalized_sig;
    if normalized_sig >= ks {
        let tb = clamp((normalized_sig - ks) / max(1.0 - ks, 0.0000001), 0.0, 1.0);
        let tb2 = tb * tb;
        let tb3 = tb2 * tb;
        mapped = (2.0 * tb3 - 3.0 * tb2 + 1.0) * ks
            + (tb3 - 2.0 * tb2 + tb) * (1.0 - ks)
            + (-2.0 * tb3 + 3.0 * tb2) * max_lum;
    }
    let encoded_out = mapped * encoded_peak;
    let linear_ref = pq_eotf_channel(encoded_out) * (10000.0 / 203.0);
    return clamp(linear_ref / max(dst_peak, 0.0000001), 0.0, 1.0);
}

fn decode_yuv(y: f32, u: f32, v: f32) -> vec3<f32> {
    var yy = y;
    var uu = u - 0.5;
    var vv = v - 0.5;
    if color_params.range_full == 0u {
        let quantum = exp2(f32(color_params.bit_depth - 8u));
        let max_code = exp2(f32(color_params.bit_depth)) - 1.0;
        let black = 16.0 * quantum / max_code;
        let center = 128.0 * quantum / max_code;
        let y_scale = max_code / (219.0 * quantum);
        let uv_scale = max_code / (224.0 * quantum);
        yy = y_scale * (y - black);
        uu = uv_scale * (u - center);
        vv = uv_scale * (v - center);
    }
    if color_params.matrix_kind == 2u {
        return vec3<f32>(
            yy + 1.474600 * vv,
            yy - 0.164553 * uu - 0.571353 * vv,
            yy + 1.881400 * uu,
        );
    }
    if color_params.matrix_kind == 1u {
        return vec3<f32>(
            yy + 1.574800 * vv,
            yy - 0.187324 * uu - 0.468124 * vv,
            yy + 1.855600 * uu,
        );
    }
    // 従来の SDR 既定は BT.601 limited range。範囲の係数を二重適用しないため元の式へ戻す。
    if color_params.range_full == 0u {
        let quantum = exp2(f32(color_params.bit_depth - 8u));
        let max_code = exp2(f32(color_params.bit_depth)) - 1.0;
        let black = 16.0 * quantum / max_code;
        let y_scale = max_code / (219.0 * quantum);
        yy = y_scale * (y - black);
        uu = u - 0.5;
        vv = v - 0.5;
    }
    return vec3<f32>(
        yy + 1.596027 * vv,
        yy - 0.391762 * uu - 0.812968 * vv,
        yy + 2.017232 * uu,
    );
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let y = textureSample(y_tex, plane_sampler, input.uv).r;
    let u = textureSample(u_tex, plane_sampler, input.uv).r;
    let v = textureSample(v_tex, plane_sampler, input.uv).r;
    let encoded_rgb = decode_yuv(y, u, v);

    if color_params.transfer_kind == 0u {
        return vec4<f32>(clamp(encoded_rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    }

    var linear_bt2020 = encoded_rgb;
    if color_params.transfer_kind == 1u {
        linear_bt2020 = vec3<f32>(
            pq_eotf_channel(encoded_rgb.x),
            pq_eotf_channel(encoded_rgb.y),
            pq_eotf_channel(encoded_rgb.z),
        );
    } else {
        linear_bt2020 = vec3<f32>(
            hlg_inverse_channel(encoded_rgb.x),
            hlg_inverse_channel(encoded_rgb.y),
            hlg_inverse_channel(encoded_rgb.z),
        );
    }

    let source_peak = max(color_params.source_peak_nits, 1.0);
    var reference_peak = 10000.0;
    if color_params.transfer_kind == 2u {
        reference_peak = 1000.0;
    }
    let normalized = linear_bt2020 * (reference_peak / source_peak);

    if color_params.output_kind == 2u {
        let hdr_linear = clamp(normalized * (source_peak / reference_peak), vec3<f32>(0.0), vec3<f32>(1.0));
        return vec4<f32>(
            pq_encode_channel(hdr_linear.x),
            pq_encode_channel(hdr_linear.y),
            pq_encode_channel(hdr_linear.z),
            1.0,
        );
    }
    if color_params.output_kind == 3u {
        let hdr_linear = clamp(normalized * (source_peak / reference_peak), vec3<f32>(0.0), vec3<f32>(1.0));
        return vec4<f32>(
            hlg_oetf_channel(hdr_linear.x),
            hlg_oetf_channel(hdr_linear.y),
            hlg_oetf_channel(hdr_linear.z),
            1.0,
        );
    }
    if color_params.output_kind == 4u {
        let scrgb = bt2020_to_bt709(linear_bt2020 * (reference_peak / 100.0));
        return vec4<f32>(clamp(scrgb, vec3<f32>(0.0), vec3<f32>(64.0)), 1.0);
    }

    let ref_units = linear_bt2020 * (reference_peak / 203.0);
    let sig_peak = max(source_peak / 203.0, 0.0000001);
    let dst_peak = max(color_params.target_peak_nits / 203.0, 0.0000001);
    var tone_mapped = vec3<f32>(0.0);
    if color_params.tone_mapping == 0u {
        tone_mapped = clamp(ref_units / dst_peak, vec3<f32>(0.0), vec3<f32>(1.0));
    } else if color_params.tone_mapping == 1u {
        let exposure = max(sig_peak / dst_peak, 1.0);
        tone_mapped = vec3<f32>(
            hable_curve(ref_units.x / dst_peak) / hable_curve(exposure),
            hable_curve(ref_units.y / dst_peak) / hable_curve(exposure),
            hable_curve(ref_units.z / dst_peak) / hable_curve(exposure),
        );
    } else {
        tone_mapped = vec3<f32>(
            bt2390_tone_channel(ref_units.x, sig_peak, dst_peak),
            bt2390_tone_channel(ref_units.y, sig_peak, dst_peak),
            bt2390_tone_channel(ref_units.z, sig_peak, dst_peak),
        );
    }
    let linear_bt709 = clamp(bt2020_to_bt709(tone_mapped), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(
        clamp(srgb_encode_channel(linear_bt709.x), 0.0, 1.0),
        clamp(srgb_encode_channel(linear_bt709.y), 0.0, 1.0),
        clamp(srgb_encode_channel(linear_bt709.z), 0.0, 1.0),
        1.0,
    );
}
"#;

/// 1 フレームの色変換設定。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderColorOptions {
    pub metadata: VideoColorMetadata,
    pub tone_mapping: ToneMapping,
    pub hdr_compute_peak: bool,
    pub measured_peak_nits: Option<f64>,
    pub surface_output: Option<HdrSurfaceOutput>,
}

impl Default for RenderColorOptions {
    fn default() -> Self {
        Self {
            metadata: VideoColorMetadata::default(),
            tone_mapping: ToneMapping::Clip,
            hdr_compute_peak: false,
            measured_peak_nits: None,
            surface_output: None,
        }
    }
}

impl RenderColorOptions {
    fn source_peak_nits(&self) -> f64 {
        let measured = self
            .measured_peak_nits
            .filter(|value| self.hdr_compute_peak && value.is_finite() && *value > 0.0);
        measured
            .or_else(|| self.metadata.metadata_peak_nits())
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(1000.0)
    }

    fn uniform_bytes(&self, bit_depth: u8) -> [u8; 32] {
        let mut out = [0_u8; 32];
        for (offset, value) in [
            self.metadata.matrix_kind(),
            self.metadata.transfer_kind(),
            self.tone_mapping.shader_kind(),
            self.surface_output.map_or(0, HdrSurfaceOutput::shader_kind),
        ]
        .into_iter()
        .enumerate()
        {
            out[offset * 4..offset * 4 + 4].copy_from_slice(&value.to_ne_bytes());
        }
        out[16..20].copy_from_slice(&(self.source_peak_nits() as f32).to_ne_bytes());
        out[20..24].copy_from_slice(&100.0_f32.to_ne_bytes());
        out[24..28].copy_from_slice(
            &(u32::from(self.metadata.range == crate::hdr::VideoColorRange::Full)).to_ne_bytes(),
        );
        out[28..32].copy_from_slice(&(u32::from(bit_depth)).to_ne_bytes());
        out
    }
}

/// wgpu device/queue を再利用する YUV420P 描画器。
/// surface の有無に依存せず、オフスクリーン描画と surface 描画の双方へ使う。
pub struct GpuYuvRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    shader: wgpu::ShaderModule,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pipelines: Mutex<HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>>,
}

impl GpuYuvRenderer {
    /// ヘッドレス検証用に fallback adapter で描画器を作る。
    pub fn new_headless() -> Result<Self, YtbError> {
        pollster::block_on(Self::new_headless_async())
    }

    async fn new_headless_async() -> Result<Self, YtbError> {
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
        Self::from_adapter(&adapter).await
    }

    /// surface 互換の adapter で描画器を作り、surface capabilities を返す。
    pub fn new_for_surface(
        instance: &wgpu::Instance,
        surface: &wgpu::Surface<'_>,
    ) -> Result<(Self, wgpu::SurfaceCapabilities), YtbError> {
        pollster::block_on(Self::new_for_surface_async(instance, surface))
    }

    async fn new_for_surface_async(
        instance: &wgpu::Instance,
        surface: &wgpu::Surface<'_>,
    ) -> Result<(Self, wgpu::SurfaceCapabilities), YtbError> {
        let options = |force_fallback_adapter| wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter,
            compatible_surface: Some(surface),
            apply_limit_buckets: false,
        };
        let adapter = match instance.request_adapter(&options(false)).await {
            Ok(adapter) => adapter,
            Err(first_error) => instance
                .request_adapter(&options(true))
                .await
                .map_err(|fallback_error| {
                    YtbError::Render(format!(
                        "surface 対応 wgpu adapter を取得できません: {first_error}; fallback: {fallback_error}"
                    ))
                })?,
        };
        let capabilities = surface.get_capabilities(&adapter);
        let renderer = Self::from_adapter(&adapter).await?;
        Ok((renderer, capabilities))
    }

    async fn from_adapter(adapter: &wgpu::Adapter) -> Result<Self, YtbError> {
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("ytb-player-video-device"),
                required_features: adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
                ..Default::default()
            })
            .await
            .map_err(|e| YtbError::Render(format!("wgpu device を取得できません: {e}")))?;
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
                sampler_layout_entry(3),
                uniform_layout_entry(4),
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("yuv420-nearest-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        Ok(Self {
            device,
            queue,
            shader,
            bind_group_layout,
            sampler,
            pipelines: Mutex::new(HashMap::new()),
        })
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// オフスクリーン RGBA8 テクスチャへ描画し、CPU readback する。
    pub fn render_offscreen(&self, frame: &Yuv420Frame) -> Result<RgbaFrame, YtbError> {
        self.render_offscreen_with_options(frame, &RenderColorOptions::default())
    }

    /// 色メタデータとトーンマッピング設定を使ってオフスクリーン描画する。
    pub fn render_offscreen_with_options(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
    ) -> Result<RgbaFrame, YtbError> {
        let (width, height, pixels) =
            self.render_offscreen_raw(frame, options, wgpu::TextureFormat::Rgba8Unorm)?;
        Ok(RgbaFrame {
            width,
            height,
            pixels,
        })
    }

    fn render_offscreen_raw(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        format: wgpu::TextureFormat,
    ) -> Result<(u32, u32, Vec<u8>), YtbError> {
        frame.validate()?;
        let bytes_per_pixel = match format {
            wgpu::TextureFormat::Rgba8Unorm => 4,
            wgpu::TextureFormat::Rgba16Float => 8,
            _ => {
                return Err(YtbError::InvalidInput(format!(
                    "offscreen readback は {format:?} に対応しません"
                )))
            }
        };
        let width = frame.width;
        let height = frame.height;
        let output_size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let output_texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rgba-output"),
            size: output_size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let output_view = output_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let (planes, _uniform_buffer, bind_group) = self.frame_resources(frame, options)?;
        let pipeline = self.pipeline_for_format(format)?;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("yuv420-render-encoder"),
            });
        encode_draw(
            &mut encoder,
            &output_view,
            &pipeline,
            &bind_group,
            "yuv420-offscreen-pass",
        );

        let bytes_per_row = width
            .checked_mul(bytes_per_pixel)
            .ok_or_else(|| YtbError::InvalidInput("RGBA 行バイト数が u32 に収まりません".into()))?;
        let padded_bytes_per_row_u64 = u64::from(bytes_per_row).div_ceil(256) * 256;
        let padded_bytes_per_row = u32::try_from(padded_bytes_per_row_u64)
            .map_err(|_| YtbError::InvalidInput("RGBA 行バイト数が大きすぎます".into()))?;
        let output_buffer_size = padded_bytes_per_row_u64
            .checked_mul(u64::from(height))
            .ok_or_else(|| YtbError::InvalidInput("RGBA 出力寸法が大きすぎます".into()))?;
        let output_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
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
        self.queue.submit([encoder.finish()]);
        drop(bind_group);
        drop(planes);

        let slice = output_buffer.slice(..);
        let (sender, receiver) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| YtbError::Render(format!("wgpu poll に失敗しました: {e}")))?;
        receiver
            .recv()
            .map_err(|e| YtbError::Render(format!("map 通知を受信できません: {e}")))?
            .map_err(|e| YtbError::Render(format!("readback buffer を map できません: {e}")))?;

        let mapped = slice.get_mapped_range().map_err(|e| {
            YtbError::Render(format!("readback buffer の範囲を取得できません: {e}"))
        })?;
        let pixel_len_u64 = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|px| px.checked_mul(u64::from(bytes_per_pixel)))
            .ok_or_else(|| YtbError::InvalidInput("RGBA ピクセル数が大きすぎます".into()))?;
        let pixel_len = usize::try_from(pixel_len_u64)
            .map_err(|_| YtbError::InvalidInput("RGBA ピクセル数が usize に収まりません".into()))?;
        let mut pixels = Vec::with_capacity(pixel_len);
        for row in 0..height {
            let start =
                usize::try_from(u64::from(row) * padded_bytes_per_row_u64).map_err(|_| {
                    YtbError::InvalidInput("RGBA readback 位置が usize に収まりません".into())
                })?;
            let end = start + bytes_per_row as usize;
            pixels.extend_from_slice(&mapped[start..end]);
        }
        drop(mapped);
        output_buffer.unmap();

        Ok((width, height, pixels))
    }

    /// 現在の surface texture へ描画して present する。
    pub fn render_to_surface(
        &self,
        frame: &Yuv420Frame,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
    ) -> SurfaceDrawResult {
        self.render_to_surface_with_options(frame, surface, config, &RenderColorOptions::default())
    }

    /// 色メタデータとトーンマッピング設定を使って surface へ描画する。
    pub fn render_to_surface_with_options(
        &self,
        frame: &Yuv420Frame,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
        options: &RenderColorOptions,
    ) -> SurfaceDrawResult {
        if let Err(error) = frame.validate() {
            return SurfaceDrawResult::Failed(error.to_string());
        }
        let surface_texture = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return SurfaceDrawResult::Skipped
            }
            wgpu::CurrentSurfaceTexture::Outdated => return SurfaceDrawResult::Outdated,
            wgpu::CurrentSurfaceTexture::Lost => return SurfaceDrawResult::Lost,
            wgpu::CurrentSurfaceTexture::Validation => {
                return SurfaceDrawResult::Failed(
                    "surface texture の取得で validation error".into(),
                )
            }
        };
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let result = self.frame_resources(frame, options).and_then(
            |(planes, uniform_buffer, bind_group)| {
                let pipeline = self.pipeline_for_format(config.format)?;
                let mut encoder =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("yuv420-surface-encoder"),
                        });
                encode_draw(
                    &mut encoder,
                    &view,
                    &pipeline,
                    &bind_group,
                    "yuv420-surface-pass",
                );
                self.queue.submit([encoder.finish()]);
                drop(bind_group);
                drop(uniform_buffer);
                drop(planes);
                Ok(())
            },
        );
        match result {
            Ok(()) => {
                self.queue.present(surface_texture);
                SurfaceDrawResult::Presented
            }
            Err(error) => SurfaceDrawResult::Failed(error.to_string()),
        }
    }

    /// 現在の surface texture を黒でクリアして present する。
    pub fn clear_surface(&self, surface: &wgpu::Surface<'_>) -> SurfaceDrawResult {
        let surface_texture = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return SurfaceDrawResult::Skipped
            }
            wgpu::CurrentSurfaceTexture::Outdated => return SurfaceDrawResult::Outdated,
            wgpu::CurrentSurfaceTexture::Lost => return SurfaceDrawResult::Lost,
            wgpu::CurrentSurfaceTexture::Validation => {
                return SurfaceDrawResult::Failed(
                    "surface texture の取得で validation error".into(),
                )
            }
        };
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("surface-clear-encoder"),
            });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("surface-clear-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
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
        }
        self.queue.submit([encoder.finish()]);
        self.queue.present(surface_texture);
        SurfaceDrawResult::Presented
    }

    fn frame_resources(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
    ) -> Result<([wgpu::Texture; 3], wgpu::Buffer, wgpu::BindGroup), YtbError> {
        let chroma_width = frame.chroma_width();
        let chroma_height = frame.chroma_height();
        let supports_16bit = self
            .device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
        let use_16bit = frame.bit_depth > 8 && supports_16bit;
        let downgraded_planes = if frame.bit_depth > 8 && !supports_16bit {
            Some((
                high_bit_plane_to8(&frame.y),
                high_bit_plane_to8(&frame.u),
                high_bit_plane_to8(&frame.v),
            ))
        } else {
            None
        };
        let (y_plane, u_plane, v_plane) = if let Some((y, u, v)) = downgraded_planes.as_ref() {
            (y.as_slice(), u.as_slice(), v.as_slice())
        } else {
            (frame.y.as_slice(), frame.u.as_slice(), frame.v.as_slice())
        };
        let plane_format = if use_16bit {
            wgpu::TextureFormat::R16Unorm
        } else {
            wgpu::TextureFormat::R8Unorm
        };
        let bytes_per_sample = if use_16bit { 2 } else { 1 };
        let y_texture =
            create_plane_texture(&self.device, "y", frame.width, frame.height, plane_format);
        let u_texture =
            create_plane_texture(&self.device, "u", chroma_width, chroma_height, plane_format);
        let v_texture =
            create_plane_texture(&self.device, "v", chroma_width, chroma_height, plane_format);
        write_plane(
            &self.queue,
            &y_texture,
            y_plane,
            frame.width,
            frame.height,
            bytes_per_sample,
        );
        write_plane(
            &self.queue,
            &u_texture,
            u_plane,
            chroma_width,
            chroma_height,
            bytes_per_sample,
        );
        write_plane(
            &self.queue,
            &v_texture,
            v_plane,
            chroma_width,
            chroma_height,
            bytes_per_sample,
        );
        let effective_bit_depth = if use_16bit { frame.bit_depth } else { 8 };
        let uniform_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("color-conversion-uniform"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(
            &uniform_buffer,
            0,
            &options.uniform_bytes(effective_bit_depth),
        );
        let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let u_view = u_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let v_view = v_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv420-bind-group"),
            layout: &self.bind_group_layout,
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
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: uniform_buffer.as_entire_binding(),
                },
            ],
        });
        Ok((
            [y_texture, u_texture, v_texture],
            uniform_buffer,
            bind_group,
        ))
    }

    fn pipeline_for_format(
        &self,
        format: wgpu::TextureFormat,
    ) -> Result<wgpu::RenderPipeline, YtbError> {
        if let Some(pipeline) = self
            .pipelines
            .lock()
            .expect("render pipeline cache poisoned")
            .get(&format)
        {
            return Ok(pipeline.clone());
        }
        let pipeline_layout = self
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("yuv420-pipeline-layout"),
                bind_group_layouts: &[Some(&self.bind_group_layout)],
                immediate_size: 0,
            });
        let color_target = Some(wgpu::ColorTargetState {
            format,
            blend: None,
            write_mask: wgpu::ColorWrites::ALL,
        });
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("yuv420-render-pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[color_target],
                }),
                multiview_mask: None,
                cache: None,
            });
        self.pipelines
            .lock()
            .expect("render pipeline cache poisoned")
            .insert(format, pipeline.clone());
        Ok(pipeline)
    }
}

/// surface への描画結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceDrawResult {
    Presented,
    Skipped,
    Outdated,
    Lost,
    Failed(String),
}

/// YUV420P フレームを wgpu オフスクリーンテクスチャで RGBA8 へ変換する。
pub fn render_yuv420_offscreen(frame: &Yuv420Frame) -> Result<RgbaFrame, YtbError> {
    GpuYuvRenderer::new_headless()?.render_offscreen(frame)
}

fn encode_draw(
    encoder: &mut wgpu::CommandEncoder,
    output_view: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    bind_group: &wgpu::BindGroup,
    label: &'static str,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: output_view,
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
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    pass.draw(0..3, 0..1);
}

fn high_bit_plane_to8(plane: &[u8]) -> Vec<u8> {
    // 16bit 左詰め平面の上位バイトが 8bit 表示用の先頭 8bit に相当する。
    plane
        .as_chunks::<2>()
        .0
        .iter()
        .map(|bytes| bytes[1])
        .collect()
}

fn create_plane_texture(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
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
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    width: u32,
    height: u32,
    bytes_per_sample: u32,
) {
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
            bytes_per_row: Some(width * bytes_per_sample),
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

fn sampler_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None::<NonZeroU32>,
    }
}

fn uniform_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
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
    use std::sync::Mutex;

    static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn rejects_zero_dimension_frame_before_creating_texture() {
        let frame = Yuv420Frame {
            width: 0,
            height: 0,
            bit_depth: 8,
            y: vec![],
            u: vec![],
            v: vec![],
        };
        assert!(render_yuv420_offscreen(&frame).is_err());
    }

    #[test]
    fn p8_hw_010_gpu_uniform_carries_effective_bit_depth() {
        let options = RenderColorOptions::default();
        assert_eq!(options.uniform_bytes(10)[28..32], 10_u32.to_ne_bytes());
        assert_eq!(options.uniform_bytes(8)[28..32], 8_u32.to_ne_bytes());
    }

    #[test]
    fn p8_hw_008_high_bit_plane_fallback_uses_upper_byte() {
        let input = [0x00, 0x40, 0xc0, 0xff, 0x40, 0x30];
        assert_eq!(high_bit_plane_to8(&input), vec![0x40, 0xff, 0x30]);
    }

    #[test]
    fn renders_primary_red_offscreen() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let width = 4;
        let height = 4;
        // BT.601 limited range の純赤に近い YUV 値。
        let frame = Yuv420Frame {
            width,
            height,
            bit_depth: 8,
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

    fn half_to_f32(bytes: &[u8]) -> f32 {
        let bits = u16::from_ne_bytes([bytes[0], bytes[1]]);
        let sign = if bits & 0x8000 != 0 { -1.0_f32 } else { 1.0 };
        let exponent = (bits >> 10) & 0x1f;
        let fraction = bits & 0x3ff;
        if exponent == 0 {
            return sign * f32::from(fraction) * 2f32.powi(-24);
        }
        if exponent == 0x1f {
            return if fraction == 0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            };
        }
        sign * (1.0 + f32::from(fraction) / 1024.0) * 2f32.powi(i32::from(exponent) - 15)
    }

    fn neutral_hdr_frame(y_value: u8) -> Yuv420Frame {
        Yuv420Frame {
            width: 2,
            height: 2,
            bit_depth: 8,
            y: vec![y_value; 4],
            u: vec![128],
            v: vec![128],
        }
    }

    fn extended_srgb_options(measured_peak_nits: f64) -> RenderColorOptions {
        RenderColorOptions {
            metadata: crate::hdr::VideoColorMetadata {
                color_space: crate::hdr::YuvColorSpace::Bt2020,
                transfer: crate::hdr::HdrTransfer::Pq,
                ..crate::hdr::VideoColorMetadata::default()
            },
            hdr_compute_peak: true,
            measured_peak_nits: Some(measured_peak_nits),
            surface_output: Some(HdrSurfaceOutput::ExtendedSrgbLinear),
            ..RenderColorOptions::default()
        }
    }

    #[test]
    fn p7_hdr_007_extended_srgb_linear_uses_absolute_luminance() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let dark_frame = neutral_hdr_frame(49);
        let (_, _, dark) = renderer
            .render_offscreen_raw(
                &dark_frame,
                &extended_srgb_options(1.014_580_497_862_563_4),
                wgpu::TextureFormat::Rgba16Float,
            )
            .unwrap();
        let dark_red = half_to_f32(&dark[0..2]);
        assert!(
            (0.008..0.012).contains(&dark_red),
            "約 1 nit は scRGB 1.0 ではなく約 0.01 になること: {dark_red}"
        );

        let bright_frame = neutral_hdr_frame(235);
        let (_, _, bright) = renderer
            .render_offscreen_raw(
                &bright_frame,
                &extended_srgb_options(10_000.0),
                wgpu::TextureFormat::Rgba16Float,
            )
            .unwrap();
        let bright_red = half_to_f32(&bright[0..2]);
        assert!(
            (63.0..=64.0).contains(&bright_red),
            "10000 nit は乗算後に 64 へクランプされること: {bright_red}"
        );
    }

    #[test]
    fn p7_hdr_008_compute_peak_disabled_ignores_measured_peak() {
        let metadata = crate::hdr::VideoColorMetadata {
            transfer: crate::hdr::HdrTransfer::Pq,
            ..crate::hdr::VideoColorMetadata::default()
        };
        let without_metadata = RenderColorOptions {
            metadata,
            hdr_compute_peak: false,
            measured_peak_nits: Some(50.0),
            ..RenderColorOptions::default()
        };
        assert_eq!(without_metadata.source_peak_nits(), 1000.0);

        let with_metadata = RenderColorOptions {
            metadata: crate::hdr::VideoColorMetadata {
                max_cll: Some(700),
                ..metadata
            },
            hdr_compute_peak: false,
            measured_peak_nits: Some(50.0),
            ..RenderColorOptions::default()
        };
        assert_eq!(with_metadata.source_peak_nits(), 700.0);

        let computed = RenderColorOptions {
            metadata,
            hdr_compute_peak: true,
            measured_peak_nits: Some(50.0),
            ..RenderColorOptions::default()
        };
        assert_eq!(computed.source_peak_nits(), 50.0);
    }
}
