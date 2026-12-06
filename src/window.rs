use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState};
use winit::monitor::MonitorHandle;
use winit::window::{Fullscreen, Window, WindowId, WindowLevel};

use crate::audio::PlaybackShared;
use crate::error::YtbError;
use crate::ffmpeg::VideoPlaybackShared;
use crate::hdr::{select_hdr_surface, HdrSurfaceOutput, ToneMapping};
use crate::model::TimedYuv420Frame;
use crate::render::{GpuYuvRenderer, RenderColorOptions, SurfaceDrawResult};

struct WindowPlaybackState {
    video: Option<Arc<VideoPlaybackShared>>,
    audio: Option<Arc<PlaybackShared>>,
    /// (開始時刻, 基準位置, pause, duration, speed)
    fallback_clock: Option<(Instant, f64, bool, f64, f64)>,
    generation: u64,
}

/// mpv 互換の窓制御状態。`geometry` は `WxH` または `WxH±x±y`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowControlState {
    pub fullscreen: bool,
    pub maximized: bool,
    pub ontop: bool,
    pub border: bool,
    pub geometry: Option<String>,
}

impl Default for WindowControlState {
    fn default() -> Self {
        Self {
            fullscreen: false,
            maximized: false,
            ontop: false,
            border: true,
            geometry: None,
        }
    }
}

/// geometry 文字列が mpv 互換形式でないことを表すエラー。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometryParseError;

impl std::fmt::Display for GeometryParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid geometry")
    }
}

impl std::error::Error for GeometryParseError {}

/// `WxH±x±y` の解釈済み geometry。負の座標は mpv 同様に右・下からの距離を表す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometrySpec {
    pub width: u32,
    pub height: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
}

/// mpv geometry 文字列を解釈する。空文字は「指定なし」として受理する。
pub fn parse_geometry(value: &str) -> Result<Option<GeometrySpec>, GeometryParseError> {
    if value.is_empty() {
        return Ok(None);
    }
    let position_at = value.find(['+', '-']).unwrap_or(value.len());
    let (size, position) = value.split_at(position_at);
    let (width, height) = size.split_once('x').ok_or(GeometryParseError)?;
    if width.is_empty()
        || height.is_empty()
        || !width.bytes().all(|byte| byte.is_ascii_digit())
        || !height.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(GeometryParseError);
    }
    let width = width.parse::<u32>().map_err(|_| GeometryParseError)?;
    let height = height.parse::<u32>().map_err(|_| GeometryParseError)?;
    if width == 0 || height == 0 {
        return Err(GeometryParseError);
    }
    if position.is_empty() {
        return Ok(Some(GeometrySpec {
            width,
            height,
            x: None,
            y: None,
        }));
    }
    let (x, y) = parse_signed_pair(position).ok_or(GeometryParseError)?;
    Ok(Some(GeometrySpec {
        width,
        height,
        x: Some(x),
        y: Some(y),
    }))
}

fn parse_signed_pair(value: &str) -> Option<(i32, i32)> {
    let first_sign = match value.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = &value[1..];
    let digits = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    let x = rest[..digits].parse::<i32>().ok()? * first_sign;
    let remainder = &rest[digits..];
    let second_sign = match remainder.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let y_digits = &remainder[1..];
    if y_digits.is_empty() || !y_digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let y = y_digits.parse::<i32>().ok()? * second_sign;
    Some((x, y))
}

/// 窓入力から上位層へ受け渡す再生操作イベント。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowInputEvent {
    AdjustVolumeTicks(f64),
    SilentFrameStep,
    SilentFrameBackStep,
}

type WindowInputNotify = Arc<dyn Fn() + Send + Sync>;
type WindowWakeNotify = Arc<dyn Fn() + Send + Sync>;

const WINDOW_INPUT_QUEUE_CAPACITY: usize = 64;

/// イベントループ側で検出した窓プロパティ変更。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowPropertyValue {
    Bool(bool),
    U64(u64),
}

