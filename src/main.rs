use ytb_player::cli::{parse_args, CliMode};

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
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
                )
                .init();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime を構築できること");
            let exit_code = runtime.block_on(async move {
                let sink = ytb_player::audio::select_audio_sink();
                let session = ytb_player::session::PlayerSession::new(
                    sink,
                    options.keep_open,
                    options.volume,
                    options.speed,
                    options.audio_device,
                );
                session.start_position_notifier();
                match ytb_player::ipc::run_ipc_server(&options.ipc_server, session).await {
                    Ok(()) => 0,
                    Err(error) => {
                        eprintln!("{error}");
                        1
                    }
                }
            });
            std::process::exit(exit_code);
        }
    }
}
