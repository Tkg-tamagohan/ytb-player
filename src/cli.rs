use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::hdr::ToneMapping;
use crate::model::HwDecodeMode;
use crate::window::parse_geometry;
use crate::ytdl::YtdlOptions;

/// CLI の実行モード。
#[derive(Debug)]
pub enum CliMode {
    Version,
    RenderFrame { input: PathBuf, output: PathBuf },
    AudioDeviceHelp,
    Player(PlayerOptions),
}

/// Phase 1 のプレイヤー起動オプション。
#[derive(Debug)]
pub struct PlayerOptions {
    pub ipc_server: PathBuf,
    pub keep_open: bool,
    pub volume: f64,
    pub speed: f64,
    pub audio_device: String,
    pub force_window: bool,
    pub title: String,
    pub screen_index: Option<usize>,
    pub ontop: bool,
    pub border: bool,
    pub geometry: Option<String>,
    pub tone_mapping: ToneMapping,
    pub hdr_compute_peak: bool,
    pub hwdec: HwDecodeMode,
    pub ytdl_options: YtdlOptions,
}

/// mpv 互換起動引数のうち Phase 1 が使う範囲を解釈する。
/// 未知引数は計画書の承認済み判断どおり警告して無視する。
pub fn parse_args(args: &[String]) -> Result<CliMode, String> {
    if args.len() == 1 {
        return Ok(CliMode::Version);
    }
    if args.len() == 4 && args[1] == "--render-frame" {
        return Ok(CliMode::RenderFrame {
            input: PathBuf::from(&args[2]),
            output: PathBuf::from(&args[3]),
        });
    }
    if args.iter().skip(1).any(|arg| arg == "--audio-device=help") {
        return Ok(CliMode::AudioDeviceHelp);
    }

    let mut ipc_server = None;
    let mut keep_open = false;
    let mut volume = 100.0;
    let mut speed = 1.0;
    let mut audio_device = "auto".to_string();
    let mut force_window = false;
    let mut title = "ytb-player".to_string();
    let mut screen_index = None;
    let mut ontop = false;
    let mut border = true;
    let mut geometry = None;
    let mut tone_mapping = ToneMapping::Clip;
    let mut hdr_compute_peak = false;
    let mut hwdec = HwDecodeMode::No;
    let mut ytdl_enabled = false;
    let mut ytdl_format = String::new();
    let mut ytdl_path = "yt-dlp".to_string();
    let mut ytdl_raw_options = Vec::new();
    let mut lavf_options = BTreeMap::new();
    for arg in args.iter().skip(1) {
        if let Some(value) = arg.strip_prefix("--input-ipc-server=") {
            ipc_server = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix("--keep-open=") {
            keep_open = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--volume=") {
            volume = parse_finite(value, "--volume")?;
        } else if let Some(value) = arg.strip_prefix("--speed=") {
            speed = parse_finite(value, "--speed")?;
        } else if let Some(value) = arg.strip_prefix("--audio-device=") {
            audio_device = value.to_string();
        } else if let Some(value) = arg.strip_prefix("--force-window=") {
            force_window = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--title=") {
            title = value.to_string();
        } else if let Some(value) = arg.strip_prefix("--screen=") {
            screen_index = value.parse::<usize>().ok();
        } else if let Some(value) = arg.strip_prefix("--ontop=") {
            ontop = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--border=") {
            border = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--geometry=") {
            if parse_geometry(value).is_err() {
                return Err(format!("invalid --geometry value: {value}"));
            }
            geometry = (!value.is_empty()).then(|| value.to_string());
        } else if let Some(value) = arg.strip_prefix("--ytdl=") {
            ytdl_enabled = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--ytdl-format=") {
            ytdl_format = value.to_string();
        } else if let Some(value) = arg.strip_prefix("--script-opts=") {
            for entry in split_mpv_csv(value) {
                if let Some(path) = entry.strip_prefix("ytdl_hook-ytdl_path=") {
                    if !path.is_empty() {
                        ytdl_path = path.to_string();
                    }
                }
            }
        } else if let Some(value) = arg.strip_prefix("--ytdl-raw-options=") {
            ytdl_raw_options.push(value.to_string());
        } else if let Some(value) = arg.strip_prefix("--tone-mapping=") {
            let Some(parsed) = ToneMapping::parse(value) else {
                return Err(format!("invalid --tone-mapping value: {value}"));
            };
            tone_mapping = parsed;
        } else if let Some(value) = arg.strip_prefix("--hdr-compute-peak=") {
            hdr_compute_peak = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--hwdec=") {
            let Some(parsed) = HwDecodeMode::parse(value) else {
                return Err(format!("invalid --hwdec value: {value}"));
            };
            hwdec = parsed;
        } else if let Some(value) = arg.strip_prefix("--stream-lavf-o-append=") {
            for entry in split_mpv_csv(value) {
                if let Some((name, option_value)) = entry.split_once('=') {
                    if !name.is_empty() {
                        lavf_options.insert(name.to_string(), option_value.to_string());
                    }
                }
            }
        } else if is_known_phase0_argument(arg) {
            // Phase 0 で受理済みの引数はこの Phase では状態だけ保持し、動作への反映は後続 Phase に委ねる。
        } else {
            eprintln!("warning: unknown mpv-compatible argument ignored: {arg}");
        }
    }
    let Some(ipc_server) = ipc_server else {
        return Err("missing --input-ipc-server=<path>".to_string());
    };
    Ok(CliMode::Player(PlayerOptions {
        ipc_server,
        keep_open,
        volume,
        speed,
        audio_device,
        force_window,
        title,
        screen_index,
        ontop,
        border,
        geometry,
        tone_mapping,
        hdr_compute_peak,
        hwdec,
        ytdl_options: YtdlOptions {
            enabled: ytdl_enabled,
            executable: ytdl_path,
            format_expression: ytdl_format,
            raw_options: ytdl_raw_options,
            lavf_options,
        },
    }))
}

fn split_mpv_csv(value: &str) -> Vec<String> {
    let mut output = Vec::new();
    let mut current = String::new();
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' {
            if matches!(characters.peek(), Some(',') | Some('\\')) {
                current.push(characters.next().expect("peeked escape"));
            } else {
                current.push(character);
            }
        } else if character == ',' {
            output.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    output.push(current);
    output
}

fn parse_finite(value: &str, name: &str) -> Result<f64, String> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| format!("{name} must be a finite number"))?;
    if parsed.is_finite() {
        Ok(parsed)
    } else {
        Err(format!("{name} must be a finite number"))
    }
}

