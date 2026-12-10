//! Bounded `.guac` session recording writer.
//!
//! Writes complete Guacamole protocol instructions (encoded with [`LengthUnit::CodePoints`],
//! matching Apache Guacamole's native `.guac` format and `guacamole-common-js`'s
//! `Guacamole.SessionRecording`) directly to disk without needing a shared Docker volume with
//! `guacd`.
//!
//! Guarantees:
//! - Only complete instructions (ending with `;`) are written, so a recording that hits
//!   `max_bytes` or ends abruptly remains syntactically valid.
//! - Buffered data is flushed both on explicit [`GuacRecorder::finish`] and on [`Drop`].
//! - Non-display / sensitive instructions (`nop`, `disconnect`, `ready`, `clipboard`, `file`,
//!   `pipe`, `argv`, their follow-up `blob`/`ack`/`end` stream packets, and internal empty-opcode
//!   tunnel pings) are excluded.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::protocol::{Instruction, LengthUnit};

/// Default maximum size of a single `.guac` session recording (256 MiB).
pub const DEFAULT_MAX_RECORDING_BYTES: u64 = 256 * 1024 * 1024;

/// Internal buffer size for recording disk writes (64 KiB).
const WRITE_BUF_BYTES: usize = 64 * 1024;

/// Where and how much of a session [`crate::relay()`] should record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingTarget {
    /// Destination `.guac` file path. Parent directories are created if needed.
    pub path: PathBuf,
    /// Hard byte cap on the recording file; once reached, writing stops cleanly at an
    /// instruction boundary while the live console keeps running.
    pub max_bytes: u64,
}

impl RecordingTarget {
    pub fn new(path: impl Into<PathBuf>, max_bytes: u64) -> Self {
        Self {
            path: path.into(),
            max_bytes,
        }
    }
}

/// Summary returned in [`crate::RelayStats::recording`] once a recorded relay finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingOutcome {
    /// Total valid instruction bytes written to the `.guac` file.
    pub bytes_written: u64,
    /// Number of `sync` frames recorded.
    pub frames: u64,
    /// Duration between the first and last recorded `sync` timestamp, in milliseconds.
    pub duration_ms: Option<u64>,
    /// `true` if `max_bytes` was reached and subsequent instructions were omitted.
    pub capped: bool,
    /// First I/O error encountered while creating or writing the recording, if any.
    pub io_error: Option<String>,
}

/// Whether a server-to-client instruction opcode is never recorded on its own.
///
/// Excludes tunnel-internal instructions (`""`), handshake (`ready`), keepalives (`nop`),
/// `disconnect` (which would stop `Guacamole.SessionRecording`'s internal playback client),
/// and sensitive/non-visual stream openers (`clipboard`, `file`, `pipe`, `argv`). Follow-up
/// `blob`/`ack`/`end` packets belonging to those streams are also suppressed by
/// [`GuacRecorder`].
pub fn should_record_instruction(opcode: &str) -> bool {
    !matches!(
        opcode,
        "" | "ready" | "nop" | "disconnect" | "clipboard" | "file" | "pipe" | "argv"
    )
}

/// Whether `opcode` opens a non-visual/sensitive Guacamole stream whose `args[0]` stream index
/// should have its follow-up `blob`, `ack`, and `end` instructions suppressed.
fn is_suppressed_stream_open(opcode: &str) -> bool {
    matches!(opcode, "clipboard" | "file" | "pipe" | "argv")
}

/// Streams complete Guacamole server-to-client instructions into a bounded `.guac` file.
pub struct GuacRecorder {
    writer: BufWriter<File>,
    max_bytes: u64,
    bytes_written: u64,
    frames: u64,
    first_sync_ms: Option<u64>,
    last_sync_ms: Option<u64>,
    capped: bool,
    io_error: Option<String>,
    suppressed_streams: HashSet<String>,
    scratch: String,
    path: PathBuf,
}

