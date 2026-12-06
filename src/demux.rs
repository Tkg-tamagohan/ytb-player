use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ffmpeg::format::context::Input;
use ffmpeg::media::Type;
use ffmpeg::Packet;
use ffmpeg_next as ffmpeg;

use crate::error::{is_http_forbidden_message, YtbError};
use crate::model::{normalized_sample_aspect_ratio, MediaInput};

pub const DEFAULT_DEMUXER_MAX_BYTES: usize = 48 * 1024 * 1024;
const AV_TIME_BASE_SECONDS: f64 = 1_000_000.0;

/// FFmpeg の入力オプションを構築する。
/// HTTP ヘッダは signed URL と cookie を保護するためログへ出さず、AVOption へだけ渡す。
pub fn ffmpeg_input_options(input: &MediaInput) -> ffmpeg::Dictionary<'_> {
    let mut options = ffmpeg::Dictionary::new();
    if let Some(headers) = input.ffmpeg_headers_payload() {
        options.set("headers", &headers);
    }
    for (name, value) in &input.lavf_options {
        options.set(name, value);
    }
    options
}

/// ローカルファイルまたは HTTP 入力をヘッダ付きで開く。
pub fn open_media_input(input: &MediaInput) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_dictionary(&path, options)?)
}

/// キャンセル可能な入力オープン。ネットワーク待ちの decode スレッド停止に使う。
pub fn open_media_input_with_cancel(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || cancel.load(Ordering::Acquire),
        options,
    )?)
}

fn open_media_input_with_interrupts(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire),
        options,
    )?)
}

/// 入力を開き、最適な音声ストリームの index を返す。
pub fn open_audio_input(input: &MediaInput) -> Result<(Input, usize), YtbError> {
    let ictx = open_media_input(input)?;
    let stream_index = ictx
        .streams()
        .best(Type::Audio)
        .ok_or(ffmpeg::Error::StreamNotFound)?
        .index();
    Ok((ictx, stream_index))
}

/// 単一ファイルに音声ストリームと映像ストリームがあるかを返す。
pub fn probe_stream_types(path: &Path) -> Result<(bool, bool), YtbError> {
    probe_stream_types_input(&MediaInput::local(path))
}

/// 入力に音声ストリームと映像ストリームがあるかを返す。
pub fn probe_stream_types_input(input: &MediaInput) -> Result<(bool, bool), YtbError> {
    probe_stream_types_input_with_cancel(input, None)
}

