use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{broadcast, watch};

use crate::audio::{AudioSink, AudioSinkHandle, PlaybackShared};
use crate::decode::decode_audio_file;
use crate::demux::probe_stream_types;
use crate::ffmpeg::{probe_video_file, VideoPlaybackHandle};
use crate::model::{AudioTrack, PlaybackControl};
use crate::protocol::{
    end_file_event, property_change_event, simple_event, CommandRequest, CommandResponse,
};
use crate::window::WindowPlaybackLink;

const OBSERVABLE_PROPERTIES: &[&str] = &[
    "mpv-version",
    "time-pos",
    "duration",
    "pause",
    "volume",
    "eof-reached",
    "audio-device",
    "speed",
    "paused-for-cache",
    "media-title",
    "video-params",
];

/// IPC クライアントへ配信する内部イベント。
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Broadcast(Value),
    Targeted { client_id: u64, value: Value },
}

/// 1 コマンドの応答と、応答後に順序付けて送るイベント。
pub struct CommandOutcome {
    pub response: CommandResponse,
    pub events: Vec<SessionEvent>,
    pub shutdown: bool,
}

struct LoadedMedia {
    audio_track: Option<AudioTrack>,
    video: Option<Arc<VideoPlaybackHandle>>,
    duration: f64,
    title: String,
}

struct SessionCore {
    observers: HashMap<u64, Vec<(u64, String)>>,
    playback: Option<Arc<PlaybackShared>>,
    sink_handle: Option<AudioSinkHandle>,
    video: Option<Arc<VideoPlaybackHandle>>,
    duration: Option<f64>,
    title: Option<String>,
    pause: bool,
    volume: f64,
    speed: f64,
    audio_device: String,
    eof_reached: bool,
    generation: u64,
    last_time_pos: Option<f64>,
    fallback_base: f64,
    fallback_started: Instant,
    seek_seq: u64,
    seek_in_progress: bool,
}

/// 再生状態、observer 登録、非同期 loadfile を束ねる最小セッション。
pub struct PlayerSession {
    core: Mutex<SessionCore>,
    event_tx: broadcast::Sender<SessionEvent>,
    shutdown_tx: watch::Sender<bool>,
    sink: Arc<dyn AudioSink>,
    keep_open: bool,
    window_link: Arc<WindowPlaybackLink>,
    playback_operation: Mutex<()>,
    next_client_id: AtomicU64,
}

