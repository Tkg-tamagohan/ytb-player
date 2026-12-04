use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ytb_player::decode::StreamingAudioDecodeHandle;
use ytb_player::demux::open_media_input;
use ytb_player::model::{AudioSpec, MediaInput};

static HTTP_FFMPEG_TEST_MUTEX: Mutex<()> = Mutex::new(());

struct HttpServer {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl HttpServer {
    fn start(body: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let join = std::thread::spawn({
            let requests = Arc::clone(&requests);
            let stop = Arc::clone(&stop);
            move || {
                while !stop.load(Ordering::Acquire) {
                    let Ok((stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    };
                    let body = body.clone();
                    let requests = Arc::clone(&requests);
                    std::thread::spawn(move || handle_http_connection(stream, body, requests));
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/audio.wav"),
            requests,
            stop,
            join: Some(join),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("http request log poisoned")
            .clone()
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn handle_http_connection(
    mut stream: std::net::TcpStream,
    body: Vec<u8>,
    requests: Arc<Mutex<Vec<String>>>,
) {
    stream
        .set_read_timeout(Some(Duration::from_millis(300)))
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
    let header_text = String::from_utf8_lossy(&request).to_string();
    requests
        .lock()
        .expect("http request log poisoned")
        .push(header_text.clone());
    let (status, start, end) = range_response(&header_text, body.len());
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
        "Content-Type: audio/wav".to_string(),
        "Accept-Ranges: bytes".to_string(),
        "Connection: close".to_string(),
    ] {
        response.extend_from_slice(line.as_bytes());
        response.extend_from_slice(&[13, 10]);
    }
    if status.starts_with("206") {
        response.extend_from_slice(
            format!("Content-Range: bytes {start}-{end}/{}", body.len()).as_bytes(),
        );
        response.extend_from_slice(&[13, 10]);
    }
    response.extend_from_slice(&[13, 10]);
    response.extend_from_slice(part);
    let _ = stream.write_all(&response);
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

fn wav_bytes() -> Vec<u8> {
    let sample_rate = 48_000_u32;
    let frames = 9_600_u32;
    let data_size = frames * 2;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_size.to_le_bytes());
    for index in 0..frames {
        let sample = ((index % 128) as i16 - 64) * 100;
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

fn wait_until(mut condition: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("{message}");
}

#[test]
fn p3_http_002_ffmpeg_receives_ytdl_headers_on_streaming_audio_input() {
    let _serial = HTTP_FFMPEG_TEST_MUTEX
        .lock()
        .expect("http test mutex poisoned");
    let server = HttpServer::start(wav_bytes());
    let headers = BTreeMap::from([
        ("User-Agent".to_string(), "ytb-player-test".to_string()),
        ("X-YTB-Test".to_string(), "phase3".to_string()),
    ]);
    let input = MediaInput::remote(server.url.clone(), headers, BTreeMap::new());
    let handle = match StreamingAudioDecodeHandle::start(input, AudioSpec::null_default(), 0.0) {
        Ok(handle) => handle,
        Err(error) => panic!("open failed: {error}; requests={:?}", server.requests()),
    };
    let buffer = handle.buffer();
    wait_until(
        || buffer.produced_frames() > 100 || buffer.error().is_some(),
        "HTTP 音声入力から PCM が decode されません",
    );
    assert_eq!(buffer.error(), None);
    handle.stop();
    let requests = server.requests();
    assert!(!requests.is_empty());
    assert!(
        requests.iter().any(|request| request
            .lines()
            .any(|line| line.eq_ignore_ascii_case("X-YTB-Test: phase3"))),
        "requests={requests:?}"
    );
    assert!(
        requests.iter().any(|request| request
            .lines()
            .any(|line| line.eq_ignore_ascii_case("User-Agent: ytb-player-test"))),
        "requests={requests:?}"
    );
}

#[test]
fn p3_retry_003_ffmpeg_http_403_is_classified_for_reresolution() {
    let _serial = HTTP_FFMPEG_TEST_MUTEX
        .lock()
        .expect("http test mutex poisoned");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let join = std::thread::spawn({
        let requests = Arc::clone(&requests);
        move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                while request.len() < 8192 {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(count) => {
                            request.extend_from_slice(&chunk[..count]);
                            if request.windows(4).any(|part| part == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                requests
                    .lock()
                    .expect("http request log poisoned")
                    .push(String::from_utf8_lossy(&request).to_string());
                let _ = stream.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });
    let input = MediaInput::remote(
        format!("http://127.0.0.1:{port}/expired/audio.wav"),
        BTreeMap::from([("X-YTB-Test".to_string(), "forbidden".to_string())]),
        BTreeMap::new(),
    );
    let error = match open_media_input(&input) {
        Ok(_) => panic!("403 入力は失敗すること"),
        Err(error) => error,
    };
    assert!(
        error.is_http_forbidden(),
        "403 として再解決判定できないエラーです: {error}"
    );
    drop(error);
    let _ = join.join();
}
