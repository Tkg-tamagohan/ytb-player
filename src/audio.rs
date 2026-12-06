use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};

use crate::clock::AudioClock;
use crate::error::YtbError;
use crate::model::{
    AudioSpec, AudioTrack, OutputSampleFormat, PlaybackControl, StreamingPcmBuffer,
};

/// 音声トラック、消費クロック、制御状態をまとめた再生単位。
pub struct PlaybackShared {
    pub track: AudioTrack,
    stream: Option<Arc<StreamingPcmBuffer>>,
    pub clock: AudioClock,
    control: Mutex<PlaybackControl>,
    ready: AtomicBool,
    eof_notified: AtomicBool,
    seek_epoch: AtomicU64,
    seek_in_progress: AtomicBool,
    speed_state: Mutex<SpeedResampleState>,
}

/// 倍速再生のための線形補間リサンプル状態。
/// 入力フレーム位置を小数で保持し、出力ごとに speed 倍だけ進める。
pub struct SpeedResampleState {
    /// 入力フレーム位置の小数部。整数部は clock.consumed_frames。
    pub fraction: f64,
    /// streaming 入力で interpolation に使う未消費フレームの scratch（インターリーブ）。
    pub scratch: std::collections::VecDeque<f32>,
}

impl SpeedResampleState {
    fn new() -> Self {
        Self {
            fraction: 0.0,
            scratch: std::collections::VecDeque::new(),
        }
    }

    fn reset(&mut self) {
        self.fraction = 0.0;
        self.scratch.clear();
    }
}

impl PlaybackShared {
    pub fn new(track: AudioTrack, control: PlaybackControl, start_seconds: f64) -> Arc<Self> {
        Self::with_stream(track, control, start_seconds, None)
    }

    pub fn new_streaming(
        track: AudioTrack,
        control: PlaybackControl,
        start_seconds: f64,
        stream: Arc<StreamingPcmBuffer>,
    ) -> Arc<Self> {
        Self::with_stream(track, control, start_seconds, Some(stream))
    }

    fn with_stream(
        track: AudioTrack,
        control: PlaybackControl,
        start_seconds: f64,
        stream: Option<Arc<StreamingPcmBuffer>>,
    ) -> Arc<Self> {
        let spec = track.spec;
        Arc::new(Self {
            track,
            stream,
            clock: AudioClock::new(spec, start_seconds),
            control: Mutex::new(control),
            ready: AtomicBool::new(false),
            eof_notified: AtomicBool::new(false),
            seek_epoch: AtomicU64::new(0),
            seek_in_progress: AtomicBool::new(false),
            speed_state: Mutex::new(SpeedResampleState::new()),
        })
    }

    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn control(&self) -> PlaybackControl {
        *self.control.lock().expect("playback control poisoned")
    }

    pub fn set_paused(&self, paused: bool) {
        self.control
            .lock()
            .expect("playback control poisoned")
            .paused = paused;
    }

    pub fn set_volume(&self, volume: f64) {
        self.control
            .lock()
            .expect("playback control poisoned")
            .volume = volume;
    }

    pub fn set_speed(&self, speed: f64) {
        self.control
            .lock()
            .expect("playback control poisoned")
            .speed = speed;
    }

    pub fn request_stop(&self) {
        self.control.lock().expect("playback control poisoned").stop = true;
    }

    /// 出力ストリームだけを再構築させる。再生位置は AudioClock をそのまま引き継ぐ。
    pub fn request_output_rebuild(&self) -> u64 {
        let mut control = self.control.lock().expect("playback control poisoned");
        control.output_epoch = control.output_epoch.wrapping_add(1);
        control.output_epoch
    }

    pub fn output_epoch(&self) -> u64 {
        self.control
            .lock()
            .expect("playback control poisoned")
            .output_epoch
    }

    pub fn position_seconds(&self) -> f64 {
        self.clock.position_seconds(self.track.duration)
    }

    pub fn total_frames(&self) -> u64 {
        if self.stream.is_some() {
            if self.track.duration.is_finite() && self.track.duration > 0.0 {
                (self.track.duration * f64::from(self.track.spec.sample_rate)).round() as u64
            } else {
                u64::MAX
            }
        } else {
            self.track.frame_count()
        }
    }

    pub fn streaming_buffer(&self) -> Option<Arc<StreamingPcmBuffer>> {
        self.stream.as_ref().map(Arc::clone)
    }

    pub fn stream_error(&self) -> Option<String> {
        self.stream.as_ref().and_then(|stream| stream.error())
    }

