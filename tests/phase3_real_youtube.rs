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

fn endpoint(temp: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        temp.join("ytb-player-phase3-real.sock")
    }
    #[cfg(windows)]
    {
        let _ = temp;
        PathBuf::from(format!(
            r"\\.\pipe\ytb-player-phase3-real-{}-{}",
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

async fn send_command<W>(writer: &mut W, request_id: u64, command: Value)
where
    W: AsyncWrite + Unpin,
{
    let body = json!({"command": command, "request_id": request_id});
    writer
        .write_all((serde_json::to_string(&body).unwrap() + "\n").as_bytes())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

async fn read_json_line<R>(reader: &mut R, events: &mut Vec<Value>) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
        .await
        .expect("IPC メッセージがタイムアウト")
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
    for _ in 0..300 {
        let value = read_json_line(reader, events).await;
        if value.get("request_id").and_then(Value::as_u64) == Some(request_id) {
            return value;
        }
    }
    panic!("request_id={request_id} の応答がありません");
}

async fn wait_event<R>(reader: &mut R, events: &mut Vec<Value>, event_name: &str) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    if let Some(index) = events
        .iter()
        .position(|value| value.get("event").and_then(Value::as_str) == Some(event_name))
    {
        return events.remove(index);
    }
    for _ in 0..300 {
        let value = read_json_line(reader, events).await;
        if value.get("event").and_then(Value::as_str) == Some(event_name) {
            if let Some(index) = events
                .iter()
                .rposition(|event| event.get("event").and_then(Value::as_str) == Some(event_name))
            {
                events.remove(index);
            }
            return value;
        }
    }
    panic!("{event_name} event がありません");
}

async fn wait_positions<R>(reader: &mut R, events: &mut Vec<Value>, count: usize) -> Vec<f64>
where
    R: AsyncBufReadExt + Unpin,
{
    let mut positions = Vec::new();
    for value in events.clone() {
        if value.get("event").and_then(Value::as_str) == Some("property-change")
            && value.get("name").and_then(Value::as_str) == Some("time-pos")
        {
            if let Some(position) = value.get("data").and_then(Value::as_f64) {
                if positions.last().is_none_or(|last| position > *last) {
                    positions.push(position);
                }
            }
        }
    }
    for _ in 0..300 {
        if positions.len() >= count {
            return positions;
        }
        let value = read_json_line(reader, events).await;
        if value.get("event").and_then(Value::as_str) == Some("property-change")
            && value.get("name").and_then(Value::as_str) == Some("time-pos")
        {
            if let Some(position) = value.get("data").and_then(Value::as_f64) {
                if positions.last().is_none_or(|last| position > *last) {
                    positions.push(position);
                }
            }
        }
    }
    positions
}

async fn run_real_youtube_scenario<S>(stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let watch_url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();

    send_command(&mut writer, 1, json!(["observe_property", 900, "time-pos"])).await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 1).await["error"],
        "success"
    );
    send_command(
        &mut writer,
        2,
        json!(["loadfile", watch_url, "replace", -1, {"start":"0"}]),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 2).await["error"],
        "success"
    );
    wait_event(&mut reader, &mut events, "file-loaded").await;

    send_command(&mut writer, 3, json!(["get_property", "duration"])).await;
    let response = wait_response(&mut reader, &mut events, 3).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"].as_f64().unwrap() > 100.0);

    send_command(&mut writer, 4, json!(["get_property", "video-params"])).await;
    let response = wait_response(&mut reader, &mut events, 4).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"]["h"].as_u64().unwrap() <= 360);
    assert_eq!(response["data"]["pixelformat"], "yuv420p");

    send_command(&mut writer, 5, json!(["get_property", "media-title"])).await;
    let response = wait_response(&mut reader, &mut events, 5).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"].as_str().unwrap().len() > 3);

    let positions = wait_positions(&mut reader, &mut events, 3).await;
    assert_eq!(positions.len(), 3, "positions={positions:?}");
    assert!(positions.windows(2).all(|pair| pair[1] > pair[0]));

    send_command(
        &mut writer,
        20,
        json!([
            "set_property",
            "ytdl-format",
            "bestvideo[height<=144]+bestaudio/best"
        ]),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 20).await["error"],
        "success"
    );
    send_command(&mut writer, 21, json!(["get_property", "time-pos"])).await;
    let before = wait_response(&mut reader, &mut events, 21).await["data"]
        .as_f64()
        .unwrap();
    send_command(
        &mut writer,
        22,
        json!(["loadfile", watch_url, "replace", -1, {"start": before.to_string()}]),
    )
    .await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 22).await["error"],
        "success"
    );
    wait_event(&mut reader, &mut events, "file-loaded").await;
    send_command(&mut writer, 23, json!(["get_property", "time-pos"])).await;
    let after = wait_response(&mut reader, &mut events, 23).await["data"]
        .as_f64()
        .unwrap();
    assert!(
        (after - before).abs() <= 2.5,
        "画質変更前後の位置: before={before}, after={after}"
    );

    send_command(&mut writer, 24, json!(["get_property", "video-params"])).await;
    let response = wait_response(&mut reader, &mut events, 24).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"]["h"].as_u64().unwrap() <= 144);
    eprintln!(
        "P3-YOUTUBE metrics: positions={positions:?}, quality_before={before:.3}, quality_after={after:.3}, height_after={}",
        response["data"]["h"].as_u64().unwrap()
    );

    send_command(&mut writer, 30, json!(["quit"])).await;
    assert_eq!(
        wait_response(&mut reader, &mut events, 30).await["error"],
        "success"
    );
}

#[tokio::test]
#[ignore = "実 YouTube と cookie を使う手動検証。CI では実行しない"]
async fn p3_youtube_001_to_003_watch_url_separated_streams_and_quality_change() {
    let temp = tempfile::tempdir().unwrap();
    let cookie_path = temp.path().join("cookies.txt");
    if let Ok(cookies) = std::env::var("YOUTUBE_COOKIES_TXT") {
        std::fs::write(&cookie_path, cookies).unwrap();
    } else if let Ok(path) = std::env::var("YOUTUBE_COOKIES_FILE") {
        std::fs::copy(path, &cookie_path).unwrap();
    } else {
        panic!("YOUTUBE_COOKIES_TXT または YOUTUBE_COOKIES_FILE が必要です");
    }
    let endpoint = endpoint(temp.path());
    let ytdlp = std::env::var("YT_DLP_PATH").unwrap_or_else(|_| "yt-dlp".to_string());
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .arg("--keep-open=yes")
            .arg("--ytdl=yes")
            .arg("--ytdl-format=bestvideo[height<=360]+bestaudio/best")
            .arg(format!("--script-opts=ytdl_hook-ytdl_path={ytdlp}"))
            .arg(format!(
                "--ytdl-raw-options=cookies={}",
                cookie_path.to_string_lossy()
            ))
            .arg("--stream-lavf-o-append=timeout=10000000")
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    let stream = connect_ipc(&endpoint).await;
    run_real_youtube_scenario(stream).await;
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("quit 後も ytb-player が終了しません");
}
