use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use ffmpeg_next as ffmpeg;
use fontdue::{Font, FontSettings};

use crate::error::YtbError;
use crate::model::{RgbaFrame, SubtitleStream};

const MAX_SUBTITLE_BYTES: u64 = 8 * 1024 * 1024;

/// WebVTT の 1 キュー。テキストは表示行へ分解済みとする。
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCue {
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub lines: Vec<String>,
}

impl SubtitleCue {
    pub fn contains(&self, seconds: f64) -> bool {
        self.start_seconds <= seconds && seconds < self.end_seconds
    }
}

#[derive(Debug)]
enum SubtitleTrackState {
    NotLoaded,
    Loading,
    Loaded(Vec<SubtitleCue>),
    Failed,
}

/// 再生中に選択できる WebVTT 字幕トラック。
/// 本文は選択時だけ取得し、取得結果を全複製で共有する。
#[derive(Debug, Clone)]
pub struct SubtitleTrack {
    pub id: u64,
    pub language: String,
    pub automatic: bool,
    source: SubtitleStream,
    state: Arc<(Mutex<SubtitleTrackState>, Condvar)>,
}

impl SubtitleTrack {
    fn new(id: u64, source: SubtitleStream) -> Self {
        Self {
            id,
            language: source.language.clone(),
            automatic: source.automatic,
            source,
            state: Arc::new((Mutex::new(SubtitleTrackState::NotLoaded), Condvar::new())),
        }
    }

    /// 必要なトラックだけを取得して検証する。成功したかを返し、
    /// 取得失敗と不正な WebVTT は後続の自動選択対象から外す。
    pub fn ensure_loaded(&self) -> bool {
        self.ensure_loaded_with_cancel(None)
    }

    pub fn ensure_loaded_with_cancel(&self, cancel: Option<&Arc<AtomicBool>>) -> bool {
        let (state_lock, state_changed) = &*self.state;
        let mut state = state_lock.lock().expect("subtitle state poisoned");
        loop {
            match &*state {
                SubtitleTrackState::Loaded(_) => return true,
                SubtitleTrackState::Failed => return false,
                SubtitleTrackState::NotLoaded => {
                    *state = SubtitleTrackState::Loading;
                    break;
                }
                SubtitleTrackState::Loading => {
                    if is_cancelled(cancel) {
                        return false;
                    }
                    let (next_state, _) = state_changed
                        .wait_timeout(state, Duration::from_millis(20))
                        .expect("subtitle state poisoned");
                    state = next_state;
                }
            }
        }
        drop(state);

        if is_cancelled(cancel) {
            self.reset_not_loaded();
            return false;
        }
        let result = std::thread::scope(|scope| {
            let source = self.source.clone();
            match scope
                .spawn(move || {
                    fetch_subtitle_text(&source, cancel).and_then(|text| parse_webvtt(&text))
                })
                .join()
            {
                Ok(result) => result,
                Err(panic) => {
                    self.finish_load(SubtitleTrackState::Failed);
                    std::panic::resume_unwind(panic)
                }
            }
        });
        if is_cancelled(cancel) {
            self.reset_not_loaded();
            return false;
        }
        match result {
            Ok(cues) => {
                self.finish_load(SubtitleTrackState::Loaded(cues));
                true
            }
            Err(error) => {
                tracing::warn!(%error, language = %self.language, "WebVTT 字幕を読み込めません");
                self.finish_load(SubtitleTrackState::Failed);
                false
            }
        }
    }

    fn finish_load(&self, next_state: SubtitleTrackState) {
        let (state_lock, state_changed) = &*self.state;
        *state_lock.lock().expect("subtitle state poisoned") = next_state;
        state_changed.notify_all();
    }

    fn reset_not_loaded(&self) {
        self.finish_load(SubtitleTrackState::NotLoaded);
    }

    pub fn is_failed(&self) -> bool {
        matches!(
            &*self.state.0.lock().expect("subtitle state poisoned"),
            SubtitleTrackState::Failed
        )
    }

