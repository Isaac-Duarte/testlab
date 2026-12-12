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
//!   `pipe`, `argv`, `body`, `filesystem`, `required`, `log`, their follow-up `blob`/`ack`/`end`
//!   stream packets, and internal empty-opcode tunnel pings) are excluded.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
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
/// and sensitive/non-visual instructions (`clipboard`, `file`, `pipe`, `argv`, `body`,
/// `filesystem`, `required`, `log`). Follow-up `blob`/`ack`/`end` packets belonging to
/// suppressed streams are also dropped by [`GuacRecorder`].
pub fn should_record_instruction(opcode: &str) -> bool {
    !matches!(
        opcode,
        "" | "ready"
            | "nop"
            | "disconnect"
            | "clipboard"
            | "file"
            | "pipe"
            | "argv"
            | "body"
            | "filesystem"
            | "required"
            | "log"
    )
}

/// If `instr` opens a non-visual/sensitive Guacamole stream, returns the stream index whose
/// follow-up `blob`, `ack`, and `end` instructions must be suppressed.
///
/// Most stream openers carry the stream index in `args[0]`, whereas `body`
/// (`body,OBJECT,STREAM,MIMETYPE,NAME;`) carries it in `args[1]`.
fn suppressed_stream_index(instr: &Instruction) -> Option<&str> {
    match instr.opcode.as_str() {
        "clipboard" | "file" | "pipe" | "argv" => instr.args.first().map(String::as_str),
        "body" => instr.args.get(1).map(String::as_str),
        _ => None,
    }
}

#[derive(Debug, Default)]
struct PauseState {
    manual: AtomicBool,
    guards: AtomicUsize,
}

/// Shared, cheaply cloneable control handle for an active [`GuacRecorder`].
///
/// Allows callers (such as `labd` during secret injection or trajectory logging) to:
/// - pause and resume `.guac` frame capture atomically without closing the session, and
/// - query the monotonic elapsed milliseconds since recording start (`guac_offset_ms`).
#[derive(Debug, Clone)]
pub struct RecordingControl {
    state: Arc<PauseState>,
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
        Self {
            state: Arc::new(PauseState::default()),
            started_at: Instant::now(),
        }
    }

    /// Pause recording so incoming server canvas/draw instructions are dropped instead of
    /// written to the `.guac` file.
    pub fn pause(&self) {
        self.state.manual.store(true, Ordering::SeqCst);
    }

    /// Resume recording after a previous [`Self::pause`].
    pub fn resume(&self) {
        self.state.manual.store(false, Ordering::SeqCst);
    }

    /// Set the pause state directly.
    pub fn set_paused(&self, paused: bool) {
        self.state.manual.store(paused, Ordering::SeqCst);
    }

    /// Whether recording is currently paused (manually or via one or more active
    /// [`RecordingPauseGuard`]s).
    pub fn is_paused(&self) -> bool {
        self.state.manual.load(Ordering::SeqCst) || self.state.guards.load(Ordering::SeqCst) > 0
    }

    /// Pause recording until the returned RAII guard is dropped.
    ///
    /// Reference-counted via an [`AtomicUsize`] so overlapping guards on the same
    /// [`RecordingControl`] (or clones of it) keep recording paused until the last guard drops.
    pub fn pause_guard(&self) -> RecordingPauseGuard {
        self.state.guards.fetch_add(1, Ordering::SeqCst);
        RecordingPauseGuard {
            state: Arc::clone(&self.state),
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
    state: Arc<PauseState>,
}

impl Drop for RecordingPauseGuard {
    fn drop(&mut self) {
        self.state.guards.fetch_sub(1, Ordering::SeqCst);
    }
}

enum RecorderSink {
    File(File),
    #[cfg(test)]
    Mock(tests::MockSink),
}

impl RecorderSink {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self {
            Self::File(file) => file.write_all(bytes),
            #[cfg(test)]
            Self::Mock(mock) => mock.write_all(bytes),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::File(file) => file.flush(),
            #[cfg(test)]
            Self::Mock(mock) => mock.flush(),
        }
    }

    fn truncate_to(&mut self, len: u64) {
        match self {
            Self::File(file) => {
                let _ = file.set_len(len);
            }
            #[cfg(test)]
            Self::Mock(mock) => mock.truncate_to(len),
        }
    }
}