    pub fn is_eof(&self) -> bool {
        if let Some(stream) = &self.stream {
            let scratch_pending = self
                .speed_state
                .lock()
                .expect("speed state poisoned")
                .scratch
                .len();
            return stream.is_eof() && stream.buffered_frames() == 0 && scratch_pending == 0;
        }
        self.clock.consumed_frames() >= self.track.frame_count()
    }

    pub fn begin_seek(&self) {
        self.seek_in_progress.store(true, Ordering::Release);
        self.seek_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub fn finish_seek(&self, seconds: f64) {
        self.clock.seek_to(seconds, self.total_frames());
        self.eof_notified.store(false, Ordering::Release);
        self.seek_in_progress.store(false, Ordering::Release);
        self.speed_state
            .lock()
            .expect("speed state poisoned")
            .reset();
    }

    pub fn seek_epoch(&self) -> u64 {
        self.seek_epoch.load(Ordering::Acquire)
    }

    pub fn is_seeking(&self) -> bool {
        self.seek_in_progress.load(Ordering::Acquire)
    }

    pub fn claim_eof_notification(&self) -> Option<u64> {
        if self.seek_in_progress.load(Ordering::Acquire) {
            return None;
        }
        let epoch = self.seek_epoch();
        self.eof_notified
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| epoch)
    }
}

/// 音声出力バックエンドの共通境界。
pub trait AudioSink: Send + Sync {
    fn spec(&self) -> AudioSpec;
    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError>;

    /// 出力先名がこのシンクで解釈できるかを返す。
    /// デバイス選択を持たないシンクは `auto` だけを受理する。
    fn supports_output_device(&self, device_name: &str) -> bool {
        device_name == "auto"
    }

    /// 実行時の出力先指定でストリームを開始する。
    /// デバイス選択を持たないシンクは `auto` だけを受理する。
    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        if device_name == "auto" {
            self.start(playback, on_eof)
        } else {
            Err(YtbError::InvalidInput(format!(
                "この音声シンクでは出力デバイスを選択できません: {device_name}"
            )))
        }
    }
}

/// スレッド終了待ちだけを持つ音声シンクハンドル。
pub struct AudioSinkHandle {
    join: Option<JoinHandle<()>>,
}

impl AudioSinkHandle {
    pub fn stop_and_join(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 実デバイスを使わず、時間経過で音声消費を進めるヘッドレス検証用シンク。
pub struct NullAudioSink {
    spec: AudioSpec,
}

impl NullAudioSink {
    pub fn new() -> Self {
        Self {
            spec: AudioSpec::null_default(),
        }
    }
}

impl Default for NullAudioSink {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSink for NullAudioSink {
    fn spec(&self) -> AudioSpec {
        self.spec
    }

    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        let output_epoch = playback.output_epoch();
        let join = thread::spawn(move || run_null_sink(playback, output_epoch, on_eof));
        Ok(AudioSinkHandle { join: Some(join) })
    }

    fn supports_output_device(&self, _device_name: &str) -> bool {
        true
    }

    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        _device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        // NullAudioSink はヘッドレス検証用の仮想デバイスなので、任意の名前を受理して
        // ストリーム再構築と AudioClock 連続性の検証に使えるようにする。
        self.start(playback, on_eof)
    }
}

fn run_null_sink(
    playback: Arc<PlaybackShared>,
    output_epoch: u64,
    on_eof: Box<dyn Fn(u64) + Send>,
) {
    let mut last = Instant::now();
    let mut fractional_frames = 0.0;
    loop {
        thread::sleep(Duration::from_millis(5));
        let control = playback.control();
        if control.stop || control.output_epoch != output_epoch {
            return;
        }
        if !playback.is_ready() {
            continue;
        }
        let elapsed = last.elapsed();
        if elapsed < Duration::from_millis(5) {
            continue;
        }
        last = Instant::now();
        if control.paused || playback.is_seeking() {
            continue;
        }
        fractional_frames += elapsed.as_secs_f64()
            * f64::from(playback.track.spec.sample_rate)
            * control.speed.max(0.0);
        let frames = fractional_frames.floor() as u64;
        fractional_frames -= frames as f64;
        if frames == 0 {
            continue;
        }
        if let Some(stream) = playback.streaming_buffer() {
            let requested = usize::try_from(frames).unwrap_or(usize::MAX);
            let consumed = stream.discard_frames(requested as u64);
            playback.clock.advance(consumed);
        } else {
            playback
                .clock
                .advance_up_to(frames, playback.total_frames());
        }
        if playback.is_eof() {
            if let Some(epoch) = playback.claim_eof_notification() {
                on_eof(epoch);
            }
        }
    }
}

/// cpal の既定出力デバイスを使うシンク。
pub struct CpalAudioSink {
    spec: AudioSpec,
}

fn supported_output_sample_format(format: SampleFormat) -> Option<OutputSampleFormat> {
    match format {
        SampleFormat::F32 => Some(OutputSampleFormat::F32),
        SampleFormat::I16 => Some(OutputSampleFormat::I16),
        SampleFormat::U16 => Some(OutputSampleFormat::U16),
        SampleFormat::I32 => Some(OutputSampleFormat::I32),
        _ => None,
    }
}

fn output_config_for_device(
    device: &cpal::Device,
) -> Result<(AudioSpec, OutputSampleFormat), YtbError> {
    let default = device.default_output_config().map_err(|error| {
        YtbError::InvalidInput(format!("音声出力形式を取得できません: {error}"))
    })?;
    if let Some(sample_format) = supported_output_sample_format(default.sample_format()) {
        return Ok((
            AudioSpec {
                sample_rate: default.sample_rate(),
                channels: default.channels(),
            },
            sample_format,
        ));
    }
    let mut configs = device.supported_output_configs().map_err(|error| {
        YtbError::InvalidInput(format!("対応音声出力形式を列挙できません: {error}"))
    })?;
    configs
        .find_map(|range| {
            supported_output_sample_format(range.sample_format()).map(|sample_format| {
                let config = range.with_max_sample_rate();
                (
                    AudioSpec {
                        sample_rate: config.sample_rate(),
                        channels: config.channels(),
                    },
                    sample_format,
                )
            })
        })
        .ok_or_else(|| {
            YtbError::InvalidInput("対応している音声出力 sample format がありません".to_string())
        })
}

impl CpalAudioSink {
    pub fn new() -> Result<Self, YtbError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| {
            YtbError::InvalidInput("既定音声出力デバイスがありません".to_string())
        })?;
        let (spec, _) = output_config_for_device(&device)?;
        Ok(Self { spec })
    }
}