/// キャンセル可能な入力オープンで音声ストリームと映像ストリームの有無を返す。
pub fn probe_stream_types_input_with_cancel(
    input: &MediaInput,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(bool, bool), YtbError> {
    let ictx = match cancel {
        Some(cancel) => open_media_input_with_cancel(input, cancel)?,
        None => open_media_input(input)?,
    };
    let has_audio = ictx.streams().best(Type::Audio).is_some();
    let has_video = ictx.streams().best(Type::Video).is_some();
    Ok((has_audio, has_video))
}

/// demux 対象ストリームの静的情報。Input 所有権移転後も decoder 構築に使う。
pub struct DemuxStreamInfo {
    pub index: usize,
    pub time_base: ffmpeg::Rational,
    pub start_time: i64,
    pub duration: i64,
    pub avg_frame_rate: ffmpeg::Rational,
    pub frame_rate: ffmpeg::Rational,
    pub parameters: ffmpeg::codec::Parameters,
    pub sample_aspect_ratio: (u32, u32),
}

impl DemuxStreamInfo {
    fn from_stream(stream: &ffmpeg::format::stream::Stream<'_>) -> Self {
        Self {
            index: stream.index(),
            time_base: stream.time_base(),
            start_time: stream.start_time(),
            duration: stream.duration(),
            avg_frame_rate: stream.avg_frame_rate(),
            frame_rate: stream.rate(),
            parameters: stream.parameters(),
            sample_aspect_ratio: {
                let stream_sar = unsafe { (*stream.as_ptr()).sample_aspect_ratio };
                let stream_sar = normalized_sample_aspect_ratio(
                    u32::try_from(stream_sar.num).unwrap_or(0),
                    u32::try_from(stream_sar.den).unwrap_or(0),
                );
                if stream_sar != (1, 1) {
                    stream_sar
                } else {
                    let parameters = stream.parameters();
                    let codec_sar = unsafe { (*parameters.as_ptr()).sample_aspect_ratio };
                    normalized_sample_aspect_ratio(
                        u32::try_from(codec_sar.num).unwrap_or(0),
                        u32::try_from(codec_sar.den).unwrap_or(0),
                    )
                }
            },
        }
    }

    pub fn start_seconds(&self) -> f64 {
        timestamp_seconds(self.start_time, self.time_base)
    }
}

fn timestamp_seconds(timestamp: i64, time_base: ffmpeg::Rational) -> f64 {
    if timestamp == ffmpeg::ffi::AV_NOPTS_VALUE {
        0.0
    } else {
        timestamp as f64 * f64::from(time_base)
    }
}

/// seek 後の decoder flush や EOF を decoder worker へ届ける ordered event。
pub enum DemuxEvent {
    Packet(Packet),
    Seek {
        target_seconds: f64,
        generation: u64,
        cache_leading_frames: bool,
    },
    Reconnect {
        discard_before_seconds: f64,
    },
    Eof,
    Error(String),
}

struct SharedPacketMemory {
    state: Mutex<(usize, usize)>,
    available: Condvar,
}

impl SharedPacketMemory {
    fn new(capacity_bytes: usize) -> Self {
        Self {
            state: Mutex::new((0, capacity_bytes.max(1))),
            available: Condvar::new(),
        }
    }

    fn acquire(
        &self,
        bytes: usize,
        cancel: &AtomicBool,
        interrupt: &AtomicBool,
        overflow_capacity: Option<usize>,
    ) -> bool {
        let mut guard = self.state.lock().expect("packet memory poisoned");
        loop {
            if cancel.load(Ordering::Acquire) || interrupt.load(Ordering::Acquire) {
                return false;
            }
            let (used, capacity) = *guard;
            let effective_capacity = overflow_capacity.unwrap_or(capacity).max(capacity);
            if used + bytes <= effective_capacity || (used == 0 && bytes > effective_capacity) {
                *guard = (used + bytes, capacity);
                return true;
            }
            let timeout = Duration::from_millis(2);
            let (next_guard, _) = self
                .available
                .wait_timeout(guard, timeout)
                .expect("packet memory poisoned");
            guard = next_guard;
        }
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        {
            let mut guard = self.state.lock().expect("packet memory poisoned");
            guard.0 = guard.0.saturating_sub(bytes);
        }
        self.available.notify_all();
    }

    fn wake(&self) {
        self.available.notify_all();
    }
}

struct PacketQueueInner {
    events: VecDeque<(DemuxEvent, usize)>,
    closed: bool,
}

/// 1 ストリーム分の ordered packet queue。制御 event は bytes 上限の対象外。
pub struct DemuxPacketStream {
    inner: Mutex<PacketQueueInner>,
    memory: Arc<SharedPacketMemory>,
    woke: Condvar,
}

impl DemuxPacketStream {
    fn new(memory: Arc<SharedPacketMemory>) -> Self {
        Self {
            inner: Mutex::new(PacketQueueInner {
                events: VecDeque::new(),
                closed: false,
            }),
            memory,
            woke: Condvar::new(),
        }
    }

    fn push_packet(
        &self,
        packet: Packet,
        cancel: &AtomicBool,
        interrupt: &AtomicBool,
        overflow_capacity: Option<usize>,
    ) -> bool {
        let bytes = packet.size();
        if !self
            .memory
            .acquire(bytes, cancel, interrupt, overflow_capacity)
        {
            return false;
        }
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        if inner.closed {
            drop(inner);
            self.memory.release(bytes);
            return false;
        }
        inner.events.push_back((DemuxEvent::Packet(packet), bytes));
        drop(inner);
        self.woke.notify_one();
        true
    }

    fn push_control(&self, event: DemuxEvent) {
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        if inner.closed {
            return;
        }
        inner.events.push_back((event, 0));
        drop(inner);
        self.woke.notify_one();
    }

    fn clear(&self) {
        let mut released = 0;
        {
            let mut inner = self.inner.lock().expect("packet queue poisoned");
            for (_, bytes) in inner.events.drain(..) {
                released += bytes;
            }
        }
        self.memory.release(released);
    }

    fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .expect("packet queue poisoned")
            .events
            .is_empty()
    }

    pub fn pop(&self) -> Option<DemuxEvent> {
        let mut inner = self.inner.lock().expect("packet queue poisoned");
        loop {
            if let Some((event, bytes)) = inner.events.pop_front() {
                drop(inner);
                self.memory.release(bytes);
                return Some(event);
            }
            if inner.closed {
                return None;
            }
            let timeout = Duration::from_millis(20);
            let (next_guard, _) = self
                .woke
                .wait_timeout(inner, timeout)
                .expect("packet queue poisoned");
            inner = next_guard;
        }
    }

    pub(crate) fn close(&self) {
        let released = {
            let mut inner = self.inner.lock().expect("packet queue poisoned");
            inner.closed = true;
            inner
                .events
                .drain(..)
                .map(|(_, bytes)| bytes)
                .sum::<usize>()
        };
        self.memory.release(released);
        self.woke.notify_all();
    }

    fn wake(&self) {
        self.woke.notify_all();
    }
}