fn parse_yes(value: &str) -> bool {
    matches!(value, "yes" | "true" | "1")
}

fn is_known_phase0_argument(arg: &str) -> bool {
    arg == "--idle=yes"
        || arg == "--ytdl=yes"
        || arg.starts_with("--ytdl-format=")
        || arg == "--hr-seek=yes"
        || arg == "--cache=yes"
        || arg.starts_with("--hwdec=")
        || arg == "--auto-window-resize=no"
        || arg == "--force-window=yes"
        || arg.starts_with("--title=")
        || arg.starts_with("--stream-lavf-o-append=")
        || arg.starts_with("--log-file=")
        || arg.starts_with("--script-opts=")
        || arg.starts_with("--ytdl-raw-options=")
        || arg.starts_with("--script=")
        || arg.starts_with("--screen=")
        || arg.starts_with("--ontop=")
        || arg.starts_with("--border=")
        || arg.starts_with("--geometry=")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_device_help_takes_priority() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--audio-device=help".to_string(),
            "--input-ipc-server=x".to_string(),
        ])
        .unwrap();
        assert!(matches!(mode, CliMode::AudioDeviceHelp));
    }

    #[test]
    fn player_requires_ipc_server() {
        let err = parse_args(&["ytb-player".to_string(), "--idle=yes".to_string()]).unwrap_err();
        assert!(err.contains("--input-ipc-server"));
    }

    #[test]
    fn p8_hw_000_startup_hwdec_arg_is_parsed() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=pipe".to_string(),
            "--hwdec=auto-copy".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode");
        };
        assert_eq!(options.hwdec, crate::model::HwDecodeMode::AutoCopy);
    }

    #[test]
    fn p7_hdr_001_startup_hdr_args_are_parsed() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--tone-mapping=hable".to_string(),
            "--hdr-compute-peak=yes".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode になること");
        };
        assert_eq!(options.tone_mapping, ToneMapping::Hable);
        assert!(options.hdr_compute_peak);
    }

    #[test]
    fn p6_geo_002_startup_window_args_are_parsed() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--screen=1".to_string(),
            "--ontop=yes".to_string(),
            "--border=no".to_string(),
            "--geometry=480x270-40-40".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode になること");
        };
        assert_eq!(options.screen_index, Some(1));
        assert!(options.ontop);
        assert!(!options.border);
        assert_eq!(options.geometry.as_deref(), Some("480x270-40-40"));
    }

    #[test]
    fn p3_ytdl_003_yt_browser_arguments_are_forwarded_to_resolver_state() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--ytdl=yes".to_string(),
            "--ytdl-format=bestvideo[height<=720]+bestaudio/best".to_string(),
            "--script-opts=ytdl_hook-ytdl_path=C:\\tools\\yt-dlp.exe".to_string(),
            "--ytdl-raw-options=extractor-args=youtube:po_token=TOKEN_VALUE".to_string(),
            "--stream-lavf-o-append=timeout=5000000".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode になること");
        };
        assert!(options.ytdl_options.enabled);
        assert_eq!(options.ytdl_options.executable, "C:\\tools\\yt-dlp.exe");
        assert_eq!(
            options.ytdl_options.format_expression,
            "bestvideo[height<=720]+bestaudio/best"
        );
        assert_eq!(
            options.ytdl_options.raw_options,
            vec!["extractor-args=youtube:po_token=TOKEN_VALUE".to_string()]
        );
        assert_eq!(
            options.ytdl_options.lavf_options.get("timeout"),
            Some(&"5000000".to_string())
        );
    }
}
