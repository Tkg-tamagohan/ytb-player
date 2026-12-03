use std::path::{Path, PathBuf};
use std::process::Command;

use ytb_player::decode::decode_audio_file;
use ytb_player::model::AudioSpec;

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

fn generate_sine(path: &Path) {
    let output = Command::new(ffmpeg_executable())
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.25",
            "-ar",
            "48000",
            "-ac",
            "2",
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

#[test]
fn p1_dec_001_single_file_audio_is_decoded_to_interleaved_pcm() {
    let temp = tempfile::tempdir().unwrap();
    let wav = temp.path().join("sine.wav");
    generate_sine(&wav);
    let m4a = temp.path().join("sine.m4a");
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y", "-i"])
        .arg(&wav)
        .args(["-c:a", "aac", "-b:a", "96k"])
        .arg(&m4a)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    for input in [wav, m4a] {
        let track = decode_audio_file(&input, AudioSpec::null_default()).unwrap();
        assert_eq!(track.spec, AudioSpec::null_default());
        assert!(track.duration > 0.15, "duration={}", track.duration);
        assert!(
            track.frame_count() > 7_000,
            "frames={}",
            track.frame_count()
        );
        let max = track
            .samples
            .iter()
            .fold(0.0_f32, |acc, sample| acc.max(sample.abs()));
        assert!(max > 0.05, "max={max}");
    }
}