    /// 明示的な再選択に備えて失敗状態だけを未取得へ戻す。
    pub fn reset_failed(&self) {
        let mut state = self.state.0.lock().expect("subtitle state poisoned");
        if matches!(*state, SubtitleTrackState::Failed) {
            *state = SubtitleTrackState::NotLoaded;
        }
    }

    /// 指定時刻に有効な全キューの表示行を返す。未取得または失敗時は空列を返す。
    pub fn lines_at(&self, seconds: f64) -> Vec<String> {
        let state = self.state.0.lock().expect("subtitle state poisoned");
        let SubtitleTrackState::Loaded(cues) = &*state else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        for cue in cues.iter().filter(|cue| cue.contains(seconds)) {
            for line in &cue.lines {
                if lines.last() != Some(line) {
                    lines.push(line.clone());
                }
            }
        }
        lines
    }
}

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire))
}

/// yt-dlp の字幕候補から WebVTT だけを選び、メタデータを再生用トラックへ変換する。
/// ネットワーク取得はここでは行わず、選択されたトラックの `ensure_loaded` で行う。
pub fn subtitle_tracks_from_streams(streams: &[SubtitleStream]) -> Vec<SubtitleTrack> {
    let mut selected = Vec::<(usize, &SubtitleStream)>::new();
    for stream in streams {
        if !is_webvtt_stream(stream) {
            continue;
        }
        if selected.iter().any(|(_, existing)| {
            existing.language == stream.language && existing.automatic == stream.automatic
        }) {
            continue;
        }
        selected.push((selected.len() + 1, stream));
    }
    selected
        .into_iter()
        .map(|(id, stream)| SubtitleTrack::new(id as u64, stream.clone()))
        .collect()
}

fn is_webvtt_stream(stream: &SubtitleStream) -> bool {
    stream.extension.eq_ignore_ascii_case("vtt")
        || stream
            .url
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .ends_with(".vtt")
}

struct AvDictionaryGuard {
    ptr: *mut ffmpeg::sys::AVDictionary,
}

impl AvDictionaryGuard {
    fn new() -> Self {
        Self {
            ptr: ptr::null_mut(),
        }
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), YtbError> {
        let key = CString::new(key).map_err(|error| {
            YtbError::StreamResolution(format!("字幕 HTTP オプション名が不正です: {error}"))
        })?;
        let value = CString::new(value).map_err(|error| {
            YtbError::StreamResolution(format!("字幕 HTTP オプション値が不正です: {error}"))
        })?;
        let result =
            unsafe { ffmpeg::sys::av_dict_set(&mut self.ptr, key.as_ptr(), value.as_ptr(), 0) };
        if result < 0 {
            return Err(avio_error("字幕 HTTP オプションを設定できません", result));
        }
        Ok(())
    }

    fn as_mut_ptr(&mut self) -> *mut *mut ffmpeg::sys::AVDictionary {
        &mut self.ptr
    }
}

impl Drop for AvDictionaryGuard {
    fn drop(&mut self) {
        unsafe {
            ffmpeg::sys::av_dict_free(&mut self.ptr);
        }
    }
}

struct AvioContextGuard {
    ptr: *mut ffmpeg::sys::AVIOContext,
}

impl AvioContextGuard {
    fn new(ptr: *mut ffmpeg::sys::AVIOContext) -> Self {
        Self { ptr }
    }
}

impl Drop for AvioContextGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                ffmpeg::sys::avio_closep(&mut self.ptr);
            }
        }
    }
}

fn avio_error(message: &str, code: i32) -> YtbError {
    YtbError::StreamResolution(format!("{message}: {}", ffmpeg::Error::from(code)))
}

fn cancelled_error() -> YtbError {
    YtbError::StreamResolution("WebVTT 字幕の読み込みがキャンセルされました".to_string())
}