/// IPC セッションと winit イベントループの間で再生対象と窓制御を受け渡す共有状態。
pub struct WindowPlaybackLink {
    state: Mutex<WindowPlaybackState>,
    window_control: Mutex<WindowControlState>,
    window_control_revision: AtomicU64,
    window_id: Mutex<Option<u64>>,
    window_mode: AtomicBool,
    window_notifications: Mutex<Vec<(&'static str, WindowPropertyValue)>>,
    shutdown: AtomicBool,
    tone_mapping: Mutex<ToneMapping>,
    hdr_compute_peak: AtomicBool,
    input_events: Mutex<VecDeque<WindowInputEvent>>,
    input_notify: Mutex<Option<WindowInputNotify>>,
    wake_notify: Mutex<Option<WindowWakeNotify>>,
    session_notify: Mutex<Option<WindowWakeNotify>>,
}

impl WindowPlaybackLink {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(WindowPlaybackState {
                video: None,
                audio: None,
                fallback_clock: None,
                generation: 0,
            }),
            window_control: Mutex::new(WindowControlState::default()),
            window_control_revision: AtomicU64::new(0),
            window_id: Mutex::new(None),
            window_mode: AtomicBool::new(false),
            window_notifications: Mutex::new(Vec::new()),
            shutdown: AtomicBool::new(false),
            tone_mapping: Mutex::new(ToneMapping::Clip),
            hdr_compute_peak: AtomicBool::new(false),
            input_events: Mutex::new(VecDeque::new()),
            input_notify: Mutex::new(None),
            wake_notify: Mutex::new(None),
            session_notify: Mutex::new(None),
        }
    }

    pub fn set_hdr_options(&self, tone_mapping: ToneMapping, hdr_compute_peak: bool) {
        *self.tone_mapping.lock().expect("tone mapping poisoned") = tone_mapping;
        self.hdr_compute_peak
            .store(hdr_compute_peak, Ordering::Release);
        self.notify_wake();
    }

    pub fn hdr_options(&self) -> (ToneMapping, bool) {
        (
            *self.tone_mapping.lock().expect("tone mapping poisoned"),
            self.hdr_compute_peak.load(Ordering::Acquire),
        )
    }

    /// 入力イベント到着を上位層へ知らせるコールバックを登録する。
    pub fn set_input_notify(&self, callback: Option<WindowInputNotify>) {
        *self
            .input_notify
            .lock()
            .expect("window input notify poisoned") = callback;
    }

    /// イベントループを即時起床させるコールバックを登録する。
    pub fn set_wake_notify(&self, callback: Option<WindowWakeNotify>) {
        *self
            .wake_notify
            .lock()
            .expect("window wake notify poisoned") = callback;
    }

    pub fn set_session_notify(&self, callback: Option<WindowWakeNotify>) {
        *self
            .session_notify
            .lock()
            .expect("window session notify poisoned") = callback;
    }

    pub fn wake(&self) {
        self.notify_wake();
    }

    fn notify_session(&self) {
        if let Some(callback) = self
            .session_notify
            .lock()
            .expect("window session notify poisoned")
            .clone()
        {
            callback();
        }
    }

    fn notify_wake(&self) {
        self.notify_session();
        for callback in [self
            .wake_notify
            .lock()
            .expect("window wake notify poisoned")
            .clone()]
        .into_iter()
        .flatten()
        {
            callback();
        }
    }

    fn playback_paused(&self) -> bool {
        self.state
            .lock()
            .expect("window playback state poisoned")
            .fallback_clock
            .map(|(_, _, paused, _, _)| paused)
            .unwrap_or(true)
    }

    pub(crate) fn push_input_event(&self, event: WindowInputEvent) {
        {
            let mut events = self
                .input_events
                .lock()
                .expect("window input events poisoned");
            let mut coalesced = false;
            if let WindowInputEvent::AdjustVolumeTicks(ticks) = event {
                if let Some(WindowInputEvent::AdjustVolumeTicks(pending)) = events
                    .iter_mut()
                    .rev()
                    .find(|queued| matches!(queued, WindowInputEvent::AdjustVolumeTicks(_)))
                {
                    *pending += ticks;
                    coalesced = true;
                }
            }
            if !coalesced {
                if events.len() >= WINDOW_INPUT_QUEUE_CAPACITY {
                    events.pop_front();
                }
                events.push_back(event);
            }
        }
        let callback = self
            .input_notify
            .lock()
            .expect("window input notify poisoned")
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    pub fn drain_input_events(&self) -> Vec<WindowInputEvent> {
        self.input_events
            .lock()
            .expect("window input events poisoned")
            .drain(..)
            .collect()
    }

    pub fn set_playback(
        self: &Arc<Self>,
        video: Option<Arc<VideoPlaybackShared>>,
        audio: Option<Arc<PlaybackShared>>,
        start_seconds: f64,
        duration_seconds: f64,
        generation: u64,
    ) {
        let mut state = self.state.lock().expect("window playback state poisoned");
        if generation < state.generation {
            return;
        }
        state.generation = generation;
        state.video = video;
        state.audio = audio;
        state.fallback_clock = Some((Instant::now(), start_seconds, false, duration_seconds, 1.0));
        drop(state);
        if let Some(video) = self.playback().0 {
            let weak = Arc::downgrade(self);
            video.set_frame_arrival_notify(Some(Arc::new(move || {
                if let Some(link) = weak.upgrade() {
                    link.notify_wake();
                }
            })));
        }
        self.notify_wake();
    }

    pub fn notify_seek(&self, seconds: f64, generation: u64) {
        let mut state = self.state.lock().expect("window playback state poisoned");
        if generation != state.generation {
            return;
        }
        if let Some((instant, base, _, duration, _)) = state.fallback_clock.as_mut() {
            *instant = Instant::now();
            *base = clamp_media_seconds(seconds, *duration);
        }
        self.notify_wake();
    }

    /// 倍速をフォールバッククロックへ反映する。位置の連続性を保つため基準を畳み込む。
    pub fn set_speed(&self, speed: f64) {
        if let Some((instant, base, paused, duration, current)) = self
            .state
            .lock()
            .expect("window playback state poisoned")
            .fallback_clock
            .as_mut()
        {
            if !*paused {
                *base = clamp_media_seconds(
                    *base + instant.elapsed().as_secs_f64() * (*current).max(0.0),
                    *duration,
                );
                *instant = Instant::now();
            }
            *current = speed;
        }
        self.notify_wake();
    }

    pub fn set_paused(&self, paused: bool) {
        if let Some((instant, base, current, duration, speed)) = self
            .state
            .lock()
            .expect("window playback state poisoned")
            .fallback_clock
            .as_mut()
        {
            if paused == *current {
                return;
            }
            if paused {
                *base = clamp_media_seconds(
                    *base + instant.elapsed().as_secs_f64() * (*speed).max(0.0),
                    *duration,
                );
            } else {
                *instant = Instant::now();
            }
            *current = paused;
        }
        self.notify_wake();
    }

    pub fn fallback_seconds(&self) -> f64 {
        self.state
            .lock()
            .expect("window playback state poisoned")
            .fallback_clock
            .map(|(instant, base, paused, _duration, speed)| {
                if paused {
                    base
                } else {
                    base + instant.elapsed().as_secs_f64() * speed.max(0.0)
                }
            })
            .unwrap_or(0.0)
    }

    pub fn playback_speed(&self) -> f64 {
        self.state
            .lock()
            .expect("window playback state poisoned")
            .fallback_clock
            .map(|(_, _, _, _, speed)| speed)
            .unwrap_or(1.0)
    }

    pub fn playback(
        &self,
    ) -> (
        Option<Arc<VideoPlaybackShared>>,
        Option<Arc<PlaybackShared>>,
        u64,
    ) {
        let state = self.state.lock().expect("window playback state poisoned");
        (state.video.clone(), state.audio.clone(), state.generation)
    }

    pub fn clear_playback(&self, generation: u64) {
        let mut state = self.state.lock().expect("window playback state poisoned");
        state.generation = state.generation.max(generation);
        state.video = None;
        state.audio = None;
        state.fallback_clock = None;
        drop(state);
        self.notify_wake();
    }

    pub fn configure_window_control(&self, state: WindowControlState) {
        *self.window_control.lock().expect("window control poisoned") = state;
        self.window_control_revision.fetch_add(1, Ordering::AcqRel);
        self.notify_wake();
    }

    pub fn window_control_revision(&self) -> u64 {
        self.window_control_revision.load(Ordering::Acquire)
    }

    fn bump_window_control_revision(&self) {
        self.window_control_revision.fetch_add(1, Ordering::AcqRel);
        self.notify_wake();
    }

    fn remove_pending_window_notification_locked(
        &self,
        property: &'static str,
        _control: &mut WindowControlState,
    ) {
        self.window_notifications
            .lock()
            .expect("window notifications poisoned")
            .retain(|(queued, _)| *queued != property);
    }

    pub fn window_control_state(&self) -> WindowControlState {
        self.window_control
            .lock()
            .expect("window control poisoned")
            .clone()
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        let mut control = self.window_control.lock().expect("window control poisoned");
        control.fullscreen = fullscreen;
        self.bump_window_control_revision();
        self.remove_pending_window_notification_locked("fullscreen", &mut control);
    }

    pub fn set_maximized(&self, maximized: bool) {
        let mut control = self.window_control.lock().expect("window control poisoned");
        control.maximized = maximized;
        self.bump_window_control_revision();
        self.remove_pending_window_notification_locked("window-maximized", &mut control);
    }

    pub fn set_ontop(&self, ontop: bool) {
        self.window_control
            .lock()
            .expect("window control poisoned")
            .ontop = ontop;
        self.bump_window_control_revision();
    }

    pub fn set_border(&self, border: bool) {
        self.window_control
            .lock()
            .expect("window control poisoned")
            .border = border;
        self.bump_window_control_revision();
    }

    pub fn set_geometry(&self, geometry: Option<String>) {
        self.window_control
            .lock()
            .expect("window control poisoned")
            .geometry = geometry;
        self.bump_window_control_revision();
    }

    pub fn set_window_id(&self, window_id: u64) {
        let mut current = self.window_id.lock().expect("window id poisoned");
        if *current != Some(window_id) {
            *current = Some(window_id);
            self.queue_window_notification("window-id", WindowPropertyValue::U64(window_id));
        }
    }

    /// OS 側で検出した fullscreen/maximized を、IPC 側の control revision が
    /// 変わっていない場合だけ反映する。返り値は実際に反映できたかどうか。
    pub fn sync_window_mode_if_revision(
        &self,
        fullscreen: bool,
        maximized: bool,
        expected_revision: u64,
    ) -> bool {
        let mut control = self.window_control.lock().expect("window control poisoned");
        if self.window_control_revision() != expected_revision {
            return false;
        }
        let changed = {
            let mut notifications = self
                .window_notifications
                .lock()
                .expect("window notifications poisoned");
            let mut changed = false;
            if control.fullscreen != fullscreen {
                control.fullscreen = fullscreen;
                notifications.retain(|(queued, _)| *queued != "fullscreen");
                notifications.push(("fullscreen", WindowPropertyValue::Bool(fullscreen)));
                changed = true;
            }
            if control.maximized != maximized {
                control.maximized = maximized;
                notifications.retain(|(queued, _)| *queued != "window-maximized");
                notifications.push(("window-maximized", WindowPropertyValue::Bool(maximized)));
                changed = true;
            }
            changed
        };
        drop(control);
        if changed {
            self.notify_session();
        }
        true
    }

    pub fn queue_window_notification(&self, property: &'static str, value: WindowPropertyValue) {
        let mut notifications = self
            .window_notifications
            .lock()
            .expect("window notifications poisoned");
        notifications.retain(|(queued, _)| *queued != property);
        notifications.push((property, value));
        drop(notifications);
        self.notify_session();
    }

    pub fn drain_window_notifications(&self) -> Vec<(&'static str, WindowPropertyValue)> {
        std::mem::take(
            &mut *self
                .window_notifications
                .lock()
                .expect("window notifications poisoned"),
        )
    }

    pub fn window_id(&self) -> Option<u64> {
        *self.window_id.lock().expect("window id poisoned")
    }

    pub fn set_window_mode(&self, enabled: bool) {
        self.window_mode.store(enabled, Ordering::Release);
    }

    pub fn is_window_mode(&self) -> bool {
        self.window_mode.load(Ordering::Acquire)
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.notify_wake();
        self.input_notify
            .lock()
            .expect("window input notify poisoned")
            .take();
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

fn clamp_media_seconds(seconds: f64, duration: f64) -> f64 {
    if duration.is_finite() && duration > 0.0 {
        seconds.min(duration)
    } else {
        seconds
    }
}

impl Default for WindowPlaybackLink {
    fn default() -> Self {
        Self::new()
    }
}

fn select_geometry_monitor(
    event_loop: &ActiveEventLoop,
    window: &Window,
    screen_index: Option<usize>,
) -> Option<MonitorHandle> {
    let monitors: Vec<MonitorHandle> = event_loop.available_monitors().collect();
    screen_index
        .and_then(|index| monitors.get(index).cloned())
        .or_else(|| window.current_monitor())
        .or_else(|| monitors.first().cloned())
}

fn resolve_geometry_position(spec: GeometrySpec, monitor: &MonitorHandle) -> PhysicalPosition<i32> {
    let monitor_position = monitor.position();
    let monitor_size = monitor.size();
    let width = i64::from(spec.width);
    let height = i64::from(spec.height);
    let monitor_x = i64::from(monitor_position.x);
    let monitor_y = i64::from(monitor_position.y);
    let monitor_width = i64::from(monitor_size.width);
    let monitor_height = i64::from(monitor_size.height);
    let x = match spec.x {
        Some(x) if x >= 0 => monitor_x + i64::from(x),
        Some(x) => monitor_x + monitor_width - width + i64::from(x),
        None => monitor_x + (monitor_width - width).max(0) / 2,
    };
    let y = match spec.y {
        Some(y) if y >= 0 => monitor_y + i64::from(y),
        Some(y) => monitor_y + monitor_height - height + i64::from(y),
        None => monitor_y + (monitor_height - height).max(0) / 2,
    };
    PhysicalPosition::new(
        x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
    )
}

fn apply_geometry_to_window(window: &Window, spec: GeometrySpec, monitor: Option<&MonitorHandle>) {
    let _ = window.request_inner_size(PhysicalSize::new(spec.width, spec.height));
    if spec.x.is_some() || spec.y.is_some() {
        if let Some(monitor) = monitor {
            window.set_outer_position(resolve_geometry_position(spec, monitor));
        }
    }
}

#[cfg(all(unix, not(target_os = "macos"), target_pointer_width = "64"))]
fn xlib_window_id(window: std::ffi::c_ulong) -> u64 {
    window
}

#[cfg(all(unix, not(target_os = "macos"), target_pointer_width = "32"))]
fn xlib_window_id(window: std::ffi::c_ulong) -> u64 {
    u64::from(window)
}

fn numeric_window_id(window: &Window) -> Option<u64> {
    let raw = window.window_handle().ok()?.as_raw();
    match raw {
        #[cfg(windows)]
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as u64),
        #[cfg(all(unix, not(target_os = "macos")))]
        RawWindowHandle::Xlib(handle) => Some(xlib_window_id(handle.window)),
        #[cfg(all(unix, not(target_os = "macos")))]
        RawWindowHandle::Xcb(handle) => Some(u64::from(handle.window.get())),
        _ => None,
    }
}

fn mouse_wheel_volume_ticks(delta: MouseScrollDelta) -> f64 {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => f64::from(y),
        MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => y / 30.0,
    }
}

