use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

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
    state: Arc<Mutex<SubtitleTrackState>>,
}

impl SubtitleTrack {
    fn new(id: u64, source: SubtitleStream) -> Self {
        Self {
            id,
            language: source.language.clone(),
            automatic: source.automatic,
            source,
            state: Arc::new(Mutex::new(SubtitleTrackState::NotLoaded)),
        }
    }

    /// 必要なトラックだけを取得して検証する。成功したかを返し、
    /// 取得失敗と不正な WebVTT は後続の自動選択対象から外す。
    pub fn ensure_loaded(&self) -> bool {
        self.ensure_loaded_with_cancel(None)
    }

    pub fn ensure_loaded_with_cancel(&self, cancel: Option<&Arc<AtomicBool>>) -> bool {
        {
            let mut state = self.state.lock().expect("subtitle state poisoned");
            match &*state {
                SubtitleTrackState::Loaded(_) => return true,
                SubtitleTrackState::Failed | SubtitleTrackState::Loading => return false,
                SubtitleTrackState::NotLoaded => {
                    *state = SubtitleTrackState::Loading;
                }
            }
        }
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
                Err(panic) => std::panic::resume_unwind(panic),
            }
        });
        if is_cancelled(cancel) {
            self.reset_not_loaded();
            return false;
        }
        let mut state = self.state.lock().expect("subtitle state poisoned");
        match result {
            Ok(cues) => {
                *state = SubtitleTrackState::Loaded(cues);
                true
            }
            Err(error) => {
                tracing::warn!(%error, language = %self.language, "WebVTT 字幕を読み込めません");
                *state = SubtitleTrackState::Failed;
                false
            }
        }
    }

    fn reset_not_loaded(&self) {
        *self.state.lock().expect("subtitle state poisoned") = SubtitleTrackState::NotLoaded;
    }

    pub fn is_failed(&self) -> bool {
        matches!(
            &*self.state.lock().expect("subtitle state poisoned"),
            SubtitleTrackState::Failed
        )
    }

    /// 明示的な再選択に備えて失敗状態だけを未取得へ戻す。
    pub fn reset_failed(&self) {
        let mut state = self.state.lock().expect("subtitle state poisoned");
        if matches!(*state, SubtitleTrackState::Failed) {
            *state = SubtitleTrackState::NotLoaded;
        }
    }

    /// 指定時刻に有効な全キューの表示行を返す。未取得または失敗時は空列を返す。
    pub fn lines_at(&self, seconds: f64) -> Vec<String> {
        let state = self.state.lock().expect("subtitle state poisoned");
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

fn subtitle_client() -> Result<&'static reqwest::blocking::Client, YtbError> {
    static CLIENT: OnceLock<Result<reqwest::blocking::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| {
            YtbError::StreamResolution(format!("字幕 HTTP client を作れません: {error}"))
        })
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
    let mut request = subtitle_client()?.get(&stream.url);
    for (name, value) in &stream.headers {
        if is_valid_header(name, value) {
            request = request.header(name, value);
        }
    }
    let mut response = request
        .send()
        .and_then(|response| response.error_for_status())
        .map_err(|error| {
            YtbError::StreamResolution(format!("WebVTT 字幕を取得できません: {error}"))
        })?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_SUBTITLE_BYTES)
    {
        return Err(YtbError::StreamResolution(
            "WebVTT 字幕がサイズ上限を超えています".to_string(),
        ));
    }
    read_utf8_limited(&mut response, MAX_SUBTITLE_BYTES, cancel)
}

fn read_utf8_limited(
    mut reader: impl Read,
    max_bytes: u64,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<String, YtbError> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        if is_cancelled(cancel) {
            return Err(YtbError::StreamResolution(
                "WebVTT 字幕の読み込みがキャンセルされました".to_string(),
            ));
        }
        let read = reader.read(&mut chunk).map_err(|error| {
            YtbError::StreamResolution(format!("WebVTT 字幕を読めません: {error}"))
        })?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() as u64 > max_bytes {
            return Err(YtbError::StreamResolution(
                "WebVTT 字幕がサイズ上限を超えています".to_string(),
            ));
        }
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
        && !value.contains('\r')
        && !value.contains('\n')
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
    font: Font,
}

impl SubtitleRenderer {
    pub fn system_default() -> Result<Self, YtbError> {
        let path = default_font_path().ok_or_else(|| {
            YtbError::Render("字幕描画に使えるシステムフォントが見つかりません".to_string())
        })?;
        let bytes = std::fs::read(path)?;
        let font = Font::from_bytes(bytes, FontSettings::default())
            .map_err(|error| YtbError::Render(format!("字幕フォントを読めません: {error}")))?;
        Ok(Self { font })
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
            state: Arc::new(Mutex::new(SubtitleTrackState::Loaded(cues))),
        };
        assert_eq!(track.lines_at(1.5), vec!["first", "second"]);
    }

    #[test]
    fn p5_vtt_004_utf8_reader_enforces_size_limit() {
        assert_eq!(read_utf8_limited("abc".as_bytes(), 3, None).unwrap(), "abc");
        assert!(read_utf8_limited("abcd".as_bytes(), 3, None).is_err());
    }

    #[test]
    fn p5_vtt_005_cancelled_utf8_reader_stops_loading() {
        let cancel = Arc::new(AtomicBool::new(true));
        let error = read_utf8_limited("abc".as_bytes(), 3, Some(&cancel)).unwrap_err();
        assert!(error.to_string().contains("キャンセル"));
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
