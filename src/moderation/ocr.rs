use std::{
    hash::{BuildHasher as _, RandomState},
    path::Path,
    sync::LazyLock,
    time::Instant,
};

use anyhow::Context as _;
use image::{
    AnimationDecoder as _, DynamicImage, Frames, GenericImageView as _, GrayImage,
    ImageDecoder as _, ImageFormat, ImageReader, Rgba, RgbaImage,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
    metadata::LoopCount,
};
use ocrs::{ImageSource, OcrEngine, OcrEngineParams};
use rten::Model;
use rten_imageproc::{BoundingRect as _, RotatedRect};

use crate::config::ScamConfig;

pub const DETECTION_MODEL: &str = "text-detection.onnx";
pub const RECOGNITION_MODEL: &str = "text-recognition.onnx";
/// ocrs's `get_text` recognises every line at once, which used about 1 GB on dense text.
const LINES_PER_CALL: usize = 4;
/// Above this ocrs's line layout can blow up (a dot-grid PNG hit 740 MB), so we group rows here.
const MAX_LAYOUT_WORDS: usize = 2000;
/// Only for the fallback path; ocrs's layout is not capped, or dots could push scam text out.
const MAX_FALLBACK_LINES: usize = 200;
/// ocrs pads small images to its 800x600 input as floats, so each side counts as at least 800.
const DETECTION_INPUT_SIDE: u32 = 800;
/// Different pictures read from one animation. With more, one that is up briefly can be missed.
const MAX_FRAMES: usize = 8;
/// Of those, the ones on screen the longest; the others are spread evenly over time.
const LONGEST: usize = 4;
/// What an animation shows later than this counts only if it stops there.
const WATCHED_MS: u64 = 60_000;
/// Pictures an animation's frames are matched against; the unread one shown least makes room.
const MAX_SCENES: usize = 256;
/// Points by which frames are matched.
const LOOK_POINTS: usize = 2048;

pub struct Engine {
    inner: OcrEngine,
}

impl Engine {
    pub fn new(config: &ScamConfig) -> anyhow::Result<Self> {
        Self::load(&config.models_dir)
    }

    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let detection = Model::load_file(dir.join(DETECTION_MODEL))
            .with_context(|| format!("load {}", dir.join(DETECTION_MODEL).display()))?;
        let recognition = Model::load_file(dir.join(RECOGNITION_MODEL))
            .with_context(|| format!("load {}", dir.join(RECOGNITION_MODEL).display()))?;
        let inner = OcrEngine::new(OcrEngineParams {
            detection_model: Some(detection),
            recognition_model: Some(recognition),
            ..Default::default()
        })?;
        Ok(Self { inner })
    }

    /// Past `deadline` it stops between batches and returns what it has read, flagged partial.
    pub fn read(
        &self,
        image: &DynamicImage,
        config: &ScamConfig,
        deadline: Instant,
    ) -> anyhow::Result<(String, bool)> {
        let (width, height) = image.dimensions();
        // ocrs reads grey, RGB and RGBA as is; converting would hold a second copy.
        let converted;
        let bytes = match image {
            DynamicImage::ImageLuma8(buf) => buf.as_raw(),
            DynamicImage::ImageRgb8(buf) => buf.as_raw(),
            DynamicImage::ImageRgba8(buf) => buf.as_raw(),
            other => {
                converted = other.to_rgb8();
                converted.as_raw()
            }
        };
        let source = ImageSource::from_bytes(bytes, (width, height))?;
        let input = self.inner.prepare_input(source)?;
        let words = self.inner.detect_words(&input)?;
        let lines = if words.len() > MAX_LAYOUT_WORDS {
            let mut lines = rows(&words);
            lines.truncate(MAX_FALLBACK_LINES);
            lines
        } else {
            self.inner
                .find_text_lines(&input, &words)
        };
        let mut text = String::new();
        let mut chars = 0;
        let mut partial = false;
        for group in lines.chunks(LINES_PER_CALL) {
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            for line in self
                .inner
                .recognize_text(&input, group)?
                .into_iter()
                .flatten()
            {
                if !text.is_empty() {
                    text.push('\n');
                }
                let line = line.to_string();
                chars += line.chars().count() + 1;
                text.push_str(&line);
            }
            // The rest would be cut off below anyway.
            if chars >= config.text_limit {
                break;
            }
        }
        Ok((
            text.chars()
                .take(config.text_limit)
                .collect(),
            partial,
        ))
    }
}

/// Crude line grouping for when ocrs's layout wouldn't finish. Padding can force this path, so it
/// must still read scams.
fn rows(words: &[RotatedRect]) -> Vec<Vec<RotatedRect>> {
    let mut sorted = words.to_vec();
    sorted.sort_by(|a, b| a.center().y.total_cmp(&b.center().y));
    let mut rows: Vec<(f32, f32, Vec<RotatedRect>)> = Vec::new();
    for word in sorted {
        let rect = word.bounding_rect();
        let (top, bottom) = (rect.top(), rect.bottom());
        if let Some((row_top, row_bottom, row)) = rows.last_mut() {
            let overlap = bottom.min(*row_bottom) - top.max(*row_top);
            if overlap > 0.5 * (bottom - top).min(*row_bottom - *row_top) {
                *row_top = row_top.min(top);
                *row_bottom = row_bottom.max(bottom);
                row.push(word);
                continue;
            }
        }
        rows.push((top, bottom, vec![word]));
    }
    let mut lines = Vec::with_capacity(rows.len());
    for (_, _, mut row) in rows {
        row.sort_by(|a, b| a.center().x.total_cmp(&b.center().x));
        let mut line: Vec<RotatedRect> = Vec::new();
        for word in row {
            if let Some(last) = line.last() {
                let (prev, next) = (last.bounding_rect(), word.bounding_rect());
                let height = prev.height().max(next.height());
                if next.left() - prev.right() > 2.0 * height {
                    lines.push(std::mem::take(&mut line));
                }
            }
            line.push(word);
        }
        lines.push(line);
    }
    lines
}

