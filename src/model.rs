use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// FFmpeg へ渡す 1 入力の場所、HTTP ヘッダ、lavf オプション。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaInput {
    pub location: String,
    pub headers: BTreeMap<String, String>,
    pub lavf_options: BTreeMap<String, String>,
}

impl MediaInput {
    pub fn local(path: &Path) -> Self {
        Self {
            location: path.to_string_lossy().to_string(),
            headers: BTreeMap::new(),
            lavf_options: BTreeMap::new(),
        }
    }

    pub fn remote(
        location: String,
        headers: BTreeMap<String, String>,
        lavf_options: BTreeMap<String, String>,
    ) -> Self {
        Self {
            location,
            headers,
            lavf_options,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.location.starts_with("http://") || self.location.starts_with("https://")
    }

    /// FFmpeg HTTP プロトコルの `headers` オプション形式を返す。
    /// 値そのものは認証情報を含み得るため、ログへ出さない。
    pub fn ffmpeg_headers_payload(&self) -> Option<String> {
        if self.headers.is_empty() {
            return None;
        }
        let mut payload = String::new();
        for (name, value) in &self.headers {
            if name.contains('\r')
                || name.contains('\n')
                || value.contains('\r')
                || value.contains('\n')
            {
                continue;
            }
            payload.push_str(name);
            payload.push_str(": ");
            payload.push_str(value);
            payload.push_str("\r\n");
        }
        if payload.is_empty() {
            return None;
        }
        Some(payload)
    }
}

/// yt-dlp が返した 1 ストリームの解決結果。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamSource {
    pub url: String,
    pub format_id: String,
    pub protocol: String,
    pub extension: String,
    pub headers: BTreeMap<String, String>,
    pub codec: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
}

impl StreamSource {
    pub fn to_media_input(&self, lavf_options: &BTreeMap<String, String>) -> MediaInput {
        MediaInput::remote(self.url.clone(), self.headers.clone(), lavf_options.clone())
    }
}

/// yt-dlp が返した字幕トラック。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleStream {
    pub url: String,
    pub language: String,
    pub extension: String,
    pub automatic: bool,
    pub headers: BTreeMap<String, String>,
}

/// yt-dlp JSON を正規化した内部マニフェスト。
/// `resolution_args` には PO Token 等を含み得るため表示・ログ出力へ使わない。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamManifest {
    pub original_url: String,
    pub title: String,
    pub duration_seconds: f64,
    pub format_expression: String,
    pub selected_format_id: String,
    pub video: Option<StreamSource>,
    pub audio: Option<StreamSource>,
    pub subtitles: Vec<SubtitleStream>,
    pub expires_at_unix: Option<u64>,
    pub resolution_args: Vec<String>,
}

impl StreamManifest {
    pub fn has_media(&self) -> bool {
        self.video.is_some() || self.audio.is_some()
    }
}

/// mpv `--hwdec` から解釈したハードウェア decode 方針。
/// Phase 8 で保証するのは `*-copy` の CPU 読み戻しだけで、
/// ゼロコピー指定は別実験としてソフトウェア decode へ退避する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwDecodeMode {
    No,
    Auto,
    AutoCopy,
    AutoSafe,
    D3d11vaCopy,
    NvdecCopy,
    VulkanCopy,
    ZeroCopyExperimental,
}

impl HwDecodeMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "no" => Some(Self::No),
            "auto" => Some(Self::Auto),
            "auto-copy" | "auto-copy-safe" => Some(Self::AutoCopy),
            "auto-safe" => Some(Self::AutoSafe),
            "d3d11va-copy" | "dxva2-copy" => Some(Self::D3d11vaCopy),
            "nvdec-copy" | "cuda-copy" => Some(Self::NvdecCopy),
            "vulkan-copy" => Some(Self::VulkanCopy),
            "d3d11va" | "dxva2" | "nvdec" | "cuda" | "vulkan" | "zero-copy-experimental" => {
                Some(Self::ZeroCopyExperimental)
            }
            _ => None,
        }
    }

    pub fn as_mpv_name(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Auto => "auto",
            Self::AutoCopy => "auto-copy",
            Self::AutoSafe => "auto-safe",
            Self::D3d11vaCopy => "d3d11va-copy",
            Self::NvdecCopy => "nvdec-copy",
            Self::VulkanCopy => "vulkan-copy",
            Self::ZeroCopyExperimental => "zero-copy-experimental",
        }
    }
}

