use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ffmpeg::format::sample::{Sample, Type as SampleType};
use ffmpeg::util::frame::Audio;
use ffmpeg::ChannelLayout;
use ffmpeg_next as ffmpeg;

use crate::demux::open_media_input_with_cancel;
use crate::error::YtbError;
use crate::model::{AudioSpec, MediaInput, StreamingPcmBuffer};

const STREAMING_PCM_CAPACITY_SECONDS: f64 = 12.0;
const AV_TIME_BASE_SECONDS: f64 = 1_000_000.0;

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

struct AudioDecoderCore {
    decoder: ffmpeg::decoder::Audio,
    resampler: ffmpeg::software::resampling::Context,
    output_spec: AudioSpec,
    output_layout: ChannelLayout,
    input_layout: ChannelLayout,
    extract_front_channels: bool,
    input_rate: u32,
    stream_time_base: ffmpeg::Rational,
    stream_start_time: i64,
    stream_duration: i64,
}

struct PreparedAudioDecoder {
    ictx: ffmpeg::format::context::Input,
    stream_index: usize,
    core: AudioDecoderCore,
}

// PreparedAudioDecoder は生成スレッドから decode スレッドへ一度だけ所有権を移し、
// 以後は単一スレッドだけが FFmpeg context へ触れる。ChannelLayout が内部に持つ
// raw pointer 起因で自動 Send にならないため、移譲用途へ限定して Send を明示する。
unsafe impl Send for PreparedAudioDecoder {}

/// FFmpeg が既定レイアウトを持たない入力や出力チャンネル数を安全なステレオ出力へ退避させる。
/// 9ch 以上の仮想デバイスで `ChannelLayout::default` が空になると resampler 構築に失敗するため、
/// 出力は常に表現可能なレイアウトへ丸める。入力側も空のままでは構築できないためステレオを仮定する。
fn effective_channel_layouts(
    decoder_layout: ChannelLayout,
    input_channels: u16,
    requested_output_spec: AudioSpec,
) -> (ChannelLayout, ChannelLayout, AudioSpec) {
    let mut input_layout = if decoder_layout.is_empty() {
        ChannelLayout::default(i32::from(input_channels))
    } else {
        decoder_layout
    };
    let mut output_spec = requested_output_spec;
    let mut output_layout = ChannelLayout::default(i32::from(output_spec.channels));
    if input_layout.is_empty() || output_layout.is_empty() {
        output_spec.channels = 2;
        output_layout = ChannelLayout::STEREO;
    }
    if input_layout.is_empty() {
        input_layout = ChannelLayout::STEREO;
    }
    (input_layout, output_layout, output_spec)
}

fn input_layout_needs_front_extraction(decoder_layout: ChannelLayout, input_channels: u16) -> bool {
    decoder_layout.is_empty() && ChannelLayout::default(i32::from(input_channels)).is_empty()
}

impl PreparedAudioDecoder {
    fn new(
        ictx: ffmpeg::format::context::Input,
        stream_index: usize,
        decoder: ffmpeg::decoder::Audio,
        output_spec: AudioSpec,
        stream_time_base: ffmpeg::Rational,
        stream_start_time: i64,
        stream_duration: i64,
    ) -> Result<Self, YtbError> {
        let input_rate = decoder.rate();
        let input_channels = decoder.channels();
        if input_rate == 0 || input_channels == 0 {
            return Err(YtbError::InvalidInput(
                "音声ストリームの sample rate または channel 数が不正です".to_string(),
            ));
        }
        let extract_front_channels =
            input_layout_needs_front_extraction(decoder.channel_layout(), input_channels);
        let (input_layout, output_layout, output_spec) =
            effective_channel_layouts(decoder.channel_layout(), input_channels, output_spec);
        let output_format = Sample::F32(SampleType::Packed);
        let resampler = ffmpeg::software::resampler(
            (decoder.format(), input_layout, input_rate),
            (output_format, output_layout, output_spec.sample_rate),
        )?;
        Ok(Self {
            ictx,
            stream_index,
            core: AudioDecoderCore {
                decoder,
                resampler,
                output_spec,
                output_layout,
                input_layout,
                extract_front_channels,
                input_rate,
                stream_time_base,
                stream_start_time,
                stream_duration,
            },
        })
    }

    fn media_duration_seconds(&self) -> f64 {
        if self.ictx.duration() > 0 {
            return self.ictx.duration() as f64 / AV_TIME_BASE_SECONDS;
        }
        if self.core.stream_duration > 0 {
            return self.core.stream_duration as f64 * f64::from(self.core.stream_time_base);
        }
        0.0
    }

