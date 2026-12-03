use std::path::PathBuf;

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
    }))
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
        || arg.starts_with("--tone-mapping=")
        || arg.starts_with("--hdr-compute-peak=")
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
}