fn fetch_subtitle_text(
    stream: &SubtitleStream,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, YtbError> {
    if !(stream.url.starts_with("https://") || stream.url.starts_with("http://")) {
        return Err(YtbError::StreamResolution(
            "字幕 URL は http/https だけを受理します".to_string(),
        ));
    }
    for (name, value) in &stream.headers {
        if !is_valid_header(name, value) {
            return Err(YtbError::StreamResolution(format!(
                "字幕 HTTP ヘッダ {name} が不正です"
            )));
        }
    }

    ffmpeg::init()?;
    let url = CString::new(stream.url.as_str()).map_err(|error| {
        YtbError::StreamResolution(format!("字幕 URL に NUL 文字が含まれています: {error}"))
    })?;
    let mut options = AvDictionaryGuard::new();
    options.set("rw_timeout", "10000000")?;
    let headers = stream
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect::<String>();
    if !headers.is_empty() {
        options.set("headers", &headers)?;
    }

    let interrupt = cancel.map(|cancel| {
        let cancel = Arc::clone(cancel);
        ffmpeg::util::interrupt::new(Box::new(move || cancel.load(Ordering::Acquire)))
    });
    let interrupt_ptr = interrupt.as_ref().map_or(ptr::null(), |interrupt| {
        &interrupt.interrupt as *const ffmpeg::sys::AVIOInterruptCB
    });
    let mut avio_ptr = ptr::null_mut();
    let open_result = unsafe {
        ffmpeg::sys::avio_open2(
            &mut avio_ptr,
            url.as_ptr(),
            ffmpeg::sys::AVIO_FLAG_READ,
            interrupt_ptr,
            options.as_mut_ptr(),
        )
    };
    if open_result < 0 {
        if is_cancelled(cancel) {
            return Err(cancelled_error());
        }
        return Err(avio_error("WebVTT 字幕を取得できません", open_result));
    }
    let avio = AvioContextGuard::new(avio_ptr);

    let http_code_key = CString::new("http_code").expect("static key must not contain NUL");
    let mut http_code = 0_i64;
    let http_code_result = unsafe {
        ffmpeg::sys::av_opt_get_int(avio.ptr.cast(), http_code_key.as_ptr(), 0, &mut http_code)
    };
    if http_code_result >= 0 && http_code >= 400 {
        return Err(YtbError::StreamResolution(format!(
            "WebVTT 字幕の HTTP ステータスがエラーです: {http_code}"
        )));
    }

    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        if is_cancelled(cancel) {
            return Err(cancelled_error());
        }
        let read =
            unsafe { ffmpeg::sys::avio_read(avio.ptr, chunk.as_mut_ptr(), chunk.len() as i32) };
        if read == 0 || read == ffmpeg::sys::AVERROR_EOF {
            break;
        }
        if read < 0 {
            if is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            return Err(avio_error("WebVTT 字幕を読めません", read));
        }
        if bytes.len() as u64 + read as u64 > MAX_SUBTITLE_BYTES {
            return Err(YtbError::StreamResolution(
                "WebVTT 字幕がサイズ上限を超えています".to_string(),
            ));
        }
        bytes.extend_from_slice(&chunk[..read as usize]);
    }
    if is_cancelled(cancel) {
        return Err(cancelled_error());
    }
    String::from_utf8(bytes).map_err(|error| {
        YtbError::StreamResolution(format!("WebVTT 字幕が UTF-8 ではありません: {error}"))
    })
}

fn is_valid_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        && !value.chars().any(char::is_control)
}