enum DemuxControl {
    Seek {
        target_seconds: f64,
        generation: u64,
        cache_leading_frames: bool,
        ack: mpsc::Sender<Result<(), String>>,
    },
}

/// 開いた入力、選択ストリーム、常駐 demuxer をまとめたオープン結果。
pub struct OpenedDemuxer {
    pub demuxer: Arc<SharedPacketDemuxer>,
    pub video: Option<DemuxStreamInfo>,
    pub audio: Option<DemuxStreamInfo>,
    pub duration_seconds: f64,
}

struct DemuxThreadState {
    input: MediaInput,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    video_stream: Option<(usize, Arc<DemuxPacketStream>)>,
    audio_stream: Option<(usize, Arc<DemuxPacketStream>)>,
    origin_seconds: f64,
    duration_seconds: f64,
    forward_capacity_bytes: usize,
    video_time_base: Option<ffmpeg::Rational>,
    audio_time_base: Option<ffmpeg::Rational>,
    last_seek_target_seconds: Mutex<f64>,
    stream_positions: Mutex<(Option<f64>, Option<f64>)>,
}

/// 単一 Input 接続を維持し、映像・音声 packet queue へ振り分ける常駐 demuxer。
pub struct SharedPacketDemuxer {
    control_tx: mpsc::Sender<DemuxControl>,
    cancel: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    origin_seconds: f64,
    memory: Arc<SharedPacketMemory>,
    video_queue: Option<Arc<DemuxPacketStream>>,
    audio_queue: Option<Arc<DemuxPacketStream>>,
    streams: Vec<Arc<DemuxPacketStream>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl SharedPacketDemuxer {
    pub fn open(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
    ) -> Result<OpenedDemuxer, YtbError> {
        Self::open_with_selection(input, external_cancel, forward_capacity_bytes, true, true)
    }

    /// 必要なストリームだけを購読する入力オープン。片側 decoder だけを使う
    /// 経路で未消費キューへ packet を蓄積しないようにする。
    pub fn open_with_selection(
        input: MediaInput,
        external_cancel: Option<Arc<AtomicBool>>,
        forward_capacity_bytes: usize,
        want_video: bool,
        want_audio: bool,
    ) -> Result<OpenedDemuxer, YtbError> {
        let cancel = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let interrupt = Arc::new(AtomicBool::new(false));
        let ictx =
            open_media_input_with_interrupts(&input, Arc::clone(&cancel), Arc::clone(&interrupt))?;
        let video = want_video
            .then(|| {
                ictx.streams()
                    .best(Type::Video)
                    .map(|stream| DemuxStreamInfo::from_stream(&stream))
            })
            .flatten();
        let audio = want_audio
            .then(|| {
                ictx.streams()
                    .best(Type::Audio)
                    .map(|stream| DemuxStreamInfo::from_stream(&stream))
            })
            .flatten();
        let duration_seconds = if ictx.duration() > 0 {
            ictx.duration() as f64 / AV_TIME_BASE_SECONDS
        } else {
            let video_duration = video
                .as_ref()
                .map(|stream| stream.duration as f64 * f64::from(stream.time_base))
                .unwrap_or(0.0);
            let audio_duration = audio
                .as_ref()
                .map(|stream| stream.duration as f64 * f64::from(stream.time_base))
                .unwrap_or(0.0);
            video_duration.max(audio_duration)
        };
        let origin_seconds = [video.as_ref(), audio.as_ref()]
            .into_iter()
            .flatten()
            .map(DemuxStreamInfo::start_seconds)
            .reduce(if duration_seconds > 0.0 {
                f64::min
            } else {
                f64::max
            })
            .unwrap_or(0.0);
        let memory = Arc::new(SharedPacketMemory::new(forward_capacity_bytes));
        let video_queue = video.as_ref().map(|stream| {
            (
                stream.index,
                Arc::new(DemuxPacketStream::new(Arc::clone(&memory))),
            )
        });
        let audio_queue = audio.as_ref().map(|stream| {
            (
                stream.index,
                Arc::new(DemuxPacketStream::new(Arc::clone(&memory))),
            )
        });
        let video_stream = video_queue
            .as_ref()
            .map(|(index, queue)| (*index, Arc::clone(queue)));
        let audio_stream = audio_queue
            .as_ref()
            .map(|(index, queue)| (*index, Arc::clone(queue)));
        let mut streams = Vec::new();
        if let Some((_, queue)) = &video_queue {
            streams.push(Arc::clone(queue));
        }
        if let Some((_, queue)) = &audio_queue {
            streams.push(Arc::clone(queue));
        }
        let (control_tx, control_rx) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(0));
        let state = DemuxThreadState {
            input,
            cancel: Arc::clone(&cancel),
            interrupt: Arc::clone(&interrupt),
            video_stream,
            audio_stream,
            origin_seconds,
            duration_seconds,
            forward_capacity_bytes,
            video_time_base: video.as_ref().map(|stream| stream.time_base),
            audio_time_base: audio.as_ref().map(|stream| stream.time_base),
            last_seek_target_seconds: Mutex::new(0.0),
            stream_positions: Mutex::new((None, None)),
        };
        let join = thread::spawn(move || run_demux_thread(ictx, state, control_rx));
        let demuxer = Arc::new(Self {
            control_tx,
            cancel,
            interrupt,
            generation,
            origin_seconds,
            memory,
            video_queue: video_queue.map(|(_, queue)| queue),
            audio_queue: audio_queue.map(|(_, queue)| queue),
            streams,
            join: Mutex::new(Some(join)),
        });
        Ok(OpenedDemuxer {
            demuxer,
            video,
            audio,
            duration_seconds,
        })
    }

