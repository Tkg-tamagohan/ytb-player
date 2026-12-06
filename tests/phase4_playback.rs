use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use ytb_player::ffmpeg::VideoPlaybackHandle;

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

/// GOP 間隔を長く取り、逆コマ送りで遡及再デコードが必要な素材を作る。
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
            "-g",
            "12",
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

/// 音声が映像より短い素材（映像 1.2s / 音声 1.0s）。
/// ab-loop-b に duration（1.2）を設定してもループするかの検証用。
fn generate_mp4_short_audio(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.0",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "12",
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

fn wait_until(mut condition: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("{message}");
}

fn endpoint(temp: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        temp.join("ytb-player-phase4-test.sock")
    }
    #[cfg(windows)]
    {
        let _ = temp;
        PathBuf::from(format!(
            r"\\.\pipe\ytb-player-phase4-test-{}-{}",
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

async fn wait_response_collecting<R>(
    reader: &mut R,
    events: &mut Vec<Value>,
    request_id: u64,
) -> Value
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
    if let Some(index) = events
        .iter()
        .position(|value| value.get("event").and_then(Value::as_str) == Some("file-loaded"))
    {
        events.remove(index);
        return;
    }
    for _ in 0..100 {
        let value = read_json_line(reader, events).await;
        if value.get("event").and_then(Value::as_str) == Some("file-loaded") {
            if let Some(index) = events.iter().rposition(|event| {
                event.get("event").and_then(Value::as_str) == Some("file-loaded")
            }) {
                events.remove(index);
            }
            return;
        }
    }
    panic!("file-loaded event がありません");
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
    let response = wait_response_collecting(reader, events, request_id).await;
    assert_eq!(
        response["error"], "success",
        "{name} の取得に失敗: {response}"
    );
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
    let response = wait_response_collecting(reader, events, request_id).await;
    assert_eq!(
        response["error"], "success",
        "{name} の設定に失敗: {response}"
    );
}

// ---------------------------------------------------------------------------
// デコード層: 精密シークの先頭フレーム精度と逆コマ送りのキャッシュ / 再デコード
// ---------------------------------------------------------------------------

#[test]
fn p4_seek_001_first_frame_after_precise_seek_is_within_one_frame_interval() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    // 10fps なので 1 フレーム期間は 0.1 秒。
    let interval = 0.1;
    for target in [0.15, 0.45, 0.83] {
        let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
        let shared = playback.shared();
        wait_until(
            || shared.queue_len() > 0,
            "初期フレームが decode されません",
        );
        playback.seek(target);
        wait_until(
            || shared.queue_len() > 0,
            "シーク後のフレームが decode されません",
        );
        let frame = shared
            .take_due_frame(target)
            .expect("シーク直後の表示フレームがあること");
        // 表示フレーム選択は ±0.5 フレームの最近傍丸めを含むため、
        // 完了条件「誤差 1 フレーム期間以内」を絶対値で検証する。
        let error = (target - frame.pts_seconds).abs();
        assert!(
            error < interval + 1e-6,
            "target={target}, pts={}, error={error}",
            frame.pts_seconds
        );
        playback.stop();
    }
}

#[test]
fn p4_bstep_001_decoded_frames_are_cached_and_lookup_hits_recent_positions() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.cache_len() >= 4,
        "フレームキャッシュに蓄積されません",
    );
    let hit = shared
        .cache_lookup(0.3, 0.05)
        .expect("0.3 秒付近のキャッシュが命中すること");
    assert!(
        (hit.pts_seconds - 0.3).abs() <= 0.1,
        "pts={}",
        hit.pts_seconds
    );
    playback.stop();
}

