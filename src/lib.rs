//! ytb-player ライブラリルート。
//! 3 層一方向依存（上位層 -> ドメイン層 -> 下位共有層）を維持する。

pub mod audio;
pub mod cli;
pub mod clock;
pub mod decode;
pub mod demux;
pub mod error;
pub mod ffmpeg;
pub mod hdr;
pub mod ipc;
pub mod model;
pub mod protocol;
pub mod render;
pub mod ringbuf;
pub mod session;
pub mod subtitle;
pub mod window;
pub mod ytdl;

/// 初期疎通確認用のバージョン文字列を返す。
pub fn engine_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::engine_version;

    #[test]
    fn version_is_non_empty() {
        assert!(!engine_version().is_empty());
    }
}
