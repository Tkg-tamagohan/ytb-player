use std::sync::atomic::{AtomicU64, Ordering};

use crate::model::AudioSpec;

/// 実際に音声フレームを消費した量を基準にするマスタークロック。
#[derive(Debug)]
pub struct AudioClock {
    spec: AudioSpec,
    base_seconds: f64,
    consumed_frames: AtomicU64,
}

impl AudioClock {
    pub fn new(spec: AudioSpec, base_seconds: f64) -> Self {
        Self {
            spec,
            base_seconds,
            consumed_frames: AtomicU64::new(0),
        }
    }

    pub fn consumed_frames(&self) -> u64 {
        self.consumed_frames.load(Ordering::SeqCst)
    }

    pub fn advance(&self, frames: u64) -> u64 {
        self.consumed_frames.fetch_add(frames, Ordering::SeqCst) + frames
    }

    pub fn advance_up_to(&self, frames: u64, total_frames: u64) -> u64 {
        let current = self.consumed_frames();
        let remaining = total_frames.saturating_sub(current);
        let advance_by = remaining.min(frames);
        if advance_by == 0 {
            current
        } else {
            self.advance(advance_by)
        }
    }

    /// 絶対位置へシークする。PCM 配列の index と同じ絶対サンプル位置として保持する。
    pub fn seek_to(&self, seconds: f64, total_frames: u64) -> u64 {
        let frame = if seconds.is_finite() && seconds > 0.0 {
            (seconds * f64::from(self.spec.sample_rate)) as u64
        } else {
            0
        };
        let frame = frame.min(total_frames);
        self.consumed_frames.store(frame, Ordering::SeqCst);
        frame
    }

    pub fn position_seconds(&self, duration: f64) -> f64 {
        let position =
            self.base_seconds + self.consumed_frames() as f64 / f64::from(self.spec.sample_rate);
        if duration > 0.0 {
            position.min(duration)
        } else {
            position
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_advances_by_consumed_frames() {
        let clock = AudioClock::new(
            AudioSpec {
                sample_rate: 48_000,
                channels: 2,
            },
            2.0,
        );
        assert_eq!(clock.advance(48_000), 48_000);
        assert_eq!(clock.advance_up_to(100, 48_000), 48_000);
        assert_eq!(clock.position_seconds(4.0), 3.0);
    }
}
