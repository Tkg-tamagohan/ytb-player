use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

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

fn generate_black_mp4(path: &Path) {
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=black:size=96x64:rate=10:duration=1.2",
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

struct StaticHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl StaticHttpServer {
    fn start(routes: Vec<(String, Vec<u8>, &'static str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes = Arc::new(routes);
        let stop = Arc::new(AtomicBool::new(false));
        let join = std::thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                while !stop.load(Ordering::Acquire) {
                    let Ok((stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    };
                    let routes = Arc::clone(&routes);
                    std::thread::spawn(move || serve_connection(stream, routes));
                }
            }
        });
        Self {
            port,
            stop,
            join: Some(join),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for StaticHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn serve_connection(
    mut stream: std::net::TcpStream,
    routes: Arc<Vec<(String, Vec<u8>, &'static str)>>,
) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(2_000)))
        .unwrap();
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    while request.len() < 16_384 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                request.extend_from_slice(&chunk[..count]);
                if request.windows(4).any(|part| part == [13, 10, 13, 10]) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let header = String::from_utf8_lossy(&request);
    let path = header
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let Some((_, body, content_type)) = routes.iter().find(|(route, _, _)| route == path) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let (status, start, end) = range_response(&header, body.len());
    let end = end.min(body.len().saturating_sub(1));
    let part = if start < body.len() {
        &body[start..=end]
    } else {
        &[]
    };
    let mut response = Vec::new();
    for line in [
        format!("HTTP/1.1 {status}"),
        format!("Content-Length: {}", part.len()),
        format!("Content-Type: {content_type}"),
        "Accept-Ranges: bytes".to_string(),
        "Connection: close".to_string(),
    ] {
        response.extend_from_slice(line.as_bytes());
        response.extend_from_slice(b"\r\n");
    }
    if status.starts_with("206") {
        response.extend_from_slice(
            format!("Content-Range: bytes {start}-{end}/{}", body.len()).as_bytes(),
        );
        response.extend_from_slice(b"\r\n");
    }
    response.extend_from_slice(b"\r\n");
    response.extend_from_slice(part);
    if stream.write_all(&response).is_ok() {
        let _ = stream.shutdown(Shutdown::Write);
    }
}

fn range_response(header: &str, body_len: usize) -> (&'static str, usize, usize) {
    for line in header.lines() {
        let Some(value) = line
            .strip_prefix("Range:")
            .or_else(|| line.strip_prefix("range:"))
        else {
            continue;
        };
        let Some(range) = value.trim().strip_prefix("bytes=") else {
            continue;
        };
        let Some((start, end)) = range.split_once('-') else {
            continue;
        };
        let start = start.parse().unwrap_or(0);
        let end = if end.is_empty() {
            body_len.saturating_sub(1)
        } else {
            end.parse().unwrap_or_else(|_| body_len.saturating_sub(1))
        };
        return ("206 Partial Content", start, end);
    }
    ("200 OK", 0, body_len.saturating_sub(1))
}

fn fake_ytdlp(temp: &Path, manifest: &str) -> PathBuf {
    let manifest_path = temp.join("manifest.json");
    std::fs::write(&manifest_path, manifest).unwrap();
    let manifest_path = manifest_path.to_string_lossy().replace('\\', "/");
    let python = temp.join("fake_ytdlp.py");
    std::fs::write(
        &python,
        format!(
            "from pathlib import Path\nprint(Path(r\"{manifest_path}\").read_text(encoding=\"utf-8\"))\n"
        ),
    )
    .unwrap();
    let python = python.to_string_lossy().replace('\\', "/");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper = temp.join("fake-yt-dlp");
        std::fs::write(&wrapper, format!("#!/bin/sh\nexec python3 \"{python}\"\n")).unwrap();
        let mut permissions = wrapper.metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&wrapper, permissions).unwrap();
        wrapper
    }
    #[cfg(windows)]
    {
        let wrapper = temp.join("fake-yt-dlp.bat");
        std::fs::write(&wrapper, format!("@echo off\r\npython \"{python}\"\r\n")).unwrap();
        wrapper
    }
}

