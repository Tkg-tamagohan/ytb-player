use std::path::{Path, PathBuf};
use std::process::Command;

use ytb_player::ffmpeg::{decode_first_yuv420_frame, VideoPlaybackHandle};
use ytb_player::model::{HwDecodeMode, MediaInput};

fn ffmpeg_executable() -> PathBuf {
    let root = std::env::var("FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(".ffmpeg-cache")
                .join(if cfg!(windows) { "windows" } else { "linux" })
                .join("ffmpeg")
        });
    root.join("bin").join(if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    })
}

fn generate_10bit_input(path: &Path) {
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "gradients=size=64x48:rate=10:duration=0.3:c0=black:c1=white:nb_colors=2:speed=0:x0=0:y0=0:x1=63:y1=0",
            "-vf",
            "format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn wait_until(mut condition: impl FnMut() -> bool, message: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!("{message}");
}

#[test]
fn p8_hw_001_copy_path_preserves_10bit_plane_depth() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("pq10.mkv");
    generate_10bit_input(&input);
    let frame = decode_first_yuv420_frame(&input).unwrap();
    assert_eq!(frame.bit_depth, 10);
    assert_eq!(frame.y.len(), 64 * 48 * 2);
    assert_eq!(frame.u.len(), 32 * 24 * 2);
    assert!(frame.max_normalized_sample(&frame.y).unwrap() > 0.0);
    frame.validate().unwrap();
}

#[test]
fn p8_hw_002_hw_init_failure_falls_back_to_software_decode() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("pq10.mkv");
    generate_10bit_input(&input);
    let playback =
        VideoPlaybackHandle::start_input(MediaInput::local(&input), 0.0, HwDecodeMode::AutoCopy)
            .unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.queue_len() > 0 || shared.error().is_some(),
        "hwdec-copy 指定時も最初のフレームを取得できること",
    );
    assert_eq!(shared.error(), None);
    let first_frame = shared
        .take_due_frame(0.0)
        .expect("最初の表示フレームを取得できること");
    assert_eq!(first_frame.frame.bit_depth, 10);
}
