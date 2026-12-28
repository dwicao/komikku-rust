//! Streaming CBZ/ZIP engine.
//!
//! Writing mirrors the app's existing Kotlin `ZipWriter` (libarchive, STORE
//! method) but streams with O(1) memory: each entry is written with a data
//! descriptor (sizes/CRC unknown up front), followed by a central directory
//! and end-of-central-directory record. The archive is written to a sibling
//! `.tmp` file, fsynced, and atomically renamed over the target, so a
//! cancelled or crashed write never leaves a half-written `.cbz` behind —
//! and the source directory is only deleted by [archive_chapter_dir] after
//! the rename succeeds.
//!
//! Reading parses the central directory directly (no whole-file load) and
//! streams entries out through a CRC-updating reader, supporting both
//! STORE (0) and DEFLATE (8) entries, which covers CBZ files produced by
//! this writer, by Kotlin/libarchive, and by common external tools.
//! ZIP64 archives are rejected with a typed error instead of misreading.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum ArchiveError {
    Io(io::Error),
    InvalidZip(String),
    UnsupportedMethod(u16),
    Cancelled,
    TooLarge(&'static str),
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveError::Io(e) => write!(f, "io error: {e}"),
            ArchiveError::InvalidZip(msg) => write!(f, "invalid zip: {msg}"),
            ArchiveError::UnsupportedMethod(m) => write!(f, "unsupported compression method: {m}"),
            ArchiveError::Cancelled => write!(f, "cancelled"),
            ArchiveError::TooLarge(what) => write!(f, "{what} exceeds ZIP limits"),
        }
    }
}

impl std::error::Error for ArchiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ArchiveError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for ArchiveError {
    fn from(e: io::Error) -> Self {
        ArchiveError::Io(e)
    }
}

pub type ArchiveResult<T> = Result<T, ArchiveError>;

// ---------------------------------------------------------------------------
// CRC-32 (IEEE, table-driven)
// ---------------------------------------------------------------------------

const CRC_TABLE: [u32; 256] = build_crc_table();

const fn build_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
}

/// Incremental CRC-32 hasher.
#[derive(Clone)]
pub struct Crc32 {
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    pub fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, data: &[u8]) {
        let mut crc = self.state;
        for &byte in data {
            crc = CRC_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
        }
        self.state = crc;
    }

    pub fn finalize(&self) -> u32 {
        self.state ^ 0xFFFF_FFFF
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(data);
    crc.finalize()
}

// ---------------------------------------------------------------------------
// ZIP writing (STORE, data descriptors, atomic commit)
// ---------------------------------------------------------------------------

const LOCAL_HEADER_SIG: u32 = 0x0403_4B50;
const DATA_DESCRIPTOR_SIG: u32 = 0x0807_4B50;
const CENTRAL_HEADER_SIG: u32 = 0x0201_4B50;
const EOCD_SIG: u32 = 0x0605_4B50;
const METHOD_STORE: u16 = 0;
const METHOD_DEFLATE: u16 = 8;
/// Flags: bit 3 (data descriptor follows data) + bit 11 (UTF-8 names).
const ENTRY_FLAGS: u16 = 0x0808;
/// DOS date for 1980-01-01; deterministic output, no wall-clock dependency.
const DOS_DATE: u16 = (1 << 5) | 1;
const DOS_TIME: u16 = 0;
const BUFFER_SIZE: usize = 64 * 1024;

#[derive(Clone, Debug, Default)]
pub struct ArchiveStats {
    pub entries: usize,
    /// Size of the finished `.cbz` file in bytes.
    pub bytes_written: u64,
    /// Total uncompressed source bytes archived.
    pub source_bytes: u64,
}