impl GuacRecorder {
    /// Create (or truncate) a `.guac` file at `path` (mode `0600` on Unix) bounded by
    /// `max_bytes`.
    pub fn create(path: impl AsRef<Path>, max_bytes: u64) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = open_private_file(&path)?;
        Ok(Self {
            writer: BufWriter::with_capacity(WRITE_BUF_BYTES, file),
            max_bytes,
            bytes_written: 0,
            frames: 0,
            first_sync_ms: None,
            last_sync_ms: None,
            capped: false,
            io_error: None,
            suppressed_streams: HashSet::new(),
            scratch: String::with_capacity(1024),
            path,
        })
    }

    /// Tee one complete server-to-client instruction into the recording.
    pub fn record(&mut self, instr: &Instruction) {
        if is_suppressed_stream_open(&instr.opcode) {
            if let Some(stream_idx) = instr.args.first() {
                self.suppressed_streams.insert(stream_idx.clone());
            }
            return;
        }
        if matches!(instr.opcode.as_str(), "blob" | "ack" | "end")
            && let Some(stream_idx) = instr.args.first()
            && self.suppressed_streams.contains(stream_idx)
        {
            if instr.opcode == "end" {
                self.suppressed_streams.remove(stream_idx);
            }
            return;
        }
        if matches!(instr.opcode.as_str(), "img" | "audio" | "video")
            && let Some(stream_idx) = instr.args.first()
        {
            self.suppressed_streams.remove(stream_idx);
        }
        if self.capped || self.io_error.is_some() || !should_record_instruction(&instr.opcode) {
            return;
        }
        self.scratch.clear();
        instr.encode_into(&mut self.scratch, LengthUnit::CodePoints);
        let len = self.scratch.len() as u64;
        if self.bytes_written.saturating_add(len) > self.max_bytes {
            self.capped = true;
            tracing::warn!(
                path = %self.path.display(),
                bytes_written = self.bytes_written,
                max_bytes = self.max_bytes,
                "console recording reached max size; stopping capture"
            );
            if let Err(e) = self.writer.flush() {
                self.io_error = Some(e.to_string());
            }
            return;
        }
        if let Err(e) = self.writer.write_all(self.scratch.as_bytes()) {
            tracing::warn!(
                path = %self.path.display(),
                error = %e,
                "console recording write failed; stopping capture"
            );
            self.io_error = Some(e.to_string());
            return;
        }
        self.bytes_written += len;
        if instr.opcode == "sync" {
            self.frames += 1;
            if let Some(ts) = instr.args.first().and_then(|s| s.parse::<u64>().ok()) {
                if self.first_sync_ms.is_none() {
                    self.first_sync_ms = Some(ts);
                }
                self.last_sync_ms = Some(ts);
            }
        }
    }

    /// Flush buffered bytes and return the recording summary.
    pub fn finish(mut self) -> RecordingOutcome {
        if let Err(e) = self.writer.flush()
            && self.io_error.is_none()
        {
            self.io_error = Some(e.to_string());
        }
        let duration_ms = match (self.first_sync_ms, self.last_sync_ms) {
            (Some(first), Some(last)) => Some(last.saturating_sub(first)),
            _ => None,
        };
        RecordingOutcome {
            bytes_written: self.bytes_written,
            frames: self.frames,
            duration_ms,
            capped: self.capped,
            io_error: self.io_error.take(),
        }
    }
}

impl Drop for GuacRecorder {
    fn drop(&mut self) {
        let _ = self.writer.flush();
    }
}

