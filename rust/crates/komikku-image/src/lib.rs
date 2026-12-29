//! Header-only image inspection and processing *plans*.
//!
//! Format probing parses just enough of each container header to learn
//! pixel dimensions (and, where cheap, whether the image is animated)
//! without decoding any pixels — the same information Kotlin obtains from
//! `BitmapFactory.Options(inJustDecodeBounds = true)`, but out of the JVM
//! heap and without reading the whole file into a `Buffer` first. Probing a
//! path reads at most the first 1 MiB, and typically a few hundred bytes.
//!
//! Split planning mirrors Kotlin `ImageUtil` thresholds exactly:
//! an image is "tall" when `height / width > 3` (integer division), and the
//! optimal part height is a caller-supplied device value (Kotlin passes
//! `displayMaxHeight * 2`). Kotlin still performs the actual region decode
//! with `BitmapRegionDecoder` when a split is needed, because that decoder
//! is Android-native and operates on file descriptors already.
//!
//! Crop/double-page/thumbnail helpers are pure functions over dimensions
//! or tightly-packed RGBA8 buffers, so they are fully host-testable.

use std::io::Read;
use std::path::Path;

/// How many leading bytes [probe_path] reads. Headers (including JPEG SOF
/// after EXIF blobs and APNG/WebP animation chunks) live well inside this.
const PROBE_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    /// Lowercase format id: "png", "jpeg", "gif", "webp".
    pub format: &'static str,
    pub width: u32,
    pub height: u32,
    pub animated: bool,
}

fn be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset + 2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
}

fn be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn le_u24(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 3)
        .map(|s| s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16)
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle)
}

fn probe_png(bytes: &[u8], require_terminator: bool) -> Option<ImageInfo> {
    // 8-byte signature, then IHDR: length(4) "IHDR"(4) width(4) height(4).
    let width = be_u32(bytes, 16)?;
    let height = be_u32(bytes, 20)?;
    if width == 0 || height == 0 {
        return None;
    }
    // APNG detection by walking chunk headers (length + type) up to the
    // first IDAT. Use checked arithmetic (32-bit ABI safety). When called
    // progressively from probe_path with a partial window, bail with None
    // so the buffer grows past large iCCP/eXIf/tEXt chunks instead of
    // misclassifying APNGs as static.
    let mut animated = false;
    let mut saw_terminator = false;
    let mut offset = 8usize;
    while offset + 8 <= bytes.len() {
        let length = be_u32(bytes, offset)? as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        if chunk_type == b"acTL" {
            animated = true;
            saw_terminator = true;
            break;
        }
        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            saw_terminator = true;
            break;
        }
        let step = 12usize.checked_add(length)?;
        offset = offset.checked_add(step)?;
    }
    if require_terminator && !saw_terminator && bytes.len() < PROBE_LIMIT {
        return None;
    }
    Some(ImageInfo {
        format: "png",
        width,
        height,
        animated,
    })
}

fn probe_jpeg(bytes: &[u8]) -> Option<ImageInfo> {
    let mut offset = 2usize; // SOI already verified by caller
    while offset + 4 <= bytes.len() {
        // Skip padding 0xFF bytes, then read the marker byte.
        if bytes[offset] != 0xFF {
            return None;
        }
        while offset < bytes.len() && bytes[offset] == 0xFF {
            offset += 1;
        }
        let marker = *bytes.get(offset)?;
        offset += 1;
        match marker {
            // Standalone markers without a length field.
            0x01 | 0xD0..=0xD9 => {
                if marker == 0xD9 {
                    return None; // EOI before any SOF
                }
                continue;
            }
            _ => {}
        }
        let length = be_u16(bytes, offset)? as usize;
        if length < 2 || offset + length > bytes.len() + 2 {
            // Segment may extend past the probe window only if it is not a
            // SOF; a truncated SOF is unrecoverable for our purposes.
            if !(0xC0..=0xCF).contains(&marker) || marker == 0xC4 || marker == 0xC8 || marker == 0xCC {
                return None;
            }
        }
        let is_sof = (0xC0..=0xCF).contains(&marker)
            && marker != 0xC4 // DHT
            && marker != 0xC8 // JPG
            && marker != 0xCC; // DAC
        if is_sof {
            // Segment data: precision(1) height(2) width(2).
            let height = be_u16(bytes, offset + 3)?;
            let width = be_u16(bytes, offset + 5)?;
            if width == 0 || height == 0 {
                return None;
            }
            return Some(ImageInfo {
                format: "jpeg",
                width: width as u32,
                height: height as u32,
                animated: false,
            });
        }
        if marker == 0xDA {
            return None; // SOS: scan data starts, no SOF seen
        }
        if length < 2 {
            return None;
        }
        offset += length;
    }
    None
}

