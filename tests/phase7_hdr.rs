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
    wait_until(
        || shared.measured_peak_nits().is_some() || shared.error().is_some(),
        "HDR 入力の実測ピーク輝度を decode スレッドで得られること",
    );
    assert_eq!(shared.error(), None);
    assert_eq!(shared.color_metadata().transfer, HdrTransfer::Pq);
    assert!(shared.measured_peak_nits().unwrap() > 0.0);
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
    let tone_mappings = [ToneMapping::Clip, ToneMapping::Hable, ToneMapping::Bt2390];
    let mut pngs = Vec::new();
    let mut pixels = Vec::new();
    for tone_mapping in tone_mappings {
        let options = RenderColorOptions {
            metadata: probe.color_metadata,
            tone_mapping,
            hdr_compute_peak: true,
            measured_peak_nits: measured_peak,
            surface_output: None,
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
    assert_ne!(pngs[0], pngs[1], "clip と hable の PNG は異なること");
    assert_ne!(pngs[0], pngs[2], "clip と bt.2390 の PNG は異なること");
    assert_ne!(pngs[1], pngs[2], "hable と bt.2390 の PNG は異なること");
    assert_ne!(pixels[0], pixels[1]);
    assert_ne!(pixels[0], pixels[2]);
    assert_ne!(pixels[1], pixels[2]);
}

fn surface_capabilities(color_spaces: wgpu::SurfaceColorSpaces) -> wgpu::SurfaceCapabilities {
    wgpu::SurfaceCapabilities {
        formats: vec![wgpu::TextureFormat::Rgba8Unorm],
        format_capabilities: vec![wgpu::SurfaceFormatCapabilities {
            format: wgpu::TextureFormat::Rgba16Float,
            color_spaces,
        }],
        present_modes: vec![wgpu::PresentMode::Fifo],
        alpha_modes: vec![wgpu::CompositeAlphaMode::Opaque],
        usages: wgpu::TextureUsages::RENDER_ATTACHMENT,
    }
}

#[test]
fn p7_hdr_004_hdr_surface_selection_falls_back_to_sdr_conversion() {
    let sdr_only = surface_capabilities(wgpu::SurfaceColorSpaces::SRGB);
    assert_eq!(select_hdr_surface(&sdr_only, HdrTransfer::Pq), None);

    let pq_capable =
        surface_capabilities(wgpu::SurfaceColorSpaces::SRGB | wgpu::SurfaceColorSpaces::BT2100_PQ);
    let selection = select_hdr_surface(&pq_capable, HdrTransfer::Pq).unwrap();
    assert_eq!(selection.output, HdrSurfaceOutput::Pq);
    assert_eq!(selection.color_space, wgpu::SurfaceColorSpace::Bt2100Pq);

    let hlg_capable =
        surface_capabilities(wgpu::SurfaceColorSpaces::SRGB | wgpu::SurfaceColorSpaces::BT2100_HLG);
    let selection = select_hdr_surface(&hlg_capable, HdrTransfer::Hlg).unwrap();
    assert_eq!(selection.output, HdrSurfaceOutput::Hlg);
    assert_eq!(selection.color_space, wgpu::SurfaceColorSpace::Bt2100Hlg);
}