    fn seek(&mut self, seconds: f64) -> Result<(), YtbError> {
        if seconds <= 0.0 {
            return Ok(());
        }
        let timestamp = seek_timestamp_seconds(
            seconds,
            self.core.stream_time_base,
            self.core.stream_start_time,
        );
        self.ictx.seek(timestamp, ..)?;
        self.core.decoder.flush();
        Ok(())
    }
}

struct AudioTrimState {
    target_seconds: f64,
    reached_target: bool,
}

impl AudioTrimState {
    fn new(target_seconds: f64) -> Self {
        Self {
            target_seconds,
            reached_target: false,
        }
    }

    fn trim_chunk(
        &mut self,
        decoded: &Audio,
        mut chunk: Vec<f32>,
        core: &AudioDecoderCore,
    ) -> Vec<f32> {
        if self.reached_target || chunk.is_empty() {
            return chunk;
        }
        let Some(frame_start) = normalized_audio_pts_seconds(decoded, core) else {
            self.reached_target = true;
            return chunk;
        };
        let frame_duration = decoded.samples() as f64 / f64::from(core.input_rate.max(1));
        if frame_start + frame_duration <= self.target_seconds {
            return Vec::new();
        }
        if frame_start < self.target_seconds {
            let channels = usize::from(core.output_spec.channels);
            let output_frames = chunk.len() / channels.max(1);
            let skip_seconds = self.target_seconds - frame_start;
            let skip_frames =
                (skip_seconds * f64::from(core.output_spec.sample_rate)).round() as usize;
            if skip_frames >= output_frames {
                return Vec::new();
            }
            let skip_values = skip_frames * channels.max(1);
            chunk.drain(..skip_values);
        }
        self.reached_target = true;
        chunk
    }
}

fn normalized_audio_pts_seconds(decoded: &Audio, core: &AudioDecoderCore) -> Option<f64> {
    decoded
        .timestamp()
        .or_else(|| decoded.pts())
        .map(|pts| normalized_pts_seconds(pts, core.stream_time_base, core.stream_start_time))
}

fn normalized_pts_seconds(pts: i64, time_base: ffmpeg::Rational, stream_start_time: i64) -> f64 {
    let raw = pts as f64 * f64::from(time_base);
    if stream_start_time == ffmpeg::ffi::AV_NOPTS_VALUE {
        raw
    } else {
        raw - stream_start_time as f64 * f64::from(time_base)
    }
}

fn decode_prepared_audio_with_cancel(
    prepared: &mut PreparedAudioDecoder,
    start_seconds: f64,
    cancel: &Arc<AtomicBool>,
    output: &mut dyn FnMut(Vec<f32>) -> Result<(), YtbError>,
) -> Result<(), YtbError> {
    let mut trim = AudioTrimState::new(start_seconds);
    let stream_index = prepared.stream_index;
    for (stream, packet) in prepared.ictx.packets() {
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        if stream.index() != stream_index {
            continue;
        }
        prepared.core.decoder.send_packet(&packet)?;
        drain_decoder(&mut prepared.core, &mut trim, output)?;
    }
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }
    prepared.core.decoder.send_eof()?;
    drain_decoder(&mut prepared.core, &mut trim, output)?;
    flush_resampler(&mut prepared.core, output)
}

