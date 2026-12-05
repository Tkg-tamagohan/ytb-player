use crate::model::Yuv420Frame;

/// 映像の YUV 変換行列。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvColorSpace {
    Bt601,
    Bt709,
    Bt2020,
}

/// 映像の量子化レンジ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoColorRange {
    Limited,
    Full,
}

/// 映像の電気光学伝達関数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrTransfer {
    Sdr,
    Pq,
    Hlg,
}

/// HDR→SDR トーンマッピング方式。mpv が受理する 9 方式に合わせる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToneMapping {
    Clip,
    Mobius,
    Reinhard,
    Hable,
    Gamma,
    Linear,
    Spline,
    Bt2390,
    Bt2446a,
}

impl ToneMapping {
    pub const ALL: [Self; 9] = [
        Self::Clip,
        Self::Mobius,
        Self::Reinhard,
        Self::Hable,
        Self::Gamma,
        Self::Linear,
        Self::Spline,
        Self::Bt2390,
        Self::Bt2446a,
    ];

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "clip" => Some(Self::Clip),
            "mobius" => Some(Self::Mobius),
            "reinhard" => Some(Self::Reinhard),
            "hable" => Some(Self::Hable),
            "gamma" => Some(Self::Gamma),
            "linear" => Some(Self::Linear),
            "spline" => Some(Self::Spline),
            "bt.2390" | "bt2390" => Some(Self::Bt2390),
            "bt.2446a" | "bt2446a" => Some(Self::Bt2446a),
            _ => None,
        }
    }

    pub fn as_mpv_name(self) -> &'static str {
        match self {
            Self::Clip => "clip",
            Self::Mobius => "mobius",
            Self::Reinhard => "reinhard",
            Self::Hable => "hable",
            Self::Gamma => "gamma",
            Self::Linear => "linear",
            Self::Spline => "spline",
            Self::Bt2390 => "bt.2390",
            Self::Bt2446a => "bt.2446a",
        }
    }

    pub fn shader_kind(self) -> u32 {
        match self {
            Self::Clip => 0,
            Self::Mobius => 1,
            Self::Reinhard => 2,
            Self::Hable => 3,
            Self::Gamma => 4,
            Self::Linear => 5,
            Self::Spline => 6,
            Self::Bt2390 => 7,
            Self::Bt2446a => 8,
        }
    }
}

/// FFmpeg と decoded frame side data から解釈した色メタデータ。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoColorMetadata {
    pub color_space: YuvColorSpace,
    pub range: VideoColorRange,
    pub transfer: HdrTransfer,
    pub bt2020_primaries: bool,
    pub mastering_max_luminance: Option<f64>,
    pub max_cll: Option<u32>,
    pub max_fall: Option<u32>,
}

impl Default for VideoColorMetadata {
    fn default() -> Self {
        Self {
            color_space: YuvColorSpace::Bt601,
            range: VideoColorRange::Limited,
            transfer: HdrTransfer::Sdr,
            bt2020_primaries: false,
            mastering_max_luminance: None,
            max_cll: None,
            max_fall: None,
        }
    }
}

impl VideoColorMetadata {
    pub fn is_hdr(&self) -> bool {
        self.transfer != HdrTransfer::Sdr
    }

    pub fn matrix_kind(&self) -> u32 {
        match self.color_space {
            YuvColorSpace::Bt601 => 0,
            YuvColorSpace::Bt709 => 1,
            YuvColorSpace::Bt2020 => 2,
        }
    }

    pub fn transfer_kind(&self) -> u32 {
        match self.transfer {
            HdrTransfer::Sdr => 0,
            HdrTransfer::Pq => 1,
            HdrTransfer::Hlg => 2,
        }
    }

    pub fn metadata_peak_nits(&self) -> Option<f64> {
        if let Some(max_cll) = self.max_cll.filter(|value| *value > 0) {
            return Some(f64::from(max_cll));
        }
        self.mastering_max_luminance
            .filter(|value| value.is_finite() && *value > 0.0)
    }

