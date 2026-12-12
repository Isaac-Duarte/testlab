//! QEMU guest agent (QGA) protocol helpers: command execution and chunked file copy.
//!
//! Files move as base64 in `guest-file-read` / `guest-file-write` calls. Everything here is
//! synchronous and talks to an [`AgentTransport`] so it can be unit-tested with a fake
//! agent; [`crate::LibvirtProvider`] runs it on a blocking thread over libvirt's QGA channel.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{ExecOutput, LabError, LabResult};
use serde_json::{Value, json};

/// Bytes requested per `guest-file-read` call.
pub const READ_CHUNK: usize = 1 << 20;
/// Bytes sent per `guest-file-write` call (keeps each QGA JSON message small).
pub const WRITE_CHUNK: usize = 64 << 10;

pub use lab_core::agent::AGENT_HINT;

/// Sends one QGA command and returns its `return` member.
pub trait AgentTransport {
    fn call(&self, execute: &str, arguments: Option<Value>) -> LabResult<Value>;
}

/// Build the JSON text libvirt's `virDomainQemuAgentCommand` expects.
pub fn command_json(execute: &str, arguments: Option<Value>) -> String {
    let mut msg = json!({ "execute": execute });
    if let Some(a) = arguments {
        msg["arguments"] = a;
    }
    msg.to_string()
}

/// Extract `return` from an agent reply (or turn an `error` reply into a [`LabError`]).
pub fn parse_reply(execute: &str, reply: &str) -> LabResult<Value> {
    let v: Value = serde_json::from_str(reply).map_err(|e| {
        LabError::backend(
            format!("guest agent sent an unreadable reply to {execute}: {e}"),
            Some(AGENT_HINT),
        )
    })?;
    if let Some(err) = v.get("error") {
        let desc = err
            .get("desc")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(LabError::backend(
            format!("guest agent refused {execute}: {desc}"),
            None,
        ));
    }
    Ok(v.get("return").cloned().unwrap_or(Value::Null))
}

fn b64_field(v: &Value, key: &str) -> LabResult<Vec<u8>> {
    match v.get(key).and_then(Value::as_str) {
        None => Ok(Vec::new()),
        Some(s) => B64.decode(s).map_err(|e| {
            LabError::backend(
                format!("guest agent sent invalid base64 in {key}: {e}"),
                None,
            )
        }),
    }
}

/// Lightweight QGA `guest-ping` check: `true` if the guest agent responded cleanly.
pub fn ping(t: &impl AgentTransport) -> bool {
    t.call("guest-ping", None).is_ok()
}

/// Freeze mounted guest filesystems via QGA `guest-fsfreeze-freeze` so dirty page cache is
/// flushed to disk. Returns the number of frozen filesystems.
pub fn fsfreeze_freeze(t: &impl AgentTransport) -> LabResult<u64> {
    let r = t.call("guest-fsfreeze-freeze", None)?;
    r.as_u64().ok_or_else(|| {
        LabError::backend(
            "guest agent returned an unexpected reply to guest-fsfreeze-freeze",
            None,
        )
    })
}

/// Thaw guest filesystems previously frozen with [`fsfreeze_freeze`].
/// Returns the number of thawed filesystems.
pub fn fsfreeze_thaw(t: &impl AgentTransport) -> LabResult<u64> {
    let r = t.call("guest-fsfreeze-thaw", None)?;
    r.as_u64().ok_or_else(|| {
        LabError::backend(
            "guest agent returned an unexpected reply to guest-fsfreeze-thaw",
            None,
        )
    })
}