/// WebVTT 本文をキュー列へ変換する。cue settings と inline tag は表示へ使わない。
pub fn parse_webvtt(input: &str) -> Result<Vec<SubtitleCue>, YtbError> {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    if !text.starts_with("WEBVTT") {
        return Err(YtbError::InvalidInput(
            "WebVTT ヘッダがありません".to_string(),
        ));
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in normalized.split("\n\n").skip(1) {
        parse_cue_block(block, &mut cues);
    }
    if cues.is_empty() {
        return Err(YtbError::InvalidInput(
            "WebVTT に表示可能なキューがありません".to_string(),
        ));
    }
    Ok(cues)
}

fn parse_cue_block(block: &str, cues: &mut Vec<SubtitleCue>) {
    let mut lines = block.lines().filter(|line| !line.trim().is_empty());
    let Some(mut first) = lines.next() else {
        return;
    };
    if first.starts_with("NOTE") || first == "STYLE" || first == "REGION" {
        return;
    }
    if !first.contains("-->") {
        let Some(timing) = lines.next() else {
            return;
        };
        first = timing;
    }
    let Some((start_seconds, end_seconds)) = parse_timing_line(first) else {
        return;
    };
    let text_lines = lines
        .map(|line| decode_entities(&strip_tags(line)))
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if text_lines.is_empty() || end_seconds <= start_seconds {
        return;
    }
    cues.push(SubtitleCue {
        start_seconds,
        end_seconds,
        lines: text_lines,
    });
}

fn parse_timing_line(line: &str) -> Option<(f64, f64)> {
    let mut parts = line.split_whitespace();
    let start = parse_timestamp(parts.next()?)?;
    if parts.next()? != "-->" {
        return None;
    }
    let end = parse_timestamp(parts.next()?)?;
    Some((start, end))
}

fn parse_timestamp(input: &str) -> Option<f64> {
    let parts = input.split(':').collect::<Vec<_>>();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let hours = if parts.len() == 3 {
        parse_ascii_digits(parts[0])?
    } else {
        0
    };
    let minutes_index = usize::from(parts.len() == 3);
    if parts[minutes_index].len() != 2 {
        return None;
    }
    let minutes = parse_ascii_digits(parts[minutes_index])?;
    let seconds_part = parts[minutes_index + 1];
    let (seconds_text, fraction_text) = seconds_part.split_once('.')?;
    if seconds_text.len() != 2 || fraction_text.len() != 3 {
        return None;
    }
    let seconds = parse_ascii_digits(seconds_text)?;
    let millis = parse_ascii_digits(fraction_text)?;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    Some((hours * 3600 + minutes * 60 + seconds) as f64 + millis as f64 / 1000.0)
}

fn parse_ascii_digits(input: &str) -> Option<u64> {
    if input.is_empty() || !input.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    input.parse().ok()
}

fn strip_tags(line: &str) -> String {
    let mut output = String::new();
    let mut in_tag = false;
    for character in line.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => output.push(character),
            _ => {}
        }
    }
    output
}

fn decode_entities(input: &str) -> String {
    let mut output = String::new();
    let mut rest = input;
    while let Some(ampersand) = rest.find('&') {
        output.push_str(&rest[..ampersand]);
        let entity_start = &rest[ampersand..];
        let Some(semicolon) = entity_start.find(';') else {
            output.push('&');
            rest = &entity_start[1..];
            continue;
        };
        if semicolon > 32 {
            output.push('&');
            rest = &entity_start[1..];
            continue;
        }
        let entity = &entity_start[1..semicolon];
        if let Some(decoded) = decode_entity(entity) {
            output.push_str(&decoded);
            rest = &entity_start[semicolon + 1..];
        } else {
            output.push('&');
            rest = &entity_start[1..];
        }
    }
    output.push_str(rest);
    output
}

fn decode_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => return Some("&".to_string()),
        "lt" => return Some("<".to_string()),
        "gt" => return Some(">".to_string()),
        "quot" => return Some("\"".to_string()),
        "apos" => return Some("'".to_string()),
        "nbsp" => return Some("\u{a0}".to_string()),
        "lrm" => return Some("\u{200e}".to_string()),
        "rlm" => return Some("\u{200f}".to_string()),
        _ => {}
    }
    let (digits, radix) = if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        (hex, 16)
    } else {
        (entity.strip_prefix('#')?, 10)
    };
    if digits.is_empty() || !digits.chars().all(|character| character.is_digit(radix)) {
        return None;
    }
    let value = u32::from_str_radix(digits, radix).ok()?;
    char::from_u32(value).map(|character| character.to_string())
}

