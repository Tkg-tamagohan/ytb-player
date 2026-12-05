use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use serde_json::Value;

use crate::error::YtbError;
use crate::model::{StreamManifest, StreamSource, SubtitleStream};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// yt-dlp 呼び出し設定。`raw_options` は mpv `--ytdl-raw-options` の値を保持する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtdlOptions {
    pub enabled: bool,
    pub executable: String,
    pub format_expression: String,
    pub raw_options: Vec<String>,
    pub lavf_options: BTreeMap<String, String>,
}

impl Default for YtdlOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            executable: "yt-dlp".to_string(),
            format_expression: String::new(),
            raw_options: Vec::new(),
            lavf_options: BTreeMap::new(),
        }
    }
}

/// yt-dlp stderr から抽出した診断ログ行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtdlDiagnostic {
    pub level: String,
    pub text: String,
}

/// yt-dlp 解決器の境界。テストではプロセスを使わない偽解決器を注入する。
pub trait StreamResolver: Send + Sync {
    fn resolve(&self, url: &str, format_expression: &str) -> Result<StreamManifest, YtbError>;

    fn take_diagnostics(&self) -> Vec<YtdlDiagnostic> {
        Vec::new()
    }
}

/// 実際の yt-dlp プロセスを呼ぶ解決器。
pub struct YtdlResolver {
    options: YtdlOptions,
    cancel: Option<Arc<AtomicBool>>,
    diagnostics: Mutex<Vec<YtdlDiagnostic>>,
}

impl YtdlResolver {
    pub fn new(options: YtdlOptions) -> Self {
        Self {
            options,
            cancel: None,
            diagnostics: Mutex::new(Vec::new()),
        }
    }

    pub fn with_cancel(options: YtdlOptions, cancel: Arc<AtomicBool>) -> Self {
        Self {
            options,
            cancel: Some(cancel),
            diagnostics: Mutex::new(Vec::new()),
        }
    }

    pub fn resolution_args(&self, url: &str, format_expression: &str) -> Vec<String> {
        let mut args = vec![
            "--dump-single-json".to_string(),
            "--no-playlist".to_string(),
            "--no-warnings".to_string(),
        ];
        if !format_expression.trim().is_empty() {
            args.push("-f".to_string());
            args.push(format_expression.trim().to_string());
        }
        for raw in &self.options.raw_options {
            args.extend(expand_ytdl_raw_options(raw));
        }
        args.push("--".to_string());
        args.push(url.to_string());
        args
    }
}

impl StreamResolver for YtdlResolver {
    fn take_diagnostics(&self) -> Vec<YtdlDiagnostic> {
        std::mem::take(
            &mut self
                .diagnostics
                .lock()
                .expect("yt-dlp diagnostics poisoned"),
        )
    }

    fn resolve(&self, url: &str, format_expression: &str) -> Result<StreamManifest, YtbError> {
        let args = self.resolution_args(url, format_expression);
        let mut command = Command::new(&self.options.executable);
        command
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(|error| {
            YtbError::StreamResolution(format!(
                "yt-dlp を起動できません（{}）: {error}",
                self.options.executable
            ))
        })?;
        let mut stdout = child.stdout.take().expect("stdout pipe を確保済み");
        let mut stderr = child.stderr.take().expect("stderr pipe を確保済み");
        let stdout_reader = std::thread::spawn(move || {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).map(|_| output)
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut output = Vec::new();
            stderr.read_to_end(&mut output).map(|_| output)
        });
        let status = loop {
            if self
                .cancel
                .as_ref()
                .is_some_and(|cancel| cancel.load(Ordering::Acquire))
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err(YtbError::StreamResolution(
                    "yt-dlp 解決がキャンセルされました".to_string(),
                ));
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(YtbError::StreamResolution(format!(
                        "yt-dlp の終了状態を取得できません: {error}"
                    )));
                }
            }
        };
        let stdout = stdout_reader
            .join()
            .map_err(|_| {
                YtbError::StreamResolution("yt-dlp stdout 読み取りに失敗しました".to_string())
            })?
            .map_err(|error| {
                YtbError::StreamResolution(format!("yt-dlp stdout を読めません: {error}"))
            })?;
        let stderr = stderr_reader
            .join()
            .map_err(|_| {
                YtbError::StreamResolution("yt-dlp stderr 読み取りに失敗しました".to_string())
            })?
            .map_err(|error| {
                YtbError::StreamResolution(format!("yt-dlp stderr を読めません: {error}"))
            })?;
        let output = std::process::Output {
            status,
            stdout,
            stderr,
        };
        *self
            .diagnostics
            .lock()
            .expect("yt-dlp diagnostics poisoned") = extract_ytdl_diagnostics(&output.stderr);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail =
                if stderr.contains("403") || stderr.to_ascii_lowercase().contains("forbidden") {
                    "HTTP 403"
                } else {
                    "yt-dlp 側エラー"
                };
            return Err(YtbError::StreamResolution(format!(
                "ストリーム解決に失敗しました（{detail}、exit status: {}）",
                output.status
            )));
        }
        let manifest = parse_stream_manifest(&output.stdout, url, format_expression, args)?;
        validate_resolved_manifest_urls(&manifest)?;
        Ok(manifest)
    }
}

