use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use tracing_subscriber::fmt::MakeWriter;
use ytb_player::cli::{parse_args, CliMode, PlayerOptions};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = match parse_args(&args) {
        Ok(mode) => mode,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("usage: ytb-player [--render-frame <input.mp4> <output.png>] [--input-ipc-server=<path>]");
            std::process::exit(2);
        }
    };
    match mode {
        CliMode::Version => {
            println!("ytb-player {}", ytb_player::engine_version());
        }
        CliMode::RenderFrame { input, output } => {
            let result = ytb_player::ffmpeg::decode_first_yuv420_frame(&input)
                .and_then(|frame| ytb_player::render::render_yuv420_offscreen(&frame))
                .and_then(|frame| ytb_player::render::write_png(&frame, &output));
            match result {
                Ok(()) => println!("wrote {}", output.display()),
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            }
        }
        CliMode::AudioDeviceHelp => {
            print!("{}", ytb_player::audio::audio_device_help());
        }
        CliMode::Player(options) => {
            if let Err(error) = initialize_logging(&options) {
                eprintln!("{error}");
                std::process::exit(1);
            }
            let exit_code = if options.force_window {
                run_windowed_player(*options)
            } else {
                run_ipc_only_player(*options)
            };
            std::process::exit(exit_code);
        }
    }
}

fn run_ipc_only_player(options: PlayerOptions) -> i32 {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime を構築できること");
    runtime.block_on(async move {
        let sink = ytb_player::audio::select_audio_sink();
        let session = ytb_player::session::PlayerSession::new_with_ytdl(
            sink,
            options.keep_open,
            options.volume,
            options.speed,
            options.audio_device.clone(),
            options.ytdl_options.clone(),
        );
        session.configure_hdr_options(options.tone_mapping, options.hdr_compute_peak);
        session.configure_hwdec(options.hwdec);
        session.configure_cache_options(
            options.demuxer_max_bytes,
            options.demuxer_max_back_bytes,
            options.wheel_volume_delta,
        );
        session
            .window_link()
            .configure_window_control(ytb_player::window::WindowControlState {
                fullscreen: false,
                maximized: false,
                ontop: options.ontop,
                border: options.border,
                geometry: options.geometry.clone(),
            });
        session.start_position_notifier();
        match ytb_player::ipc::run_ipc_server(&options.ipc_server, session).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        }
    })
}

fn run_windowed_player(options: PlayerOptions) -> i32 {
    let sink = ytb_player::audio::select_audio_sink();
    let session = ytb_player::session::PlayerSession::new_with_ytdl(
        sink,
        options.keep_open,
        options.volume,
        options.speed,
        options.audio_device.clone(),
        options.ytdl_options.clone(),
    );
    session.configure_hdr_options(options.tone_mapping, options.hdr_compute_peak);
    session.configure_hwdec(options.hwdec);
    session.configure_cache_options(
        options.demuxer_max_bytes,
        options.demuxer_max_back_bytes,
        options.wheel_volume_delta,
    );
    session
        .window_link()
        .configure_window_control(ytb_player::window::WindowControlState {
            fullscreen: false,
            maximized: false,
            ontop: options.ontop,
            border: options.border,
            geometry: options.geometry.clone(),
        });
    let window_link = session.window_link();
    window_link.set_window_mode(true);
    let endpoint = options.ipc_server.clone();
    let server_session = std::sync::Arc::clone(&session);
    let server_thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime を構築できること");
        runtime.block_on(async move {
            server_session.start_position_notifier();
            match ytb_player::ipc::run_ipc_server(&endpoint, server_session).await {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        })
    });
    let window_result =
        ytb_player::window::run_player_window(window_link, options.title, options.screen_index);
    session.request_shutdown();
    let server_exit = server_thread.join().unwrap_or(1);
    if let Err(error) = window_result {
        eprintln!("{error}");
        return 1;
    }
    server_exit
}

fn initialize_logging(options: &PlayerOptions) -> io::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    if let Some(path) = &options.log_file {
        let file = open_log_file(path)?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(SharedLogWriter::new(file))
            .with_ansi(false)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
    Ok(())
}

fn open_log_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

struct SharedLogWriter {
    file: Arc<Mutex<File>>,
}

impl SharedLogWriter {
    fn new(file: File) -> Self {
        Self {
            file: Arc::new(Mutex::new(file)),
        }
    }
}

impl<'a> MakeWriter<'a> for SharedLogWriter {
    type Writer = SharedLogWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriterGuard {
            file: Arc::clone(&self.file),
        }
    }
}

struct SharedLogWriterGuard {
    file: Arc<Mutex<File>>,
}

impl Write for SharedLogWriterGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file
            .lock()
            .map_err(|_| io::Error::other("log file lock poisoned"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file
            .lock()
            .map_err(|_| io::Error::other("log file lock poisoned"))?
            .flush()
    }
}