/// Pictures to read, the longest shown first.
pub struct Decoded {
    pub images: Vec<DynamicImage>,
    /// Why part of an animation is not in `images`.
    pub missing: Option<String>,
}

/// One image, or two for a transparent one (see `grey`). An animation adds what it shows over time,
/// since scams hide behind a dark first frame. Runs in the image worker.
pub fn decode(bytes: &[u8], config: &ScamConfig, deadline: Instant) -> anyhow::Result<Decoded> {
    if !webp_frames_fit(bytes, config.max_decoded_pixels) {
        anyhow::bail!("WebP frame is larger than the pixel limit or nested");
    }
    if !gif_frames_fit(bytes, config.max_decoded_pixels) {
        anyhow::bail!(
            "GIF frame is out of spec, over the pixel limit or larger than its pixels need"
        );
    }
    // A GIF frame can be far larger than its screen size, and a PNG decoder inflates its colour
    // profile on probe, so the decoder itself is capped.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(
        config
            .max_decoded_pixels
            .saturating_mul(4),
    );
    let reader = || -> anyhow::Result<ImageReader<std::io::Cursor<&[u8]>>> {
        let mut reader = ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
        reader.limits(limits.clone());
        Ok(reader)
    };
    let (width, height) = reader()?.into_dimensions()?;
    if width == 0 || height == 0 {
        anyhow::bail!("image has no pixels");
    }
    // Resizing only shrinks the padded size, so check the original.
    let padded =
        u64::from(width.max(DETECTION_INPUT_SIDE)) * u64::from(height.max(DETECTION_INPUT_SIDE));
    if u64::from(width) * u64::from(height) > config.max_decoded_pixels
        || padded > config.max_decoded_pixels
    {
        anyhow::bail!("image has too many pixels ({width}x{height})");
    }
    let mut images = Vec::new();
    let mut missing = None;
    match animation(bytes, config.max_decoded_pixels) {
        Ok(None) => {}
        Ok(Some((frames, stops))) => {
            // Several are held at once, so a tall one is kept to a quarter of the pixels.
            let area = config.max_decoded_pixels as f64 / 4.0;
            let fitting = (area * f64::from(width) / f64::from(height)).sqrt() as u32;
            let max_width = config
                .max_image_width
                .min(fitting.max(1));
            let (mut shown, error) = pick_frames(frames, stops, max_width, deadline);
            missing = error
                .or_else(|| misdrawn(bytes).then(|| "its frames may be drawn wrongly".to_owned()));
            shown.sort_by_key(|s| std::cmp::Reverse(s.shown));
            images.extend(shown.into_iter().map(|s| s.images));
        }
        Err(error) => missing = Some(format!("{error:#}")),
    }
    match reader()?.decode() {
        Ok(still) => {
            let still: Vec<_> = grey(still)
                .into_iter()
                .map(|image| resize(image, config.max_image_width))
                .collect();
            if !images
                .iter()
                .any(|shown| same_picture(shown, &still))
            {
                images.push(still);
            }
        }
        Err(error) if images.is_empty() => return Err(error.into()),
        Err(error) => missing = missing.or_else(|| Some(error.to_string())),
    }
    Ok(Decoded {
        images: images
            .into_iter()
            .flatten()
            .map(DynamicImage::ImageLuma8)
            .collect(),
        missing,
    })
}

/// The frames of an animated file, and whether it may stop on its last one.
fn animation(bytes: &[u8], max_pixels: u64) -> anyhow::Result<Option<(Frames<'_>, bool)>> {
    let data = std::io::Cursor::new(bytes);
    // Compositing holds the canvas twice and the frame twice.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(max_pixels.saturating_mul(16));
    Ok(match image::guess_format(bytes)? {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(data)?;
            decoder.set_limits(limits)?;
            // One without a loop count plays once, but image reports it as looping.
            Some((decoder.into_frames(), true))
        }
        ImageFormat::WebP => {
            let decoder = WebPDecoder::new(data)?;
            decoder.has_animation().then(|| {
                let stops = matches!(decoder.loop_count(), LoopCount::Finite(_));
                (decoder.into_frames(), stops)
            })
        }
        ImageFormat::Png => {
            // The reader inflates metadata up to its own limit, so that one stays small.
            let mut reader = image::Limits::default();
            reader.max_alloc = Some(max_pixels.saturating_mul(4));
            let mut decoder = PngDecoder::with_limits(data, reader)?;
            if decoder.is_apng()? {
                decoder.set_limits(limits)?;
                let decoder = decoder.apng()?;
                let stops = matches!(decoder.loop_count(), LoopCount::Finite(_));
                Some((decoder.into_frames(), stops))
            } else {
                None
            }
        }
        _ => None,
    })
}

/// Animations that image 0.25.10 and image-webp 0.2.5 draw differently from browsers, so what we
/// read may not be what members see: an interlaced APNG, an APNG frame undone right after one was
/// cleared, and a see-through WebP frame over the whole canvas right after a smaller one was cleared.
fn misdrawn(bytes: &[u8]) -> bool {
    let mut cleared = false;
    if bytes.starts_with(b"\x89PNG") {
        let mut at = 8;
        while let Some((head, data)) = bytes
            .get(at..)
            .and_then(|rest| rest.split_at_checked(8))
        {
            if head.ends_with(b"IHDR")
                && data
                    .get(12)
                    .is_some_and(|&interlaced| interlaced != 0)
            {
                return true;
            }
            if head.ends_with(b"fcTL")
                && let Some(&dispose) = data.get(24)
            {
                if cleared && dispose == 2 {
                    return true;
                }
                cleared = dispose == 1;
            }
            at += 12 + u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        }
    } else if bytes.starts_with(b"RIFF") {
        let canvas = bytes.get(24..30);
        let mut at = 12;
        while let Some((head, data)) = bytes
            .get(at..)
            .and_then(|rest| rest.split_at_checked(8))
        {
            if head.starts_with(b"ANMF")
                && let Some(frame) = data.get(..20)
            {
                let whole = canvas == Some(&frame[6..12]);
                let (blended, clears) = (frame[15] & 2 == 0, frame[15] & 1 == 1);
                if cleared && whole && blended && !frame.ends_with(b"VP8 ") {
                    return true;
                }
                cleared = clears && !whole;
            }
            let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
            at += 8 + size + (size & 1);
        }
    }
    false
}