impl AudioSink for CpalAudioSink {
    fn spec(&self) -> AudioSpec {
        self.spec
    }

    fn start(
        &self,
        playback: Arc<PlaybackShared>,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        self.start_on_device(playback, "auto", on_eof)
    }

    fn supports_output_device(&self, device_name: &str) -> bool {
        device_name == "auto" || find_output_device(device_name).is_ok()
    }

    fn start_on_device(
        &self,
        playback: Arc<PlaybackShared>,
        device_name: &str,
        on_eof: Box<dyn Fn(u64) + Send>,
    ) -> Result<AudioSinkHandle, YtbError> {
        let device = if device_name == "auto" {
            cpal::default_host()
                .default_output_device()
                .ok_or_else(|| {
                    YtbError::InvalidInput("既定音声出力デバイスがありません".to_string())
                })?
        } else {
            find_output_device(device_name)?
        };
        let (spec, sample_format) = output_config_for_device(&device)?;
        start_cpal_output(device, spec, sample_format, playback, on_eof)
    }
}

#[cfg(any(windows, test))]
fn strip_wasapi_endpoint_prefix(endpoint_id: &str) -> &str {
    endpoint_id
        .strip_prefix("{0.0.0.00000000}.")
        .unwrap_or(endpoint_id)
}

#[cfg(test)]
fn wasapi_mpv_device_name(endpoint_id: &str) -> String {
    format!("wasapi/{}", strip_wasapi_endpoint_prefix(endpoint_id))
}

fn sanitize_audio_device_text(value: &str) -> String {
    value
        .replace('\'', "_")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

fn device_identity_parts(device: &cpal::Device) -> Option<(String, String)> {
    let id = device.id().ok()?;
    let raw = id.id();
    #[cfg(windows)]
    let raw = if id.host() == cpal::HostId::Wasapi {
        strip_wasapi_endpoint_prefix(raw)
    } else {
        raw
    };
    if raw.is_empty() {
        None
    } else {
        Some((id.host().to_string(), raw.to_string()))
    }
}

fn backend_device_name(host: &str, raw: &str) -> String {
    sanitize_audio_device_text(&format!("{host}/{raw}"))
}

/// mpv の `audio-device` 値に合わせた一意なデバイス名。
/// WASAPI では `wasapi/{guid}`、ALSA 等では `<host>/<device-id>` を使う。
fn output_device_name(device: &cpal::Device) -> String {
    if let Some((host, raw)) = device_identity_parts(device) {
        return backend_device_name(&host, &raw);
    }
    sanitize_audio_device_text(&device.to_string())
}

fn output_device_matches(device: &cpal::Device, device_name: &str) -> bool {
    let canonical = output_device_name(device);
    if device_name == canonical
        || device_name == device.to_string()
        || device_name == sanitize_audio_device_text(&device.to_string())
    {
        return true;
    }
    if let Some((host, raw)) = device_identity_parts(device) {
        let prefixed = format!("{host}/{raw}");
        if device_name.eq_ignore_ascii_case(&prefixed) || device_name.eq_ignore_ascii_case(&raw) {
            return true;
        }
        if let Some((requested_host, requested_raw)) = device_name.split_once('/') {
            return requested_host.eq_ignore_ascii_case(&host)
                && requested_raw.eq_ignore_ascii_case(&raw);
        }
    }
    false
}

fn output_device_description(device: &cpal::Device) -> String {
    let description = device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| device.to_string());
    sanitize_audio_device_text(&description)
}

