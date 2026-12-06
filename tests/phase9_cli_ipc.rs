use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn endpoint(temp: &Path, name: &str) -> PathBuf {
    let _ = temp;
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    #[cfg(unix)]
    {
        temp.join(format!("{name}-{unique}.sock"))
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\ytb-player-{name}-{}-{unique}",
            std::process::id()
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
    panic!("IPC socket へ接続できません: {}", path.display());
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
    panic!("IPC named pipe へ接続できません: {}", path.display());
}

fn spawn_player(endpoint: &Path, extra_args: &[String]) -> ChildGuard {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ytb-player"));
    command
        .arg("--idle=yes")
        .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
        .args(extra_args)
        .env("YTB_PLAYER_AUDIO", "null")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    ChildGuard(command.spawn().expect("ytb-player を起動できること"))
}

async fn send_command<W>(writer: &mut W, command: Value)
where
    W: AsyncWrite + Unpin,
{
    let encoded = serde_json::to_string(&command).unwrap() + "\n";
    writer.write_all(encoded.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn read_json_line<R>(reader: &mut R) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("IPC 応答がタイムアウト")
        .unwrap();
    assert!(read > 0, "IPC 接続が閉じました");
    serde_json::from_str(line.trim()).unwrap()
}

async fn wait_response<R>(reader: &mut R, events: &mut Vec<Value>, request_id: u64) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    for _ in 0..100 {
        let value = read_json_line(reader).await;
        if value.get("request_id").and_then(Value::as_u64) == Some(request_id) {
            return value;
        }
        events.push(value);
    }
    panic!("request_id={request_id} の応答がありません");
}

async fn quit_player<S>(stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    send_command(&mut writer, json!({"command":["quit"],"request_id":900})).await;
    let response = wait_response(&mut reader, &mut events, 900).await;
    assert_eq!(response["error"], "success");
}

fn assert_child_exits(child: &mut ChildGuard) {
    for _ in 0..200 {
        if child.0.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("ytb-player が終了しません");
}

#[test]
fn p9_cli_101_version_flag_exits_zero_at_any_position() {
    for flag in ["--version", "-V", "-v"] {
        let output = Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--input-ipc-server=unused")
            .arg(flag)
            .arg("--hwdec=invalid")
            .output()
            .expect("ytb-player --version を起動できること");
        assert_eq!(output.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.starts_with("ytb-player "), "stdout={stdout}");
    }
}

#[test]
fn p9_sec_cli_101_unknown_option_value_is_masked_on_stderr() {
    let output = Command::new(env!("CARGO_BIN_EXE_ytb-player"))
        .arg("--input-ipc-server=unused")
        .arg("--proxy-auth=user:super-secret")
        .arg("--hwdec=invalid")
        .output()
        .expect("ytb-player を起動できること");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("super-secret"), "stderr={stderr}");
    assert!(
        stderr.contains("--proxy-auth=<redacted>"),
        "stderr={stderr}"
    );
}

#[tokio::test]
async fn p9_cli_102_yt_browser_startup_combination_is_accepted() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "startup");
    let log_file = temp.path().join("ytb-player.log");
    let extra = [
        "--hwdec=auto-safe".to_string(),
        "--demuxer-max-bytes=48MiB".to_string(),
        "--demuxer-max-back-bytes=16MiB".to_string(),
        "--load-stats-overlay=no".to_string(),
        "--script-opts=ytdl_hook-ytdl_path=yt-dlp,wheel-volume_delta=5".to_string(),
        format!("--log-file={}", log_file.to_string_lossy()),
    ];
    let mut child = spawn_player(&endpoint, &extra);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    let missing_media = temp.path().join("missing.mp4");
    send_command(
        &mut writer,
        json!({"command":["loadfile",missing_media.to_string_lossy()],"request_id":10}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 10).await;
    assert_eq!(response["error"], "success");
    let mut saw_end_file = events.iter().any(|value| value["event"] == "end-file");
    for _ in 0..100 {
        if saw_end_file {
            break;
        }
        let value = read_json_line(&mut reader).await;
        saw_end_file |= value["event"] == "end-file";
    }
    assert!(saw_end_file, "end-file event があること");
    send_command(&mut writer, json!({"command":["quit"],"request_id":11})).await;
    let response = wait_response(&mut reader, &mut events, 11).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
    let mut stderr_text = String::new();
    if let Some(mut stderr) = child.0.stderr.take() {
        use std::io::Read as _;
        stderr.read_to_string(&mut stderr_text).unwrap();
    }
    assert!(
        !stderr_text.contains("warning:"),
        "起動互換オプションの警告が stderr に出ています: {stderr_text}"
    );
    assert!(log_file.exists(), "log file が作成されること");
    let log_text = std::fs::read_to_string(&log_file).unwrap();
    assert!(log_text.contains("loadfile"), "log={log_text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            log_file.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

fn compile_mock_ytdlp(temp: &Path) -> PathBuf {
    let source = temp.join("mock_ytdlp.rs");
    std::fs::write(
        &source,
        r#"fn main() {
            eprintln!("ERROR: [youtube] abc123: Private video");
            std::process::exit(1);
        }
"#,
    )
    .unwrap();
    let executable = if cfg!(windows) {
        temp.join("mock-ytdlp.exe")
    } else {
        temp.join("mock-ytdlp")
    };
    let output = Command::new(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string()))
        .arg(&source)
        .arg("-O")
        .arg("-o")
        .arg(&executable)
        .output()
        .expect("mock yt-dlp を rustc でビルドできること");
    assert!(
        output.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    executable
}

#[tokio::test]
async fn p9_ytdl_101_log_message_precedes_end_file_for_private_video() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "ytdl-log");
    let mock = compile_mock_ytdlp(temp.path());
    let extra = [
        "--ytdl=yes".to_string(),
        format!(
            "--script-opts=ytdl_hook-ytdl_path={}",
            mock.to_string_lossy()
        ),
    ];
    let mut child = spawn_player(&endpoint, &extra);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["request_log_messages","error"],"request_id":1}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 1).await;
    assert_eq!(response["error"], "success");

    send_command(
        &mut writer,
        json!({"command":["loadfile","https://www.youtube.com/watch?v=abc123"],"request_id":2}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 2).await;
    assert_eq!(response["error"], "success");

    let mut ordered_events = Vec::new();
    for _ in 0..20 {
        let value = if let Some(value) = events.first().cloned() {
            events.remove(0);
            value
        } else {
            read_json_line(&mut reader).await
        };
        if value.get("event").is_some() {
            ordered_events.push(value.clone());
            if value.get("event").and_then(Value::as_str) == Some("end-file") {
                break;
            }
        }
    }
    assert!(ordered_events.len() >= 2, "events={ordered_events:?}");
    assert_eq!(ordered_events[0]["event"], "start-file");
    assert_eq!(ordered_events[1]["event"], "log-message");
    assert_eq!(ordered_events[1]["prefix"], "ytdl_hook");
    assert_eq!(ordered_events[1]["level"], "error");
    assert!(
        ordered_events[1]["text"]
            .as_str()
            .unwrap()
            .contains("Private video"),
        "text={}",
        ordered_events[0]["text"]
    );
    assert!(
        ordered_events
            .iter()
            .any(|value| value["event"] == "end-file" && value["reason"] == "error"),
        "events={ordered_events:?}"
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":3})).await;
    let response = wait_response(&mut reader, &mut events, 3).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
}

#[tokio::test]
async fn p9_ipc_101_overlong_line_is_rejected_without_unbounded_allocation() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "line-limit");
    let mut child = spawn_player(&endpoint, &[]);
    let mut stream = connect_ipc(&endpoint).await;
    let mut payload = vec![b'a'; ytb_player::ipc::MAX_IPC_LINE_BYTES + 1];
    payload.push(b'\n');
    let _ = stream.write_all(&payload).await;
    let _ = stream.flush().await;
    let mut byte = [0_u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte))
        .await
        .expect("IPC 切断待ちがタイムアウト")
        .unwrap();
    assert_eq!(read, 0, "上限超過行は接続を閉じること");
    drop(stream);
    send_quit_on_new_client(&endpoint).await;
    assert_child_exits(&mut child);
}