/// A frame at `LOOK_POINTS`, over both Discord themes.
type Look = [[u8; LOOK_POINTS]; 2];

/// A picture an animation shows. `images` is empty unless it is to be read.
struct Scene {
    look: Box<Look>,
    /// All its time on screen in ms, and its longest single run, which `images` is from.
    shown: u64,
    longest: u64,
    /// Bit n is set if it was on screen at a multiple of 100 << n ms.
    spaced: u16,
    images: Vec<GrayImage>,
}

/// The points are random, so a frame can't be drawn to pass for a different one.
fn look(frame: &RgbaImage) -> Box<Look> {
    static POINTS: LazyLock<[(u32, u32); LOOK_POINTS]> = LazyLock::new(|| {
        let random = RandomState::new();
        std::array::from_fn(|i| {
            let hash = random.hash_one(i);
            (hash as u32, (hash >> 32) as u32)
        })
    });
    let within = |point: u32, side: u32| ((u64::from(point) * u64::from(side)) >> 32) as u32;
    let mut look = Box::new([[0; LOOK_POINTS]; 2]);
    for (i, &(x, y)) in POINTS.iter().enumerate() {
        let p = frame.get_pixel(
            within(x, frame.width()),
            within(y, frame.height()),
        );
        look[0][i] = over(p, 255);
        look[1][i] = over(p, DARK);
    }
    look
}

fn looks_alike(a: &Look, b: &Look) -> bool {
    a.iter().zip(b).all(|(a, b)| {
        a.iter()
            .zip(b)
            .filter(|(a, b)| a.abs_diff(**b) > 24)
            .count()
            <= 3
    })
}

/// Whether a scene is among the longest shown, or on screen at some multiple of 100 << level ms.
fn worth_reading(scenes: &[Scene], index: usize, level: u32) -> bool {
    let scene = &scenes[index];
    let longer = scenes
        .iter()
        .enumerate()
        .filter(|(other, s)| s.shown > scene.shown || (s.shown == scene.shown && *other < index))
        .count();
    longer < LONGEST || (scene.spaced >> level) & 1 == 1
}

/// The different pictures of the first minute, up to `MAX_FRAMES`, and the one it stops on. The
/// length isn't known up front, so the even spacing doubles whenever there are too many. The error
/// says why it ended early.
fn pick_frames(
    mut frames: Frames<'_>,
    stops: bool,
    max_width: u32,
    deadline: Instant,
) -> (Vec<Scene>, Option<String>) {
    let read = |frame: RgbaImage| -> Vec<GrayImage> {
        grey(DynamicImage::ImageRgba8(frame))
            .into_iter()
            .map(|image| resize(image, max_width))
            .collect()
    };
    let held = |scenes: &[Scene]| {
        scenes
            .iter()
            .filter(|s| !s.images.is_empty())
            .count()
    };
    let mut scenes: Vec<Scene> = Vec::new();
    let mut missing = None;
    // The latest frame, or once converted the scene it went to.
    let mut last = None;
    let mut last_scene = 0;
    let mut level = 0;
    let mut now = 0;
    while now < WATCHED_MS || stops {
        if Instant::now() >= deadline {
            missing = Some("decoding its frames took too long".to_owned());
            break;
        }
        // image-webp can panic on a malformed later frame.
        let next = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| frames.next()));
        let frame = match next {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(error))) => {
                missing = Some(error.to_string());
                break;
            }
            Ok(None) => break,
            Err(_) => {
                missing = Some("the decoder panicked".to_owned());
                break;
            }
        };
        let (ms, per) = frame.delay().numer_denom_ms();
        // Browsers show a frame of 10 ms or less for 100.
        let length = match u64::from(ms / per.max(1)) {
            0..=10 => 100,
            length => length,
        };
        let frame = frame.into_buffer();
        let start = now;
        now += length;
        if start >= WATCHED_MS {
            last = Some(frame);
            continue;
        }
        let end = now.min(WATCHED_MS);
        let look = look(&frame);
        let index = scenes
            .iter()
            .position(|s| looks_alike(&s.look, &look))
            .unwrap_or_else(|| {
                if scenes.len() == MAX_SCENES
                    && let Some((least, _)) = scenes
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.images.is_empty())
                        .min_by_key(|(_, s)| s.shown)
                {
                    scenes.remove(least);
                }
                scenes.push(Scene { look, shown: 0, longest: 0, spaced: 0, images: Vec::new() });
                scenes.len() - 1
            });
        let scene = &mut scenes[index];
        scene.shown += end - start;
        for n in 0..u16::BITS {
            scene.spaced |= u16::from(start.next_multiple_of(100 << n) < end) << n;
        }
        if end - start > scene.longest {
            scene.longest = end - start;
            scene.images.clear();
        }
        // Decided before converting, so a frame that won't stay costs nothing.
        let mut reading = scene.images.is_empty();
        while held(&scenes) + usize::from(reading) > MAX_FRAMES {
            for i in 0..scenes.len() {
                let candidate = !scenes[i].images.is_empty() || (reading && i == index);
                if candidate && !worth_reading(&scenes, i, level) {
                    scenes[i].images = Vec::new();
                    reading &= i != index;
                }
            }
            if held(&scenes) + usize::from(reading) > MAX_FRAMES {
                level += 1;
            }
        }
        last_scene = index;
        last = if reading {
            scenes[index].images = read(frame);
            None
        } else {
            Some(frame)
        };
    }
    if stops {
        if let Some(frame) = last {
            let images = read(frame);
            last_scene = scenes
                .iter()
                .position(|s| same_picture(&s.images, &images))
                .unwrap_or_else(|| {
                    let look = Box::new([[0; LOOK_POINTS]; 2]);
                    scenes.push(Scene { look, shown: 0, longest: 0, spaced: 0, images });
                    scenes.len() - 1
                });
        }
        // It stays up, so it is read first.
        if let Some(scene) = scenes.get_mut(last_scene) {
            scene.shown = u64::MAX;
        }
    }
    scenes.retain(|s| !s.images.is_empty());
    (scenes, missing)
}

