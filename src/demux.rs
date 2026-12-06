use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ffmpeg::format::context::Input;
use ffmpeg::media::Type;
use ffmpeg_next as ffmpeg;

use crate::error::YtbError;
use crate::model::MediaInput;

/// FFmpeg の入力オプションを構築する。
/// HTTP ヘッダは signed URL と cookie を保護するためログへ出さず、AVOption へだけ渡す。
pub fn ffmpeg_input_options(input: &MediaInput) -> ffmpeg::Dictionary<'_> {
    let mut options = ffmpeg::Dictionary::new();
    if let Some(headers) = input.ffmpeg_headers_payload() {
        options.set("headers", &headers);
    }
    for (name, value) in &input.lavf_options {
        options.set(name, value);
    }
    options
}

/// ローカルファイルまたは HTTP 入力をヘッダ付きで開く。
pub fn open_media_input(input: &MediaInput) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_dictionary(&path, options)?)
}

/// キャンセル可能な入力オープン。ネットワーク待ちの decode スレッド停止に使う。
pub fn open_media_input_with_cancel(
    input: &MediaInput,
    cancel: Arc<AtomicBool>,
) -> Result<Input, YtbError> {
    ffmpeg::init()?;
    let options = ffmpeg_input_options(input);
    let path = PathBuf::from(&input.location);
    Ok(ffmpeg::format::input_with_interrupt_and_dictionary(
        &path,
        move || cancel.load(Ordering::Acquire),
        options,
    )?)
}

/// 入力を開き、最適な音声ストリームの index を返す。
pub fn open_audio_input(input: &MediaInput) -> Result<(Input, usize), YtbError> {
    let ictx = open_media_input(input)?;
    let stream_index = ictx
        .streams()
        .best(Type::Audio)
        .ok_or(ffmpeg::Error::StreamNotFound)?
        .index();
    Ok((ictx, stream_index))
}

/// 単一ファイルに音声ストリームと映像ストリームがあるかを返す。
pub fn probe_stream_types(path: &Path) -> Result<(bool, bool), YtbError> {
    probe_stream_types_input(&MediaInput::local(path))
}

/// 入力に音声ストリームと映像ストリームがあるかを返す。
pub fn probe_stream_types_input(input: &MediaInput) -> Result<(bool, bool), YtbError> {
    probe_stream_types_input_with_cancel(input, None)
}

/// キャンセル可能な入力オープンで音声ストリームと映像ストリームの有無を返す。
pub fn probe_stream_types_input_with_cancel(
    input: &MediaInput,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<(bool, bool), YtbError> {
    let ictx = match cancel {
        Some(cancel) => open_media_input_with_cancel(input, cancel)?,
        None => open_media_input(input)?,
    };
    let has_audio = ictx.streams().best(Type::Audio).is_some();
    let has_video = ictx.streams().best(Type::Video).is_some();
    Ok((has_audio, has_video))
}
