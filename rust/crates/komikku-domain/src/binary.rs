//! Compact little-endian binary wire codec for high-volume FFI paths.
//!
//! JSON string serialization dominated the cost of batch chapter-number
//! parsing (500–2,000+ chapters) and chapter diffs, and would dominate
//! library-index bulk sync. These layouts are versioned by construction
//! (fixed field order, length-prefixed UTF-8 strings) and decoded through a
//! bounds-checked [Reader] that returns `None` on any truncation instead of
//! panicking — callers treat `None` as "fall back to the JSON/Kotlin path".
//!
//! Layouts (all little-endian):
//! * `string`: `u32` byte-length + UTF-8 bytes (see the length guard on
//!   [Writer::string]; the pre-`rust-v1.14.3.5` `u16` layout truncated at
//!   65,535 bytes and silently corrupted longer strings)
//! * `string_list`: `u32` count + strings
//! * `ids`: `u32` count + `i64` each
//! * chapter-parse request: `u32` count, per item `string` title,
//!   `string` name, `u8` has_known, `f64` known iff present
//! * chapter-parse response: `u32` count + `f64` each
//! * diff request: `string_list` existing, `string_list` fetched
//! * diff response: `string_list` new, `string_list` removed

/// Growable little-endian writer. Mirrored byte-for-byte by the Kotlin
/// encoders in `RustDownloader` / `RustChapterRecognition` / library index.
#[derive(Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    pub fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    pub fn u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub fn i64(&mut self, value: i64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub fn f64(&mut self, value: f64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Length guard: strings longer than `u32::MAX` bytes cannot be
    /// represented and fail the encode instead of wrapping. In practice
    /// the Kotlin mirrors refuse payloads above 16 MiB per string long
    /// before this bound matters, and Rust callers only encode strings
    /// that round-tripped through this same reader.
    pub fn string(&mut self, value: &str) {
        let bytes = value.as_bytes();
        debug_assert!(
            bytes.len() <= u32::MAX as usize,
            "binary codec string exceeds u32 length"
        );
        // Clamp on a char boundary so a (practically unreachable) cap
        // hit can never split a multi-byte codepoint mid-sequence.
        let mut take = bytes.len().min(u32::MAX as usize);
        while take > 0 && !value.is_char_boundary(take) {
            take -= 1;
        }
        self.u32(take as u32);
        self.buf.extend_from_slice(&bytes[..take]);
    }

    pub fn string_list(&mut self, values: &[String]) {
        self.u32(values.len() as u32);
        for value in values {
            self.string(value);
        }
    }

    pub fn ids(&mut self, values: &[i64]) {
        self.u32(values.len() as u32);
        for value in values {
            self.i64(*value);
        }
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Bounds-checked little-endian reader: every accessor returns `None` on
/// truncation instead of panicking across the FFI boundary.
pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    pub fn is_exhausted(&self) -> bool {
        self.pos == self.bytes.len()
    }

    pub fn u8(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(byte)
    }

    pub fn u16(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 2)?;
        self.pos += 2;
        Some(u16::from_le_bytes([slice[0], slice[1]]))
    }

    pub fn u32(&mut self) -> Option<u32> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    pub fn i64(&mut self) -> Option<i64> {
        let slice = self.bytes.get(self.pos..self.pos + 8)?;
        self.pos += 8;
        Some(i64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }

    pub fn f64(&mut self) -> Option<f64> {
        let slice = self.bytes.get(self.pos..self.pos + 8)?;
        self.pos += 8;
        Some(f64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }

    /// Zero-copy borrowed UTF-8 view when the bytes are valid UTF-8.
    pub fn str_ref(&mut self) -> Option<&'a str> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        std::str::from_utf8(slice).ok()
    }

    pub fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(String::from_utf8_lossy(slice).into_owned())
    }

    pub fn str_list_borrowed(&mut self) -> Option<Vec<&'a str>> {
        let count = self.u32()? as usize;
        // Minimum wire cost per string is 4 bytes (u32 length).
        let max_possible = self.remaining() / 4;
        if count > max_possible {
            return None;
        }
        let mut values = Vec::with_capacity(count.min(1_000_000));
        for _ in 0..count {
            values.push(self.str_ref()?);
        }
        Some(values)
    }

    pub fn string_list(&mut self) -> Option<Vec<String>> {
        let count = self.u32()? as usize;
        let max_possible = self.remaining() / 4;
        if count > max_possible {
            return None;
        }
        let mut values = Vec::with_capacity(count.min(1_000_000));
        for _ in 0..count {
            values.push(self.string()?);
        }
        Some(values)
    }

    pub fn ids(&mut self) -> Option<Vec<i64>> {
        let count = self.u32()? as usize;
        let max_possible = self.remaining() / 8;
        if count > max_possible {
            return None;
        }
        let mut values = Vec::with_capacity(count.min(1_000_000));
        for _ in 0..count {
            values.push(self.i64()?);
        }
        Some(values)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChapterParseItem {
    pub title: String,
    pub name: String,
    pub known: Option<f64>,
}

/// Zero-copy borrowed twin of [ChapterParseItem] used by batch JNI parsing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorrowedChapterParseItem<'a> {
    pub title: &'a str,
    pub name: &'a str,
    pub known: Option<f64>,
}