    pub fn merge_side_data(
        &mut self,
        mastering_max_luminance: Option<f64>,
        max_cll: Option<u32>,
        max_fall: Option<u32>,
    ) {
        if mastering_max_luminance.is_some() {
            self.mastering_max_luminance = mastering_max_luminance;
        }
        if max_cll.is_some() {
            self.max_cll = max_cll;
        }
        if max_fall.is_some() {
            self.max_fall = max_fall;
        }
    }
}

/// 正規化輝度符号（0.0〜1.0）を映像 range と量子化 bit 深度に従って展開する。
pub fn normalized_luma(y: f64, range: VideoColorRange, bit_depth: u8) -> f64 {
    match range {
        VideoColorRange::Full => y,
        VideoColorRange::Limited => {
            let bit_depth = bit_depth.clamp(8, 16);
            let quantum = 2_f64.powi(i32::from(bit_depth) - 8);
            let max_code = 2_f64.powi(i32::from(bit_depth)) - 1.0;
            let black = 16.0 * quantum / max_code;
            let white = 235.0 * quantum / max_code;
            ((y - black) / (white - black)).clamp(0.0, 1.0)
        }
    }
}

/// PQ の逆伝達関数で絶対輝度 cd/m^2 を返す。
pub fn pq_eotf_nits(encoded: f64) -> f64 {
    let encoded = encoded.clamp(0.0, 1.0);
    let m1 = 0.159_301_757_812_5;
    let m2 = 78.843_75;
    let c1 = 0.835_937_5;
    let c2 = 18.851_562_5;
    let c3 = 18.687_5;
    let powered = encoded.powf(1.0 / m2);
    let numerator = (powered - c1).max(0.0);
    let denominator = (c2 - c3 * powered).max(1e-9);
    (numerator / denominator).powf(1.0 / m1) * 10_000.0
}

/// HLG の逆 OETF を返す。1.0 はシーン基準白相当とする。
pub fn hlg_inverse_oetf(encoded: f64) -> f64 {
    let encoded = encoded.clamp(0.0, 1.0);
    let a = 0.178_832_77;
    let b = 0.284_668_92;
    let c = 0.559_910_73;
    if encoded <= 0.5 {
        encoded * encoded / 3.0
    } else {
        ((encoded - c) / a).exp() / 12.0 + b / 12.0
    }
}

/// decode 済み Y 平面から HDR 入力の実測ピーク輝度を求める。
pub fn measure_peak_nits(frame: &Yuv420Frame, metadata: &VideoColorMetadata) -> Option<f64> {
    if !metadata.is_hdr() {
        return None;
    }
    let normalized_max = frame.max_normalized_sample(&frame.y)?;
    let encoded = normalized_luma(normalized_max, metadata.range, frame.bit_depth);
    match metadata.transfer {
        HdrTransfer::Sdr => None,
        HdrTransfer::Pq => Some(pq_eotf_nits(encoded)),
        HdrTransfer::Hlg => Some(hlg_inverse_oetf(encoded) * 1000.0),
    }
}

/// surface の HDR 出力選択。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrSurfaceOutput {
    Pq,
    Hlg,
    ExtendedSrgbLinear,
}