fn extract_ytdl_diagnostics(stderr: &[u8]) -> Vec<YtdlDiagnostic> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter_map(|line| {
            let level = if line.contains("ERROR:") {
                "error"
            } else if line.contains("WARNING:") {
                "warn"
            } else {
                return None;
            };
            let mut text = redact_ytdl_sensitive_text(line);
            text.push('\n');
            Some(YtdlDiagnostic {
                level: level.to_string(),
                text,
            })
        })
        .collect()
}

fn redact_ytdl_sensitive_text(text: &str) -> String {
    const SENSITIVE_KEY_PARTS: &[&str] = &[
        "token",
        "cookie",
        "authorization",
        "auth",
        "secret",
        "password",
        "signature",
        "session",
    ];
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let starts_key =
            bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_' || bytes[index] == b'-';
        let bounded = index == 0
            || !(bytes[index - 1].is_ascii_alphanumeric()
                || bytes[index - 1] == b'_'
                || bytes[index - 1] == b'-');
        if starts_key && bounded {
            let mut key_end = index;
            while key_end < text.len()
                && (bytes[key_end].is_ascii_alphanumeric()
                    || bytes[key_end] == b'_'
                    || bytes[key_end] == b'-')
            {
                key_end += 1;
            }
            if key_end < text.len() && matches!(bytes[key_end], b'=' | b':') {
                let key = text[index..key_end].to_ascii_lowercase();
                let separator = bytes[key_end];
                let sensitive = SENSITIVE_KEY_PARTS.iter().any(|part| key.contains(part));
                output.push_str(&text[index..=key_end]);
                index = key_end + 1;
                if sensitive {
                    if separator == b':' {
                        while index < text.len() && matches!(bytes[index], b' ' | b'\t') {
                            index += 1;
                        }
                    }
                    while index < text.len()
                        && (separator == b':'
                            || !matches!(
                                bytes[index],
                                b' ' | b'\t' | b'\r' | b'\n' | b'&' | b',' | b';' | b'\'' | b'"'
                            ))
                    {
                        index += 1;
                    }
                    output.push_str("<redacted>");
                }
                continue;
            }
        }
        let character = text[index..].chars().next().expect("index は文字境界");
        output.push(character);
        index += character.len_utf8();
    }
    output
}

/// mpv の `--ytdl-raw-options=key=value,...` を yt-dlp 引数へ展開する。
/// PO Token は `extractor-args=youtube:po_token=<値>` として `--extractor-args <値>` へ写像する。
pub fn expand_ytdl_raw_options(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    for item in split_mpv_list(input) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (key, value) = match item.split_once('=') {
            Some((key, value)) => (key.trim(), unquote_mpv_value(value)),
            None => (item, String::new()),
        };
        if key.is_empty() {
            continue;
        }
        let flag = format!("--{}", key.replace('_', "-"));
        if value.is_empty() {
            args.push(flag);
        } else {
            args.push(flag);
            args.push(value);
        }
    }
    args
}

fn split_mpv_list(input: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut characters = input.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' {
            if matches!(characters.peek(), Some(',') | Some('\\')) {
                current.push(characters.next().expect("peeked escape"));
            } else {
                current.push(character);
            }
            continue;
        }
        if let Some(active) = quote {
            if character == active {
                quote = None;
            } else {
                current.push(character);
            }
            continue;
        }
        if character == '"' || character == '\'' {
            quote = Some(character);
        } else if character == ',' {
            items.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    items.push(current);
    items
}

fn unquote_mpv_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let mut chars = trimmed.chars();
        let first = chars.next().unwrap_or_default();
        let last = trimmed.chars().last().unwrap_or_default();
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
    }
    trimmed.to_string()
}