/// Fallback clock sync for Linux guests when QGA `guest-set-time` fails (e.g. minimal
/// cloud images missing `/sbin/hwclock` or blocking the RPC).
pub fn sync_linux_clock_via_exec(
    t: &impl AgentTransport,
    seconds: i64,
    nseconds: u32,
) -> LabResult<()> {
    let ts = format!("@{seconds}.{nseconds:09}");
    let args = vec!["-u".to_owned(), "-s".to_owned(), ts];
    let out = exec(
        t,
        "date",
        &args,
        Duration::from_secs(10),
        Duration::from_millis(50),
    )?;
    if out.exit_code != 0 {
        let detail = out.stderr.trim();
        let msg = if detail.is_empty() {
            format!("guest `date -u -s` exited with code {}", out.exit_code)
        } else {
            format!(
                "guest `date -u -s` exited with code {}: {detail}",
                out.exit_code
            )
        };
        return Err(LabError::backend(msg, None));
    }
    Ok(())
}

/// Run `program args...` in the guest, wait for it (polling `guest-exec-status`) and
/// collect stdout/stderr.
pub fn exec(
    t: &impl AgentTransport,
    program: &str,
    args: &[String],
    timeout: Duration,
    poll: Duration,
) -> LabResult<ExecOutput> {
    let started = t.call(
        "guest-exec",
        Some(json!({ "path": program, "arg": args, "capture-output": true })),
    )?;
    let pid = started.get("pid").and_then(Value::as_i64).ok_or_else(|| {
        LabError::backend(
            "guest agent did not return a process id for guest-exec",
            Some(AGENT_HINT),
        )
    })?;
    let deadline = Instant::now() + timeout;
    let mut wait = poll;
    loop {
        let st = t.call("guest-exec-status", Some(json!({ "pid": pid })))?;
        if st.get("exited").and_then(Value::as_bool) == Some(true) {
            let mut stdout = String::from_utf8_lossy(&b64_field(&st, "out-data")?).into_owned();
            let mut stderr = String::from_utf8_lossy(&b64_field(&st, "err-data")?).into_owned();
            if st.get("out-truncated").and_then(Value::as_bool) == Some(true) {
                stdout.push_str("\n[output truncated by the guest agent]");
            }
            if st.get("err-truncated").and_then(Value::as_bool) == Some(true) {
                stderr.push_str("\n[output truncated by the guest agent]");
            }
            let exit_code = match (
                st.get("exitcode").and_then(Value::as_i64),
                st.get("signal").and_then(Value::as_i64),
            ) {
                (Some(c), _) => c as i32,
                (None, Some(sig)) => 128 + sig as i32,
                (None, None) => -1,
            };
            return Ok(ExecOutput {
                exit_code,
                stdout,
                stderr,
            });
        }
        if Instant::now() >= deadline {
            return Err(LabError::backend(
                format!(
                    "'{program}' was still running in the guest after {}s (guest pid {pid})",
                    timeout.as_secs()
                ),
                Some(
                    "The command keeps running inside the VM. Check it from the console, \
                     or run long jobs in the background and poll for a result file.",
                ),
            ));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "runs on a spawn_blocking worker thread polling synchronous libvirt QGA calls"
        )]
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_secs(1));
    }
}

/// Guest path to write to: a trailing `\` or `/` means "into this folder".
pub fn push_target(local: &Path, guest_path: &str) -> String {
    if guest_path.ends_with('\\') || guest_path.ends_with('/') {
        let name = local
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{guest_path}{name}")
    } else {
        guest_path.to_owned()
    }
}

/// Local path to write to: an existing directory means "into this folder".
pub fn pull_target(guest_path: &str, local: &Path) -> PathBuf {
    if local.is_dir() {
        let base = guest_path
            .rsplit(['\\', '/'])
            .find(|s| !s.is_empty())
            .unwrap_or("download");
        local.join(base)
    } else {
        local.to_owned()
    }
}

fn open_handle(t: &impl AgentTransport, path: &str, mode: &str) -> LabResult<i64> {
    let h = t.call(
        "guest-file-open",
        Some(json!({ "path": path, "mode": mode })),
    )?;
    h.as_i64().ok_or_else(|| {
        LabError::backend(
            format!("guest agent returned no file handle for {path}"),
            None,
        )
    })
}

