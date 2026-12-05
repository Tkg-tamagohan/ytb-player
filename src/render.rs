use std::borrow::Cow;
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
    sample_scale: f32,
    plane_layout: u32,
    padding0: u32,
    padding1: u32,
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

fn srgb_decode_channel(encoded: f32) -> f32 {
    let clamped = clamp(encoded, 0.0, 1.0);
    if clamped <= 0.04045 {
        return clamped / 12.92;
    }
    return pow((clamped + 0.055) / 1.055, 2.4);
}

fn hable_curve(x: f32) -> f32 {
    return ((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14));
}

fn mobius_tone_channel(sig: f32, sig_peak: f32) -> f32 {
    if sig_peak <= 1.000001 {
        return sig;
    }
    let j = 0.3;
    let a = -j * j * (sig_peak - 1.0) / (j * j - 2.0 * j + sig_peak);
    let b = (j * j - 2.0 * j * sig_peak + sig_peak) / max(0.000001, sig_peak - 1.0);
    let scale = (b * b + 2.0 * b * j + j * j) / (b - a);
    if sig <= j {
        return sig;
    }
    return scale * (sig + a) / (sig + b);
}

fn reinhard_tone_channel(sig: f32, sig_peak: f32) -> f32 {
    let contrast = 0.5;
    let offset = (1.0 - contrast) / contrast;
    let scale = (sig_peak + offset) / max(sig_peak, 0.000001);
    return sig / max(sig + offset, 0.000001) * scale;
}

fn gamma_tone_channel(sig: f32, sig_peak: f32) -> f32 {
    let cutoff = 0.05;
    let gamma = 1.0 / 1.8;
    let scale = pow(cutoff / max(sig_peak, 0.000001), gamma) / cutoff;
    if sig <= cutoff {
        return scale * sig;
    }
    return pow(max(sig, 0.0) / max(sig_peak, 0.000001), gamma);
}

fn smoothstep_unit(edge0: f32, edge1: f32, value: f32) -> f32 {
    if edge0 == edge1 {
        return f32(value >= edge0);
    }
    let x = clamp((value - edge0) / (edge1 - edge0), 0.0, 1.0);
    return x * x * (3.0 - 2.0 * x);
}

fn spline_tone_channel(sig: f32, sig_peak: f32) -> f32 {
    // libplacebo / mpv の single-pivot hyperbolic spline を PQ 符号域で評価する。
    // ここでは黒レベル 0・静的メタデータのみを使い、scene average 不明時の既定 knee を使う。
    let output_peak_nits = 100.0;
    let input_peak_nits = max(sig_peak * output_peak_nits, output_peak_nits);
    let input_nits = clamp(sig, 0.0, sig_peak) * output_peak_nits;
    let input_max = pq_encode_channel(input_peak_nits / 10000.0);
    let output_max = pq_encode_channel(output_peak_nits / 10000.0);
    var x = pq_encode_channel(clamp(input_nits, 0.0, input_peak_nits) / 10000.0);

    let knee_min = 0.1;
    let knee_max = 0.8;
    var src_pivot = input_max * 0.4;
    src_pivot = clamp(src_pivot, input_max * knee_min, input_max * knee_max);
    let target_ratio = src_pivot / max(input_max, 0.0000001);
    let adapted = output_max * target_ratio;
    let dst_knee_min = output_max * knee_min;
    let dst_knee_max = output_max * knee_max;
    var adaptation = 0.3;
    adaptation = mix(1.0, adaptation, smoothstep_unit(0.0, dst_knee_min, src_pivot));
    var dst_pivot = mix(min(src_pivot, dst_knee_max), adapted, adaptation);
    dst_pivot = max(dst_pivot, dst_knee_min);

    var slope = dst_pivot / max(src_pivot, 0.0000001);
    let ratio = clamp(1.5 * (input_max / max(output_max, 0.0000001) - 1.0), 0.2, 1.2);
    slope = pow(slope, 0.5 * ratio);

    let in_min = -src_pivot;
    let in_max = input_max - src_pivot;
    let out_min = -dst_pivot;
    let out_max = output_max - dst_pivot;
    let linear = 0.9 * 0.15;
    var xu = 0.0;
    if slope * in_max > out_max {
        xu = linear * out_max / max(slope, 0.0000001);
    }
    let yu = slope * xu;
    let pk = (slope * in_min - out_min) / max(out_min * in_min, 0.0000001);
    let qk = (slope * (in_max - xu) - (out_max - yu))
        / max((out_max - yu) * (in_max - xu), 0.0000001);

    x = x - src_pivot;
    if x > xu {
        x = yu + slope * (x - xu) / (1.0 + qk * (x - xu));
    } else if x > 0.0 {
        x = x * slope;
    } else {
        x = slope * x / (1.0 + pk * x);
    }
    x = clamp(x + dst_pivot, 0.0, output_max);
    let output_nits = pq_eotf_channel(x) * 10000.0;
    return clamp(output_nits / output_peak_nits, 0.0, 1.0);
}

