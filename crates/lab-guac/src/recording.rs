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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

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

/// Shared, cheaply cloneable control handle for an active [`GuacRecorder`].
///
/// Allows callers (such as `labd` during secret injection or trajectory logging) to:
/// - pause and resume `.guac` frame capture atomically without closing the session, and
/// - query the monotonic elapsed milliseconds since recording start (`guac_offset_ms`).
#[derive(Debug, Clone)]
pub struct RecordingControl {
    paused: Arc<AtomicBool>,
    guard_count: Arc<AtomicUsize>,
    started_at: Instant,
}

impl Default for RecordingControl {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingControl {
    /// Create a fresh unpaused recording control handle anchored at `Instant::now()`.
    pub fn new() -> Self {
        Self::with_pause_flag(Arc::new(AtomicBool::new(false)))
    }

    /// Create a recording control handle backed by an externally shared `paused` flag
    /// (for example, a per-machine pause flag shared across multiple active recordings).
    pub fn with_pause_flag(paused: Arc<AtomicBool>) -> Self {
        Self {
            paused,
            guard_count: Arc::new(AtomicUsize::new(0)),
            started_at: Instant::now(),
        }
    }

    /// Pause recording so incoming server canvas/draw instructions are dropped instead of
    /// written to the `.guac` file.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    /// Resume recording after a previous [`Self::pause`].
    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    /// Set the pause state directly.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    /// Whether recording is currently paused (manually or via one or more active
    /// [`RecordingPauseGuard`]s).
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst) || self.guard_count.load(Ordering::SeqCst) > 0
    }

    /// Clone the underlying shared atomic pause flag.
    pub fn pause_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.paused)
    }

    /// Pause recording until the returned RAII guard is dropped.
    ///
    /// Reference-counted via an [`AtomicUsize`] so overlapping guards on the same
    /// [`RecordingControl`] (or clones of it) keep recording paused until the last guard drops.
    pub fn pause_guard(&self) -> RecordingPauseGuard {
        self.guard_count.fetch_add(1, Ordering::SeqCst);
        RecordingPauseGuard {
            guard_count: Arc::clone(&self.guard_count),
        }
    }

    /// Monotonic milliseconds elapsed since this recording control was created.
    ///
    /// Suitable for `guac_offset_ms` in trajectory logs aligned with `.guac` playback.
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Monotonic [`Instant`] when this recording control was created.
    pub fn started_at(&self) -> Instant {
        self.started_at
    }
}

/// RAII guard returned by [`RecordingControl::pause_guard`] that decrements the active guard
/// count when dropped, resuming recording only once no guards remain and manual pause is off.
#[must_use = "dropping the guard immediately releases its pause hold"]
#[derive(Debug)]
pub struct RecordingPauseGuard {
    guard_count: Arc<AtomicUsize>,
}

impl Drop for RecordingPauseGuard {
    fn drop(&mut self) {
        self.guard_count.fetch_sub(1, Ordering::SeqCst);
    }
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
    control: RecordingControl,
}

impl GuacRecorder {
    /// Create (or truncate) a `.guac` file at `path` (mode `0600` on Unix) bounded by
    /// `max_bytes`.
    pub fn create(path: impl AsRef<Path>, max_bytes: u64) -> std::io::Result<Self> {
        Self::create_with_control(path, max_bytes, RecordingControl::new())
    }