/// PCM キューへの追加がキャンセルまたは形式不正で中断されたことを示す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingPcmPushError;

/// 分離音声ストリーム decode 用の有界 PCM キュー。
/// 音声出力側が消費した分だけ decoder が先へ進めるようにする。
pub struct StreamingPcmBuffer {
    spec: AudioSpec,
    capacity_values: usize,
    queue: Mutex<VecDeque<f32>>,
    space_available: Condvar,
    eof: AtomicBool,
    error: Mutex<Option<String>>,
    produced_frames: AtomicU64,
    consumed_frames: AtomicU64,
}

impl StreamingPcmBuffer {
    pub fn new(spec: AudioSpec, capacity_seconds: f64) -> Self {
        let capacity_frames = (f64::from(spec.sample_rate) * capacity_seconds.max(1.0)) as usize;
        Self {
            spec,
            capacity_values: capacity_frames
                .saturating_mul(usize::from(spec.channels))
                .max(1),
            queue: Mutex::new(VecDeque::new()),
            space_available: Condvar::new(),
            eof: AtomicBool::new(false),
            error: Mutex::new(None),
            produced_frames: AtomicU64::new(0),
            consumed_frames: AtomicU64::new(0),
        }
    }

    pub fn spec(&self) -> AudioSpec {
        self.spec
    }

    /// PCM を追加する。キューが満杯の間は消費またはキャンセルを待つ。
    pub fn push_samples(
        &self,
        samples: &[f32],
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), StreamingPcmPushError> {
        if samples.is_empty() {
            return Ok(());
        }
        let channels = usize::from(self.spec.channels);
        if channels == 0 || !samples.len().is_multiple_of(channels) {
            return Err(StreamingPcmPushError);
        }
        let mut offset = 0;
        while offset < samples.len() {
            if should_cancel() {
                return Err(StreamingPcmPushError);
            }
            let mut queue = self.queue.lock().expect("streaming pcm queue poisoned");
            while queue.len() >= self.capacity_values {
                if should_cancel() {
                    return Err(StreamingPcmPushError);
                }
                let timeout = Duration::from_millis(5);
                let (guard, _) = self
                    .space_available
                    .wait_timeout(queue, timeout)
                    .expect("streaming pcm queue poisoned");
                queue = guard;
            }
            let writable = (self.capacity_values - queue.len()) / channels * channels;
            let count = writable.min(samples.len() - offset);
            if count == 0 {
                drop(queue);
                std::thread::yield_now();
                continue;
            }
            queue.extend(samples[offset..offset + count].iter().copied());
            offset += count;
            self.produced_frames
                .fetch_add((count / channels) as u64, Ordering::AcqRel);
        }
        Ok(())
    }

    /// 最大 `max_frames` フレームを取り出し、`write` へインターリーブ順で渡す。
    /// 返り値は実際に取り出したフレーム数。
    pub fn pop_frames(&self, max_frames: usize, mut write: impl FnMut(usize, f32)) -> usize {
        let channels = usize::from(self.spec.channels);
        if channels == 0 || max_frames == 0 {
            return 0;
        }
        let mut queue = self.queue.lock().expect("streaming pcm queue poisoned");
        let mut frames = 0;
        let mut value_index = 0;
        while frames < max_frames && queue.len() >= channels {
            for _ in 0..channels {
                if let Some(sample) = queue.pop_front() {
                    write(value_index, sample);
                    value_index += 1;
                }
            }
            frames += 1;
        }
        if frames > 0 {
            self.consumed_frames
                .fetch_add(frames as u64, Ordering::AcqRel);
            self.space_available.notify_all();
        }
        frames
    }