/// All but a few pixels are alike, so a still picture the animation also shows is read once.
fn same_picture(a: &[GrayImage], b: &[GrayImage]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            let differing = a
                .iter()
                .zip(b.iter())
                .filter(|(a, b)| a.abs_diff(**b) > 24)
                .count();
            a.dimensions() == b.dimensions() && differing <= a.len() / 2000
        })
}

/// Discord's dark theme background (#313338) as grey.
const DARK: u32 = 0x33;

/// Rec. 601, which ocrs's models were trained with (`into_luma8` uses Rec. 709).
fn luma(r: u8, g: u8, b: u8) -> u32 {
    (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000
}

fn over(p: &Rgba<u8>, background: u32) -> u8 {
    let alpha = u32::from(p[3]);
    ((luma(p[0], p[1], p[2]) * alpha + background * (255 - alpha)) / 255) as u8
}

/// ocrs ignores alpha, so transparent images are composited over both Discord themes; one alone
/// can be beaten by framing the image in the other's colour.
fn grey(image: DynamicImage) -> Vec<image::GrayImage> {
    let image = match image {
        DynamicImage::ImageLuma8(grey) => return vec![grey],
        image if !image.color().has_alpha() => {
            let rgb = image.into_rgb8();
            return vec![image::GrayImage::from_fn(rgb.width(), rgb.height(), |x, y| {
                let p = rgb.get_pixel(x, y);
                image::Luma([luma(p[0], p[1], p[2]) as u8])
            })];
        }
        image => image.into_rgba8(),
    };
    let opaque = image.pixels().all(|p| p[3] == u8::MAX);
    let backgrounds: &[u32] = if opaque { &[255] } else { &[255, DARK] };
    backgrounds
        .iter()
        .map(|&background| {
            image::GrayImage::from_fn(image.width(), image.height(), |x, y| {
                image::Luma([over(image.get_pixel(x, y), background)])
            })
        })
        .collect()
}

/// image's WebP decoder sizes lossy frames from their own header, not the checked canvas. Nested
/// frames are refused.
fn webp_frames_fit(bytes: &[u8], max_pixels: u64) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return true;
    }
    fn chunks_fit(mut data: &[u8], max_pixels: u64, in_frame: bool) -> bool {
        while data.len() >= 8 {
            let size = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
            let end = data.len().min(8 + size);
            let payload = &data[8..end];
            let fits = match &data[..4] {
                b"VP8 " => {
                    payload.len() >= 10 && payload[3..6] == [0x9d, 0x01, 0x2a] && {
                        let width = u16::from_le_bytes([payload[6], payload[7]]) & 0x3fff;
                        let height = u16::from_le_bytes([payload[8], payload[9]]) & 0x3fff;
                        u64::from(width) * u64::from(height) <= max_pixels
                    }
                }
                b"VP8L" => {
                    payload.len() >= 5 && payload[0] == 0x2f && {
                        let bits =
                            u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
                        let width = u64::from(bits & 0x3fff) + 1;
                        let height = u64::from((bits >> 14) & 0x3fff) + 1;
                        width * height <= max_pixels
                    }
                }
                b"ANMF" => {
                    !in_frame && payload.len() >= 16 && chunks_fit(&payload[16..], max_pixels, true)
                }
                _ => true,
            };
            if !fits {
                return false;
            }
            if 8 + size >= data.len() {
                break;
            }
            data = data
                .get(8 + size + (size & 1)..)
                .unwrap_or_default();
        }
        true
    }
    chunks_fit(&bytes[12..], max_pixels, false)
}

/// LZW time follows the data, not the pixels (a GIF of clear codes draws nothing). A frame needs
/// at most 1.5 bytes per pixel, so the blocks are summed without decoding.
pub fn gif_frames_fit(bytes: &[u8], max_pixels: u64) -> bool {
    if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) || bytes.len() < 13 {
        return true;
    }
    let table = |flags: u8| if flags & 0x80 == 0 { 0 } else { 3 << ((flags & 7) + 1) };
    // Data sub-blocks from `at`; the position after the terminator and their total length.
    let blocks = |mut at: usize| -> Option<(usize, u64)> {
        let mut total = 0u64;
        loop {
            let len = usize::from(*bytes.get(at)?);
            at += 1 + len;
            if len == 0 {
                return Some((at, total));
            }
            total += len as u64;
        }
    };
    let mut at = 13 + table(bytes[10]);
    loop {
        match bytes.get(at) {
            Some(0x21) => match blocks(at + 2) {
                Some((next, _)) => at = next,
                None => return true,
            },
            Some(0x2c) => {
                let Some(descriptor) = bytes.get(at + 1..at + 10) else {
                    return true;
                };
                let width = u64::from(u16::from_le_bytes([descriptor[4], descriptor[5]]));
                let height = u64::from(u16::from_le_bytes([descriptor[6], descriptor[7]]));
                at += 10 + table(descriptor[8]);
                match bytes.get(at) {
                    Some(&size) if size <= 8 => {}
                    Some(_) => return false,
                    None => return true,
                }
                if width * height > max_pixels {
                    return false;
                }
                let budget = width * height * 3 / 2 + 1024;
                // A truncated frame is checked as far as its bytes go.
                let mut data = 0u64;
                let mut next = at + 1;
                while let Some(&len) = bytes.get(next) {
                    next += 1 + usize::from(len);
                    data += u64::from(len);
                    if data > budget {
                        return false;
                    }
                    if len == 0 {
                        break;
                    }
                }
                at = next;
            }
            _ => return true,
        }
    }
}