struct CountingWriter<W: Write> {
    inner: W,
    position: u64,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.position += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn local_header(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(30 + name.len());
    push_u32(&mut out, LOCAL_HEADER_SIG);
    push_u16(&mut out, 20); // version needed (data descriptors)
    push_u16(&mut out, ENTRY_FLAGS);
    push_u16(&mut out, METHOD_STORE);
    push_u16(&mut out, DOS_TIME);
    push_u16(&mut out, DOS_DATE);
    push_u32(&mut out, 0); // crc (in descriptor)
    push_u32(&mut out, 0); // compressed size (in descriptor)
    push_u32(&mut out, 0); // uncompressed size (in descriptor)
    push_u16(&mut out, name.len() as u16);
    push_u16(&mut out, 0); // extra length
    out.extend_from_slice(name);
    out
}

struct CentralRecord {
    name: Vec<u8>,
    crc: u32,
    size: u32,
    local_offset: u32,
}

fn central_header(record: &CentralRecord) -> Vec<u8> {
    let mut out = Vec::with_capacity(46 + record.name.len());
    push_u32(&mut out, CENTRAL_HEADER_SIG);
    push_u16(&mut out, 20); // version made by
    push_u16(&mut out, 20); // version needed
    push_u16(&mut out, ENTRY_FLAGS);
    push_u16(&mut out, METHOD_STORE);
    push_u16(&mut out, DOS_TIME);
    push_u16(&mut out, DOS_DATE);
    push_u32(&mut out, record.crc);
    push_u32(&mut out, record.size);
    push_u32(&mut out, record.size);
    push_u16(&mut out, record.name.len() as u16);
    push_u16(&mut out, 0); // extra
    push_u16(&mut out, 0); // comment
    push_u16(&mut out, 0); // disk start
    push_u16(&mut out, 0); // internal attrs
    push_u32(&mut out, 0); // external attrs
    push_u32(&mut out, record.local_offset);
    out.extend_from_slice(&record.name);
    out
}

/// Archives every regular file directly inside `dir` (sorted by name,
/// skipping `*.tmp` leftovers) into `out_cbz` atomically: bytes go to
/// `<out_cbz>.tmp`, are fsynced, then renamed over `out_cbz`. The source
/// directory is left untouched. Cancellation removes the tmp file.
pub fn write_cbz_from_dir(
    dir: &Path,
    out_cbz: &Path,
    token: &komikku_core::CancellationToken,
) -> ArchiveResult<ArchiveStats> {
    let mut names: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".tmp") {
            continue;
        }
        names.push(name);
    }
    names.sort();

    let tmp_path = sibling_tmp(out_cbz);
    let result = write_archive_body(dir, &names, &tmp_path, token);
    match result {
        Ok(stats) => {
            std::fs::rename(&tmp_path, out_cbz)?;
            let bytes_written = std::fs::metadata(out_cbz).map(|m| m.len()).unwrap_or(0);
            Ok(ArchiveStats {
                bytes_written,
                ..stats
            })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

fn sibling_tmp(path: &Path) -> PathBuf {
    let mut text = path.as_os_str().to_os_string();
    text.push(".tmp");
    PathBuf::from(text)
}

fn write_archive_body(
    dir: &Path,
    names: &[String],
    tmp_path: &Path,
    token: &komikku_core::CancellationToken,
) -> ArchiveResult<ArchiveStats> {
    if names.len() > u16::MAX as usize {
        return Err(ArchiveError::TooLarge("entry count"));
    }
    let file = std::fs::File::create(tmp_path)?;
    let mut writer = CountingWriter {
        inner: io::BufWriter::with_capacity(BUFFER_SIZE, file),
        position: 0,
    };
    let mut records: Vec<CentralRecord> = Vec::with_capacity(names.len());
    let mut source_bytes: u64 = 0;
    let mut buffer = vec![0u8; BUFFER_SIZE];

    for name in names {
        if token.is_cancelled() {
            return Err(ArchiveError::Cancelled);
        }
        let name_bytes = name.as_bytes();
        if name_bytes.len() > u16::MAX as usize {
            return Err(ArchiveError::TooLarge("entry name"));
        }
        if writer.position > u32::MAX as u64 {
            return Err(ArchiveError::TooLarge("archive offset"));
        }
        let local_offset = writer.position as u32;
        writer.write_all(&local_header(name_bytes))?;

        let mut input = std::fs::File::open(dir.join(name))?;
        let mut crc = Crc32::new();
        let mut size: u64 = 0;
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            if token.is_cancelled() {
                return Err(ArchiveError::Cancelled);
            }
            crc.update(&buffer[..read]);
            size += read as u64;
            writer.write_all(&buffer[..read])?;
        }
        if size > u32::MAX as u64 {
            return Err(ArchiveError::TooLarge("entry size"));
        }
        let mut descriptor = Vec::with_capacity(16);
        push_u32(&mut descriptor, DATA_DESCRIPTOR_SIG);
        push_u32(&mut descriptor, crc.finalize());
        push_u32(&mut descriptor, size as u32);
        push_u32(&mut descriptor, size as u32);
        writer.write_all(&descriptor)?;

        source_bytes += size;
        records.push(CentralRecord {
            name: name_bytes.to_vec(),
            crc: crc.finalize(),
            size: size as u32,
            local_offset,
        });
    }

    if writer.position > u32::MAX as u64 {
        return Err(ArchiveError::TooLarge("central directory offset"));
    }
    let central_offset = writer.position as u32;
    for record in &records {
        writer.write_all(&central_header(record))?;
    }
    let central_size = writer.position - central_offset as u64;
    if central_size > u32::MAX as u64 {
        return Err(ArchiveError::TooLarge("central directory size"));
    }
    let mut eocd = Vec::with_capacity(22);
    push_u32(&mut eocd, EOCD_SIG);
    push_u16(&mut eocd, 0); // number of this disk
    push_u16(&mut eocd, 0); // disk with central directory
    push_u16(&mut eocd, records.len() as u16);
    push_u16(&mut eocd, records.len() as u16);
    push_u32(&mut eocd, central_size as u32);
    push_u32(&mut eocd, central_offset);
    push_u16(&mut eocd, 0); // comment length
    writer.write_all(&eocd)?;

    writer.flush()?;
    writer.inner.get_ref().sync_all()?;
    Ok(ArchiveStats {
        entries: records.len(),
        bytes_written: 0,
        source_bytes,
    })
}

/// Full download-to-archive commit used by the pipeline: archives `dir`
/// into `out_cbz` via [write_cbz_from_dir] and, only after the atomic
/// rename succeeded, removes the source directory (mirroring Kotlin
/// `Downloader.archiveChapter` semantics of "CBZ on disk, tmpDir gone").
pub fn archive_chapter_dir(
    dir: &Path,
    out_cbz: &Path,
    token: &komikku_core::CancellationToken,
) -> ArchiveResult<ArchiveStats> {
    let stats = write_cbz_from_dir(dir, out_cbz, token)?;
    std::fs::remove_dir_all(dir)?;
    Ok(stats)
}

// ---------------------------------------------------------------------------
// ZIP reading (central directory, STORE + DEFLATE)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntryInfo {
    pub name: String,
    pub crc32: u32,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub method: u16,
    pub local_header_offset: u32,
}