impl PlayerSession {
    pub fn new(
        sink: Arc<dyn AudioSink>,
        keep_open: bool,
        volume: f64,
        speed: f64,
        audio_device: String,
    ) -> Arc<Self> {
        let (event_tx, _) = broadcast::channel(256);
        let (shutdown_tx, _) = watch::channel(false);
        Arc::new(Self {
            core: Mutex::new(SessionCore {
                observers: HashMap::new(),
                playback: None,
                sink_handle: None,
                video: None,
                duration: None,
                title: None,
                pause: false,
                volume,
                speed,
                audio_device,
                eof_reached: false,
                generation: 0,
                last_time_pos: None,
                fallback_base: 0.0,
                fallback_started: Instant::now(),
                seek_seq: 0,
                seek_in_progress: false,
            }),
            event_tx,
            shutdown_tx,
            sink,
            keep_open,
            window_link: Arc::new(WindowPlaybackLink::new()),
            playback_operation: Mutex::new(()),
            next_client_id: AtomicU64::new(1),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.event_tx.subscribe()
    }

    pub fn window_link(&self) -> Arc<WindowPlaybackLink> {
        Arc::clone(&self.window_link)
    }

    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn register_client(&self) -> u64 {
        self.next_client_id.fetch_add(1, Ordering::SeqCst)
    }

    pub fn unregister_client(&self, client_id: u64) {
        self.core
            .lock()
            .expect("session core poisoned")
            .observers
            .remove(&client_id);
    }

    pub fn start_position_notifier(self: &Arc<Self>) {
        let session = Arc::clone(self);
        let mut shutdown = self.shutdown_receiver();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        session.emit_time_position_if_changed();
                    }
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
                if *shutdown.borrow() {
                    break;
                }
            }
        });
    }

    pub fn request_shutdown(&self) {
        self.window_link.request_shutdown();
        let _ = self.shutdown_tx.send(true);
    }

    pub fn emit_events(&self, events: Vec<SessionEvent>) {
        for event in events {
            let _ = self.event_tx.send(event);
        }
    }

    pub fn handle_command(
        self: &Arc<Self>,
        client_id: u64,
        request: CommandRequest,
    ) -> CommandOutcome {
        let request_id = request.request_id;
        let Some(name) = request.command.first().and_then(Value::as_str) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        match name {
            "loadfile" => self.handle_loadfile(&request.command, request_id),
            "get_property" => {
                let Some(property) = request.command.get(1).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                match self.property_value(property) {
                    Some(value) => outcome(CommandResponse::success(Some(value), request_id)),
                    None => outcome(CommandResponse::property_unavailable(request_id)),
                }
            }
            "set_property" => {
                let Some(property) = request.command.get(1).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let Some(value) = request.command.get(2) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                self.set_property(property, value.clone(), request_id)
            }
            "observe_property" => {
                let Some(id) = request.command.get(1).and_then(Value::as_u64) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let Some(property) = request.command.get(2).and_then(Value::as_str) else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                self.observe_property(client_id, id, property, request_id)
            }
            "seek" => {
                let Some(seconds) = request
                    .command
                    .get(1)
                    .and_then(|value| value.as_f64().or_else(|| value.as_str()?.parse().ok()))
                else {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                };
                let mode = request
                    .command
                    .get(2)
                    .and_then(Value::as_str)
                    .unwrap_or("absolute");
                if mode != "absolute" {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                }
                self.seek_to(seconds, request_id)
            }
            "quit" => {
                self.stop_current_playback(true);
                CommandOutcome {
                    response: CommandResponse::success(None, request_id),
                    events: Vec::new(),
                    shutdown: true,
                }
            }
            _ => outcome(CommandResponse::invalid_parameter(request_id)),
        }
    }

    fn handle_loadfile(
        self: &Arc<Self>,
        command: &[Value],
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let Some(url) = command.get(1).and_then(Value::as_str) else {
            return outcome(CommandResponse::invalid_parameter(request_id));
        };
        if command.len() < 2 || command.len() > 5 {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        if let Some(mode) = command.get(2).and_then(Value::as_str) {
            if mode != "replace" {
                return outcome(CommandResponse::invalid_parameter(request_id));
            }
        }
        let options_index = if command.get(3).and_then(Value::as_i64) == Some(-1) {
            4
        } else {
            3
        };
        let mut start = 0.0;
        if let Some(options) = command.get(options_index) {
            let Some(options) = options.as_object() else {
                return outcome(CommandResponse::invalid_parameter(request_id));
            };
            if let Some(value) = options.get("start") {
                start = value
                    .as_str()
                    .and_then(|text| text.parse::<f64>().ok())
                    .or_else(|| value.as_f64())
                    .unwrap_or(f64::NAN);
                if !start.is_finite() || start < 0.0 {
                    return outcome(CommandResponse::invalid_parameter(request_id));
                }
            }
        }
        let (had_file, generation) = self.stop_current_playback(true);
        if had_file {
            self.emit_events(vec![SessionEvent::Broadcast(end_file_event("stop"))]);
        }
        self.spawn_load(generation, url.to_string(), start);
        outcome(CommandResponse::success(None, request_id))
    }

    fn spawn_load(self: &Arc<Self>, generation: u64, url: String, start: f64) {
        let session = Arc::clone(self);
        let spec = self.sink.spec();
        tokio::task::spawn_blocking(move || {
            let result = load_media_file(Path::new(&url), spec, start);
            match result {
                Ok(media) => session.finish_media_load(generation, media, start),
                Err(error) => session.fail_load(generation, error.to_string()),
            }
        });
    }

    #[cfg(test)]
    fn finish_load(self: &Arc<Self>, generation: u64, track: AudioTrack, start: f64) {
        let media = LoadedMedia {
            duration: track.duration,
            title: track.title.clone(),
            audio_track: Some(track),
            video: None,
        };
        self.finish_media_load(generation, media, start);
    }

    fn finish_media_load(self: &Arc<Self>, generation: u64, media: LoadedMedia, start: f64) {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        if !self.is_current_generation(generation) {
            return;
        }
        let mut playback = None;
        let mut sink_handle = None;
        if let Some(track) = media.audio_track {
            let initial = PlaybackControl::new(false, self.current_volume());
            let audio_playback = PlaybackShared::new(track, initial, 0.0);
            if start > 0.0 {
                audio_playback
                    .clock
                    .seek_to(start, audio_playback.track.frame_count());
            }
            let weak: Weak<PlayerSession> = Arc::downgrade(self);
            let on_eof: Box<dyn Fn(u64) + Send> = Box::new(move |eof_epoch| {
                if let Some(session) = weak.upgrade() {
                    session.on_eof(generation, Some(eof_epoch));
                }
            });
            match self.sink.start(audio_playback.clone(), on_eof) {
                Ok(handle) => {
                    sink_handle = Some(handle);
                    playback = Some(audio_playback);
                }
                Err(error) => {
                    self.fail_load(generation, error.to_string());
                    return;
                }
            }
        }
        let video = media.video;
        let video_shared = video.as_ref().map(|handle| handle.shared());
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation {
                drop(core);
                if let Some(playback) = &playback {
                    playback.request_stop();
                }
                if let Some(handle) = sink_handle.as_mut() {
                    handle.stop_and_join();
                }
                if let Some(video) = video {
                    video.stop();
                }
                return;
            }
            core.pause = false;
            core.eof_reached = false;
            core.duration = Some(media.duration);
            core.title = Some(media.title.clone());
            core.playback = playback.clone();
            core.sink_handle = sink_handle;
            core.video = video;
            core.last_time_pos = None;
            core.fallback_base = start;
            core.fallback_started = Instant::now();
        }
        self.window_link.set_playback(
            video_shared,
            playback.clone(),
            start,
            media.duration,
            generation,
        );
        let mut events = vec![SessionEvent::Broadcast(simple_event("file-loaded"))];
        for property in [
            "duration",
            "time-pos",
            "pause",
            "eof-reached",
            "media-title",
            "video-params",
        ] {
            if let Some(value) = self.property_value(property) {
                events.extend(self.observer_events(property, value));
            }
        }
        self.emit_events(events);
        if let Some(playback) = playback {
            playback.mark_ready();
        }
    }

    fn fail_load(&self, generation: u64, error: String) {
        if !self.is_current_generation(generation) {
            return;
        }
        tracing::warn!(%error, "loadfile に失敗");
        self.emit_events(vec![SessionEvent::Broadcast(end_file_event("error"))]);
    }

    fn on_eof(&self, generation: u64, audio_epoch: Option<u64>) {
        if !self.is_current_generation(generation) {
            return;
        }
        let (playback, position, seek_seq) = {
            let core = self.core.lock().expect("session core poisoned");
            if core.eof_reached || core.seek_in_progress {
                return;
            }
            let playback = core.playback.clone();
            if let (Some(playback), Some(epoch)) = (&playback, audio_epoch) {
                if playback.seek_epoch() != epoch || !playback.is_eof() {
                    return;
                }
            }
            let position = if let Some(playback) = &playback {
                if !playback.is_eof() {
                    return;
                }
                playback.position_seconds()
            } else if core.video.is_some() {
                if !video_eof_reached(&core) {
                    return;
                }
                fallback_position(&core)
            } else {
                return;
            };
            (playback, position, core.seek_seq)
        };
        let mut events = Vec::new();
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation
                || core.eof_reached
                || core.seek_in_progress
                || core.seek_seq != seek_seq
            {
                return;
            }
            if let (Some(playback), Some(epoch)) = (&playback, audio_epoch) {
                if playback.seek_epoch() != epoch || !playback.is_eof() {
                    return;
                }
            }
            if playback.is_none() && !video_eof_reached(&core) {
                return;
            }
            core.eof_reached = true;
            if self.keep_open {
                core.pause = true;
                core.fallback_base = position;
                core.fallback_started = Instant::now();
            }
            core.last_time_pos = Some(position);
        }
        if self.keep_open {
            if let Some(playback) = &playback {
                playback.set_paused(true);
            }
            self.window_link.set_paused(true);
        }
        if let Some(value) = self.property_value("eof-reached") {
            events.extend(self.observer_events("eof-reached", value));
        }
        if self.keep_open {
            if let Some(value) = self.property_value("pause") {
                events.extend(self.observer_events("pause", value));
            }
        }
        if let Some(value) = self.property_value("time-pos") {
            events.extend(self.observer_events("time-pos", value));
        }
        events.push(SessionEvent::Broadcast(end_file_event("eof")));
        self.emit_events(events);
    }

    fn is_current_generation(&self, generation: u64) -> bool {
        self.core.lock().expect("session core poisoned").generation == generation
    }

    fn current_volume(&self) -> f64 {
        self.core.lock().expect("session core poisoned").volume
    }

    fn stop_current_playback(&self, advance_generation: bool) -> (bool, u64) {
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        let (playback, mut handle, video, generation) = {
            let mut core = self.core.lock().expect("session core poisoned");
            if advance_generation {
                core.generation += 1;
            }
            let playback = core.playback.take();
            let handle = core.sink_handle.take();
            let video = core.video.take();
            core.duration = None;
            core.title = None;
            core.eof_reached = false;
            core.last_time_pos = None;
            core.seek_in_progress = false;
            (playback, handle, video, core.generation)
        };
        self.window_link.clear_playback(generation);
        if let Some(playback) = &playback {
            playback.request_stop();
        }
        if let Some(handle) = handle.as_mut() {
            handle.stop_and_join();
        }
        if let Some(video) = &video {
            video.stop();
        }
        (playback.is_some() || video.is_some(), generation)
    }

    fn property_value(&self, property: &str) -> Option<Value> {
        let core = self.core.lock().expect("session core poisoned");
        match property {
            "mpv-version" => Some(Value::String(format!(
                "ytb-player {}",
                crate::engine_version()
            ))),
            "time-pos" => core
                .playback
                .as_ref()
                .map(|playback| serde_json::json!(playback.position_seconds()))
                .or_else(|| {
                    core.video
                        .as_ref()
                        .map(|_| serde_json::json!(fallback_position(&core)))
                }),
            "duration" => core.duration.map(serde_json::Value::from),
            "pause" => Some(Value::Bool(core.pause)),
            "volume" => Some(serde_json::json!(core.volume)),
            "eof-reached" => Some(Value::Bool(core.eof_reached)),
            "audio-device" => Some(Value::String(core.audio_device.clone())),
            "speed" => Some(serde_json::json!(core.speed)),
            "paused-for-cache" => Some(Value::Bool(false)),
            "media-title" => core
                .title
                .as_ref()
                .map(|title| Value::String(title.clone())),
            "video-params" => core.video.as_ref().map(|video| {
                let params = video.shared().params();
                serde_json::json!({
                    "w": params.width,
                    "h": params.height,
                    "dw": params.width,
                    "dh": params.height,
                    "aspect": params.width as f64 / params.height.max(1) as f64,
                    "fps": params.fps,
                    "pixelformat": "yuv420p",
                })
            }),
            _ => None,
        }
    }

    fn observe_property(
        &self,
        client_id: u64,
        id: u64,
        property: &str,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        if !OBSERVABLE_PROPERTIES.contains(&property) {
            return outcome(CommandResponse::property_unavailable(request_id));
        }
        {
            let mut core = self.core.lock().expect("session core poisoned");
            let entries = core.observers.entry(client_id).or_default();
            entries.retain(|(existing_id, _)| *existing_id != id);
            entries.push((id, property.to_string()));
        }
        let mut events = Vec::new();
        if let Some(value) = self.property_value(property) {
            events.push(SessionEvent::Targeted {
                client_id,
                value: property_change_event(id, property, value),
            });
        }
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    fn seek_to(&self, seconds: f64, request_id: Option<u64>) -> CommandOutcome {
        if !seconds.is_finite() || seconds < 0.0 {
            return outcome(CommandResponse::invalid_parameter(request_id));
        }
        let _operation = self
            .playback_operation
            .lock()
            .expect("playback operation poisoned");
        let (generation, playback, video, has_media, duration) = {
            let core = self.core.lock().expect("session core poisoned");
            (
                core.generation,
                core.playback.clone(),
                core.video.clone(),
                core.playback.is_some() || core.video.is_some(),
                core.duration,
            )
        };
        if !has_media {
            return outcome(CommandResponse::success(None, request_id));
        }
        let target = duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .map_or(seconds, |duration| seconds.min(duration));
        {
            let mut core = self.core.lock().expect("session core poisoned");
            core.seek_seq = core.seek_seq.wrapping_add(1);
            core.seek_in_progress = true;
            if let Some(playback) = &playback {
                playback.begin_seek();
            }
        }
        if let Some(video) = &video {
            video.seek(target);
        }
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation {
                core.seek_in_progress = false;
                if let Some(playback) = &playback {
                    playback.finish_seek(target);
                }
                return outcome(CommandResponse::success(None, request_id));
            }
            core.eof_reached = false;
            core.last_time_pos = Some(target);
            core.fallback_base = target;
            core.fallback_started = Instant::now();
            core.seek_in_progress = false;
        }
        if let Some(playback) = &playback {
            playback.finish_seek(target);
        }
        self.window_link.notify_seek(target, generation);
        let mut events = Vec::new();
        events.extend(self.observer_events("eof-reached", Value::Bool(false)));
        events.extend(self.observer_events("time-pos", serde_json::json!(target)));
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    fn set_property(
        &self,
        property: &str,
        value: Value,
        request_id: Option<u64>,
    ) -> CommandOutcome {
        let valid = match property {
            "pause" => value.as_bool().map(|pause| {
                let playback = {
                    let mut core = self.core.lock().expect("session core poisoned");
                    if pause && !core.pause {
                        core.fallback_base = fallback_position(&core);
                    }
                    if !pause && core.pause {
                        core.fallback_started = Instant::now();
                    }
                    core.pause = pause;
                    core.playback.clone()
                };
                self.window_link.set_paused(pause);
                if let Some(playback) = playback {
                    playback.set_paused(pause);
                }
            }),
            "volume" => value
                .as_f64()
                .filter(|volume| volume.is_finite())
                .map(|volume| {
                    let playback = {
                        let mut core = self.core.lock().expect("session core poisoned");
                        core.volume = volume;
                        core.playback.clone()
                    };
                    if let Some(playback) = playback {
                        playback.set_volume(volume);
                    }
                }),
            "audio-device" => value.as_str().map(|device| {
                self.core
                    .lock()
                    .expect("session core poisoned")
                    .audio_device = device.to_string();
            }),
            _ => None,
        };
        if valid.is_none() {
            return if OBSERVABLE_PROPERTIES.contains(&property) {
                outcome(CommandResponse::invalid_parameter(request_id))
            } else {
                outcome(CommandResponse::property_unavailable(request_id))
            };
        }
        let events = self.observer_events(property, value);
        CommandOutcome {
            response: CommandResponse::success(None, request_id),
            events,
            shutdown: false,
        }
    }

    fn observer_events(&self, property: &str, value: Value) -> Vec<SessionEvent> {
        let core = self.core.lock().expect("session core poisoned");
        let mut events = Vec::new();
        for (client_id, registrations) in &core.observers {
            for (id, registered_property) in registrations {
                if registered_property == property {
                    events.push(SessionEvent::Targeted {
                        client_id: *client_id,
                        value: property_change_event(*id, property, value.clone()),
                    });
                }
            }
        }
        events
    }

    fn emit_time_position_if_changed(&self) {
        let mut video_eof_generation = None;
        let position = {
            let mut core = self.core.lock().expect("session core poisoned");
            let position = if let Some(playback) = &core.playback {
                playback.position_seconds()
            } else if core.video.is_some() {
                fallback_position(&core)
            } else {
                return;
            };
            let video_eof = core.playback.is_none() && video_eof_reached(&core);
            if video_eof && !core.eof_reached {
                video_eof_generation = Some(core.generation);
            }
            if core
                .last_time_pos
                .is_some_and(|last| (last - position).abs() < 0.01)
                && video_eof_generation.is_none()
            {
                return;
            }
            core.last_time_pos = Some(position);
            position
        };
        let events = self.observer_events("time-pos", serde_json::json!(position));
        self.emit_events(events);
        if let Some(generation) = video_eof_generation {
            self.on_eof(generation, None);
        }
    }
}