#[test]
fn p4_bstep_002_backward_step_outside_cache_redecodes_from_gop_boundary() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    // 末尾へシークしたあとキャッシュを消し、先頭側へ戻る。
    // キャッシュに無い位置なので GOP 遡及再デコードだけが正解フレームを供給できる。
    let playback = VideoPlaybackHandle::start(&input, 0.9).unwrap();
    let shared = playback.shared();
    wait_until(
        || shared.queue_len() > 0,
        "末尾側フレームが decode されません",
    );
    playback.seek(0.1);
    wait_until(
        || shared.queue_len() > 0,
        "逆方向シーク後のフレームがありません",
    );
    let frame = shared
        .take_due_frame(0.1)
        .expect("逆方向シーク直後の表示フレームがあること");
    let error = (0.1 - frame.pts_seconds).abs();
    assert!(
        error < 0.1 + 1e-6,
        "pts={}, error={error}",
        frame.pts_seconds
    );
    playback.stop();
}

#[test]
fn p4_bstep_003_cache_is_cleared_on_seek_so_stale_frames_are_never_shown() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("av.mp4");
    generate_mp4_av(&input);
    let playback = VideoPlaybackHandle::start(&input, 0.0).unwrap();
    let shared = playback.shared();
    wait_until(|| shared.cache_len() >= 2, "キャッシュに蓄積されません");
    playback.seek(0.8);
    // シーク直後はキャッシュが空。デコードスレッドの再投入と競合しうるため
    // 「0.8 より前のフレームがキャッシュへ残っていない」ことを確認する。
    std::thread::sleep(Duration::from_millis(30));
    let stale = shared.cache_lookup(0.3, 0.2);
    if let Some(frame) = stale {
        assert!(
            frame.pts_seconds >= 0.7,
            "シーク前の古いフレームが残っています: pts={}",
            frame.pts_seconds
        );
    }
    playback.stop();
}

// ---------------------------------------------------------------------------
// IPC 層: 無音コマ送り / 倍速 / A-B ループ
// ---------------------------------------------------------------------------