fn close_handle(t: &impl AgentTransport, handle: i64) -> LabResult<()> {
    t.call("guest-file-close", Some(json!({ "handle": handle })))
        .map(|_| ())
}

/// Copy a host file into the guest. Returns bytes written.
pub fn push(t: &impl AgentTransport, local: &Path, guest_path: &str) -> LabResult<u64> {
    let mut f = std::fs::File::open(local).map_err(|e| {
        LabError::invalid(
            format!("can't read {}: {e}", local.display()),
            Some("Check the file exists on the Testlab host and is readable by labd."),
        )
    })?;
    let dst = push_target(local, guest_path);
    let handle = open_handle(t, &dst, "wb")?;
    let result = (|| {
        let mut total = 0u64;
        let mut buf = vec![0u8; WRITE_CHUNK];
        loop {
            let n = read_full(&mut f, &mut buf).map_err(|e| {
                LabError::backend(format!("reading {}: {e}", local.display()), None)
            })?;
            if n == 0 {
                break;
            }
            let r = t.call(
                "guest-file-write",
                Some(json!({ "handle": handle, "buf-b64": B64.encode(&buf[..n]) })),
            )?;
            let written = r.get("count").and_then(Value::as_u64).unwrap_or(n as u64);
            if written != n as u64 {
                return Err(LabError::backend(
                    format!("guest accepted only {written} of {n} bytes writing {dst}"),
                    Some("Is the guest disk full?"),
                ));
            }
            total += n as u64;
        }
        Ok(total)
    })();
    let closed = close_handle(t, handle);
    let total = result?;
    closed?;
    Ok(total)
}