fn probe_gif(bytes: &[u8]) -> Option<ImageInfo> {
    let width = le_u16(bytes, 6)?;
    let height = le_u16(bytes, 8)?;
    if width == 0 || height == 0 {
        return None;
    }
    let animated = contains(bytes, b"NETSCAPE2.0");
    Some(ImageInfo {
        format: "gif",
        width: width as u32,
        height: height as u32,
        animated,
    })
}

fn probe_webp(bytes: &[u8]) -> Option<ImageInfo> {
    let chunk = bytes.get(12..16)?;
    match chunk {
        b"VP8X" => {
            // flags(1) reserved(3) width-1(3 LE) height-1(3 LE); flag bit 1 = animated.
            let flags = *bytes.get(20)?;
            let width = le_u24(bytes, 24)? + 1;
            let height = le_u24(bytes, 27)? + 1;
            Some(ImageInfo {
                format: "webp",
                width,
                height,
                animated: flags & 0x02 != 0,
            })
        }
        b"VP8 " => {
            // Lossy: frame tag(3), magic 9d 01 2a(3), then 14-bit dims.
            if bytes.get(23..26) != Some(&[0x9D, 0x01, 0x2A]) {
                return None;
            }
            let width = le_u16(bytes, 26)? as u32 & 0x3FFF;
            let height = le_u16(bytes, 28)? as u32 & 0x3FFF;
            if width == 0 || height == 0 {
                return None;
            }
            Some(ImageInfo {
                format: "webp",
                width,
                height,
                animated: false,
            })
        }
        b"VP8L" => {
            // Signature byte 0x2f, then width-1/height-1 as 14-bit LE fields.
            if bytes.get(20) != Some(&0x2F) {
                return None;
            }
            let packed = le_u32(bytes, 21)?;
            let width = (packed & 0x3FFF) + 1;
            let height = ((packed >> 14) & 0x3FFF) + 1;
            Some(ImageInfo {
                format: "webp",
                width,
                height,
                animated: false,
            })
        }
        _ => None,
    }
}

fn probe_bytes_inner(bytes: &[u8], require_png_terminator: bool) -> Option<ImageInfo> {
    if bytes.len() >= 24 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return probe_png(bytes, require_png_terminator);
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        return probe_jpeg(bytes);
    }
    if bytes.len() >= 10 && &bytes[..4] == b"GIF8" {
        return probe_gif(bytes);
    }
    if bytes.len() >= 16 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return probe_webp(bytes);
    }
    None
}

/// Probes an image from leading bytes only (header parsing; no pixel decode).
/// Returns `None` for unrecognized or truncated input instead of guessing.
pub fn probe_bytes(bytes: &[u8]) -> Option<ImageInfo> {
    probe_bytes_inner(bytes, false)
}

/// Probes a file by reading only as much of its header as needed:
/// starts at 4 KiB (enough for PNG/GIF/WebP headers and most JPEG SOF
/// scans) and grows through 64 KiB / 256 KiB to the [PROBE_LIMIT] cap
/// only while the probe keeps failing. The common case allocates 4 KiB
/// instead of the old unconditional 1 MiB.
pub fn probe_path(path: &Path) -> Option<ImageInfo> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = vec![0u8; 4096];
    let mut read = file.read(&mut header).ok()?;
    if let Some(info) = probe_bytes_inner(&header[..read], read == 4096) {
        return Some(info);
    }
    for cap in [64 * 1024usize, 256 * 1024, PROBE_LIMIT] {
        if read >= cap {
            continue;
        }
        header.resize(cap, 0);
        match file.read(&mut header[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => break,
        }
        let require_term = cap < PROBE_LIMIT && read == cap;
        if let Some(info) = probe_bytes_inner(&header[..read], require_term) {
            return Some(info);
        }
    }
    probe_bytes(&header[..read])
}