fn drain_decoder(
    core: &mut AudioDecoderCore,
    trim: &mut AudioTrimState,
    output: &mut dyn FnMut(Vec<f32>) -> Result<(), YtbError>,
) -> Result<(), YtbError> {
    loop {
        let mut decoded = Audio::empty();
        match core.decoder.receive_frame(&mut decoded) {
            Ok(()) => {
                if decoded.samples() == 0 {
                    continue;
                }
                if decoded.rate() == 0 {
                    decoded.set_rate(core.input_rate);
                }
                let decoded = if core.extract_front_channels {
                    extract_front_channel_frame(&decoded)?
                } else {
                    if decoded.channel_layout().is_empty() {
                        decoded.set_channel_layout(core.input_layout);
                    }
                    decoded
                };
                let chunk = resample_frame(&decoded, core)?;
                let chunk = trim.trim_chunk(&decoded, chunk, core);
                if !chunk.is_empty() {
                    output(chunk)?;
                }
            }
            Err(ffmpeg::Error::Eof) => return Ok(()),
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {
                return Ok(())
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// レイアウトを持たない多チャンネル入力から FL/FR 相当の先頭 2ch だけを抽出する。
/// 空レイアウトの planar フレームは ffmpeg-next の plane API がチャンネル数を得られないため、
/// 元フレームの extended_data だけを unsafe で参照し、新規確保した 2ch フレームへコピーする。
/// コンテナ宣言値ではなく実フレームの ch_layout.nb_channels と linesize を使って境界を検査する。
fn extract_front_channel_frame(decoded: &Audio) -> Result<Audio, YtbError> {
    if decoded.samples() == 0 {
        return Err(YtbError::InvalidInput(
            "空の音声フレームを stereo へ抽出できません".into(),
        ));
    }
    let sample_bytes = decoded.format().bytes();
    if sample_bytes == 0 {
        return Err(YtbError::InvalidInput(
            "レイアウト不明な音声 sample format を stereo へ抽出できません".into(),
        ));
    }
    let samples = decoded.samples();
    let channel_bytes = samples.checked_mul(sample_bytes).ok_or_else(|| {
        YtbError::InvalidInput("音声フレームの byte 数が usize に収まりません".into())
    })?;
    let mut extracted = Audio::new(decoded.format(), samples, ChannelLayout::STEREO);
    extracted.set_rate(decoded.rate());
    extracted.set_pts(decoded.timestamp().or_else(|| decoded.pts()));

    unsafe {
        let source_frame = decoded.as_ptr();
        if source_frame.is_null() {
            return Err(YtbError::InvalidInput(
                "レイアウト不明な音声フレームの参照が不正です".into(),
            ));
        }
        let frame_channels = usize::try_from((*source_frame).ch_layout.nb_channels).unwrap_or(0);
        if frame_channels == 0 {
            return Err(YtbError::InvalidInput(
                "レイアウト不明な音声フレームのチャンネル数が不正です".into(),
            ));
        }
        let linesize = usize::try_from((*source_frame).linesize[0]).unwrap_or(0);
        let source_data = (*source_frame).extended_data;
        if source_data.is_null() {
            return Err(YtbError::InvalidInput(
                "レイアウト不明な音声フレームの extended_data が不正です".into(),
            ));
        }

        if decoded.is_packed() {
            let frame_stride = frame_channels.checked_mul(sample_bytes).ok_or_else(|| {
                YtbError::InvalidInput("音声フレームの stride が usize に収まりません".into())
            })?;
            let source_len = samples.checked_mul(frame_stride).ok_or_else(|| {
                YtbError::InvalidInput("音声フレームの byte 数が usize に収まりません".into())
            })?;
            if linesize < source_len {
                return Err(YtbError::InvalidInput(
                    "レイアウト不明な packed 音声の linesize が不足しています".into(),
                ));
            }
            let plane = *source_data;
            if plane.is_null() {
                return Err(YtbError::InvalidInput(
                    "レイアウト不明な packed 音声の plane が不正です".into(),
                ));
            }
            let source = std::slice::from_raw_parts(plane, source_len);
            let destination = extracted.data_mut(0);
            for sample_index in 0..samples {
                let source_offset = sample_index * frame_stride;
                let destination_offset = sample_index * 2 * sample_bytes;
                for output_channel in 0..2 {
                    let input_channel = if frame_channels == 1 {
                        0
                    } else {
                        output_channel
                    };
                    let input_offset = source_offset + input_channel * sample_bytes;
                    let output_offset = destination_offset + output_channel * sample_bytes;
                    destination[output_offset..output_offset + sample_bytes]
                        .copy_from_slice(&source[input_offset..input_offset + sample_bytes]);
                }
            }
        } else {
            if linesize < channel_bytes {
                return Err(YtbError::InvalidInput(
                    "レイアウト不明な planar 音声の linesize が不足しています".into(),
                ));
            }
            for output_channel in 0..2 {
                let input_channel = if frame_channels == 1 {
                    0
                } else {
                    output_channel
                };
                let plane = *source_data.add(input_channel);
                if plane.is_null() {
                    return Err(YtbError::InvalidInput(
                        "レイアウト不明な planar 音声の plane が不足しています".into(),
                    ));
                }
                let source = std::slice::from_raw_parts(plane, channel_bytes);
                extracted.data_mut(output_channel)[..channel_bytes].copy_from_slice(source);
            }
        }
    }
    Ok(extracted)
}

fn resample_frame(decoded: &Audio, core: &mut AudioDecoderCore) -> Result<Vec<f32>, YtbError> {
    if decoded.samples() == 0 {
        return Ok(Vec::new());
    }
    let scaled = decoded.samples() as u64 * u64::from(core.output_spec.sample_rate)
        / u64::from(core.input_rate.max(1));
    let capacity = usize::try_from(scaled)
        .map_err(|_| YtbError::InvalidInput("音声フレーム数が usize に収まりません".into()))?
        .saturating_add(128);
    let mut converted = Audio::new(
        Sample::F32(SampleType::Packed),
        capacity,
        core.output_layout,
    );
    core.resampler.run(decoded, &mut converted)?;
    Ok(converted_frame_samples(&converted, core.output_spec))
}

fn flush_resampler(
    core: &mut AudioDecoderCore,
    output: &mut dyn FnMut(Vec<f32>) -> Result<(), YtbError>,
) -> Result<(), YtbError> {
    for _ in 0..16 {
        let pending = core
            .resampler
            .delay()
            .map(|delay| delay.output)
            .unwrap_or(0);
        if pending <= 0 {
            break;
        }
        let capacity = usize::try_from(pending)
            .map_err(|_| YtbError::InvalidInput("resampler 遅延が usize に収まりません".into()))?
            .saturating_add(128);
        let mut converted = Audio::new(
            Sample::F32(SampleType::Packed),
            capacity,
            core.output_layout,
        );
        core.resampler.flush(&mut converted)?;
        if converted.samples() == 0 {
            break;
        }
        let chunk = converted_frame_samples(&converted, core.output_spec);
        if !chunk.is_empty() {
            output(chunk)?;
        }
    }
    Ok(())
}

fn converted_frame_samples(frame: &Audio, spec: AudioSpec) -> Vec<f32> {
    let frames = frame.samples();
    let values = frames * usize::from(spec.channels);
    if values == 0 {
        Vec::new()
    } else {
        frame.plane::<f32>(0)[..values].to_vec()
    }
}

struct StreamingDecodeTask {
    cancel: Arc<AtomicBool>,
    join: JoinHandle<()>,
    finished: mpsc::Receiver<()>,
}

struct AudioFinishNotifier(mpsc::SyncSender<()>);

impl Drop for AudioFinishNotifier {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// 音声 URL を逐次 demux/decode し、有界 PCM キューへ供給するハンドル。
pub struct StreamingAudioDecodeHandle {
    input: MediaInput,
    output_spec: AudioSpec,
    duration_seconds: f64,
    buffer: Arc<StreamingPcmBuffer>,
    task: Mutex<Option<StreamingDecodeTask>>,
    operation: Mutex<()>,
    stopped: AtomicBool,
}

impl StreamingAudioDecodeHandle {
    /// 入力を開いて音声 decoder 準備まで同期検証し、最初の decode スレッドを開始する。
    pub fn start(
        input: MediaInput,
        output_spec: AudioSpec,
        start_seconds: f64,
    ) -> Result<Self, YtbError> {
        Self::start_with_cancel(input, output_spec, start_seconds, None)
    }

    pub fn start_with_cancel(
        input: MediaInput,
        output_spec: AudioSpec,
        start_seconds: f64,
        external_cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Self, YtbError> {
        let cancel = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let prepared =
            open_streaming_audio_decoder(&input, output_spec, start_seconds, Arc::clone(&cancel))?;
        let output_spec = prepared.core.output_spec;
        let duration_seconds = prepared.media_duration_seconds();
        let buffer = Arc::new(StreamingPcmBuffer::new(
            output_spec,
            STREAMING_PCM_CAPACITY_SECONDS,
        ));
        let handle = Self {
            input,
            output_spec,
            duration_seconds,
            buffer,
            task: Mutex::new(None),
            operation: Mutex::new(()),
            stopped: AtomicBool::new(false),
        };
        handle.spawn_prepared_decoder(prepared, start_seconds, cancel);
        Ok(handle)
    }

    pub fn output_spec(&self) -> AudioSpec {
        self.output_spec
    }

    pub fn duration_seconds(&self) -> f64 {
        self.duration_seconds
    }

    pub fn buffer(&self) -> Arc<StreamingPcmBuffer> {
        Arc::clone(&self.buffer)
    }

    pub fn seek(&self, seconds: f64) -> Result<(), YtbError> {
        let _operation = self.operation.lock().expect("audio operation poisoned");
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        self.stop_task();
        self.buffer.clear();
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        self.spawn_seek_decoder(seconds);
        Ok(())
    }

    pub fn stop(&self) {
        let _operation = self.operation.lock().expect("audio operation poisoned");
        self.stopped.store(true, Ordering::Release);
        self.buffer.close();
        self.stop_task();
        self.buffer.wake_waiters();
    }

    fn spawn_prepared_decoder(
        &self,
        prepared: PreparedAudioDecoder,
        start_seconds: f64,
        cancel: Arc<AtomicBool>,
    ) {
        let (finish_sender, finished) = mpsc::sync_channel(1);
        let join = thread::spawn({
            let buffer = Arc::clone(&self.buffer);
            let cancel = Arc::clone(&cancel);
            move || {
                let _finish_notifier = AudioFinishNotifier(finish_sender);
                run_streaming_audio_decoder(prepared, start_seconds, buffer, cancel)
            }
        });
        *self.task.lock().expect("audio decode task poisoned") = Some(StreamingDecodeTask {
            cancel,
            join,
            finished,
        });
    }

    fn spawn_seek_decoder(&self, start_seconds: f64) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (finish_sender, finished) = mpsc::sync_channel(1);
        let join = thread::spawn({
            let input = self.input.clone();
            let output_spec = self.output_spec;
            let buffer = Arc::clone(&self.buffer);
            let cancel = Arc::clone(&cancel);
            let task_cancel = Arc::clone(&cancel);
            move || {
                let _finish_notifier = AudioFinishNotifier(finish_sender);
                let prepared = open_streaming_audio_decoder(
                    &input,
                    output_spec,
                    start_seconds,
                    Arc::clone(&task_cancel),
                );
                match prepared {
                    Ok(prepared) => {
                        run_streaming_audio_decoder(prepared, start_seconds, buffer, task_cancel)
                    }
                    Err(error) => {
                        if !task_cancel.load(Ordering::Acquire) {
                            buffer.set_error(error.to_string());
                        }
                    }
                }
            }
        });
        *self.task.lock().expect("audio decode task poisoned") = Some(StreamingDecodeTask {
            cancel,
            join,
            finished,
        });
    }

    fn stop_task(&self) {
        let task = self.task.lock().expect("audio decode task poisoned").take();
        if let Some(task) = task {
            task.cancel.store(true, Ordering::Release);
            self.buffer.wake_waiters();
            join_streaming_decode_task(task);
        }
    }
}

impl Drop for StreamingAudioDecodeHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn join_streaming_decode_task(task: StreamingDecodeTask) {
    join_streaming_decode_task_with_timeout(task, Duration::from_secs(2));
}

fn join_streaming_decode_task_with_timeout(task: StreamingDecodeTask, timeout: Duration) {
    if task.finished.recv_timeout(timeout).is_ok() {
        let _ = task.join.join();
    } else {
        eprintln!(
            "audio decoder thread did not stop within {:?}; detaching worker thread",
            timeout
        );
    }
}

fn open_streaming_audio_decoder(
    input: &MediaInput,
    output_spec: AudioSpec,
    start_seconds: f64,
    cancel: Arc<AtomicBool>,
) -> Result<PreparedAudioDecoder, YtbError> {
    let ictx = open_media_input_with_cancel(input, cancel)?;
    let stream = ictx
        .streams()
        .best(ffmpeg::media::Type::Audio)
        .ok_or(ffmpeg::Error::StreamNotFound)?;
    let stream_index = stream.index();
    let stream_time_base = stream.time_base();
    let stream_start_time = stream.start_time();
    let stream_duration = stream.duration();
    let context_decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())?;
    let decoder = context_decoder.decoder().audio()?;
    let mut prepared = PreparedAudioDecoder::new(
        ictx,
        stream_index,
        decoder,
        output_spec,
        stream_time_base,
        stream_start_time,
        stream_duration,
    )?;
    prepared.seek(start_seconds)?;
    Ok(prepared)
}

fn run_streaming_audio_decoder(
    mut prepared: PreparedAudioDecoder,
    start_seconds: f64,
    buffer: Arc<StreamingPcmBuffer>,
    cancel: Arc<AtomicBool>,
) {
    let result =
        decode_prepared_audio_with_cancel(&mut prepared, start_seconds, &cancel, &mut |chunk| {
            if buffer
                .push_samples(&chunk, || cancel.load(Ordering::Acquire))
                .is_err()
            {
                if cancel.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(YtbError::InvalidInput(
                        "streaming PCM キューへの書き込みに失敗しました".to_string(),
                    ))
                }
            } else {
                Ok(())
            }
        });
    if cancel.load(Ordering::Acquire) {
        return;
    }
    match result {
        Ok(()) => buffer.set_eof(),
        Err(error) => buffer.set_error(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p9e_dec_001_unrepresentable_output_layout_falls_back_to_stereo() {
        let requested = AudioSpec {
            sample_rate: 48_000,
            channels: 9,
        };
        let (_input_layout, output_layout, output_spec) =
            effective_channel_layouts(ChannelLayout::default(2), 2, requested);
        assert_eq!(output_spec.channels, 2);
        assert_eq!(output_layout, ChannelLayout::STEREO);
        assert!(!output_layout.is_empty());
    }

    #[test]
    fn p9e_dec_002_unrepresentable_input_layout_also_uses_safe_stereo_fallback() {
        let requested = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let (input_layout, output_layout, output_spec) =
            effective_channel_layouts(ChannelLayout::default(9), 9, requested);
        assert_eq!(output_spec.channels, 2);
        assert_eq!(input_layout, ChannelLayout::STEREO);
        assert_eq!(output_layout, ChannelLayout::STEREO);
    }

    fn unspecified_layout(channels: i32) -> ChannelLayout {
        unsafe {
            let mut layout: ffmpeg::ffi::AVChannelLayout = std::mem::zeroed();
            layout.order = ffmpeg::ffi::AVChannelOrder::AV_CHANNEL_ORDER_UNSPEC;
            layout.nb_channels = channels;
            ChannelLayout::from(layout)
        }
    }

    #[test]
    fn p9e_dec_003_unspecified_nine_channel_input_extracts_only_front_pair() {
        let layout = unspecified_layout(9);
        assert!(layout.is_empty());
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 2, layout);
        let samples = frame.plane_mut::<f32>(0);
        for sample_index in 0..2 {
            for channel in 0..9 {
                samples[sample_index * 9 + channel] = 100.0 + channel as f32;
            }
        }
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        let extracted_samples = extracted.plane::<f32>(0);
        assert_eq!(extracted_samples, &[100.0, 101.0, 100.0, 101.0]);
    }

    #[test]
    fn p9e_dec_004_actual_two_channel_frame_is_copied_within_its_own_stride() {
        let layout = unspecified_layout(2);
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 2, layout);
        frame
            .plane_mut::<f32>(0)
            .copy_from_slice(&[10.0, 11.0, 20.0, 21.0]);
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        assert_eq!(extracted.plane::<f32>(0), &[10.0, 11.0, 20.0, 21.0]);
    }

    #[test]
    fn p9e_dec_005_single_channel_frame_is_duplicated_to_front_pair() {
        let layout = unspecified_layout(1);
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 2, layout);
        frame.plane_mut::<f32>(0).copy_from_slice(&[10.0, 20.0]);
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        assert_eq!(extracted.plane::<f32>(0), &[10.0, 10.0, 20.0, 20.0]);
    }

    #[test]
    fn p9e_dec_006_planar_input_copies_only_first_two_planes() {
        let layout = unspecified_layout(9);
        let mut frame = Audio::new(Sample::F32(SampleType::Planar), 2, layout);
        frame.plane_mut::<f32>(0).copy_from_slice(&[10.0, 20.0]);
        frame.plane_mut::<f32>(1).copy_from_slice(&[11.0, 21.0]);
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        assert_eq!(extracted.plane::<f32>(0), &[10.0, 20.0]);
        assert_eq!(extracted.plane::<f32>(1), &[11.0, 21.0]);
    }

    #[test]
    fn p9e_dec_007_short_packed_linesize_is_rejected_before_slice_creation() {
        let layout = unspecified_layout(2);
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 2, layout);
        unsafe {
            (*frame.as_mut_ptr()).linesize[0] = 4;
        }
        assert!(extract_front_channel_frame(&frame).is_err());
    }

    #[test]
    fn p9e_dec_008_best_effort_timestamp_is_preserved() {
        let layout = unspecified_layout(2);
        let mut frame = Audio::new(Sample::F32(SampleType::Packed), 1, layout);
        unsafe {
            (*frame.as_mut_ptr()).best_effort_timestamp = 12_345;
        }
        let extracted = extract_front_channel_frame(&frame).expect("front extraction");
        assert_eq!(extracted.pts(), Some(12_345));
    }
}