fn validate_resolved_manifest_urls(manifest: &StreamManifest) -> Result<(), YtbError> {
    for source in [&manifest.video, &manifest.audio].into_iter().flatten() {
        if !(source.url.starts_with("https://") || source.url.starts_with("http://")) {
            return Err(YtbError::StreamResolution(
                "yt-dlp が http/https 以外のストリーム URL を返しました".to_string(),
            ));
        }
    }
    for subtitle in &manifest.subtitles {
        if !(subtitle.url.starts_with("https://") || subtitle.url.starts_with("http://")) {
            return Err(YtbError::StreamResolution(
                "yt-dlp が http/https 以外の字幕 URL を返しました".to_string(),
            ));
        }
    }
    Ok(())
}

/// yt-dlp `--dump-single-json` の JSON を内部マニフェストへ正規化する。
pub fn parse_stream_manifest(
    json_bytes: &[u8],
    original_url: &str,
    format_expression: &str,
    resolution_args: Vec<String>,
) -> Result<StreamManifest, YtbError> {
    let root: Value = serde_json::from_slice(json_bytes).map_err(|error| {
        YtbError::StreamResolution(format!("yt-dlp JSON を解釈できません: {error}"))
    })?;
    let mut video = None;
    let mut audio = None;
    let root_headers = headers_of(&root);
    if let Some(formats) = root.get("requested_formats").and_then(Value::as_array) {
        for format in formats {
            if video.is_none() && codec_present(format, "vcodec") {
                video = Some(stream_source(format, &root_headers)?);
            }
            if audio.is_none() && codec_present(format, "acodec") {
                audio = Some(stream_source(format, &root_headers)?);
            }
        }
    }
    if video.is_none() && audio.is_none() && root.get("url").and_then(Value::as_str).is_some() {
        let source = stream_source(&root, &BTreeMap::new())?;
        if codec_present(&root, "vcodec") {
            video = Some(source.clone());
        }
        if codec_present(&root, "acodec") {
            audio = Some(source);
        }
    }
    let selected_format_id = root
        .get("format_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            let ids = [
                video.as_ref().map(|source| source.format_id.as_str()),
                audio.as_ref().map(|source| source.format_id.as_str()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            (!ids.is_empty()).then(|| ids.join("+"))
        })
        .unwrap_or_default();
    let expires_at_unix = [video.as_ref(), audio.as_ref()]
        .into_iter()
        .flatten()
        .filter_map(|source| expire_query_value(&source.url))
        .min();
    let subtitles = parse_subtitles(&root);
    let manifest = StreamManifest {
        original_url: original_url.to_string(),
        title: root
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        duration_seconds: root.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
        format_expression: format_expression.to_string(),
        selected_format_id,
        video,
        audio,
        subtitles,
        expires_at_unix,
        resolution_args,
    };
    if !manifest.has_media() {
        return Err(YtbError::StreamResolution(
            "yt-dlp JSON に再生可能な映像または音声 URL がありません".to_string(),
        ));
    }
    Ok(manifest)
}

fn codec_present(format: &Value, key: &str) -> bool {
    format
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|codec| !codec.is_empty() && codec != "none")
}