// ---------------------------------------------------------------------------
// Tall-strip split planning (mirrors Kotlin ImageUtil.splitData math)
// ---------------------------------------------------------------------------

/// One horizontal slice of a split tall image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitPart {
    pub index: u32,
    pub top_offset: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitPlan {
    pub needs_split: bool,
    pub parts: Vec<SplitPart>,
}

/// Kotlin `isTallImage`: `(height / width) > 3` with integer division.
pub fn is_tall(width: u32, height: u32) -> bool {
    width > 0 && (height / width) > 3
}

/// Plans how a tall image would be sliced, mirroring Kotlin's `splitData`:
/// `partCount = (height - 1) / optimalHeight + 1`, even slices, with the
/// last part absorbing any remainder — except Kotlin stops early once the
/// accumulated bottom reaches the image height, which this reproduces by
/// construction (slices always tile `[0, height)` exactly).
///
/// `optimal_height` is the caller's device value (Kotlin passes display max
/// height × 2). Animated images never need splitting. Non-tall images still
/// return their would-be slices with `needs_split = false` so callers can
/// log the plan without special-casing.
pub fn plan_split(info: &ImageInfo, optimal_height: u32) -> SplitPlan {
    let optimal = optimal_height.max(1);
    let needs_split = !info.animated && is_tall(info.width, info.height);
    if info.height == 0 {
        return SplitPlan {
            needs_split: false,
            parts: Vec::new(),
        };
    }
    let part_count = (info.height - 1) / optimal + 1;
    let base_height = info.height / part_count;
    let mut parts = Vec::with_capacity(part_count as usize);
    for index in 0..part_count {
        let top_offset = index * base_height;
        let mut height = base_height.min(info.height - top_offset);
        if index == part_count - 1 {
            height = info.height - top_offset;
        }
        parts.push(SplitPart {
            index,
            top_offset,
            height,
        });
    }
    SplitPlan { needs_split, parts }
}

/// Default optimal part height used when a caller has no device value
/// (2 × a typical 1080p-class display height). Kotlin passes its real
/// device value; this only backs the probe's advisory `suggested_parts`.
pub const DEFAULT_OPTIMAL_PART_HEIGHT: u32 = 2000;

// ---------------------------------------------------------------------------
// Crop / double-page / thumbnail planning
// ---------------------------------------------------------------------------

/// Samples the 4 corners and picks the majority/first corner color so a
/// single noisy corner pixel does not disable margin cropping.
fn corner_background_rgb(rgba: &[u8], width: u32, height: u32) -> (u8, u8, u8) {
    let at = |x: u32, y: u32| -> (u8, u8, u8) {
        let i = (y as usize * width as usize + x as usize) * 4;
        (rgba[i], rgba[i + 1], rgba[i + 2])
    };
    let c = [
        at(0, 0),
        at(width - 1, 0),
        at(0, height - 1),
        at(width - 1, height - 1),
    ];
    let close = |a: (u8, u8, u8), b: (u8, u8, u8)| {
        a.0.abs_diff(b.0) <= 4 && a.1.abs_diff(b.1) <= 4 && a.2.abs_diff(b.2) <= 4
    };
    for &cand in &c {
        if c.iter().filter(|&&other| close(cand, other)).count() >= 2 {
            return cand;
        }
    }
    c[0]
}