fn read_u16(bytes: &[u8], offset: usize) -> ArchiveResult<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| ArchiveError::InvalidZip("truncated header".to_string()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> ArchiveResult<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| ArchiveError::InvalidZip("truncated header".to_string()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Lists a CBZ/ZIP's entries from its central directory without loading
/// entry data. Only the tail of the file (EOCD + central directory) is read.
pub fn list_cbz(path: &Path) -> ArchiveResult<Vec<ArchiveEntryInfo>> {
    let mut file = std::fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < 22 {
        return Err(ArchiveError::InvalidZip("file too small".to_string()));
    }
    let tail_len = file_len.min(65_557);
    let tail_start = file_len - tail_len;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len as usize];
    file.read_exact(&mut tail)?;

    // Find the EOCD signature whose comment length lands exactly on EOF.
    let eocd_sig = EOCD_SIG.to_le_bytes();
    let mut eocd_offset: Option<usize> = None;
    let mut cursor = tail.len().saturating_sub(22);
    loop {
        if tail[cursor..cursor + 4] == eocd_sig {
            let comment_len = u16::from_le_bytes([tail[cursor + 20], tail[cursor + 21]]) as usize;
            if cursor + 22 + comment_len == tail.len() {
                eocd_offset = Some(cursor);
                break;
            }
        }
        if cursor == 0 {
            break;
        }
        cursor -= 1;
    }
    let eocd = eocd_offset.ok_or_else(|| ArchiveError::InvalidZip("no end of central directory".to_string()))?;
    let total = read_u16(&tail, eocd + 10)? as usize;
    if total == 0xFFFF {
        return Err(ArchiveError::InvalidZip("ZIP64 archives are not supported".to_string()));
    }
    let central_size = read_u32(&tail, eocd + 12)? as u64;
    let central_offset = read_u32(&tail, eocd + 16)?;
    if central_offset as u64 + central_size > file_len {
        return Err(ArchiveError::InvalidZip("central directory out of bounds".to_string()));
    }
    file.seek(SeekFrom::Start(central_offset as u64))?;
    let mut central = vec![0u8; central_size as usize];
    file.read_exact(&mut central)?;

    let mut entries = Vec::with_capacity(total);
    let mut pos = 0usize;
    for _ in 0..total {
        if read_u32(&central, pos)? != CENTRAL_HEADER_SIG {
            return Err(ArchiveError::InvalidZip("bad central header signature".to_string()));
        }
        let method = read_u16(&central, pos + 10)?;
        let crc = read_u32(&central, pos + 16)?;
        let compressed = read_u32(&central, pos + 20)?;
        let uncompressed = read_u32(&central, pos + 24)?;
        let name_len = read_u16(&central, pos + 28)? as usize;
        let extra_len = read_u16(&central, pos + 30)? as usize;
        let comment_len = read_u16(&central, pos + 32)? as usize;
        let local_offset = read_u32(&central, pos + 42)?;
        let name_start = pos + 46;
        let name_end = name_start + name_len;
        let name_bytes = central
            .get(name_start..name_end)
            .ok_or_else(|| ArchiveError::InvalidZip("truncated entry name".to_string()))?;
        entries.push(ArchiveEntryInfo {
            name: String::from_utf8_lossy(name_bytes).into_owned(),
            crc32: crc,
            compressed_size: compressed,
            uncompressed_size: uncompressed,
            method,
            local_header_offset: local_offset,
        });
        pos = name_end + extra_len + comment_len;
    }
    Ok(entries)
}

fn entry_data_offset(file: &mut std::fs::File, entry: &ArchiveEntryInfo) -> ArchiveResult<u64> {
    file.seek(SeekFrom::Start(entry.local_header_offset as u64))?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header)?;
    if read_u32(&header, 0)? != LOCAL_HEADER_SIG {
        return Err(ArchiveError::InvalidZip("bad local header signature".to_string()));
    }
    let name_len = read_u16(&header, 26)? as u64;
    let extra_len = read_u16(&header, 28)? as u64;
    Ok(entry.local_header_offset as u64 + 30 + name_len + extra_len)
}