/// システムフォントを使う簡易字幕レンダラー。
/// 動画下部へ白文字・黒縁で中央揃え合成する。
pub struct SubtitleRenderer {
    font: Arc<Font>,
}

impl SubtitleRenderer {
    pub fn system_default() -> Result<Self, YtbError> {
        Ok(Self {
            font: system_font()?,
        })
    }

    pub fn render(&self, frame: &mut RgbaFrame, lines: &[String]) -> Result<(), YtbError> {
        if lines.is_empty() || frame.width == 0 || frame.height == 0 {
            return Ok(());
        }
        let font_size = (frame.height as f32 / 15.0).clamp(14.0, 42.0);
        let line_metrics = self
            .font
            .horizontal_line_metrics(font_size)
            .ok_or_else(|| YtbError::Render("字幕フォントに行メトリクスがありません".into()))?;
        let max_width = (frame.width as f32 * 0.9).max(1.0);
        let wrapped = wrap_lines(&self.font, lines, font_size, max_width);
        if wrapped.is_empty() {
            return Ok(());
        }
        let line_height = line_metrics.new_line_size.max(font_size * 1.15);
        let bottom_margin = (frame.height as f32 * 0.05).max(4.0);
        let mut baseline = frame.height as f32 - bottom_margin + line_metrics.descent.min(0.0)
            - line_height * (wrapped.len().saturating_sub(1) as f32);
        for line in wrapped {
            let sprites = rasterize_line(&self.font, &line, font_size);
            let width = sprites.iter().map(|sprite| sprite.advance).sum::<f32>();
            let mut pen_x = ((frame.width as f32 - width) / 2.0).max(0.0);
            for sprite in &sprites {
                draw_glyph(frame, sprite, pen_x, baseline, true);
                pen_x += sprite.advance;
            }
            let mut pen_x = ((frame.width as f32 - width) / 2.0).max(0.0);
            for sprite in &sprites {
                draw_glyph(frame, sprite, pen_x, baseline, false);
                pen_x += sprite.advance;
            }
            baseline += line_height;
        }
        Ok(())
    }
}

fn system_font() -> Result<Arc<Font>, YtbError> {
    static FONT: OnceLock<Result<Arc<Font>, String>> = OnceLock::new();
    FONT.get_or_init(|| {
        let Some(path) = default_font_path() else {
            return Err("字幕描画に使えるシステムフォントが見つかりません".to_string());
        };
        let bytes = std::fs::read(&path)
            .map_err(|error| format!("字幕フォント {} を読めません: {error}", path.display()))?;
        Font::from_bytes(bytes, FontSettings::default())
            .map(Arc::new)
            .map_err(|error| format!("字幕フォントを解析できません: {error}"))
    })
    .as_ref()
    .map(Arc::clone)
    .map_err(|error| YtbError::Render(error.clone()))
}

fn default_font_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("YTB_PLAYER_FONT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let candidates = [
        r"C:\Windows\Fonts\YuGothM.ttc",
        r"C:\Windows\Fonts\msgothic.ttc",
        r"C:\Windows\Fonts\arial.ttf",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.otf",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
        "/System/Library/Fonts/Helvetica.ttc",
    ];
    candidates
        .iter()
        .map(Path::new)
        .find(|path| path.is_file())
        .map(Path::to_path_buf)
}

struct GlyphSprite {
    bitmap: Vec<u8>,
    width: usize,
    height: usize,
    xmin: i32,
    ymin: i32,
    advance: f32,
}

fn rasterize_line(font: &Font, line: &str, font_size: f32) -> Vec<GlyphSprite> {
    line.chars()
        .filter(|character| !character.is_control())
        .map(|character| {
            let (metrics, bitmap) = font.rasterize(character, font_size);
            GlyphSprite {
                bitmap,
                width: metrics.width,
                height: metrics.height,
                xmin: metrics.xmin,
                ymin: metrics.ymin,
                advance: metrics.advance_width,
            }
        })
        .collect()
}

