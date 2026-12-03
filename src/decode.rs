use std::path::Path;

use ffmpeg::format::sample::{Sample, Type as SampleType};
use ffmpeg::util::frame::Audio;
use ffmpeg::ChannelLayout;
use ffmpeg_next as ffmpeg;

use crate::demux::open_audio_input;
use crate::error::YtbError;
use crate::model::{AudioSpec, AudioTrack};

/// 単一ファイル入力の音声ストリームを demux/decode し、出力形式へ resample する。
/// Phase 1 はメモリ上のインターリーブ PCM へ正規化する最小実装とする。
pub fn decode_audio_file(path: &Path, output_spec: AudioSpec) -> Result<AudioTrack, YtbError> {
    let (mut ictx, audio_stream_index) = open_audio_input(path)?;
    let input = ictx
        .streams()
        .best(ffmpeg::media::Type::Audio)
        .ok_or(ffmpeg::Error::StreamNotFound)?;
    let context_decoder = ffmpeg::codec::context::Context::from_parameters(input.parameters())?;
    let mut decoder = context_decoder.decoder().audio()?;
    let input_rate = decoder.rate();
    let input_channels = decoder.channels();
    if input_rate == 0 || input_channels == 0 {
        return Err(YtbError::InvalidInput(
            "音声ストリームの sample rate または channel 数が不正です".to_string(),
        ));
    }
    let input_layout = decoder.channel_layout();
    let input_layout = if input_layout.is_empty() {
        ChannelLayout::default(i32::from(input_channels))
    } else {
        input_layout
    };
    let output_layout = ChannelLayout::default(i32::from(output_spec.channels));
    let output_format = Sample::F32(SampleType::Packed);
    let mut resampler = ffmpeg::software::resampler(
        (decoder.format(), input_layout, input_rate),
        (output_format, output_layout, output_spec.sample_rate),
    )?;

    let mut samples = Vec::new();
    for (stream, packet) in ictx.packets() {
        if stream.index() != audio_stream_index {
            continue;
        }
        decoder.send_packet(&packet)?;
        drain_decoder(
            &mut decoder,
            &mut resampler,
            output_spec,
            output_layout,
            input_layout,
            input_rate,
            &mut samples,
        )?;
    }
    decoder.send_eof()?;
    drain_decoder(
        &mut decoder,
        &mut resampler,
        output_spec,
        output_layout,
        input_layout,
        input_rate,
        &mut samples,
    )?;
    flush_resampler(&mut resampler, output_spec, output_layout, &mut samples)?;

    let frame_count = samples.len() / usize::from(output_spec.channels);
    let duration = frame_count as f64 / f64::from(output_spec.sample_rate);
    let title = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_string();
    Ok(AudioTrack {
        spec: output_spec,
        samples,
        duration,
        title,
    })
}

fn drain_decoder(
    decoder: &mut ffmpeg::decoder::Audio,
    resampler: &mut ffmpeg::software::resampling::Context,
    output_spec: AudioSpec,
    output_layout: ChannelLayout,
    input_layout: ChannelLayout,
    input_rate: u32,
    output: &mut Vec<f32>,
) -> Result<(), YtbError> {
    loop {
        let mut decoded = Audio::empty();
        match decoder.receive_frame(&mut decoded) {
            Ok(()) => {
                if decoded.channel_layout().is_empty() {
                    decoded.set_channel_layout(input_layout);
                }
                if decoded.rate() == 0 {
                    decoded.set_rate(input_rate);
                }
                append_resampled(
                    &decoded,
                    resampler,
                    output_spec,
                    output_layout,
                    input_rate,
                    output,
                )?
            }
            Err(ffmpeg::Error::Eof) => return Ok(()),
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {
                return Ok(())
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn append_resampled(
    decoded: &Audio,
    resampler: &mut ffmpeg::software::resampling::Context,
    output_spec: AudioSpec,
    output_layout: ChannelLayout,
    input_rate: u32,
    output: &mut Vec<f32>,
) -> Result<(), YtbError> {
    if decoded.samples() == 0 {
        return Ok(());
    }
    let scaled = decoded.samples() as u64 * u64::from(output_spec.sample_rate)
        / u64::from(input_rate.max(1));
    let capacity = usize::try_from(scaled)
        .map_err(|_| YtbError::InvalidInput("音声フレーム数が usize に収まりません".into()))?
        .saturating_add(128);
    let mut converted = Audio::new(Sample::F32(SampleType::Packed), capacity, output_layout);
    resampler.run(decoded, &mut converted)?;
    append_converted_frame(&converted, output_spec, output);
    Ok(())
}

fn flush_resampler(
    resampler: &mut ffmpeg::software::resampling::Context,
    output_spec: AudioSpec,
    output_layout: ChannelLayout,
    output: &mut Vec<f32>,
) -> Result<(), YtbError> {
    for _ in 0..16 {
        let pending = resampler.delay().map(|delay| delay.output).unwrap_or(0);
        if pending <= 0 {
            break;
        }
        let capacity = usize::try_from(pending)
            .map_err(|_| YtbError::InvalidInput("resampler 遅延が usize に収まりません".into()))?
            .saturating_add(128);
        let mut converted = Audio::new(Sample::F32(SampleType::Packed), capacity, output_layout);
        resampler.flush(&mut converted)?;
        if converted.samples() == 0 {
            break;
        }
        append_converted_frame(&converted, output_spec, output);
    }
    Ok(())
}

fn append_converted_frame(frame: &Audio, spec: AudioSpec, output: &mut Vec<f32>) {
    let frames = frame.samples();
    let values = frames * usize::from(spec.channels);
    if values > 0 {
        output.extend_from_slice(&frame.plane::<f32>(0)[..values]);
    }
}