fn video_eof_reached(core: &SessionCore) -> bool {
    if core.pause {
        return false;
    }
    let Some(video) = core.video.as_ref() else {
        return false;
    };
    match core.duration {
        Some(duration) if duration.is_finite() && duration > 0.0 => {
            fallback_position(core) >= duration
        }
        _ => video.shared().is_eof() && video.shared().queue_len() == 0,
    }
}

fn fallback_position(core: &SessionCore) -> f64 {
    let elapsed = if core.pause {
        0.0
    } else {
        core.fallback_started.elapsed().as_secs_f64()
    };
    let position = core.fallback_base + elapsed;
    match core.duration {
        Some(duration) if duration.is_finite() && duration > 0.0 => position.min(duration),
        _ => position,
    }
}

fn load_media_file(
    path: &Path,
    output_spec: crate::model::AudioSpec,
    start: f64,
) -> Result<LoadedMedia, crate::error::YtbError> {
    let (has_audio, has_video) = probe_stream_types(path)?;
    if !has_audio && !has_video {
        return Err(crate::error::YtbError::InvalidInput(format!(
            "音声ストリームと映像ストリームがありません: {}",
            path.display()
        )));
    }
    let audio_track = if has_audio {
        Some(decode_audio_file(path, output_spec)?)
    } else {
        None
    };
    let video_probe = if has_video {
        Some(probe_video_file(path)?)
    } else {
        None
    };
    let video = if has_video {
        Some(Arc::new(VideoPlaybackHandle::start(path, start)?))
    } else {
        None
    };
    let audio_duration = audio_track
        .as_ref()
        .map(|track| track.duration)
        .unwrap_or(0.0);
    let video_duration = video_probe
        .as_ref()
        .map(|probe| probe.duration_seconds)
        .unwrap_or(0.0);
    let title = audio_track
        .as_ref()
        .map(|track| track.title.clone())
        .filter(|title| !title.is_empty())
        .or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    Ok(LoadedMedia {
        audio_track,
        video,
        duration: audio_duration.max(video_duration),
        title,
    })
}

