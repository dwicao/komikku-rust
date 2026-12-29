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
// CRC-32 (IEEE) via crc32fast: runtime-detected ARM64 CRC32 instructions on
// supported cores (no -C target-cpu=native needed), portable fallback elsewhere.
// ---------------------------------------------------------------------------

/// Incremental CRC-32 hasher.
pub struct Crc32 {
    hasher: crc32fast::Hasher,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    pub fn new() -> Self {
        Self {
            hasher: crc32fast::Hasher::new(),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.hasher.update(data);
    }

    pub fn finalize(&self) -> u32 {
        self.hasher.clone().finalize()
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
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut text = path.as_os_str().to_os_string();
    text.push(format!(".tmp.{pid}.{seq}"));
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
        let final_crc = crc.finalize();
        let mut descriptor = Vec::with_capacity(16);
        push_u32(&mut descriptor, DATA_DESCRIPTOR_SIG);
        push_u32(&mut descriptor, final_crc);
        push_u32(&mut descriptor, size as u32);
        push_u32(&mut descriptor, size as u32);
        writer.write_all(&descriptor)?;

        source_bytes += size;
        records.push(CentralRecord {
            name: name_bytes.to_vec(),
            crc: final_crc,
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
    /// General-purpose bit flag from the central directory (bit 0 =
    /// encrypted, bit 3 = sizes/CRC in a trailing data descriptor).
    pub flags: u16,
}

impl ArchiveEntryInfo {
    pub fn is_encrypted(&self) -> bool {
        self.flags & 0x0001 != 0
    }

    pub fn is_stored(&self) -> bool {
        self.method == METHOD_STORE && !self.is_encrypted()
    }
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
    let central_size_u32 = read_u32(&tail, eocd + 12)?;
    let central_offset = read_u32(&tail, eocd + 16)?;
    if total == 0xFFFF || central_size_u32 == 0xFFFF_FFFF || central_offset == 0xFFFF_FFFF {
        return Err(ArchiveError::InvalidZip("ZIP64 archives are not supported".to_string()));
    }
    let central_size = central_size_u32 as u64;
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
        let flags = read_u16(&central, pos + 8)?;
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
            flags,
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
// Central-directory LRU cache + STORE slice fast path (Phase 8)
// ---------------------------------------------------------------------------

/// Bounded LRU of parsed central directories, keyed by path and validated
/// against `(size, mtime)` on every hit so a rewritten CBZ can never serve
/// stale offsets. The reader opens the same chapter repeatedly while
/// scrolling; without this cache each page paid a full tail+CD reparse.
const CD_CACHE_CAPACITY: usize = 8;

struct CdCacheEntry {
    key: String,
    size: u64,
    modified: std::time::SystemTime,
    entries: std::sync::Arc<Vec<ArchiveEntryInfo>>,
}

fn cd_cache() -> &'static std::sync::Mutex<Vec<CdCacheEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CdCacheEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

fn cd_cache_lock() -> std::sync::MutexGuard<'static, Vec<CdCacheEntry>> {
    cd_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// [list_cbz] behind the LRU cache. Returns the shared entry list; clone
/// the `Arc` handles (entries are immutable once parsed).
pub fn cached_list_cbz(path: &Path) -> ArchiveResult<std::sync::Arc<Vec<ArchiveEntryInfo>>> {
    let metadata = std::fs::metadata(path)?;
    let (size, modified) = (
        metadata.len(),
        metadata
            .modified()
            .unwrap_or(std::time::UNIX_EPOCH),
    );
    let key = path.to_string_lossy().into_owned();
    {
        let mut cache = cd_cache_lock();
        if let Some(pos) = cache
            .iter()
            .position(|entry| entry.key == key && entry.size == size && entry.modified == modified)
        {
            let entry = cache.remove(pos);
            let entries = entry.entries.clone();
            cache.push(entry);
            return Ok(entries);
        }
    }
    let entries = std::sync::Arc::new(list_cbz(path)?);
    let mut cache = cd_cache_lock();
    cache.retain(|entry| entry.key != key);
    cache.push(CdCacheEntry {
        key,
        size,
        modified,
        entries: entries.clone(),
    });
    while cache.len() > CD_CACHE_CAPACITY {
        cache.remove(0);
    }
    Ok(entries)
}

/// Byte range of a STORE entry's payload inside the archive file:
/// `(data_offset, byte_length)`. `Ok(None)` for DEFLATE/encrypted/missing
/// entries — callers fall back to streaming extraction.
pub fn stored_entry_slice(path: &Path, entry_name: &str) -> ArchiveResult<Option<(u64, u64)>> {
    let entries = cached_list_cbz(path)?;
    let Some(entry) = entries.iter().find(|e| e.name == entry_name) else {
        return Ok(None);
    };
    if !entry.is_stored() {
        return Ok(None);
    }
    let mut file = std::fs::File::open(path)?;
    let offset = entry_data_offset(&mut file, entry)?;
    // For STORE, compressed == uncompressed; the CRC in the central
    // directory covers exactly the stored bytes.
    Ok(Some((offset, entry.compressed_size as u64)))
}

/// One entry of a [batch_list_cbz] result: everything the reader needs to
/// open the page with a direct bounded slice read (STORE) or to fall back
/// to streaming extraction (everything else), from a single JNI batch call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchEntryInfo {
    pub name: String,
    pub method: u16,
    pub encrypted: bool,
    pub stored: bool,
    /// Absolute payload offset inside the archive file; 0 unless `stored`.
    pub data_offset: u64,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub crc32: u32,
}

/// Lists every entry of a CBZ with payload offsets resolved up front
/// (one small local-header read per STORE entry), behind the CD cache.
/// This replaces per-page JSON list/slice roundtrips at chapter open.
pub fn batch_list_cbz(path: &Path) -> ArchiveResult<Vec<BatchEntryInfo>> {
    let entries = cached_list_cbz(path)?;
    let mut file = std::fs::File::open(path)?;
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries.iter() {
        let stored = entry.is_stored();
        let data_offset = if stored {
            entry_data_offset(&mut file, entry)?
        } else {
            0
        };
        out.push(BatchEntryInfo {
            name: entry.name.clone(),
            method: entry.method,
            encrypted: entry.is_encrypted(),
            stored,
            data_offset,
            compressed_size: entry.compressed_size,
            uncompressed_size: entry.uncompressed_size,
            crc32: entry.crc32,
        });
    }
    Ok(out)
}

/// Fast-path extraction for STORE entries: cached directory lookup plus a
/// bounded positional copy (no decompression, no CD reparse), still
/// CRC-verified and atomic (`<dest>.tmp` + rename). Returns `Ok(None)`
/// when the entry is not a plain stored entry (DEFLATE/encrypted/missing)
/// so the caller can use [extract_entry_to_path] instead.
pub fn extract_stored_entry(
    zip_path: &Path,
    entry_name: &str,
    dest: &Path,
    token: &komikku_core::CancellationToken,
) -> ArchiveResult<Option<u64>> {
    let entries = cached_list_cbz(zip_path)?;
    let Some(entry) = entries.iter().find(|e| e.name == entry_name).cloned() else {
        return Ok(None);
    };
    if !entry.is_stored() {
        return Ok(None);
    }
    let tmp_path = sibling_tmp(dest);
    let result = (|| -> ArchiveResult<u64> {
        let mut file = std::fs::File::open(zip_path)?;
        let start = entry_data_offset(&mut file, &entry)?;
        file.seek(SeekFrom::Start(start))?;
        let mut reader = CrcReader {
            inner: file.take(entry.compressed_size as u64),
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
        if reader.crc.finalize() != entry.crc32
            || reader.count != entry.compressed_size as u64
        {
            return Err(ArchiveError::InvalidZip(format!("CRC mismatch: {entry_name}")));
        }
        Ok(reader.count)
    })();
    match result {
        Ok(bytes) => {
            std::fs::rename(&tmp_path, dest)?;
            Ok(Some(bytes))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

/// Warms the CD cache and pulls the first bytes of each named STORE entry
/// into the OS page cache (reader prefetch of the next 1–3 pages).
/// Returns how many entries were warmed. Best-effort: any failure simply
/// means the reader falls back to on-demand reads.
pub fn prefetch_entries(path: &Path, names: &[String]) -> usize {
    let Ok(entries) = cached_list_cbz(path) else {
        return 0;
    };
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let mut warmed = 0usize;
    let mut probe = [0u8; 4096];
    for name in names.iter().take(3) {
        let Some(entry) = entries.iter().find(|e| e.name == *name) else {
            continue;
        };
        if !entry.is_stored() {
            continue;
        }
        let Ok(offset) = entry_data_offset(&mut file, entry) else {
            continue;
        };
        // Preferred: ask the kernel to pull the range into the page cache
        // without copying megabytes into this process's heap. Falls back
        // to the bounded probe read on any platform/error.
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: plain syscall on our own fd with in-bounds offset/len
            // from the verified central directory; result is a plain int.
            let rc = unsafe {
                libc::posix_fadvise(
                    file.as_raw_fd(),
                    offset as libc::off_t,
                    entry.compressed_size as libc::off_t,
                    libc::POSIX_FADV_WILLNEED,
                )
            };
            if rc == 0 {
                warmed += 1;
                continue;
            }
        }
        if file.seek(SeekFrom::Start(offset)).is_ok()
            && file.read(&mut probe).unwrap_or(0) > 0
        {
            warmed += 1;
        }
    }
    warmed
}

// ---------------------------------------------------------------------------
// Offline CBZ optimizer (Phase 11): user-triggered, never in-place unsafe
// ---------------------------------------------------------------------------

/// Options for [optimize_cbz].
#[derive(Clone, Copy, Debug)]
pub struct OptimizeOptions {
    /// Auto-crop uniform white/black margins (bounded in komikku-image).
    pub crop_margins: bool,
    /// Transcode oversized lossless pages to WebP at this quality when the
    /// result is smaller. `None` disables transcoding.
    pub webp_quality: Option<u8>,
}

impl Default for OptimizeOptions {
    fn default() -> Self {
        Self {
            crop_margins: false,
            webp_quality: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OptimizeReport {
    pub entries: usize,
    /// Image entries whose bytes were replaced by a smaller encoding.
    pub processed: usize,
    /// Entries copied through untouched (metadata, animated, oversized,
    /// undecodable, or no smaller encoding exists).
    pub skipped: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// Entries larger than this are never loaded into memory for processing;
/// they are copied through raw.
const OPTIMIZE_MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// One planned entry of a streaming STORE rewrite: processed bytes held
/// in memory (bounded by [OPTIMIZE_MAX_ENTRY_BYTES]), a direct slice of
/// the source archive (zero-copy passthrough), or a streaming reader
/// (DEFLATE passthrough, decompressed on the fly).
enum EntrySource {
    Bytes(Vec<u8>),
    Slice { path: PathBuf, offset: u64, len: u64 },
    Stream(Box<dyn Read + Send>),
}

fn write_store_items(
    items: Vec<(String, EntrySource)>,
    tmp_path: &Path,
    token: &komikku_core::CancellationToken,
) -> ArchiveResult<ArchiveStats> {
    if items.len() > u16::MAX as usize {
        return Err(ArchiveError::TooLarge("entry count"));
    }
    let file = std::fs::File::create(tmp_path)?;
    let mut writer = CountingWriter {
        inner: io::BufWriter::with_capacity(BUFFER_SIZE, file),
        position: 0,
    };
    let mut records: Vec<CentralRecord> = Vec::with_capacity(items.len());
    let mut source_bytes: u64 = 0;
    let mut buffer = vec![0u8; BUFFER_SIZE];
    for (name, source) in items {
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
        let mut input: Box<dyn Read + Send> = match source {
            EntrySource::Bytes(bytes) => Box::new(io::Cursor::new(bytes)),
            EntrySource::Slice { path, offset, len } => {
                let mut file = std::fs::File::open(&path)?;
                file.seek(SeekFrom::Start(offset))?;
                Box::new(file.take(len))
            }
            EntrySource::Stream(reader) => reader,
        };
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
        let final_crc = crc.finalize();
        let mut descriptor = Vec::with_capacity(16);
        push_u32(&mut descriptor, DATA_DESCRIPTOR_SIG);
        push_u32(&mut descriptor, final_crc);
        push_u32(&mut descriptor, size as u32);
        push_u32(&mut descriptor, size as u32);
        writer.write_all(&descriptor)?;
        source_bytes += size;
        records.push(CentralRecord {
            name: name_bytes.to_vec(),
            crc: final_crc,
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
    push_u16(&mut eocd, 0);
    push_u16(&mut eocd, 0);
    push_u16(&mut eocd, records.len() as u16);
    push_u16(&mut eocd, records.len() as u16);
    push_u32(&mut eocd, central_size as u32);
    push_u32(&mut eocd, central_offset);
    push_u16(&mut eocd, 0);
    writer.write_all(&eocd)?;
    writer.flush()?;
    writer.inner.get_ref().sync_all()?;
    Ok(ArchiveStats {
        entries: records.len(),
        bytes_written: writer.position,
        source_bytes,
    })
}

fn with_extension(name: &str, ext: &str) -> String {
    let last_slash = name.rfind('/').map(|i| i + 1).unwrap_or(0);
    match name[last_slash..].rfind('.') {
        Some(rel) if rel > 0 => format!("{}.{}", &name[..last_slash + rel], ext),
        _ => format!("{name}.{ext}"),
    }
}

fn should_skip_optimize_by_name(name: &str, options: &OptimizeOptions) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".xml") || lower.ends_with(".txt") || lower.ends_with(".json") {
        return true;
    }
    if !options.crop_margins && (lower.ends_with(".jpg") || lower.ends_with(".jpeg")) {
        return true;
    }
    false
}

/// Reads one entry's decompressed bytes, refusing to allocate beyond
/// `max_bytes`: returns `Ok(None)` when the entry grows past the cap
/// (zip-bomb guard; the caller streams it through untouched instead).
fn read_entry_bytes_bounded(
    path: &Path,
    entry: &ArchiveEntryInfo,
    max_bytes: u64,
) -> ArchiveResult<Option<Vec<u8>>> {
    let mut reader = open_entry_reader(path, entry)?;
    let mut out = Vec::with_capacity(entry.uncompressed_size.min(max_bytes as u32) as usize);
    let mut buffer = vec![0u8; BUFFER_SIZE];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if out.len() as u64 + read as u64 > max_bytes {
            return Ok(None);
        }
        out.extend_from_slice(&buffer[..read]);
    }
    Ok(Some(out))
}

/// Streaming single-pass CBZ rewrite: entries are read from the source
/// archive (bounded buffers only), image entries optionally
/// cropped/transcoded in memory (smaller wins; animated/oversized/
/// undecodable entries — including uncropped JPEGs — stream through
/// untouched), and written straight into a sibling tmp archive with
/// data-descriptor + central-directory CRCs. The tmp file is
/// CRC-verified and atomically renamed over the original; cancellation
/// or any failure deletes the tmp file and leaves the original
/// byte-identical. Encrypted archives are refused.
pub fn optimize_cbz(
    path: &Path,
    options: &OptimizeOptions,
    token: &komikku_core::CancellationToken,
) -> ArchiveResult<OptimizeReport> {
    let entries = list_cbz(path)?;
    if entries.iter().any(|e| e.is_encrypted()) {
        return Err(ArchiveError::InvalidZip(
            "encrypted CBZ cannot be optimized".to_string(),
        ));
    }
    let bytes_before = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);

    let process_options = komikku_image::ProcessOptions {
        crop_margins: options.crop_margins,
        to_webp_quality: options.webp_quality,
        ..komikku_image::ProcessOptions::default()
    };

    // Streaming single pass: no temp-directory extraction. Each entry is
    // either processed in memory (bounded), streamed straight from its
    // source slice (STORE passthrough, zero extra flash writes), or
    // streamed through the DEFLATE decoder into the STORE rewrite.
    let mut report = OptimizeReport {
        entries: entries.len(),
        bytes_before,
        ..Default::default()
    };
    let mut planned: Vec<(String, EntrySource)> = Vec::with_capacity(entries.len());
    let mut offset_file = std::fs::File::open(path)?;
    for entry in entries.iter() {
        if token.is_cancelled() {
            return Err(ArchiveError::Cancelled);
        }
        if entry.name.ends_with('/') {
            continue; // directory entries are implicit in file names
        }
        let mut final_name = entry.name.clone();
        let mut source: Option<EntrySource> = None;
        if !should_skip_optimize_by_name(&entry.name, options)
            && u64::from(entry.uncompressed_size) <= OPTIMIZE_MAX_ENTRY_BYTES
        {
            if let Ok(Some(raw)) = read_entry_bytes_bounded(path, entry, OPTIMIZE_MAX_ENTRY_BYTES) {
                if let Some(optimized) = komikku_image::process_image_bytes(&raw, &process_options) {
                    if let Some(info) = komikku_image::probe_bytes(&optimized) {
                        if info.format == "webp" && !final_name.ends_with(".webp") {
                            final_name = with_extension(&entry.name, "webp");
                        }
                        source = Some(EntrySource::Bytes(optimized));
                    }
                }
            }
        }
        let processed = source.is_some();
        if source.is_none() {
            source = Some(if entry.is_stored() {
                EntrySource::Slice {
                    path: path.to_path_buf(),
                    offset: entry_data_offset(&mut offset_file, entry)?,
                    len: u64::from(entry.compressed_size),
                }
            } else {
                EntrySource::Stream(open_entry_reader(path, entry)?)
            });
        }
        if processed {
            report.processed += 1;
        } else {
            report.skipped += 1;
        }
        planned.push((final_name, source.unwrap()));
    }

    // Nothing was actually optimized (e.g. an all-JPEG chapter with
    // cropping off): do not rewrite, fsync, or re-verify the archive at
    // all. The original file stays byte-identical with its mtime intact.
    if report.processed == 0 {
        report.bytes_after = bytes_before;
        return Ok(report);
    }

    // De-collide final names created by extension changes.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (name, _) in planned.iter_mut() {
        if !seen.insert(name.clone()) {
            let mut suffix = 1u32;
            loop {
                let candidate = {
                    let mut candidate = name.clone();
                    let last_slash = candidate.rfind('/').map(|i| i + 1).unwrap_or(0);
                    if let Some(rel) = candidate[last_slash..].rfind('.') {
                        if rel > 0 {
                            candidate.insert_str(last_slash + rel, &format!("-opt{suffix}"));
                        } else {
                            candidate.push_str(&format!("-opt{suffix}"));
                        }
                    } else {
                        candidate.push_str(&format!("-opt{suffix}"));
                    }
                    candidate
                };
                if seen.insert(candidate.clone()) {
                    *name = candidate;
                    break;
                }
                suffix += 1;
            }
        }
    }

    let entry_count = planned.len();
    let tmp_path = sibling_tmp(path);
    let result = write_store_items(planned, &tmp_path, token)
        .and_then(|_| verify_cbz(&tmp_path, token))
        .and_then(|verify| {
            if verify.bad_entries.is_empty() && verify.ok_entries == entry_count {
                std::fs::rename(&tmp_path, path).map_err(ArchiveError::Io)
            } else {
                Err(ArchiveError::InvalidZip(
                    "optimized archive failed CRC verification".to_string(),
                ))
            }
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result?;

    report.bytes_after = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Ok(report)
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
    const MAX_XML: u64 = 1024 * 1024;
    if u64::from(entry.uncompressed_size) > MAX_XML {
        return Err(ArchiveError::InvalidZip("ComicInfo.xml too large".to_string()));
    }
    let reader = open_entry_reader(path, entry)?;
    let mut limited = reader.take(MAX_XML + 1);
    let mut bytes = Vec::with_capacity((entry.uncompressed_size as usize).min(MAX_XML as usize));
    limited.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_XML {
        return Err(ArchiveError::InvalidZip("ComicInfo.xml too large".to_string()));
    }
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

    #[test]
    fn data_descriptor_matches_central_directory() {
        let root = fresh_dir("komikku-archive-descriptor");
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        let payload = b"descriptor-consistency-payload";
        std::fs::write(chapter.join("000.jpg"), payload).expect("page");
        let cbz = root.join("chapter.cbz");
        write_cbz_from_dir(&chapter, &cbz, &token()).expect("write cbz");

        let raw = std::fs::read(&cbz).expect("read raw");
        // Local header: crc/sizes are zero (data-descriptor style).
        assert_eq!(read_u32(&raw, 0).expect("sig"), LOCAL_HEADER_SIG);
        assert_eq!(read_u32(&raw, 14).expect("local crc"), 0);
        assert_eq!(read_u32(&raw, 18).expect("local csize"), 0);
        assert_eq!(read_u32(&raw, 22).expect("local usize"), 0);
        let name_len = read_u16(&raw, 26).expect("name len") as usize;
        let data_start = 30 + name_len;
        assert_eq!(&raw[data_start..data_start + payload.len()], payload);
        // Data descriptor right after the payload must agree with the
        // central directory on crc/sizes — libarchive and Java's
        // ZipInputStream both rely on one of the two being exact.
        let desc = data_start + payload.len();
        assert_eq!(read_u32(&raw, desc).expect("desc sig"), DATA_DESCRIPTOR_SIG);
        let desc_crc = read_u32(&raw, desc + 4).expect("desc crc");
        let desc_csize = read_u32(&raw, desc + 8).expect("desc csize");
        let desc_usize = read_u32(&raw, desc + 12).expect("desc usize");
        let entries = list_cbz(&cbz).expect("list");
        assert_eq!(desc_crc, entries[0].crc32);
        assert_eq!(desc_crc, crc32(payload));
        assert_eq!(desc_csize as usize, payload.len());
        assert_eq!(desc_usize as usize, payload.len());
        assert_eq!(entries[0].compressed_size as usize, payload.len());
        assert_ne!(entries[0].flags & 0x0008, 0, "data-descriptor flag set");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn store_slice_offset_and_fast_extract() {
        let root = fresh_dir("komikku-archive-slice");
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        let payload = vec![42u8; 5000];
        std::fs::write(chapter.join("000.jpg"), b"first").expect("p0");
        std::fs::write(chapter.join("001.jpg"), &payload).expect("p1");
        let cbz = root.join("chapter.cbz");
        write_cbz_from_dir(&chapter, &cbz, &token()).expect("write cbz");

        let (offset, len) = stored_entry_slice(&cbz, "001.jpg")
            .expect("slice")
            .expect("stored slice");
        assert_eq!(len, payload.len() as u64);
        let raw = std::fs::read(&cbz).expect("raw");
        assert_eq!(&raw[offset as usize..offset as usize + len as usize], payload.as_slice());

        let dest = root.join("fast.jpg");
        let extracted = extract_stored_entry(&cbz, "001.jpg", &dest, &token())
            .expect("fast extract")
            .expect("some");
        assert_eq!(extracted, payload.len() as u64);
        assert_eq!(std::fs::read(&dest).expect("read"), payload);

        // Missing entry -> Ok(None), never an error/panic.
        assert_eq!(stored_entry_slice(&cbz, "nope.jpg").expect("missing"), None);

        // DEFLATE entries decline the fast path.
        let deflated = root.join("deflated.cbz");
        {
            let mut encoder =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(b"abc").expect("deflate");
            let compressed = encoder.finish().expect("finish");
            let name = b"x.jpg";
            let mut archive = Vec::new();
            push_u32(&mut archive, LOCAL_HEADER_SIG);
            push_u16(&mut archive, 20);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, METHOD_DEFLATE);
            push_u16(&mut archive, DOS_TIME);
            push_u16(&mut archive, DOS_DATE);
            push_u32(&mut archive, crc32(b"abc"));
            push_u32(&mut archive, compressed.len() as u32);
            push_u32(&mut archive, 3);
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
            push_u32(&mut archive, crc32(b"abc"));
            push_u32(&mut archive, compressed.len() as u32);
            push_u32(&mut archive, 3);
            push_u16(&mut archive, name.len() as u16);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, 0);
            push_u32(&mut archive, 0);
            push_u32(&mut archive, 0);
            archive.extend_from_slice(name);
            let central_size = archive.len() as u32 - central_offset;
            push_u32(&mut archive, EOCD_SIG);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, 1);
            push_u16(&mut archive, 1);
            push_u32(&mut archive, central_size);
            push_u32(&mut archive, central_offset);
            push_u16(&mut archive, 0);
            std::fs::write(&deflated, archive).expect("write deflated");
        }
        assert_eq!(stored_entry_slice(&deflated, "x.jpg").expect("deflate slice"), None);
        assert_eq!(
            extract_stored_entry(&deflated, "x.jpg", &root.join("never.jpg"), &token())
                .expect("deflate fast"),
            None
        );
        assert!(!root.join("never.jpg").exists());
        // Prefetch warms stored entries and declines deflated ones.
        assert_eq!(prefetch_entries(&cbz, &["001.jpg".to_string()]), 1);
        assert_eq!(prefetch_entries(&deflated, &["x.jpg".to_string()]), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cd_cache_invalidates_on_rewrite_and_evicts_lru() {
        let root = fresh_dir("komikku-archive-cdcache");
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        std::fs::write(chapter.join("000.jpg"), b"a").expect("p0");
        let cbz = root.join("chapter.cbz");
        write_cbz_from_dir(&chapter, &cbz, &token()).expect("write 1");
        assert_eq!(cached_list_cbz(&cbz).expect("list 1").len(), 1);

        std::fs::write(chapter.join("001.jpg"), b"bb").expect("p1");
        write_cbz_from_dir(&chapter, &cbz, &token()).expect("write 2");
        assert_eq!(cached_list_cbz(&cbz).expect("list 2").len(), 2, "rewrite invalidates");

        for index in 0..(CD_CACHE_CAPACITY + 4) {
            let dir = root.join(format!("ch{index}"));
            std::fs::create_dir_all(&dir).expect("dir");
            std::fs::write(dir.join("000.jpg"), vec![index as u8; 10]).expect("page");
            let path = root.join(format!("ch{index}.cbz"));
            write_cbz_from_dir(&dir, &path, &token()).expect("write many");
            cached_list_cbz(&path).expect("cache many");
        }
        assert!(cd_cache_lock().len() <= CD_CACHE_CAPACITY, "LRU stays bounded");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn noise_png_bytes() -> Vec<u8> {
        use image::ImageEncoder as _;
        // Gradient + mild noise saved with fast (bloated) PNG compression:
        // the lossless WebP transcode deterministically wins against it.
        let mut state: u32 = 0x9E37_79B9;
        let mut next = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        let mut img = image::RgbaImage::new(160, 160);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            let noise = next() % 24;
            *pixel = image::Rgba([
                ((x * 255 / 160) as u8).saturating_add(noise),
                ((y * 255 / 160) as u8).saturating_add(noise),
                128u8.saturating_add(noise),
                255,
            ]);
        }
        let rgba = image::DynamicImage::ImageRgba8(img).to_rgba8();
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(
            &mut out,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Adaptive,
        )
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .expect("png encode");
        out
    }

    fn build_optimizer_fixture(root: &Path) -> PathBuf {
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        std::fs::write(chapter.join("000.png"), noise_png_bytes()).expect("noise page");
        std::fs::write(
            chapter.join("ComicInfo.xml"),
            comic_info_to_xml("Series", "1"),
        )
        .expect("comicinfo");
        let cbz = root.join("chapter.cbz");
        write_cbz_from_dir(&chapter, &cbz, &token()).expect("write cbz");
        cbz
    }

    #[test]
    fn optimizer_transcodes_and_preserves_metadata() {
        let root = fresh_dir("komikku-archive-optimize");
        let cbz = build_optimizer_fixture(&root);
        let before = std::fs::metadata(&cbz).expect("meta").len();
        let options = OptimizeOptions {
            crop_margins: false,
            webp_quality: Some(80),
        };
        let report = optimize_cbz(&cbz, &options, &token()).expect("optimize");
        assert_eq!(report.entries, 2);
        assert_eq!(report.processed, 1);
        assert_eq!(report.skipped, 1);
        assert_eq!(report.bytes_before, before);
        assert!(report.bytes_after < report.bytes_before, "optimizer shrinks archive");

        let entries = list_cbz(&cbz).expect("list optimized");
        assert!(entries.iter().any(|e| e.name == "000.webp"), "webp entry: {:?}", entries.iter().map(|e| &e.name).collect::<Vec<_>>());
        assert!(entries.iter().any(|e| e.name == "ComicInfo.xml"));
        let verify = verify_cbz(&cbz, &token()).expect("verify optimized");
        assert!(verify.bad_entries.is_empty());
        assert_eq!(verify.ok_entries, 2);
        let info = read_comic_info(&cbz).expect("comicinfo").expect("present");
        assert_eq!(info.series.as_deref(), Some("Series"));
        // No leftovers next to the archive.
        assert!(!root.join("chapter.cbz.tmp").exists());
        assert!(!root.join("chapter.cbz.optimize-tmp").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn optimizer_cancellation_leaves_original_untouched() {
        let root = fresh_dir("komikku-archive-optimize-cancel");
        let cbz = build_optimizer_fixture(&root);
        let original = std::fs::read(&cbz).expect("original bytes");
        let cancelled = token();
        cancelled.cancel();
        let options = OptimizeOptions {
            crop_margins: true,
            webp_quality: Some(80),
        };
        let result = optimize_cbz(&cbz, &options, &cancelled);
        assert!(matches!(result, Err(ArchiveError::Cancelled)));
        assert_eq!(std::fs::read(&cbz).expect("after bytes"), original);
        assert!(!root.join("chapter.cbz.tmp").exists());
        assert!(!root.join("chapter.cbz.optimize-tmp").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn crc32fast_matches_standard_check_vectors() {
        // ISO 3309 check value for "123456789".
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        // Incremental updates (incl. odd splits) match the one-shot value.
        let mut crc = Crc32::new();
        for chunk in [&b"123"[..], &b"4567"[..], &b"89"[..]] {
            crc.update(chunk);
        }
        assert_eq!(crc.finalize(), 0xCBF4_3926);
        // finalize() is non-consuming: repeated calls agree.
        assert_eq!(crc.finalize(), 0xCBF4_3926);
    }

    #[test]
    fn optimizer_passes_jpeg_through_untouched() {
        let root = fresh_dir("komikku-archive-optimize-jpeg");
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        // A real JPEG page (encoded here so the passthrough is exercised
        // against genuine JPEG bytes, not a mislabeled PNG).
        let page = image::DynamicImage::new_rgb8(32, 32);
        let mut jpeg = Vec::new();
        page.write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        std::fs::write(chapter.join("000.jpg"), &jpeg).expect("page");
        std::fs::write(
            chapter.join("ComicInfo.xml"),
            "<ComicInfo><Series>S</Series></ComicInfo>",
        )
        .expect("comicinfo");
        let cbz = root.join("chapter.cbz");
        write_cbz_from_dir(&chapter, &cbz, &token()).expect("write");

        let options = OptimizeOptions {
            crop_margins: false,
            webp_quality: Some(80),
        };
        let report = optimize_cbz(&cbz, &options, &token()).expect("optimize");
        assert_eq!(report.processed, 0, "uncropped JPEG must not be re-encoded");
        assert_eq!(report.skipped, 2);
        assert_eq!(report.bytes_after, report.bytes_before, "unchanged archive must not be rewritten");

        let entries = list_cbz(&cbz).expect("list");
        assert!(entries.iter().any(|e| e.name == "000.jpg"));
        let out = root.join("page-out.jpg");
        extract_stored_entry(&cbz, "000.jpg", &out, &token()).expect("extract");
        assert_eq!(std::fs::read(&out).expect("bytes"), jpeg);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn truncated_cbz_errors_without_panicking() {
        let root = fresh_dir("komikku-archive-truncated");
        let chapter = root.join("chapter");
        std::fs::create_dir_all(&chapter).expect("chapter dir");
        std::fs::write(chapter.join("000.jpg"), vec![9u8; 10_000]).expect("page");
        let cbz = root.join("chapter.cbz");
        write_cbz_from_dir(&chapter, &cbz, &token()).expect("write");
        let raw = std::fs::read(&cbz).expect("raw");
        std::fs::write(&cbz, &raw[..raw.len() / 2]).expect("truncate");
        assert!(list_cbz(&cbz).is_err());
        assert!(cached_list_cbz(&cbz).is_err());
        assert!(extract_stored_entry(&cbz, "000.jpg", &root.join("o.jpg"), &token()).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}



