use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ffmpeg::format::Pixel;
use ffmpeg::media::Type;
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::demux::{
    open_media_input, open_media_input_with_cancel, DemuxEvent, DemuxPacketStream, DemuxStreamInfo,
    SharedPacketDemuxer, DEFAULT_DEMUXER_MAX_BYTES,
};
use crate::error::YtbError;
use crate::hdr::{
    measure_peak_nits, HdrTransfer, VideoColorMetadata, VideoColorRange, YuvColorSpace,
};
use crate::model::{
    normalized_sample_aspect_ratio, select_due_frame, FrameCache, HwDecodeMode, MediaInput,
    TimedYuv420Frame, VideoParams, Yuv420Frame, Yuv420PlaneLayout,
};

const VIDEO_QUEUE_CAPACITY: usize = 8;
/// 逆コマ送りフレームキャッシュの既定総バイト数上限（16 MiB）。
/// `--demuxer-max-back-bytes` 未指定時は mpv 同様の既定値へ合わせる。
pub const FRAME_CACHE_CAPACITY_BYTES: usize = 16 * 1024 * 1024;
const AV_TIME_BASE_SECONDS: f64 = 1_000_000.0;

#[cfg(test)]
fn seek_timestamp_seconds(
    seconds: f64,
    time_base: ffmpeg::Rational,
    stream_start_time: i64,
) -> i64 {
    let start_seconds = if stream_start_time == ffmpeg::ffi::AV_NOPTS_VALUE {
        0.0
    } else {
        stream_start_time as f64 * f64::from(time_base)
    };
    ((seconds + start_seconds).max(0.0) * AV_TIME_BASE_SECONDS) as i64
}

/// 入力ファイルから最初の映像フレームを YUV420P として取り出す。
/// Phase 0 では生成テスト映像で使う 8bit YUV420P だけを対象にする。
pub fn decode_first_yuv420_frame(path: &Path) -> Result<Yuv420Frame, YtbError> {
    ffmpeg::init()?;
    let mut ictx = ffmpeg::format::input(path)?;
    let input = ictx
        .streams()
        .best(Type::Video)
        .ok_or(ffmpeg::Error::StreamNotFound)?;
    let video_stream_index = input.index();
    let context_decoder = ffmpeg::codec::context::Context::from_parameters(input.parameters())?;
    let mut decoder = context_decoder.decoder().video()?;
    let stream_sar = probed_sample_aspect_ratio(&input, &decoder);

    for (stream, packet) in ictx.packets() {
        if stream.index() != video_stream_index {
            continue;
        }
        decoder.send_packet(&packet)?;
        if let Some(frame) = receive_first_frame(&mut decoder)? {
            return frame_from_video(&frame, stream_sar);
        }
    }
    decoder.send_eof()?;
    if let Some(frame) = receive_first_frame(&mut decoder)? {
        return frame_from_video(&frame, stream_sar);
    }
    Err(YtbError::Ffmpeg(format!(
        "映像フレームを取得できませんでした: {}",
        path.display()
    )))
}

