use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::error::YtbError;
use crate::protocol::CommandRequest;
use crate::session::{PlayerSession, SessionEvent};

pub const MAX_IPC_LINE_BYTES: usize = 256 * 1024;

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
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600))?;
    }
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

enum IpcOutbound {
    Message(Value),
    Shutdown,
}

async fn handle_client<S>(stream: S, session: Arc<PlayerSession>, client_id: u64)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let (outbound_tx, mut outbound_rx) = tokio::sync::mpsc::channel::<IpcOutbound>(256);
    let writer_session = Arc::clone(&session);
    tokio::spawn(async move {
        while let Some(value) = outbound_rx.recv().await {
            match value {
                IpcOutbound::Message(value) => {
                    if write_event(&mut writer, value).await.is_err() {
                        outbound_rx.close();
                        let mut shutdown_requested = false;
                        while let Some(value) = outbound_rx.recv().await {
                            shutdown_requested |= matches!(value, IpcOutbound::Shutdown);
                        }
                        if shutdown_requested {
                            writer_session.request_shutdown();
                        }
                        break;
                    }
                }
                IpcOutbound::Shutdown => writer_session.request_shutdown(),
            }
        }
    });
    let (command_tx, mut command_rx) =
        tokio::sync::mpsc::channel::<Result<CommandRequest, ()>>(256);
    {
        let worker_session = Arc::clone(&session);
        let worker_outbound = outbound_tx.clone();
        tokio::spawn(async move {
            while let Some(request) = command_rx.recv().await {
                let is_screenshot = request
                    .as_ref()
                    .ok()
                    .and_then(|request| request.command.first())
                    .and_then(Value::as_str)
                    == Some("screenshot-to-file");
                if is_screenshot {
                    let session = Arc::clone(&worker_session);
                    let outbound = worker_outbound.clone();
                    tokio::spawn(async move {
                        let blocking_session = Arc::clone(&session);
                        let outcome = tokio::task::spawn_blocking(move || {
                            compute_client_command(blocking_session, client_id, request)
                        })
                        .await;
                        if let Ok(outcome) = outcome {
                            dispatch_command_outcome(session, client_id, outcome, outbound).await;
                        }
                    });
                } else {
                    let session = Arc::clone(&worker_session);
                    let outcome = tokio::task::spawn_blocking(move || {
                        compute_client_command(session, client_id, request)
                    })
                    .await;
                    if let Ok(outcome) = outcome {
                        dispatch_command_outcome(
                            Arc::clone(&worker_session),
                            client_id,
                            outcome,
                            worker_outbound.clone(),
                        )
                        .await;
                    }
                }
            }
        });
    }
    let mut lines = BufReader::new(reader);
    let mut pending_line = Vec::new();
    let mut events = session.subscribe();
    loop {
        tokio::select! {
            line = read_bounded_line(&mut lines, &mut pending_line) => {
                match line {
                    Ok(Some(BoundedLine::Line(line))) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        let request = serde_json::from_str::<CommandRequest>(&line).map_err(|_| ());
                        let inline = request
                            .as_ref()
                            .ok()
                            .is_some_and(is_inline_control_command);
                        if inline || request.is_err() {
                            let outcome = compute_client_command(
                                Arc::clone(&session),
                                client_id,
                                request,
                            );
                            dispatch_command_outcome(
                                Arc::clone(&session),
                                client_id,
                                outcome,
                                outbound_tx.clone(),
                            )
                            .await;
                        } else if command_tx.send(request).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(BoundedLine::TooLong)) => break,
                    Ok(None) | Err(_) => break,
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        if event_targets_client(&event, client_id)
                            && outbound_tx
                                .send(IpcOutbound::Message(event_value(event)))
                                .await
                                .is_err()
                        {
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

enum BoundedLine {
    Line(String),
    TooLong,
}

async fn read_bounded_line<R>(
    reader: &mut R,
    pending: &mut Vec<u8>,
) -> std::io::Result<Option<BoundedLine>>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let (chunk, has_newline) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if pending.is_empty() {
                    return Ok(None);
                }
                let bytes = std::mem::take(pending);
                return Ok(Some(BoundedLine::Line(
                    String::from_utf8_lossy(&bytes).into_owned(),
                )));
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let end = newline.map_or(available.len(), |position| position + 1);
            (available[..end].to_vec(), newline.is_some())
        };
        if pending.len() + chunk.len() > MAX_IPC_LINE_BYTES {
            return Ok(Some(BoundedLine::TooLong));
        }
        let consumed = chunk.len();
        pending.extend_from_slice(&chunk);
        reader.consume(consumed);
        if has_newline {
            let mut bytes = std::mem::take(pending);
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            return Ok(Some(BoundedLine::Line(
                String::from_utf8_lossy(&bytes).into_owned(),
            )));
        }
    }
}

fn is_inline_control_command(request: &CommandRequest) -> bool {
    matches!(
        request.command.first().and_then(Value::as_str),
        Some("get_property" | "observe_property" | "unobserve_property" | "request_log_messages")
    )
}

fn compute_client_command(
    session: Arc<PlayerSession>,
    client_id: u64,
    request: Result<CommandRequest, ()>,
) -> crate::session::CommandOutcome {
    match request {
        Ok(request) => session.handle_command(client_id, request),
        Err(()) => crate::session::CommandOutcome {
            response: crate::protocol::CommandResponse::invalid_parameter(None),
            events: Vec::new(),
            shutdown: false,
        },
    }
}

async fn dispatch_command_outcome(
    session: Arc<PlayerSession>,
    client_id: u64,
    outcome: crate::session::CommandOutcome,
    outbound: tokio::sync::mpsc::Sender<IpcOutbound>,
) {
    let mut client_connected = outbound
        .send(IpcOutbound::Message(
            serde_json::to_value(&outcome.response).expect("コマンド応答は JSON 化できる"),
        ))
        .await
        .is_ok();
    let shutdown = outcome.shutdown;
    for event in outcome.events {
        if !event_targets_client(&event, client_id) {
            session.emit_events(vec![event]);
            continue;
        }
        if client_connected
            && outbound
                .send(IpcOutbound::Message(event_value(event)))
                .await
                .is_err()
        {
            client_connected = false;
        }
    }
    if shutdown && (!client_connected || outbound.send(IpcOutbound::Shutdown).await.is_err()) {
        session.request_shutdown();
    }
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
