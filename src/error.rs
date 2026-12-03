use thiserror::Error;

/// Phase 0 で使う共通エラー。
#[derive(Debug, Error)]
pub enum YtbError {
    #[error("FFmpeg 処理に失敗しました: {0}")]
    Ffmpeg(String),
    #[error("wgpu 描画に失敗しました: {0}")]
    Render(String),
    #[error("入出力に失敗しました: {0}")]
    Io(#[from] std::io::Error),
    #[error("対応していないピクセル形式です: {0}")]
    UnsupportedPixelFormat(String),
    #[error("入力が不正です: {0}")]
    InvalidInput(String),
}

impl From<ffmpeg_next::Error> for YtbError {
    fn from(value: ffmpeg_next::Error) -> Self {
        Self::Ffmpeg(value.to_string())
    }
}