    pub fn video_stream(&self) -> Option<Arc<DemuxPacketStream>> {
        self.video_queue.as_ref().map(Arc::clone)
    }

    pub fn audio_stream(&self) -> Option<Arc<DemuxPacketStream>> {
        self.audio_queue.as_ref().map(Arc::clone)
    }

    pub fn generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    pub fn origin_seconds(&self) -> f64 {
        self.origin_seconds
    }

    /// 既存接続上で seek し、decoder 側へ ordered flush event を配信する。
    /// 直近と同じ目標への重複要求は 1 回の demux seek に統合する。
    pub fn seek(&self, target_seconds: f64) -> Result<u64, YtbError> {
        self.seek_with_cache_mode(target_seconds, false)
    }

    pub fn seek_with_cache_mode(
        &self,
        target_seconds: f64,
        cache_leading_frames: bool,
    ) -> Result<u64, YtbError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(YtbError::InvalidInput("demuxer は停止済みです".to_string()));
        }
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let (ack_tx, ack_rx) = mpsc::channel();
        // worker が制御を先に処理し終えてから interrupt が立つと、
        // 解除不能なスリープループに残る。通知は必ず制御投入より先に行う。
        self.interrupt.store(true, Ordering::Release);
        if let Err(error) = self.control_tx.send(DemuxControl::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
            ack: ack_tx,
        }) {
            self.interrupt.store(false, Ordering::Release);
            let _ = error;
            return Err(YtbError::InvalidInput(
                "demuxer 制御チャネルが閉じています".into(),
            ));
        }
        self.memory.wake();
        for stream in &self.streams {
            stream.wake();
        }
        let result = ack_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| YtbError::InvalidInput("demuxer seek がタイムアウトしました".into()))?;
        result.map_err(YtbError::InvalidInput)?;
        Ok(generation)
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
        self.interrupt.store(true, Ordering::Release);
        self.memory.wake();
        for stream in &self.streams {
            stream.close();
        }
        let join = self.join.lock().expect("demux join poisoned").take();
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