    pub fn discard_frames(&self, max_frames: u64) -> u64 {
        let channels = usize::from(self.spec.channels);
        if channels == 0 {
            return 0;
        }
        let values =
            usize::try_from(max_frames.saturating_mul(channels as u64)).unwrap_or(usize::MAX);
        let mut queue = self.queue.lock().expect("streaming pcm queue poisoned");
        let count = values.min(queue.len());
        queue.drain(..count);
        let frames = count / channels;
        if frames > 0 {
            self.consumed_frames
                .fetch_add(frames as u64, Ordering::AcqRel);
            self.space_available.notify_all();
        }
        frames as u64
    }

    pub fn clear(&self) {
        self.queue
            .lock()
            .expect("streaming pcm queue poisoned")
            .clear();
        self.eof.store(false, Ordering::Release);
        *self.error.lock().expect("streaming pcm error poisoned") = None;
        self.produced_frames.store(0, Ordering::Release);
        self.consumed_frames.store(0, Ordering::Release);
        self.space_available.notify_all();
    }

    pub fn buffered_frames(&self) -> usize {
        self.queue
            .lock()
            .expect("streaming pcm queue poisoned")
            .len()
            / usize::from(self.spec.channels).max(1)
    }

    pub fn produced_frames(&self) -> u64 {
        self.produced_frames.load(Ordering::Acquire)
    }

    pub fn consumed_frames(&self) -> u64 {
        self.consumed_frames.load(Ordering::Acquire)
    }

    pub fn set_eof(&self) {
        self.eof.store(true, Ordering::Release);
        self.space_available.notify_all();
    }

    pub fn is_eof(&self) -> bool {
        self.eof.load(Ordering::Acquire)
    }

    pub fn set_error(&self, error: String) {
        *self.error.lock().expect("streaming pcm error poisoned") = Some(error);
        self.space_available.notify_all();
    }

    pub fn error(&self) -> Option<String> {
        self.error
            .lock()
            .expect("streaming pcm error poisoned")
            .clone()
    }

    pub fn wake_waiters(&self) {
        self.space_available.notify_all();
    }
}

static NEXT_FRAME_ID: AtomicU64 = AtomicU64::new(1);

/// YUV420 の平面配置。`SemiPlanar2` は NV12/P010LE のように
/// Y 平面とインターリーブ UV 平面を持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Yuv420PlaneLayout {
    Planar3,
    SemiPlanar2,
}

/// YUV420 の映像フレーム。
/// 8bit では 1 画素 1 バイト、9bit 超では little-endian の 1 画素 2 バイトで保持する。
/// 平面本体は `Arc<[u8]>` で共有し、clone は参照カウント操作だけで完了する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yuv420Frame {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub sar_num: u32,
    pub sar_den: u32,
    pub frame_id: u64,
    pub plane_layout: Yuv420PlaneLayout,
    /// 9bit 超で上位詰め（P010LE など）なら true。planar 9〜16bit は通常 false で下位詰め。
    pub high_bit_upper_aligned: bool,
    pub y: Arc<[u8]>,
    pub u: Arc<[u8]>,
    pub v: Arc<[u8]>,
    pub uv: Arc<[u8]>,
}

