use std::path::{Path, PathBuf};
use std::process::Command;

use ytb_player::ffmpeg::decode_first_yuv420_frame;
use ytb_player::model::Yuv420Frame;
use ytb_player::render::render_yuv420_offscreen;

fn ffmpeg_executable() -> PathBuf {
    let root = std::env::var("FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(".ffmpeg-cache")
                .join(host_key())
                .join("ffmpeg")
        });
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    root.join("bin").join(exe)
}

fn host_key() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

fn generate_color_pattern(path: &Path) {
    let output = Command::new(ffmpeg_executable())
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "smptebars=size=64x64:rate=1",
            "-frames:v",
            "1",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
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

fn reference_bt601_limited(y: u8, u: u8, v: u8) -> [u8; 3] {
    let y = f32::from(y) / 255.0;
    let u = f32::from(u) / 255.0;
    let v = f32::from(v) / 255.0;
    let yy = 1.164383 * (y - 0.0625);
    let uu = u - 0.5;
    let vv = v - 0.5;
    let convert = |x: f32| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
    [
        convert(yy + 1.596027 * vv),
        convert(yy - 0.391762 * uu - 0.812968 * vv),
        convert(yy + 2.017232 * uu),
    ]
}

fn sample_source(frame: &Yuv420Frame, x: u32, y: u32) -> [u8; 3] {
    let yv = frame.y[(y * frame.width + x) as usize];
    let cx = x / 2;
    let cy = y / 2;
    let chroma_index = (cy * frame.chroma_width() + cx) as usize;
    reference_bt601_limited(yv, frame.u[chroma_index], frame.v[chroma_index])
}

fn assert_near(actual: [u8; 4], expected: [u8; 3], x: u32, y: u32) {
    for channel in 0..3 {
        let diff = actual[channel].abs_diff(expected[channel]);
        assert!(
            diff <= 6,
            "pixel ({x},{y}) channel {channel}: actual={actual:?}, expected={expected:?}"
        );
    }
}

#[test]
fn p0_ren_001_generated_color_pattern_decodes_and_matches_wgpu_conversion() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("color-pattern.mp4");
    generate_color_pattern(&input);
    let yuv = decode_first_yuv420_frame(&input).unwrap();
    assert_eq!((yuv.width, yuv.height), (64, 64));
    let rgba = render_yuv420_offscreen(&yuv).unwrap();
    for (x, y) in [(8, 12), (24, 12), (40, 12), (56, 12)] {
        assert_near(rgba.pixel(x, y), sample_source(&yuv, x, y), x, y);
    }
}
