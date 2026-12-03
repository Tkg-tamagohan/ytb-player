use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "--render-frame" {
        let input = PathBuf::from(&args[2]);
        let output = PathBuf::from(&args[3]);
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
        return;
    }
    if args.len() == 1 {
        println!("ytb-player {}", ytb_player::engine_version());
        return;
    }
    eprintln!("usage: ytb-player [--render-frame <input.mp4> <output.png>]");
    std::process::exit(2);
}
