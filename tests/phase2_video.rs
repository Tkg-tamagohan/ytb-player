use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use ytb_player::ffmpeg::{probe_video_file, VideoPlaybackHandle};
use ytb_player::render::render_yuv420_offscreen;

static PLAYBACK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    root.join("bin").join(exe)
}

fn run_ffmpeg(args: &[&str], output: &Path) {
    let status = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args(args)
        .arg(output)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        status.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

fn generate_mp4_av(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.2",
            "-shortest",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ar",
            "48000",
            "-ac",
            "2",
        ],
        path,
    );
}

fn generate_webm_video(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.0",
            "-c:v",
            "libvpx",
            "-pix_fmt",
            "yuv420p",
            "-b:v",
            "100k",
        ],
        path,
    );
}

fn wait_until(mut condition: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("{message}");
}

#[test]
fn p2_dec_001_mp4_video_is_decoded_to_timed_yuv420_frames() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    let probe = probe_video_file(&input).unwrap();
    assert_eq!((probe.params.width, probe.params.height), (64, 48));
    assert!(
        (probe.params.fps - 10.0).abs() < 0.5,
        "fps={}",
        probe.params.fps
    );
    assert!(
        probe.duration_seconds > 0.8,
        "duration={}",
        probe.duration_seconds
    );

    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.queue_len() >= 2,
        "MP4 映像フレームが decode されません",
    );
    let first = shared.take_due_frame(0.0).expect("先頭フレームがあること");
    let second = shared
        .take_due_frame(0.1)
        .expect("2 番目のフレームがあること");
    assert_eq!((first.frame.width, first.frame.height), (64, 48));
    assert!(first.pts_seconds < second.pts_seconds);
    let rgba = render_yuv420_offscreen(&first.frame).unwrap();
    assert!(rgba
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[..3] != [0, 0, 0]));
    playback.stop();
}

#[test]
fn p2_dec_002_webm_video_is_decoded_to_timed_yuv420_frames() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("video.webm");
    generate_webm_video(&input);
    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.queue_len() >= 2,
        "WebM 映像フレームが decode されません",
    );
    let first = shared.take_due_frame(0.0).expect("先頭フレームがあること");
    assert_eq!((first.frame.width, first.frame.height), (64, 48));
    assert!(first.pts_seconds < 0.1, "pts={}", first.pts_seconds);
    playback.stop();
}

#[test]
fn p2_seek_001_video_decoder_restarts_after_absolute_seek() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.queue_len() > 0,
        "初期映像フレームが decode されません",
    );
    playback.seek(0.45);
    wait_until(
        || shared.queue_len() > 0,
        "シーク後の映像フレームが decode されません",
    );
    let frame = shared
        .take_due_frame(0.45)
        .expect("シーク後の表示対象フレームがあること");
    assert!(frame.pts_seconds >= 0.4, "pts={}", frame.pts_seconds);
    assert!(frame.pts_seconds < 0.8, "pts={}", frame.pts_seconds);
    playback.stop();
}

#[test]
fn p2_sync_001_late_video_frames_are_dropped_without_audio_dependency() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.queue_len() >= 4,
        "ドロップ検証用フレームが足りません",
    );
    let frame = shared
        .take_due_frame(0.35)
        .expect("音声クロックに追いつく映像フレームがあること");
    assert!(frame.pts_seconds >= 0.25, "pts={}", frame.pts_seconds);
    assert!(
        shared.dropped_frames() > 0,
        "遅延フレームが落とされていません"
    );
    playback.stop();
}

#[test]
fn p2_seek_002_parallel_seek_and_stop_do_not_restart_decoder() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    for _ in 0..5 {
        let playback = Arc::new(VideoPlaybackHandle::start(&input, 0.0).unwrap());
        let shared = playback.shared();
        let mut joins = Vec::new();
        for target in [0.15, 0.45] {
            let playback = Arc::clone(&playback);
            joins.push(std::thread::spawn(move || playback.seek(target)));
        }
        playback.stop();
        for join in joins {
            join.join().expect("seek スレッドが panic しないこと");
        }
        while shared.take_due_frame(999.0).is_some() {}
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            shared.queue_len(),
            0,
            "stop 後に decode スレッドが再起動されました"
        );
    }
}

#[test]
fn p2_seek_003_seek_past_end_keeps_final_video_frame() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.queue_len() > 0,
        "初期映像フレームが decode されません",
    );
    playback.seek(999.0);
    wait_until(
        || shared.queue_len() > 0,
        "終端超過シークで最終映像フレームが保持されません",
    );
    let frame = shared
        .take_due_frame(999.0)
        .expect("終端超過シーク後に最終フレームがあること");
    assert!(frame.pts_seconds > 0.5, "pts={}", frame.pts_seconds);
    playback.stop();
}

