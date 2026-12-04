use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

use crate::audio::PlaybackShared;
use crate::error::YtbError;
use crate::ffmpeg::VideoPlaybackShared;
use crate::model::TimedYuv420Frame;
use crate::render::{GpuYuvRenderer, SurfaceDrawResult};

struct WindowPlaybackState {
    video: Option<Arc<VideoPlaybackShared>>,
    audio: Option<Arc<PlaybackShared>>,
    /// (開始時刻, 基準位置, pause, duration, speed)
    fallback_clock: Option<(Instant, f64, bool, f64, f64)>,
    generation: u64,
}

/// IPC セッションと winit イベントループの間で再生対象を受け渡す共有状態。
pub struct WindowPlaybackLink {
    state: Mutex<WindowPlaybackState>,
    shutdown: AtomicBool,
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
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn set_playback(
        &self,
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
    }

    pub fn fallback_seconds(&self) -> f64 {
        self.state
            .lock()
            .expect("window playback state poisoned")
            .fallback_clock
            .map(|(instant, base, paused, duration, speed)| {
                let position = if paused {
                    base
                } else {
                    base + instant.elapsed().as_secs_f64() * speed.max(0.0)
                };
                clamp_media_seconds(position, duration)
            })
            .unwrap_or(0.0)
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
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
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

struct PlayerWindowApp {
    link: Arc<WindowPlaybackLink>,
    title: String,
    window: Option<Arc<Window>>,
    instance: Option<wgpu::Instance>,
    surface: Option<wgpu::Surface<'static>>,
    surface_config: Option<wgpu::SurfaceConfiguration>,
    renderer: Option<GpuYuvRenderer>,
    current_frame: Option<TimedYuv420Frame>,
    current_generation: Option<u64>,
    surface_cleared: bool,
    init_error: Option<String>,
}

impl PlayerWindowApp {
    fn new(link: Arc<WindowPlaybackLink>, title: String) -> Self {
        Self {
            link,
            title,
            window: None,
            instance: None,
            surface: None,
            surface_config: None,
            renderer: None,
            current_frame: None,
            current_generation: None,
            surface_cleared: false,
            init_error: None,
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
        self.window = Some(window);
        self.instance = Some(instance);
        self.surface = Some(surface);
        self.surface_config = Some(config);
        self.renderer = Some(renderer);
        Ok(())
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
        if self.current_generation != Some(generation) {
            self.current_generation = Some(generation);
            if self.current_frame.take().is_some() {
                self.surface_cleared = false;
            }
        }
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
        let Some(frame) = self.current_frame.as_ref() else {
            if !self.surface_cleared {
                self.clear_surface_once();
            }
            return;
        };
        let (Some(renderer), Some(surface), Some(config)) = (
            self.renderer.as_ref(),
            self.surface.as_ref(),
            self.surface_config.as_ref(),
        ) else {
            return;
        };
        match renderer.render_to_surface(&frame.frame, surface, config) {
            SurfaceDrawResult::Presented => self.surface_cleared = false,
            SurfaceDrawResult::Skipped => {}
            SurfaceDrawResult::Outdated | SurfaceDrawResult::Lost => self.reconfigure_surface(),
            SurfaceDrawResult::Failed(error) => {
                tracing::warn!(%error, "surface への映像描画に失敗");
            }
        }
    }
}

impl ApplicationHandler for PlayerWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(error) = self.initialize(event_loop) {
            tracing::warn!(%error, "映像ウィンドウの初期化に失敗");
            self.init_error = Some(error.to_string());
            event_loop.exit();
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
                    if self.current_frame.is_none() {
                        self.surface_cleared = false;
                        self.clear_surface_once();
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
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(8),
        ));
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }
}

/// winit ウィンドウを所有し、surface 提示だけをイベントループ側で行う。
/// device/queue は GpuYuvRenderer が保持する。
pub fn run_player_window(link: Arc<WindowPlaybackLink>, title: String) -> Result<(), YtbError> {
    let event_loop = EventLoop::new()
        .map_err(|error| YtbError::Render(format!("winit event loop を作成できません: {error}")))?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(8),
    ));
    let mut app = PlayerWindowApp::new(link, title);
    event_loop
        .run_app(&mut app)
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
    fn p2_sync_002_video_only_fallback_clock_pauses_and_resumes() {
        let link = WindowPlaybackLink::new();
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
}