fn stream_source(
    format: &Value,
    fallback_headers: &BTreeMap<String, String>,
) -> Result<StreamSource, YtbError> {
    let url = format
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            YtbError::StreamResolution("yt-dlp format に url がありません".to_string())
        })?;
    Ok(StreamSource {
        url: url.to_string(),
        format_id: format
            .get("format_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        protocol: format
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        extension: format
            .get("ext")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        headers: {
            let mut headers = fallback_headers.clone();
            headers.extend(headers_of(format));
            headers
        },
        codec: format
            .get("vcodec")
            .and_then(Value::as_str)
            .filter(|codec| *codec != "none")
            .or_else(|| format.get("acodec").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string(),
        width: format
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        height: format
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        fps: format.get("fps").and_then(Value::as_f64),
    })
}

fn headers_of(value: &Value) -> BTreeMap<String, String> {
    value
        .get("http_headers")
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .as_str()
                        .map(|value| (name.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_subtitles(root: &Value) -> Vec<SubtitleStream> {
    let fallback_headers = headers_of(root);
    let mut output = Vec::new();
    for (key, automatic) in [("subtitles", false), ("automatic_captions", true)] {
        let Some(languages) = root.get(key).and_then(Value::as_object) else {
            continue;
        };
        for (language, tracks) in languages {
            let Some(tracks) = tracks.as_array() else {
                continue;
            };
            for track in tracks {
                let Some(url) = track.get("url").and_then(Value::as_str) else {
                    continue;
                };
                let mut headers = fallback_headers.clone();
                headers.extend(headers_of(track));
                output.push(SubtitleStream {
                    url: url.to_string(),
                    language: language.clone(),
                    extension: track
                        .get("ext")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    automatic,
                    headers,
                });
            }
        }
    }
    output
}

fn expire_query_value(url: &str) -> Option<u64> {
    let query = url.split_once('?')?.1.split('#').next()?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "expire").then(|| value.parse::<u64>().ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p3_ytdl_001_raw_options_expand_extractor_args_and_verbose() {
        assert_eq!(
            expand_ytdl_raw_options("extractor-args=youtube:po_token=TOKEN_VALUE"),
            vec![
                "--extractor-args".to_string(),
                "youtube:po_token=TOKEN_VALUE".to_string()
            ]
        );
        assert_eq!(expand_ytdl_raw_options("verbose="), vec!["--verbose"]);
        assert_eq!(
            expand_ytdl_raw_options("cookies=C:\\\\tmp\\\\cookies.txt,extractor-args=youtube:x=1"),
            vec![
                "--cookies",
                "C:\\tmp\\cookies.txt",
                "--extractor-args",
                "youtube:x=1"
            ]
        );
    }

    #[test]
    fn p3_ytdl_002_requested_formats_become_separated_manifest() {
        let json = serde_json::json!({
            "title": "video title",
            "duration": 12.5,
            "format_id": "137+140",
            "http_headers": {"User-Agent": "UA"},
            "requested_formats": [
                {
                    "url": "https://video.example/expire=10?x=1",
                    "format_id": "137",
                    "protocol": "https",
                    "ext": "mp4",
                    "vcodec": "avc1",
                    "acodec": "none",
                    "width": 1920,
                    "height": 1080,
                    "fps": 30.0,
                    "http_headers": {"User-Agent": "UA", "X-Test": "video"}
                },
                {
                    "url": "https://audio.example/?expire=9",
                    "format_id": "140",
                    "protocol": "https",
                    "ext": "m4a",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "http_headers": {"User-Agent": "UA", "X-Test": "audio"}
                }
            ],
            "subtitles": {"en": [{"url": "https://caption.example/en.vtt", "ext": "vtt"}]},
            "automatic_captions": {"ja": [{"url": "https://caption.example/ja.vtt", "ext": "vtt"}]}
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=test",
            "bestvideo+bestaudio",
            vec!["--safe".to_string()],
        )
        .unwrap();
        assert_eq!(manifest.title, "video title");
        assert_eq!(manifest.selected_format_id, "137+140");
        assert_eq!(manifest.video.unwrap().height, Some(1080));
        assert_eq!(manifest.audio.unwrap().format_id, "140");
        assert_eq!(manifest.expires_at_unix, Some(9));
        assert_eq!(manifest.subtitles.len(), 2);
        assert!(manifest.subtitles.iter().any(|track| track.automatic));
    }
    #[test]
    fn p3_sec_001_resolution_args_end_options_before_url() {
        let resolver = YtdlResolver::new(YtdlOptions::default());
        let args = resolver.resolution_args("https://youtu.be/-abc", "best");
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(args[separator + 1], "https://youtu.be/-abc");
    }

    #[test]
    fn p3_sec_002_non_http_stream_manifest_is_rejected() {
        let json = serde_json::json!({
            "title": "bad", "duration": 1.0, "url": "file:///etc/passwd",
            "vcodec": "none", "acodec": "mp4a"
        });
        let manifest = parse_stream_manifest(
            serde_json::to_vec(&json).unwrap().as_slice(),
            "https://www.youtube.com/watch?v=test",
            "best",
            vec![],
        )
        .unwrap();
        assert!(validate_resolved_manifest_urls(&manifest).is_err());
    }

    #[test]
    fn p9_ytdl_001_error_and_warning_lines_become_diagnostics() {
        let diagnostics = extract_ytdl_diagnostics(
            b"WARNING: unable to download\nERROR: [youtube] abc: Private video\nINFO: ignored\n",
        );
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].level, "warn");
        assert_eq!(diagnostics[0].text, "WARNING: unable to download\n");
        assert_eq!(diagnostics[1].level, "error");
        assert_eq!(diagnostics[1].text, "ERROR: [youtube] abc: Private video\n");
    }

    #[test]
    fn p9_sec_ytdl_001_sensitive_query_and_header_values_are_redacted() {
        let redacted = redact_ytdl_sensitive_text(
            "ERROR: https://x.test/v?po_token=SECRET_TOKEN&id=1 Cookie: SESSION=SECRET authorization: Bearer SECRET",
        );
        assert!(!redacted.contains("SECRET_TOKEN"));
        assert!(!redacted.contains("SESSION=SECRET"));
        assert!(!redacted.contains("Bearer SECRET"));
        assert!(redacted.contains("po_token=<redacted>"));
    }
}