fn outcome(response: CommandResponse) -> CommandOutcome {
    CommandOutcome {
        response,
        events: Vec::new(),
        shutdown: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::NullAudioSink;

    fn session() -> Arc<PlayerSession> {
        PlayerSession::new(
            Arc::new(NullAudioSink::new()),
            true,
            100.0,
            1.0,
            "auto".to_string(),
        )
    }

    #[test]
    fn get_mpv_version_uses_ytb_player_prefix() {
        let session = session();
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("get_property"), Value::from("mpv-version")],
                request_id: Some(3),
            },
        );
        assert_eq!(outcome.response.error, "success");
        assert!(outcome
            .response
            .data
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("ytb-player "));
    }

    #[test]
    fn observe_property_returns_initial_event_after_response() {
        let session = session();
        let outcome = session.handle_command(
            7,
            CommandRequest {
                command: vec![
                    Value::from("observe_property"),
                    Value::from(42),
                    Value::from("pause"),
                ],
                request_id: Some(1),
            },
        );
        assert_eq!(outcome.response.error, "success");
        assert_eq!(outcome.events.len(), 1);
    }

    #[test]
    fn unknown_property_uses_mpv_error_words() {
        let session = session();
        let outcome = session.handle_command(
            1,
            CommandRequest {
                command: vec![Value::from("get_property"), Value::from("unknown")],
                request_id: None,
            },
        );
        assert_eq!(outcome.response.error, "property unavailable");
    }

    #[test]
    fn loadfile_start_offset_is_not_counted_twice() {
        let session = session();
        let spec = session.sink.spec();
        let frames = (spec.sample_rate as usize) / 5;
        let track = crate::model::AudioTrack {
            spec,
            samples: vec![0.0; frames * usize::from(spec.channels)],
            duration: 0.2,
            title: "start-test".to_string(),
        };
        session.finish_load(0, track, 0.1);
        let position = session
            .property_value("time-pos")
            .and_then(|value| value.as_f64())
            .expect("time-pos が取得できること");
        assert!((0.09..0.14).contains(&position), "position={position}");
        assert!(position < 0.15, "position={position}");
        session.stop_current_playback(false);
    }
}
