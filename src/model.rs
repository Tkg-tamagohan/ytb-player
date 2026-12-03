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
        let y_len = (self.width * self.height) as usize;
        let c_len = (self.chroma_width() * self.chroma_height()) as usize;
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
