/// 8bit YUV420P の映像フレーム。
/// 各平面は行詰めされていない連続バイト列とする。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yuv420Frame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl Yuv420Frame {
    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }

    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }

    pub fn validate(&self) -> Result<(), crate::error::YtbError> {
        if self.width == 0 || self.height == 0 {
            return Err(crate::error::YtbError::InvalidInput(
                "YUV420 フレームの幅と高さは 1 以上である必要があります".to_string(),
            ));
        }
        let width = usize::try_from(self.width).map_err(|_| {
            crate::error::YtbError::InvalidInput("幅が usize に収まりません".into())
        })?;
        let height = usize::try_from(self.height).map_err(|_| {
            crate::error::YtbError::InvalidInput("高さが usize に収まりません".into())
        })?;
        let y_len = width.checked_mul(height).ok_or_else(|| {
            crate::error::YtbError::InvalidInput("YUV420 フレーム寸法が大きすぎます".into())
        })?;
        let c_len = usize::try_from(self.chroma_width())
            .ok()
            .and_then(|cw| {
                usize::try_from(self.chroma_height())
                    .ok()
                    .and_then(|ch| cw.checked_mul(ch))
            })
            .ok_or_else(|| {
                crate::error::YtbError::InvalidInput("YUV420  chroma 寸法が大きすぎます".into())
            })?;
        if self.y.len() != y_len || self.u.len() != c_len || self.v.len() != c_len {
            return Err(crate::error::YtbError::InvalidInput(format!(
                "YUV420 平面長が不正です: y={}（期待 {y_len}）、u={}、v={}（期待 {c_len}）",
                self.y.len(),
                self.u.len(),
                self.v.len()
            )));
        }
        Ok(())
    }
}

/// 出力先に合わせた PCM 音声の形式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioSpec {
    pub fn null_default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
        }
    }
}

/// cpal 出力へ渡すサンプル形式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSampleFormat {
    F32,
    I16,
    U16,
}

/// インターリーブ済み f32 PCM の音声トラック。
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrack {
    pub spec: AudioSpec,
    pub samples: Vec<f32>,
    pub duration: f64,
    pub title: String,
}

impl AudioTrack {
    pub fn frame_count(&self) -> u64 {
        if self.spec.channels == 0 {
            return 0;
        }
        (self.samples.len() / usize::from(self.spec.channels)) as u64
    }
}

/// 音声スレッドと IPC 制御が共有する再生制御状態。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackControl {
    pub paused: bool,
    pub volume: f64,
    pub stop: bool,
}

impl PlaybackControl {
    pub fn new(paused: bool, volume: f64) -> Self {
        Self {
            paused,
            volume,
            stop: false,
        }
    }
}

/// PTS を付けた 8bit YUV420P 映像フレーム。
#[derive(Debug, Clone, PartialEq)]
pub struct TimedYuv420Frame {
    pub pts_seconds: f64,
    pub frame: Yuv420Frame,
}

/// 映像ストリームの表示に必要な基本情報。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

impl VideoParams {
    pub fn frame_interval(&self) -> f64 {
        if self.fps.is_finite() && self.fps > 0.0 {
            1.0 / self.fps
        } else {
            1.0 / 30.0
        }
    }
}

/// 音声マスタークロックに追いつくために選ばれた映像フレーム。
#[derive(Debug, Clone, PartialEq)]
pub struct DueFrameSelection {
    pub frame: TimedYuv420Frame,
    pub dropped_before_present: usize,
}

/// 表示期限を過ぎたフレームだけを取り出し、表示しない古いフレームを落とす。
/// まだ表示時刻に達していないフレームはキューへ残す。
pub fn select_due_frame(
    queue: &mut std::collections::VecDeque<TimedYuv420Frame>,
    master_seconds: f64,
    frame_interval: f64,
) -> Option<DueFrameSelection> {
    let tolerance = (frame_interval * 0.5).max(0.001);
    if queue
        .front()
        .is_none_or(|frame| frame.pts_seconds > master_seconds + tolerance)
    {
        return None;
    }
    let mut selected = None;
    let mut popped = 0_usize;
    while let Some(frame) = queue.front() {
        if frame.pts_seconds > master_seconds + tolerance {
            break;
        }
        selected = queue.pop_front();
        popped += 1;
    }
    selected.map(|frame| DueFrameSelection {
        frame,
        dropped_before_present: popped.saturating_sub(1),
    })
}

/// RGBA8 の映像フレーム。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaFrame {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * self.width + x) * 4) as usize;
        [
            self.pixels[offset],
            self.pixels[offset + 1],
            self.pixels[offset + 2],
            self.pixels[offset + 3],
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_zero_dimensions() {
        for (width, height) in [(0, 1), (1, 0), (0, 0)] {
            let frame = Yuv420Frame {
                width,
                height,
                y: vec![],
                u: vec![],
                v: vec![],
            };
            assert!(frame.validate().is_err());
        }
    }

    #[test]
    fn validate_rejects_huge_dimensions() {
        let frame = Yuv420Frame {
            width: u32::MAX,
            height: 2,
            y: vec![],
            u: vec![],
            v: vec![],
        };
        assert!(frame.validate().is_err());
    }
}
