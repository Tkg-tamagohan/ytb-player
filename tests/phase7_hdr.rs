use std::path::{Path, PathBuf};
use std::process::Command;

use ytb_player::ffmpeg::{decode_first_yuv420_frame, probe_video_file, VideoPlaybackHandle};
use ytb_player::hdr::{
    measure_peak_nits, select_hdr_surface, HdrSurfaceOutput, HdrTransfer, ToneMapping,
    YuvColorSpace,
};
use ytb_player::render::{write_png, GpuYuvRenderer, RenderColorOptions};

fn ffmpeg_executable() -> PathBuf {
    let root = std::env::var("FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(".ffmpeg-cache")
                .join(if cfg!(windows) { "windows" } else { "linux" })
                .join("ffmpeg")
        });
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    root.join("bin").join(exe)
}

fn generate_hdr_input(path: &Path, transfer: &str) {
    let filter = format!(
        "format=yuv420p10le,setparams=color_primaries=bt2020:color_trc={transfer}:colorspace=bt2020nc"
    );
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "gradients=size=64x48:rate=10:duration=0.5:c0=black:c1=white:nb_colors=2:speed=0:x0=0:y0=0:x1=63:y1=0",
            "-vf",
            &filter,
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

fn generate_hdr_brightness_steps(path: &Path) {
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=0x202020:s=64x48:r=10:d=0.2",
            "-f",
            "lavfi",
            "-i",
            "color=c=white:s=64x48:r=10:d=0.2",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0,format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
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
fn p7_hdr_001_probe_interprets_bt2020_pq_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("pq.mkv");
    generate_hdr_input(&input, "smpte2084");
    let probe = probe_video_file(&input).unwrap();
    assert_eq!(probe.color_metadata.color_space, YuvColorSpace::Bt2020);
    assert!(probe.color_metadata.bt2020_primaries);
    assert_eq!(probe.color_metadata.transfer, HdrTransfer::Pq);

    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    shared.set_hdr_compute_peak(true);
    wait_until(
        || shared.queue_len() > 0 || shared.error().is_some(),
        "HDR 入力の最初のフレームを decode スレッドで得られること",
    );
    assert_eq!(shared.error(), None);
    assert_eq!(shared.color_metadata().transfer, HdrTransfer::Pq);
    let first_frame = shared
        .take_due_frame(0.0)
        .expect("最初の表示フレームを取得できること");
    assert!(first_frame
        .measured_peak_nits()
        .is_some_and(|peak| peak > 0.0));
    assert_eq!(
        shared.measured_peak_nits(),
        first_frame.measured_peak_nits()
    );
}

#[test]
fn p7_hdr_002_probe_interprets_bt2020_hlg_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("hlg.mkv");
    generate_hdr_input(&input, "arib-std-b67");
    let probe = probe_video_file(&input).unwrap();
    assert_eq!(probe.color_metadata.color_space, YuvColorSpace::Bt2020);
    assert!(probe.color_metadata.bt2020_primaries);
    assert_eq!(probe.color_metadata.transfer, HdrTransfer::Hlg);
}