impl Drop for SharedPacketDemuxer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.interrupt.store(true, Ordering::Release);
        self.memory.wake();
        for stream in &self.streams {
            stream.close();
        }
        if let Some(join) = self.join.lock().expect("demux join poisoned").take() {
            let _ = join.join();
        }
    }
}

fn perform_seek(input: &mut Input, origin_seconds: f64, target_seconds: f64) -> Result<(), String> {
    let timestamp = ((target_seconds + origin_seconds).max(0.0) * AV_TIME_BASE_SECONDS) as i64;
    input
        .seek(timestamp, ..)
        .map_err(|error| format!("ictx.seek に失敗: {error}"))
}

fn reopen_input(state: &DemuxThreadState) -> Result<Input, String> {
    open_media_input_with_interrupts(
        &state.input,
        Arc::clone(&state.cancel),
        Arc::clone(&state.interrupt),
    )
    .map_err(|error| format!("入力の再オープンに失敗: {error}"))
}

fn clear_and_broadcast_seek(
    state: &DemuxThreadState,
    target_seconds: f64,
    generation: u64,
    cache_leading_frames: bool,
) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.clear();
        queue.push_control(DemuxEvent::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
        });
    }
}

fn note_packet_position(state: &DemuxThreadState, stream_index: usize, packet: &Packet) {
    let timestamp = packet.pts().or_else(|| packet.dts());
    let Some(timestamp) = timestamp else {
        return;
    };
    let mut positions = state
        .stream_positions
        .lock()
        .expect("stream positions poisoned");
    if state
        .video_stream
        .as_ref()
        .is_some_and(|(index, _)| *index == stream_index)
    {
        if let Some(time_base) = state.video_time_base {
            positions.0 = Some(timestamp as f64 * f64::from(time_base) - state.origin_seconds);
        }
    } else if state
        .audio_stream
        .as_ref()
        .is_some_and(|(index, _)| *index == stream_index)
    {
        if let Some(time_base) = state.audio_time_base {
            positions.1 = Some(timestamp as f64 * f64::from(time_base) - state.origin_seconds);
        }
    }
}

fn resume_position_after_reopen(state: &DemuxThreadState) -> f64 {
    let positions = state
        .stream_positions
        .lock()
        .expect("stream positions poisoned");
    match *positions {
        (Some(video), Some(audio)) => video.min(audio),
        (Some(video), None) => video,
        (None, Some(audio)) => audio,
        (None, None) => *state
            .last_seek_target_seconds
            .lock()
            .expect("last seek target poisoned"),
    }
}