impl Yuv420Frame {
    pub fn next_frame_id() -> u64 {
        NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_planar(
        width: u32,
        height: u32,
        bit_depth: u8,
        sar_num: u32,
        sar_den: u32,
        high_bit_upper_aligned: bool,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    ) -> Self {
        Self {
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            frame_id: Self::next_frame_id(),
            plane_layout: Yuv420PlaneLayout::Planar3,
            high_bit_upper_aligned,
            y: y.into(),
            u: u.into(),
            v: v.into(),
            uv: Arc::from([]),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_semi_planar(
        width: u32,
        height: u32,
        bit_depth: u8,
        sar_num: u32,
        sar_den: u32,
        high_bit_upper_aligned: bool,
        y: Vec<u8>,
        uv: Vec<u8>,
    ) -> Self {
        Self {
            width,
            height,
            bit_depth,
            sar_num,
            sar_den,
            frame_id: Self::next_frame_id(),
            plane_layout: Yuv420PlaneLayout::SemiPlanar2,
            high_bit_upper_aligned,
            y: y.into(),
            u: Arc::from([]),
            v: Arc::from([]),
            uv: uv.into(),
        }
    }

    pub fn display_aspect_ratio(&self) -> f64 {
        display_aspect_ratio(self.width, self.height, self.sar_num, self.sar_den)
    }

    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }

    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }

    pub fn validate(&self) -> Result<(), crate::error::YtbError> {
        if self.width == 0 || self.height == 0 {
            return Err(crate::error::YtbError::InvalidInput(
                "YUV420 フレームの幅と高さは 1 以上である必要があります".to_string(),
            ));
        }
        let width = usize::try_from(self.width).map_err(|_| {
            crate::error::YtbError::InvalidInput("幅が usize に収まりません".into())
        })?;
        let height = usize::try_from(self.height).map_err(|_| {
            crate::error::YtbError::InvalidInput("高さが usize に収まりません".into())
        })?;
        if !(8..=16).contains(&self.bit_depth) {
            return Err(crate::error::YtbError::InvalidInput(format!(
                "YUV420 bit depth が不正です: {}",
                self.bit_depth
            )));
        }
        let bytes_per_sample = usize::from(self.bytes_per_sample());
        let y_len = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(bytes_per_sample))
            .ok_or_else(|| {
                crate::error::YtbError::InvalidInput("YUV420 フレーム寸法が大きすぎます".into())
            })?;
        let c_len = usize::try_from(self.chroma_width())
            .ok()
            .and_then(|cw| {
                usize::try_from(self.chroma_height())
                    .ok()
                    .and_then(|ch| cw.checked_mul(ch))
            })
            .and_then(|pixels| pixels.checked_mul(bytes_per_sample))
            .ok_or_else(|| {
                crate::error::YtbError::InvalidInput("YUV420  chroma 寸法が大きすぎます".into())
            })?;
        let valid = match self.plane_layout {
            Yuv420PlaneLayout::Planar3 => {
                self.y.len() == y_len && self.u.len() == c_len && self.v.len() == c_len
            }
            Yuv420PlaneLayout::SemiPlanar2 => self.y.len() == y_len && self.uv.len() == c_len * 2,
        };
        if !valid {
            return Err(crate::error::YtbError::InvalidInput(format!(
                "YUV420 平面長が不正です: layout={:?}, y={}（期待 {y_len}）、u={}、v={}、uv={}（planar 期待 {c_len}）",
                self.plane_layout,
                self.y.len(),
                self.u.len(),
                self.v.len(),
                self.uv.len()
            )));
        }
        Ok(())
    }

    pub fn bytes_per_sample(&self) -> u8 {
        if self.bit_depth > 8 {
            2
        } else {
            1
        }
    }

    /// 16bit テクスチャ正規化値を符号深度の 0.0〜1.0 へ直す係数。
    /// 下位詰め 10/12bit planar だけ 1.0 より大きく、8bit と上位詰め P010LE は 1.0。
    pub fn sample_scale(&self) -> f32 {
        if self.bit_depth <= 8 || self.bit_depth >= 16 || self.high_bit_upper_aligned {
            return 1.0;
        }
        let max_code = (1_u32 << self.bit_depth) - 1;
        65535.0 / max_code as f32
    }

    /// 最大符号を 0.0〜1.0 の正規化値で返す。
    /// 下位詰め 9bit 超は符号深度に応じて拡大し、上位詰め P010LE は 16bit 正規化値を読む。
    pub fn max_normalized_sample(&self, plane: &[u8]) -> Option<f64> {
        if self.bit_depth <= 8 {
            return plane.iter().copied().max().map(|v| f64::from(v) / 255.0);
        }
        plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
            .max()
            .map(|v| (f64::from(v) / 65535.0 * f64::from(self.sample_scale())).min(1.0))
    }

    /// 4x4 ストライド標本化した Y 平面の最大符号を返す。
    pub fn max_normalized_luma_strided(&self) -> Option<f64> {
        if self.bit_depth <= 8 {
            let mut max_value = None::<u8>;
            for row in (0..self.height).step_by(4) {
                let row_start = (row * self.width) as usize;
                for x in (0..self.width).step_by(4) {
                    let value = *self.y.get(row_start + x as usize)?;
                    max_value = Some(max_value.map_or(value, |current| current.max(value)));
                }
            }
            return max_value.map(|value| f64::from(value) / 255.0);
        }
        let width = self.width as usize;
        let mut max_value = None::<u16>;
        for row in (0..self.height).step_by(4) {
            for x in (0..self.width).step_by(4) {
                let sample = (row as usize * width + x as usize) * 2;
                let bytes = self.y.get(sample..sample + 2)?;
                let value = u16::from_le_bytes([bytes[0], bytes[1]]);
                max_value = Some(max_value.map_or(value, |current| current.max(value)));
            }
        }
        max_value.map(|v| (f64::from(v) / 65535.0 * f64::from(self.sample_scale())).min(1.0))
    }