fn draw_glyph(
    frame: &mut RgbaFrame,
    sprite: &GlyphSprite,
    pen_x: f32,
    baseline: f32,
    outline: bool,
) {
    let base_x = pen_x.round() as i32 + sprite.xmin;
    let base_y = baseline.round() as i32 - sprite.ymin - sprite.height as i32;
    let offsets: &[(i32, i32)] = if outline {
        &[(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, 1)]
    } else {
        &[(0, 0)]
    };
    for (offset_x, offset_y) in offsets {
        for row in 0..sprite.height {
            for column in 0..sprite.width {
                let coverage = sprite.bitmap[row * sprite.width + column];
                if coverage == 0 {
                    continue;
                }
                let x = base_x + column as i32 + offset_x;
                let y = base_y + row as i32 + offset_y;
                if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
                    continue;
                }
                let color = if outline { [0, 0, 0] } else { [255, 255, 255] };
                blend_pixel(frame, x as u32, y as u32, color, coverage);
            }
        }
    }
}

fn blend_pixel(frame: &mut RgbaFrame, x: u32, y: u32, color: [u8; 3], alpha: u8) {
    let offset = ((y * frame.width + x) * 4) as usize;
    let alpha = u16::from(alpha);
    let inverse = 255 - alpha;
    for channel in 0..3 {
        let existing = u16::from(frame.pixels[offset + channel]);
        let mixed = (u16::from(color[channel]) * alpha + existing * inverse) / 255;
        frame.pixels[offset + channel] = mixed as u8;
    }
    frame.pixels[offset + 3] = 255;
}

fn wrap_lines(font: &Font, lines: &[String], font_size: f32, max_width: f32) -> Vec<String> {
    let mut output = Vec::new();
    for line in lines {
        let mut current = String::new();
        for character in line.chars() {
            let mut candidate = current.clone();
            candidate.push(character);
            if !current.is_empty() && text_width(font, &candidate, font_size) > max_width {
                output.push(std::mem::take(&mut current));
            }
            current.push(character);
        }
        if !current.is_empty() {
            output.push(current);
        }
    }
    output
}