impl HdrSurfaceOutput {
    pub fn shader_kind(self) -> u32 {
        match self {
            Self::Pq => 2,
            Self::Hlg => 3,
            Self::ExtendedSrgbLinear => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdrSurfaceSelection {
    pub format: wgpu::TextureFormat,
    pub color_space: wgpu::SurfaceColorSpace,
    pub output: HdrSurfaceOutput,
}

/// transfer に合う HDR surface を選ぶ。使えない環境では None を返し、呼び出し側は SDR 変換へ退避する。
pub fn select_hdr_surface(
    capabilities: &wgpu::SurfaceCapabilities,
    transfer: HdrTransfer,
) -> Option<HdrSurfaceSelection> {
    let (preferred, output) = match transfer {
        HdrTransfer::Sdr => return None,
        HdrTransfer::Pq => (wgpu::SurfaceColorSpace::Bt2100Pq, HdrSurfaceOutput::Pq),
        HdrTransfer::Hlg => (wgpu::SurfaceColorSpace::Bt2100Hlg, HdrSurfaceOutput::Hlg),
    };
    let preferred_spaces = preferred.to_color_spaces()?;
    if let Some(entry) = capabilities
        .format_capabilities
        .iter()
        .find(|entry| entry.color_spaces.contains(preferred_spaces))
    {
        return Some(HdrSurfaceSelection {
            format: entry.format,
            color_space: preferred,
            output,
        });
    }
    let linear = wgpu::SurfaceColorSpace::ExtendedSrgbLinear;
    let linear_spaces = linear.to_color_spaces()?;
    capabilities
        .format_capabilities
        .iter()
        .find(|entry| entry.color_spaces.contains(linear_spaces))
        .map(|entry| HdrSurfaceSelection {
            format: entry.format,
            color_space: linear,
            output: HdrSurfaceOutput::ExtendedSrgbLinear,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_mapping_names_are_mpv_compatible() {
        for tone_mapping in ToneMapping::ALL {
            assert_eq!(
                ToneMapping::parse(tone_mapping.as_mpv_name()),
                Some(tone_mapping)
            );
        }
        assert_eq!(ToneMapping::parse("bt2390"), Some(ToneMapping::Bt2390));
        assert_eq!(ToneMapping::parse("bt2446a"), Some(ToneMapping::Bt2446a));
        assert_eq!(ToneMapping::Bt2446a.as_mpv_name(), "bt.2446a");
    }

    #[test]
    fn pq_peak_measurement_interprets_limited_range() {
        let frame = Yuv420Frame {
            width: 2,
            height: 2,
            bit_depth: 8,
            sar_num: 1,
            sar_den: 1,
            y: vec![235, 128, 128, 128],
            u: vec![128],
            v: vec![128],
        };
        let metadata = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        };
        let peak = measure_peak_nits(&frame, &metadata).unwrap();
        assert!(peak > 9000.0, "peak={peak}");
    }

    #[test]
    fn hlg_peak_measurement_is_finite() {
        let frame = Yuv420Frame {
            width: 2,
            height: 2,
            bit_depth: 8,
            sar_num: 1,
            sar_den: 1,
            y: vec![235, 128, 128, 128],
            u: vec![128],
            v: vec![128],
        };
        let metadata = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Hlg,
            ..VideoColorMetadata::default()
        };
        let peak = measure_peak_nits(&frame, &metadata).unwrap();
        assert!(peak.is_finite() && peak > 0.0, "peak={peak}");
    }

    #[test]
    fn p8_hw_010_10bit_limited_white_reaches_pq_peak() {
        let code = 940_u16 << 6;
        let frame = Yuv420Frame {
            width: 2,
            height: 2,
            bit_depth: 10,
            sar_num: 1,
            sar_den: 1,
            y: code.to_le_bytes().repeat(4),
            u: vec![0, 128],
            v: vec![0, 128],
        };
        let metadata = VideoColorMetadata {
            color_space: YuvColorSpace::Bt2020,
            transfer: HdrTransfer::Pq,
            ..VideoColorMetadata::default()
        };
        let peak = measure_peak_nits(&frame, &metadata).unwrap();
        assert!(
            (9900.0..=10_000.0).contains(&peak),
            "10bit limited range の基準白を約 10000 nit として測定すること: {peak}"
        );
    }

    #[test]
    fn metadata_peak_prefers_content_light_level() {
        let metadata = VideoColorMetadata {
            transfer: HdrTransfer::Pq,
            mastering_max_luminance: Some(4000.0),
            max_cll: Some(1200),
            ..VideoColorMetadata::default()
        };
        assert_eq!(metadata.metadata_peak_nits(), Some(1200.0));
    }
}
