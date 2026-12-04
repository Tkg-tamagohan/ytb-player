use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::error::YtbError;
use crate::protocol::CommandRequest;
use crate::session::{PlayerSession, SessionEvent};

/// OS ごとの mpv 互換 IPC エンドポイントを返す。
/// Unix はソケットファイル、Windows は名前付きパイプ名を使う。
#[cfg(unix)]
pub fn ipc_endpoint(socket_dir: &Path, instance_id: u32) -> PathBuf {
    socket_dir.join(format!("ytb-player-{instance_id}.sock"))
}

/// Windows の名前付きパイプはファイルシステムへ実体を作らない。
/// アプリ多重起動での衝突を避けるため PID を入れる。
#[cfg(windows)]
pub fn ipc_endpoint(_socket_dir: &Path, instance_id: u32) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\ytb-player-{instance_id}-{}",
        std::process::id()
    ))
}

/// mpv 互換 JSON Lines IPC サーバーを実行する。
pub async fn run_ipc_server(endpoint: &Path, session: Arc<PlayerSession>) -> Result<(), YtbError> {
    #[cfg(unix)]
    {
        run_unix_server(endpoint, session).await
    }
    #[cfg(windows)]
    {
        run_windows_pipe_server(endpoint, session).await
    }
}

#[cfg(unix)]
async fn run_unix_server(endpoint: &Path, session: Arc<PlayerSession>) -> Result<(), YtbError> {
    let listener = tokio::net::UnixListener::bind(endpoint)?;
    let mut shutdown = session.shutdown_receiver();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let client_id = session.register_client();
                        tokio::spawn(handle_client(stream, Arc::clone(&session), client_id));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        if *shutdown.borrow() {
            break;
        }
    }
    let _ = std::fs::remove_file(endpoint);
    Ok(())
}

#[cfg(windows)]
async fn run_windows_pipe_server(
    endpoint: &Path,
    session: Arc<PlayerSession>,
) -> Result<(), YtbError> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe_name = endpoint.to_string_lossy().to_string();
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)?;
    let mut shutdown = session.shutdown_receiver();
    loop {
        tokio::select! {
            connected = server.connect() => {
                connected?;
                let connected_server = server;
                server = ServerOptions::new().create(&pipe_name)?;
                let client_id = session.register_client();
                tokio::spawn(handle_client(connected_server, Arc::clone(&session), client_id));
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        if *shutdown.borrow() {
            break;
        }
    }
    Ok(())
}

async fn handle_client<S>(stream: S, session: Arc<PlayerSession>, client_id: u64)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(tokio::sync::Mutex::new(writer));
    let mut lines = BufReader::new(reader).lines();
    let mut events = session.subscribe();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<CommandRequest>(&line) {
                            Ok(request) => {
                                let command_session = Arc::clone(&session);
                                let command_writer = Arc::clone(&writer);
                                tokio::spawn(async move {
                                    let execute_session = Arc::clone(&command_session);
                                    let outcome = match tokio::task::spawn_blocking(move || {
                                        execute_session.handle_command(client_id, request)
                                    })
                                    .await
                                    {
                                        Ok(outcome) => outcome,
                                        Err(_) => return,
                                    };
                                    {
                                        let mut writer = command_writer.lock().await;
                                        if write_response(&mut *writer, &outcome.response).await.is_err() {
                                            return;
                                        }
                                    }
                                    let shutdown = outcome.shutdown;
                                    for event in outcome.events {
                                        if !event_targets_client(&event, client_id) {
                                            command_session.emit_events(vec![event]);
                                            continue;
                                        }
                                        let mut writer = command_writer.lock().await;
                                        if write_event(&mut *writer, event_value(event)).await.is_err() {
                                            return;
                                        }
                                    }
                                    if shutdown {
                                        command_session.request_shutdown();
                                    }
                                });
                            }
                            Err(_) => {
                                let response = crate::protocol::CommandResponse::invalid_parameter(None);
                                let mut writer = writer.lock().await;
                                if write_response(&mut *writer, &response).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        if !event_targets_client(&event, client_id) {
                            continue;
                        }
                        let mut writer = writer.lock().await;
                        if write_event(&mut *writer, event_value(event)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    session.unregister_client(client_id);
}

fn event_targets_client(event: &SessionEvent, client_id: u64) -> bool {
    match event {
        SessionEvent::Broadcast(_) => true,
        SessionEvent::Targeted {
            client_id: target, ..
        } => *target == client_id,
    }
}

fn event_value(event: SessionEvent) -> Value {
    match event {
        SessionEvent::Broadcast(value) | SessionEvent::Targeted { value, .. } => value,
    }
}

async fn write_response<W>(
    writer: &mut W,
    response: &crate::protocol::CommandResponse,
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut encoded = serde_json::to_vec(response)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await
}

async fn write_event<W>(writer: &mut W, event: Value) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut encoded = serde_json::to_vec(&event)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await
}

#[cfg(all(test, windows))]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    #[tokio::test]
    async fn p0_pipe_001_windows_named_pipe_accepts_probe_then_real_client() {
        let pipe_name = format!(
            r"\\.\pipe\ytb-player-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut listening = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();

        let probe = tokio::spawn({
            let pipe_name = pipe_name.clone();
            async move { ClientOptions::new().open(pipe_name).unwrap() }
        });
        listening.connect().await.unwrap();
        let connected_probe = listening;
        listening = ServerOptions::new().create(&pipe_name).unwrap();
        drop(connected_probe);
        drop(probe.await.unwrap());

        let client_task = tokio::spawn({
            let pipe_name = pipe_name.clone();
            async move {
                let mut client = BufReader::new(ClientOptions::new().open(pipe_name).unwrap());
                client
                    .write_all(br#"{"command":["get_property","mpv-version"],"request_id":1}"#)
                    .await
                    .unwrap();
                client.write_all(b"\n").await.unwrap();
                let mut response = String::new();
                client.read_line(&mut response).await.unwrap();
                response
            }
        });

        listening.connect().await.unwrap();
        let mut server = BufReader::new(listening);
        let mut request = String::new();
        server.read_line(&mut request).await.unwrap();
        assert_eq!(
            request.trim_end_matches(['\r', '\n']),
            r#"{"command":["get_property","mpv-version"],"request_id":1}"#
        );
        server
            .write_all(
                br#"{"data":"ytb-player 0.1.0","error":"success","request_id":1}
"#,
            )
            .await
            .unwrap();
        let response = client_task.await.unwrap();
        assert!(response.contains(r#""error":"success""#));
    }
}
