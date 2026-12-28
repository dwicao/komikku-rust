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

fn probe_png(bytes: &[u8]) -> Option<ImageInfo> {
    // 8-byte signature, then IHDR: length(4) "IHDR"(4) width(4) height(4).
    let width = be_u32(bytes, 16)?;
    let height = be_u32(bytes, 20)?;
    if width == 0 || height == 0 {
        return None;
    }
    // APNG animation control chunk.
    let animated = contains(bytes, b"acTL");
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

/// Probes an image from leading bytes only (header parsing; no pixel decode).
/// Returns `None` for unrecognized or truncated input instead of guessing.
pub fn probe_bytes(bytes: &[u8]) -> Option<ImageInfo> {
    if bytes.len() >= 24 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return probe_png(bytes);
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

/// Probes a file by reading at most the first [PROBE_LIMIT] bytes.
pub fn probe_path(path: &Path) -> Option<ImageInfo> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = vec![0u8; PROBE_LIMIT];
    let read = file.read(&mut header).ok()?;
    header.truncate(read);
    probe_bytes(&header)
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
        if !parts.is_empty() && top_offset >= info.height {
            break;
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

/// Bounding box `(x, y, width, height)` of pixels that differ from the
/// corner (background) color by more than `threshold` in any RGB channel,
/// for tightly-packed RGBA8 data. Returns `None` when the buffer size does
/// not match `width*height*4`, dimensions are zero, or the image is one
/// uniform color (nothing to crop).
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
    let (bg_r, bg_g, bg_b) = (rgba[0], rgba[1], rgba[2]);
    let differs = |pixel: &[u8]| -> bool {
        pixel[0].abs_diff(bg_r) > threshold
            || pixel[1].abs_diff(bg_g) > threshold
            || pixel[2].abs_diff(bg_b) > threshold
    };
    let (mut min_x, mut min_y) = (width, height);
    let (mut max_x, mut max_y) = (0u32, 0u32);
    let mut found = false;
    for y in 0..height {
        for x in 0..width {
            let start = ((y * width + x) * 4) as usize;
            if differs(&rgba[start..start + 4]) {
                found = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if !found {
        return None;
    }
    Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(width: u32, height: u32, animated: bool) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        if animated {
            bytes.extend_from_slice(b"acTL");
        }
        bytes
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