    /// Create (or truncate) a `.guac` file at `path` bounded by `max_bytes`, wired to a
    /// shared [`RecordingControl`] for atomic pause/blanking and monotonic `elapsed_ms`.
    pub fn create_with_control(
        path: impl AsRef<Path>,
        max_bytes: u64,
        control: RecordingControl,
    ) -> std::io::Result<Self> {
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
            control,
        })
    }

    /// Convenience constructor wiring an existing shared `Arc<AtomicBool>` pause flag.
    pub fn create_with_pause(
        path: impl AsRef<Path>,
        max_bytes: u64,
        paused: Arc<AtomicBool>,
    ) -> std::io::Result<Self> {
        Self::create_with_control(path, max_bytes, RecordingControl::with_pause_flag(paused))
    }

    /// Access this recorder's shared [`RecordingControl`].
    pub fn control(&self) -> &RecordingControl {
        &self.control
    }

    /// Monotonic milliseconds elapsed since this recording started.
    pub fn elapsed_ms(&self) -> u64 {
        self.control.elapsed_ms()
    }

    /// Whether recording is currently paused via its [`RecordingControl`].
    pub fn is_paused(&self) -> bool {
        self.control.is_paused()
    }

    /// Whether `max_bytes` has been reached and subsequent writes are suppressed.
    pub fn is_capped(&self) -> bool {
        self.capped
    }

    /// First I/O error encountered while writing to the recording file, if any.
    pub fn io_error(&self) -> Option<&str> {
        self.io_error.as_deref()
    }

    /// Total valid instruction bytes written to the `.guac` file so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Tee one complete server-to-client instruction into the recording.
    pub fn record(&mut self, instr: &Instruction) {
        if is_suppressed_stream_open(&instr.opcode) {
            if let Some(stream_idx) = instr.args.first() {
                self.suppressed_streams.insert(stream_idx.clone());
            }
            return;
        }
        let paused = self.control.is_paused();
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
            if paused {
                // Suppress the entire visual stream started while paused so trailing
                // `blob`/`end` packets cannot leak secret pixels if unpaused mid-stream.
                self.suppressed_streams.insert(stream_idx.clone());
                return;
            }
            self.suppressed_streams.remove(stream_idx);
        }
        if paused
            || self.capped
            || self.io_error.is_some()
            || !should_record_instruction(&instr.opcode)
        {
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

    #[test]
    fn pause_suppresses_frames_and_streams_then_resumes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paused.guac");
        let control = RecordingControl::new();
        let mut rec =
            GuacRecorder::create_with_control(&path, 1024 * 1024, control.clone()).unwrap();

        // Pre-pause frames are recorded.
        rec.record(&Instruction::new("size", ["0", "1024", "768"]));
        rec.record(&Instruction::new("rect", ["0", "0", "0", "10", "10"]));
        rec.record(&Instruction::new("sync", ["1000"]));

        // Pause: canvas draws, syncs, visual image streams, and clipboard opened during pause
        // must never be written.
        {
            let _guard = control.pause_guard();
            assert!(control.is_paused());
            assert!(rec.is_paused());

            rec.record(&Instruction::new("rect", ["0", "10", "10", "20", "20"]));
            rec.record(&Instruction::new(
                "cfill",
                ["14", "0", "255", "0", "0", "255"],
            ));
            rec.record(&Instruction::new(
                "img",
                ["5", "14", "0", "image/png", "0", "0"],
            ));
            rec.record(&Instruction::new("blob", ["5", "c2VjcmV0LWZyYW1lLTE="]));
            rec.record(&Instruction::new("sync", ["2000"]));
            // Clipboard opened during pause stays suppressed even after unpausing.
            rec.record(&Instruction::new("clipboard", ["6", "text/plain"]));
            // Pipe/argv opened during pause also stay suppressed.
            rec.record(&Instruction::new("pipe", ["7", "text/plain", "secret"]));
            rec.record(&Instruction::new("argv", ["8", "text/plain", "secret-arg"]));
        }
        assert!(!control.is_paused());

        // Trailing blobs for stream 5 (img started during pause) and streams 6/7/8
        // (clipboard/pipe/argv started during pause) must still be dropped after unpause.
        rec.record(&Instruction::new("blob", ["5", "c2VjcmV0LWZyYW1lLTI="]));
        rec.record(&Instruction::new("end", ["5"]));
        rec.record(&Instruction::new("blob", ["6", "c2VjcmV0LWNsaXA="]));
        rec.record(&Instruction::new("end", ["6"]));
        rec.record(&Instruction::new("blob", ["7", "c2VjcmV0LXBpcGU="]));
        rec.record(&Instruction::new("end", ["7"]));
        rec.record(&Instruction::new("blob", ["8", "c2VjcmV0LWFyZ3Y="]));
        rec.record(&Instruction::new("end", ["8"]));

        // Post-pause frames and reused stream 5 record cleanly again.
        rec.record(&Instruction::new(
            "img",
            ["5", "14", "0", "image/png", "5", "5"],
        ));
        rec.record(&Instruction::new("blob", ["5", "cHVibGljLWZyYW1l"]));
        rec.record(&Instruction::new("end", ["5"]));
        rec.record(&Instruction::new("sync", ["3500"]));

        let out = rec.finish();
        assert!(!out.capped);
        assert_eq!(out.io_error, None);
        assert_eq!(out.frames, 2);
        assert_eq!(out.duration_ms, Some(2500));

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("c2VjcmV0"),
            "secret payload leaked into .guac"
        );
        assert!(text.contains("cHVibGljLWZyYW1l"));

        let parsed = parse_all(&text, LengthUnit::CodePoints).unwrap();
        let ops: Vec<&str> = parsed.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["size", "rect", "sync", "img", "blob", "end", "sync"]);
    }

    #[test]
    fn shared_atomic_pause_flag_controls_recorder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atomic.guac");
        let paused = Arc::new(AtomicBool::new(false));
        let mut rec =
            GuacRecorder::create_with_pause(&path, 1024 * 1024, Arc::clone(&paused)).unwrap();

        rec.record(&Instruction::new("size", ["0", "640", "480"]));
        paused.store(true, Ordering::SeqCst);
        rec.record(&Instruction::new("rect", ["0", "1", "2", "3", "4"]));
        paused.store(false, Ordering::SeqCst);
        rec.record(&Instruction::new("sync", ["500"]));

        let out = rec.finish();
        assert_eq!(out.frames, 1);
        let parsed = parse_all(
            &std::fs::read_to_string(&path).unwrap(),
            LengthUnit::CodePoints,
        )
        .unwrap();
        let ops: Vec<&str> = parsed.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["size", "sync"]);
    }

    #[tokio::test]
    async fn elapsed_ms_advances_monotonically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("elapsed.guac");
        let control = RecordingControl::new();
        let rec = GuacRecorder::create_with_control(&path, 1024, control.clone()).unwrap();

        let t0 = control.elapsed_ms();
        let r0 = rec.elapsed_ms();
        assert!(r0 >= t0);
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let t1 = control.elapsed_ms();
        let r1 = rec.elapsed_ms();
        assert!(t1 > t0, "expected elapsed_ms to advance: t0={t0}, t1={t1}");
        assert!(r1 >= t1);
    }

    #[test]
    fn overlapping_pause_guards_stay_paused_until_last_drops() {
        let control = RecordingControl::new();
        let clone = control.clone();
        assert!(!control.is_paused());

        // FIFO drop order: Guard A drops first while Guard B is still live.
        let guard_a = control.pause_guard();
        let guard_b = clone.pause_guard();
        assert!(control.is_paused());
        assert!(clone.is_paused());

        drop(guard_a);
        assert!(
            control.is_paused(),
            "dropping first overlapping guard must not unpause while second guard is active"
        );
        assert!(clone.is_paused());

        drop(guard_b);
        assert!(!control.is_paused());

        // Manual pause remains active after a nested pause_guard drops.
        control.pause();
        let guard_c = control.pause_guard();
        assert!(control.is_paused());
        drop(guard_c);
        assert!(control.is_paused());
        control.resume();
        assert!(!control.is_paused());
    }
}