fn find_output_device(device_name: &str) -> Result<cpal::Device, YtbError> {
    let host = cpal::default_host();
    let mut devices = host.output_devices().map_err(|error| {
        YtbError::InvalidInput(format!("音声出力デバイスを列挙できません: {error}"))
    })?;
    devices
        .find(|device| output_device_matches(device, device_name))
        .ok_or_else(|| {
            YtbError::InvalidInput(format!("音声出力デバイスが見つかりません: {device_name}"))
        })
}

fn start_cpal_output(
    device: cpal::Device,
    spec: AudioSpec,
    sample_format: OutputSampleFormat,
    playback: Arc<PlaybackShared>,
    on_eof: Box<dyn Fn(u64) + Send>,
) -> Result<AudioSinkHandle, YtbError> {
    let output_epoch = playback.output_epoch();
    let (startup_tx, startup_rx) = sync_channel(1);
    let join = thread::spawn(move || {
        run_cpal_sink(
            device,
            spec,
            sample_format,
            playback,
            output_epoch,
            on_eof,
            startup_tx,
        );
    });
    match startup_rx.recv() {
        Ok(Ok(())) => Ok(AudioSinkHandle { join: Some(join) }),
        Ok(Err(error)) => {
            let _ = join.join();
            Err(error)
        }
        Err(_) => {
            let _ = join.join();
            Err(YtbError::InvalidInput(
                "音声出力スレッドが開始前に終了しました".to_string(),
            ))
        }
    }
}