/// Area average. `thumbnail_exact` lost blocky strokes; `resize_exact` holds a large float copy.
fn resize(image: image::GrayImage, max_width: u32) -> image::GrayImage {
    let (width, height) = image.dimensions();
    if width <= max_width {
        return image;
    }
    let new_height = (u64::from(height) * u64::from(max_width) / u64::from(width)).max(1) as u32;
    let cols = area_spans(width, max_width);
    let rows = area_spans(height, new_height);
    let source = image.as_raw();
    let mut row = vec![0f32; max_width as usize];
    let mut sum = vec![0f32; max_width as usize];
    let mut out = image::GrayImage::new(max_width, new_height);
    for (y, taps) in rows.iter().enumerate() {
        sum.fill(0.0);
        for &(sy, wy) in taps {
            let line = &source[sy as usize * width as usize..][..width as usize];
            for (value, taps) in row.iter_mut().zip(&cols) {
                *value = taps
                    .iter()
                    .map(|&(sx, wx)| f32::from(line[sx as usize]) * wx)
                    .sum();
            }
            for (total, value) in sum.iter_mut().zip(&row) {
                *total += value * wy;
            }
        }
        for (x, total) in sum.iter().enumerate() {
            out.put_pixel(
                x as u32,
                y as u32,
                image::Luma([total.round().clamp(0.0, 255.0) as u8]),
            );
        }
    }
    out
}