    pub fn plane_bytes(&self) -> usize {
        match self.plane_layout {
            Yuv420PlaneLayout::Planar3 => self.y.len() + self.u.len() + self.v.len(),
            Yuv420PlaneLayout::SemiPlanar2 => self.y.len() + self.uv.len(),
        }
    }
}

/// 出力先に合わせた PCM 音声の形式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioSpec {
    pub fn null_default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
        }
    }
}

/// cpal 出力へ渡すサンプル形式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSampleFormat {
    F32,
    I16,
    U16,
    I32,
}

/// インターリーブ済み f32 PCM の音声トラック。
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrack {
    pub spec: AudioSpec,
    pub samples: Vec<f32>,
    pub duration: f64,
    pub title: String,
}

impl AudioTrack {
    pub fn frame_count(&self) -> u64 {
        if self.spec.channels == 0 {
            return 0;
        }
        (self.samples.len() / usize::from(self.spec.channels)) as u64
    }
}

/// 音声スレッドと IPC 制御が共有する再生制御状態。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackControl {
    pub paused: bool,
    pub volume: f64,
    pub stop: bool,
    pub speed: f64,
    /// 出力デバイス切替でストリームだけを再構築するための世代。
    /// 再生停止を意味しないため、音声 decode と AudioClock は継続する。
    pub output_epoch: u64,
}

impl PlaybackControl {
    pub fn new(paused: bool, volume: f64) -> Self {
        Self {
            paused,
            volume,
            stop: false,
            speed: 1.0,
            output_epoch: 0,
        }
    }
}

/// 逆コマ送り用の復号済み映像フレームキャッシュ。
/// 枚数ではなく総バイト数で上限を管理し、超過時は最も古いフレームから捨てる。
pub struct FrameCache {
    frames: VecDeque<TimedYuv420Frame>,
    total_bytes: usize,
    capacity_bytes: usize,
}