fn receive_first_frame(decoder: &mut ffmpeg::decoder::Video) -> Result<Option<Video>, YtbError> {
    let mut decoded = Video::empty();
    match decoder.receive_frame(&mut decoded) {
        Ok(()) => Ok(Some(decoded)),
        Err(ffmpeg::Error::Eof) => Ok(None),
        Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn frame_from_video(frame: &Video, fallback_sar: (u32, u32)) -> Result<Yuv420Frame, YtbError> {
    let mut scaler_state = None;
    convert_frame_to_yuv420(frame, &mut scaler_state, fallback_sar)
}

fn sample_aspect_ratio(value: ffmpeg::Rational) -> (u32, u32) {
    let numerator = u32::try_from(value.numerator()).unwrap_or(0);
    let denominator = u32::try_from(value.denominator()).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

fn stream_sample_aspect_ratio(stream: &ffmpeg::format::stream::Stream<'_>) -> (u32, u32) {
    let value = unsafe { (*stream.as_ptr()).sample_aspect_ratio };
    let numerator = u32::try_from(value.num).unwrap_or(0);
    let denominator = u32::try_from(value.den).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

fn codec_parameters_sample_aspect_ratio(parameters: &ffmpeg::codec::Parameters) -> (u32, u32) {
    // ffmpeg-next は codecpar の sample_aspect_ratio を公開しないため、
    // demuxer が保持する AVCodecParameters から直接読む。
    let value = unsafe { (*parameters.as_ptr()).sample_aspect_ratio };
    let numerator = u32::try_from(value.num).unwrap_or(0);
    let denominator = u32::try_from(value.den).unwrap_or(0);
    normalized_sample_aspect_ratio(numerator, denominator)
}

fn probed_sample_aspect_ratio(
    stream: &ffmpeg::format::stream::Stream<'_>,
    decoder: &ffmpeg::decoder::Video,
) -> (u32, u32) {
    match stream_sample_aspect_ratio(stream) {
        (1, 1) => match codec_parameters_sample_aspect_ratio(&stream.parameters()) {
            (1, 1) => sample_aspect_ratio(decoder.aspect_ratio()),
            sar => sar,
        },
        sar => sar,
    }
}

fn effective_frame_sample_aspect_ratio(frame: &Video, fallback_sar: (u32, u32)) -> (u32, u32) {
    let frame_sar = sample_aspect_ratio(frame.aspect_ratio());
    if fallback_sar == (1, 1) {
        frame_sar
    } else {
        fallback_sar
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Yuv420OutputFormat {
    pixel: Pixel,
    bit_depth: u8,
    plane_layout: Yuv420PlaneLayout,
    high_bit_upper_aligned: bool,
}

fn copy_yuv420_frame(
    frame: &Video,
    output: Yuv420OutputFormat,
    fallback_sar: (u32, u32),
) -> Result<Yuv420Frame, YtbError> {
    let width = frame.width();
    let height = frame.height();
    let (sar_num, sar_den) = effective_frame_sample_aspect_ratio(frame, fallback_sar);
    let y = copy_plane(frame, 0, width, height, output.bit_depth, 1);
    let result = match output.plane_layout {
        Yuv420PlaneLayout::Planar3 => Yuv420Frame::new_planar(
            width,
            height,
            output.bit_depth,
            sar_num,
            sar_den,
            output.high_bit_upper_aligned,
            y,
            copy_plane(
                frame,
                1,
                width.div_ceil(2),
                height.div_ceil(2),
                output.bit_depth,
                1,
            ),
            copy_plane(
                frame,
                2,
                width.div_ceil(2),
                height.div_ceil(2),
                output.bit_depth,
                1,
            ),
        ),
        Yuv420PlaneLayout::SemiPlanar2 => Yuv420Frame::new_semi_planar(
            width,
            height,
            output.bit_depth,
            sar_num,
            sar_den,
            output.high_bit_upper_aligned,
            y,
            copy_plane(
                frame,
                1,
                width.div_ceil(2),
                height.div_ceil(2),
                output.bit_depth,
                2,
            ),
        ),
    };
    result.validate()?;
    Ok(result)
}

fn copy_plane(
    frame: &Video,
    plane: usize,
    width: u32,
    height: u32,
    bit_depth: u8,
    components: usize,
) -> Vec<u8> {
    let stride = frame.stride(plane);
    let bytes_per_sample = if bit_depth > 8 { 2 } else { 1 };
    let row_len = width as usize * bytes_per_sample * components;
    let mut output = Vec::with_capacity(row_len * height as usize);
    let data = frame.data(plane);
    for row in 0..height as usize {
        let start = row * stride;
        output.extend_from_slice(&data[start..start + row_len]);
    }
    output
}

fn yuv420_output_format(source: Pixel) -> Yuv420OutputFormat {
    let planar = |pixel, bit_depth| Yuv420OutputFormat {
        pixel,
        bit_depth,
        plane_layout: Yuv420PlaneLayout::Planar3,
        high_bit_upper_aligned: false,
    };
    match source {
        Pixel::NV12 => Yuv420OutputFormat {
            pixel: Pixel::NV12,
            bit_depth: 8,
            plane_layout: Yuv420PlaneLayout::SemiPlanar2,
            high_bit_upper_aligned: false,
        },
        Pixel::P010LE | Pixel::P010BE => Yuv420OutputFormat {
            pixel: Pixel::P010LE,
            bit_depth: 10,
            plane_layout: Yuv420PlaneLayout::SemiPlanar2,
            high_bit_upper_aligned: true,
        },
        Pixel::YUV420P9LE | Pixel::YUV420P9BE => planar(Pixel::YUV420P9LE, 9),
        Pixel::YUV420P10LE | Pixel::YUV420P10BE => planar(Pixel::YUV420P10LE, 10),
        Pixel::YUV420P12LE | Pixel::YUV420P12BE => planar(Pixel::YUV420P12LE, 12),
        Pixel::YUV420P14LE | Pixel::YUV420P14BE => planar(Pixel::YUV420P14LE, 14),
        Pixel::YUV420P16LE | Pixel::YUV420P16BE => planar(Pixel::YUV420P16LE, 16),
        _ => planar(Pixel::YUV420P, 8),
    }
}

/// 映像ストリームの基本情報。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoStreamProbe {
    pub params: VideoParams,
    pub duration_seconds: f64,
    pub color_metadata: VideoColorMetadata,
}

/// ローカル映像ファイルの寸法、fps、長さを調べる。
pub fn probe_video_file(path: &Path) -> Result<VideoStreamProbe, YtbError> {
    probe_video_input(&MediaInput::local(path))
}

/// 映像入力の寸法、fps、長さを調べる。
pub fn probe_video_input(input: &MediaInput) -> Result<VideoStreamProbe, YtbError> {
    probe_video_input_with_cancel(input, None)
}

pub fn probe_video_input_with_cancel(
    input: &MediaInput,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<VideoStreamProbe, YtbError> {
    ffmpeg::init()?;
    let ictx = match cancel {
        Some(cancel) => open_media_input_with_cancel(input, cancel)?,
        None => open_media_input(input)?,
    };
    let input = ictx
        .streams()
        .best(Type::Video)
        .ok_or(ffmpeg::Error::StreamNotFound)?;
    let stream_duration = input.duration();
    let time_base = input.time_base();
    let rate = input.avg_frame_rate();
    let fallback_rate = input.rate();
    let context_decoder = ffmpeg::codec::context::Context::from_parameters(input.parameters())?;
    let decoder = context_decoder.decoder().video()?;
    let fps =
        rational_seconds_per_frame(rate).or_else(|| rational_seconds_per_frame(fallback_rate));
    let duration = if ictx.duration() > 0 {
        ictx.duration() as f64 / AV_TIME_BASE_SECONDS
    } else if stream_duration > 0 {
        stream_duration as f64 * f64::from(time_base)
    } else {
        0.0
    };
    let (sar_num, sar_den) = probed_sample_aspect_ratio(&input, &decoder);
    Ok(VideoStreamProbe {
        params: VideoParams {
            width: decoder.width(),
            height: decoder.height(),
            fps: fps.unwrap_or(30.0),
            sar_num,
            sar_den,
        },
        duration_seconds: duration,
        color_metadata: color_metadata_from_decoder(&decoder),
    })
}

fn color_metadata_from_decoder(decoder: &ffmpeg::decoder::Video) -> VideoColorMetadata {
    color_metadata_from_parts(
        decoder.color_space(),
        decoder.color_range(),
        decoder.color_primaries(),
        decoder.color_transfer_characteristic(),
    )
}

fn color_metadata_from_frame(frame: &Video, base: VideoColorMetadata) -> VideoColorMetadata {
    use ffmpeg::util::color::{Primaries, Range, Space, TransferCharacteristic};
    let mut metadata = base;
    match frame.color_space() {
        Space::Unspecified => {}
        Space::BT709 => metadata.color_space = YuvColorSpace::Bt709,
        Space::BT2020NCL | Space::BT2020CL => metadata.color_space = YuvColorSpace::Bt2020,
        _ => metadata.color_space = YuvColorSpace::Bt601,
    }
    match frame.color_range() {
        Range::Unspecified => {}
        Range::JPEG => metadata.range = VideoColorRange::Full,
        _ => metadata.range = VideoColorRange::Limited,
    }
    match frame.color_primaries() {
        Primaries::Unspecified => {}
        Primaries::BT2020 => metadata.bt2020_primaries = true,
        _ => metadata.bt2020_primaries = false,
    }
    match frame.color_transfer_characteristic() {
        TransferCharacteristic::Unspecified => {}
        TransferCharacteristic::SMPTE2084 => metadata.transfer = HdrTransfer::Pq,
        TransferCharacteristic::ARIB_STD_B67 => metadata.transfer = HdrTransfer::Hlg,
        _ => metadata.transfer = HdrTransfer::Sdr,
    }
    metadata
}

fn color_metadata_from_parts(
    color_space: ffmpeg::util::color::Space,
    color_range: ffmpeg::util::color::Range,
    primaries: ffmpeg::util::color::Primaries,
    transfer: ffmpeg::util::color::TransferCharacteristic,
) -> VideoColorMetadata {
    use ffmpeg::util::color::{Primaries, Range, Space, TransferCharacteristic};
    VideoColorMetadata {
        color_space: match color_space {
            Space::BT709 => YuvColorSpace::Bt709,
            Space::BT2020NCL | Space::BT2020CL => YuvColorSpace::Bt2020,
            _ => YuvColorSpace::Bt601,
        },
        range: match color_range {
            Range::JPEG => VideoColorRange::Full,
            _ => VideoColorRange::Limited,
        },
        transfer: match transfer {
            TransferCharacteristic::SMPTE2084 => HdrTransfer::Pq,
            TransferCharacteristic::ARIB_STD_B67 => HdrTransfer::Hlg,
            _ => HdrTransfer::Sdr,
        },
        bt2020_primaries: primaries == Primaries::BT2020,
        mastering_max_luminance: None,
        max_cll: None,
        max_fall: None,
    }
}

fn read_ne_i32(data: &[u8], offset: usize) -> Option<i32> {
    data.get(offset..offset + 4)
        .map(|bytes| i32::from_ne_bytes(bytes.try_into().expect("4 bytes")))
}

fn read_ne_u32(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_ne_bytes(bytes.try_into().expect("4 bytes")))
}

fn read_rational_f64(data: &[u8], offset: usize) -> Option<f64> {
    let numerator = read_ne_i32(data, offset)?;
    let denominator = read_ne_i32(data, offset + 4)?;
    (denominator != 0).then_some(f64::from(numerator) / f64::from(denominator))
}

fn frame_hdr_side_data(frame: &Video) -> (Option<f64>, Option<u32>, Option<u32>) {
    use ffmpeg::util::frame::side_data::Type;
    let mastering = frame
        .side_data(Type::MasteringDisplayMetadata)
        .and_then(|side_data| {
            let data = side_data.data();
            let has_luminance = read_ne_i32(data, 84)? != 0;
            has_luminance.then(|| read_rational_f64(data, 72)).flatten()
        });
    let mut max_cll = None;
    let mut max_fall = None;
    if let Some(side_data) = frame.side_data(Type::ContentLightLevel) {
        max_cll = read_ne_u32(side_data.data(), 0);
        max_fall = read_ne_u32(side_data.data(), 4);
    }
    (mastering, max_cll, max_fall)
}

fn rational_seconds_per_frame(rate: ffmpeg::Rational) -> Option<f64> {
    if rate.denominator() == 0 || rate.numerator() <= 0 {
        return None;
    }
    let fps = f64::from(rate.numerator()) / f64::from(rate.denominator());
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HardwareCopyBackend {
    D3d11va,
    Nvdec,
    Vulkan,
    Vaapi,
}

impl HardwareCopyBackend {
    fn device_type(self) -> ffmpeg::ffi::AVHWDeviceType {
        match self {
            Self::D3d11va => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            Self::Nvdec => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            Self::Vulkan => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
            Self::Vaapi => ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::D3d11va => "d3d11va-copy",
            Self::Nvdec => "nvdec-copy",
            Self::Vulkan => "vulkan-copy",
            Self::Vaapi => "vaapi-copy",
        }
    }
}

fn hardware_candidates(mode: HwDecodeMode) -> Vec<HardwareCopyBackend> {
    match mode {
        HwDecodeMode::Auto | HwDecodeMode::AutoCopy | HwDecodeMode::AutoSafe => {
            #[cfg(target_os = "linux")]
            {
                vec![
                    HardwareCopyBackend::Vaapi,
                    HardwareCopyBackend::Vulkan,
                    HardwareCopyBackend::Nvdec,
                ]
            }
            #[cfg(not(target_os = "linux"))]
            {
                vec![
                    HardwareCopyBackend::D3d11va,
                    HardwareCopyBackend::Nvdec,
                    HardwareCopyBackend::Vulkan,
                ]
            }
        }
        HwDecodeMode::D3d11vaCopy => vec![HardwareCopyBackend::D3d11va],
        HwDecodeMode::NvdecCopy => vec![HardwareCopyBackend::Nvdec],
        HwDecodeMode::VulkanCopy => vec![HardwareCopyBackend::Vulkan],
        HwDecodeMode::VaapiCopy => vec![HardwareCopyBackend::Vaapi],
        HwDecodeMode::No | HwDecodeMode::ZeroCopyExperimental => vec![],
    }
}

fn software_decoder_thread_count() -> usize {
    thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(2)
        .clamp(2, 8)
}

fn configure_software_decoder_threading(context: &mut ffmpeg::codec::context::Context) {
    context.set_threading(ffmpeg::codec::threading::Config {
        kind: ffmpeg::codec::threading::Type::Frame,
        count: software_decoder_thread_count(),
    });
    unsafe {
        // ffmpeg-next の threading::Type は単一種別だけを表現できるため、
        // Frame 並列を設定した後に Slice 並列ビットを直接追加する。
        (*context.as_mut_ptr()).thread_type =
            ffmpeg::ffi::FF_THREAD_FRAME | ffmpeg::ffi::FF_THREAD_SLICE;
    }
}

unsafe extern "C" fn hardware_get_format(
    context: *mut ffmpeg::ffi::AVCodecContext,
    formats: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    unsafe {
        if context.is_null() || formats.is_null() {
            return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        }
        let opaque = (*context).opaque;
        if opaque.is_null() {
            return ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        }
        // opaque には実ポインタではなく pixel format 値 + 1 を格納する。
        // FFmpeg は opaque を透過的にコールバックへ返すだけで dereference しない。
        let desired_value = opaque as usize - 1;
        let mut current = formats;
        while *current != ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *current as i32 as usize == desired_value {
                return *current;
            }
            current = current.add(1);
        }
        // hwaccel 側がプロファイルや解像度を拒否した再交渉では、desired が
        // 候補から外れる。NONE を返すと decode 全体が失敗するため、FFmpeg の
        // 既定選択へ委ねて同じ decoder context のソフトウェア経路へ退避する。
        ffmpeg::ffi::avcodec_default_get_format(context, formats)
    }
}

fn hardware_pixel_format(
    codec: ffmpeg::Codec,
    device_type: ffmpeg::ffi::AVHWDeviceType,
) -> Option<ffmpeg::ffi::AVPixelFormat> {
    unsafe {
        let mut index = 0;
        loop {
            let config = ffmpeg::ffi::avcodec_get_hw_config(codec.as_ptr(), index);
            if config.is_null() {
                return None;
            }
            let config = &*config;
            if config.device_type == device_type
                && config.methods & ffmpeg::ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
            {
                return Some(config.pix_fmt);
            }
            index += 1;
        }
    }
}

fn find_hardware_decoder(
    codec_id: ffmpeg::codec::Id,
    device_type: ffmpeg::ffi::AVHWDeviceType,
) -> Option<(ffmpeg::Codec, ffmpeg::ffi::AVPixelFormat)> {
    unsafe {
        let wanted_id: ffmpeg::ffi::AVCodecID = codec_id.into();
        let mut opaque = std::ptr::null_mut();
        loop {
            let codec_ptr = ffmpeg::ffi::av_codec_iterate(&mut opaque);
            if codec_ptr.is_null() {
                return None;
            }
            if ffmpeg::ffi::av_codec_is_decoder(codec_ptr) == 0 || (*codec_ptr).id != wanted_id {
                continue;
            }
            let codec = ffmpeg::Codec::wrap(codec_ptr);
            if let Some(pixel_format) = hardware_pixel_format(codec, device_type) {
                return Some((codec, pixel_format));
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn vaapi_runtime_libraries_present() -> bool {
    const LIB_DIRS: &[&str] = &[
        "/lib",
        "/usr/lib",
        "/lib64",
        "/usr/lib64",
        "/lib/x86_64-linux-gnu",
        "/usr/lib/x86_64-linux-gnu",
        "/lib/aarch64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
    ];
    let has_library = |name: &str| {
        LIB_DIRS
            .iter()
            .any(|dir| std::path::Path::new(dir).join(name).exists())
    };
    has_library("libva.so.2") && has_library("libva-drm.so.2")
}

#[cfg(not(target_os = "linux"))]
fn vaapi_runtime_libraries_present() -> bool {
    true
}

fn open_hardware_decoder(
    parameters: ffmpeg::codec::Parameters,
    backend: HardwareCopyBackend,
) -> Result<ffmpeg::decoder::Video, YtbError> {
    if matches!(backend, HardwareCopyBackend::Vaapi) && !vaapi_runtime_libraries_present() {
        return Err(YtbError::Ffmpeg(
            "vaapi-copy に必要な libva/libva-drm が見つかりません".to_string(),
        ));
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    let Some((codec, pixel_format)) = find_hardware_decoder(context.id(), backend.device_type())
    else {
        return Err(YtbError::Ffmpeg(format!(
            "{} に対応する decoder hwaccel が見つかりません",
            backend.name()
        )));
    };
    unsafe {
        let context_ptr = context.as_mut_ptr();
        let mut device_context = std::ptr::null_mut();
        let result = ffmpeg::ffi::av_hwdevice_ctx_create(
            &mut device_context,
            backend.device_type(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        );
        if result < 0 || device_context.is_null() {
            return Err(ffmpeg::Error::from(result).into());
        }
        (*context_ptr).hw_device_ctx = device_context;
        // codec open 後も FFmpeg 側が参照するコールバック状態。FFmpeg は opaque を
        // dereference せず get_format へ返すだけなので、小さな列挙値を +1 した整数として
        // 格納し、decoder 再オープンごとのヒープリークを避ける。
        (*context_ptr).opaque = (pixel_format as i32 as usize + 1) as *mut std::ffi::c_void;
        (*context_ptr).get_format = Some(hardware_get_format);
    }
    context
        .decoder()
        .open_as(codec)?
        .video()
        .map_err(Into::into)
}

fn open_video_decoder(
    parameters: ffmpeg::codec::Parameters,
    mode: HwDecodeMode,
) -> Result<(ffmpeg::decoder::Video, bool), YtbError> {
    for backend in hardware_candidates(mode) {
        match open_hardware_decoder(parameters.clone(), backend) {
            Ok(decoder) => {
                eprintln!("hwdec-copy backend enabled: {}", backend.name());
                return Ok((decoder, true));
            }
            Err(error) => {
                eprintln!(
                    "hwdec-copy backend disabled after initialization failure: {}: {}",
                    backend.name(),
                    error
                );
            }
        }
    }
    if mode == HwDecodeMode::ZeroCopyExperimental {
        eprintln!("zero-copy hwdec is a separate experiment; using software decode");
    }
    let mut context = ffmpeg::codec::context::Context::from_parameters(parameters)?;
    configure_software_decoder_threading(&mut context);
    let decoder = context.decoder().video()?;
    Ok((decoder, false))
}

type FrameArrivalNotify = Arc<dyn Fn() + Send + Sync>;

/// decode 済み映像フレームの有界キューと EOF 状態。
pub struct VideoPlaybackShared {
    queue: Mutex<VecDeque<TimedYuv420Frame>>,
    queue_bytes: AtomicU64,
    queue_capacity_bytes: usize,
    params: VideoParams,
    eof_reached: AtomicBool,
    dropped_frames: AtomicU64,
    error: Mutex<Option<String>>,
    frame_cache: Mutex<FrameCache>,
    step_frame: Mutex<Option<TimedYuv420Frame>>,
    last_presented: Mutex<Option<TimedYuv420Frame>>,
    color_metadata: Mutex<VideoColorMetadata>,
    decode_write: Mutex<u64>,
    hdr_compute_peak: AtomicBool,
    frame_arrival_notify: Mutex<Option<FrameArrivalNotify>>,
}

impl VideoPlaybackShared {
    #[cfg(test)]
    fn new(params: VideoParams, color_metadata: VideoColorMetadata) -> Self {
        Self::with_cache_capacity(params, color_metadata, FRAME_CACHE_CAPACITY_BYTES)
    }

    #[cfg(test)]
    fn with_cache_capacity(
        params: VideoParams,
        color_metadata: VideoColorMetadata,
        cache_capacity_bytes: usize,
    ) -> Self {
        Self::with_frame_capacities(
            params,
            color_metadata,
            cache_capacity_bytes,
            DEFAULT_DEMUXER_MAX_BYTES,
        )
    }

    fn with_frame_capacities(
        params: VideoParams,
        color_metadata: VideoColorMetadata,
        cache_capacity_bytes: usize,
        queue_capacity_bytes: usize,
    ) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            queue_bytes: AtomicU64::new(0),
            queue_capacity_bytes: queue_capacity_bytes.max(1),
            params,
            eof_reached: AtomicBool::new(false),
            dropped_frames: AtomicU64::new(0),
            error: Mutex::new(None),
            frame_cache: Mutex::new(FrameCache::new(cache_capacity_bytes)),
            step_frame: Mutex::new(None),
            last_presented: Mutex::new(None),
            color_metadata: Mutex::new(color_metadata),
            decode_write: Mutex::new(0),
            hdr_compute_peak: AtomicBool::new(false),
            frame_arrival_notify: Mutex::new(None),
        }
    }

    pub fn color_metadata(&self) -> VideoColorMetadata {
        *self
            .color_metadata
            .lock()
            .expect("video color metadata poisoned")
    }

    pub fn ensure_measured_peak_nits(&self, frame: &TimedYuv420Frame) -> Option<f64> {
        if self.hdr_compute_peak() {
            let metadata = self.color_metadata();
            return frame
                .measured_peak_nits_or_compute(|| measure_peak_nits(&frame.frame, &metadata));
        }
        frame.measured_peak_nits()
    }

    pub fn measured_peak_nits(&self) -> Option<f64> {
        if let Some(frame) = self
            .step_frame
            .lock()
            .expect("step frame poisoned")
            .as_ref()
        {
            return self.ensure_measured_peak_nits(frame);
        }
        if let Some(frame) = self
            .last_presented
            .lock()
            .expect("last presented poisoned")
            .as_ref()
        {
            return self.ensure_measured_peak_nits(frame);
        }
        None
    }

    pub fn set_hdr_compute_peak(&self, enabled: bool) {
        self.hdr_compute_peak.store(enabled, Ordering::Release);
    }

    pub fn hdr_compute_peak(&self) -> bool {
        self.hdr_compute_peak.load(Ordering::Acquire)
    }

    pub fn set_frame_arrival_notify(&self, callback: Option<FrameArrivalNotify>) {
        *self
            .frame_arrival_notify
            .lock()
            .expect("frame arrival notify poisoned") = callback;
    }

    fn notify_frame_arrival(&self) {
        let callback = self
            .frame_arrival_notify
            .lock()
            .expect("frame arrival notify poisoned")
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// 表示対象になったフレームだけ HDR ピークを遅延計測し、clone 間キャッシュへ保存する。
    fn prepare_display_frame(&self, frame: TimedYuv420Frame) -> TimedYuv420Frame {
        if self.hdr_compute_peak() {
            let metadata = self.color_metadata();
            frame.measured_peak_nits_or_compute(|| measure_peak_nits(&frame.frame, &metadata));
        }
        frame
    }

    fn update_color_metadata(&self, metadata: VideoColorMetadata) {
        *self
            .color_metadata
            .lock()
            .expect("video color metadata poisoned") = metadata;
    }

    fn decode_generation(&self) -> u64 {
        *self
            .decode_write
            .lock()
            .expect("decode write generation poisoned")
    }

    fn block_decode_generation(&self) {
        *self
            .decode_write
            .lock()
            .expect("decode write generation poisoned") = u64::MAX;
    }

    fn set_decode_generation(&self, generation: u64) {
        *self
            .decode_write
            .lock()
            .expect("decode write generation poisoned") = generation;
    }

    fn decode_write_guard(&self, generation: u64) -> Option<std::sync::MutexGuard<'_, u64>> {
        let guard = self
            .decode_write
            .lock()
            .expect("decode write generation poisoned");
        (*guard == generation).then_some(guard)
    }

    fn update_color_metadata_for_generation(&self, metadata: VideoColorMetadata, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.update_color_metadata(metadata);
    }

    fn cache_only_frame_for_generation(&self, frame: TimedYuv420Frame, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.cache_only_frame(frame);
    }

    fn push_frame_for_generation(&self, frame: TimedYuv420Frame, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.push_frame(frame);
    }

    fn set_eof_for_generation(&self, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.set_eof();
    }

    fn set_error_for_generation(&self, error: String, generation: u64) {
        let Some(_guard) = self.decode_write_guard(generation) else {
            return;
        };
        self.set_error(error);
    }

    /// 逆コマ送り用キャッシュから目標時刻以前で最も近いフレームを返す。
    pub fn cache_lookup(&self, target: f64, tolerance: f64) -> Option<TimedYuv420Frame> {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .lookup(target, tolerance)
            .cloned()
    }

    /// キャッシュ内フレーム数。逆コマ送りの検証と診断に使う。
    pub fn cache_len(&self) -> usize {
        self.frame_cache.lock().expect("frame cache poisoned").len()
    }

    /// キャッシュの総バイト数。メモリ上限の検証と診断に使う。
    pub fn cache_total_bytes(&self) -> usize {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .total_bytes()
    }

    /// 指定時刻に表示されるフレームを返す。
    /// シーク直後の初回デコードだけ上限付きで待ち、容量 eviction 時は提示済みフレームへ退避する。
    pub fn frame_for_screenshot(&self, position_seconds: f64) -> Option<TimedYuv420Frame> {
        let tolerance = self.params.frame_interval() * 0.5;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(frame) = self.frame_at_position(position_seconds, tolerance) {
                return Some(frame);
            }
            if self.error().is_some() || self.is_eof() || Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn frame_at_position(&self, target: f64, tolerance: f64) -> Option<TimedYuv420Frame> {
        if let Some(frame) = self
            .step_frame
            .lock()
            .expect("step frame poisoned")
            .as_ref()
        {
            return Some(self.prepare_display_frame(frame.clone()));
        }
        let cache_frame = self
            .frame_cache
            .lock()
            .expect("frame cache poisoned")
            .lookup(target, tolerance)
            .cloned();
        let (queue_frame, has_future_frame) = {
            let queue = self.queue.lock().expect("video queue poisoned");
            (
                queue
                    .iter()
                    .filter(|frame| frame.pts_seconds <= target + tolerance)
                    .max_by(|a, b| {
                        a.pts_seconds
                            .partial_cmp(&b.pts_seconds)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .cloned(),
                queue
                    .iter()
                    .any(|frame| frame.pts_seconds > target + tolerance),
            )
        };
        let candidate = match (cache_frame, queue_frame) {
            (Some(cache), Some(queue)) => {
                if cache.pts_seconds >= queue.pts_seconds {
                    Some(cache)
                } else {
                    Some(queue)
                }
            }
            (Some(frame), None) | (None, Some(frame)) => Some(frame),
            (None, None) => None,
        };
        if let Some(frame) = candidate {
            let reached = (frame.pts_seconds - target).abs() <= tolerance
                || self.is_eof()
                || has_future_frame;
            if reached {
                return Some(self.prepare_display_frame(frame));
            }
        }
        self.last_presented
            .lock()
            .expect("last presented poisoned")
            .as_ref()
            .cloned()
            .map(|frame| self.prepare_display_frame(frame))
    }

    /// コマ送りで提示するフレームを差し込む。次の take_due_frame で最優先される。
    pub fn present_step_frame(&self, frame: TimedYuv420Frame) {
        *self.step_frame.lock().expect("step frame poisoned") = Some(frame);
        self.notify_frame_arrival();
    }

    pub fn has_step_frame(&self) -> bool {
        self.step_frame
            .lock()
            .expect("step frame poisoned")
            .is_some()
    }

    pub fn front_pts_seconds(&self) -> Option<f64> {
        self.queue
            .lock()
            .expect("video queue poisoned")
            .front()
            .map(|frame| frame.pts_seconds)
    }

    fn release_queue_bytes(&self, bytes: usize) {
        self.queue_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                Some(used.saturating_sub(bytes as u64))
            })
            .ok();
    }

    fn queue_bytes(&self) -> usize {
        usize::try_from(self.queue_bytes.load(Ordering::Acquire)).unwrap_or(usize::MAX)
    }

    pub fn params(&self) -> VideoParams {
        self.params
    }

    pub fn queue_len(&self) -> usize {
        self.queue.lock().expect("video queue poisoned").len()
    }

    pub fn is_eof(&self) -> bool {
        self.eof_reached.load(Ordering::Acquire)
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Acquire)
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().expect("video error poisoned").clone()
    }

    /// 非表示窓では redraw が走らないため、保留されたコマ送り枠と
    /// 期限到来した通常キューを続けて消費し、復帰時へ残す最新表示だけを返す。
    pub fn take_latest_due_frame(&self, master_seconds: f64) -> Option<TimedYuv420Frame> {
        let first = self.take_due_frame(master_seconds)?;
        Some(self.take_due_frame(master_seconds).unwrap_or(first))
    }

    /// 音声マスタークロックに追いついた最新フレームを取り出す。
    /// 表示できなかった古いフレーム数を dropped_frames へ加算する。
    /// コマ送りで差し込まれたフレームはマスタークロックより優先される。
    pub fn take_due_frame(&self, master_seconds: f64) -> Option<TimedYuv420Frame> {
        if let Some(frame) = self.step_frame.lock().expect("step frame poisoned").take() {
            let frame = self.prepare_display_frame(frame);
            *self.last_presented.lock().expect("last presented poisoned") = Some(frame.clone());
            return Some(frame);
        }
        let selection = {
            let mut queue = self.queue.lock().expect("video queue poisoned");
            select_due_frame(&mut queue, master_seconds, self.params.frame_interval())
        }?;
        if selection.dropped_before_present > 0 {
            self.dropped_frames
                .fetch_add(selection.dropped_before_present as u64, Ordering::AcqRel);
        }
        let frame_bytes = selection.frame.frame.plane_bytes();
        self.release_queue_bytes(frame_bytes * (selection.dropped_before_present + 1));
        let frame = self.prepare_display_frame(selection.frame);
        *self.last_presented.lock().expect("last presented poisoned") = Some(frame.clone());
        Some(frame)
    }

    pub fn cache_capacity_bytes(&self) -> usize {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .capacity_bytes()
    }

    /// 前進コマ送り用に、既にデコード済みの次フレームを queue から取り出す。
    /// 取得できた場合は demux/decoder へ一切制御を送らない。
    pub fn take_forward_step_frame(&self, target_seconds: f64) -> Option<TimedYuv420Frame> {
        let mut queue = self.queue.lock().expect("video queue poisoned");
        let selection = select_due_frame(&mut queue, target_seconds, self.params.frame_interval());
        if let Some(selection) = &selection {
            let frame_bytes = selection.frame.frame.plane_bytes();
            self.release_queue_bytes(frame_bytes * (selection.dropped_before_present + 1));
        }
        selection.map(|selection| selection.frame)
    }

    /// 表示キューを通さずキャッシュへだけ積む。シーク目標より前の
    /// GOP 先行フレームを逆コマ送り用に保持するために使う。
    pub fn cache_only_frame(&self, frame: TimedYuv420Frame) {
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .push(frame);
    }

    /// 表示キューと step フレームだけをクリアし、フレームキャッシュは保持する。
    /// コマ送りのパイプライン再整列用。通常のシークでは使わない。
    pub fn clear_queue_keep_cache(&self) {
        self.queue.lock().expect("video queue poisoned").clear();
        self.queue_bytes.store(0, Ordering::Release);
        *self.step_frame.lock().expect("step frame poisoned") = None;
        *self.last_presented.lock().expect("last presented poisoned") = None;
        self.eof_reached.store(false, Ordering::Release);
        *self.error.lock().expect("video error poisoned") = None;
    }

    fn push_frame(&self, frame: TimedYuv420Frame) {
        self.queue_bytes
            .fetch_add(frame.frame.plane_bytes() as u64, Ordering::AcqRel);
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .push(frame.clone());
        let woke_empty_queue = {
            let mut queue = self.queue.lock().expect("video queue poisoned");
            let was_empty = queue.is_empty();
            queue.push_back(frame);
            was_empty
        };
        if woke_empty_queue {
            self.notify_frame_arrival();
        }
    }

    fn clear(&self) {
        self.queue.lock().expect("video queue poisoned").clear();
        self.queue_bytes.store(0, Ordering::Release);
        self.frame_cache
            .lock()
            .expect("frame cache poisoned")
            .clear();
        *self.step_frame.lock().expect("step frame poisoned") = None;
        *self.last_presented.lock().expect("last presented poisoned") = None;
        self.eof_reached.store(false, Ordering::Release);
        *self.error.lock().expect("video error poisoned") = None;
    }

    fn set_eof(&self) {
        self.eof_reached.store(true, Ordering::Release);
    }

    fn set_error(&self, error: String) {
        *self.error.lock().expect("video error poisoned") = Some(error);
    }
}

struct DecodeTask {
    cancel: Arc<AtomicBool>,
    join: JoinHandle<()>,
    finished: mpsc::Receiver<()>,
    hardware_copy: bool,
}

struct FinishNotifier(mpsc::SyncSender<()>);

impl Drop for FinishNotifier {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

struct PreparedVideoDecoder {
    decoder: ffmpeg::decoder::Video,
    hardware_copy: bool,
    parameters: ffmpeg::codec::Parameters,
    time_base: ffmpeg::Rational,
    pts_origin_seconds: f64,
}

// decoder は生成スレッドから worker へ一度だけ移し、以後は worker だけが触れる。
unsafe impl Send for PreparedVideoDecoder {}

/// シークに対応する映像 decode スレッドのハンドル。
/// Phase 2 ではシーク時に decode を停止し、目標位置から decode を再開する。
pub struct VideoPlaybackHandle {
    demuxer: Arc<SharedPacketDemuxer>,
    packet_stream: Arc<DemuxPacketStream>,
    shared: Arc<VideoPlaybackShared>,
    task: Mutex<Option<DecodeTask>>,
    operation: Mutex<()>,
    stopped: AtomicBool,
    hardware_copy: bool,
}

impl VideoPlaybackHandle {
    pub fn start(path: &Path, start_seconds: f64) -> Result<Self, YtbError> {
        Self::start_input(MediaInput::local(path), start_seconds, HwDecodeMode::No)
    }

    pub fn start_input(
        input: MediaInput,
        start_seconds: f64,
        hwdec: HwDecodeMode,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel(input, start_seconds, None, hwdec)
    }

    pub fn start_input_with_cancel(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel_and_cache_capacity(
            input,
            start_seconds,
            cancel,
            hwdec,
            FRAME_CACHE_CAPACITY_BYTES,
        )
    }

    pub fn start_input_with_cancel_and_cache_capacity(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
    ) -> Result<Self, YtbError> {
        Self::start_input_with_cancel_and_capacities(
            input,
            start_seconds,
            cancel,
            hwdec,
            cache_capacity_bytes,
            DEFAULT_DEMUXER_MAX_BYTES,
        )
    }

    pub fn start_input_with_cancel_and_capacities(
        input: MediaInput,
        start_seconds: f64,
        cancel: Option<Arc<AtomicBool>>,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
    ) -> Result<Self, YtbError> {
        let opened = SharedPacketDemuxer::open_with_selection(
            input,
            cancel,
            forward_capacity_bytes,
            true,
            false,
        )?;
        let stream = opened.video.ok_or(ffmpeg::Error::StreamNotFound)?;
        if start_seconds > 0.0 {
            opened.demuxer.seek(start_seconds)?;
        }
        Self::start_shared(
            opened.demuxer,
            stream,
            start_seconds,
            hwdec,
            cache_capacity_bytes,
            forward_capacity_bytes,
            None,
        )
    }

    /// 既存 demuxer の映像ストリームへ decoder worker を接続する。
    /// Input は demuxer が一本だけ保持し、seek でも破棄しない。
    pub fn start_shared(
        demuxer: Arc<SharedPacketDemuxer>,
        stream: DemuxStreamInfo,
        start_seconds: f64,
        hwdec: HwDecodeMode,
        cache_capacity_bytes: usize,
        forward_capacity_bytes: usize,
        pts_origin_seconds: Option<f64>,
    ) -> Result<Self, YtbError> {
        let packet_stream = demuxer
            .video_stream()
            .ok_or(ffmpeg::Error::StreamNotFound)?;
        let (decoder, hardware_copy) = open_video_decoder(stream.parameters.clone(), hwdec)?;
        let fps = rational_seconds_per_frame(stream.avg_frame_rate)
            .or_else(|| rational_seconds_per_frame(stream.frame_rate))
            .unwrap_or(30.0);
        let (sar_num, sar_den) = stream.sample_aspect_ratio;
        let params = VideoParams {
            width: decoder.width(),
            height: decoder.height(),
            fps,
            sar_num,
            sar_den,
        };
        let color_metadata = color_metadata_from_decoder(&decoder);
        let prepared = PreparedVideoDecoder {
            decoder,
            hardware_copy,
            parameters: stream.parameters.clone(),
            time_base: stream.time_base,
            pts_origin_seconds: pts_origin_seconds.unwrap_or_else(|| demuxer.origin_seconds()),
        };
        let handle = Self {
            demuxer,
            packet_stream,
            shared: Arc::new(VideoPlaybackShared::with_frame_capacities(
                params,
                color_metadata,
                cache_capacity_bytes,
                forward_capacity_bytes,
            )),
            task: Mutex::new(None),
            operation: Mutex::new(()),
            stopped: AtomicBool::new(false),
            hardware_copy,
        };
        handle.spawn_decoder(prepared, start_seconds);
        Ok(handle)
    }

    pub fn shared(&self) -> Arc<VideoPlaybackShared> {
        Arc::clone(&self.shared)
    }

    pub(crate) fn demuxer_ptr(&self) -> *const SharedPacketDemuxer {
        Arc::as_ptr(&self.demuxer)
    }

    pub fn seek(&self, seconds: f64) {
        self.seek_with_cache_mode(seconds, false);
    }

    /// コマ送り用のパイプライン再整列。同一動画・同一接続なので
    /// フレームキャッシュを保持したまま demux 位置だけ巻き戻す。
    pub fn seek_keep_cache(&self, seconds: f64) {
        self.seek_with_cache_mode(seconds, true);
    }

    fn seek_with_cache_mode(&self, seconds: f64, keep_cache: bool) {
        let _operation = self.operation.lock().expect("video operation poisoned");
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        self.shared.block_decode_generation();
        if keep_cache {
            self.shared.clear_queue_keep_cache();
        } else {
            self.shared.clear();
        }
        match self.demuxer.seek_with_cache_mode(seconds, keep_cache) {
            Ok(generation) => self.shared.set_decode_generation(generation),
            Err(error) => self.shared.set_error(error.to_string()),
        }
    }

    pub fn stop(&self) {
        let _operation = self.operation.lock().expect("video operation poisoned");
        self.stopped.store(true, Ordering::Release);
        self.stop_task();
    }

    fn spawn_decoder(&self, prepared: PreparedVideoDecoder, start_seconds: f64) {
        let cancel = Arc::new(AtomicBool::new(false));
        let generation = self.shared.decode_generation();
        let (finish_sender, finished) = mpsc::sync_channel(1);
        let join = thread::spawn({
            let shared = Arc::clone(&self.shared);
            let cancel = Arc::clone(&cancel);
            let packet_stream = Arc::clone(&self.packet_stream);
            move || {
                let _finish_notifier = FinishNotifier(finish_sender);
                run_video_decoder(
                    prepared,
                    start_seconds,
                    packet_stream,
                    shared,
                    cancel,
                    generation,
                )
            }
        });
        *self.task.lock().expect("video task poisoned") = Some(DecodeTask {
            cancel,
            join,
            finished,
            hardware_copy: self.hardware_copy,
        });
    }

    fn stop_task(&self) {
        let task = self.task.lock().expect("video task poisoned").take();
        if let Some(task) = task {
            self.shared.block_decode_generation();
            task.cancel.store(true, Ordering::Release);
            self.packet_stream.close();
            join_decode_task(task);
        }
    }
}

impl Drop for VideoPlaybackHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn join_decode_task(task: DecodeTask) {
    let timeout = if task.hardware_copy {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(5)
    };
    join_decode_task_with_timeout(task, timeout);
}

fn join_decode_task_with_timeout(task: DecodeTask, timeout: Duration) {
    if task.finished.recv_timeout(timeout).is_ok() {
        let _ = task.join.join();
    } else {
        eprintln!(
            "video decoder thread did not stop within {:?}; detaching worker thread",
            timeout
        );
    }
}

fn run_video_decoder(
    mut prepared: PreparedVideoDecoder,
    start_seconds: f64,
    packet_stream: Arc<DemuxPacketStream>,
    shared: Arc<VideoPlaybackShared>,
    cancel: Arc<AtomicBool>,
    initial_generation: u64,
) {
    let mut timeline = VideoDecodeTimeline {
        time_base: prepared.time_base,
        pts_origin_seconds: prepared.pts_origin_seconds,
        start_seconds,
    };
    let mut scaler_state: Option<(Pixel, u32, u32, ffmpeg::software::scaling::Context)> = None;
    let mut seek_edge = SeekEdgeFrame::default();
    let mut hardware_output_started = false;
    // HW decoder が初期化には成功しても最初の packet で decode 不可を返す環境では、
    // 既読 packet を software decoder へ replay しないと映像先頭の keyframe を失う。
    // 最初の HW 出力が得られるまでの短期間だけ保持し、8 MiB で複製メモリを抑える。
    let mut pending_hardware_packets = VecDeque::new();
    let mut pending_hardware_bytes = 0usize;
    let mut generation = initial_generation;
    let mut decoder_eof = false;
    let mut cache_leading_frames = false;
    let mut reconnect_discard_before_seconds = None;
    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let Some(event) = packet_stream.pop() else {
            return;
        };
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let result = match event {
            DemuxEvent::Packet(packet) => {
                if decoder_eof {
                    continue;
                }
                if prepared.hardware_copy && !hardware_output_started {
                    let packet_bytes = packet.size();
                    pending_hardware_packets.push_back((packet.clone(), packet_bytes));
                    pending_hardware_bytes += packet_bytes;
                    while pending_hardware_bytes > 8 * 1024 * 1024 {
                        if let Some((_, dropped_bytes)) = pending_hardware_packets.pop_front() {
                            pending_hardware_bytes -= dropped_bytes;
                        } else {
                            break;
                        }
                    }
                }
                let decode_result = prepared
                    .decoder
                    .send_packet(&packet)
                    .map_err(YtbError::from)
                    .and_then(|()| {
                        drain_video_frames(
                            &mut prepared.decoder,
                            &timeline,
                            &shared,
                            &cancel,
                            &mut scaler_state,
                            &mut seek_edge,
                            cache_leading_frames,
                            generation,
                            reconnect_discard_before_seconds,
                            &mut hardware_output_started,
                        )
                    });
                if hardware_output_started {
                    pending_hardware_packets.clear();
                    pending_hardware_bytes = 0;
                }
                decode_result
            }
            DemuxEvent::Seek {
                target_seconds,
                generation: next_generation,
                cache_leading_frames: next_cache_leading_frames,
            } => {
                prepared.decoder.flush();
                timeline.start_seconds = target_seconds;
                seek_edge = SeekEdgeFrame::default();
                generation = next_generation;
                {
                    let mut write = shared
                        .decode_write
                        .lock()
                        .expect("video decode generation poisoned");
                    if *write != u64::MAX && next_generation > *write {
                        *write = next_generation;
                    }
                }
                decoder_eof = false;
                cache_leading_frames = next_cache_leading_frames;
                reconnect_discard_before_seconds = None;
                pending_hardware_packets.clear();
                pending_hardware_bytes = 0;
                Ok(())
            }
            DemuxEvent::Reconnect {
                discard_before_seconds,
            } => {
                prepared.decoder.flush();
                decoder_eof = false;
                reconnect_discard_before_seconds = Some(discard_before_seconds);
                pending_hardware_packets.clear();
                pending_hardware_bytes = 0;
                Ok(())
            }
            DemuxEvent::Eof => {
                if decoder_eof {
                    Ok(())
                } else {
                    decoder_eof = true;
                    prepared
                        .decoder
                        .send_eof()
                        .map_err(YtbError::from)
                        .and_then(|()| {
                            drain_video_frames(
                                &mut prepared.decoder,
                                &timeline,
                                &shared,
                                &cancel,
                                &mut scaler_state,
                                &mut seek_edge,
                                cache_leading_frames,
                                generation,
                                reconnect_discard_before_seconds,
                                &mut hardware_output_started,
                            )
                        })
                        .map(|()| {
                            if !cancel.load(Ordering::Acquire) {
                                if !seek_edge.pushed_any
                                    && seek_edge.latest_skipped.is_some()
                                    && wait_for_queue_space(
                                        &shared,
                                        &cancel,
                                        seek_edge
                                            .latest_skipped
                                            .as_ref()
                                            .map(|frame| frame.frame.plane_bytes())
                                            .unwrap_or(0),
                                    )
                                {
                                    if let Some(frame) = seek_edge.latest_skipped.take() {
                                        shared.push_frame_for_generation(frame, generation);
                                    }
                                }
                                shared.set_eof_for_generation(generation);
                            }
                        })
                }
            }
            DemuxEvent::Error(error) => {
                shared.set_error_for_generation(error, generation);
                Ok(())
            }
        };
        if let Err(error) = result {
            if !cancel.load(Ordering::Acquire) {
                if prepared.hardware_copy && !hardware_output_started {
                    eprintln!(
                        "hwdec-copy decode failed before first output; retrying with software decoder: {}",
                        error
                    );
                    match open_video_decoder(prepared.parameters.clone(), HwDecodeMode::No) {
                        Ok((decoder, hardware_copy)) => {
                            prepared.decoder = decoder;
                            prepared.hardware_copy = hardware_copy;
                            scaler_state = None;
                            hardware_output_started = false;
                            let replay_packets = std::mem::take(&mut pending_hardware_packets);
                            pending_hardware_bytes = 0;
                            for (packet, _) in replay_packets {
                                if cancel.load(Ordering::Acquire) {
                                    break;
                                }
                                let replay_result = prepared
                                    .decoder
                                    .send_packet(&packet)
                                    .map_err(YtbError::from)
                                    .and_then(|()| {
                                        drain_video_frames(
                                            &mut prepared.decoder,
                                            &timeline,
                                            &shared,
                                            &cancel,
                                            &mut scaler_state,
                                            &mut seek_edge,
                                            cache_leading_frames,
                                            generation,
                                            reconnect_discard_before_seconds,
                                            &mut hardware_output_started,
                                        )
                                    });
                                if let Err(replay_error) = replay_result {
                                    shared.set_error_for_generation(
                                        replay_error.to_string(),
                                        generation,
                                    );
                                    break;
                                }
                            }
                            if decoder_eof {
                                let eof_result = prepared
                                    .decoder
                                    .send_eof()
                                    .map_err(YtbError::from)
                                    .and_then(|()| {
                                        drain_video_frames(
                                            &mut prepared.decoder,
                                            &timeline,
                                            &shared,
                                            &cancel,
                                            &mut scaler_state,
                                            &mut seek_edge,
                                            cache_leading_frames,
                                            generation,
                                            reconnect_discard_before_seconds,
                                            &mut hardware_output_started,
                                        )
                                    });
                                match eof_result {
                                    Ok(()) => shared.set_eof_for_generation(generation),
                                    Err(eof_error) => shared.set_error_for_generation(
                                        eof_error.to_string(),
                                        generation,
                                    ),
                                }
                            }
                        }
                        Err(fallback_error) => {
                            shared.set_error_for_generation(fallback_error.to_string(), generation);
                        }
                    }
                } else {
                    shared.set_error_for_generation(error.to_string(), generation);
                }
            }
        }
    }
}

#[derive(Default)]
struct SeekEdgeFrame {
    latest_skipped: Option<TimedYuv420Frame>,
    pushed_any: bool,
}

struct VideoDecodeTimeline {
    time_base: ffmpeg::Rational,
    pts_origin_seconds: f64,
    start_seconds: f64,
}

fn is_hardware_frame_format(format: Pixel) -> bool {
    matches!(
        format,
        Pixel::D3D11 | Pixel::CUDA | Pixel::VULKAN | Pixel::D3D11VA_VLD | Pixel::VAAPI
    )
}

fn transfer_hardware_frame(frame: &Video) -> Result<Video, YtbError> {
    let mut software = Video::empty();
    unsafe {
        let result =
            ffmpeg::ffi::av_hwframe_transfer_data(software.as_mut_ptr(), frame.as_ptr(), 0);
        if result < 0 {
            return Err(ffmpeg::Error::from(result).into());
        }
        ffmpeg::ffi::av_frame_copy_props(software.as_mut_ptr(), frame.as_ptr());
    }
    Ok(software)
}

#[allow(clippy::too_many_arguments)]
fn drain_video_frames(
    decoder: &mut ffmpeg::decoder::Video,
    timeline: &VideoDecodeTimeline,
    shared: &Arc<VideoPlaybackShared>,
    cancel: &Arc<AtomicBool>,
    scaler_state: &mut Option<(Pixel, u32, u32, ffmpeg::software::scaling::Context)>,
    seek_edge: &mut SeekEdgeFrame,
    cache_leading_frames: bool,
    generation: u64,
    reconnect_discard_before_seconds: Option<f64>,
    hardware_output_started: &mut bool,
) -> Result<(), YtbError> {
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut decoded = Video::empty();
        match decoder.receive_frame(&mut decoded) {
            Ok(()) => {
                let decoded = if is_hardware_frame_format(decoded.format()) {
                    transfer_hardware_frame(&decoded)?
                } else {
                    decoded
                };
                if cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                let pts_seconds = decoded.timestamp().or_else(|| decoded.pts()).map(|pts| {
                    normalized_pts_seconds(pts, timeline.time_base, timeline.pts_origin_seconds)
                });
                let Some(pts_seconds) = pts_seconds else {
                    continue;
                };
                if reconnect_discard_before_seconds
                    .is_some_and(|threshold| pts_seconds <= threshold)
                {
                    continue;
                }
                let prior_metadata = shared.color_metadata();
                let mut frame_metadata = color_metadata_from_frame(&decoded, prior_metadata);
                let (mastering, max_cll, max_fall) = frame_hdr_side_data(&decoded);
                frame_metadata.merge_side_data(mastering, max_cll, max_fall);
                let frame_duration = if decoded.duration() > 0 {
                    decoded.duration() as f64 * f64::from(timeline.time_base)
                } else {
                    shared.params().frame_interval()
                };
                let decoder_sar = (shared.params().sar_num, shared.params().sar_den);
                let yuv = convert_frame_to_yuv420(&decoded, scaler_state, decoder_sar)?;
                *hardware_output_started = true;
                if cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                if frame_metadata != prior_metadata {
                    shared.update_color_metadata_for_generation(frame_metadata, generation);
                }
                if cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                let timed_frame = TimedYuv420Frame::new(pts_seconds, yuv);
                if pts_seconds + frame_duration < timeline.start_seconds {
                    // コマ送りの再整列では、シーク目標より前の GOP 先行フレームを
                    // 逆コマ送り用にキャッシュへ積む。ただし容量で保持できる枚数分の
                    // 直近区間だけに限定する。GOP 先頭から無制限に積むと FIFO eviction
                    // で目標直前のキャッシュが追い出され、逆コマ送りが数秒前へ
                    // ワープする原因になる。通常シークでは積まない。
                    if cache_leading_frames {
                        let params = shared.params();
                        let frame_bytes =
                            usize::try_from(params.width * params.height).unwrap_or(0) * 3 / 2
                                * usize::from(timed_frame.frame.bytes_per_sample());
                        if frame_bytes > 0 {
                            let capacity_frames =
                                shared.cache_capacity_bytes() / frame_bytes.max(1);
                            let window_frames =
                                capacity_frames.saturating_sub(VIDEO_QUEUE_CAPACITY);
                            let window_seconds = window_frames as f64 * params.frame_interval();
                            if pts_seconds >= timeline.start_seconds - window_seconds {
                                if cancel.load(Ordering::Acquire) {
                                    return Ok(());
                                }
                                shared.cache_only_frame_for_generation(
                                    timed_frame.clone(),
                                    generation,
                                );
                            }
                        }
                    }
                    seek_edge.latest_skipped = Some(timed_frame);
                    continue;
                }
                if !wait_for_queue_space(shared, cancel, timed_frame.frame.plane_bytes()) {
                    return Ok(());
                }
                if cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                shared.push_frame_for_generation(timed_frame, generation);
                seek_edge.pushed_any = true;
            }
            Err(ffmpeg::Error::Eof) => return Ok(()),
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {
                return Ok(())
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn normalized_pts_seconds(pts: i64, time_base: ffmpeg::Rational, pts_origin_seconds: f64) -> f64 {
    pts as f64 * f64::from(time_base) - pts_origin_seconds
}

fn convert_frame_to_yuv420(
    frame: &Video,
    scaler_state: &mut Option<(Pixel, u32, u32, ffmpeg::software::scaling::Context)>,
    fallback_sar: (u32, u32),
) -> Result<Yuv420Frame, YtbError> {
    let output = yuv420_output_format(frame.format());
    if frame.format() == output.pixel {
        return copy_yuv420_frame(frame, output, fallback_sar);
    }
    let key = (frame.format(), frame.width(), frame.height());
    if scaler_state
        .as_ref()
        .is_none_or(|(format, width, height, _)| (*format, *width, *height) != key)
    {
        let scaler = ffmpeg::software::converter(
            (frame.width(), frame.height()),
            frame.format(),
            output.pixel,
        )?;
        *scaler_state = Some((frame.format(), frame.width(), frame.height(), scaler));
    }
    let (_, _, _, scaler) = scaler_state
        .as_mut()
        .expect("scaler は直前に初期化されていること");
    let effective_sar = effective_frame_sample_aspect_ratio(frame, fallback_sar);
    let mut converted = Video::empty();
    scaler.run(frame, &mut converted)?;
    copy_yuv420_frame(&converted, output, effective_sar)
}

fn wait_for_queue_space(
    shared: &Arc<VideoPlaybackShared>,
    cancel: &Arc<AtomicBool>,
    frame_bytes: usize,
) -> bool {
    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        let queue_bytes = shared.queue_bytes();
        let bytes_fit = queue_bytes + frame_bytes <= shared.queue_capacity_bytes
            || (queue_bytes == 0 && frame_bytes > shared.queue_capacity_bytes);
        if shared.queue_len() < VIDEO_QUEUE_CAPACITY && bytes_fit {
            return true;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::select_due_frame;

    fn test_yuv_frame() -> Yuv420Frame {
        Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![128; 1], vec![128; 1])
    }

    fn test_timed_frame(pts_seconds: f64) -> TimedYuv420Frame {
        TimedYuv420Frame::new(pts_seconds, test_yuv_frame())
    }

    #[test]
    fn copy_plane_removes_stride_padding() {
        let mut frame = Video::new(Pixel::YUV420P, 4, 2);
        assert!(frame.stride(0) >= 4);
        let stride = frame.stride(0);
        let mut padded = vec![0_u8; stride * 2];
        padded[..4].copy_from_slice(&[1, 2, 3, 4]);
        padded[stride..stride + 4].copy_from_slice(&[5, 6, 7, 8]);
        frame.data_mut(0)[..padded.len()].copy_from_slice(&padded);
        assert_eq!(
            copy_plane(&frame, 0, 4, 2, 8, 1),
            vec![1, 2, 3, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn p9d_hidden_001_latest_due_frame_collapses_step_and_queue() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        shared.present_step_frame(test_timed_frame(0.05));
        shared.push_frame(test_timed_frame(0.0));
        shared.push_frame(test_timed_frame(0.1));

        let frame = shared
            .take_latest_due_frame(0.2)
            .expect("step と期限到来 queue から最新フレームを取得できる");
        assert_eq!(frame.pts_seconds, 0.1);
        assert!(!shared.has_step_frame());
        assert_eq!(shared.queue_len(), 0);
    }

    #[test]
    fn p9d_hidden_002_latest_due_frame_keeps_step_when_queue_is_not_due() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        shared.present_step_frame(test_timed_frame(0.05));
        shared.push_frame(test_timed_frame(1.0));

        let frame = shared
            .take_latest_due_frame(0.2)
            .expect("期限未到達 queue だけのときは step フレームを取得できる");
        assert_eq!(frame.pts_seconds, 0.05);
        assert_eq!(shared.queue_len(), 1);
    }

    #[test]
    fn due_frame_selection_drops_only_undisplayed_old_frames() {
        let make = test_timed_frame;
        let mut queue = VecDeque::from([make(0.0), make(0.1), make(0.2), make(1.0)]);
        let selected = select_due_frame(&mut queue, 0.21, 0.1).expect("due frame");
        assert_eq!(selected.frame.pts_seconds, 0.2);
        assert_eq!(selected.dropped_before_present, 2);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.front().unwrap().pts_seconds, 1.0);
    }

    #[test]
    fn separated_stream_pts_offsets_align_to_virtual_clock() {
        let time_base = ffmpeg::Rational(1, 1000);
        let video_pts = normalized_pts_seconds(12_340, time_base, 12.0);
        let audio_clock_seconds = 0.34;
        assert!((video_pts - audio_clock_seconds).abs() < 0.000_001);
    }

    #[test]
    fn due_frame_selection_keeps_future_frame() {
        let make = test_timed_frame;
        let mut queue = VecDeque::from([make(1.0)]);
        assert!(select_due_frame(&mut queue, 0.2, 0.1).is_none());
        assert_eq!(queue.len(), 1);
    }
    #[test]
    fn p5_shot_001_evicted_current_frame_is_recovered_from_last_presented() {
        let make = test_timed_frame;
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            30,
        );
        let first = make(0.0);
        shared.present_step_frame(first.clone());
        assert_eq!(shared.take_due_frame(0.0).unwrap().pts_seconds, 0.0);
        for index in 1..=8 {
            shared.push_frame(make(index as f64 / 10.0));
        }
        assert!(shared.cache_len() <= 5);
        assert_eq!(shared.frame_for_screenshot(0.0).unwrap().pts_seconds, 0.0);
    }

    #[test]
    fn p5_shot_002_end_of_stream_and_long_frame_interval_remain_visible() {
        let make = test_timed_frame;
        let params = VideoParams {
            width: 2,
            height: 2,
            fps: 10.0,
            sar_num: 1,
            sar_den: 1,
        };
        let eof_video = VideoPlaybackShared::new(params, VideoColorMetadata::default());
        eof_video.push_frame(make(1.1));
        eof_video.set_eof();
        assert_eq!(
            eof_video.frame_for_screenshot(1.2).unwrap().pts_seconds,
            1.1
        );

        let long_frame_video = VideoPlaybackShared::new(params, VideoColorMetadata::default());
        long_frame_video.push_frame(make(10.0));
        long_frame_video.push_frame(make(12.0));
        assert_eq!(
            long_frame_video
                .frame_for_screenshot(10.5)
                .unwrap()
                .pts_seconds,
            10.0
        );
    }

    #[test]
    fn measured_peak_stays_attached_to_each_frame() {
        let make = |pts_seconds, measured_peak_nits| {
            TimedYuv420Frame::with_measured_peak(pts_seconds, test_yuv_frame(), measured_peak_nits)
        };
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        shared.push_frame(make(0.0, 100.0));
        shared.push_frame(make(0.1, 4000.0));

        assert_eq!(
            shared
                .frame_for_screenshot(0.0)
                .unwrap()
                .measured_peak_nits(),
            Some(100.0)
        );
        assert_eq!(
            shared
                .frame_for_screenshot(0.1)
                .unwrap()
                .measured_peak_nits(),
            Some(4000.0)
        );
        assert_eq!(
            shared.take_due_frame(0.1).unwrap().measured_peak_nits(),
            Some(4000.0)
        );
        assert_eq!(shared.measured_peak_nits(), Some(4000.0));
    }

    #[test]
    fn p8_hw_009_stale_decode_generation_cannot_write_shared_state() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata::default(),
            1024,
        );
        let frame = test_timed_frame(0.0);
        let stale_generation = shared.decode_generation();
        shared.block_decode_generation();

        shared.push_frame_for_generation(frame.clone(), stale_generation);
        shared.cache_only_frame_for_generation(frame.clone(), stale_generation);
        shared.update_color_metadata_for_generation(
            VideoColorMetadata {
                color_space: YuvColorSpace::Bt2020,
                ..VideoColorMetadata::default()
            },
            stale_generation,
        );
        shared.set_eof_for_generation(stale_generation);
        shared.set_error_for_generation("stale decoder error".into(), stale_generation);

        assert_eq!(shared.queue_len(), 0);
        assert_eq!(shared.cache_len(), 0);
        assert_eq!(shared.color_metadata().color_space, YuvColorSpace::Bt601);
        assert!(!shared.is_eof());
        assert_eq!(shared.error(), None);

        let current_generation = shared.decode_generation();
        shared.push_frame_for_generation(frame, current_generation);
        assert_eq!(shared.queue_len(), 1);
    }

    #[test]
    fn p8_hw_006_format_negotiation_falls_back_to_software_format() {
        ffmpeg::init().expect("ffmpeg を初期化できること");
        unsafe {
            let codec = ffmpeg::ffi::avcodec_find_decoder(ffmpeg::ffi::AVCodecID::AV_CODEC_ID_H264);
            assert!(!codec.is_null());
            let mut context = ffmpeg::ffi::avcodec_alloc_context3(codec);
            assert!(!context.is_null());
            let desired = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
            (*context).opaque = (desired as i32 as usize + 1) as *mut std::ffi::c_void;
            let formats = [
                ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NV12,
                ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE,
            ];
            let selected = hardware_get_format(context, formats.as_ptr());
            ffmpeg::ffi::avcodec_free_context(&mut context);
            assert_ne!(selected, ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NONE);
            assert!(
                formats[..2].contains(&selected),
                "候補内のソフトウェア format へ退避すること: {selected:?}"
            );
        }
    }

    #[test]
    fn p8_hw_007_av1_decoder_search_finds_hw_configured_implementation() {
        ffmpeg::init().expect("ffmpeg を初期化できること");
        let implementations = [
            HardwareCopyBackend::D3d11va,
            HardwareCopyBackend::Nvdec,
            HardwareCopyBackend::Vulkan,
        ]
        .into_iter()
        .filter_map(|backend| {
            find_hardware_decoder(ffmpeg::codec::Id::AV1, backend.device_type())
                .map(|(codec, _)| format!("{}:{}", backend.name(), codec.name()))
        })
        .collect::<Vec<_>>();
        assert!(
            !implementations.is_empty(),
            "AV1 decoder 列挙から hwaccel 対応実装を見つけられること"
        );
    }

    #[test]
    fn p8_hw_003_decoder_join_is_bounded_for_driver_hang() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (release_sender, release_receiver) = mpsc::channel();
        let (finish_sender, finished) = mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            let _finish_notifier = FinishNotifier(finish_sender);
            let _ = release_receiver.recv();
        });
        let started = Instant::now();
        join_decode_task_with_timeout(
            DecodeTask {
                cancel,
                join,
                finished,
                hardware_copy: true,
            },
            Duration::from_millis(50),
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "ドライバ内で停止した decode thread を待ち続けないこと"
        );
        release_sender
            .send(())
            .expect("疑似停止 thread を解放できること");
        thread::sleep(Duration::from_millis(200));
    }

    #[test]
    fn p3_seek_002_stream_start_time_offsets_avformat_seek_timestamp() {
        let timestamp = seek_timestamp_seconds(5.0, ffmpeg::Rational(1, 1000), 2_000);
        assert_eq!(timestamp, 7_000_000);
        assert_eq!(
            seek_timestamp_seconds(0.0, ffmpeg::Rational(1, 1000), ffmpeg::ffi::AV_NOPTS_VALUE),
            0
        );
    }

    #[test]
    fn p9d_hdr_001_enabling_compute_peak_measures_currently_presented_frame() {
        let shared = VideoPlaybackShared::with_cache_capacity(
            VideoParams {
                width: 2,
                height: 2,
                fps: 10.0,
                sar_num: 1,
                sar_den: 1,
            },
            VideoColorMetadata {
                color_space: YuvColorSpace::Bt2020,
                transfer: HdrTransfer::Pq,
                ..VideoColorMetadata::default()
            },
            1024,
        );
        shared.push_frame(test_timed_frame(0.0));
        assert!(shared.take_due_frame(0.0).is_some());
        assert_eq!(shared.measured_peak_nits(), None);
        shared.set_hdr_compute_peak(true);
        assert!(shared.measured_peak_nits().is_some());
    }

    #[test]
    fn p9f_thread_001_software_decoder_threading_uses_frame_and_slice_bits() {
        let expected = std::thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(2)
            .clamp(2, 8);
        assert_eq!(software_decoder_thread_count(), expected);
        let mut context = ffmpeg::codec::context::Context::new();
        configure_software_decoder_threading(&mut context);
        unsafe {
            assert_eq!((*context.as_ptr()).thread_count as usize, expected);
            assert_eq!(
                (*context.as_ptr()).thread_type,
                ffmpeg::ffi::FF_THREAD_FRAME | ffmpeg::ffi::FF_THREAD_SLICE
            );
        }
    }
}
