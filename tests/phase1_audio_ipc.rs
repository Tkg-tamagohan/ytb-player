use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

fn endpoint(temp: &Path) -> PathBuf {
    let _ = temp;
    #[cfg(unix)]
    {
        temp.join("ytb-player-test.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\ytb-player-phase1-test-{}-{}",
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

async fn send_command<W>(writer: &mut W, command: Value) -> String
where
    W: AsyncWrite + Unpin,
{
    let encoded = serde_json::to_string(&command).unwrap() + "\n";
    writer.write_all(encoded.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
    encoded
}

async fn read_json_line<R>(reader: &mut R, events: &mut Vec<Value>) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(4), reader.read_line(&mut line))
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

async fn wait_event<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    matches: impl Fn(&Value) -> bool,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    if let Some(index) = events.iter().position(&matches) {
        return events.remove(index);
    }
    for _ in 0..100 {
        let value = read_json_line(reader, events).await;
        if matches(&value) {
            return value;
        }
    }
    panic!("期待した IPC event がありません");
}

fn property_event(name: &str, expected: Value) -> impl Fn(&Value) -> bool {
    let name = name.to_string();
    move |value| {
        value.get("event").and_then(Value::as_str) == Some("property-change")
            && value.get("name").and_then(Value::as_str) == Some(name.as_str())
            && value.get("data") == Some(&expected)
    }
}

async fn run_ipc_scenario<S>(stream: S, audio_path: &Path)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(
        &mut writer,
        json!({"command":["get_property","mpv-version"],"request_id":1}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 1).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"]
        .as_str()
        .unwrap()
        .starts_with("ytb-player "));

    send_command(
        &mut writer,
        json!({"command":["get_property","audio-device"],"request_id":14}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 14).await;
    assert_eq!(response["error"], "success");
    assert_eq!(response["data"], json!("auto"));
    send_command(
        &mut writer,
        json!({"command":["set_property","audio-device","auto"],"request_id":15}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 15).await;
    assert_eq!(response["error"], "success");

    for (request_id, observe_id, property) in [
        (2, 100, "pause"),
        (3, 101, "eof-reached"),
        (4, 102, "volume"),
        (5, 103, "duration"),
    ] {
        send_command(
            &mut writer,
            json!({"command":["observe_property",observe_id,property],"request_id":request_id}),
        )
        .await;
        let response = wait_response(&mut reader, &mut events, request_id).await;
        assert_eq!(response["error"], "success");
    }

    send_command(
        &mut writer,
        json!({"command":["loadfile",audio_path.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":6}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 6).await;
    assert_eq!(response["error"], "success");
    wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("file-loaded")
    })
    .await;

    send_command(
        &mut writer,
        json!({"command":["get_property","duration"],"request_id":7}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 7).await;
    assert_eq!(response["error"], "success");
    let duration = response["data"].as_f64().unwrap();
    assert!(duration > 0.15, "duration={duration}");

    send_command(
        &mut writer,
        json!({"command":["set_property","pause",true],"request_id":8}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 8).await;
    assert_eq!(response["error"], "success");
    wait_event(
        &mut reader,
        &mut events,
        property_event("pause", json!(true)),
    )
    .await;

    send_command(
        &mut writer,
        json!({"command":["get_property","time-pos"],"request_id":9}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 9).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"].as_f64().unwrap() >= 0.0);

    send_command(
        &mut writer,
        json!({"command":["set_property","volume",35.0],"request_id":10}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 10).await;
    assert_eq!(response["error"], "success");
    wait_event(
        &mut reader,
        &mut events,
        property_event("volume", json!(35.0)),
    )
    .await;

    send_command(
        &mut writer,
        json!({"command":["set_property","pause",false],"request_id":11}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 11).await;
    assert_eq!(response["error"], "success");

    wait_event(
        &mut reader,
        &mut events,
        property_event("eof-reached", json!(true)),
    )
    .await;
    wait_event(&mut reader, &mut events, |value| {
        value.get("event").and_then(Value::as_str) == Some("end-file")
            && value.get("reason").and_then(Value::as_str) == Some("eof")
    })
    .await;

    send_command(
        &mut writer,
        json!({"command":["get_property","pause"],"request_id":12}),
    )
    .await;
    let response = wait_response(&mut reader, &mut events, 12).await;
    assert_eq!(response["error"], "success");
    assert_eq!(response["data"], json!(true));

    send_command(&mut writer, json!({"command":["quit"],"request_id":13})).await;
    let response = wait_response(&mut reader, &mut events, 13).await;
    assert_eq!(response["error"], "success");
}

#[tokio::test]
async fn p1_ipc_001_audio_playback_and_keep_open_eof_are_mpv_compatible() {
    let temp = tempfile::tempdir().unwrap();
    let audio = temp.path().join("sine.wav");
    generate_sine(&audio);
    let endpoint = endpoint(temp.path());
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .arg("--keep-open=yes")
            .arg("--volume=100")
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    let stream = connect_ipc(&endpoint).await;
    run_ipc_scenario(stream, &audio).await;
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.0.kill();
    panic!("quit 後も ytb-player が終了しません");
}

#[tokio::test]
async fn p5_ipc_002_quit_without_waiting_for_response_still_shuts_down() {
    let temp = tempfile::tempdir().unwrap();
    let endpoint = endpoint(temp.path());
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    {
        let mut stream = connect_ipc(&endpoint).await;
        send_command(&mut stream, json!({"command":["quit"],"request_id":1})).await;
    }
    for _ in 0..200 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.0.kill();
    panic!("応答を読まず切断した quit で ytb-player が終了しません");
}

#[test]
fn p1_arg_001_audio_device_help_uses_yt_browser_parser_shape() {
    let output = Command::new(env!("CARGO_BIN_EXE_ytb-player"))
        .arg("--audio-device=help")
        .output()
        .expect("ytb-player --audio-device=help を起動できること");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("'auto' (") && line.ends_with(')')
        }),
        "stdout={stdout}"
    );
}
