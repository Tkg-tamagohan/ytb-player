use std::path::{Path, PathBuf};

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
