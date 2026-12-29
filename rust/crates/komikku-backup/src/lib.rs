//! Streaming backup primitives.
//!
//! Komikku backups (`.tachibk`) are protobuf payloads wrapped in gzip.
//! The Kotlin side owns the generated schema classes and the database
//! restore logic; this crate owns the streaming plumbing around them:
//!
//! * [gunzip_to] / [gzip_file] stream with fixed 64 KiB buffers so a
//!   multi-hundred-MB library backup never needs to fit in memory,
//! * [validate_backup] gunzips a backup file and walks the protobuf wire
//!   format incrementally (varint tags, length-delimited and fixed-width
//!   fields) without any schema knowledge — a fast pre-restore sanity
//!   check that catches truncated/corrupt files before Kotlin spends
//!   minutes half-restoring them,
//! * [plan_merge] computes insert/update id sets for conflict-free restore
//!   merges (categories, tracks, … keyed by database id).
//!
//! Wire-format validation is intentionally shallow: it proves the payload
//! is well-formed protobuf *framing*, not that fields match a particular
//! schema version. Schema validation remains Kotlin's job.

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;

#[derive(Debug)]
pub enum BackupError {
    Io(io::Error),
    InvalidBackup(String),
    Cancelled,
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackupError::Io(e) => write!(f, "io error: {e}"),
            BackupError::InvalidBackup(msg) => write!(f, "invalid backup: {msg}"),
            BackupError::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for BackupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            BackupError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for BackupError {
    fn from(e: io::Error) -> Self {
        BackupError::Io(e)
    }
}

pub type BackupResult<T> = Result<T, BackupError>;

const BUFFER_SIZE: usize = 64 * 1024;
const MAX_PROTO_FIELD_NUMBER: u64 = 536_870_911;

fn unique_tmp_path(dst: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut tmp_os = dst.as_os_str().to_os_string();
    tmp_os.push(format!(".tmp.{pid}.{seq}"));
    std::path::PathBuf::from(tmp_os)
}

/// Streams gzip decompression from `source` to `sink`, returning the
/// decompressed byte count. A corrupt/truncated gzip stream surfaces as an
/// io error from flate2 (the caller maps it to "invalid backup").
pub fn gunzip_to<S: Read, W: Write>(
    source: S,
    sink: &mut W,
    token: &komikku_core::CancellationToken,
) -> BackupResult<u64> {
    let buffered = io::BufReader::with_capacity(BUFFER_SIZE, source);
    let mut decoder = flate2::read::GzDecoder::new(buffered);
    let mut buffer = vec![0u8; BUFFER_SIZE];
    let mut total = 0u64;
    loop {
        let read = decoder.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if token.is_cancelled() {
            return Err(BackupError::Cancelled);
        }
        sink.write_all(&buffer[..read])?;
        total += read as u64;
    }
    Ok(total)
}

/// Gzip-compresses `src` into `dst` atomically (`<dst>.tmp` then rename).
/// Returns the decompressed (source) byte count.
pub fn gzip_file(
    src: &Path,
    dst: &Path,
    token: &komikku_core::CancellationToken,
) -> BackupResult<u64> {
    let tmp_path = unique_tmp_path(dst);
    let result = (|| -> BackupResult<u64> {
        let input = std::fs::File::open(src)?;
        let output = std::fs::File::create(&tmp_path)?;
        let mut encoder = flate2::write::GzEncoder::new(output, flate2::Compression::default());
        let mut reader = io::BufReader::with_capacity(BUFFER_SIZE, input);
        let mut buffer = vec![0u8; BUFFER_SIZE];
        let mut total = 0u64;
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            if token.is_cancelled() {
                return Err(BackupError::Cancelled);
            }
            encoder.write_all(&buffer[..read])?;
            total += read as u64;
        }
        let mut finished = encoder.finish()?;
        finished.flush()?;
        finished.sync_all()?;
        Ok(total)
    })();
    match result {
        Ok(total) => {
            std::fs::rename(&tmp_path, dst)?;
            Ok(total)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// Incremental protobuf wire-format walker
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum WalkerState {
    /// Accumulating a tag varint.
    Tag { value: u64, shift: u32 },
    /// Accumulating a varint value (wire type 0); contents discarded.
    VarintValue { value: u64, shift: u32 },
    /// Accumulating a length varint (wire type 2).
    Length { value: u64, shift: u32 },
    /// Skipping `remaining` raw bytes (fixed-width or length-delimited).
    Skip { remaining: u64 },
}

/// Schema-free protobuf framing validator. Feed decompressed bytes in any
/// chunking (including byte-by-byte); [finish](Self::finish) reports whether
/// the stream ended exactly on a field boundary.
#[derive(Clone, Debug)]
pub struct WireWalker {
    state: WalkerState,
    fields: u64,
}

impl Default for WireWalker {
    fn default() -> Self {
        Self::new()
    }
}

fn feed_varint(value: &mut u64, shift: &mut u32, byte: u8) -> Result<bool, String> {
    if *shift >= 64 || (*shift == 63 && (byte & !0x01) != 0) {
        return Err("varint too long".to_string());
    }
    *value |= ((byte & 0x7F) as u64) << *shift;
    *shift += 7;
    Ok(byte & 0x80 == 0)
}

impl WireWalker {
    pub fn new() -> Self {
        Self {
            state: WalkerState::Tag { value: 0, shift: 0 },
            fields: 0,
        }
    }

    pub fn fields(&self) -> u64 {
        self.fields
    }

    #[inline]
    fn apply_tag(&mut self, tag: u64) -> Result<(), String> {
        let wire = (tag & 0x7) as usize;
        let field = tag >> 3;
        if field == 0 {
            return Err("tag with field number 0".to_string());
        }
        if field > MAX_PROTO_FIELD_NUMBER {
            return Err("tag field number out of range".to_string());
        }
        self.fields += 1;
        self.state = match wire {
            0 => WalkerState::VarintValue { value: 0, shift: 0 },
            1 => WalkerState::Skip { remaining: 8 },
            5 => WalkerState::Skip { remaining: 4 },
            2 => WalkerState::Length { value: 0, shift: 0 },
            other => {
                return Err(format!("unsupported wire type {other}"));
            }
        };
        Ok(())
    }

    pub fn feed(&mut self, mut bytes: &[u8]) -> Result<(), String> {
        while !bytes.is_empty() {
            match &mut self.state {
                WalkerState::Skip { remaining } => {
                    let take = (*remaining).min(bytes.len() as u64);
                    bytes = &bytes[take as usize..];
                    *remaining -= take;
                    if *remaining == 0 {
                        self.state = WalkerState::Tag { value: 0, shift: 0 };
                    }
                }
                WalkerState::Tag { value, shift } => {
                    let byte = bytes[0];
                    bytes = &bytes[1..];
                    if *shift == 0 && (byte & 0x80) == 0 {
                        self.apply_tag(byte as u64)?;
                    } else if feed_varint(value, shift, byte)? {
                        let tag = *value;
                        self.apply_tag(tag)?;
                    }
                }
                WalkerState::VarintValue { value, shift } => {
                    let byte = bytes[0];
                    bytes = &bytes[1..];
                    if *shift == 0 && (byte & 0x80) == 0 {
                        self.state = WalkerState::Tag { value: 0, shift: 0 };
                    } else if feed_varint(value, shift, byte)? {
                        self.state = WalkerState::Tag { value: 0, shift: 0 };
                    }
                }
                WalkerState::Length { value, shift } => {
                    let byte = bytes[0];
                    bytes = &bytes[1..];
                    let done = if *shift == 0 && (byte & 0x80) == 0 {
                        *value = byte as u64;
                        true
                    } else {
                        feed_varint(value, shift, byte)?
                    };
                    if done {
                        let length = *value;
                        self.state = if length == 0 {
                            WalkerState::Tag { value: 0, shift: 0 }
                        } else {
                            WalkerState::Skip { remaining: length }
                        };
                    }
                }
            }
        }
        Ok(())
    }

    /// Ends the stream. Ok only when positioned exactly between fields.
    pub fn finish(&self) -> Result<(), String> {
        match &self.state {
            WalkerState::Tag { shift: 0, .. } => Ok(()),
            WalkerState::Tag { .. } => Err("truncated tag varint".to_string()),
            WalkerState::VarintValue { .. } => Err("truncated varint value".to_string()),
            WalkerState::Length { .. } => Err("truncated length varint".to_string()),
            WalkerState::Skip { remaining } => {
                Err(format!("truncated payload: {remaining} bytes missing"))
            }
        }
    }
}

/// Outcome of validating one backup file.
#[derive(Clone, Debug, Default)]
pub struct ValidationReport {
    /// False when any stage failed; see `error` for the first failure.
    pub valid: bool,
    /// True when the outer gzip stream decompressed cleanly to EOF.
    pub gzip_ok: bool,
    /// Decompressed payload size in bytes (0 when gzip failed).
    pub decompressed_bytes: u64,
    /// Top-level protobuf fields walked before any framing error.
    pub protobuf_fields: u64,
    pub error: Option<String>,
}

/// Validates a `.tachibk` backup file in one streaming pass: gunzip while
/// walking protobuf framing, counting fields, never holding more than one
/// buffer in memory. IO failures opening the file are returned as errors;
/// corrupt content is reported in the [ValidationReport] instead.
pub fn validate_backup(path: &Path, token: &komikku_core::CancellationToken) -> BackupResult<ValidationReport> {
    let file = std::fs::File::open(path)?;
    validate_from_reader(file, token)
}

/// FD-backed variant for SAF `content://` backups: Kotlin detaches the
/// ParcelFileDescriptor fd (ownership transfers to Rust) and passes the
/// raw fd here. The File built from it owns the fd: reading consumes it
/// and dropping closes it exactly once. Streaming reads work on
/// non-seekable pipe-backed fds from cloud document providers too.
#[cfg(unix)]
pub fn validate_backup_fd(
    fd: std::os::unix::io::RawFd,
    token: &komikku_core::CancellationToken,
) -> BackupResult<ValidationReport> {
    if fd < 0 {
        return Err(BackupError::InvalidBackup(format!("invalid fd: {fd}")));
    }
    use std::os::unix::io::FromRawFd;
    // SAFETY: caller guarantees exclusive ownership of `fd` (obtained
    // via ParcelFileDescriptor.detachFd on a descriptor opened solely
    // for this validation); File takes ownership and closes on drop.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    validate_from_reader(file, token)
}

/// Shared streaming validator over any reader (file or detached fd).
pub fn validate_from_reader<R: std::io::Read>(
    reader: R,
    token: &komikku_core::CancellationToken,
) -> BackupResult<ValidationReport> {
    let buffered = io::BufReader::with_capacity(BUFFER_SIZE, reader);
    let mut decoder = flate2::read::GzDecoder::new(buffered);
    let mut walker = WireWalker::new();
    let mut report = ValidationReport::default();
    let mut buffer = vec![0u8; BUFFER_SIZE];
    loop {
        match decoder.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if token.is_cancelled() {
                    return Err(BackupError::Cancelled);
                }
                report.decompressed_bytes += read as u64;
                if let Err(message) = walker.feed(&buffer[..read]) {
                    report.protobuf_fields = walker.fields();
                    report.error = Some(message);
                    return Ok(report);
                }
            }
            Err(e) => {
                report.protobuf_fields = walker.fields();
                report.error = Some(format!("gzip stream corrupt: {e}"));
                return Ok(report);
            }
        }
    }
    report.gzip_ok = true;
    report.protobuf_fields = walker.fields();
    match walker.finish() {
        Ok(()) if walker.fields() > 0 => {
            report.valid = true;
        }
        Ok(()) => {
            report.error = Some("empty protobuf payload".to_string());
        }
        Err(message) => {
            report.error = Some(message);
        }
    }
    Ok(report)
}

/// Splits incoming restore IDs into inserts (not present locally) and
/// updates (already present), both sorted and deduplicated. Keyed purely
/// by database id; callers apply the sets inside one transaction.
pub fn plan_merge(existing_ids: &[i64], incoming_ids: &[i64]) -> (Vec<i64>, Vec<i64>) {
    let existing: BTreeSet<i64> = existing_ids.iter().copied().collect();
    let incoming: BTreeSet<i64> = incoming_ids.iter().copied().collect();
    let inserts: Vec<i64> = incoming.difference(&existing).copied().collect();
    let updates: Vec<i64> = incoming.intersection(&existing).copied().collect();
    (inserts, updates)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> komikku_core::CancellationToken {
        komikku_core::CancellationToken::new()
    }

    /// field 1, varint 150 | field 2, length-delimited "hi" | field 3, fixed32 bytes.
    fn sample_payload() -> Vec<u8> {
        vec![
            0x08, 0x96, 0x01, // field 1 varint = 150
            0x12, 0x02, b'h', b'i', // field 2 LEN
            0x1D, 1, 2, 3, 4, // field 3 wire 5 (fixed32)
            0x21, 1, 2, 3, 4, 5, 6, 7, 8, // field 4 wire 1 (fixed64)
        ]
    }

    #[test]
    fn wire_walker_counts_fields_regardless_of_chunking() {
        let payload = sample_payload();
        let mut whole = WireWalker::new();
        whole.feed(&payload).expect("feed whole");
        whole.finish().expect("finish whole");
        assert_eq!(whole.fields(), 4);

        let mut bytewise = WireWalker::new();
        for byte in &payload {
            bytewise.feed(&[*byte]).expect("feed byte");
        }
        bytewise.finish().expect("finish bytewise");
        assert_eq!(bytewise.fields(), 4);
    }

    #[test]
    fn wire_walker_rejects_truncation_and_bad_tags() {
        let mut truncated = WireWalker::new();
        truncated.feed(&[0x12, 0x05, b'a']).expect("feed partial");
        assert!(truncated.finish().is_err());

        let mut bad_wire = WireWalker::new();
        assert!(bad_wire.feed(&[0x0F]).is_err()); // field 1, wire 7 (invalid)

        let mut field_zero = WireWalker::new();
        assert!(field_zero.feed(&[0x00]).is_err());

        let mut split_varint = WireWalker::new();
        split_varint.feed(&[0x08, 0x96]).expect("feed partial varint");
        assert!(split_varint.finish().is_err());

        // Overflowing 64-bit varint (10th byte with bit 1 set) must fail.
        let mut overflow = WireWalker::new();
        assert!(overflow
            .feed(&[0x08, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02])
            .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn validate_backup_fd_rejects_negative_fd() {
        assert!(validate_backup_fd(-1, &token()).is_err());
    }

    #[test]
    fn gzip_round_trip_and_validate() {
        let dir = std::env::temp_dir().join("komikku-backup-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let payload = sample_payload();
        let src = dir.join("payload.bin");
        std::fs::write(&src, &payload).expect("write payload");
        let gz = dir.join("backup.tachibk");
        let total = gzip_file(&src, &gz, &token()).expect("gzip file");
        assert_eq!(total, payload.len() as u64);

        let report = validate_backup(&gz, &token()).expect("validate backup");
        assert!(report.valid, "report: {report:?}");
        assert!(report.gzip_ok);
        assert_eq!(report.protobuf_fields, 4);
        assert_eq!(report.decompressed_bytes, payload.len() as u64);

        // gunzip_to round-trips the exact bytes.
        let mut sink = Vec::new();
        let file = std::fs::File::open(&gz).expect("open gz");
        gunzip_to(file, &mut sink, &token()).expect("gunzip");
        assert_eq!(sink, payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_gzip_is_reported_not_panicked() {
        let dir = std::env::temp_dir().join("komikku-backup-corrupt-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let bad = dir.join("bad.tachibk");
        std::fs::write(&bad, b"this is not gzip data at all............").expect("write bad");
        let report = validate_backup(&bad, &token()).expect("validate bad");
        assert!(!report.valid);
        assert!(!report.gzip_ok);
        assert!(report.error.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_plan_splits_inserts_and_updates() {
        let (inserts, updates) = plan_merge(&[1, 2, 3], &[2, 3, 4, 4, 5]);
        assert_eq!(inserts, vec![4, 5]);
        assert_eq!(updates, vec![2, 3]);
        assert_eq!(plan_merge(&[], &[]), (Vec::new(), Vec::new()));
    }
}