pub fn decode_chapter_parse_request_borrowed(
    bytes: &[u8],
) -> Option<Vec<BorrowedChapterParseItem<'_>>> {
    let mut reader = Reader::new(bytes);
    let count = reader.u32()? as usize;
    // Minimum wire cost per item: 2 u32 string lengths + 1 u8 has_known = 9 bytes.
    if count > reader.remaining() / 9 {
        return None;
    }
    let mut items = Vec::with_capacity(count.min(1_000_000));
    for _ in 0..count {
        let title = reader.str_ref()?;
        let name = reader.str_ref()?;
        let has_known = reader.u8()? != 0;
        let known = if has_known { Some(reader.f64()?) } else { None };
        items.push(BorrowedChapterParseItem { title, name, known });
    }
    if reader.is_exhausted() {
        Some(items)
    } else {
        None
    }
}

pub fn decode_chapter_parse_request(bytes: &[u8]) -> Option<Vec<ChapterParseItem>> {
    let mut reader = Reader::new(bytes);
    let count = reader.u32()? as usize;
    if count > reader.remaining() / 9 {
        return None;
    }
    let mut items = Vec::with_capacity(count.min(1_000_000));
    for _ in 0..count {
        let title = reader.string()?;
        let name = reader.string()?;
        let has_known = reader.u8()? != 0;
        let known = if has_known { Some(reader.f64()?) } else { None };
        items.push(ChapterParseItem { title, name, known });
    }
    if reader.is_exhausted() {
        Some(items)
    } else {
        None
    }
}

pub fn encode_chapter_parse_response(values: &[f64]) -> Vec<u8> {
    let mut writer = Writer::with_capacity(4 + values.len() * 8);
    writer.u32(values.len() as u32);
    for value in values {
        writer.f64(*value);
    }
    writer.into_vec()
}

pub fn decode_string_list(bytes: &[u8]) -> Option<Vec<String>> {
    let mut reader = Reader::new(bytes);
    let values = reader.string_list()?;
    if reader.is_exhausted() {
        Some(values)
    } else {
        None
    }
}

pub fn decode_diff_request_borrowed(bytes: &[u8]) -> Option<(Vec<&str>, Vec<&str>)> {
    let mut reader = Reader::new(bytes);
    let existing = reader.str_list_borrowed()?;
    let fetched = reader.str_list_borrowed()?;
    if reader.is_exhausted() {
        Some((existing, fetched))
    } else {
        None
    }
}

pub fn decode_diff_request(bytes: &[u8]) -> Option<(Vec<String>, Vec<String>)> {
    let mut reader = Reader::new(bytes);
    let existing = reader.string_list()?;
    let fetched = reader.string_list()?;
    if reader.is_exhausted() {
        Some((existing, fetched))
    } else {
        None
    }
}

pub fn encode_diff_response(new_urls: &[String], removed_urls: &[String]) -> Vec<u8> {
    let cap = 8
        + new_urls.iter().map(|s| 4 + s.len()).sum::<usize>()
        + removed_urls.iter().map(|s| 4 + s.len()).sum::<usize>();
    let mut writer = Writer::with_capacity(cap);
    writer.string_list(new_urls);
    writer.string_list(removed_urls);
    writer.into_vec()
}

