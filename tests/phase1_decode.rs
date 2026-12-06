use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use ytb_player::decode::StreamingAudioDecodeHandle;
use ytb_player::model::{AudioSpec, MediaInput};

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
        let spec = AudioSpec::null_default();
        let handle =
            StreamingAudioDecodeHandle::start(MediaInput::local(&input), spec, 0.0).unwrap();
        let buffer = handle.buffer();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !buffer.is_eof() {
            if let Some(error) = buffer.error() {
                panic!("streaming decode failed: {error}");
            }
            assert!(
                Instant::now() < deadline,
                "streaming decode が EOF へ達しません"
            );
            std::thread::yield_now();
        }
        let mut samples = Vec::new();
        loop {
            let before = samples.len();
            buffer.pop_frames(1024, |_, sample| samples.push(sample));
            if samples.len() == before {
                break;
            }
        }
        assert_eq!(handle.output_spec(), spec);
        assert!(
            handle.duration_seconds() > 0.15,
            "duration={}",
            handle.duration_seconds()
        );
        let frame_count = samples.len() / usize::from(spec.channels);
        assert!(frame_count > 7_000, "frames={frame_count}");
        let max = samples
            .iter()
            .fold(0.0_f32, |acc, sample| acc.max(sample.abs()));
        assert!(max > 0.05, "max={max}");
        handle.stop();
    }
}