/// Bounding box `(x, y, width, height)` of pixels that differ from the
/// corner (background) color by more than `threshold` in any RGB channel,
/// for tightly-packed RGBA8 data. Scans inward from the 4 edges so pages
/// with small margins exit immediately without scanning interior pixels.
pub fn find_crop_rect(
    rgba: &[u8],
    width: u32,
    height: u32,
    threshold: u8,
) -> Option<(u32, u32, u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if rgba.len() != expected {
        return None;
    }
    let (bg_r, bg_g, bg_b) = corner_background_rgb(rgba, width, height);
    let w = width as usize;
    let h = height as usize;
    let row_stride = w * 4;
    let differs = |pixel: &[u8]| -> bool {
        pixel[0].abs_diff(bg_r) > threshold
            || pixel[1].abs_diff(bg_g) > threshold
            || pixel[2].abs_diff(bg_b) > threshold
    };

    let mut min_y = 0usize;
    'top: while min_y < h {
        let row = &rgba[min_y * row_stride..(min_y + 1) * row_stride];
        for px in row.chunks_exact(4) {
            if differs(px) {
                break 'top;
            }
        }
        min_y += 1;
    }
    if min_y == h {
        return None;
    }

    let mut max_y = h - 1;
    'bottom: while max_y > min_y {
        let row = &rgba[max_y * row_stride..(max_y + 1) * row_stride];
        for px in row.chunks_exact(4) {
            if differs(px) {
                break 'bottom;
            }
        }
        max_y -= 1;
    }

    let mut min_x = w;
    for y in min_y..=max_y {
        let row = &rgba[y * row_stride..(y + 1) * row_stride];
        for x in 0..min_x {
            if differs(&row[x * 4..x * 4 + 4]) {
                min_x = x;
                break;
            }
        }
        if min_x == 0 {
            break;
        }
    }

    let mut max_x = min_x;
    for y in min_y..=max_y {
        let row = &rgba[y * row_stride..(y + 1) * row_stride];
        for x in (max_x + 1..w).rev() {
            if differs(&row[x * 4..x * 4 + 4]) {
                max_x = x;
                break;
            }
        }
        if max_x == w - 1 {
            break;
        }
    }

    Some((
        min_x as u32,
        min_y as u32,
        (max_x - min_x + 1) as u32,
        (max_y - min_y + 1) as u32,
    ))
}

/// Heuristic double-page spread detection: noticeably wider than tall.
/// Used only as a *hint* (reader layouts must stay authoritative).
pub fn is_double_page(width: u32, height: u32) -> bool {
    height > 0 && width as u64 > height as u64 * 13 / 10
}

/// Aspect-preserving thumbnail size fitting inside `(max_width, max_height)`
/// without upscaling. Zero inputs yield `(0, 0)`; results are at least 1px
/// on each axis when the source is non-empty.
pub fn thumbnail_dims(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_width == 0 || max_height == 0 {
        return (0, 0);
    }
    if width <= max_width && height <= max_height {
        return (width, height);
    }
    let scale = (max_width as f64 / width as f64).min(max_height as f64 / height as f64);
    let out_w = ((width as f64 * scale) as u32).max(1);
    let out_h = ((height as f64 * scale) as u32).max(1);
    (out_w.min(max_width).max(1), out_h.min(max_height).max(1))
}

// ---------------------------------------------------------------------------
// Pixel pipeline (Phase 11): decode -> optional safe crop -> optional WebP
// ---------------------------------------------------------------------------

/// Options for [process_image_bytes].
#[derive(Clone, Copy, Debug)]
pub struct ProcessOptions {
    /// Auto-crop uniform background margins (bounded, never destructive).
    pub crop_margins: bool,
    /// Per-channel tolerance for "same as background" crop detection.
    pub crop_threshold: u8,
    /// Transcode to WebP when the result is smaller than the input.
    /// `None` keeps the source format. The quality value is retained for
    /// API compatibility: `image` 0.25 ships only a lossless WebP
    /// encoder, so transcoding is lossless today (skip-if-larger still
    /// applies); a future lossy encoder can honor the value directly.
    pub to_webp_quality: Option<u8>,
    /// Hard pixel ceiling for decode; larger images keep their original
    /// bytes (tall manhwa strips stay on the Android region decoder).
    pub max_pixels: u64,
}

impl Default for ProcessOptions {
    fn default() -> Self {
        Self {
            crop_margins: false,
            crop_threshold: 8,
            to_webp_quality: None,
            max_pixels: 64_000_000,
        }
    }
}

fn decode_guarded(input: &[u8], max_pixels: u64) -> Option<image::DynamicImage> {
    let info = probe_bytes(input)?;
    if info.animated {
        return None;
    }
    let pixels = info.width as u64 * info.height as u64;
    if pixels == 0 || pixels > max_pixels {
        return None;
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(input))
        .with_guessed_format()
        .ok()?;
    reader.decode().ok()
}