fn reset_positions_for_seek(state: &DemuxThreadState, target_seconds: f64) {
    *state
        .last_seek_target_seconds
        .lock()
        .expect("last seek target poisoned") = target_seconds;
    *state
        .stream_positions
        .lock()
        .expect("stream positions poisoned") = (None, None);
}

fn broadcast_reconnect(state: &DemuxThreadState, discard_before_seconds: f64) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Reconnect {
            discard_before_seconds,
        });
    }
}

fn process_control(
    ictx: &mut Input,
    state: &DemuxThreadState,
    control: DemuxControl,
    eof: &mut bool,
) {
    match control {
        DemuxControl::Seek {
            target_seconds,
            generation,
            cache_leading_frames,
            ack,
        } => {
            state.interrupt.store(false, Ordering::Release);
            // 終端を超えた seek では EOF 直前へ clamp し、最終映像フレームを
            // decoder drain で提示できるようにする。ライブ等 duration 不明の入力は clamp しない。
            let seek_target_seconds = if state.duration_seconds.is_finite()
                && state.duration_seconds > 0.0
                && target_seconds > state.duration_seconds
            {
                (state.duration_seconds - 0.1).max(0.0)
            } else {
                target_seconds
            };
            let mut result = perform_seek(ictx, state.origin_seconds, seek_target_seconds);
            if result.is_err() {
                state.interrupt.store(false, Ordering::Release);
                match reopen_input(state) {
                    Ok(mut reopened) => {
                        state.interrupt.store(false, Ordering::Release);
                        result =
                            perform_seek(&mut reopened, state.origin_seconds, seek_target_seconds)
                                .map(|()| {
                                    *ictx = reopened;
                                });
                    }
                    Err(error) => {
                        result = Err(error);
                    }
                }
            }
            if result.is_ok() {
                *eof = false;
                reset_positions_for_seek(state, target_seconds);
                clear_and_broadcast_seek(state, target_seconds, generation, cache_leading_frames);
            } else if let Err(error) = &result {
                for (_, queue) in [&state.video_stream, &state.audio_stream]
                    .into_iter()
                    .flatten()
                {
                    queue.push_control(DemuxEvent::Error(error.clone()));
                }
            }
            let _ = ack.send(result);
        }
    }
}

fn broadcast_eof(state: &DemuxThreadState) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Eof);
    }
}

fn broadcast_error(state: &DemuxThreadState, error: String) {
    for (_, queue) in [&state.video_stream, &state.audio_stream]
        .into_iter()
        .flatten()
    {
        queue.push_control(DemuxEvent::Error(error.clone()));
    }
}