#[cfg(unix)]
fn open_private_file(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse_all;

    #[test]
    fn records_valid_guac_stream_and_filters_non_display() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/test.guac");
        let mut rec = GuacRecorder::create(&path, 1024 * 1024).unwrap();
        rec.record(&Instruction::new("", ["uuid"]));
        rec.record(&Instruction::new("ready", ["$abc"]));
        rec.record(&Instruction::new("size", ["0", "1024", "768"]));
        rec.record(&Instruction::new("nop", Vec::<String>::new()));
        rec.record(&Instruction::new("clipboard", ["secret"]));
        rec.record(&Instruction::new("sync", ["1000"]));
        rec.record(&Instruction::new("rect", ["0", "0", "0", "100", "100"]));
        rec.record(&Instruction::new("sync", ["3500"]));
        rec.record(&Instruction::new("disconnect", Vec::<String>::new()));

        let out = rec.finish();
        assert!(!out.capped);
        assert_eq!(out.io_error, None);
        assert_eq!(out.frames, 2);
        assert_eq!(out.duration_ms, Some(2500));

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.len() as u64, out.bytes_written);
        let parsed = parse_all(&text, LengthUnit::CodePoints).unwrap();
        let ops: Vec<&str> = parsed.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["size", "sync", "rect", "sync"]);
    }

    #[test]
    fn caps_cleanly_at_instruction_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cap.guac");
        let first = Instruction::new("size", ["0", "800", "600"]);
        let second = Instruction::new("sync", ["1000"]);
        let third = Instruction::new("sync", ["2000"]);
        let limit = (first.to_string().len() + second.to_string().len() + 3) as u64;

        let mut rec = GuacRecorder::create(&path, limit).unwrap();
        rec.record(&first);
        rec.record(&second);
        rec.record(&third); // would exceed limit -> skipped without partial write
        let out = rec.finish();

        assert!(out.capped);
        assert_eq!(out.frames, 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.len() as u64 <= limit);
        let parsed = parse_all(&text, LengthUnit::CodePoints).unwrap();
        assert_eq!(parsed, vec![first, second]);
    }

    #[test]
    fn flushes_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drop.guac");
        {
            let mut rec = GuacRecorder::create(&path, 1024).unwrap();
            rec.record(&Instruction::new("size", ["0", "640", "480"]));
            rec.record(&Instruction::new("sync", ["500"]));
            // drop without finish()
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed = parse_all(&text, LengthUnit::CodePoints).unwrap();
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn suppresses_clipboard_and_file_stream_blobs_while_preserving_visual_img_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("streams.guac");
        let mut rec = GuacRecorder::create(&path, 1024 * 1024).unwrap();

        rec.record(&Instruction::new("size", ["0", "800", "600"]));
        // Clipboard on stream 1: header + blob + ack + end must all be suppressed.
        rec.record(&Instruction::new("clipboard", ["1", "text/plain"]));
        rec.record(&Instruction::new("blob", ["1", "c2VjcmV0LXBhc3N3b3Jk"]));
        rec.record(&Instruction::new("ack", ["1", "OK", "0"]));
        // Interleaved visual image on stream 2 must be preserved completely.
        rec.record(&Instruction::new(
            "img",
            ["2", "14", "0", "image/png", "0", "0"],
        ));
        rec.record(&Instruction::new("blob", ["2", "iVBORw0KGgo="]));
        rec.record(&Instruction::new("end", ["1"]));
        rec.record(&Instruction::new("end", ["2"]));
        // Reusing stream 1 after `end` for a visual image must now be recorded.
        rec.record(&Instruction::new(
            "img",
            ["1", "14", "0", "image/png", "10", "10"],
        ));
        rec.record(&Instruction::new("blob", ["1", "AAAA"]));
        rec.record(&Instruction::new("end", ["1"]));
        // File/pipe/argv streams are also suppressed.
        rec.record(&Instruction::new(
            "file",
            ["3", "application/octet-stream", "secret.txt"],
        ));
        rec.record(&Instruction::new("blob", ["3", "c2VjcmV0"]));
        rec.record(&Instruction::new("end", ["3"]));
        rec.record(&Instruction::new("sync", ["1000"]));

        let out = rec.finish();
        assert_eq!(out.frames, 1);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("c2VjcmV0LXBhc3N3b3Jk"),
            "clipboard secret leaked"
        );
        assert!(!text.contains("c2VjcmV0"), "file secret leaked");
        let parsed = parse_all(&text, LengthUnit::CodePoints).unwrap();
        let summary: Vec<(&str, Option<&str>)> = parsed
            .iter()
            .map(|i| (i.opcode.as_str(), i.args.first().map(String::as_str)))
            .collect();
        assert_eq!(
            summary,
            [
                ("size", Some("0")),
                ("img", Some("2")),
                ("blob", Some("2")),
                ("end", Some("2")),
                ("img", Some("1")),
                ("blob", Some("1")),
                ("end", Some("1")),
                ("sync", Some("1000")),
            ]
        );
    }
}