fn endpoint(temp: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        temp.join("ytb-player-phase5-test.sock")
    }
    #[cfg(windows)]
    {
        let _ = temp;
        PathBuf::from(format!(
            r"\\.\pipe\ytb-player-phase5-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }
}

#[cfg(unix)]
async fn connect_ipc(path: &Path) -> tokio::net::UnixStream {
    for _ in 0..200 {
        if let Ok(stream) = tokio::net::UnixStream::connect(path).await {
            return stream;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("IPC socket へ接続できません");
}

#[cfg(windows)]
async fn connect_ipc(path: &Path) -> tokio::net::windows::named_pipe::NamedPipeClient {
    use tokio::net::windows::named_pipe::ClientOptions;
    for _ in 0..200 {
        if let Ok(stream) = ClientOptions::new().open(path) {
            return stream;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("IPC named pipe へ接続できません");
}

async fn send_command<W>(writer: &mut W, command: Value)
where
    W: AsyncWrite + Unpin,
{
    writer
        .write_all((serde_json::to_string(&command).unwrap() + "\n").as_bytes())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

async fn read_json_line<R>(reader: &mut R, events: &mut Vec<Value>) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("IPC 応答がタイムアウト")
        .unwrap();
    assert!(read > 0, "IPC 接続が閉じました");
    let value: Value = serde_json::from_str(line.trim()).unwrap();
    if value.get("event").is_some() {
        events.push(value.clone());
    }
    value
}

async fn wait_response<R>(reader: &mut R, events: &mut Vec<Value>, request_id: u64) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    for _ in 0..100 {
        let value = read_json_line(reader, events).await;
        if value.get("request_id").and_then(Value::as_u64) == Some(request_id) {
            return value;
        }
    }
    panic!("request_id={request_id} の応答がありません");
}

async fn wait_file_loaded<R>(reader: &mut R, events: &mut Vec<Value>)
where
    R: AsyncBufReadExt + Unpin,
{
    if events
        .iter()
        .any(|value| value.get("event").and_then(Value::as_str) == Some("file-loaded"))
    {
        return;
    }
    for _ in 0..100 {
        let value = read_json_line(reader, events).await;
        if value.get("event").and_then(Value::as_str) == Some("file-loaded") {
            return;
        }
    }
    panic!("file-loaded event がありません: {events:?}");
}

async fn get_property<R, W>(
    reader: &mut R,
    writer: &mut W,
    events: &mut Vec<Value>,
    request_id: u64,
    name: &str,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWrite + Unpin,
{
    send_command(
        writer,
        json!({"command":["get_property",name],"request_id":request_id}),
    )
    .await;
    let response = wait_response(reader, events, request_id).await;
    assert_eq!(response["error"], "success", "{name}: {response}");
    response["data"].clone()
}

async fn set_property<R, W>(
    reader: &mut R,
    writer: &mut W,
    events: &mut Vec<Value>,
    request_id: u64,
    name: &str,
    value: Value,
) where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWrite + Unpin,
{
    send_command(
        writer,
        json!({"command":["set_property",name,value],"request_id":request_id}),
    )
    .await;
    let response = wait_response(reader, events, request_id).await;
    assert_eq!(response["error"], "success", "{name}: {response}");
}

async fn screenshot_once<R, W>(
    reader: &mut R,
    writer: &mut W,
    events: &mut Vec<Value>,
    first_request_id: u64,
    path: &Path,
) where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut last_response = Value::Null;
    for attempt in 0..20 {
        let request_id = first_request_id + attempt;
        send_command(
            writer,
            json!({"command":["screenshot-to-file",path.to_string_lossy(),"subtitles"],"request_id":request_id}),
        )
        .await;
        let response = wait_response(reader, events, request_id).await;
        if response["error"] == "success" {
            assert!(
                path.is_file(),
                "screenshot がありません: {}",
                path.display()
            );
            return;
        }
        last_response = response;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("screenshot response: {last_response}");
}

fn bright_pixel_count(path: &Path) -> usize {
    let file = std::fs::File::open(path).unwrap();
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder.read_info().unwrap();
    let mut buffer = vec![0; reader.output_buffer_size().expect("PNG 出力サイズ")];
    let info = reader.next_frame(&mut buffer).unwrap();
    buffer[..info.buffer_size()]
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 30 && pixel[1] > 30 && pixel[2] > 30)
        .count()
}

async fn run_phase5_ipc_scenario<S>(stream: S, screenshot_dir: &Path)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["observe_property",11,"track-list"],"request_id":1}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 1).await["error"],
        "success"
    );
    send_command(
        &mut writer,
        json!({"command":["observe_property",12,"sid"],"request_id":2}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 2).await["error"],
        "success"
    );

    send_command(
        &mut writer,
        json!({"command":["loadfile","https://www.youtube.com/watch?v=phase5"],"request_id":3}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 3).await["error"],
        "success"
    );
    wait_file_loaded(&mut reader, &mut events).await;

    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        90,
        "pause",
        json!(true),
    )
    .await;

    let tracks = get_property(&mut reader, &mut writer, &mut events, 4, "track-list").await;
    let tracks = tracks.as_array().expect("track-list は配列");
    assert_eq!(tracks.len(), 3, "track-list={tracks:?}");
    assert_eq!(tracks[0]["id"], 1);
    assert_eq!(tracks[0]["type"], "sub");
    assert_eq!(tracks[0]["lang"], "en");
    assert_eq!(tracks[1]["id"], 2);
    assert_eq!(tracks[1]["lang"], "ja");
    assert_eq!(tracks[2]["id"], 3);
    assert_eq!(tracks[2]["lang"], "en");
    assert_eq!(tracks[0]["selected"], true);
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 5, "sid").await,
        "auto"
    );

    send_command(
        &mut writer,
        json!({"command":["seek",0.2,"absolute"],"request_id":6}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 6).await["error"],
        "success"
    );

    send_command(
        &mut writer,
        json!({"command":["screenshot-to-file",screenshot_dir.join("bad.png").to_string_lossy(),123],"request_id":98}),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 98).await["error"],
        "invalid parameter"
    );

    let en_png = screenshot_dir.join("en.png");
    screenshot_once(&mut reader, &mut writer, &mut events, 100, &en_png).await;

    set_property(&mut reader, &mut writer, &mut events, 7, "sid", json!(2)).await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 8, "sid").await,
        2
    );
    assert!(events.iter().any(|event| {
        event.get("name").and_then(Value::as_str) == Some("track-list")
            && event
                .get("data")
                .and_then(Value::as_array)
                .is_some_and(|tracks| {
                    tracks
                        .iter()
                        .any(|track| track["id"] == 2 && track["selected"] == true)
                })
    }));
    let ja_png = screenshot_dir.join("ja.png");
    screenshot_once(&mut reader, &mut writer, &mut events, 200, &ja_png).await;

    set_property(&mut reader, &mut writer, &mut events, 9, "sid", json!("no")).await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 10, "sid").await,
        "no"
    );
    let no_png = screenshot_dir.join("no.png");
    screenshot_once(&mut reader, &mut writer, &mut events, 300, &no_png).await;

    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        11,
        "sid",
        json!("auto"),
    )
    .await;
    assert_eq!(
        get_property(&mut reader, &mut writer, &mut events, 12, "sid").await,
        "auto"
    );

    let en_count = bright_pixel_count(&en_png);
    let ja_count = bright_pixel_count(&ja_png);
    let no_count = bright_pixel_count(&no_png);
    assert!(en_count > 10, "EN グリフが写っていません: {en_count}");
    assert!(
        ja_count > en_count * 3,
        "字幕切替後のグリフ差が不足しています: en={en_count}, ja={ja_count}"
    );
    assert_eq!(no_count, 0, "sid=no で字幕が残っています");

    send_command(&mut writer, json!({"command":["quit"],"request_id":99})).await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 99).await["error"],
        "success"
    );
}