#[test]
fn p7_hdr_003_tone_mapped_pngs_are_reproducible_and_distinct() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("pq.mkv");
    generate_hdr_input(&input, "smpte2084");
    let probe = probe_video_file(&input).unwrap();
    let frame = decode_first_yuv420_frame(&input).unwrap();
    let measured_peak = measure_peak_nits(&frame, &probe.color_metadata);
    assert!(measured_peak.is_some_and(|peak| peak > 0.0));
    let renderer = GpuYuvRenderer::new_headless().unwrap();
    let tone_mappings = ToneMapping::ALL;
    let mut pngs = Vec::new();
    let mut pixels = Vec::new();
    for tone_mapping in tone_mappings {
        let options = RenderColorOptions {
            metadata: probe.color_metadata,
            tone_mapping,
            hdr_compute_peak: true,
            measured_peak_nits: measured_peak,
            surface_output: None,
            sdr_output_is_srgb: false,
        };
        let first = renderer
            .render_offscreen_with_options(&frame, &options)
            .unwrap();
        let second = renderer
            .render_offscreen_with_options(&frame, &options)
            .unwrap();
        assert_eq!(first.pixels, second.pixels, "{tone_mapping:?} の再現性");
        let first_path = temp.path().join(format!("{tone_mapping:?}-1.png"));
        let second_path = temp.path().join(format!("{tone_mapping:?}-2.png"));
        write_png(&first, &first_path).unwrap();
        write_png(&second, &second_path).unwrap();
        let first_png = std::fs::read(&first_path).unwrap();
        let second_png = std::fs::read(&second_path).unwrap();
        assert_eq!(first_png, second_png, "{tone_mapping:?} の PNG 再現性");
        pngs.push(first_png);
        pixels.push(first.pixels);
    }
    for left in 0..tone_mappings.len() {
        for right in left + 1..tone_mappings.len() {
            assert_ne!(
                pngs[left], pngs[right],
                "{:?} と {:?} の PNG は異なること",
                tone_mappings[left], tone_mappings[right]
            );
            assert_ne!(
                pixels[left], pixels[right],
                "{:?} と {:?} の画素は異なること",
                tone_mappings[left], tone_mappings[right]
            );
        }
    }
}

fn surface_capabilities(
    entries: &[(wgpu::TextureFormat, wgpu::SurfaceColorSpaces)],
) -> wgpu::SurfaceCapabilities {
    wgpu::SurfaceCapabilities {
        formats: entries.iter().map(|entry| entry.0).collect(),
        format_capabilities: entries
            .iter()
            .map(|entry| wgpu::SurfaceFormatCapabilities {
                format: entry.0,
                color_spaces: entry.1,
            })
            .collect(),
        present_modes: vec![wgpu::PresentMode::Fifo],
        alpha_modes: vec![wgpu::CompositeAlphaMode::Opaque],
        usages: wgpu::TextureUsages::RENDER_ATTACHMENT,
    }
}

#[test]
fn p7_hdr_004_hdr_surface_selection_falls_back_to_sdr_conversion() {
    let sdr_only = surface_capabilities(&[(
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::SurfaceColorSpaces::SRGB,
    )]);
    assert_eq!(select_hdr_surface(&sdr_only, HdrTransfer::Pq), None);

    let pq_capable = surface_capabilities(&[
        (
            wgpu::TextureFormat::Rgb10a2Unorm,
            wgpu::SurfaceColorSpaces::SRGB | wgpu::SurfaceColorSpaces::BT2100_PQ,
        ),
        (
            wgpu::TextureFormat::Rgba16Float,
            wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR,
        ),
    ]);
    let selection = select_hdr_surface(&pq_capable, HdrTransfer::Pq).unwrap();
    assert_eq!(selection.output, HdrSurfaceOutput::Pq);
    assert_eq!(selection.format, wgpu::TextureFormat::Rgb10a2Unorm);
    assert_eq!(selection.color_space, wgpu::SurfaceColorSpace::Bt2100Pq);

    let hlg_capable = surface_capabilities(&[
        (
            wgpu::TextureFormat::Rgb10a2Unorm,
            wgpu::SurfaceColorSpaces::SRGB | wgpu::SurfaceColorSpaces::BT2100_HLG,
        ),
        (
            wgpu::TextureFormat::Rgba16Float,
            wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR,
        ),
    ]);
    let selection = select_hdr_surface(&hlg_capable, HdrTransfer::Hlg).unwrap();
    assert_eq!(selection.output, HdrSurfaceOutput::Hlg);
    assert_eq!(selection.format, wgpu::TextureFormat::Rgb10a2Unorm);
    assert_eq!(selection.color_space, wgpu::SurfaceColorSpace::Bt2100Hlg);

    let linear_only = surface_capabilities(&[(
        wgpu::TextureFormat::Rgba16Float,
        wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR,
    )]);
    let selection = select_hdr_surface(&linear_only, HdrTransfer::Pq).unwrap();
    assert_eq!(selection.output, HdrSurfaceOutput::ExtendedSrgbLinear);
    assert_eq!(selection.format, wgpu::TextureFormat::Rgba16Float);
}