fn bt2446a_tone_channel(sig: f32, sig_peak: f32, dst_peak: f32) -> f32 {
    let output_peak_nits = max(dst_peak * 203.0, 1.0);
    let input_peak_nits = max(sig_peak * output_peak_nits, output_peak_nits);
    let input_nits = max(sig, 0.0) * output_peak_nits;
    let phdr = 1.0 + 32.0 * pow(input_peak_nits / 10000.0, 1.0 / 2.4);
    let psdr = 1.0 + 32.0 * pow(output_peak_nits / 10000.0, 1.0 / 2.4);
    let input_normalized = clamp(input_nits / input_peak_nits, 0.0, 1.0);
    var x = pow(input_normalized, 1.0 / 2.4);
    x = log(1.0 + (phdr - 1.0) * x) / log(phdr);
    if x <= 0.7399 {
        x = 1.0770 * x;
    } else if x < 0.9909 {
        x = (-1.1510 * x + 2.7811) * x - 0.6302;
    } else {
        x = 0.5 * x + 0.5;
    }
    x = (pow(psdr, x) - 1.0) / (psdr - 1.0);
    let white = pow(output_peak_nits, 1.0 / 2.4);
    let output_nits = pow(max(white * x, 0.0), 2.4);
    return clamp(output_nits / output_peak_nits, 0.0, 1.0);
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
    let quantum = exp2(f32(color_params.bit_depth - 8u));
    let max_code = exp2(f32(color_params.bit_depth)) - 1.0;
    let center = 128.0 * quantum / max_code;
    var yy = y;
    var uu = u - center;
    var vv = v - center;
    if color_params.range_full == 0u {
        let black = 16.0 * quantum / max_code;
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
    // 正規化済み輝度と色差へ ITU-R BT.601 の標準係数を適用する。
    return vec3<f32>(
        yy + 1.402000 * vv,
        yy - 0.344136 * uu - 0.714136 * vv,
        yy + 1.772000 * uu,
    );
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let y = textureSample(y_tex, plane_sampler, input.uv).r * color_params.sample_scale;
    var u = 0.0;
    var v = 0.0;
    if color_params.plane_layout == 1u {
        let uv = textureSample(u_tex, plane_sampler, input.uv).rg * color_params.sample_scale;
        u = uv.x;
        v = uv.y;
    } else {
        u = textureSample(u_tex, plane_sampler, input.uv).r * color_params.sample_scale;
        v = textureSample(v_tex, plane_sampler, input.uv).r * color_params.sample_scale;
    }
    let encoded_rgb = decode_yuv(y, u, v);

    if color_params.transfer_kind == 0u {
        var sdr_rgb = clamp(encoded_rgb, vec3<f32>(0.0), vec3<f32>(1.0));
        if color_params.output_kind == 1u {
            sdr_rgb = vec3<f32>(
                srgb_decode_channel(sdr_rgb.x),
                srgb_decode_channel(sdr_rgb.y),
                srgb_decode_channel(sdr_rgb.z),
            );
        }
        return vec4<f32>(sdr_rgb, 1.0);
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
    let normalized_rgb = ref_units / vec3<f32>(dst_peak);
    let normalized_peak = max(sig_peak / dst_peak, 1.0);
    if color_params.tone_mapping == 0u {
        tone_mapped = clamp(normalized_rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    } else if color_params.tone_mapping == 1u {
        tone_mapped = vec3<f32>(
            mobius_tone_channel(normalized_rgb.x, normalized_peak),
            mobius_tone_channel(normalized_rgb.y, normalized_peak),
            mobius_tone_channel(normalized_rgb.z, normalized_peak),
        );
    } else if color_params.tone_mapping == 2u {
        tone_mapped = vec3<f32>(
            reinhard_tone_channel(normalized_rgb.x, normalized_peak),
            reinhard_tone_channel(normalized_rgb.y, normalized_peak),
            reinhard_tone_channel(normalized_rgb.z, normalized_peak),
        );
    } else if color_params.tone_mapping == 3u {
        let exposure = max(sig_peak / dst_peak, 1.0);
        tone_mapped = vec3<f32>(
            hable_curve(normalized_rgb.x) / hable_curve(exposure),
            hable_curve(normalized_rgb.y) / hable_curve(exposure),
            hable_curve(normalized_rgb.z) / hable_curve(exposure),
        );
    } else if color_params.tone_mapping == 4u {
        tone_mapped = vec3<f32>(
            gamma_tone_channel(normalized_rgb.x, normalized_peak),
            gamma_tone_channel(normalized_rgb.y, normalized_peak),
            gamma_tone_channel(normalized_rgb.z, normalized_peak),
        );
    } else if color_params.tone_mapping == 5u {
        tone_mapped = min(1.0 / normalized_peak, 1.0) * normalized_rgb;
    } else if color_params.tone_mapping == 6u {
        tone_mapped = vec3<f32>(
            spline_tone_channel(normalized_rgb.x, normalized_peak),
            spline_tone_channel(normalized_rgb.y, normalized_peak),
            spline_tone_channel(normalized_rgb.z, normalized_peak),
        );
    } else if color_params.tone_mapping == 7u {
        tone_mapped = vec3<f32>(
            bt2390_tone_channel(ref_units.x, sig_peak, dst_peak),
            bt2390_tone_channel(ref_units.y, sig_peak, dst_peak),
            bt2390_tone_channel(ref_units.z, sig_peak, dst_peak),
        );
    } else {
        tone_mapped = vec3<f32>(
            bt2446a_tone_channel(normalized_rgb.x, normalized_peak, dst_peak),
            bt2446a_tone_channel(normalized_rgb.y, normalized_peak, dst_peak),
            bt2446a_tone_channel(normalized_rgb.z, normalized_peak, dst_peak),
        );
    }
    tone_mapped = clamp(tone_mapped, vec3<f32>(0.0), vec3<f32>(1.0));
    let linear_bt709 = clamp(bt2020_to_bt709(tone_mapped), vec3<f32>(0.0), vec3<f32>(1.0));
    var output_rgb = vec3<f32>(
        clamp(srgb_encode_channel(linear_bt709.x), 0.0, 1.0),
        clamp(srgb_encode_channel(linear_bt709.y), 0.0, 1.0),
        clamp(srgb_encode_channel(linear_bt709.z), 0.0, 1.0),
    );
    if color_params.output_kind == 1u {
        output_rgb = vec3<f32>(
            srgb_decode_channel(output_rgb.x),
            srgb_decode_channel(output_rgb.y),
            srgb_decode_channel(output_rgb.z),
        );
    }
    return vec4<f32>(output_rgb, 1.0);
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
    pub sdr_output_is_srgb: bool,
}

impl Default for RenderColorOptions {
    fn default() -> Self {
        Self {
            metadata: VideoColorMetadata::default(),
            tone_mapping: ToneMapping::Clip,
            hdr_compute_peak: false,
            measured_peak_nits: None,
            surface_output: None,
            sdr_output_is_srgb: false,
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

    fn uniform_bytes(
        &self,
        bit_depth: u8,
        sample_scale: f32,
        plane_layout: crate::model::Yuv420PlaneLayout,
    ) -> [u8; 48] {
        let mut out = [0_u8; 48];
        for (offset, value) in [
            self.metadata.matrix_kind(),
            self.metadata.transfer_kind(),
            self.tone_mapping.shader_kind(),
            self.surface_output.map_or_else(
                || u32::from(self.sdr_output_is_srgb),
                HdrSurfaceOutput::shader_kind,
            ),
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
        out[32..36].copy_from_slice(&sample_scale.to_ne_bytes());
        out[36..40].copy_from_slice(
            &match plane_layout {
                crate::model::Yuv420PlaneLayout::Planar3 => 0_u32,
                crate::model::Yuv420PlaneLayout::SemiPlanar2 => 1_u32,
            }
            .to_ne_bytes(),
        );
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PlaneResourceKey {
    width: u32,
    height: u32,
    texture_format: wgpu::TextureFormat,
    plane_layout: crate::model::Yuv420PlaneLayout,
}

struct PlaneResources {
    y_texture: wgpu::Texture,
    u_texture: wgpu::Texture,
    v_texture: Option<wgpu::Texture>,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    uploaded_frame_id: Option<u64>,
    texture_uploads: u64,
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
    plane_resources: Mutex<HashMap<PlaneResourceKey, PlaneResources>>,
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
        let options = |force_fallback_adapter| wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter,
            compatible_surface: None,
            apply_limit_buckets: false,
        };
        let adapter = match instance.request_adapter(&options(false)).await {
            Ok(adapter) => adapter,
            Err(first_error) => {
                instance
                    .request_adapter(&options(true))
                    .await
                    .map_err(|fallback_error| {
                        YtbError::Render(format!(
                        "wgpu adapter を取得できません: {first_error}; fallback: {fallback_error}"
                    ))
                    })?
            }
        };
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
            label: Some("yuv420-linear-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        Ok(Self {
            device,
            queue,
            shader,
            bind_group_layout,
            sampler,
            pipelines: Mutex::new(HashMap::new()),
            plane_resources: Mutex::new(HashMap::new()),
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
        self.render_offscreen_raw_viewport(frame, options, format, frame.width, frame.height, None)
    }

    fn render_offscreen_raw_viewport(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
        format: wgpu::TextureFormat,
        output_width: u32,
        output_height: u32,
        viewport: Option<(f32, f32, f32, f32)>,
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
        let width = output_width;
        let height = output_height;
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
        let bind_group = self.frame_resources(frame, options)?;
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
            viewport,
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
        let result = self.frame_resources(frame, options).and_then(|bind_group| {
            let pipeline = self.pipeline_for_format(config.format)?;
            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("yuv420-surface-encoder"),
                });
            encode_draw(
                &mut encoder,
                &view,
                &pipeline,
                &bind_group,
                "yuv420-surface-pass",
                aspect_viewport(config.width, config.height, frame.display_aspect_ratio()),
            );
            self.queue.submit([encoder.finish()]);
            drop(bind_group);
            Ok(())
        });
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

    #[allow(clippy::map_entry)]
    fn frame_resources(
        &self,
        frame: &Yuv420Frame,
        options: &RenderColorOptions,
    ) -> Result<wgpu::BindGroup, YtbError> {
        let chroma_width = frame.chroma_width();
        let chroma_height = frame.chroma_height();
        let supports_16bit = self
            .device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
        let use_16bit = frame.bit_depth > 8 && supports_16bit;
        let (y_format, uv_format) = if use_16bit {
            (
                wgpu::TextureFormat::R16Unorm,
                match frame.plane_layout {
                    crate::model::Yuv420PlaneLayout::Planar3 => wgpu::TextureFormat::R16Unorm,
                    crate::model::Yuv420PlaneLayout::SemiPlanar2 => wgpu::TextureFormat::Rg16Unorm,
                },
            )
        } else {
            (
                wgpu::TextureFormat::R8Unorm,
                match frame.plane_layout {
                    crate::model::Yuv420PlaneLayout::Planar3 => wgpu::TextureFormat::R8Unorm,
                    crate::model::Yuv420PlaneLayout::SemiPlanar2 => wgpu::TextureFormat::Rg8Unorm,
                },
            )
        };
        let key = PlaneResourceKey {
            width: frame.width,
            height: frame.height,
            texture_format: y_format,
            plane_layout: frame.plane_layout,
        };
        let mut caches = self
            .plane_resources
            .lock()
            .expect("plane resource cache poisoned");
        if !caches.contains_key(&key) {
            // 同時に描画するフレーム仕様は原則 1 種類なので、過去解像度の GPU リソースを溜めない。
            caches.clear();
            let y_texture =
                create_plane_texture(&self.device, "y", frame.width, frame.height, y_format);
            let u_texture =
                create_plane_texture(&self.device, "u", chroma_width, chroma_height, uv_format);
            let v_texture =
                (frame.plane_layout == crate::model::Yuv420PlaneLayout::Planar3).then(|| {
                    create_plane_texture(&self.device, "v", chroma_width, chroma_height, uv_format)
                });
            let uniform_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("color-conversion-uniform"),
                size: 48,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
            let u_view = u_texture.create_view(&wgpu::TextureViewDescriptor::default());
            let v_view = if frame.plane_layout == crate::model::Yuv420PlaneLayout::SemiPlanar2 {
                u_texture.create_view(&wgpu::TextureViewDescriptor::default())
            } else {
                v_texture
                    .as_ref()
                    .expect("planar v texture")
                    .create_view(&wgpu::TextureViewDescriptor::default())
            };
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
            caches.insert(
                key,
                PlaneResources {
                    y_texture,
                    u_texture,
                    v_texture,
                    uniform_buffer,
                    bind_group,
                    uploaded_frame_id: None,
                    texture_uploads: 0,
                },
            );
        }
        let resources = caches
            .get_mut(&key)
            .expect("plane resources は直前に初期化されていること");
        let effective_bit_depth = if use_16bit { frame.bit_depth } else { 8 };
        let sample_scale = if use_16bit { frame.sample_scale() } else { 1.0 };
        self.queue.write_buffer(
            &resources.uniform_buffer,
            0,
            &options.uniform_bytes(effective_bit_depth, sample_scale, frame.plane_layout),
        );
        let should_upload = if frame.frame_id == 0 {
            true
        } else {
            resources.uploaded_frame_id != Some(frame.frame_id)
        };
        if should_upload {
            let bytes_per_sample = if use_16bit { 2 } else { 1 };
            write_plane(
                &self.queue,
                &resources.y_texture,
                &plane_bytes_for_upload(
                    &frame.y,
                    frame.bit_depth,
                    frame.high_bit_upper_aligned,
                    use_16bit,
                ),
                frame.width,
                frame.height,
                bytes_per_sample,
            );
            match frame.plane_layout {
                crate::model::Yuv420PlaneLayout::Planar3 => {
                    write_plane(
                        &self.queue,
                        &resources.u_texture,
                        &plane_bytes_for_upload(
                            &frame.u,
                            frame.bit_depth,
                            frame.high_bit_upper_aligned,
                            use_16bit,
                        ),
                        chroma_width,
                        chroma_height,
                        bytes_per_sample,
                    );
                    write_plane(
                        &self.queue,
                        resources.v_texture.as_ref().expect("planar v texture"),
                        &plane_bytes_for_upload(
                            &frame.v,
                            frame.bit_depth,
                            frame.high_bit_upper_aligned,
                            use_16bit,
                        ),
                        chroma_width,
                        chroma_height,
                        bytes_per_sample,
                    );
                }
                crate::model::Yuv420PlaneLayout::SemiPlanar2 => {
                    write_plane(
                        &self.queue,
                        &resources.u_texture,
                        &plane_bytes_for_upload(
                            &frame.uv,
                            frame.bit_depth,
                            frame.high_bit_upper_aligned,
                            use_16bit,
                        ),
                        chroma_width,
                        chroma_height,
                        bytes_per_sample * 2,
                    );
                }
            }
            resources.uploaded_frame_id = (frame.frame_id != 0).then_some(frame.frame_id);
            resources.texture_uploads += 1;
        }
        Ok(resources.bind_group.clone())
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

/// 表面寸法と映像 DAR から中央配置の viewport を求める。
pub fn aspect_viewport(
    surface_width: u32,
    surface_height: u32,
    display_aspect_ratio: f64,
) -> Option<(f32, f32, f32, f32)> {
    if surface_width == 0
        || surface_height == 0
        || !display_aspect_ratio.is_finite()
        || display_aspect_ratio <= 0.0
    {
        return None;
    }
    let surface_width_f = f64::from(surface_width);
    let surface_height_f = f64::from(surface_height);
    let surface_aspect = surface_width_f / surface_height_f;
    let (width, height) = if surface_aspect > display_aspect_ratio {
        (surface_height_f * display_aspect_ratio, surface_height_f)
    } else {
        (surface_width_f, surface_width_f / display_aspect_ratio)
    };
    let width = width.clamp(1.0, surface_width_f);
    let height = height.clamp(1.0, surface_height_f);
    let x = ((surface_width_f - width) / 2.0).max(0.0) as f32;
    let y = ((surface_height_f - height) / 2.0).max(0.0) as f32;
    let width = (width as f32).min(surface_width as f32 - x);
    let height = (height as f32).min(surface_height as f32 - y);
    Some((x, y, width, height))
}

fn encode_draw(
    encoder: &mut wgpu::CommandEncoder,
    output_view: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    bind_group: &wgpu::BindGroup,
    label: &'static str,
    viewport: Option<(f32, f32, f32, f32)>,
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
    if let Some((x, y, width, height)) = viewport {
        pass.set_viewport(x, y, width, height, 0.0, 1.0);
    }
    pass.draw(0..3, 0..1);
}

fn plane_bytes_for_upload<'a>(
    plane: &'a [u8],
    bit_depth: u8,
    upper_aligned: bool,
    use_16bit: bool,
) -> Cow<'a, [u8]> {
    if bit_depth > 8 && !use_16bit {
        Cow::Owned(high_bit_plane_to8(plane, bit_depth, upper_aligned))
    } else {
        Cow::Borrowed(plane)
    }
}

fn high_bit_plane_to8(plane: &[u8], bit_depth: u8, upper_aligned: bool) -> Vec<u8> {
    let bit_depth = bit_depth.clamp(9, 16);
    let max_code = (1_u32 << u32::from(bit_depth)) - 1;
    let shift = 16 - bit_depth;
    plane
        .as_chunks::<2>()
        .0
        .iter()
        .map(|bytes| {
            let raw = u32::from(u16::from_le_bytes([bytes[0], bytes[1]]));
            let code = if upper_aligned { raw >> shift } else { raw };
            ((code * 255 + max_code / 2) / max_code) as u8
        })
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
        let frame = Yuv420Frame::new_planar(0, 0, 8, 1, 1, false, vec![], vec![], vec![]);
        assert!(render_yuv420_offscreen(&frame).is_err());
    }

    #[test]
    fn p8_hw_010_gpu_uniform_carries_effective_bit_depth() {
        let options = RenderColorOptions::default();
        assert_eq!(
            options.uniform_bytes(10, 1.0, crate::model::Yuv420PlaneLayout::Planar3)[28..32],
            10_u32.to_ne_bytes()
        );
        assert_eq!(
            options.uniform_bytes(8, 1.0, crate::model::Yuv420PlaneLayout::Planar3)[28..32],
            8_u32.to_ne_bytes()
        );
    }

    #[test]
    fn p8_hw_008_high_bit_plane_fallback_uses_upper_byte() {
        let input = [0x00, 0x40, 0xc0, 0xff, 0x40, 0x30];
        assert_eq!(high_bit_plane_to8(&input, 10, true), vec![0x40, 0xff, 0x30]);
    }

    #[test]
    fn renders_primary_red_offscreen() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let width = 4;
        let height = 4;
        // BT.601 limited range の純赤に近い YUV 値。
        let frame = Yuv420Frame::new_planar(
            width,
            height,
            8,
            1,
            1,
            false,
            vec![81; (width * height) as usize],
            vec![90; ((width / 2) * (height / 2)) as usize],
            vec![240; ((width / 2) * (height / 2)) as usize],
        );
        let rgba = render_yuv420_offscreen(&frame).unwrap();
        let center = rgba.pixel(2, 2);
        assert!(center[0] > 180, "red channel: {center:?}");
        assert!(center[1] < 80, "green channel: {center:?}");
        assert!(center[2] < 80, "blue channel: {center:?}");
    }

    fn gray_bt601_frame(y_value: u8) -> Yuv420Frame {
        Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![y_value; 4], vec![128], vec![128])
    }

    #[test]
    fn p9c_color_001_bt601_gray_is_achromatic_in_limited_and_full_range() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let frame = gray_bt601_frame(128);
        for range in [
            crate::hdr::VideoColorRange::Limited,
            crate::hdr::VideoColorRange::Full,
        ] {
            let options = RenderColorOptions {
                metadata: crate::hdr::VideoColorMetadata {
                    range,
                    ..crate::hdr::VideoColorMetadata::default()
                },
                ..RenderColorOptions::default()
            };
            let rgba = renderer
                .render_offscreen_with_options(&frame, &options)
                .unwrap();
            let center = rgba.pixel(1, 1);
            assert!(
                center[0].abs_diff(center[1]) <= 1 && center[1].abs_diff(center[2]) <= 1,
                "{range:?} の無彩色グレーで色かぶりしないこと: {center:?}"
            );
            assert!(
                (120..=136).contains(&center[0]),
                "{range:?} の中間グレーが潰れないこと: {center:?}"
            );
        }
    }

    #[test]
    fn p9c_color_002_srgb_output_correction_darkens_linearized_mid_gray() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let frame = gray_bt601_frame(128);
        let plain = renderer
            .render_offscreen_with_options(&frame, &RenderColorOptions::default())
            .unwrap();
        let corrected = renderer
            .render_offscreen_with_options(
                &frame,
                &RenderColorOptions {
                    sdr_output_is_srgb: true,
                    ..RenderColorOptions::default()
                },
            )
            .unwrap();
        assert!(
            corrected.pixel(1, 1)[0] < plain.pixel(1, 1)[0],
            "sRGB 二重ガンマ防止では線形値へ下げること: plain={:?}, corrected={:?}",
            plain.pixel(1, 1),
            corrected.pixel(1, 1)
        );
    }

    #[test]
    fn p9c_viewport_001_aspect_viewport_calculates_pillarbox_and_letterbox() {
        let pillar = aspect_viewport(1600, 900, 9.0 / 16.0).unwrap();
        assert!((pillar.0 - 546.875).abs() < 0.01, "{pillar:?}");
        assert_eq!(pillar.1, 0.0);
        assert!((pillar.2 - 506.25).abs() < 0.01, "{pillar:?}");
        assert_eq!(pillar.3, 900.0);

        let letter = aspect_viewport(1600, 900, 16.0 / 9.0).unwrap();
        assert_eq!(letter.0, 0.0);
        assert_eq!(letter.1, 0.0);
        assert_eq!(letter.2, 1600.0);
        assert_eq!(letter.3, 900.0);

        let wide_letter = aspect_viewport(1600, 900, 21.0 / 9.0).unwrap();
        assert_eq!(wide_letter.0, 0.0);
        assert!(wide_letter.1 > 0.0, "{wide_letter:?}");
        assert_eq!(wide_letter.2, 1600.0);
        assert!(wide_letter.3 < 900.0, "{wide_letter:?}");
    }

    #[test]
    fn p9c_viewport_003_tiny_surface_viewport_stays_within_bounds() {
        for dar in [16.0 / 9.0, 9.0 / 16.0] {
            let (x, y, width, height) = aspect_viewport(1, 1, dar).unwrap();
            assert!(x >= 0.0 && y >= 0.0);
            assert!(width >= 1.0 && height >= 1.0);
            assert!(x + width <= 1.0, "x={x}, width={width}");
            assert!(y + height <= 1.0, "y={y}, height={height}");
        }
        let (x, y, width, height) = aspect_viewport(640, 1, 16.0 / 9.0).unwrap();
        assert!(x >= 0.0 && y >= 0.0);
        assert!(x + width <= 640.0, "x={x}, width={width}");
        assert!(y + height <= 1.0, "y={y}, height={height}");
    }

    #[test]
    fn p9c_viewport_002_offscreen_render_applies_pillarbox_viewport() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let width = 90;
        let height = 160;
        let frame = Yuv420Frame::new_planar(
            width,
            height,
            8,
            1,
            1,
            false,
            vec![235; (width * height) as usize],
            vec![128; (width.div_ceil(2) * height.div_ceil(2)) as usize],
            vec![128; (width.div_ceil(2) * height.div_ceil(2)) as usize],
        );
        let dar = frame.display_aspect_ratio();
        let viewport = aspect_viewport(160, 90, dar);
        let (_, _, pixels) = renderer
            .render_offscreen_raw_viewport(
                &frame,
                &RenderColorOptions::default(),
                wgpu::TextureFormat::Rgba8Unorm,
                160,
                90,
                viewport,
            )
            .unwrap();
        let pixel = |x, y| {
            let index = (y as usize * 160 + x as usize) * 4;
            [pixels[index], pixels[index + 1], pixels[index + 2]]
        };
        assert_eq!(pixel(20, 45), [0, 0, 0], "左黒帯が黒いこと");
        assert!(
            pixel(80, 45).iter().all(|value| *value > 240),
            "中央に映像が描画されること: {:?}",
            pixel(80, 45)
        );
        assert_eq!(pixel(140, 45), [0, 0, 0], "右黒帯が黒いこと");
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
        Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![y_value; 4], vec![128], vec![128])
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

    #[test]
    fn p9d_gpu_001_semiplanar_and_planar_frames_render_same_color() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let planar =
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![81; 4], vec![90], vec![240]);
        let semi_planar =
            Yuv420Frame::new_semi_planar(2, 2, 8, 1, 1, false, vec![81; 4], vec![90, 240]);
        let options = RenderColorOptions::default();
        let planar_render = renderer
            .render_offscreen_with_options(&planar, &options)
            .unwrap();
        let semi_render = renderer
            .render_offscreen_with_options(&semi_planar, &options)
            .unwrap();
        assert_eq!(planar_render.pixels, semi_render.pixels);
    }

    #[test]
    fn p9d_gpu_002_p010_semiplanar_matches_10bit_planar_conversion() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let y = 0x3c00_u16.to_le_bytes().repeat(4);
        let u = 0x2000_u16.to_le_bytes().to_vec();
        let v = 0x3c00_u16.to_le_bytes().to_vec();
        let planar = Yuv420Frame::new_planar(2, 2, 10, 1, 1, true, y.clone(), u.clone(), v.clone());
        let semi_planar = Yuv420Frame::new_semi_planar(2, 2, 10, 1, 1, true, y, [u, v].concat());
        let options = RenderColorOptions::default();
        let planar_render = renderer
            .render_offscreen_with_options(&planar, &options)
            .unwrap();
        let semi_render = renderer
            .render_offscreen_with_options(&semi_planar, &options)
            .unwrap();
        assert_eq!(planar_render.pixels, semi_render.pixels);
    }

    #[test]
    fn p9d_gpu_003_same_frame_id_skips_duplicate_texture_upload() {
        let _gpu = GPU_TEST_LOCK.lock().expect("gpu test lock poisoned");
        let renderer = GpuYuvRenderer::new_headless().unwrap();
        let frame = neutral_hdr_frame(128);
        let options = RenderColorOptions::default();
        renderer
            .render_offscreen_with_options(&frame, &options)
            .unwrap();
        renderer
            .render_offscreen_with_options(&frame.clone(), &options)
            .unwrap();
        let cache = renderer
            .plane_resources
            .lock()
            .expect("plane resource cache poisoned");
        assert_eq!(cache.len(), 1);
        assert_eq!(
            cache
                .values()
                .map(|entry| entry.texture_uploads)
                .sum::<u64>(),
            1,
            "同一 frame_id の 2 回目描画ではテクスチャ転送をしないこと"
        );
    }

    #[test]
    fn p9d_gpu_004_high_bit_fallback_supports_16bit_boundary() {
        let input = 65535_u16.to_le_bytes();
        assert_eq!(high_bit_plane_to8(&input, 16, false), vec![255]);
    }
}