async fn run_phase4_ipc_scenario<S>(stream: S, media: &Path)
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

    // --- speed プロパティのクランプ (0.1〜16) ---
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        10,
        "speed",
        json!(100.0),
    )
    .await;
    let speed = get_property(&mut reader, &mut writer, &mut events, 11, "speed").await;
    assert_eq!(speed.as_f64().unwrap(), 16.0, "上限クランプされていない");
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        12,
        "speed",
        json!(0.001),
    )
    .await;
    let speed = get_property(&mut reader, &mut writer, &mut events, 13, "speed").await;
    assert_eq!(speed.as_f64().unwrap(), 0.1, "下限クランプされていない");
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        14,
        "speed",
        json!(1.0),
    )
    .await;

    // --- 無音コマ送り: pause 中に前後へ動き、音声は再生されず pause が維持される ---
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        20,
        "pause",
        json!(true),
    )
    .await;
    send_command(
        &mut writer,
        json!({"command":["seek",0.5,"absolute"],"request_id":21}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 21).await["error"],
        "success"
    );
    let before = get_property(&mut reader, &mut writer, &mut events, 22, "time-pos")
        .await
        .as_f64()
        .unwrap();

    send_command(
        &mut writer,
        json!({"command":["frame-step"],"request_id":23}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 23).await["error"],
        "success"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let forward = get_property(&mut reader, &mut writer, &mut events, 24, "time-pos")
        .await
        .as_f64()
        .unwrap();
    assert!(
        forward > before,
        "frame-step で位置が進んでいない: before={before}, after={forward}"
    );
    assert!(
        (forward - before - 0.1).abs() < 0.15,
        "1 フレーム幅から外れている: before={before}, after={forward}"
    );
    let paused = get_property(&mut reader, &mut writer, &mut events, 25, "pause").await;
    assert_eq!(paused, true, "frame-step 後も pause が維持されていない");

    // 逆コマ送りは位置が戻ること。
    send_command(
        &mut writer,
        json!({"command":["frame-back-step"],"request_id":26}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 26).await["error"],
        "success"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let backward = get_property(&mut reader, &mut writer, &mut events, 27, "time-pos")
        .await
        .as_f64()
        .unwrap();
    assert!(
        backward < forward,
        "frame-back-step で位置が戻っていない: forward={forward}, backward={backward}"
    );

    // script-message 経由でも同等に動くこと。
    send_command(
        &mut writer,
        json!({"command":["script-message","yb_frame_step"],"request_id":28}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 28).await["error"],
        "success"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let scripted = get_property(&mut reader, &mut writer, &mut events, 29, "time-pos")
        .await
        .as_f64()
        .unwrap();
    assert!(
        scripted > backward,
        "yb_frame_step で位置が進んでいない: backward={backward}, scripted={scripted}"
    );
    let paused = get_property(&mut reader, &mut writer, &mut events, 30, "pause").await;
    assert_eq!(paused, true, "コマ送り後も pause が維持されていない");

    // --- A-B ループ: 終端で A へ戻り、動画切替で引き継がれない ---
    send_command(
        &mut writer,
        json!({"command":["seek",0.0,"absolute"],"request_id":40}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 40).await["error"],
        "success"
    );
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        41,
        "ab-loop-a",
        json!(0.1),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        42,
        "ab-loop-b",
        json!(0.4),
    )
    .await;
    let loop_a = get_property(&mut reader, &mut writer, &mut events, 43, "ab-loop-a").await;
    assert_eq!(loop_a.as_f64().unwrap(), 0.1);
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        44,
        "pause",
        json!(false),
    )
    .await;

    // B 通過後に A 付近へ戻る time-pos を観測する。
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut looped = false;
    let mut saw_b = false;
    while Instant::now() < deadline {
        let position = get_property(&mut reader, &mut writer, &mut events, 1000, "time-pos")
            .await
            .as_f64()
            .unwrap_or(0.0);
        if position >= 0.38 {
            saw_b = true;
        } else if saw_b && position < 0.3 {
            looped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(looped, "A-B ループで A 地点へ戻りませんでした");

    // 動画切替でループが引き継がれないこと。
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        50,
        "pause",
        json!(true),
    )
    .await;
    send_command(
        &mut writer,
        json!({"command":["loadfile",media.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":51}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 51).await["error"],
        "success"
    );
    wait_file_loaded(&mut reader, &mut events).await;
    let loop_a = get_property(&mut reader, &mut writer, &mut events, 52, "ab-loop-a").await;
    assert_eq!(
        loop_a.as_str().unwrap_or_default(),
        "no",
        "loadfile 後に ab-loop-a が残っています: {loop_a}"
    );
    let loop_b = get_property(&mut reader, &mut writer, &mut events, 53, "ab-loop-b").await;
    assert_eq!(
        loop_b.as_str().unwrap_or_default(),
        "no",
        "loadfile 後に ab-loop-b が残っています: {loop_b}"
    );

    // ab-loop-a を数値でセットして "no" で消せること。
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        54,
        "ab-loop-a",
        json!(0.2),
    )
    .await;
    let loop_a = get_property(&mut reader, &mut writer, &mut events, 55, "ab-loop-a").await;
    assert_eq!(loop_a.as_f64().unwrap(), 0.2);
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        56,
        "ab-loop-a",
        json!("no"),
    )
    .await;
    let loop_a = get_property(&mut reader, &mut writer, &mut events, 57, "ab-loop-a").await;
    assert_eq!(loop_a.as_str().unwrap_or_default(), "no");

    // --- 回帰: 一時停止したまま B 以降へシークしてもループで上書きしない ---
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        59,
        "pause",
        json!(true),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        60,
        "ab-loop-a",
        json!(0.1),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        61,
        "ab-loop-b",
        json!(0.4),
    )
    .await;
    send_command(
        &mut writer,
        json!({"command":["seek",0.8,"absolute"],"request_id":62}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 62).await["error"],
        "success"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let paused_pos = get_property(&mut reader, &mut writer, &mut events, 63, "time-pos")
        .await
        .as_f64()
        .unwrap();
    assert!(
        paused_pos >= 0.75,
        "pause 中のシークがループで上書きされた: pos={paused_pos}"
    );
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        64,
        "ab-loop-a",
        json!("no"),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        65,
        "ab-loop-b",
        json!("no"),
    )
    .await;

    // --- 回帰: EOF 後の逆コマ送りは表示中フレームから 1 コマ戻る ---
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        70,
        "pause",
        json!(false),
    )
    .await;
    send_command(
        &mut writer,
        json!({"command":["seek",1.1,"absolute"],"request_id":71}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 71).await["error"],
        "success"
    );
    // EOF へ達するまで待つ（keep-open で pause=true になる）。
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let eof = get_property(&mut reader, &mut writer, &mut events, 1000, "eof-reached").await;
        if eof == true {
            break;
        }
        assert!(Instant::now() < deadline, "EOF に到達しませんでした");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    send_command(
        &mut writer,
        json!({"command":["frame-back-step"],"request_id":72}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 72).await["error"],
        "success"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stepped = get_property(&mut reader, &mut writer, &mut events, 73, "time-pos")
        .await
        .as_f64()
        .unwrap();
    // 最終フレーム pts(≈1.1) の 1 コマ前なので 1.0 付近。
    // 終端起点のままだと 1.1 へ落ちて表示が変わらない回帰だった。
    assert!(
        (stepped - 1.0).abs() < 0.05,
        "EOF 後の逆コマ送りが表示コマ起点になっていない: pos={stepped}"
    );

    // --- 回帰: ab-loop-b == duration の音声付き入力でも EOF で止まらずループする ---
    send_command(
        &mut writer,
        json!({"command":["loadfile",media.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":80}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 80).await["error"],
        "success"
    );
    wait_file_loaded(&mut reader, &mut events).await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        81,
        "ab-loop-a",
        json!(0.1),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        82,
        "ab-loop-b",
        json!(1.2),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        83,
        "pause",
        json!(false),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_high = false;
    let mut looped_at_end = false;
    let mut eof_seen = false;
    while Instant::now() < deadline {
        let position = get_property(&mut reader, &mut writer, &mut events, 1000, "time-pos")
            .await
            .as_f64()
            .unwrap_or(0.0);
        let eof = get_property(&mut reader, &mut writer, &mut events, 1000, "eof-reached").await;
        if eof == true {
            eof_seen = true;
        }
        if position >= 1.1 {
            saw_high = true;
        } else if saw_high && position < 0.5 {
            looped_at_end = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!eof_seen, "ループ終端で eof-reached=true が出ました");
    assert!(
        looped_at_end,
        "ab-loop-b == duration でループしませんでした"
    );

    // --- 回帰: 音声が映像より短い素材で ab-loop-b == duration でもループする ---
    let short_dir = tempfile::tempdir().unwrap();
    let short_audio = short_dir.path().join("short_audio.mp4");
    generate_mp4_short_audio(&short_audio);
    send_command(
        &mut writer,
        json!({"command":["loadfile",short_audio.to_string_lossy(),"replace",-1,{"start":"0"}],"request_id":95}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 95).await["error"],
        "success"
    );
    wait_file_loaded(&mut reader, &mut events).await;
    let duration = get_property(&mut reader, &mut writer, &mut events, 1000, "duration")
        .await
        .as_f64()
        .expect("duration");
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        96,
        "ab-loop-a",
        json!(0.1),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        97,
        "ab-loop-b",
        json!(duration),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        98,
        "pause",
        json!(false),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_high = false;
    let mut looped_short = false;
    let mut eof_seen = false;
    while Instant::now() < deadline {
        let position = get_property(&mut reader, &mut writer, &mut events, 1000, "time-pos")
            .await
            .as_f64()
            .unwrap_or(0.0);
        let eof = get_property(&mut reader, &mut writer, &mut events, 1000, "eof-reached").await;
        if eof == true {
            eof_seen = true;
        }
        // 音声は duration より短く終端へ達するため、音声終端（約 1.0s）を
        // 超えられる閾値で高位到達を判定する。
        if position >= duration - 0.25 {
            saw_high = true;
        } else if saw_high && position < 0.5 {
            looped_short = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!eof_seen, "短い音声の終端で eof-reached=true が出ました");
    assert!(looped_short, "音声が短い素材でループしませんでした");
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        210,
        "ab-loop-a",
        json!("no"),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        211,
        "ab-loop-b",
        json!("no"),
    )
    .await;

    // --- 回帰: 連続した逆コマ送りが 1 コマずつ戻る ---
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        200,
        "ab-loop-a",
        json!("no"),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        201,
        "ab-loop-b",
        json!("no"),
    )
    .await;
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        202,
        "pause",
        json!(true),
    )
    .await;
    send_command(
        &mut writer,
        json!({"command":["seek",0.8,"absolute"],"request_id":84}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 84).await["error"],
        "success"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut positions = Vec::new();
    for request_id in 85..87 {
        send_command(
            &mut writer,
            json!({"command":["frame-back-step"],"request_id":request_id}),
        )
        .await;
        assert_eq!(
            wait_response_collecting(&mut reader, &mut events, request_id).await["error"],
            "success"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        positions.push(
            get_property(&mut reader, &mut writer, &mut events, 1000, "time-pos")
                .await
                .as_f64()
                .unwrap(),
        );
    }
    assert!(
        (positions[0] - 0.7).abs() < 0.15,
        "1 回目の逆コマ送り位置が不正: {positions:?}"
    );
    assert!(
        (positions[1] - 0.6).abs() < 0.15,
        "2 回目の逆コマ送りがさらに 1 コマ戻っていない: {positions:?}"
    );

    // --- 回帰: speed クランプ時の通知値が実状態と一致する ---
    send_command(
        &mut writer,
        json!({"command":["observe_property",300,"speed"],"request_id":90}),
    )
    .await;
    assert_eq!(
        wait_response_collecting(&mut reader, &mut events, 90).await["error"],
        "success"
    );
    // シナリオ前半の speed 変更通知が残っている可能性があるため、
    // クランプ後の値 16.0 を持つ通知だけを探す。
    set_property(
        &mut reader,
        &mut writer,
        &mut events,
        91,
        "speed",
        json!(100.0),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(3);
    let is_speed_change = |value: &Value| {
        value.get("event").and_then(Value::as_str) == Some("property-change")
            && value.get("name").and_then(Value::as_str) == Some("speed")
    };
    let mut notified = None;
    while Instant::now() < deadline {
        if let Some(index) = events.iter().position(is_speed_change) {
            let value = events.remove(index);
            notified = value.get("data").and_then(Value::as_f64);
            if notified == Some(16.0) {
                break;
            }
            continue;
        }
        let value = read_json_line(&mut reader, &mut events).await;
        if is_speed_change(&value) {
            notified = value.get("data").and_then(Value::as_f64);
            if notified == Some(16.0) {
                break;
            }
        }
    }
    assert_eq!(
        notified,
        Some(16.0),
        "通知値がクランプ後の実状態でない: {notified:?}"
    );

    send_command(&mut writer, json!({"command":["quit"],"request_id":99})).await;
    assert_eq!(wait_response(&mut reader, 99).await["error"], "success");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn p4_ipc_001_frame_step_speed_and_ab_loop_are_mpv_compatible_over_ipc() {
    let _playback_lock = PLAYBACK_TEST_LOCK.lock().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("av.mp4");
    generate_mp4_av(&media);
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
    run_phase4_ipc_scenario(stream, &media).await;
    for _ in 0..100 {
        if let Ok(Some(_)) = child.0.try_wait() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = child.0.kill();
    panic!("quit 後も ytb-player が終了しません");
}