fn run_cpal_sink(
    device: cpal::Device,
    spec: AudioSpec,
    sample_format: OutputSampleFormat,
    playback: Arc<PlaybackShared>,
    output_epoch: u64,
    on_eof: Box<dyn Fn(u64) + Send>,
    startup_tx: std::sync::mpsc::SyncSender<Result<(), YtbError>>,
) {
    let config = cpal::StreamConfig {
        channels: spec.channels,
        sample_rate: spec.sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let stream = match sample_format {
        OutputSampleFormat::F32 => {
            build_cpal_stream::<f32>(&device, config, playback.clone(), on_eof)
        }
        OutputSampleFormat::I16 => {
            build_cpal_stream::<i16>(&device, config, playback.clone(), on_eof)
        }
        OutputSampleFormat::U16 => {
            build_cpal_stream::<u16>(&device, config, playback.clone(), on_eof)
        }
        OutputSampleFormat::I32 => {
            build_cpal_stream::<i32>(&device, config, playback.clone(), on_eof)
        }
    };
    let stream = match stream {
        Ok(stream) => stream,
        Err(error) => {
            let _ = startup_tx.send(Err(error));
            return;
        }
    };
    if let Err(error) = stream.play() {
        let _ = startup_tx.send(Err(YtbError::InvalidInput(format!(
            "音声出力を開始できません: {error}"
        ))));
        return;
    }
    let _ = startup_tx.send(Ok(()));
    loop {
        let control = playback.control();
        if control.stop || control.output_epoch != output_epoch {
            drop(stream);
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn build_cpal_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    playback: Arc<PlaybackShared>,
    on_eof: Box<dyn Fn(u64) + Send>,
) -> Result<cpal::Stream, YtbError>
where
    T: SizedSample + Sample + FromSample<f32>,
{
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                let reached_eof = fill_output(data, &playback, config.channels, config.sample_rate);
                if reached_eof {
                    if let Some(epoch) = playback.claim_eof_notification() {
                        on_eof(epoch);
                    }
                }
            },
            move |error| {
                tracing::warn!(%error, "cpal 出力コールバックエラー");
            },
            None,
        )
        .map_err(|error| YtbError::InvalidInput(format!("音声出力ストリームを作れません: {error}")))
}

fn fill_output<T>(
    data: &mut [T],
    playback: &Arc<PlaybackShared>,
    output_channels: u16,
    output_sample_rate: u32,
) -> bool
where
    T: Sample + FromSample<f32>,
{
    let control = playback.control();
    for sample in data.iter_mut() {
        *sample = T::from_sample(0.0_f32);
    }
    if !playback.is_ready() {
        return false;
    }
    if control.paused || playback.is_seeking() {
        return false;
    }
    let input_channels = usize::from(playback.track.spec.channels);
    let output_channels = usize::from(output_channels);
    if input_channels == 0 || output_channels == 0 {
        return true;
    }
    let output_frames = data.len() / output_channels;
    if output_frames == 0 {
        return playback.is_eof();
    }
    let volume = (control.volume / 100.0) as f32;
    let rate_ratio = f64::from(playback.track.spec.sample_rate) / f64::from(output_sample_rate);
    let speed = control.speed.max(0.0) * rate_ratio;
    // 倍速再生で stream から取り出済みのフレームが scratch に残っていると、
    // 等速の fast path ではそれらを読み飛ばして音声が欠ける。
    // 未消費分がある間はリサンプル経路で drain し、EOF 判定の対象からも外れないようにする。
    let scratch_pending = playback.streaming_buffer().is_some() && {
        let state = playback.speed_state.lock().expect("speed state poisoned");
        !state.scratch.is_empty() || state.fraction != 0.0
    };
    let unchanged_format = playback.track.spec.sample_rate == output_sample_rate
        && playback.track.spec.channels == output_channels as u16;
    if (control.speed - 1.0).abs() < f64::EPSILON && unchanged_format && !scratch_pending {
        if let Some(stream) = playback.streaming_buffer() {
            let copied = stream.pop_frames(output_frames, |index, source| {
                data[index] = T::from_sample(source * volume);
            });
            if copied > 0 {
                playback.clock.advance(copied as u64);
            }
        } else {
            let start_frame = playback.clock.consumed_frames();
            let total_frames = playback.track.frame_count();
            let copy_frames =
                (total_frames.saturating_sub(start_frame) as usize).min(output_frames);
            for frame in 0..copy_frames {
                let source_frame = (start_frame as usize) + frame;
                for channel in 0..input_channels {
                    let source =
                        playback.track.samples[source_frame * input_channels + channel] * volume;
                    data[frame * input_channels + channel] = T::from_sample(source);
                }
            }
            if copy_frames > 0 {
                playback.clock.advance(copy_frames as u64);
            }
        }
        return playback.is_eof();
    }
    if let Some(stream) = playback.streaming_buffer() {
        fill_output_streaming_speed::<T>(
            data,
            playback,
            &stream,
            output_frames,
            input_channels,
            output_channels,
            volume,
            speed,
        );
    } else {
        fill_output_memory_speed::<T>(
            data,
            playback,
            output_frames,
            input_channels,
            output_channels,
            volume,
            speed,
        );
    }
    playback.is_eof()
}

fn split_input_position(position: f64) -> (u64, f64) {
    // 48 kHz -> 44.1 kHz のような有理数比でも、binary64 では 480.0 が
    // 479.99999999999994 になる。クロックを 1 フレームずつ後ろへ残さないよう、
    // 丸め誤差程度の整数近傍だけを整数へ正規化する。
    let rounded = position.round();
    if (position - rounded).abs() < 1e-9 {
        (rounded.max(0.0) as u64, 0.0)
    } else {
        let consumed = position.floor().max(0.0) as u64;
        (consumed, position - consumed as f64)
    }
}

fn mapped_input_sample(
    input_channels: usize,
    output_channels: usize,
    output_channel: usize,
    mut sample_at: impl FnMut(usize) -> f32,
) -> f32 {
    if output_channels == 1 && input_channels > 1 {
        let sum: f32 = (0..input_channels).map(&mut sample_at).sum();
        return sum / input_channels as f32;
    }
    if input_channels == 1 {
        // モノラルは FL/FR だけへ同値出力し、FC/LFE/リアへは出さない。
        return if output_channel <= 1 {
            sample_at(0)
        } else {
            0.0
        };
    }
    if output_channel < input_channels && output_channel <= 1 {
        return sample_at(output_channel);
    }
    if input_channels > 2 && output_channel < input_channels {
        return sample_at(output_channel);
    }
    0.0
}

/// メモリ上の PCM を線形補間で出力デバイス形式へ変換しながら消費する。
/// `speed` は出力 1 フレームあたりに進める入力フレーム数で、デバイスレート差も含む。
fn fill_output_memory_speed<T>(
    data: &mut [T],
    playback: &Arc<PlaybackShared>,
    output_frames: usize,
    input_channels: usize,
    output_channels: usize,
    volume: f32,
    speed: f64,
) where
    T: Sample + FromSample<f32>,
{
    let total_frames = playback.track.frame_count();
    let start_frame = playback.clock.consumed_frames();
    let mut state = playback.speed_state.lock().expect("speed state poisoned");
    let mut position = start_frame as f64 + state.fraction;
    for frame in 0..output_frames {
        if position >= total_frames as f64 {
            break;
        }
        let index = position.floor() as usize;
        let frac = (position - index as f64) as f32;
        let next = (index + 1).min(total_frames.saturating_sub(1) as usize);
        for output_channel in 0..output_channels {
            let sample = mapped_input_sample(
                input_channels,
                output_channels,
                output_channel,
                |input_channel| {
                    let a = playback.track.samples[index * input_channels + input_channel];
                    let b = playback.track.samples[next * input_channels + input_channel];
                    a + (b - a) * frac
                },
            ) * volume;
            data[frame * output_channels + output_channel] = T::from_sample(sample);
        }
        position += speed;
    }
    let (consumed, fraction) = split_input_position(position);
    state.fraction = fraction;
    if consumed > start_frame {
        playback
            .clock
            .advance_up_to(consumed - start_frame, total_frames);
    }
}

/// streaming PCM を線形補間で出力デバイス形式へ変換しながら消費する。
/// scratch に未消費入力フレームを保持し、EOF 判定が残フレームを見落とさないようにする。
#[allow(clippy::too_many_arguments)]
fn fill_output_streaming_speed<T>(
    data: &mut [T],
    playback: &Arc<PlaybackShared>,
    stream: &Arc<StreamingPcmBuffer>,
    output_frames: usize,
    input_channels: usize,
    output_channels: usize,
    volume: f32,
    speed: f64,
) where
    T: Sample + FromSample<f32>,
{
    let mut state = playback.speed_state.lock().expect("speed state poisoned");
    // position は scratch 先頭からの小数入力フレーム位置。
    let mut position = state.fraction;
    for frame in 0..output_frames {
        let index = position.floor().max(0.0) as usize;
        // index + 1 フレーム目まで scratch に必要。
        while state.scratch.len() < (index + 2) * input_channels {
            let before = state.scratch.len();
            stream.pop_frames(1024, |_, sample| state.scratch.push_back(sample));
            if state.scratch.len() == before {
                break;
            }
        }
        let available_frames = state.scratch.len() / input_channels;
        if index >= available_frames {
            break;
        }
        let frac = (position - position.floor()) as f32;
        let has_next = index + 1 < available_frames;
        for output_channel in 0..output_channels {
            let sample = mapped_input_sample(
                input_channels,
                output_channels,
                output_channel,
                |input_channel| {
                    let a = state.scratch[index * input_channels + input_channel];
                    let b = if has_next {
                        state.scratch[(index + 1) * input_channels + input_channel]
                    } else {
                        a
                    };
                    a + (b - a) * frac
                },
            ) * volume;
            data[frame * output_channels + output_channel] = T::from_sample(sample);
        }
        position += speed;
    }
    let (consumed, fraction) = split_input_position(position);
    let consumed = consumed as usize;
    state.fraction = fraction;
    if consumed > 0 {
        let drop_frames = consumed.min(state.scratch.len() / input_channels);
        if drop_frames > 0 {
            state.scratch.drain(..drop_frames * input_channels);
            playback.clock.advance(drop_frames as u64);
        }
    }
}

/// 自動選択または環境変数指定に応じた音声シンクを作る。
pub fn select_audio_sink() -> Arc<dyn AudioSink> {
    if std::env::var("YTB_PLAYER_AUDIO").ok().as_deref() == Some("null") {
        return Arc::new(NullAudioSink::new());
    }
    match CpalAudioSink::new() {
        Ok(sink) => Arc::new(sink),
        Err(error) => {
            tracing::warn!(%error, "実音声デバイスを使えないため NullAudioSink へ退避");
            Arc::new(NullAudioSink::new())
        }
    }
}

/// mpv `--audio-device=help` 互換の列挙文字列を返す。
pub fn audio_device_help() -> String {
    let mut output =
        String::from("List of detected audio devices:\n  'auto' (Autoselect device)\n");
    let host = cpal::default_host();
    if let Ok(devices) = host.output_devices() {
        for device in devices {
            let name = output_device_name(&device);
            let description = output_device_description(&device);
            output.push_str(&format!("  '{name}' ({description})\n"));
        }
    }
    output
}

#[cfg(test)]
mod tests {
    fn fill_test_output<T>(data: &mut [T], playback: &Arc<PlaybackShared>) -> bool
    where
        T: Sample + FromSample<f32>,
    {
        fill_output(
            data,
            playback,
            playback.track.spec.channels,
            playback.track.spec.sample_rate,
        )
    }
    use super::*;

    fn test_track(frames: usize) -> AudioTrack {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        AudioTrack {
            spec,
            samples: vec![0.5; frames * 2],
            duration: frames as f64 / 48_000.0,
            title: "test".to_string(),
        }
    }

    #[test]
    fn fill_output_advances_clock_and_reports_eof() {
        let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 8];
        assert!(fill_test_output(&mut data, &playback));
        assert_eq!(playback.clock.consumed_frames(), 4);
        assert!(data.iter().all(|sample| *sample == 0.5));
    }

    #[test]
    fn fill_output_does_not_advance_while_paused() {
        let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(true, 100.0), 0.0);
        playback.mark_ready();
        let mut data = [1.0_f32; 8];
        assert!(!fill_test_output(&mut data, &playback));
        assert_eq!(playback.clock.consumed_frames(), 0);
        assert!(data.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn fill_output_does_not_report_eof_while_paused() {
        let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        playback
            .clock
            .seek_to(4.0 / 48_000.0, playback.track.frame_count());
        playback.set_paused(true);
        let mut data = [1.0_f32; 8];
        assert!(!fill_test_output(&mut data, &playback));
        assert!(playback.is_eof());
    }

    #[test]
    fn p6_aud_002_audio_device_help_uses_host_ui_line_shape() {
        let help = audio_device_help();
        assert!(help.lines().any(|line| line.trim().starts_with("'auto' (")));
    }

    #[test]
    fn p6_aud_003_wasapi_device_name_uses_mpv_endpoint_shape() {
        assert_eq!(
            wasapi_mpv_device_name("{0.0.0.00000000}.{518d0545-7f74-4937-8b72-f451bd455d1a}"),
            "wasapi/{518d0545-7f74-4937-8b72-f451bd455d1a}"
        );
        assert_eq!(
            wasapi_mpv_device_name("{518d0545-7f74-4937-8b72-f451bd455d1a}"),
            "wasapi/{518d0545-7f74-4937-8b72-f451bd455d1a}"
        );
    }
    #[test]
    fn p3_seek_001_output_does_not_consume_while_seek_is_in_progress() {
        let playback = PlaybackShared::new(test_track(4), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        playback.begin_seek();
        let mut data = [1.0_f32; 8];
        assert!(!fill_test_output(&mut data, &playback));
        assert_eq!(playback.clock.consumed_frames(), 0);
        playback.finish_seek(0.0);
        assert!(fill_test_output(&mut data, &playback));
    }
    #[test]
    fn p4_speed_001_memory_track_consumes_input_frames_at_speed_rate() {
        // 等速 2 倍では 4 出力フレームで入力 8 フレームを消費する。
        let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
        playback.set_speed(2.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 8];
        assert!(
            !fill_test_output(&mut data, &playback),
            "32 フレーム中 8 フレーム消費では eof ではない"
        );
        assert_eq!(playback.clock.consumed_frames(), 8);
    }

    #[test]
    fn p4_speed_002_half_speed_consumes_half_input_frames() {
        let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
        playback.set_speed(0.5);
        playback.mark_ready();
        let mut data = [0.0_f32; 8];
        fill_test_output(&mut data, &playback);
        assert_eq!(playback.clock.consumed_frames(), 2);
    }

    #[test]
    fn p4_speed_003_fractional_position_carries_across_callbacks() {
        // 0.5 倍速で奇数フレームを消費すると端数が次コールへ持ち越される。
        let playback = PlaybackShared::new(test_track(32), PlaybackControl::new(false, 100.0), 0.0);
        playback.set_speed(0.5);
        playback.mark_ready();
        let mut first = [0.0_f32; 2];
        let mut second = [0.0_f32; 2];
        fill_test_output(&mut first, &playback);
        fill_test_output(&mut second, &playback);
        assert_eq!(playback.clock.consumed_frames(), 1);
    }

    #[test]
    fn p4_speed_005_streaming_roundtrip_to_normal_speed_does_not_drop_frames() {
        // 倍速から等速へ戻したとき、scratch に取り出し済みのフレームが
        // 残っていても欠落させず EOF まで消費できること。
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let buffer = std::sync::Arc::new(StreamingPcmBuffer::new(spec, 12.0));
        let total_frames = 96_usize;
        let samples = vec![0.5_f32; total_frames * 2];
        buffer.push_samples(&samples, || false).unwrap();
        buffer.set_eof();
        let track = AudioTrack {
            spec,
            samples: Vec::new(),
            duration: total_frames as f64 / 48_000.0,
            title: "test".to_string(),
        };
        let playback = PlaybackShared::new_streaming(
            track,
            PlaybackControl::new(false, 100.0),
            0.0,
            std::sync::Arc::clone(&buffer),
        );
        playback.set_speed(2.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 8];
        fill_test_output(&mut data, &playback);
        let consumed_at_speed = playback.clock.consumed_frames();
        assert!(consumed_at_speed > 0, "倍速で消費が進んでいない");
        // 等速へ戻して残りをすべて消費する。
        playback.set_speed(1.0);
        let mut eof = false;
        for _ in 0..64 {
            let mut chunk = [0.0_f32; 16];
            if fill_test_output(&mut chunk, &playback) {
                eof = true;
                break;
            }
        }
        assert!(
            eof,
            "等速へ戻したあと EOF へ到達しない（scratch のフレームが欠落した可能性）"
        );
        assert_eq!(
            playback.clock.consumed_frames(),
            total_frames as u64,
            "入力フレームをすべて消費していない"
        );
    }

    #[test]
    fn p6_aud_004_output_rate_conversion_keeps_input_clock_ratio() {
        // 48 kHz 入力を 44.1 kHz 出力へ出すとき、441 出力フレームで
        // 480 入力フレームを消費する。再生速度とは独立したデバイスレート差の変換。
        let playback =
            PlaybackShared::new(test_track(1_000), PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let mut data = vec![0.0_f32; 441];
        assert!(!fill_output(&mut data, &playback, 1, 44_100));
        assert_eq!(playback.clock.consumed_frames(), 480);
    }

    #[test]
    fn p6_aud_009_backend_device_name_is_stable_and_single_line() {
        assert_eq!(
            backend_device_name("alsa", "hw:CARD=PCH,DEV=0"),
            "alsa/hw:CARD=PCH,DEV=0"
        );
        assert_eq!(
            backend_device_name("alsa", "line-one\nline-two's"),
            "alsa/line-one line-two_s"
        );
    }

    #[test]
    fn p6_aud_005_stereo_to_mono_downmixes_channels() {
        let mut track = test_track(4);
        track.samples = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 1];
        fill_output(&mut data, &playback, 1, 48_000);
        assert_eq!(data[0], 0.5);
    }

    #[test]
    fn p6_aud_006_mono_to_stereo_duplicates_channel() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 1,
        };
        let track = AudioTrack {
            spec,
            samples: vec![0.25, 0.5],
            duration: 2.0 / 48_000.0,
            title: "test".to_string(),
        };
        let playback = PlaybackShared::new(track, PlaybackControl::new(false, 100.0), 0.0);
        playback.mark_ready();
        let mut data = [0.0_f32; 4];
        fill_output(&mut data, &playback, 2, 48_000);
        assert_eq!(&data[..2], &[0.25, 0.25]);
        assert_eq!(&data[2..4], &[0.5, 0.5]);
    }

    #[test]
    fn p9e_aud_001_stereo_to_surround_outputs_exact_silence_after_front_pair() {
        let samples = [0.25_f32, -0.5];
        for output_channels in [6_usize, 8] {
            for output_channel in 0..output_channels {
                let sample =
                    mapped_input_sample(2, output_channels, output_channel, |input_channel| {
                        samples[input_channel]
                    });
                let expected = match output_channel {
                    0 => 0.25,
                    1 => -0.5,
                    _ => 0.0,
                };
                assert_eq!(
                    sample, expected,
                    "output_channels={output_channels}, output_channel={output_channel}"
                );
            }
        }
    }

    #[test]
    fn p9e_aud_002_mono_to_surround_never_repeats_into_lfe_or_rears() {
        let samples = [0.75_f32];
        for output_channels in [4_usize, 6, 8] {
            assert_eq!(
                mapped_input_sample(1, output_channels, 0, |input_channel| {
                    samples[input_channel]
                }),
                0.75
            );
            assert_eq!(
                mapped_input_sample(1, output_channels, 1, |input_channel| {
                    samples[input_channel]
                }),
                0.75
            );
            for output_channel in 2..output_channels {
                assert_eq!(
                    mapped_input_sample(1, output_channels, output_channel, |input_channel| {
                        samples[input_channel]
                    }),
                    0.0,
                    "LFE index 3 を含む後続チャンネルは厳密に無音であること"
                );
            }
        }
    }
}