fn text_width(font: &Font, text: &str, font_size: f32) -> f32 {
    text.chars()
        .map(|character| font.metrics(character, font_size).advance_width)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    const TEST_VTT: &[u8] = b"WEBVTT\n\n00:00.000 --> 00:01.000\nhello\n";

    fn read_http_request(stream: &mut TcpStream) -> Vec<u8> {
        stream
            .set_nonblocking(false)
            .expect("accepted test stream must be blocking");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("test stream read timeout must be configurable");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(error) => panic!("test HTTP request read failed: {error}"),
            }
        }
        request
    }

    fn write_http_response(stream: &mut TcpStream, status: u16, reason: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/vtt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        if stream.write_all(body).is_err() {
            return;
        }
        let _ = stream.flush();
    }

    fn start_test_server(handler: impl Fn(&[u8], &mut TcpStream) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let request = read_http_request(&mut stream);
                handler(&request, &mut stream);
            }
        });
        format!("http://{address}/sub.vtt")
    }

    fn subtitle_stream(url: String, headers: BTreeMap<String, String>) -> SubtitleStream {
        SubtitleStream {
            url,
            language: "en".to_string(),
            extension: "vtt".to_string(),
            automatic: false,
            headers,
        }
    }

    #[test]
    fn p5_vtt_001_webvtt_cues_parse_timestamps_text_and_entities() {
        let input = "WEBVTT\n\n1\n00:00:01.250 --> 00:00:03.500 lineend=90%\n<b>Hello</b> &amp; world\nsecond line\n\n00:04.000 --> 00:05.000\nlater\n";
        let cues = parse_webvtt(input).unwrap();
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start_seconds - 1.25).abs() < 1e-9);
        assert!((cues[0].end_seconds - 3.5).abs() < 1e-9);
        assert_eq!(cues[0].lines, vec!["Hello & world", "second line"]);
        assert!((cues[1].start_seconds - 4.0).abs() < 1e-9);
    }

    #[test]
    fn p5_vtt_002_invalid_or_empty_webvtt_is_rejected() {
        assert!(parse_webvtt("not vtt").is_err());
        assert!(parse_webvtt("WEBVTT\n\nNOTE ignored\n").is_err());
        assert!(
            parse_webvtt("WEBVTT\n\n00:NaN:00.000 --> 00:00:05.000\nbad\n")
                .unwrap_err()
                .to_string()
                .contains("表示可能")
        );
        assert!(
            parse_webvtt("WEBVTT\n\n00:60:00.000 --> 00:61:00.000\nbad\n")
                .unwrap_err()
                .to_string()
                .contains("表示可能")
        );
    }

    #[test]
    fn p5_vtt_003_entities_decode_once_and_overlapping_cues_are_combined() {
        assert_eq!(
            decode_entities("&amp;lt; &lt; &apos; &#x27; &#160;"),
            "&lt; < ' ' \u{a0}"
        );
        let cues = parse_webvtt(
            "WEBVTT\n\n00:00.000 --> 00:02.000\nfirst\n\n00:01.000 --> 00:03.000\nsecond\n",
        )
        .unwrap();
        let track = SubtitleTrack {
            id: 1,
            language: "en".to_string(),
            automatic: false,
            source: SubtitleStream {
                url: "https://example.invalid/a.vtt".to_string(),
                language: "en".to_string(),
                extension: "vtt".to_string(),
                automatic: false,
                headers: Default::default(),
            },
            state: Arc::new((Mutex::new(SubtitleTrackState::Loaded(cues)), Condvar::new())),
        };
        assert_eq!(track.lines_at(1.5), vec!["first", "second"]);
    }

    #[test]
    fn p9a_avio_001_fetches_webvtt_and_sends_custom_header() {
        let (request_sender, request_receiver) = mpsc::channel();
        let url = start_test_server(move |request, stream| {
            request_sender
                .send(String::from_utf8_lossy(request).into_owned())
                .unwrap();
            write_http_response(stream, 200, "OK", TEST_VTT);
        });
        let mut headers = BTreeMap::new();
        headers.insert("X-Test-Header".to_string(), "yes".to_string());
        let track = SubtitleTrack::new(1, subtitle_stream(url, headers));

        assert!(track.ensure_loaded());
        assert_eq!(track.lines_at(0.5), vec!["hello"]);
        let request = request_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(request.contains("X-Test-Header: yes"), "{request}");
    }

    #[test]
    fn p9a_avio_002_http_404_and_500_are_failures() {
        for (status, reason) in [(404, "Not Found"), (500, "Internal Server Error")] {
            let url = start_test_server(move |_, stream| {
                write_http_response(stream, status, reason, TEST_VTT);
            });
            let source = subtitle_stream(url, BTreeMap::new());
            let error = fetch_subtitle_text(&source, None).unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains(&status.to_string())
                    || message.contains(&format!("{}XX", status / 100)),
                "{error}"
            );
        }
    }

    #[test]
    fn p9a_avio_003_response_over_size_limit_is_rejected() {
        let mut body = TEST_VTT.to_vec();
        body.resize(MAX_SUBTITLE_BYTES as usize + 1, b'a');
        let url = start_test_server(move |_, stream| {
            write_http_response(stream, 200, "OK", &body);
        });
        let source = subtitle_stream(url, BTreeMap::new());
        let error = fetch_subtitle_text(&source, None).unwrap_err();
        assert!(error.to_string().contains("サイズ上限"), "{error}");
    }

    #[test]
    fn p9a_avio_004_cancel_interrupts_delayed_response() {
        let (seen_sender, seen_receiver) = mpsc::channel();
        let url = start_test_server(move |_, stream| {
            seen_sender.send(()).unwrap();
            thread::sleep(Duration::from_secs(5));
            write_http_response(stream, 200, "OK", TEST_VTT);
        });
        let source = subtitle_stream(url, BTreeMap::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let started = Instant::now();
        let handle = thread::spawn(move || fetch_subtitle_text(&source, Some(&thread_cancel)));

        seen_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("test server did not receive the subtitle request");
        cancel.store(true, Ordering::Release);
        let error = handle.join().unwrap().unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(error.to_string().contains("キャンセル"), "{error}");
    }

    #[test]
    fn p9a_avio_005_parallel_ensure_waits_for_loading_track() {
        let (seen_sender, seen_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let request_count = Arc::new(AtomicUsize::new(0));
        let server_request_count = Arc::clone(&request_count);
        let url = start_test_server(move |_, stream| {
            server_request_count.fetch_add(1, Ordering::AcqRel);
            seen_sender.send(()).unwrap();
            release_receiver.recv().unwrap();
            write_http_response(stream, 200, "OK", TEST_VTT);
        });
        let track = SubtitleTrack::new(1, subtitle_stream(url, BTreeMap::new()));

        let first_track = track.clone();
        let first = thread::spawn(move || first_track.ensure_loaded_with_cancel(None));
        seen_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("first subtitle load did not reach the test server");

        let second_track = track.clone();
        let (second_done_sender, second_done_receiver) = mpsc::channel();
        let second = thread::spawn(move || {
            let loaded = second_track.ensure_loaded_with_cancel(None);
            second_done_sender.send(()).unwrap();
            loaded
        });
        assert!(matches!(
            second_done_receiver.recv_timeout(Duration::from_millis(40)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release_sender.send(()).unwrap();

        assert!(first.join().unwrap());
        assert!(second.join().unwrap());
        assert!(track.ensure_loaded());
        assert_eq!(request_count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn p9a_avio_006_waiting_cancel_leaves_loading_track_intact() {
        let (seen_sender, seen_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let url = start_test_server(move |_, stream| {
            seen_sender.send(()).unwrap();
            release_receiver.recv().unwrap();
            write_http_response(stream, 200, "OK", TEST_VTT);
        });
        let track = SubtitleTrack::new(1, subtitle_stream(url, BTreeMap::new()));

        let loader_track = track.clone();
        let loader = thread::spawn(move || loader_track.ensure_loaded_with_cancel(None));
        seen_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("first subtitle load did not reach the test server");

        let waiter_track = track.clone();
        let waiter_cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&waiter_cancel);
        let (waiter_done_sender, waiter_done_receiver) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let loaded = waiter_track.ensure_loaded_with_cancel(Some(&thread_cancel));
            waiter_done_sender.send(()).unwrap();
            loaded
        });
        assert!(matches!(
            waiter_done_receiver.recv_timeout(Duration::from_millis(40)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        waiter_cancel.store(true, Ordering::Release);
        assert!(!waiter.join().unwrap());

        release_sender.send(()).unwrap();
        assert!(loader.join().unwrap());
        assert!(track.ensure_loaded());
    }

    #[test]
    fn p9a_avio_007_control_header_is_rejected() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Test".to_string(), "bad\nvalue".to_string());
        let source = subtitle_stream("http://127.0.0.1/sub.vtt".to_string(), headers);
        let error = fetch_subtitle_text(&source, None).unwrap_err();
        assert!(error.to_string().contains("ヘッダ"), "{error}");
    }

    #[test]
    fn p9a_font_001_system_default_reuses_parsed_font() {
        let first = SubtitleRenderer::system_default().unwrap();
        let second = SubtitleRenderer::system_default().unwrap();
        assert!(Arc::ptr_eq(&first.font, &second.font));
    }

    #[test]
    fn p5_png_001_subtitle_renderer_draws_visible_glyph_pixels() {
        let mut frame = RgbaFrame {
            width: 320,
            height: 180,
            pixels: vec![0; 320 * 180 * 4],
        };
        let renderer = SubtitleRenderer::system_default().unwrap();
        renderer.render(&mut frame, &["TEST".to_string()]).unwrap();
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] > 200),
            "白い字幕グリフが描画されていません"
        );
    }
}