fn endpoint(temp: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        temp.join("ytb-player-phase2-test.sock")
    }
    #[cfg(windows)]
    {
        let _ = temp;
        PathBuf::from(format!(
            r"\\.\pipe\ytb-player-phase2-test-{}-{}",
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

async fn wait_response<R>(reader: &mut R, request_id: u64) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    for _ in 0..100 {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(4), reader.read_line(&mut line))
            .await
            .expect("IPC 応答がタイムアウト")
            .unwrap();
        assert!(read > 0, "IPC 接続が閉じました");
        let value: Value = serde_json::from_str(line.trim()).unwrap();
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
    if let Some(index) = events
        .iter()
        .position(|value| value.get("event").and_then(Value::as_str) == Some("file-loaded"))
    {
        events.remove(index);
        return;
    }
    for _ in 0..100 {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(4), reader.read_line(&mut line))
            .await
            .expect("IPC event がタイムアウト")
            .unwrap();
        assert!(read > 0, "IPC 接続が閉じました");
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        if value.get("event").and_then(Value::as_str) == Some("file-loaded") {
            return;
        }
        if value.get("event").is_some() {
            events.push(value);
        }
    }
    panic!("file-loaded event がありません");
}

async fn read_json_line<R>(reader: &mut R, events: &mut Vec<Value>, timeout_message: &str) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(4), reader.read_line(&mut line))
        .await
        .expect(timeout_message)
        .unwrap();
    assert!(read > 0, "IPC 接続が閉じました");
    let value: Value = serde_json::from_str(line.trim()).unwrap();
    if value.get("event").is_some() {
        events.push(value.clone());
    }
    value
}

async fn wait_response_collecting<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    request_id: u64,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    for _ in 0..100 {
        let value = read_json_line(reader, events, "IPC 応答がタイムアウト").await;
        if value.get("request_id").and_then(Value::as_u64) == Some(request_id) {
            return value;
        }
    }
    panic!("request_id={request_id} の応答がありません");
}

async fn wait_time_pos_event<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    matches: impl Fn(f64) -> bool,
) -> f64
where
    R: AsyncBufReadExt + Unpin,
{
    let is_time_pos = |value: &Value| {
        value.get("event").and_then(Value::as_str) == Some("property-change")
            && value.get("name").and_then(Value::as_str) == Some("time-pos")
    };
    if let Some(index) = events.iter().position(is_time_pos) {
        let value = events.remove(index);
        if let Some(data) = value.get("data").and_then(Value::as_f64) {
            if matches(data) {
                return data;
            }
        }
    }
    for _ in 0..100 {
        let value = read_json_line(reader, events, "time-pos event がタイムアウト").await;
        if is_time_pos(&value) {
            if let Some(data) = value.get("data").and_then(Value::as_f64) {
                if matches(data) {
                    return data;
                }
            }
        }
    }
    panic!("期待した time-pos event がありません");
}