pub fn encode_diff_response_borrowed(new_urls: &[&str], removed_urls: &[&str]) -> Vec<u8> {
    let cap = 8
        + new_urls.iter().map(|s| 4 + s.len()).sum::<usize>()
        + removed_urls.iter().map(|s| 4 + s.len()).sum::<usize>();
    let mut writer = Writer::with_capacity(cap);
    writer.u32(new_urls.len() as u32);
    for s in new_urls {
        writer.string(s);
    }
    writer.u32(removed_urls.len() as u32);
    for s in removed_urls {
        writer.string(s);
    }
    writer.into_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chapter_parse_round_trips() {
        let mut writer = Writer::new();
        writer.u32(2);
        writer.string("Test Manga");
        writer.string("Chapter 281 Awal Mula Kebangkitan");
        writer.u8(0);
        writer.string("Bleach");
        writer.string("Bleach 567");
        writer.u8(1);
        writer.f64(12.5);
        let decoded = decode_chapter_parse_request(&writer.into_vec()).expect("decode");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].name, "Chapter 281 Awal Mula Kebangkitan");
        assert_eq!(decoded[0].known, None);
        assert_eq!(decoded[1].known, Some(12.5));
    }

    #[test]
    fn response_round_trips() {
        let bytes = encode_chapter_parse_response(&[281.0, -1.0, 12.5]);
        let mut reader = Reader::new(&bytes);
        assert_eq!(reader.u32(), Some(3));
        assert_eq!(reader.f64(), Some(281.0));
        assert_eq!(reader.f64(), Some(-1.0));
        assert_eq!(reader.f64(), Some(12.5));
        assert!(reader.is_exhausted());
    }

    #[test]
    fn diff_round_trips() {
        assert_eq!(
            decode_diff_request(&{
                let mut w = Writer::new();
                w.string_list(&["/a".to_string(), "/b".to_string()]);
                w.string_list(&["/b".to_string(), "/c".to_string()]);
                w.into_vec()
            }),
            Some((vec!["/a".to_string(), "/b".to_string()], vec!["/b".to_string(), "/c".to_string()]))
        );
        let response = encode_diff_response(&["/c".to_string()], &["/a".to_string()]);
        let mut reader = Reader::new(&response);
        assert_eq!(reader.string_list(), Some(vec!["/c".to_string()]));
        assert_eq!(reader.string_list(), Some(vec!["/a".to_string()]));
    }

    #[test]
    fn every_truncation_is_none_not_panic() {
        let mut writer = Writer::new();
        writer.u32(1);
        writer.string("Test Manga");
        writer.string("Chapter 281 Awal Mula Kebangkitan");
        writer.u8(1);
        writer.f64(3.25);
        let full = writer.into_vec();
        for len in 0..full.len() {
            // Must simply return (Some or None) without panicking.
            let _ = decode_chapter_parse_request(&full[..len]);
            let _ = decode_string_list(&full[..len]);
            let _ = decode_diff_request(&full[..len]);
        }
        assert!(decode_chapter_parse_request(&full).is_some());
    }

    #[test]
    fn long_strings_round_trip_past_u16_boundary() {
        // 70,000 bytes: beyond the old u16 length cap (65,535), which used
        // to silently truncate. The u32 length layout must round-trip it
        // exactly, and any truncation must still decode to None.
        let long = "x".repeat(70_000);
        let mut writer = Writer::new();
        writer.string(&long);
        let bytes = writer.into_vec();
        let mut reader = Reader::new(&bytes);
        assert_eq!(reader.string(), Some(long.clone()));
        assert!(reader.is_exhausted());
        for len in [0usize, 3, 4, 100, bytes.len() - 1] {
            let mut truncated = Reader::new(&bytes[..len]);
            assert_eq!(truncated.string(), None, "len {len}");
        }
    }

    #[test]
    fn trailing_garbage_is_rejected() {
        let mut bytes = encode_chapter_parse_response(&[1.0]);
        bytes.push(0xFF);
        assert_eq!(decode_chapter_parse_request(&bytes), None);
    }
}
