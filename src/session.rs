use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{broadcast, watch};

use crate::audio::{AudioSink, AudioSinkHandle, PlaybackShared};
use crate::decode::decode_audio_file;
use crate::model::PlaybackControl;
use crate::protocol::{
    end_file_event, property_change_event, simple_event, CommandRequest, CommandResponse,
};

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

struct SessionCore {
    observers: HashMap<u64, Vec<(u64, String)>>,
    playback: Option<Arc<PlaybackShared>>,
    sink_handle: Option<AudioSinkHandle>,
    duration: Option<f64>,
    title: Option<String>,
    pause: bool,
    volume: f64,
    speed: f64,
    audio_device: String,
    eof_reached: bool,
    generation: u64,
    last_time_pos: Option<f64>,
}

/// 再生状態、observer 登録、非同期 loadfile を束ねる最小セッション。
pub struct PlayerSession {
    core: Mutex<SessionCore>,
    event_tx: broadcast::Sender<SessionEvent>,
    shutdown_tx: watch::Sender<bool>,
    sink: Arc<dyn AudioSink>,
    keep_open: bool,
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
                duration: None,
                title: None,
                pause: false,
                volume,
                speed,
                audio_device,
                eof_reached: false,
                generation: 0,
                last_time_pos: None,
            }),
            event_tx,
            shutdown_tx,
            sink,
            keep_open,
            next_client_id: AtomicU64::new(1),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.event_tx.subscribe()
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
            "quit" => {
                self.core.lock().expect("session core poisoned").generation += 1;
                self.stop_current_playback();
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
        let generation = {
            let mut core = self.core.lock().expect("session core poisoned");
            core.generation += 1;
            core.generation
        };
        let had_file = self.stop_current_playback();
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
            let result = decode_audio_file(Path::new(&url), spec);
            match result {
                Ok(track) => session.finish_load(generation, track, start),
                Err(error) => session.fail_load(generation, error.to_string()),
            }
        });
    }

    fn finish_load(self: &Arc<Self>, generation: u64, track: crate::model::AudioTrack, start: f64) {
        if !self.is_current_generation(generation) {
            return;
        }
        let initial = PlaybackControl::new(false, self.current_volume());
        let playback = PlaybackShared::new(track, initial, 0.0);
        if start > 0.0 {
            let frames = (start * f64::from(playback.track.spec.sample_rate)) as u64;
            playback
                .clock
                .advance_up_to(frames, playback.track.frame_count());
        }
        let weak: Weak<PlayerSession> = Arc::downgrade(self);
        let on_eof = Box::new(move || {
            if let Some(session) = weak.upgrade() {
                session.on_eof(generation);
            }
        });
        let mut handle = match self.sink.start(playback.clone(), on_eof) {
            Ok(handle) => handle,
            Err(error) => {
                self.fail_load(generation, error.to_string());
                return;
            }
        };
        {
            let mut core = self.core.lock().expect("session core poisoned");
            if core.generation != generation {
                drop(core);
                playback.request_stop();
                handle.stop_and_join();
                return;
            }
            core.pause = false;
            core.eof_reached = false;
            core.duration = Some(playback.track.duration);
            core.title = Some(playback.track.title.clone());
            core.playback = Some(playback.clone());
            core.sink_handle = Some(handle);
            core.last_time_pos = None;
        }
        let mut events = vec![SessionEvent::Broadcast(simple_event("file-loaded"))];
        for property in [
            "duration",
            "time-pos",
            "pause",
            "eof-reached",
            "media-title",
        ] {
            if let Some(value) = self.property_value(property) {
                events.extend(self.observer_events(property, value));
            }
        }
        self.emit_events(events);
        playback.mark_ready();
    }

    fn fail_load(&self, generation: u64, error: String) {
        if !self.is_current_generation(generation) {
            return;
        }
        tracing::warn!(%error, "loadfile に失敗");
        self.emit_events(vec![SessionEvent::Broadcast(end_file_event("error"))]);
    }

    fn on_eof(&self, generation: u64) {
        if !self.is_current_generation(generation) {
            return;
        }
        let playback = {
            let core = self.core.lock().expect("session core poisoned");
            core.playback.clone()
        };
        let Some(playback) = playback else {
            return;
        };
        if self.keep_open {
            playback.set_paused(true);
        }
        let mut events = Vec::new();
        {
            let mut core = self.core.lock().expect("session core poisoned");
            core.eof_reached = true;
            if self.keep_open {
                core.pause = true;
            }
            core.last_time_pos = Some(playback.position_seconds());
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

    fn stop_current_playback(&self) -> bool {
        let (playback, mut handle) = {
            let mut core = self.core.lock().expect("session core poisoned");
            let playback = core.playback.take();
            let handle = core.sink_handle.take();
            core.duration = None;
            core.title = None;
            core.eof_reached = false;
            core.last_time_pos = None;
            (playback, handle)
        };
        if let Some(playback) = &playback {
            playback.request_stop();
        }
        if let Some(handle) = handle.as_mut() {
            handle.stop_and_join();
        }
        playback.is_some()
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
                .map(|playback| serde_json::json!(playback.position_seconds())),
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
                    core.pause = pause;
                    core.playback.clone()
                };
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
        let (playback, last) = {
            let core = self.core.lock().expect("session core poisoned");
            (core.playback.clone(), core.last_time_pos)
        };
        let Some(playback) = playback else {
            return;
        };
        let position = playback.position_seconds();
        if last.is_some_and(|last| (last - position).abs() < 0.01) {
            return;
        }
        {
            let mut core = self.core.lock().expect("session core poisoned");
            core.last_time_pos = Some(position);
        }
        let events = self.observer_events("time-pos", serde_json::json!(position));
        self.emit_events(events);
    }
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
        session.stop_current_playback();
    }
}