async fn send_quit_on_new_client(endpoint: &Path) {
    let stream = connect_ipc(endpoint).await;
    quit_player(stream).await;
}

#[cfg(unix)]
#[tokio::test]
async fn p9_sec_ipc_101_unix_socket_is_owner_private() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "socket-mode");
    let mut child = spawn_player(&endpoint, &[]);
    for _ in 0..200 {
        if endpoint.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        endpoint.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    let stream = connect_ipc(&endpoint).await;
    quit_player(stream).await;
    assert_child_exits(&mut child);
}

// Phase 9F: load-manifest と常駐 demux 結合テスト用の最小 HTTP サーバ。
struct OneShotHttpServer {
    url: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl OneShotHttpServer {
    fn start(body: Vec<u8>) -> Self {
        use std::io::{Read, Write};
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let join = std::thread::spawn({
            let requests = Arc::clone(&requests);
            let stop = Arc::clone(&stop);
            move || {
                while !stop.load(Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    };
                    let body = body.clone();
                    let requests = Arc::clone(&requests);
                    std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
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
                        let header = String::from_utf8_lossy(&request).to_string();
                        requests.lock().unwrap().push(header.clone());
                        let (status, start, end) = range_response(&header, body.len());
                        let end = end.min(body.len().saturating_sub(1));
                        let part = if start < body.len() {
                            &body[start..=end]
                        } else {
                            &[]
                        };
                        let mut response = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n",
                            part.len()
                        ).into_bytes();
                        if status.starts_with("206") {
                            response.extend_from_slice(
                                format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len())
                                    .as_bytes(),
                            );
                        }
                        response.extend_from_slice(b"\r\n");
                        response.extend_from_slice(part);
                        let _ = stream.write_all(&response);
                    });
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/av.mkv"),
            requests,
            stop,
            join: Some(join),
        }
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for OneShotHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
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

fn generate_av_mkv(path: &Path) {
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.2",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "12",
            "-c:a",
            "aac",
            "-shortest",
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

async fn wait_event<R>(reader: &mut R, events: &mut Vec<Value>, name: &str) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    if let Some(index) = events.iter().position(|value| value["event"] == name) {
        return events.remove(index);
    }
    for _ in 0..100 {
        let value = read_json_line(reader).await;
        if value["event"] == name {
            return value;
        }
        events.push(value);
    }
    panic!("{name} event がありません");
}

#[tokio::test]
async fn p9f_manifest_001_same_url_manifest_uses_single_connection_and_persistent_seeks() {
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("av.mkv");
    generate_av_mkv(&media);
    let server = OneShotHttpServer::start(std::fs::read(&media).unwrap());
    let endpoint = endpoint(temp.path(), "phase9f-manifest");
    let mut child = spawn_player(&endpoint, &[]);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    let manifest = json!({
        "video": {"url": server.url, "headers": {}},
        "audio": {"url": server.url, "headers": {}},
        "duration_seconds": 1.2
    });
    let manifest_json = serde_json::to_string(&manifest).unwrap();
    send_command(
        &mut writer,
        json!({"command":["load-manifest", manifest_json, "replace"],"request_id":100}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 100).await;
    assert_eq!(response["error"], "success");
    let file_loaded = wait_event(&mut reader, &mut events, "file-loaded").await;
    assert_eq!(file_loaded["event"], "file-loaded");
    assert!(
        events.iter().any(|value| value["event"] == "start-file"),
        "start-file が file-loaded より先に観測できること: {events:?}"
    );
    assert_eq!(
        server.request_count(),
        1,
        "同一 URL では HTTP 接続が二重化しないこと"
    );

    for (request_id, seconds) in [(101, 0.2), (102, 0.6), (103, 0.1)] {
        send_command(
            &mut writer,
            json!({"command":["seek",seconds,"absolute"],"request_id":request_id}),
        )
        .await;
        let response = wait_response(&mut reader, &mut events, request_id).await;
        assert_eq!(response["error"], "success");
    }
    send_command(
        &mut writer,
        json!({"command":["frame-step"],"request_id":104}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 104).await;
    assert_eq!(response["error"], "success");
    send_command(&mut writer, json!({"command":["quit"],"request_id":105})).await;
    let response = wait_response(&mut reader, &mut events, 105).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
}

#[tokio::test]
async fn p9f_manifest_002_rejects_file_scheme_and_control_character_headers() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path(), "phase9f-manifest-security");
    let mut child = spawn_player(&endpoint, &[]);
    let stream = connect_ipc(&endpoint).await;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    for (request_id, manifest) in [
        (
            110,
            json!({"video":{"url":"file:///tmp/passwd","headers":{}}}),
        ),
        (
            111,
            json!({"video":{"url":"http://127.0.0.1/never","headers":{"X-Test":"ok\r\nInjected: yes"}}}),
        ),
    ] {
        send_command(
            &mut writer,
            json!({"command":["load-manifest", manifest, "replace"],"request_id":request_id}),
        )
        .await;
        let response = wait_response(&mut reader, &mut events, request_id).await;
        assert_eq!(response["error"], "invalid parameter");
        let end_file = wait_event(&mut reader, &mut events, "end-file").await;
        assert_eq!(end_file["reason"], "error");
    }
    send_command(&mut writer, json!({"command":["quit"],"request_id":112})).await;
    let response = wait_response(&mut reader, &mut events, 112).await;
    assert_eq!(response["error"], "success");
    assert_child_exits(&mut child);
}