fn unmodified_frame_step_key(key: &str, modifiers: ModifiersState) -> Option<WindowInputEvent> {
    if !modifiers.is_empty() {
        return None;
    }
    match key {
        "," => Some(WindowInputEvent::SilentFrameBackStep),
        "." => Some(WindowInputEvent::SilentFrameStep),
        _ => None,
    }
}

struct PlayerWindowApp {
    link: Arc<WindowPlaybackLink>,
    title: String,
    window: Option<Arc<Window>>,
    instance: Option<wgpu::Instance>,
    surface: Option<wgpu::Surface<'static>>,
    surface_config: Option<wgpu::SurfaceConfiguration>,
    surface_capabilities: Option<wgpu::SurfaceCapabilities>,
    sdr_surface_format: Option<wgpu::TextureFormat>,
    renderer: Option<GpuYuvRenderer>,
    current_frame: Option<TimedYuv420Frame>,
    current_generation: Option<u64>,
    surface_cleared: bool,
    init_error: Option<String>,
    screen_index: Option<usize>,
    applied_window_state: Option<WindowControlState>,
    pending_mode_change: Option<Instant>,
    /// 全画面・最大化中に保留された geometry を通常窓復帰後へ適用するため、
    /// 実際に適用済みの geometry だけを独立して記録する。
    applied_geometry: Option<Option<String>>,
    modifiers: ModifiersState,
}