fn read_full(f: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Copy a guest file to the host. Writes to `<target>.part` and renames on success.
pub fn pull(t: &impl AgentTransport, guest_path: &str, local: &Path) -> LabResult<u64> {
    let target = pull_target(guest_path, local);
    let part = {
        let mut s = target.clone().into_os_string();
        s.push(".part");
        PathBuf::from(s)
    };
    let handle = open_handle(t, guest_path, "rb")?;
    let result = (|| {
        let mut f = std::fs::File::create(&part).map_err(|e| {
            LabError::invalid(
                format!("can't write {}: {e}", part.display()),
                Some("Check the destination folder exists and labd may write to it."),
            )
        })?;
        let mut total = 0u64;
        loop {
            let r = t.call(
                "guest-file-read",
                Some(json!({ "handle": handle, "count": READ_CHUNK })),
            )?;
            let data = b64_field(&r, "buf-b64")?;
            f.write_all(&data)
                .map_err(|e| LabError::backend(format!("writing {}: {e}", part.display()), None))?;
            total += data.len() as u64;
            if r.get("eof").and_then(Value::as_bool) == Some(true) || data.is_empty() {
                break;
            }
        }
        f.sync_all()
            .map_err(|e| LabError::backend(format!("writing {}: {e}", part.display()), None))?;
        Ok(total)
    })();
    let closed = close_handle(t, handle);
    match result.and_then(|n| closed.map(|()| n)) {
        Ok(n) => {
            std::fs::rename(&part, &target).map_err(|e| {
                LabError::backend(format!("renaming to {}: {e}", target.display()), None)
            })?;
            Ok(n)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// In-memory QGA: a guest filesystem plus scripted guest-exec results.
    #[derive(Default)]
    struct FakeAgent {
        files: RefCell<HashMap<String, Vec<u8>>>,
        open: RefCell<HashMap<i64, (String, usize, bool)>>,
        log: RefCell<Vec<String>>,
        exec_calls: RefCell<Vec<(String, Vec<String>)>>,
        exec_exit_code: RefCell<Option<i64>>,
        polls_until_exit: RefCell<u32>,
    }

    impl AgentTransport for FakeAgent {
        fn call(&self, execute: &str, a: Option<Value>) -> LabResult<Value> {
            self.log.borrow_mut().push(execute.to_owned());
            let a = a.unwrap_or(Value::Null);
            match execute {
                "guest-file-open" => {
                    let path = a["path"].as_str().unwrap().to_owned();
                    let write = a["mode"] == "wb";
                    if write {
                        self.files.borrow_mut().insert(path.clone(), vec![]);
                    } else if !self.files.borrow().contains_key(&path) {
                        return Err(LabError::backend("No such file", None));
                    }
                    let h = 1000 + self.open.borrow().len() as i64;
                    self.open.borrow_mut().insert(h, (path, 0, write));
                    Ok(json!(h))
                }
                "guest-file-write" => {
                    let h = a["handle"].as_i64().unwrap();
                    let data = B64.decode(a["buf-b64"].as_str().unwrap()).unwrap();
                    assert!(data.len() <= WRITE_CHUNK);
                    let path = self.open.borrow()[&h].0.clone();
                    self.files
                        .borrow_mut()
                        .get_mut(&path)
                        .unwrap()
                        .extend_from_slice(&data);
                    Ok(json!({ "count": data.len(), "eof": false }))
                }
                "guest-file-read" => {
                    let h = a["handle"].as_i64().unwrap();
                    let count = a["count"].as_u64().unwrap() as usize;
                    let mut open = self.open.borrow_mut();
                    let (path, pos, _) = open.get_mut(&h).unwrap();
                    let files = self.files.borrow();
                    let content = &files[path.as_str()];
                    let end = (*pos + count).min(content.len());
                    let chunk = &content[*pos..end];
                    *pos = end;
                    Ok(
                        json!({ "count": chunk.len(), "buf-b64": B64.encode(chunk), "eof": end == content.len() }),
                    )
                }
                "guest-file-close" => {
                    let h = a["handle"].as_i64().unwrap();
                    self.open.borrow_mut().remove(&h);
                    Ok(json!({}))
                }
                "guest-exec" => {
                    assert_eq!(a["capture-output"], true);
                    let path = a["path"].as_str().unwrap_or_default().to_owned();
                    let args = a["arg"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    self.exec_calls.borrow_mut().push((path, args));
                    Ok(json!({ "pid": 42 }))
                }
                "guest-exec-status" => {
                    let mut left = self.polls_until_exit.borrow_mut();
                    if *left > 0 {
                        *left -= 1;
                        return Ok(json!({ "exited": false }));
                    }
                    let code = self.exec_exit_code.borrow().unwrap_or(3);
                    Ok(json!({
                        "exited": true, "exitcode": code,
                        "out-data": B64.encode("hello\n"), "err-data": B64.encode("oops")
                    }))
                }
                "guest-fsfreeze-freeze" | "guest-fsfreeze-thaw" => Ok(json!(2)),
                other => panic!("unexpected {other}"),
            }
        }
    }

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("lab-libvirt-agent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn command_json_shape() {
        assert_eq!(
            command_json("guest-ping", None),
            r#"{"execute":"guest-ping"}"#
        );
        let v: Value =
            serde_json::from_str(&command_json("guest-exec-status", Some(json!({"pid": 7}))))
                .unwrap();
        assert_eq!(v["arguments"]["pid"], 7);
    }

    #[test]
    fn reply_parsing() {
        assert_eq!(
            parse_reply("x", r#"{"return":{"pid":5}}"#).unwrap()["pid"],
            5
        );
        let e = parse_reply(
            "guest-file-open",
            r#"{"error":{"class":"GenericError","desc":"denied"}}"#,
        )
        .unwrap_err();
        assert!(e.to_string().contains("denied"));
        assert!(parse_reply("x", "not json").is_err());
    }

    #[test]
    fn exec_polls_and_decodes() {
        let a = FakeAgent::default();
        *a.polls_until_exit.borrow_mut() = 2;
        let out = exec(
            &a,
            "cmd.exe",
            &["/c".into(), "echo hello".into()],
            Duration::from_secs(5),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(out.exit_code, 3);
        assert_eq!(out.stdout, "hello\n");
        assert_eq!(out.stderr, "oops");
        assert_eq!(
            a.log
                .borrow()
                .iter()
                .filter(|c| *c == "guest-exec-status")
                .count(),
            3
        );
    }

    #[test]
    fn exec_times_out() {
        let a = FakeAgent::default();
        *a.polls_until_exit.borrow_mut() = u32::MAX;
        let e = exec(
            &a,
            "sleep",
            &[],
            Duration::from_millis(20),
            Duration::from_millis(5),
        )
        .unwrap_err();
        assert!(e.to_string().contains("still running"));
        assert!(e.hint().is_some());
    }

    #[test]
    fn push_and_pull_roundtrip_in_chunks() {
        let dir = tmpdir();
        let src = dir.join("agent.msi");
        // > 2 write chunks and > 1 read chunk, not a multiple of either.
        let data: Vec<u8> = (0..(READ_CHUNK + WRITE_CHUNK * 3 + 17))
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        std::fs::write(&src, &data).unwrap();
        let a = FakeAgent::default();

        let n = push(&a, &src, "C:\\Temp\\").unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(a.files.borrow()["C:\\Temp\\agent.msi"], data);
        assert!(a.open.borrow().is_empty(), "handle must be closed");

        let n = pull(&a, "C:\\Temp\\agent.msi", &dir.join("back.bin")).unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(std::fs::read(dir.join("back.bin")).unwrap(), data);
        // Pull into a directory keeps the guest file name.
        pull(&a, "C:\\Temp\\agent.msi", &dir).unwrap();
        assert!(dir.join("agent.msi").exists());
        assert!(a.open.borrow().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pull_missing_file_leaves_nothing() {
        let dir = tmpdir();
        let a = FakeAgent::default();
        assert!(pull(&a, "/nope", &dir.join("x")).is_err());
        assert!(!dir.join("x").exists() && !dir.join("x.part").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn targets() {
        assert_eq!(
            push_target(Path::new("/tmp/a.msi"), "C:\\Temp\\"),
            "C:\\Temp\\a.msi"
        );
        assert_eq!(
            push_target(Path::new("/tmp/a.msi"), "/root/"),
            "/root/a.msi"
        );
        assert_eq!(push_target(Path::new("/tmp/a.msi"), "/root/b"), "/root/b");
        let d = std::env::temp_dir();
        assert_eq!(pull_target("C:\\logs\\agent.log", &d), d.join("agent.log"));
        assert_eq!(pull_target("/var/log/x.log", &d), d.join("x.log"));
    }

    #[test]
    fn fsfreeze_roundtrip() {
        let a = FakeAgent::default();
        assert_eq!(fsfreeze_freeze(&a).unwrap(), 2);
        assert_eq!(fsfreeze_thaw(&a).unwrap(), 2);
        assert_eq!(
            *a.log.borrow(),
            vec!["guest-fsfreeze-freeze", "guest-fsfreeze-thaw"]
        );
    }

    #[test]
    fn sync_linux_clock_via_exec_runs_date_utc() {
        let a = FakeAgent::default();
        *a.exec_exit_code.borrow_mut() = Some(0);
        sync_linux_clock_via_exec(&a, 1_700_000_000, 42_000_005).unwrap();
        let calls = a.exec_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "date");
        assert_eq!(calls[0].1, vec!["-u", "-s", "@1700000000.042000005"]);
    }

    #[test]
    fn sync_linux_clock_via_exec_surfaces_nonzero_exit() {
        let a = FakeAgent::default();
        *a.exec_exit_code.borrow_mut() = Some(1);
        let err = sync_linux_clock_via_exec(&a, 1_700_000_000, 0).unwrap_err();
        assert!(err.to_string().contains("exited with code 1"), "{err}");
        assert!(err.to_string().contains("oops"), "{err}");
    }
}