fn area_spans(from: u32, to: u32) -> Vec<Vec<(u32, f32)>> {
    let scale = f64::from(from) / f64::from(to);
    (0..to)
        .map(|o| {
            let (start, end) = (f64::from(o) * scale, f64::from(o + 1) * scale);
            (start.floor() as u32..(end.ceil() as u32).min(from))
                .filter_map(|i| {
                    let cover = end.min(f64::from(i) + 1.0) - start.max(f64::from(i));
                    (cover > 0.0).then_some((i, (cover / scale) as f32))
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::moderation::scoring::{Action, score_text};

    fn config() -> ScamConfig {
        ScamConfig {
            enabled: true,
            queue_capacity: 1,
            max_images_per_message: 3,
            max_upload_bytes: 10 << 20,
            download_timeout: Duration::from_secs(1),
            scan_timeout: Duration::from_secs(1),
            job_ttl: Duration::from_secs(1),
            max_image_width: 100,
            max_decoded_pixels: 1_000_000,
            worker_memory_mb: 256,
            text_limit: 3000,
            block_threshold: 0.8,
            review_threshold: 0.55,
            models_dir: std::env::var_os("OCRS_MODELS_DIR")
                .map(Into::into)
                .unwrap_or_default(),
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::new_rgb8(width, height)
            .write_to(
                &mut std::io::Cursor::new(&mut out),
                image::ImageFormat::Png,
            )
            .unwrap();
        out
    }

    #[test]
    fn fallback_rows_split_columns() {
        use rten_imageproc::{PointF, Vec2};
        let word = |x: f32, y: f32| {
            RotatedRect::new(
                PointF::from_yx(y, x),
                Vec2::from_yx(1., 0.),
                40.,
                10.,
            )
        };
        // 40x10 words: two side by side (10 px apart), a third far to the right (another
        // column), and one on the next line.
        let lines = rows(&[word(160., 51.), word(400., 50.), word(110., 50.), word(150., 80.)]);
        let xs: Vec<Vec<f32>> = lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|w| w.center().x)
                    .collect()
            })
            .collect();
        assert_eq!(xs, [vec![110., 160.], vec![400.], vec![150.]]);
    }

    #[test]
    fn rejects_images_over_pixel_limit_and_resizes_wide_ones() {
        assert!(decode(&png(2000, 1000), &config(), soon()).is_err());
        // 13,000 pixels, but padded to 800 wide for detection.
        assert!(decode(&png(10, 1300), &config(), soon()).is_err());
        let resized = decode(
            &png(100, 50),
            &ScamConfig { max_image_width: 50, ..config() },
            soon(),
        )
        .unwrap()
        .images;
        assert_eq!(resized.len(), 1);
        assert_eq!(resized[0].dimensions(), (50, 25));
    }

    #[test]
    fn area_resize_averages_what_each_pixel_covers() {
        // Alternating one-pixel black and white columns average to grey, not to either.
        let stripes = image::GrayImage::from_fn(300, 30, |x, _| {
            image::Luma([if x % 2 == 0 { 0 } else { 255 }])
        });
        let out = resize(stripes, 150);
        assert_eq!(out.dimensions(), (150, 15));
        assert!(
            out.pixels()
                .all(|p| (120..=135).contains(&p.0[0])),
            "{:?}",
            out.get_pixel(0, 0)
        );
        let flat = resize(
            image::GrayImage::from_pixel(333, 7, image::Luma([200])),
            100,
        );
        assert!(flat.pixels().all(|p| p.0[0] == 200));
    }

    #[test]
    fn opaque_colour_uses_the_weights_ocrs_was_trained_with() {
        // Magenta on rgb(0,101,0) is equal under Rec. 709 and must not be under Rec. 601.
        let image = image::RgbImage::from_fn(2, 1, |x, _| {
            image::Rgb(if x == 0 { [255, 0, 255] } else { [0, 101, 0] })
        });
        let grey = grey(DynamicImage::ImageRgb8(image));
        assert_eq!(grey.len(), 1);
        assert!(grey[0][(0, 0)].0[0].abs_diff(grey[0][(1, 0)].0[0]) > 20);
    }

    #[test]
    fn transparent_images_are_read_over_both_theme_backgrounds() {
        // One flat colour everywhere; the "text" is the single opaque pixel.
        let painted = |rgb: [u8; 3]| {
            let mut image =
                image::RgbaImage::from_pixel(4, 1, image::Rgba([rgb[0], rgb[1], rgb[2], 0]));
            image.put_pixel(0, 0, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
            grey(DynamicImage::ImageRgba8(image))
        };
        let shown = |images: &[image::GrayImage]| -> Vec<(u8, u8)> {
            images
                .iter()
                .map(|g| (g[(0, 0)].0[0], g[(1, 0)].0[0]))
                .collect()
        };
        assert_eq!(
            shown(&painted([255, 255, 255])),
            [(255, 255), (255, 0x33)]
        );
        assert_eq!(
            shown(&painted([0x31, 0x33, 0x38])),
            [(50, 255), (50, 0x33)]
        );
        let opaque = grey(DynamicImage::ImageRgba8(
            image::RgbaImage::from_pixel(2, 2, image::Rgba([9, 9, 9, 255])),
        ));
        assert_eq!(opaque.len(), 1);
    }

    #[test]
    fn webp_frame_larger_than_its_canvas_is_refused() {
        let vp8 = |width: u16, height: u16| {
            let mut payload = vec![0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a];
            payload.extend(width.to_le_bytes());
            payload.extend(height.to_le_bytes());
            let mut chunk = b"VP8 ".to_vec();
            chunk.extend((payload.len() as u32).to_le_bytes());
            chunk.extend(payload);
            chunk
        };
        let webp = |chunks: &[u8]| {
            let mut out = b"RIFF".to_vec();
            out.extend((chunks.len() as u32 + 4).to_le_bytes());
            out.extend(b"WEBP");
            out.extend(chunks);
            out
        };
        let vp8x = {
            let mut chunk = b"VP8X".to_vec();
            chunk.extend(10u32.to_le_bytes());
            chunk.extend([0, 0, 0, 0, 99, 0, 0, 99, 0, 0]);
            chunk
        };
        let huge = webp(&[vp8x.clone(), vp8(16383, 16383)].concat());
        assert!(!webp_frames_fit(&huge, 1_000_000));
        let error = decode(&huge, &config(), soon())
            .err()
            .unwrap();
        assert!(error.to_string().contains("WebP"), "{error:?}");
        assert!(webp_frames_fit(
            &webp(&[vp8x.clone(), vp8(100, 100)].concat()),
            1_000_000
        ));
        let mut anmf = b"ANMF".to_vec();
        let frame = vp8(16383, 16383);
        anmf.extend((16 + frame.len() as u32).to_le_bytes());
        anmf.extend([0; 16]);
        anmf.extend(frame);
        assert!(!webp_frames_fit(&webp(&anmf), 1_000_000));
        assert!(webp_frames_fit(b"not a webp", 1));
        // Bytes after the last chunk read as a chunk running past the end; decoders ignore them.
        let small = [vp8x.clone(), vp8(100, 100)].concat();
        assert!(webp_frames_fit(
            &[webp(&small), b"XXXXXXXXXX".to_vec()].concat(),
            1_000_000
        ));
        let mut truncated = webp(&[vp8x.clone(), vp8(16383, 16383)].concat());
        truncated.truncate(truncated.len() - 2);
        truncated.extend([0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0xff, 0x3f, 0xff, 0x3f]);
        assert!(!webp_frames_fit(&truncated, 1_000_000));
        // A frame inside a frame is refused at the second level, however deep it goes.
        let mut nested = vp8(10, 10);
        for _ in 0..1_000 {
            let mut outer = b"ANMF".to_vec();
            outer.extend((16 + nested.len() as u32).to_le_bytes());
            outer.extend([0; 16]);
            outer.extend(nested);
            nested = outer;
        }
        assert!(!webp_frames_fit(&webp(&nested), 1_000_000));
    }

    #[test]
    fn gif_frames_must_fit_their_pixels() {
        let gif = |size: u8, blocks: usize| {
            let mut out = b"GIF89a\x0a\x00\x0a\x00\x00\x00\x00".to_vec();
            out.extend([0x21, 0xf9, 4, 0, 0, 0, 0, 0]);
            out.extend([0x2c, 0, 0, 0, 0, 10, 0, 10, 0, 0, size]);
            for _ in 0..blocks {
                out.push(255);
                out.extend([0u8; 255]);
            }
            out.extend([0, 0x3b]);
            out
        };
        assert!(gif_frames_fit(&gif(2, 2), 1_000_000));
        assert!(!gif_frames_fit(&gif(11, 1), 1_000_000));
        assert!(!gif_frames_fit(&gif(8, 10), 1_000_000));
        let mut truncated = gif(8, 10);
        truncated.truncate(400);
        assert!(gif_frames_fit(&truncated, 1_000_000));
        let mut real = Vec::new();
        let noise = image::RgbaImage::from_fn(300, 200, |x, y| {
            let v = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)) as u8;
            image::Rgba([v, v.rotate_left(3), v.rotate_left(5), 255])
        });
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut real);
        for _ in 0..3 {
            encoder
                .encode_frame(image::Frame::new(noise.clone()))
                .unwrap();
        }
        drop(encoder);
        assert!(gif_frames_fit(&real, 1_000_000));
        assert!(gif_frames_fit(b"not a gif", 1));
    }

    /// Frames as (grey level, ms on screen).
    fn animated(frames: &[(u8, u32)]) -> Vec<u8> {
        let mut gif = Vec::new();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
        for &(level, ms) in frames {
            encoder
                .encode_frame(image::Frame::from_parts(
                    RgbaImage::from_pixel(8, 8, image::Rgba([level, level, level, 255])),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(ms, 1),
                ))
                .unwrap();
        }
        drop(encoder);
        gif
    }

    /// One flat frame per level, as an animated WebP. `between` goes before the last frame.
    fn animated_webp(frames: &[(u8, u32)], loops: u16, between: &[u8]) -> Vec<u8> {
        let chunk = |name: &[u8; 4], data: &[u8]| {
            let mut out = name.to_vec();
            out.extend((data.len() as u32).to_le_bytes());
            out.extend(data);
            out.resize(out.len().next_multiple_of(2), 0);
            out
        };
        let mut body = b"WEBP".to_vec();
        body.extend(chunk(b"VP8X", &[2, 0, 0, 0, 7, 0, 0, 7, 0, 0]));
        let mut control = vec![0; 4];
        control.extend(loops.to_le_bytes());
        body.extend(chunk(b"ANIM", &control));
        for (index, &(level, ms)) in frames.iter().enumerate() {
            let mut still = Vec::new();
            image::codecs::webp::WebPEncoder::new_lossless(&mut still)
                .encode(
                    &[level; 8 * 8 * 3],
                    8,
                    8,
                    image::ExtendedColorType::Rgb8,
                )
                .unwrap();
            let mut frame = vec![0, 0, 0, 0, 0, 0, 7, 0, 0, 7, 0, 0];
            frame.extend(&ms.to_le_bytes()[..3]);
            frame.push(2);
            frame.extend(&still[12..]);
            if index + 1 == frames.len() {
                body.extend(between);
            }
            body.extend(chunk(b"ANMF", &frame));
        }
        chunk(b"RIFF", &body)
    }

    fn levels(decoded: Decoded) -> Vec<u8> {
        decoded
            .images
            .iter()
            .map(|image| image.as_luma8().unwrap().as_raw()[0])
            .collect()
    }

    fn read(bytes: &[u8]) -> Vec<u8> {
        let decoded = decode(bytes, &config(), soon()).unwrap();
        assert_eq!(decoded.missing, None);
        levels(decoded)
    }

    #[test]
    fn a_scam_behind_a_dark_first_frame_is_read_first() {
        let frames = [(20, 20), (200, 60_000)];
        assert_eq!(read(&animated_webp(&frames, 1, &[])), [200, 20]);
        assert_eq!(read(&animated_webp(&frames, 0, &[])), [200, 20]);
        assert_eq!(read(&animated(&frames)), [200, 20]);
        assert_eq!(read(&animated(&[(20, 50)])), [20]);
        // Too alike to tell apart, so the one shown longer is read.
        assert_eq!(read(&animated(&[(20, 20), (40, 60_000)])), [40]);
    }

    #[test]
    fn text_is_told_from_a_blank_frame() {
        let blank = RgbaImage::new(1000, 1000);
        let grey = RgbaImage::from_pixel(1000, 1000, Rgba([128, 128, 128, 255]));
        assert!(looks_alike(&look(&grey), &look(&grey)));
        assert!(!looks_alike(&look(&blank), &look(&grey)));
        // One pixel in fifty, as in a short line of text.
        let text = RgbaImage::from_fn(1000, 1000, |x, y| {
            if y < 200 && x % 10 == 0 { Rgba([255; 4]) } else { *grey.get_pixel(x, y) }
        });
        assert!(!looks_alike(&look(&text), &look(&grey)));
    }

    #[test]
    fn blank_frames_around_a_scam_do_not_crowd_it_out() {
        // Dark ones that differ slightly, some of them longer than the scam.
        let mut frames: Vec<(u8, u32)> = (0..12)
            .map(|n| (n * 2, 3_000))
            .collect();
        frames.insert(9, (200, 2_900));
        assert!(read(&animated_webp(&frames, 0, &[])).contains(&200));
        let mut frames = vec![(20, 20), (200, 60_000)];
        frames.extend([(10, 61_000), (60, 61_000), (110, 61_000), (160, 61_000)].repeat(3));
        assert!(read(&animated_webp(&frames, 0, &[])).contains(&200));
        // Dark at every tenth of a second, the scam in between.
        let mut frames = vec![(20, 110)];
        frames.extend([(200, 89), (20, 11)].repeat(40));
        assert_eq!(read(&animated_webp(&frames, 0, &[])), [200, 20]);
    }

    #[test]
    fn the_picture_an_animation_stops_on_is_read() {
        // Few enough to be read anyway, off every sample point, and after the first minute.
        assert_eq!(
            read(&animated(&[(20, 900), (100, 800), (255, 50)]))[0],
            255
        );
        for lead in [330, 9_000] {
            let mut frames: Vec<(u8, u32)> = (0..10)
                .map(|n| (n * 25, lead))
                .collect();
            frames.push((255, 50));
            assert_eq!(read(&animated(&frames))[0], 255);
            assert_eq!(read(&animated_webp(&frames, 1, &[]))[0], 255);
        }
    }

    #[test]
    fn a_long_animation_is_sampled_evenly() {
        // Each frame's rows spell its number, so all 200 are different pictures.
        let mut gif = Vec::new();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
        for n in 0..200u32 {
            let picture = RgbaImage::from_fn(8, 8, |_, y| {
                let level = if (n >> y) & 1 == 1 { 255 } else { 0 };
                Rgba([level, level, level, 255])
            });
            encoder
                .encode_frame(image::Frame::from_parts(
                    picture,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(40, 1),
                ))
                .unwrap();
        }
        drop(encoder);
        let mut read: Vec<u32> = decode(&gif, &config(), soon())
            .unwrap()
            .images
            .iter()
            .map(|image| {
                let rows = image.as_luma8().unwrap();
                (0..8)
                    .map(|y| u32::from(rows.get_pixel(0, y)[0] > 128) << y)
                    .sum()
            })
            .collect();
        read.sort_unstable();
        assert!(read.len() <= MAX_FRAMES + 1, "{read:?}");
        assert_eq!(
            (read[0], read[read.len() - 1]),
            (0, 199),
            "{read:?}"
        );
        assert!(
            read.windows(2)
                .all(|pair| pair[1] - pair[0] <= 40),
            "{read:?}"
        );
    }

    #[test]
    fn an_animation_that_cannot_be_read_in_full_says_so() {
        let frames = [(20, 20), (200, 60_000)];
        let missing = |bytes: &[u8], deadline| {
            let decoded = decode(bytes, &config(), deadline).unwrap();
            assert!(decoded.missing.is_some());
            levels(decoded)
        };
        // Players skip a chunk they don't know between frames; the decoder stops at it.
        let odd = animated_webp(&frames, 1, b"JUNK\x02\0\0\0ab");
        assert_eq!(missing(&odd, soon()), [20]);
        assert_eq!(missing(&animated(&frames), Instant::now()), [20]);
    }

    #[test]
    fn animations_the_decoder_draws_wrongly_are_told_apart() {
        let png = |interlaced: u8, disposals: &[u8]| {
            let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
            let mut chunk = |name: &[u8; 4], data: &[u8]| {
                out.extend((data.len() as u32).to_be_bytes());
                out.extend(name);
                out.extend(data);
                out.extend([0; 4]);
            };
            chunk(
                b"IHDR",
                &[0, 0, 0, 8, 0, 0, 0, 8, 8, 6, 0, 0, interlaced],
            );
            for &dispose in disposals {
                let mut control = [0; 26];
                control[24] = dispose;
                chunk(b"fcTL", &control);
                chunk(b"fdAT", b"abc");
            }
            misdrawn(&out)
        };
        assert!(png(1, &[0]));
        assert!(png(0, &[0, 1, 2]));
        assert!(!png(0, &[2, 2, 0, 1, 1, 0, 2]));
        // Frames as (side, flags, kind of image data) on a canvas of 8x8.
        let webp = |frames: &[(u8, u8, &[u8; 4])]| {
            let mut out = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x02\0\0\0\x07\0\0\x07\0\0".to_vec();
            for &(side, flags, kind) in frames {
                out.extend(b"ANMF\x15\0\0\0\0\0\0\0\0\0");
                out.extend([side - 1, 0, 0, side - 1, 0, 0, 100, 0, 0, flags]);
                out.extend(kind);
                out.extend([0; 2]);
            }
            misdrawn(&out)
        };
        assert!(webp(&[
            (8, 0, b"VP8 "),
            (2, 1, b"VP8 "),
            (8, 0, b"ALPH")
        ]));
        assert!(!webp(&[
            (8, 0, b"VP8 "),
            (2, 1, b"VP8 "),
            (8, 0, b"VP8 ")
        ]));
        assert!(!webp(&[
            (8, 0, b"VP8L"),
            (2, 1, b"VP8L"),
            (8, 2, b"VP8L")
        ]));
        assert!(!webp(&[
            (8, 1, b"VP8L"),
            (8, 0, b"VP8L"),
            (2, 1, b"VP8L"),
            (4, 0, b"VP8L")
        ]));
    }

    #[test]
    fn an_animated_png_is_read() {
        // 8x8, a dark frame for 20 ms, then a bright one for a minute.
        assert_eq!(
            read(include_bytes!("../../tests/fixtures/decoy.png")),
            [200, 20]
        );
    }

    #[test]
    fn gif_frame_larger_than_its_screen_is_refused() {
        let mut gif = Vec::new();
        DynamicImage::new_rgba8(1, 1)
            .write_to(
                &mut std::io::Cursor::new(&mut gif),
                image::ImageFormat::Gif,
            )
            .unwrap();
        let descriptor = gif
            .iter()
            .position(|&b| b == 0x2C)
            .unwrap();
        let huge = 11_000u16.to_le_bytes();
        gif[descriptor + 5..descriptor + 7].copy_from_slice(&huge);
        gif[descriptor + 7..descriptor + 9].copy_from_slice(&huge);
        let error = decode(&gif, &config(), soon())
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("over the pixel limit"),
            "{error:?}"
        );
        // An empty screen, with a frame that isn't.
        gif[descriptor + 5..descriptor + 9].copy_from_slice(&[1, 0, 1, 0]);
        gif[6..10].fill(0);
        assert!(decode(&gif, &config(), soon()).is_err());
    }

    #[test]
    fn scam_samples_block_and_safe_samples_allow() {
        let (Some(models), Some(samples)) = (
            std::env::var_os("OCRS_MODELS_DIR"),
            std::env::var_os("SCAM_SAMPLES_DIR"),
        ) else {
            eprintln!(
                "skipping: set OCRS_MODELS_DIR and SCAM_SAMPLES_DIR to run the OCR sample check"
            );
            return;
        };
        let engine = Engine::load(Path::new(&models)).unwrap();
        let config =
            ScamConfig { max_image_width: 1600, max_decoded_pixels: 16_777_216, ..config() };
        for entry in std::fs::read_dir(samples).unwrap() {
            let path = entry.unwrap().path();
            let name = path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let Decoded { images, missing } =
                decode(&std::fs::read(&path).unwrap(), &config, soon()).unwrap();
            assert_eq!(missing, None, "{name}");
            let deadline = Instant::now() + Duration::from_secs(60);
            let (action, text) = images
                .iter()
                .map(|image| {
                    let (text, _) = engine
                        .read(image, &config, deadline)
                        .unwrap();
                    let score = score_text(
                        &text,
                        config.block_threshold,
                        config.review_threshold,
                    );
                    (score.risk, score.action, text)
                })
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, action, text)| (action, text))
                .unwrap();
            let expected = if name.starts_with("safe") { Action::Allow } else { Action::Block };
            assert_eq!(action, expected, "{name}: {text}");
        }
    }
}