#[tokio::test]
async fn p5_ipc_001_subtitle_track_switching_and_composited_screenshot() {
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("black.mp4");
    generate_black_mp4(&media);
    let media_bytes = std::fs::read(&media).unwrap();
    let vtt_en = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.200\nE\n".to_vec();
    let vtt_ja = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.200\nWWWWWWWW\n".to_vec();
    let server = StaticHttpServer::start(vec![
        ("/video.mp4".to_string(), media_bytes, "video/mp4"),
        ("/en.vtt".to_string(), vtt_en, "text/vtt"),
        ("/ja.vtt".to_string(), vtt_ja, "text/vtt"),
    ]);
    let manifest = json!({
        "title": "phase5",
        "duration": 1.2,
        "format_id": "v",
        "requested_formats": [{
            "url": server.url("/video.mp4"),
            "format_id": "v",
            "protocol": "http",
            "ext": "mp4",
            "vcodec": "avc1",
            "acodec": "none",
            "width": 96,
            "height": 64,
            "fps": 10.0
        }],
        "subtitles": {
            "en": [
                {"url": server.url("/en.vtt"), "ext": "vtt"},
                {"url": server.url("/en.vtt"), "ext": "srv3"}
            ],
            "ja": [{"url": server.url("/ja.vtt"), "ext": "vtt"}]
        },
        "automatic_captions": {
            "en": [{"url": server.url("/en.vtt"), "ext": "vtt"}]
        }
    })
    .to_string();
    let fake = fake_ytdlp(temp.path(), &manifest);
    let endpoint = endpoint(temp.path());
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .arg("--keep-open=yes")
            .arg("--ytdl=yes")
            .arg(format!(
                "--script-opts=ytdl_hook-ytdl_path={}",
                fake.to_string_lossy()
            ))
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    let stream = connect_ipc(&endpoint).await;
    run_phase5_ipc_scenario(stream, temp.path()).await;
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn p5_ytdl_001_webvtt_is_preferred_and_srv3_is_not_exposed() {
    let server = StaticHttpServer::start(vec![(
        "/captions.vtt".to_string(),
        b"WEBVTT

00:00:00.000 --> 00:00:01.000
hello
"
        .to_vec(),
        "text/vtt",
    )]);
    let streams = [
        ytb_player::model::SubtitleStream {
            url: server.url("/captions.vtt"),
            language: "en".to_string(),
            extension: "vtt".to_string(),
            automatic: false,
            headers: Default::default(),
        },
        ytb_player::model::SubtitleStream {
            url: "https://example.invalid/a.srv3".to_string(),
            language: "en".to_string(),
            extension: "srv3".to_string(),
            automatic: false,
            headers: Default::default(),
        },
    ];
    let tracks = ytb_player::subtitle::subtitle_tracks_from_streams(&streams);
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].language, "en");
    assert!(tracks[0].lines_at(0.5).is_empty());
    assert!(tracks[0].ensure_loaded());
    assert_eq!(tracks[0].lines_at(0.5), vec!["hello"]);
}