/// Streams complete Guacamole server-to-client instructions into a bounded `.guac` file.
pub struct GuacRecorder {
    sink: RecorderSink,
    /// Instruction-aligned write buffer: never splits a Guacamole instruction across flushes.
    buf: Vec<u8>,
    max_bytes: u64,
    /// Bytes successfully written and flushed to `sink`.
    flushed_bytes: u64,
    frames: u64,
    pending_frames: u64,
    first_sync_ms: Option<u64>,
    last_sync_ms: Option<u64>,
    pending_first_sync_ms: Option<u64>,
    pending_last_sync_ms: Option<u64>,
    capped: bool,
    finished: bool,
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
        Ok(Self::from_sink(
            RecorderSink::File(file),
            path,
            max_bytes,
            control,
        ))
    }

    fn from_sink(
        sink: RecorderSink,
        path: PathBuf,
        max_bytes: u64,
        control: RecordingControl,
    ) -> Self {
        Self {
            sink,
            buf: Vec::with_capacity(WRITE_BUF_BYTES),
            max_bytes,
            flushed_bytes: 0,
            frames: 0,
            pending_frames: 0,
            first_sync_ms: None,
            last_sync_ms: None,
            pending_first_sync_ms: None,
            pending_last_sync_ms: None,
            capped: false,
            finished: false,
            io_error: None,
            suppressed_streams: HashSet::new(),
            scratch: String::with_capacity(1024),
            path,
            control,
        }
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

    /// Total valid instruction bytes flushed to the `.guac` file so far.
    pub fn bytes_written(&self) -> u64 {
        self.flushed_bytes
    }

    fn queued_bytes(&self) -> u64 {
        self.flushed_bytes.saturating_add(self.buf.len() as u64)
    }

    fn commit_pending_syncs(&mut self) {
        self.frames += self.pending_frames;
        self.pending_frames = 0;
        if self.first_sync_ms.is_none() {
            self.first_sync_ms = self.pending_first_sync_ms;
        }
        if let Some(last) = self.pending_last_sync_ms {
            self.last_sync_ms = Some(last);
        }
        self.pending_first_sync_ms = None;
        self.pending_last_sync_ms = None;
    }

    fn clear_pending_syncs(&mut self) {
        self.pending_frames = 0;
        self.pending_first_sync_ms = None;
        self.pending_last_sync_ms = None;
    }

    fn handle_write_failure(&mut self, e: &std::io::Error) {
        tracing::warn!(
            path = %self.path.display(),
            error = %e,
            flushed_bytes = self.flushed_bytes,
            "console recording write/flush failed; truncating to last complete instruction"
        );
        self.buf.clear();
        self.clear_pending_syncs();
        self.sink.truncate_to(self.flushed_bytes);
        self.suppressed_streams.clear();
        if self.io_error.is_none() {
            self.io_error = Some(e.to_string());
        }
    }

    fn flush_buf(&mut self) -> bool {
        if self.buf.is_empty() {
            return true;
        }
        let len = self.buf.len() as u64;
        if let Err(e) = self
            .sink
            .write_all(&self.buf)
            .and_then(|()| self.sink.flush())
        {
            self.handle_write_failure(&e);
            return false;
        }
        self.buf.clear();
        self.flushed_bytes += len;
        self.commit_pending_syncs();
        true
    }

    /// Tee one complete server-to-client instruction into the recording.
    pub fn record(&mut self, instr: &Instruction) {
        if self.capped || self.io_error.is_some() {
            return;
        }
        if let Some(stream_idx) = suppressed_stream_index(instr) {
            self.suppressed_streams.insert(stream_idx.to_owned());
            return;
        }
        let paused = self.control.is_paused();
        if matches!(instr.opcode.as_str(), "blob" | "ack" | "end")
            && let Some(stream_idx) = instr.args.first()
        {
            if self.suppressed_streams.contains(stream_idx) {
                if instr.opcode == "end" {
                    self.suppressed_streams.remove(stream_idx);
                }
                return;
            }
            if paused {
                // A visual stream opened before `pause()` had data arrive during pause:
                // suppress its remaining chunks so post-resume tail blobs cannot corrupt the
                // stream or leak partial secret frames.
                if instr.opcode == "blob" {
                    self.suppressed_streams.insert(stream_idx.clone());
                }
                return;
            }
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
        if paused || !should_record_instruction(&instr.opcode) {
            return;
        }
        self.scratch.clear();
        instr.encode_into(&mut self.scratch, LengthUnit::CodePoints);
        let len = self.scratch.len() as u64;
        if self.queued_bytes().saturating_add(len) > self.max_bytes {
            self.capped = true;
            self.suppressed_streams.clear();
            tracing::warn!(
                path = %self.path.display(),
                bytes_written = self.queued_bytes(),
                max_bytes = self.max_bytes,
                "console recording reached max size; stopping capture"
            );
            let _ = self.flush_buf();
            return;
        }
        // Flush any buffered complete instructions before appending if this instruction would
        // exceed the buffer capacity, so every underlying write ends on an instruction boundary.
        if !self.buf.is_empty()
            && self.buf.len() + self.scratch.len() > WRITE_BUF_BYTES
            && !self.flush_buf()
        {
            return;
        }
        let sync_ts = (instr.opcode == "sync")
            .then(|| instr.args.first().and_then(|s| s.parse::<u64>().ok()));
        if self.scratch.len() > WRITE_BUF_BYTES {
            // Single instruction larger than the buffer: write directly and flush atomically.
            if let Err(e) = self
                .sink
                .write_all(self.scratch.as_bytes())
                .and_then(|()| self.sink.flush())
            {
                self.handle_write_failure(&e);
                return;
            }
            self.flushed_bytes += len;
            if let Some(ts_opt) = sync_ts {
                self.frames += 1;
                if let Some(ts) = ts_opt {
                    if self.first_sync_ms.is_none() {
                        self.first_sync_ms = Some(ts);
                    }
                    self.last_sync_ms = Some(ts);
                }
            }
        } else {
            self.buf.extend_from_slice(self.scratch.as_bytes());
            if let Some(ts_opt) = sync_ts {
                self.pending_frames += 1;
                if let Some(ts) = ts_opt {
                    if self.pending_first_sync_ms.is_none() {
                        self.pending_first_sync_ms = Some(ts);
                    }
                    self.pending_last_sync_ms = Some(ts);
                }
            }
        }
    }

    /// Flush buffered bytes and return the recording summary.
    pub fn finish(mut self) -> RecordingOutcome {
        self.finished = true;
        if self.io_error.is_none() {
            let _ = self.flush_buf();
        }
        let duration_ms = match (self.first_sync_ms, self.last_sync_ms) {
            (Some(first), Some(last)) => Some(last.saturating_sub(first)),
            _ => None,
        };
        RecordingOutcome {
            bytes_written: self.flushed_bytes,
            frames: self.frames,
            duration_ms,
            capped: self.capped,
            io_error: self.io_error.take(),
        }
    }
}

impl Drop for GuacRecorder {
    fn drop(&mut self) {
        if !self.finished && self.io_error.is_none() {
            let _ = self.flush_buf();
        }
    }
}

#[cfg(unix)]
fn open_private_file(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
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
pub(crate) mod tests {
    use super::*;
    use crate::protocol::parse_all;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default)]
    pub(crate) struct MockSinkState {
        pub(crate) data: Vec<u8>,
        pub(crate) writes: Vec<Vec<u8>>,
        pub(crate) fail_after_bytes: Option<usize>,
        pub(crate) fail_flush: bool,
    }

    pub(crate) struct MockSink {
        pub(crate) state: Arc<Mutex<MockSinkState>>,
    }

    impl MockSink {
        pub(crate) fn new(state: Arc<Mutex<MockSinkState>>) -> Self {
            Self { state }
        }

        pub(crate) fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            let mut st = self.state.lock().unwrap();
            if let Some(limit) = st.fail_after_bytes
                && st.data.len() + bytes.len() > limit
            {
                let partial = limit.saturating_sub(st.data.len());
                st.data.extend_from_slice(&bytes[..partial]);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated ENOSPC",
                ));
            }
            st.writes.push(bytes.to_vec());
            st.data.extend_from_slice(bytes);
            Ok(())
        }

        pub(crate) fn flush(&mut self) -> std::io::Result<()> {
            let st = self.state.lock().unwrap();
            if st.fail_flush {
                return Err(std::io::Error::other("simulated flush error"));
            }
            Ok(())
        }

        pub(crate) fn truncate_to(&mut self, len: u64) {
            let mut st = self.state.lock().unwrap();
            st.data.truncate(usize::try_from(len).unwrap_or(usize::MAX));
        }
    }

    pub(crate) fn recorder_with_mock_sink(
        state: Arc<Mutex<MockSinkState>>,
        max_bytes: u64,
        control: RecordingControl,
    ) -> GuacRecorder {
        GuacRecorder::from_sink(
            RecorderSink::Mock(MockSink::new(state)),
            PathBuf::from("mock.guac"),
            max_bytes,
            control,
        )
    }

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
    fn suppresses_body_stream_by_second_arg_and_filesystem_and_required() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.guac");
        let mut rec = GuacRecorder::create(&path, 1024 * 1024).unwrap();

        rec.record(&Instruction::new("size", ["0", "800", "600"]));
        // `filesystem`, `required`, and `log` must be dropped.
        rec.record(&Instruction::new("filesystem", ["1", "Shared Drive"]));
        rec.record(&Instruction::new("required", ["username", "password"]));
        rec.record(&Instruction::new("log", ["sensitive debug log"]));
        // `body` carries the stream index in args[1] (args[0] is the object index).
        rec.record(&Instruction::new(
            "body",
            ["1", "9", "application/octet-stream", "/etc/shadow"],
        ));
        rec.record(&Instruction::new("blob", ["9", "c2VjcmV0LWJvZHk="]));
        rec.record(&Instruction::new("ack", ["9", "OK", "0"]));
        // Visual stream on index 1 (same as object index above) must NOT be suppressed.
        rec.record(&Instruction::new(
            "img",
            ["1", "14", "0", "image/png", "0", "0"],
        ));
        rec.record(&Instruction::new("blob", ["1", "dmlzdWFs"]));
        rec.record(&Instruction::new("end", ["9"]));
        rec.record(&Instruction::new("end", ["1"]));
        rec.record(&Instruction::new("sync", ["1000"]));

        let out = rec.finish();
        assert_eq!(out.frames, 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("c2VjcmV0LWJvZHk="), "body blob leaked");
        assert!(!text.contains("Shared Drive"), "filesystem leaked");
        assert!(!text.contains("password"), "required leaked");
        assert!(!text.contains("sensitive debug"), "log leaked");
        let parsed = parse_all(&text, LengthUnit::CodePoints).unwrap();
        let ops: Vec<&str> = parsed.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["size", "img", "blob", "end", "sync"]);
    }

    #[test]
    fn mid_stream_pause_suppresses_post_resume_tail_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mid_pause.guac");
        let control = RecordingControl::new();
        let mut rec =
            GuacRecorder::create_with_control(&path, 1024 * 1024, control.clone()).unwrap();

        // Stream 4 opens BEFORE pause.
        rec.record(&Instruction::new(
            "img",
            ["4", "14", "0", "image/png", "0", "0"],
        ));
        rec.record(&Instruction::new("blob", ["4", "cGFydDE="]));

        // Pause mid-stream: chunk 2 arrives during pause and is dropped.
        control.pause();
        rec.record(&Instruction::new("blob", ["4", "c2VjcmV0LWNodW5r"]));
        control.resume();

        // Post-resume tail chunk and end for stream 4 must also be dropped so we don't emit
        // corrupt partial media frames.
        rec.record(&Instruction::new("blob", ["4", "dGFpbC1jaHVuaw=="]));
        rec.record(&Instruction::new("end", ["4"]));

        // Once stream 4 ends, a fresh img on stream 4 records normally again.
        rec.record(&Instruction::new(
            "img",
            ["4", "14", "0", "image/png", "10", "10"],
        ));
        rec.record(&Instruction::new("blob", ["4", "ZnJlc2g="]));
        rec.record(&Instruction::new("end", ["4"]));

        let _ = rec.finish();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("c2VjcmV0LWNodW5r"));
        assert!(!text.contains("dGFpbC1jaHVuaw=="));
        assert!(text.contains("ZnJlc2g="));
        let parsed = parse_all(&text, LengthUnit::CodePoints).unwrap();
        let summary: Vec<(&str, Option<&str>)> = parsed
            .iter()
            .map(|i| (i.opcode.as_str(), i.args.get(1).map(String::as_str)))
            .collect();
        assert_eq!(
            summary,
            [
                ("img", Some("14")),
                ("blob", Some("cGFydDE=")),
                ("img", Some("14")),
                ("blob", Some("ZnJlc2g=")),
                ("end", None),
            ]
        );
    }

    #[test]
    fn flushes_only_on_instruction_boundaries_and_truncates_on_enospc() {
        let state = Arc::new(Mutex::new(MockSinkState::default()));
        let mut rec =
            recorder_with_mock_sink(Arc::clone(&state), 1024 * 1024, RecordingControl::new());
        // Fill past 64 KiB so an instruction straddles the 64 KiB buffer boundary.
        let chunk = "A".repeat(4000);
        for _ in 0..17 {
            rec.record(&Instruction::new("blob", ["1", chunk.as_str()]));
        }
        rec.record(&Instruction::new("sync", ["1000"]));
        let out = rec.finish();
        assert_eq!(out.io_error, None);
        assert_eq!(out.frames, 1);

        let st = state.lock().unwrap();
        assert!(st.writes.len() >= 2, "expected multiple boundary flushes");
        for (idx, w) in st.writes.iter().enumerate() {
            let s = std::str::from_utf8(w).unwrap();
            assert!(
                parse_all(s, LengthUnit::CodePoints).is_ok(),
                "write #{idx} split an instruction"
            );
        }
        assert_eq!(st.data.len() as u64, out.bytes_written);
        drop(st);

        // Now simulate ENOSPC on finish(): bytes_written must be 0 and data truncated cleanly.
        let fail_state = Arc::new(Mutex::new(MockSinkState {
            fail_after_bytes: Some(5),
            ..MockSinkState::default()
        }));
        let mut rec2 = recorder_with_mock_sink(
            Arc::clone(&fail_state),
            1024 * 1024,
            RecordingControl::new(),
        );
        rec2.record(&Instruction::new("size", ["0", "800", "600"]));
        rec2.record(&Instruction::new("sync", ["1000"]));
        let out2 = rec2.finish();
        assert!(out2.io_error.is_some());
        assert_eq!(out2.bytes_written, 0);
        assert_eq!(out2.frames, 0);
        let st2 = fail_state.lock().unwrap();
        assert!(st2.data.is_empty(), "truncated partial bytes must be zero");
    }

    #[test]
    fn recording_control_manual_pause_controls_recorder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.guac");
        let control = RecordingControl::new();
        let mut rec =
            GuacRecorder::create_with_control(&path, 1024 * 1024, control.clone()).unwrap();

        rec.record(&Instruction::new("size", ["0", "640", "480"]));
        control.pause();
        rec.record(&Instruction::new("rect", ["0", "1", "2", "3", "4"]));
        control.resume();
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