async fn wait_event_collecting<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    event_name: &str,
) -> Value
where
    R: AsyncBufReadExt + Unpin,
{
    if let Some(index) = events
        .iter()
        .position(|value| value.get("event").and_then(Value::as_str) == Some(event_name))
    {
        return events.remove(index);
    }
    for _ in 0..100 {
        let value = read_json_line(reader, events, "IPC event がタイムアウト").await;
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

async fn run_video_ipc_scenario<S>(stream: S, media: &Path, video_only: &Path)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut events = Vec::new();
    send_command(
        &mut writer,
        json!({"command":["loadfile",media.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":1}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 1).await["error"],
        "success"
    );
    wait_file_loaded(&mut reader, &mut events).await;

    send_command(
        &mut writer,
        json!({"command":["get_property","video-params"],"request_id":2}),
    )
    .await;
    let response = wait_response(&mut reader, 2).await;
    assert_eq!(response["error"], "success");
    assert_eq!(response["data"]["w"], 64);
    assert_eq!(response["data"]["h"], 48);
    assert_eq!(response["data"]["pixelformat"], "yuv420p");

    send_command(
        &mut writer,
        json!({"command":["get_property","duration"],"request_id":3}),
    )
    .await;
    let response = wait_response(&mut reader, 3).await;
    assert_eq!(response["error"], "success");
    let duration = response["data"].as_f64().unwrap();
    assert!(duration > 0.8);

    send_command(
        &mut writer,
        json!({"command":["seek",0.45,"absolute"],"request_id":4}),
    )
    .await;
    assert_eq!(wait_response(&mut reader, 4).await["error"], "success");

    send_command(
        &mut writer,
        json!({"command":["get_property","time-pos"],"request_id":5}),
    )
    .await;
    let response = wait_response(&mut reader, 5).await;
    assert_eq!(response["error"], "success");
    assert!(
        response["data"].as_f64().unwrap() >= 0.4,
        "time-pos={response}"
    );

    send_command(
        &mut writer,
        json!({"command":["observe_property",200,"time-pos"],"request_id":20}),
    )
    .await;
    assert_eq!(wait_response(&mut reader, 20).await["error"], "success");
    send_command(
        &mut writer,
        json!({"command":["seek",999.0,"absolute"],"request_id":21}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 21).await["error"],
        "success"
    );
    let clamped = wait_time_pos_event(&mut reader, &mut events, |position| {
        (position - duration).abs() < 0.02
    })
    .await;
    assert!(clamped <= duration + 0.001);
    let end_file = wait_event_collecting(&mut reader, &mut events, "end-file").await;
    assert_eq!(end_file["reason"], "eof");
    send_command(
        &mut writer,
        json!({"command":["get_property","eof-reached"],"request_id":22}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 22).await["data"],
        true
    );

    send_command(
        &mut writer,
        json!({"command":["seek",duration - 0.001,"absolute"],"request_id":23}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 23).await["error"],
        "success"
    );
    send_command(
        &mut writer,
        json!({"command":["set_property","pause",false],"request_id":24}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 24).await["error"],
        "success"
    );
    let end_file = wait_event_collecting(&mut reader, &mut events, "end-file").await;
    assert_eq!(end_file["reason"], "eof");
    send_command(
        &mut writer,
        json!({"command":["get_property","eof-reached"],"request_id":25}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 25).await["data"],
        true
    );

    send_command(
        &mut writer,
        json!({"command":["loadfile",video_only.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":6}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 6).await["error"],
        "success"
    );
    wait_file_loaded(&mut reader, &mut events).await;
    send_command(
        &mut writer,
        json!({"command":["set_property","pause",false],"request_id":29}),
    )
    .await;
    assert_eq!(wait_response(&mut reader, 29).await["error"], "success");
    send_command(
        &mut writer,
        json!({"command":["get_property","time-pos"],"request_id":7}),
    )
    .await;
    let response = wait_response(&mut reader, 7).await;
    assert_eq!(response["error"], "success");
    assert!(response["data"].as_f64().unwrap() >= 0.0);

    send_command(
        &mut writer,
        json!({"command":["observe_property",201,"time-pos"],"request_id":30}),
    )
    .await;
    assert_eq!(wait_response(&mut reader, 30).await["error"], "success");
    let mut events = Vec::new();
    let first = wait_time_pos_event(&mut reader, &mut events, |_| true).await;
    let second = wait_time_pos_event(&mut reader, &mut events, |position| position > first).await;
    assert!(second > first, "first={first}, second={second}");
    let end_file = wait_event_collecting(&mut reader, &mut events, "end-file").await;
    assert_eq!(end_file["reason"], "eof");
    send_command(
        &mut writer,
        json!({"command":["get_property","eof-reached"],"request_id":31}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 31).await["data"],
        true
    );
    send_command(
        &mut writer,
        json!({"command":["get_property","pause"],"request_id":32}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 32).await["data"],
        true
    );

    send_command(
        &mut writer,
        json!({"command":["get_property","duration"],"request_id":33}),
    )
    .await;
    let response = wait_response_collecting(&mut reader, &mut events, 33).await;
    let video_duration = response["data"].as_f64().unwrap();
    send_command(
        &mut writer,
        json!({"command":["seek",video_duration - 0.001,"absolute"],"request_id":34}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 34).await["error"],
        "success"
    );
    send_command(
        &mut writer,
        json!({"command":["set_property","pause",false],"request_id":35}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 35).await["error"],
        "success"
    );
    let end_file = wait_event_collecting(&mut reader, &mut events, "end-file").await;
    assert_eq!(end_file["reason"], "eof");
    send_command(
        &mut writer,
        json!({"command":["get_property","eof-reached"],"request_id":36}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 36).await["data"],
        true
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":8})).await;
    assert_eq!(wait_response(&mut reader, 8).await["error"], "success");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn p2_ipc_001_video_params_and_absolute_seek_are_available_over_ipc() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("av.mp4");
    generate_mp4_av(&media);
    let video_only = temp.path().join("video-only.webm");
    generate_webm_video(&video_only);
    let endpoint = endpoint(temp.path());
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_ytb-player"))
            .arg("--idle=yes")
            .arg(format!("--input-ipc-server={}", endpoint.to_string_lossy()))
            .arg("--keep-open=yes")
            .env("YTB_PLAYER_AUDIO", "null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ytb-player を起動できること"),
    );
    let stream = connect_ipc(&endpoint).await;
    run_video_ipc_scenario(stream, &media, &video_only).await;
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.0.kill();
    panic!("quit 後も ytb-player が終了しません");
}
