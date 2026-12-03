use std::path::Path;

use ffmpeg::format::Pixel;
use ffmpeg::media::Type;
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use crate::error::YtbError;
use crate::model::Yuv420Frame;

/// 入力ファイルから最初の映像フレームを YUV420P として取り出す。
/// Phase 0 では生成テスト映像で使う 8bit YUV420P だけを対象にする。
pub fn decode_first_yuv420_frame(path: &Path) -> Result<Yuv420Frame, YtbError> {
    ffmpeg::init()?;
    let mut ictx = ffmpeg::format::input(path)?;
    let input = ictx
        .streams()
        .best(Type::Video)
        .ok_or(ffmpeg::Error::StreamNotFound)?;
    let video_stream_index = input.index();
    let context_decoder = ffmpeg::codec::context::Context::from_parameters(input.parameters())?;
    let mut decoder = context_decoder.decoder().video()?;

    for (stream, packet) in ictx.packets() {
        if stream.index() != video_stream_index {
            continue;
        }
        decoder.send_packet(&packet)?;
        if let Some(frame) = receive_first_frame(&mut decoder)? {
            return frame_from_video(&frame);
        }
    }
    decoder.send_eof()?;
    if let Some(frame) = receive_first_frame(&mut decoder)? {
        return frame_from_video(&frame);
    }
    Err(YtbError::Ffmpeg(format!(
        "映像フレームを取得できませんでした: {}",
        path.display()
    )))
}

fn receive_first_frame(decoder: &mut ffmpeg::decoder::Video) -> Result<Option<Video>, YtbError> {
    let mut decoded = Video::empty();
    match decoder.receive_frame(&mut decoded) {
        Ok(()) => Ok(Some(decoded)),
        Err(ffmpeg::Error::Eof) => Ok(None),
        Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn frame_from_video(frame: &Video) -> Result<Yuv420Frame, YtbError> {
    if frame.format() != Pixel::YUV420P {
        return Err(YtbError::UnsupportedPixelFormat(format!(
            "{:?}（Phase 0 は YUV420P のみ対象）",
            frame.format()
        )));
    }
    let width = frame.width();
    let height = frame.height();
    let result = Yuv420Frame {
        width,
        height,
        y: copy_plane(frame, 0, width, height),
        u: copy_plane(frame, 1, width.div_ceil(2), height.div_ceil(2)),
        v: copy_plane(frame, 2, width.div_ceil(2), height.div_ceil(2)),
    };
    result.validate()?;
    Ok(result)
}

fn copy_plane(frame: &Video, plane: usize, width: u32, height: u32) -> Vec<u8> {
    let stride = frame.stride(plane);
    let row_len = width as usize;
    let mut output = Vec::with_capacity(row_len * height as usize);
    let data = frame.data(plane);
    for row in 0..height as usize {
        let start = row * stride;
        output.extend_from_slice(&data[start..start + row_len]);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_plane_removes_stride_padding() {
        let mut frame = Video::new(Pixel::YUV420P, 4, 2);
        assert!(frame.stride(0) >= 4);
        let stride = frame.stride(0);
        let mut padded = vec![0_u8; stride * 2];
        padded[..4].copy_from_slice(&[1, 2, 3, 4]);
        padded[stride..stride + 4].copy_from_slice(&[5, 6, 7, 8]);
        frame.data_mut(0)[..padded.len()].copy_from_slice(&padded);
        assert_eq!(copy_plane(&frame, 0, 4, 2), vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