fn run_demux_thread(
    mut ictx: Input,
    state: DemuxThreadState,
    control_rx: mpsc::Receiver<DemuxControl>,
) {
    let mut eof = false;
    let mut reconnect_attempts = 0_u32;
    loop {
        if state.cancel.load(Ordering::Acquire) {
            return;
        }
        if eof {
            match control_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(control) => process_control(&mut ictx, &state, control, &mut eof),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            continue;
        }
        while let Ok(control) = control_rx.try_recv() {
            process_control(&mut ictx, &state, control, &mut eof);
        }
        if state.cancel.load(Ordering::Acquire) {
            return;
        }
        // 制御処理と競合して残った interrupt はここで必ず解除する。
        state.interrupt.store(false, Ordering::Release);
        if state.interrupt.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let mut packet = Packet::empty();
        match packet.read(&mut ictx) {
            Ok(()) => {
                reconnect_attempts = 0;
                let index = packet.stream();
                let target = if state
                    .video_stream
                    .as_ref()
                    .is_some_and(|(stream_index, _)| *stream_index == index)
                {
                    state.video_stream.as_ref().map(|(_, queue)| queue)
                } else if state
                    .audio_stream
                    .as_ref()
                    .is_some_and(|(stream_index, _)| *stream_index == index)
                {
                    state.audio_stream.as_ref().map(|(_, queue)| queue)
                } else {
                    None
                };
                if let Some(queue) = target {
                    note_packet_position(&state, index, &packet);
                    // 片側キューのバックプレッシャで他方ストリームを読めなくなる
                    // 循環待ちを避ける。相手キューが空の間だけ通常上限の 4 倍まで
                    // 読み進め、音声 clock が進めば映像キュー側の解放へ繋げる。
                    let other_starving = if state.video_stream.as_ref().is_some_and(
                        |(stream_index, target_queue)| {
                            *stream_index == index && Arc::ptr_eq(target_queue, queue)
                        },
                    ) {
                        state
                            .audio_stream
                            .as_ref()
                            .is_some_and(|(_, audio_queue)| audio_queue.is_empty())
                    } else {
                        state
                            .video_stream
                            .as_ref()
                            .is_some_and(|(_, video_queue)| video_queue.is_empty())
                    };
                    let overflow_capacity = other_starving.then(|| {
                        state
                            .forward_capacity_bytes
                            .saturating_mul(4)
                            .max(state.forward_capacity_bytes)
                    });
                    if !queue.push_packet(
                        packet,
                        &state.cancel,
                        &state.interrupt,
                        overflow_capacity,
                    ) && state.cancel.load(Ordering::Acquire)
                    {
                        return;
                    }
                }
            }
            Err(ffmpeg::Error::Eof) => {
                eof = true;
                broadcast_eof(&state);
            }
            Err(ffmpeg::Error::InvalidData) => {}
            Err(error) => {
                if state.interrupt.load(Ordering::Acquire) || state.cancel.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let error_text = error.to_string();
                if is_http_forbidden_message(&error_text) {
                    // 403 は自動再解決の判定材料なので、固定文言へ上書きせず停止する。
                    broadcast_error(&state, error_text);
                    eof = true;
                    continue;
                }
                let latest_position = resume_position_after_reopen(&state).max(0.0);
                let near_eof = state.duration_seconds.is_finite()
                    && state.duration_seconds > 0.0
                    && latest_position >= (state.duration_seconds - 0.3).max(0.0);
                if near_eof {
                    // HTTP サーバによっては最終バイト直後の close が read error として
                    //  surface する。既に終端まで読めているなら再接続せず EOF として扱う。
                    eof = true;
                    broadcast_eof(&state);
                    continue;
                }
                if reconnect_attempts >= 2 {
                    broadcast_error(
                        &state,
                        format!("入力読み取りに失敗: {error_text}; 再接続上限に達しました"),
                    );
                    eof = true;
                    continue;
                }
                reconnect_attempts += 1;
                match reopen_input(&state) {
                    Ok(mut reopened) => {
                        state.interrupt.store(false, Ordering::Release);
                        let resume_target = latest_position;
                        match perform_seek(&mut reopened, state.origin_seconds, resume_target) {
                            Ok(()) => {
                                // decoder 内の連続した圧縮状態は再接続後の packet と
                                // 整合しないため、通常 seek と同じ flush event を配信する。
                                // 既存 packet queue と decode 済み出力は保持し、
                                // decoder の圧縮状態だけを再接続境界で flush する。
                                *state
                                    .stream_positions
                                    .lock()
                                    .expect("stream positions poisoned") = (None, None);
                                broadcast_reconnect(&state, resume_target);
                                ictx = reopened;
                                eprintln!(
                                    "入力が切断されたため {resume_target:.3} 秒から再接続しました"
                                );
                            }
                            Err(seek_error) => {
                                broadcast_error(
                                    &state,
                                    format!(
                                        "入力読み取りに失敗: {error_text}; 再接続後の位置復帰に失敗: {seek_error}"
                                    ),
                                );
                                eof = true;
                            }
                        }
                    }
                    Err(reopen_error) => {
                        broadcast_error(
                            &state,
                            format!("入力読み取りに失敗: {error_text}; {reopen_error}"),
                        );
                        eof = true;
                    }
                }
            }
        }
    }
}