impl FrameCache {
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            total_bytes: 0,
            capacity_bytes,
        }
    }

    fn frame_bytes(frame: &Yuv420Frame) -> usize {
        frame.plane_bytes()
    }

    /// フレームを追加する。容量超過分は古い順に eviction する。
    /// 単体で容量を超えるフレームはキャッシュしない。
    pub fn push(&mut self, frame: TimedYuv420Frame) {
        let bytes = Self::frame_bytes(&frame.frame);
        if bytes > self.capacity_bytes {
            return;
        }
        // GOP 遡及の再デコードで同じ pts のフレームが重複投入されると
        // 容量を無駄に消費して直近フレームの eviction を早めるため除外する。
        if self
            .frames
            .iter()
            .any(|existing| (existing.pts_seconds - frame.pts_seconds).abs() < 1e-6)
        {
            return;
        }
        while self.total_bytes + bytes > self.capacity_bytes {
            let Some(oldest) = self.frames.pop_front() else {
                break;
            };
            self.total_bytes -= Self::frame_bytes(&oldest.frame);
        }
        self.total_bytes += bytes;
        self.frames.push_back(frame);
    }

    /// 目標時刻以前で最も近いフレームを返す。
    /// `target + tolerance` までを許容し、pts が最大のものを選ぶ。
    pub fn lookup(&self, target: f64, tolerance: f64) -> Option<&TimedYuv420Frame> {
        let limit = target + tolerance;
        self.frames
            .iter()
            .filter(|frame| frame.pts_seconds <= limit)
            .max_by(|a, b| {
                a.pts_seconds
                    .partial_cmp(&b.pts_seconds)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    }

    pub fn capacity_bytes(&self) -> usize {
        self.capacity_bytes
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.total_bytes = 0;
    }
}

/// PTS を付けた YUV420 映像フレーム。
/// HDR ピーク実測値だけは clone 間で共有し、表示対象になった最初の 1 回だけ計算する。
#[derive(Debug, Clone)]
pub struct TimedYuv420Frame {
    pub pts_seconds: f64,
    pub frame: Yuv420Frame,
    measured_peak_nits: Arc<Mutex<Option<Option<f64>>>>,
}

impl TimedYuv420Frame {
    pub fn new(pts_seconds: f64, frame: Yuv420Frame) -> Self {
        Self {
            pts_seconds,
            frame,
            measured_peak_nits: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_measured_peak(pts_seconds: f64, frame: Yuv420Frame, peak_nits: f64) -> Self {
        let frame = Self::new(pts_seconds, frame);
        frame.set_measured_peak_nits(Some(peak_nits));
        frame
    }

    pub fn measured_peak_nits(&self) -> Option<f64> {
        let cache = *self
            .measured_peak_nits
            .lock()
            .expect("measured peak cache poisoned");
        cache.flatten()
    }

    pub fn set_measured_peak_nits(&self, peak_nits: Option<f64>) {
        *self
            .measured_peak_nits
            .lock()
            .expect("measured peak cache poisoned") = Some(peak_nits);
    }

    /// 未計算なら `compute` を 1 回だけ評価し、clone 間で共有されるキャッシュへ保存する。
    pub fn measured_peak_nits_or_compute(
        &self,
        compute: impl FnOnce() -> Option<f64>,
    ) -> Option<f64> {
        let mut cache = self
            .measured_peak_nits
            .lock()
            .expect("measured peak cache poisoned");
        if cache.is_none() {
            *cache = Some(compute());
        }
        (*cache).flatten()
    }
}

impl PartialEq for TimedYuv420Frame {
    fn eq(&self, other: &Self) -> bool {
        self.pts_seconds == other.pts_seconds
            && self.frame == other.frame
            && self.measured_peak_nits() == other.measured_peak_nits()
    }
}

/// 無効または未定義の SAR を正方形画素へ正規化する。
pub fn normalized_sample_aspect_ratio(sar_num: u32, sar_den: u32) -> (u32, u32) {
    if sar_num == 0 || sar_den == 0 {
        (1, 1)
    } else {
        (sar_num, sar_den)
    }
}

/// 符号付き幅・高さと SAR から表示アスペクト比を求める。
pub fn display_aspect_ratio(width: u32, height: u32, sar_num: u32, sar_den: u32) -> f64 {
    let (sar_num, sar_den) = normalized_sample_aspect_ratio(sar_num, sar_den);
    if width == 0 || height == 0 {
        return 1.0;
    }
    (f64::from(width) * f64::from(sar_num)) / (f64::from(height) * f64::from(sar_den))
}

/// 映像ストリームの表示に必要な基本情報。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub sar_num: u32,
    pub sar_den: u32,
}

impl VideoParams {
    pub fn frame_interval(&self) -> f64 {
        if self.fps.is_finite() && self.fps > 0.0 {
            1.0 / self.fps
        } else {
            1.0 / 30.0
        }
    }

    pub fn display_width(&self) -> f64 {
        let (sar_num, sar_den) = normalized_sample_aspect_ratio(self.sar_num, self.sar_den);
        f64::from(self.width) * f64::from(sar_num) / f64::from(sar_den)
    }

    pub fn display_height(&self) -> f64 {
        f64::from(self.height)
    }

    pub fn display_aspect_ratio(&self) -> f64 {
        display_aspect_ratio(self.width, self.height, self.sar_num, self.sar_den)
    }
}

/// 音声マスタークロックに追いつくために選ばれた映像フレーム。
#[derive(Debug, Clone, PartialEq)]
pub struct DueFrameSelection {
    pub frame: TimedYuv420Frame,
    pub dropped_before_present: usize,
}

/// 表示期限を過ぎたフレームだけを取り出し、表示しない古いフレームを落とす。
/// まだ表示時刻に達していないフレームはキューへ残す。
pub fn select_due_frame(
    queue: &mut std::collections::VecDeque<TimedYuv420Frame>,
    master_seconds: f64,
    frame_interval: f64,
) -> Option<DueFrameSelection> {
    let tolerance = (frame_interval * 0.5).max(0.001);
    if queue
        .front()
        .is_none_or(|frame| frame.pts_seconds > master_seconds + tolerance)
    {
        return None;
    }
    let mut selected = None;
    let mut popped = 0_usize;
    while let Some(frame) = queue.front() {
        if frame.pts_seconds > master_seconds + tolerance {
            break;
        }
        selected = queue.pop_front();
        popped += 1;
    }
    selected.map(|frame| DueFrameSelection {
        frame,
        dropped_before_present: popped.saturating_sub(1),
    })
}

/// RGBA8 の映像フレーム。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaFrame {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * self.width + x) * 4) as usize;
        [
            self.pixels[offset],
            self.pixels[offset + 1],
            self.pixels[offset + 2],
            self.pixels[offset + 3],
        ]
    }
}

