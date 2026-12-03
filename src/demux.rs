use std::path::Path;

use ffmpeg::format::context::Input;
use ffmpeg::media::Type;
use ffmpeg_next as ffmpeg;

use crate::error::YtbError;

/// 単一ファイル入力を開き、最適な音声ストリームの index を返す。
pub fn open_audio_input(path: &Path) -> Result<(Input, usize), YtbError> {
    ffmpeg::init()?;
    let ictx = ffmpeg::format::input(path)?;
    let stream_index = ictx
        .streams()
        .best(Type::Audio)
        .ok_or(ffmpeg::Error::StreamNotFound)?
        .index();
    Ok((ictx, stream_index))
}
