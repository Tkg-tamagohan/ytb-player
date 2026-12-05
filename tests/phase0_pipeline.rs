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

fn reference_bt601_limited(y: f32, u: f32, v: f32) -> [u8; 3] {
    let yy = (y * 255.0 - 16.0) / 219.0;
    let uu = (u * 255.0 - 128.0) / 224.0;
    let vv = (v * 255.0 - 128.0) / 224.0;
    let convert = |x: f32| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
    [
        convert(yy + 1.402 * vv),
        convert(yy - 0.344136 * uu - 0.714136 * vv),
        convert(yy + 1.772 * uu),
    ]
}

fn linear_plane_sample(plane: &[u8], plane_width: u32, plane_height: u32, u: f32, v: f32) -> f32 {
    let x = (u * plane_width as f32 - 0.5).clamp(0.0, plane_width.saturating_sub(1) as f32);
    let y = (v * plane_height as f32 - 0.5).clamp(0.0, plane_height.saturating_sub(1) as f32);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(plane_width.saturating_sub(1));
    let y1 = (y0 + 1).min(plane_height.saturating_sub(1));
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let sample = |x, y| f32::from(plane[(y * plane_width + x) as usize]) / 255.0;
    let top = sample(x0, y0) * (1.0 - fx) + sample(x1, y0) * fx;
    let bottom = sample(x0, y1) * (1.0 - fx) + sample(x1, y1) * fx;
    top * (1.0 - fy) + bottom * fy
}

fn sample_source(frame: &Yuv420Frame, x: u32, y: u32) -> [u8; 3] {
    let u = (x as f32 + 0.5) / frame.width as f32;
    let v = (y as f32 + 0.5) / frame.height as f32;
    let yv = linear_plane_sample(&frame.y, frame.width, frame.height, u, v);
    let uv = linear_plane_sample(&frame.u, frame.chroma_width(), frame.chroma_height(), u, v);
    let vv = linear_plane_sample(&frame.v, frame.chroma_width(), frame.chroma_height(), u, v);
    reference_bt601_limited(yv, uv, vv)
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
    for (x, y) in [
        (4, 12),
        (14, 12),
        (23, 12),
        (32, 12),
        (41, 12),
        (50, 12),
        (59, 12),
    ] {
        assert_near(rgba.pixel(x, y), sample_source(&yuv, x, y), x, y);
    }
}