#[cfg(test)]
mod frame_cache_tests {
    use super::{FrameCache, TimedYuv420Frame, Yuv420Frame};

    fn frame(pts: f64, width: u32, height: u32) -> TimedYuv420Frame {
        let y_size = (width * height) as usize;
        let chroma = y_size / 4;
        TimedYuv420Frame::new(
            pts,
            Yuv420Frame::new_planar(
                width,
                height,
                8,
                1,
                1,
                false,
                vec![0; y_size],
                vec![0; chroma],
                vec![0; chroma],
            ),
        )
    }

    #[test]
    fn p4_cache_001_evicts_oldest_frames_within_byte_capacity() {
        // 64x48 yuv420p は 4608 バイト。2 枚分の容量へ 3 枚入れると最古が落ちる。
        let bytes = 4608;
        let mut cache = FrameCache::new(bytes * 2);
        cache.push(frame(0.0, 64, 48));
        cache.push(frame(0.1, 64, 48));
        cache.push(frame(0.2, 64, 48));
        assert_eq!(cache.len(), 2);
        assert!(cache.total_bytes() <= bytes * 2);
        assert!(
            cache.lookup(0.05, 0.01).is_none(),
            "最古フレームが eviction されていない"
        );
        assert!(cache.lookup(0.1, 0.01).is_some());
    }