impl PlayerWindowApp {
    fn new(link: Arc<WindowPlaybackLink>, title: String, screen_index: Option<usize>) -> Self {
        Self {
            link,
            title,
            window: None,
            instance: None,
            surface: None,
            surface_config: None,
            surface_capabilities: None,
            sdr_surface_format: None,
            renderer: None,
            current_frame: None,
            current_generation: None,
            surface_cleared: false,
            init_error: None,
            screen_index,
            applied_window_state: None,
            pending_mode_change: None,
            applied_geometry: None,
            modifiers: ModifiersState::empty(),
        }
    }

    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<(), YtbError> {
        if self.window.is_some() {
            return Ok(());
        }
        let attributes = Window::default_attributes()
            .with_title(self.title.clone())
            .with_inner_size(LogicalSize::new(640.0, 360.0));
        let window = Arc::new(event_loop.create_window(attributes).map_err(|error| {
            YtbError::Render(format!("winit ウィンドウを作成できません: {error}"))
        })?);
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(window.clone())
            .map_err(|error| YtbError::Render(format!("wgpu surface を作成できません: {error}")))?;
        let (renderer, capabilities) = GpuYuvRenderer::new_for_surface(&instance, &surface)?;
        if capabilities.formats.is_empty() || capabilities.present_modes.is_empty() {
            return Err(YtbError::Render(
                "surface capabilities に利用可能な format または present mode がありません".into(),
            ));
        }
        let size = window.inner_size();
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| !format.is_srgb())
            .unwrap_or(capabilities.formats[0]);
        let present_mode = capabilities
            .present_modes
            .iter()
            .copied()
            .find(|mode| *mode == wgpu::PresentMode::Fifo)
            .unwrap_or(capabilities.present_modes[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            desired_maximum_frame_latency: 2,
            present_mode,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(renderer.device(), &config);
        let cleared = renderer.clear_surface(&surface);
        self.surface_cleared = matches!(cleared, SurfaceDrawResult::Presented);
        if let Some(window_id) = numeric_window_id(&window) {
            self.link.set_window_id(window_id);
        }
        self.window = Some(window);
        self.instance = Some(instance);
        self.surface = Some(surface);
        self.surface_config = Some(config);
        self.surface_capabilities = Some(capabilities);
        self.sdr_surface_format = Some(format);
        self.renderer = Some(renderer);
        self.apply_window_state(event_loop);
        if self.screen_index.is_some() {
            let state = self.link.window_control_state();
            let has_position = state
                .geometry
                .as_deref()
                .and_then(|value| parse_geometry(value).ok().flatten())
                .is_some_and(|spec| spec.x.is_some() || spec.y.is_some());
            if !has_position {
                if let Some(window) = self.window.as_ref() {
                    if let Some(monitor) =
                        select_geometry_monitor(event_loop, window, self.screen_index)
                    {
                        let size = window.inner_size();
                        let geometry = state
                            .geometry
                            .as_deref()
                            .and_then(|value| parse_geometry(value).ok().flatten());
                        window.set_outer_position(resolve_geometry_position(
                            GeometrySpec {
                                width: geometry.map(|spec| spec.width).unwrap_or(size.width),
                                height: geometry.map(|spec| spec.height).unwrap_or(size.height),
                                x: None,
                                y: None,
                            },
                            &monitor,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// IPC が更新した desired state をイベントループ側の実ウィンドウへ適用する。
    /// winit の窓操作をイベントループ所有側へ寄せるため、IPC スレッドから直接触らない。
    fn apply_window_state(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let control_revision = self.link.window_control_revision();
        let desired = self.link.window_control_state();
        let previous = self.applied_window_state.clone().unwrap_or_default();
        let apply_fullscreen = |window: &Window| {
            let monitor = desired
                .fullscreen
                .then(|| select_geometry_monitor(event_loop, window, self.screen_index))
                .flatten();
            window.set_fullscreen(
                desired
                    .fullscreen
                    .then_some(Fullscreen::Borderless(monitor)),
            );
        };
        // Windows では maximize 解除の ShowWindow が後から走ると fullscreen の
        // SetWindowPos を元サイズへ戻す。したがって全画面へ入るときは maximize を先に
        // 解き、全画面から出るときは fullscreen 解除を先に適用する。
        let mode_command_changed =
            previous.fullscreen != desired.fullscreen || previous.maximized != desired.maximized;
        if mode_command_changed {
            self.pending_mode_change = Some(Instant::now());
        }
        let entering_fullscreen = !previous.fullscreen && desired.fullscreen;
        if !entering_fullscreen && previous.fullscreen != desired.fullscreen {
            apply_fullscreen(&window);
        }
        if previous.maximized != desired.maximized {
            window.set_maximized(desired.maximized);
        }
        if entering_fullscreen {
            apply_fullscreen(&window);
        }
        if previous.ontop != desired.ontop {
            window.set_window_level(if desired.ontop {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        }
        if previous.border != desired.border {
            window.set_decorations(desired.border);
        }
        // geometry は全画面・最大化中に変更されることがある。その場合は実ウィンドウへ
        // 適用せず、通常窓へ戻った時点で保留分を適用する。空 geometry は指定解除であり、
        // ytb-player の既定配置（640x360 の中央）へ戻す。
        if self.applied_geometry != Some(desired.geometry.clone())
            && !desired.fullscreen
            && !desired.maximized
        {
            match desired.geometry.as_deref() {
                Some(value) => {
                    if let Ok(Some(spec)) = parse_geometry(value) {
                        let monitor =
                            select_geometry_monitor(event_loop, &window, self.screen_index);
                        apply_geometry_to_window(&window, spec, monitor.as_ref());
                    }
                }
                None => {
                    let spec = GeometrySpec {
                        width: 640,
                        height: 360,
                        x: None,
                        y: None,
                    };
                    let monitor = select_geometry_monitor(event_loop, &window, self.screen_index);
                    let _ = window.request_inner_size(PhysicalSize::new(spec.width, spec.height));
                    if let Some(monitor) = monitor.as_ref() {
                        window.set_outer_position(resolve_geometry_position(spec, monitor));
                    }
                }
            }
            self.applied_geometry = Some(desired.geometry.clone());
        }
        self.applied_window_state = Some(desired.clone());
        self.sync_actual_window_mode(&window, desired, control_revision);
    }

    /// IPC からの mode 変更が残っていないときだけ、OS/ユーザー操作による実状態を
    /// `WindowControlState` と observer 通知へ反映する。mode 変更直後は winit/OS の
    /// 反映遅延をユーザ操作と誤認しないよう、実状態が desired と一致するまで待つ。
    fn sync_actual_window_mode(
        &mut self,
        window: &Window,
        desired: WindowControlState,
        control_revision: u64,
    ) {
        let actual_fullscreen = window.fullscreen().is_some();
        let actual_maximized = window.is_maximized();
        if actual_fullscreen == desired.fullscreen && actual_maximized == desired.maximized {
            self.pending_mode_change = None;
            return;
        }
        let mode_change_pending = self
            .pending_mode_change
            .is_some_and(|started| started.elapsed() < Duration::from_millis(500));
        if mode_change_pending {
            return;
        }
        self.pending_mode_change = None;
        if !self.link.sync_window_mode_if_revision(
            actual_fullscreen,
            actual_maximized,
            control_revision,
        ) {
            return;
        }
        if let Some(applied) = self.applied_window_state.as_mut() {
            applied.fullscreen = actual_fullscreen;
            applied.maximized = actual_maximized;
        }
    }

    fn reconfigure_surface(&self) {
        let (Some(surface), Some(config), Some(renderer)) = (
            self.surface.as_ref(),
            self.surface_config.as_ref(),
            self.renderer.as_ref(),
        ) else {
            return;
        };
        surface.configure(renderer.device(), config);
    }

    fn handle_clear_result(&mut self, result: SurfaceDrawResult) {
        match result {
            SurfaceDrawResult::Presented => self.surface_cleared = true,
            SurfaceDrawResult::Outdated | SurfaceDrawResult::Lost => {
                self.surface_cleared = false;
                self.reconfigure_surface();
            }
            SurfaceDrawResult::Skipped => self.surface_cleared = false,
            SurfaceDrawResult::Failed(error) => {
                self.surface_cleared = false;
                tracing::warn!(%error, "surface の黒画面クリアに失敗");
            }
        }
    }

    fn clear_surface_once(&mut self) {
        let (Some(renderer), Some(surface)) = (self.renderer.as_ref(), self.surface.as_ref())
        else {
            return;
        };
        let result = renderer.clear_surface(surface);
        self.handle_clear_result(result);
    }

    fn configure_color_output(
        &mut self,
        metadata: crate::hdr::VideoColorMetadata,
    ) -> Option<HdrSurfaceOutput> {
        let selection = metadata
            .is_hdr()
            .then(|| {
                self.surface_capabilities
                    .as_ref()
                    .and_then(|capabilities| select_hdr_surface(capabilities, metadata.transfer))
            })
            .flatten();
        let (Some(surface), Some(renderer), Some(config)) = (
            self.surface.as_ref(),
            self.renderer.as_ref(),
            self.surface_config.as_mut(),
        ) else {
            return None;
        };
        if let Some(selection) = selection {
            if config.format != selection.format || config.color_space != selection.color_space {
                config.format = selection.format;
                config.color_space = selection.color_space;
                surface.configure(renderer.device(), config);
            }
            return Some(selection.output);
        }
        if let Some(sdr_format) = self.sdr_surface_format {
            if config.format != sdr_format || config.color_space != wgpu::SurfaceColorSpace::Auto {
                config.format = sdr_format;
                config.color_space = wgpu::SurfaceColorSpace::Auto;
                surface.configure(renderer.device(), config);
            }
        }
        None
    }

    fn sync_current_frame_generation(&mut self, generation: u64) {
        if self.current_generation != Some(generation) {
            self.current_generation = Some(generation);
            if self.current_frame.take().is_some() {
                self.surface_cleared = false;
            }
        }
    }

    fn redraw(&mut self) {
        if self.link.is_shutdown()
            || self.renderer.is_none()
            || self.surface.is_none()
            || self.surface_config.is_none()
        {
            return;
        }
        let (video, audio, generation) = self.link.playback();
        let Some(video) = video else {
            let had_frame =
                self.current_frame.take().is_some() || self.current_generation.take().is_some();
            if had_frame {
                self.surface_cleared = false;
            }
            if !self.surface_cleared {
                self.clear_surface_once();
            }
            return;
        };
        self.sync_current_frame_generation(generation);
        if let Some(error) = video.error() {
            tracing::warn!(%error, "映像 decode スレッドでエラー");
        }
        let master_seconds = audio
            .as_ref()
            .map(|playback| playback.position_seconds())
            .unwrap_or_else(|| self.link.fallback_seconds());
        if let Some(frame) = video.take_due_frame(master_seconds) {
            self.current_frame = Some(frame);
        }
        let Some(frame) = self.current_frame.clone() else {
            if !self.surface_cleared {
                self.clear_surface_once();
            }
            return;
        };
        let metadata = video.color_metadata();
        let surface_output = self.configure_color_output(metadata);
        let (tone_mapping, hdr_compute_peak) = self.link.hdr_options();
        let options = RenderColorOptions {
            metadata,
            tone_mapping,
            hdr_compute_peak,
            measured_peak_nits: video.ensure_measured_peak_nits(&frame),
            surface_output,
            sdr_output_is_srgb: self
                .surface_config
                .as_ref()
                .is_some_and(|config| config.format.is_srgb()),
        };
        let (Some(renderer), Some(surface), Some(config)) = (
            self.renderer.as_ref(),
            self.surface.as_ref(),
            self.surface_config.as_ref(),
        ) else {
            return;
        };
        match renderer.render_to_surface_with_options(&frame.frame, surface, config, &options) {
            SurfaceDrawResult::Presented => self.surface_cleared = false,
            SurfaceDrawResult::Skipped => {}
            SurfaceDrawResult::Outdated | SurfaceDrawResult::Lost => self.reconfigure_surface(),
            SurfaceDrawResult::Failed(error) => {
                tracing::warn!(%error, "surface への映像描画に失敗");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowUserEvent {
    Wake,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowWakeSchedule {
    Wait,
    WakeAt(Instant),
}

fn window_wake_schedule(
    now: Instant,
    playing: bool,
    step_pending: bool,
    next_pts_seconds: Option<f64>,
    master_seconds: f64,
    speed: f64,
) -> WindowWakeSchedule {
    if !playing {
        return WindowWakeSchedule::Wait;
    }
    if step_pending {
        return WindowWakeSchedule::WakeAt(now);
    }
    let Some(pts_seconds) = next_pts_seconds else {
        return WindowWakeSchedule::Wait;
    };
    let delay = ((pts_seconds - master_seconds) / speed.max(0.01)).max(0.0);
    WindowWakeSchedule::WakeAt(now + Duration::from_secs_f64(delay))
}

impl ApplicationHandler<WindowUserEvent> for PlayerWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(error) = self.initialize(event_loop) {
            tracing::warn!(%error, "映像ウィンドウの初期化に失敗");
            self.init_error = Some(error.to_string());
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: WindowUserEvent) {
        if matches!(event, WindowUserEvent::Wake) {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self
            .window
            .as_ref()
            .is_none_or(|window| window.id() != window_id)
        {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                self.link.request_shutdown();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    if let (Some(config), Some(surface), Some(renderer)) = (
                        self.surface_config.as_mut(),
                        self.surface.as_ref(),
                        self.renderer.as_ref(),
                    ) {
                        config.width = size.width;
                        config.height = size.height;
                        surface.configure(renderer.device(), config);
                    }
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let ticks = mouse_wheel_volume_ticks(delta);
                if ticks != 0.0 {
                    self.link
                        .push_input_event(WindowInputEvent::AdjustVolumeTicks(ticks));
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed && !event.repeat {
                    if let Key::Character(text) = event.logical_key.as_ref() {
                        if let Some(input) = unmodified_frame_step_key(text, self.modifiers) {
                            self.link.push_input_event(input);
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.link.is_shutdown() {
            event_loop.exit();
            return;
        }
        self.apply_window_state(event_loop);
        let (video, audio, generation) = self.link.playback();
        let playing = video.is_some() && !self.link.playback_paused();
        let speed = audio
            .as_ref()
            .map(|playback| playback.control().speed)
            .unwrap_or_else(|| self.link.playback_speed());
        let master_seconds = audio
            .as_ref()
            .map(|playback| playback.position_seconds())
            .unwrap_or_else(|| self.link.fallback_seconds());
        let hidden = self.window.as_ref().is_some_and(|window| {
            window.is_minimized() == Some(true)
                || window.inner_size().width == 0
                || window.inner_size().height == 0
        });
        if hidden && playing {
            if let Some(video) = video.as_ref() {
                self.sync_current_frame_generation(generation);
                if let Some(frame) = video.take_latest_due_frame(master_seconds) {
                    self.current_frame = Some(frame);
                }
            }
        }
        let step_pending = video.as_ref().is_some_and(|video| video.has_step_frame());
        let next_pts = video.and_then(|video| video.front_pts_seconds());
        match window_wake_schedule(
            Instant::now(),
            playing,
            step_pending,
            next_pts,
            master_seconds,
            speed,
        ) {
            WindowWakeSchedule::Wait => event_loop.set_control_flow(ControlFlow::Wait),
            WindowWakeSchedule::WakeAt(deadline) => {
                if deadline <= Instant::now() {
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                    event_loop.set_control_flow(ControlFlow::Wait);
                } else {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                }
            }
        }
    }
}

/// winit ウィンドウを所有し、surface 提示だけをイベントループ側で行う。
/// device/queue は GpuYuvRenderer が保持する。
pub fn run_player_window(
    link: Arc<WindowPlaybackLink>,
    title: String,
    screen_index: Option<usize>,
) -> Result<(), YtbError> {
    let event_loop = EventLoop::<WindowUserEvent>::with_user_event()
        .build()
        .map_err(|error| YtbError::Render(format!("winit event loop を作成できません: {error}")))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    link.set_wake_notify(Some(Arc::new(move || {
        let _ = proxy.send_event(WindowUserEvent::Wake);
    })));
    let mut app = PlayerWindowApp::new(Arc::clone(&link), title, screen_index);
    let run_result = event_loop.run_app(&mut app);
    link.set_wake_notify(None);
    run_result
        .map_err(|error| YtbError::Render(format!("winit event loop を実行できません: {error}")))?;
    if let Some(error) = app.init_error {
        return Err(YtbError::Render(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p6_geo_001_mpv_geometry_text_is_parsed() {
        assert_eq!(parse_geometry(""), Ok(None));
        assert_eq!(
            parse_geometry("480x270"),
            Ok(Some(GeometrySpec {
                width: 480,
                height: 270,
                x: None,
                y: None,
            }))
        );
        assert_eq!(
            parse_geometry("480x270-40+30"),
            Ok(Some(GeometrySpec {
                width: 480,
                height: 270,
                x: Some(-40),
                y: Some(30),
            }))
        );
        assert!(parse_geometry("0x270").is_err());
        assert!(parse_geometry("480x270+10").is_err());
        assert!(parse_geometry("garbage").is_err());
    }

    #[test]
    fn p6_win_005_window_id_initialization_is_queued_for_observers() {
        let link = WindowPlaybackLink::new();
        link.set_window_id(42);
        assert_eq!(
            link.drain_window_notifications(),
            vec![("window-id", WindowPropertyValue::U64(42))]
        );
        assert!(link.drain_window_notifications().is_empty());
    }

    #[test]
    fn p6_win_007_ipc_update_discards_pending_os_mode_notification() {
        let link = WindowPlaybackLink::new();
        let revision = link.window_control_revision();
        assert!(link.sync_window_mode_if_revision(false, true, revision));
        link.set_maximized(false);
        assert!(
            link.drain_window_notifications().is_empty(),
            "IPC 更新時に古い OS 通知が残っていないこと"
        );
    }

    #[test]
    fn p6_win_008_stale_revision_does_not_overwrite_ipc_mode_update() {
        let link = WindowPlaybackLink::new();
        let stale_revision = link.window_control_revision();
        link.set_maximized(true);
        assert!(!link.sync_window_mode_if_revision(false, false, stale_revision));
        assert!(link.window_control_state().maximized);
    }

    #[test]
    fn p2_sync_002_video_only_fallback_clock_pauses_and_resumes() {
        let link = Arc::new(WindowPlaybackLink::new());
        link.set_playback(None, None, 0.2, 1.0, 1);
        std::thread::sleep(Duration::from_millis(10));
        link.set_paused(true);
        let paused = link.fallback_seconds();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(link.fallback_seconds(), paused);
        link.set_paused(false);
        std::thread::sleep(Duration::from_millis(5));
        let resumed = link.fallback_seconds();
        assert!(resumed >= paused, "paused={paused}, resumed={resumed}");
        assert!(resumed < paused + 0.2, "paused={paused}, resumed={resumed}");
    }
    #[test]
    fn p9c_input_003_volume_events_coalesce_and_input_queue_is_bounded() {
        let link = WindowPlaybackLink::new();
        link.push_input_event(WindowInputEvent::AdjustVolumeTicks(0.5));
        link.push_input_event(WindowInputEvent::SilentFrameStep);
        link.push_input_event(WindowInputEvent::AdjustVolumeTicks(1.5));
        let events = link.drain_input_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], WindowInputEvent::AdjustVolumeTicks(2.0));
        assert_eq!(events[1], WindowInputEvent::SilentFrameStep);

        for _ in 0..(WINDOW_INPUT_QUEUE_CAPACITY + 20) {
            link.push_input_event(WindowInputEvent::SilentFrameBackStep);
        }
        assert_eq!(link.drain_input_events().len(), WINDOW_INPUT_QUEUE_CAPACITY);
    }

    #[test]
    fn p9c_input_000_mouse_wheel_and_unmodified_keys_map_to_window_events() {
        assert_eq!(
            mouse_wheel_volume_ticks(MouseScrollDelta::LineDelta(0.0, 2.0)),
            2.0
        );
        assert_eq!(
            mouse_wheel_volume_ticks(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                0.0, 60.0
            ))),
            2.0
        );
        assert_eq!(
            unmodified_frame_step_key(",", ModifiersState::empty()),
            Some(WindowInputEvent::SilentFrameBackStep)
        );
        assert_eq!(
            unmodified_frame_step_key(".", ModifiersState::empty()),
            Some(WindowInputEvent::SilentFrameStep)
        );
        assert_eq!(unmodified_frame_step_key(",", ModifiersState::SHIFT), None);
        assert_eq!(
            unmodified_frame_step_key("x", ModifiersState::empty()),
            None
        );
    }

    #[test]
    fn p9d_window_001_paused_or_empty_queue_waits_without_timer_wakeup() {
        let now = Instant::now();
        assert_eq!(
            window_wake_schedule(now, false, false, Some(1.0), 0.0, 1.0),
            WindowWakeSchedule::Wait
        );
        assert_eq!(
            window_wake_schedule(now, true, false, None, 0.0, 1.0),
            WindowWakeSchedule::Wait
        );
    }

    #[test]
    fn p9d_window_002_playing_frame_deadline_and_step_frame_are_scheduled() {
        let now = Instant::now();
        assert_eq!(
            window_wake_schedule(now, true, true, None, 0.0, 1.0),
            WindowWakeSchedule::WakeAt(now)
        );
        assert_eq!(
            window_wake_schedule(now, true, false, Some(0.2), 0.0, 2.0),
            WindowWakeSchedule::WakeAt(now + Duration::from_millis(100))
        );
    }

    #[test]
    fn p9d_window_003_window_notification_wakes_session_notifier() {
        let link = WindowPlaybackLink::new();
        let calls = Arc::new(AtomicU64::new(0));
        let counting = Arc::clone(&calls);
        link.set_session_notify(Some(Arc::new(move || {
            counting.fetch_add(1, Ordering::SeqCst);
        })));
        link.queue_window_notification("window-id", WindowPropertyValue::U64(1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let revision = link.window_control_revision();
        assert!(link.sync_window_mode_if_revision(true, false, revision));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn p9d_window_005_generation_sync_discards_stale_frame() {
        let link = Arc::new(WindowPlaybackLink::new());
        let mut app = PlayerWindowApp::new(link, "test".to_string(), None);
        let frame = TimedYuv420Frame::new(
            0.0,
            crate::model::Yuv420Frame::new_planar(
                2,
                2,
                8,
                1,
                1,
                false,
                vec![0; 4],
                vec![128; 1],
                vec![128; 1],
            ),
        );
        app.current_frame = Some(frame);
        app.surface_cleared = true;

        app.sync_current_frame_generation(7);

        assert_eq!(app.current_generation, Some(7));
        assert!(app.current_frame.is_none());
        assert!(!app.surface_cleared);
    }

    #[test]
    fn p9d_window_004_fallback_clock_speed_is_used_for_frame_deadline() {
        let link = Arc::new(WindowPlaybackLink::new());
        link.set_playback(None, None, 0.0, 1.0, 1);
        link.set_speed(2.0);
        assert_eq!(link.playback_speed(), 2.0);
    }
}