fn open_entry_reader(
    path: &Path,
    entry: &ArchiveEntryInfo,
) -> ArchiveResult<Box<dyn Read + Send>> {
    let mut file = std::fs::File::open(path)?;
    let start = entry_data_offset(&mut file, entry)?;
    file.seek(SeekFrom::Start(start))?;
    let limited = file.take(entry.compressed_size as u64);
    Ok(match entry.method {
        METHOD_STORE => Box::new(limited),
        METHOD_DEFLATE => Box::new(flate2::read::DeflateDecoder::new(limited)),
        other => return Err(ArchiveError::UnsupportedMethod(other)),
    })
}

/// Streaming reader that updates a CRC-32 and counts bytes as they pass.
struct CrcReader<R: Read> {
    inner: R,
    crc: Crc32,
    count: u64,
}

impl<R: Read> Read for CrcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.crc.update(&buf[..read]);
        self.count += read as u64;
        Ok(read)
    }
}

#[derive(Clone, Debug, Default)]
pub struct VerifyReport {
    pub entries: usize,
    pub ok_entries: usize,
    /// Names of entries whose CRC or size did not match the directory.
    pub bad_entries: Vec<String>,
}

/// Verifies every entry's CRC-32 and uncompressed size by streaming it
/// through a hasher — O(largest-entry) memory is never required.
pub fn verify_cbz(path: &Path, token: &komikku_core::CancellationToken) -> ArchiveResult<VerifyReport> {
    let entries = list_cbz(path)?;
    let mut report = VerifyReport {
        entries: entries.len(),
        ..Default::default()
    };
    let mut buffer = vec![0u8; BUFFER_SIZE];
    for entry in &entries {
        if token.is_cancelled() {
            return Err(ArchiveError::Cancelled);
        }
        let mut reader = CrcReader {
            inner: open_entry_reader(path, entry)?,
            crc: Crc32::new(),
            count: 0,
        };
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            if token.is_cancelled() {
                return Err(ArchiveError::Cancelled);
            }
        }
        if reader.crc.finalize() == entry.crc32 && reader.count == entry.uncompressed_size as u64 {
            report.ok_entries += 1;
        } else {
            report.bad_entries.push(entry.name.clone());
        }
    }
    Ok(report)
}