    #[test]
    fn p4_cache_002_oversized_single_frame_is_never_cached() {
        let mut cache = FrameCache::new(1024);
        cache.push(frame(0.0, 64, 48));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn p4_cache_003_lookup_prefers_latest_frame_at_or_before_target() {
        let mut cache = FrameCache::new(1 << 20);
        cache.push(frame(0.0, 64, 48));
        cache.push(frame(0.1, 64, 48));
        cache.push(frame(0.2, 64, 48));
        let hit = cache
            .lookup(0.14, 0.05)
            .expect("0.1 のフレームに命中すること");
        assert!(
            (hit.pts_seconds - 0.1).abs() < 1e-9,
            "pts={}",
            hit.pts_seconds
        );
        assert!(
            cache
                .lookup(0.25, 0.05)
                .expect("0.2 のフレームに命中すること")
                .pts_seconds
                > 0.19
        );
        // target 以前で最も近いフレームを返すので、0.05 に対しては 0.0 が命中する。
        let hit = cache
            .lookup(0.05, 0.01)
            .expect("0.0 のフレームに命中すること");
        assert!((hit.pts_seconds - 0.0).abs() < 1e-9);
        assert!(
            cache.lookup(-0.5, 0.01).is_none(),
            "先頭より前では命中しないこと"
        );
    }

    #[test]
    fn p4_cache_004_clear_resets_byte_accounting() {
        let mut cache = FrameCache::new(1 << 20);
        cache.push(frame(0.0, 64, 48));
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn p4_cache_005_duplicate_pts_push_is_skipped() {
        let mut cache = FrameCache::new(1024 * 1024);
        let frame = TimedYuv420Frame::new(
            0.5,
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![0; 1], vec![0; 1]),
        );
        cache.push(frame.clone());
        cache.push(frame);
        assert_eq!(cache.len(), 1, "同一 pts の重複投入はスキップされるべき");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_zero_dimensions() {
        for (width, height) in [(0, 1), (1, 0), (0, 0)] {
            let frame =
                Yuv420Frame::new_planar(width, height, 8, 1, 1, false, vec![], vec![], vec![]);
            assert!(frame.validate().is_err());
        }
    }

    #[test]
    fn p9d_frame_001_clone_shares_plane_buffers_without_copying() {
        let frame =
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![1, 2, 3, 4], vec![5], vec![6]);
        let cloned = frame.clone();
        assert_eq!(frame.y.as_ptr(), cloned.y.as_ptr());
        assert_eq!(frame.u.as_ptr(), cloned.u.as_ptr());
        assert_eq!(frame.v.as_ptr(), cloned.v.as_ptr());
        assert_eq!(cloned.frame_id, frame.frame_id);
    }

    #[test]
    fn p9d_frame_002_timed_clone_shares_peak_measurement_cache() {
        let frame = TimedYuv420Frame::new(
            0.0,
            Yuv420Frame::new_planar(2, 2, 8, 1, 1, false, vec![0; 4], vec![0], vec![0]),
        );
        let cloned = frame.clone();
        frame.set_measured_peak_nits(Some(123.0));
        assert_eq!(cloned.measured_peak_nits(), Some(123.0));
    }

    #[test]
    fn p8_hw_011_zero_copy_experimental_value_roundtrips() {
        let mode = HwDecodeMode::parse("zero-copy-experimental").unwrap();
        assert_eq!(mode, HwDecodeMode::ZeroCopyExperimental);
        assert_eq!(mode.as_mpv_name(), "zero-copy-experimental");
    }

    #[test]
    fn p9_hw_001_auto_safe_value_roundtrips() {
        let mode = HwDecodeMode::parse("auto-safe").unwrap();
        assert_eq!(mode, HwDecodeMode::AutoSafe);
        assert_eq!(mode.as_mpv_name(), "auto-safe");
    }

    #[test]
    fn validate_rejects_huge_dimensions() {
        let frame = Yuv420Frame::new_planar(u32::MAX, 2, 8, 1, 1, false, vec![], vec![], vec![]);
        assert!(frame.validate().is_err());
    }

    #[test]
    fn p3_http_001_headers_are_encoded_as_ffmpeg_crlf_payload() {
        let headers = BTreeMap::from([
            ("User-Agent".to_string(), "UA".to_string()),
            ("X-Test".to_string(), "v".to_string()),
        ]);
        let input = MediaInput::remote(
            "https://example.invalid/media".to_string(),
            headers.clone(),
            BTreeMap::from([("timeout".to_string(), "5000000".to_string())]),
        );
        assert_eq!(
            input.ffmpeg_headers_payload().unwrap(),
            "User-Agent: UA\r\nX-Test: v\r\n"
        );
        assert_eq!(input.lavf_options["timeout"], "5000000");
    }

    #[test]
    fn p3_demux_001_streaming_pcm_buffer_applies_backpressure_accounting() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        };
        let buffer = StreamingPcmBuffer::new(spec, 1.0);
        let samples = vec![0.25_f32; 960];
        buffer.push_samples(&samples, || false).unwrap();
        assert_eq!(buffer.produced_frames(), 480);
        let mut written = Vec::new();
        assert_eq!(
            buffer.pop_frames(200, |_, sample| written.push(sample)),
            200
        );
        assert_eq!(written.len(), 400);
        assert_eq!(buffer.consumed_frames(), 200);
        assert_eq!(buffer.buffered_frames(), 280);
        buffer.clear();
        assert_eq!(buffer.produced_frames(), 0);
        assert_eq!(buffer.buffered_frames(), 0);
    }
    #[test]
    fn p3_http_003_crlf_header_entries_are_not_forwarded() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Bad".to_string(), "ok\r\nInjected: yes".to_string());
        headers.insert("X-Good".to_string(), "ok".to_string());
        let input = MediaInput {
            location: "https://example.test/media".to_string(),
            headers,
            lavf_options: BTreeMap::new(),
        };
        let payload = input.ffmpeg_headers_payload().unwrap();
        assert!(!payload.contains("Injected"));
        assert!(payload.contains("X-Good: ok"));
    }
}