fn encode_same_format(img: &image::DynamicImage, format: &str) -> Option<Vec<u8>> {
    use image::ImageEncoder as _;
    match format {
        "png" => {
            let rgba = img.to_rgba8();
            let mut out = Vec::new();
            let encoder = image::codecs::png::PngEncoder::new(&mut out);
            encoder
                .write_image(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .ok()?;
            Some(out)
        }
        "jpeg" => {
            let rgb = img.to_rgb8();
            let mut out = Vec::new();
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
            encoder
                .write_image(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .ok()?;
            Some(out)
        }
        "webp" => encode_webp(img),
        _ => None,
    }
}

fn encode_webp(img: &image::DynamicImage) -> Option<Vec<u8>> {
    use image::ImageEncoder as _;
    let rgba = img.to_rgba8();
    let mut out = Vec::new();
    // image 0.25's WebP encoder is lossless-only (the lossy API was
    // removed after 0.24); callers keep skip-if-larger semantics.
    let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut out);
    encoder
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
    Some(out)
}

/// Runs the bounded pixel pipeline over one encoded image. Returns the
/// optimized bytes, or `None` when the original must be kept verbatim:
/// animated/oversized/undecodable inputs, unsafe or empty crops, WebP
/// transcodes that are not smaller, and no-op option sets.
pub fn process_image_bytes(input: &[u8], options: &ProcessOptions) -> Option<Vec<u8>> {
    let info = probe_bytes(input)?;
    // JPEG fast path: `image` 0.25 has no lossy WebP encoder, so a JPEG
    // that is not being cropped can only be copied through untouched
    // (lossless-WebP re-encode of a JPEG is never smaller in practice).
    // Skipping before decode saves the whole pixel pipeline on the
    // common color-manhwa case. PNGs still take the transcode path.
    if info.format == "jpeg" && !options.crop_margins {
        return None;
    }
    let mut img = decode_guarded(input, options.max_pixels)?;
    let mut changed = false;

    if options.crop_margins {
        let (width, height) = (img.width(), img.height());
        let rgba = img.to_rgba8();
        if let Some((x, y, w, h)) =
            find_crop_rect(rgba.as_raw(), width, height, options.crop_threshold)
        {
            // Safety bounds: never crop a page to a sliver or to nothing.
            // Blank pages already yield None from find_crop_rect; here we
            // additionally require >= 25% remaining area and >= 16 px edges.
            let kept_area = w as u64 * h as u64;
            let total_area = width as u64 * height as u64;
            let is_full = x == 0 && y == 0 && w == width && h == height;
            if !is_full && w >= 16 && h >= 16 && total_area > 0 && kept_area * 4 >= total_area {
                img = img.crop_imm(x, y, w, h);
                changed = true;
            }
        }
    }

    // Uncropped JPEGs keep their original bytes even after a crop-enabled
    // decode: no pixels changed, and lossless WebP cannot beat the JPEG.
    if info.format == "jpeg" && !changed {
        return None;
    }
    if options.to_webp_quality.is_some() {
        if info.format != "webp" {
            if let Some(encoded) = encode_webp(&img) {
                if encoded.len() < input.len() {
                    return Some(encoded);
                }
            }
        }
    }
    if changed {
        // Crop-only optimization: re-encode in the source format and keep
        // the result only when it actually shrinks the entry.
        let encoded = encode_same_format(&img, info.format)?;
        if encoded.len() < input.len() {
            return Some(encoded);
        }
    }
    None
}

/// Outcome of a successful thumbnail generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThumbReport {
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

/// Generates a cover thumbnail from `src` into `dst` (tmp + atomic rename):
/// decode off-heap, aspect-preserving downscale into the requested box
/// (never upscaled), JPEG q85 encode. Returns `Err` with a short reason
/// for animated/oversized/undecodable sources so Kotlin can fall back to
/// its normal cover loading untouched.
fn unique_tmp_path(dst: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut text = dst.as_os_str().to_os_string();
    text.push(format!(".tmp.{pid}.{seq}"));
    std::path::PathBuf::from(text)
}

pub fn make_thumbnail_from_file(
    src: &Path,
    dst: &Path,
    max_width: u32,
    max_height: u32,
) -> Result<ThumbReport, String> {
    use image::ImageEncoder as _;

    let bytes = std::fs::read(src).map_err(|e| format!("read: {e}"))?;
    let img = decode_guarded(&bytes, 64_000_000)
        .ok_or_else(|| "unsupported or oversized source".to_string())?;
    let (target_w, target_h) = thumbnail_dims(img.width(), img.height(), max_width, max_height);
    if target_w == 0 || target_h == 0 {
        return Err("degenerate thumbnail bounds".to_string());
    }
    let thumb = img.thumbnail(target_w, target_h);
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
    match &thumb {
        image::DynamicImage::ImageRgb8(rgb) => encoder
            .write_image(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("encode: {e}"))?,
        _ => {
            let rgb = thumb.to_rgb8();
            encoder
                .write_image(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|e| format!("encode: {e}"))?;
        }
    }

    let tmp_path = unique_tmp_path(dst);
    std::fs::write(&tmp_path, &out).map_err(|e| format!("write: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp_path, dst) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("rename: {e}"));
    }
    Ok(ThumbReport {
        width: thumb.width(),
        height: thumb.height(),
        bytes: out.len() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(width: u32, height: u32, animated: bool) -> Vec<u8> {
        // Spec-shaped chunks (length + type + data + CRC placeholder;
        // the probe walks lengths and never verifies CRCs).
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]); // bit depth, color type, compression, filter, interlace
        bytes.extend_from_slice(&[0, 0, 0, 0]); // IHDR CRC (unchecked)
        if animated {
            bytes.extend_from_slice(&8u32.to_be_bytes());
            bytes.extend_from_slice(b"acTL");
            bytes.extend_from_slice(&[0u8; 8]); // num_frames + num_plays
            bytes.extend_from_slice(&[0, 0, 0, 0]); // CRC (unchecked)
        }
        bytes
    }

    #[test]
    fn png_actl_inside_idat_data_is_not_animated() {
        // The bytes "acTL" inside compressed pixel data must not read
        // as an animation control chunk (the old raw scan false-holed).
        let mut bytes = png_bytes(10, 10, false);
        bytes.extend_from_slice(&8u32.to_be_bytes());
        bytes.extend_from_slice(b"IDAT");
        bytes.extend_from_slice(b"xxacTLyy");
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        let info = probe_bytes(&bytes).expect("png probe");
        assert!(!info.animated);
    }

    fn jpeg_bytes(width: u16, height: u16) -> Vec<u8> {
        // SOI, APP0 segment, then SOF0 segment.
        let mut bytes = vec![0xFF, 0xD8];
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        bytes.extend_from_slice(b"JFIF\0");
        bytes.extend_from_slice(&[1, 1, 0, 0, 1, 0, 1, 0, 0]);
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 8]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        bytes
    }

    fn gif_bytes(width: u16, height: u16, animated: bool) -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&[0x70, 0, 0]);
        if animated {
            bytes.extend_from_slice(b"NETSCAPE2.0");
        }
        bytes
    }

    fn webp_vp8x_bytes(width: u32, height: u32, animated: bool) -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&22u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBPVP8X");
        bytes.extend_from_slice(&10u32.to_le_bytes());
        bytes.push(if animated { 0x02 } else { 0x00 });
        bytes.extend_from_slice(&[0, 0, 0]);
        bytes.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        bytes.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        bytes
    }

    #[test]
    fn probes_png_dimensions_and_apng_flag() {
        let info = probe_bytes(&png_bytes(800, 1200, false)).expect("png probe");
        assert_eq!(info.format, "png");
        assert_eq!((info.width, info.height, info.animated), (800, 1200, false));
        let animated = probe_bytes(&png_bytes(800, 1200, true)).expect("apng probe");
        assert!(animated.animated);
    }

    #[test]
    fn probes_jpeg_dimensions_after_app_segment() {
        let info = probe_bytes(&jpeg_bytes(1440, 8100)).expect("jpeg probe");
        assert_eq!(info.format, "jpeg");
        assert_eq!((info.width, info.height), (1440, 8100));
        assert!(!info.animated);
    }

    #[test]
    fn probes_gif_and_webp_headers() {
        let gif = probe_bytes(&gif_bytes(320, 480, true)).expect("gif probe");
        assert_eq!((gif.format, gif.width, gif.height, gif.animated), ("gif", 320, 480, true));
        let webp = probe_bytes(&webp_vp8x_bytes(1024, 1536, false)).expect("webp probe");
        assert_eq!((webp.format, webp.width, webp.height, webp.animated), ("webp", 1024, 1536, false));
        let animated_webp = probe_bytes(&webp_vp8x_bytes(1024, 1536, true)).expect("webp probe");
        assert!(animated_webp.animated);
    }

    #[test]
    fn probes_reject_garbage_and_truncation() {
        assert_eq!(probe_bytes(b"not an image at all"), None);
        assert_eq!(probe_bytes(&png_bytes(10, 10, false)[..12]), None);
        assert_eq!(probe_bytes(&[0xFF, 0xD8, 0xFF]), None);
    }

    #[test]
    fn split_plan_mirrors_kotlin_tall_detection() {
        assert!(is_tall(800, 3200)); // 4 > 3
        assert!(!is_tall(800, 2400)); // exactly 3, integer division
        assert!(!is_tall(800, 3000)); // 3 (3.75 truncated)
        assert!(!is_tall(0, 3000));

        let tall = ImageInfo { format: "jpeg", width: 800, height: 5000, animated: false };
        let plan = plan_split(&tall, 2000);
        assert!(plan.needs_split);
        // partCount = (5000-1)/2000+1 = 3; base = 1666; last absorbs remainder.
        assert_eq!(plan.parts.len(), 3);
        assert_eq!(plan.parts[0], SplitPart { index: 0, top_offset: 0, height: 1666 });
        assert_eq!(plan.parts[2], SplitPart { index: 2, top_offset: 3332, height: 1668 });

        let animated = ImageInfo { animated: true, ..tall };
        assert!(!plan_split(&animated, 2000).needs_split);

        let short = ImageInfo { format: "jpeg", width: 800, height: 1000, animated: false };
        let short_plan = plan_split(&short, 2000);
        assert!(!short_plan.needs_split);
        assert_eq!(short_plan.parts.len(), 1);
    }

    #[test]
    fn crop_rect_finds_content_bounding_box() {
        // 4x3 image, white background, black 2x1 content at (2,1).
        let mut rgba = vec![255u8; 4 * 3 * 4];
        let at = |x: usize, y: usize| (y * 4 + x) * 4;
        for x in 2..4 {
            rgba[at(x, 1)] = 0;
            rgba[at(x, 1) + 1] = 0;
            rgba[at(x, 1) + 2] = 0;
        }
        assert_eq!(find_crop_rect(&rgba, 4, 3, 8), Some((2, 1, 2, 1)));
        // Uniform image: nothing to crop.
        assert_eq!(find_crop_rect(&vec![255u8; 4 * 3 * 4], 4, 3, 8), None);
        // Size mismatch is rejected rather than misread.
        assert_eq!(find_crop_rect(&rgba, 5, 3, 8), None);
    }

    fn encode_png(img: &image::DynamicImage) -> Vec<u8> {
        use image::ImageEncoder as _;
        let rgba = img.to_rgba8();
        let mut out = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut out);
        encoder
            .write_image(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                image::ExtendedColorType::Rgba8,
            )
            .expect("png encode");
        out
    }

    #[test]
    fn crop_pipeline_shrinks_white_margins_safely() {
        // 120x120 white page with a 60x60 black block centered.
        let mut img = image::RgbaImage::from_pixel(120, 120, image::Rgba([255, 255, 255, 255]));
        for y in 30..90 {
            for x in 30..90 {
                img.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
            }
        }
        let png = encode_png(&image::DynamicImage::ImageRgba8(img));
        let options = ProcessOptions {
            crop_margins: true,
            ..ProcessOptions::default()
        };
        let processed = process_image_bytes(&png, &options).expect("crop produces output");
        let info = probe_bytes(&processed).expect("probe processed");
        assert_eq!((info.width, info.height), (60, 60));
        assert!(processed.len() < png.len(), "cropped output must shrink");

        // Blank page: no crop, original kept.
        let blank = encode_png(&image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            40,
            40,
            image::Rgba([255, 255, 255, 255]),
        )));
        assert_eq!(process_image_bytes(&blank, &options), None);
    }

    #[test]
    fn process_jpeg_uncropped_is_skipped_without_decode() {
        // Real JPEG bytes via the image crate encoder.
        let img = image::DynamicImage::new_rgb8(16, 16);
        let mut jpeg = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut jpeg);
            img.write_to(&mut cursor, image::ImageFormat::Jpeg).unwrap();
        }
        assert_eq!(probe_bytes(&jpeg).unwrap().format, "jpeg");
        // Crop off: skipped before any decode (passthrough).
        let plain = ProcessOptions {
            to_webp_quality: Some(80),
            ..ProcessOptions::default()
        };
        assert!(process_image_bytes(&jpeg, &plain).is_none());
        // Crop on but nothing to trim (solid color): still passthrough.
        let cropping = ProcessOptions {
            crop_margins: true,
            to_webp_quality: Some(80),
            ..ProcessOptions::default()
        };
        assert!(process_image_bytes(&jpeg, &cropping).is_none());
    }

    #[test]
    fn webp_transcode_wins_against_fast_png() {
        // Deterministic gradient+noise, saved as a deliberately
        // fast-compressed (bloated) PNG: the lossless WebP encoder must
        // beat it, which also proves skip-if-larger keeps the original
        // whenever WebP cannot win.
        let mut state: u32 = 0x1234_5678;
        let mut next = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        let mut img = image::RgbaImage::new(200, 200);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            let noise = next() % 24;
            *pixel = image::Rgba([
                ((x * 255 / 200) as u8).saturating_add(noise),
                ((y * 255 / 200) as u8).saturating_add(noise),
                128u8.saturating_add(noise),
                255,
            ]);
        }
        let rgba = image::DynamicImage::ImageRgba8(img).to_rgba8();
        let mut png = Vec::new();
        {
            use image::ImageEncoder as _;
            let encoder = image::codecs::png::PngEncoder::new_with_quality(
                &mut png,
                image::codecs::png::CompressionType::Fast,
                image::codecs::png::FilterType::Adaptive,
            );
            encoder
                .write_image(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .expect("fast png encode");
        }
        let options = ProcessOptions {
            to_webp_quality: Some(80),
            ..ProcessOptions::default()
        };
        let processed = process_image_bytes(&png, &options).expect("webp transcode");
        assert!(processed.len() < png.len());
        let info = probe_bytes(&processed).expect("probe webp");
        assert_eq!(info.format, "webp");
        assert_eq!((info.width, info.height), (200, 200));
    }

    #[test]
    fn thumbnail_generation_respects_bounds_and_keeps_aspect() {
        let dir = std::env::temp_dir().join("komikku-image-thumb-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let src = dir.join("cover.png");
        let png = encode_png(&image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            800,
            400,
            image::Rgba([10, 20, 30, 255]),
        )));
        std::fs::write(&src, png).expect("write src");
        let dst = dir.join("thumb.jpg");
        let report = make_thumbnail_from_file(&src, &dst, 200, 200).expect("thumbnail");
        assert_eq!((report.width, report.height), (200, 100));
        let info = probe_bytes(&std::fs::read(&dst).expect("read thumb")).expect("probe thumb");
        assert_eq!(info.format, "jpeg");
        assert_eq!((info.width, info.height), (200, 100));
        // No upscale: tiny source keeps its size.
        let small = dir.join("small.png");
        std::fs::write(
            &small,
            encode_png(&image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                20,
                10,
                image::Rgba([0, 0, 0, 255]),
            ))),
        )
        .expect("write small");
        let report = make_thumbnail_from_file(&small, &dir.join("small.jpg"), 200, 200)
            .expect("small thumbnail");
        assert_eq!((report.width, report.height), (20, 10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnail_and_double_page_helpers() {
        assert_eq!(thumbnail_dims(800, 600, 400, 400), (400, 300));
        assert_eq!(thumbnail_dims(100, 50, 200, 200), (100, 50));
        assert_eq!(thumbnail_dims(0, 100, 10, 10), (0, 0));
        let (w, h) = thumbnail_dims(1920, 1080, 640, 640);
        assert!(w <= 640 && h <= 640 && w > 0 && h > 0);
        assert!(is_double_page(1600, 1200));
        assert!(!is_double_page(1200, 1600));
        assert!(!is_double_page(1300, 1000)); // exactly 1.3x is not wider than 1.3x
    }
}