/// Extracts one entry to `dest` atomically (`<dest>.tmp` then rename) and
/// verifies its CRC while streaming. Used to hand a single page to the
/// reader without materializing the whole archive.
pub fn extract_entry_to_path(
    zip_path: &Path,
    entry_name: &str,
    dest: &Path,
    token: &komikku_core::CancellationToken,
) -> ArchiveResult<u64> {
    let entries = list_cbz(zip_path)?;
    let entry = entries
        .iter()
        .find(|e| e.name == entry_name)
        .ok_or_else(|| ArchiveError::InvalidZip(format!("entry not found: {entry_name}")))?
        .clone();
    let tmp_path = sibling_tmp(dest);
    let result = (|| -> ArchiveResult<u64> {
        let mut reader = CrcReader {
            inner: open_entry_reader(zip_path, &entry)?,
            crc: Crc32::new(),
            count: 0,
        };
        let mut out = io::BufWriter::with_capacity(BUFFER_SIZE, std::fs::File::create(&tmp_path)?);
        let mut buffer = vec![0u8; BUFFER_SIZE];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            if token.is_cancelled() {
                return Err(ArchiveError::Cancelled);
            }
            out.write_all(&buffer[..read])?;
        }
        out.flush()?;
        if reader.crc.finalize() != entry.crc32 || reader.count != entry.uncompressed_size as u64 {
            return Err(ArchiveError::InvalidZip(format!("CRC mismatch: {entry_name}")));
        }
        Ok(reader.count)
    })();
    match result {
        Ok(bytes) => {
            std::fs::rename(&tmp_path, dest)?;
            Ok(bytes)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// ComicInfo.xml (minimal read/write; Kotlin owns full metadata mapping)
// ---------------------------------------------------------------------------

/// The subset of `ComicInfo.xml` this crate round-trips. Kotlin keeps
/// building the full document; Rust needs Series/Number for archive
/// inspection and for archives it creates during tests/pipeline work.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComicInfoParts {
    pub series: Option<String>,
    pub number: Option<String>,
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_unescape(text: &str) -> String {
    // &amp; must be replaced last so "&amp;lt;" stays the literal "&lt;".
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

pub fn comic_info_to_xml(series: &str, number: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<ComicInfo><Series>{}</Series><Number>{}</Number></ComicInfo>",
        xml_escape(series),
        xml_escape(number)
    )
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml_unescape(xml[start..end].trim()))
}

pub fn parse_comic_info(xml: &str) -> ComicInfoParts {
    ComicInfoParts {
        series: extract_xml_tag(xml, "Series"),
        number: extract_xml_tag(xml, "Number"),
    }
}

/// Reads `ComicInfo.xml` from a CBZ without extracting it to disk first.
/// Returns `None` when the archive has no such entry. The XML payload is
/// capped at 1 MiB — anything larger is not a ComicInfo document.
pub fn read_comic_info(path: &Path) -> ArchiveResult<Option<ComicInfoParts>> {
    let entries = list_cbz(path)?;
    let Some(entry) = entries.iter().find(|e| e.name.eq_ignore_ascii_case("ComicInfo.xml")) else {
        return Ok(None);
    };
    if entry.uncompressed_size > 1024 * 1024 {
        return Err(ArchiveError::InvalidZip("ComicInfo.xml too large".to_string()));
    }
    let mut reader = open_entry_reader(path, entry)?;
    let mut bytes = Vec::with_capacity(entry.uncompressed_size as usize);
    reader.read_to_end(&mut bytes)?;
    Ok(Some(parse_comic_info(&String::from_utf8_lossy(&bytes))))
}

// ---------------------------------------------------------------------------
// Directory accounting / cleanup (cache maintenance hot paths)
// ---------------------------------------------------------------------------

/// Total size of all regular files under `path`, recursively. Unreadable
/// entries contribute 0 instead of failing the whole scan (cache dirs can
/// contain entries vanishing mid-scan).
pub fn dir_total_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// Deletes leftover `*.tmp` files under `path` (recursively) and returns how
/// many were removed. Interrupted downloads/archives leave these behind;
/// sweeping them is what keeps the download cache from leaking space.
pub fn remove_tmp_files(path: &Path) -> usize {
    let mut removed = 0usize;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file()
                && entry.file_name().to_string_lossy().ends_with(".tmp")
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn token() -> komikku_core::CancellationToken {
        komikku_core::CancellationToken::new()
    }

    fn fresh_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn crc32_matches_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn cbz_round_trip_list_verify_extract() {
        let root = fresh_dir("komikku-archive-roundtrip");
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        std::fs::write(chapter.join("000.jpg"), b"fake-jpeg-0").expect("page 0");
        std::fs::write(chapter.join("001.jpg"), vec![7u8; 200_000]).expect("page 1");
        std::fs::write(chapter.join("leftover.tmp"), b"skip me").expect("tmp");
        std::fs::write(
            chapter.join("ComicInfo.xml"),
            comic_info_to_xml("Solo & Leveling", "12.5"),
        )
        .expect("comicinfo");

        let cbz = root.join("chapter.cbz");
        let stats = write_cbz_from_dir(&chapter, &cbz, &token()).expect("write cbz");
        assert_eq!(stats.entries, 3);
        assert!(cbz.exists());
        assert!(chapter.join("000.jpg").exists(), "raw writer keeps source dir");

        let entries = list_cbz(&cbz).expect("list cbz");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "000.jpg");

        let report = verify_cbz(&cbz, &token()).expect("verify cbz");
        assert_eq!(report.ok_entries, 3);
        assert!(report.bad_entries.is_empty());

        let dest = root.join("page1.jpg");
        let bytes = extract_entry_to_path(&cbz, "001.jpg", &dest, &token()).expect("extract");
        assert_eq!(bytes, 200_000);
        assert_eq!(std::fs::read(&dest).expect("read extracted").len(), 200_000);

        let info = read_comic_info(&cbz).expect("read comicinfo").expect("comicinfo present");
        assert_eq!(info.series.as_deref(), Some("Solo & Leveling"));
        assert_eq!(info.number.as_deref(), Some("12.5"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_entry_is_flagged_by_verify() {
        let root = fresh_dir("komikku-archive-corrupt");
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        std::fs::write(chapter.join("000.jpg"), b"0123456789abcdef").expect("page");
        let cbz = root.join("chapter.cbz");
        write_cbz_from_dir(&chapter, &cbz, &token()).expect("write cbz");
        let mut bytes = std::fs::read(&cbz).expect("read cbz");
        // Entry data starts after local header (30) + name (7); flip a byte.
        bytes[40] ^= 0xFF;
        std::fs::write(&cbz, bytes).expect("rewrite corrupt");
        let report = verify_cbz(&cbz, &token()).expect("verify corrupt");
        assert_eq!(report.bad_entries, vec!["000.jpg".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelled_write_leaves_no_archive() {
        let root = fresh_dir("komikku-archive-cancel");
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        std::fs::write(chapter.join("000.jpg"), b"data").expect("page");
        let cancelled = token();
        cancelled.cancel();
        let cbz = root.join("chapter.cbz");
        let result = write_cbz_from_dir(&chapter, &cbz, &cancelled);
        assert!(matches!(result, Err(ArchiveError::Cancelled)));
        assert!(!cbz.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn archive_chapter_dir_removes_source_on_success() {
        let root = fresh_dir("komikku-archive-pipeline");
        let chapter = root.join("chapter_tmp");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        std::fs::write(chapter.join("000.jpg"), b"page").expect("page");
        let cbz = root.join("chapter.cbz");
        archive_chapter_dir(&chapter, &cbz, &token()).expect("archive chapter");
        assert!(cbz.exists());
        assert!(!chapter.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_accounting_and_tmp_sweep() {
        let root = fresh_dir("komikku-archive-accounting");
        std::fs::write(root.join("a.bin"), b"12345").expect("a");
        std::fs::create_dir_all(root.join("sub")).expect("sub");
        std::fs::write(root.join("sub/b.bin"), b"1234567").expect("b");
        std::fs::write(root.join("sub/c.tmp"), b"x").expect("c");
        assert_eq!(dir_total_size(&root), 13);
        assert_eq!(remove_tmp_files(&root), 1);
        assert_eq!(dir_total_size(&root), 12);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deflated_entry_can_be_listed_and_extracted() {
        let root = fresh_dir("komikku-archive-deflate");
        let payload = b"repeated repeated repeated page bytes";
        let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload).expect("deflate");
        let compressed = encoder.finish().expect("finish deflate");

        let name = b"000.jpg";
        let mut archive = Vec::new();
        push_u32(&mut archive, LOCAL_HEADER_SIG);
        push_u16(&mut archive, 20);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, METHOD_DEFLATE);
        push_u16(&mut archive, DOS_TIME);
        push_u16(&mut archive, DOS_DATE);
        push_u32(&mut archive, crc32(payload));
        push_u32(&mut archive, compressed.len() as u32);
        push_u32(&mut archive, payload.len() as u32);
        push_u16(&mut archive, name.len() as u16);
        push_u16(&mut archive, 0);
        archive.extend_from_slice(name);
        archive.extend_from_slice(&compressed);
        let central_offset = archive.len() as u32;
        push_u32(&mut archive, CENTRAL_HEADER_SIG);
        push_u16(&mut archive, 20);
        push_u16(&mut archive, 20);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, METHOD_DEFLATE);
        push_u16(&mut archive, DOS_TIME);
        push_u16(&mut archive, DOS_DATE);
        push_u32(&mut archive, crc32(payload));
        push_u32(&mut archive, compressed.len() as u32);
        push_u32(&mut archive, payload.len() as u32);
        push_u16(&mut archive, name.len() as u16);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0);
        push_u32(&mut archive, 0);
        push_u32(&mut archive, 0);
        archive.extend_from_slice(name);
        let central_size = (archive.len() as u32) - central_offset;
        push_u32(&mut archive, EOCD_SIG);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 1);
        push_u16(&mut archive, 1);
        push_u32(&mut archive, central_size);
        push_u32(&mut archive, central_offset);
        push_u16(&mut archive, 0);

        let cbz = root.join("deflated.cbz");
        std::fs::write(&cbz, &archive).expect("write deflated cbz");
        let report = verify_cbz(&cbz, &token()).expect("verify deflated");
        assert_eq!(report.ok_entries, 1);
        let dest = root.join("out.jpg");
        extract_entry_to_path(&cbz, "000.jpg", &dest, &token()).expect("extract deflated");
        assert_eq!(std::fs::read(&dest).expect("read out"), payload.to_vec());
        let _ = std::fs::remove_dir_all(&root);
    }
}