#[test]
fn p7_hdr_009_measured_peak_is_attached_to_each_decoded_frame() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("pq-steps.mkv");
    generate_hdr_brightness_steps(&input);
    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    shared.set_hdr_compute_peak(true);
    wait_until(
        || shared.is_eof() || shared.error().is_some(),
        "明暗が変化する HDR 入力を EOF まで decode できること",
    );
    assert_eq!(shared.error(), None);

    let dark = shared
        .frame_for_screenshot(0.0)
        .expect("暗い先頭フレームを取得できること");
    let bright = shared
        .frame_for_screenshot(0.2)
        .expect("明るい後続フレームを取得できること");
    let dark_peak = dark.measured_peak_nits().expect("暗いフレームの実測ピーク");
    let bright_peak = bright
        .measured_peak_nits()
        .expect("明るいフレームの実測ピーク");
    assert!(
        bright_peak > dark_peak * 10.0,
        "フレームごとのピークが区別できること: dark={dark_peak}, bright={bright_peak}"
    );
}

fn neutral_pq_frame(y_value: u8) -> ytb_player::model::Yuv420Frame {
    ytb_player::model::Yuv420Frame::new_planar(
        2,
        2,
        8,
        1,
        1,
        false,
        vec![y_value; 4],
        vec![128],
        vec![128],
    )
}

#[test]
fn p9c_hdr_001_all_tone_mapping_modes_preserve_hdr_brightness_order() {
    let renderer = GpuYuvRenderer::new_headless().unwrap();
    let metadata = ytb_player::hdr::VideoColorMetadata {
        color_space: YuvColorSpace::Bt2020,
        transfer: HdrTransfer::Pq,
        ..ytb_player::hdr::VideoColorMetadata::default()
    };
    for tone_mapping in ToneMapping::ALL {
        let options = RenderColorOptions {
            metadata,
            tone_mapping,
            hdr_compute_peak: true,
            measured_peak_nits: Some(10_000.0),
            surface_output: None,
            sdr_output_is_srgb: false,
        };
        let dark = renderer
            .render_offscreen_with_options(&neutral_pq_frame(49), &options)
            .unwrap();
        let bright = renderer
            .render_offscreen_with_options(&neutral_pq_frame(235), &options)
            .unwrap();
        let dark_luma = dark.pixel(1, 1)[..3]
            .iter()
            .map(|value| u32::from(*value))
            .sum::<u32>();
        let bright_luma = bright.pixel(1, 1)[..3]
            .iter()
            .map(|value| u32::from(*value))
            .sum::<u32>();
        assert!(
            bright_luma > dark_luma,
            "{tone_mapping:?} で HDR 輝度の大小関係が保存されること: dark={dark_luma}, bright={bright_luma}"
        );
    }
}

#[test]
fn p9c_sar_002_decoder_probe_and_frame_propagate_sample_aspect_ratio() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("sar.mkv");
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x48:rate=10:duration=0.2",
            "-vf",
            "setsar=2/1,format=yuv420p",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
        ])
        .arg(&input)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let probe = probe_video_file(&input).unwrap();
    assert_eq!((probe.params.sar_num, probe.params.sar_den), (2, 1));
    assert!((probe.params.display_aspect_ratio() - (8.0 / 3.0)).abs() < 0.0001);
    let frame = decode_first_yuv420_frame(&input).unwrap();
    assert_eq!((frame.sar_num, frame.sar_den), (2, 1));
    assert!((frame.display_aspect_ratio() - (8.0 / 3.0)).abs() < 0.0001);
}

#[test]
fn p9c_sar_003_swscale_converted_frame_preserves_sample_aspect_ratio() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("sar422.mkv");
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x48:rate=10:duration=0.2",
            "-vf",
            "setsar=2/1,format=yuv422p",
            "-c:v",
            "ffv1",
        ])
        .arg(&input)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let probe = probe_video_file(&input).unwrap();
    assert_eq!((probe.params.sar_num, probe.params.sar_den), (2, 1));
    let frame = decode_first_yuv420_frame(&input).unwrap();
    assert_eq!((frame.sar_num, frame.sar_den), (2, 1));
    assert!((frame.display_aspect_ratio() - (8.0 / 3.0)).abs() < 0.0001);
}
