//! `labd migrate-storage` (also `sudo labctl migrate-storage`): move one storage location
//! (`data_dir`, `library_dir` or `archive_dir`) to another folder or disk. See docs/storage.md.
//!
//! **Why offline, as root, and not a labd job.** Moving `data_dir` moves labd's own database
//! and every disk of every machine, and the systemd sandbox only lets labd write where
//! `install.sh` allowed when labd started. So labd must be stopped, the copy may need root
//! (new disk, files owned by labd and by qemu), and afterwards `install.sh` must run again to
//! allow the new folder. A job inside the running labd could do none of that safely.
//!
//! What it does, in order (anything failing before step 7 undoes what was done):
//! 1. Checks: labd isn't running (nothing listens on its address); for `data_dir` every
//!    Testlab machine is shut off (`library_dir`: those using a moved ISO); no machine that
//!    isn't this Testlab's uses a file that would move; the new folder is empty (or
//!    missing), on a mounted drive if `--mount` is given, and has room for everything
//!    (allocated size, so sparse disks count as what they really take) plus a margin; for
//!    `data_dir`, qemu can reach it (every parent folder lets others in: `o+x`).
//! 2. Copies the tree like `rsync -aS` (holes, owner, mode, times kept), then compares
//!    every file's size and SHA-256 with the original.
//! 3. `qemu-img rebase -u`: overlays in the copy that point at a base image under the old
//!    folder point at its copy instead (same content, so no data is touched).
//! 4. Rewrites stored paths in the database (images, seed discs, archives) and in archive
//!    manifests. A database outside the moved folder is backed up first.
//! 5. Defines each affected libvirt domain again with its paths moved: only this Testlab's
//!    own domains; everything else in their XML (the `<testlab:machine>` metadata with the
//!    instance id included) stays byte for byte, and snapshot metadata is redefined too.
//! 6. Points labd.toml at the new folder (a backup of it is kept).
//! 7. Prints what's left: re-run `sudo deploy/install.sh --skip-build` (systemd's
//!    `ReadWritePaths`), start labd, run `labctl doctor`, and the command that removes the
//!    old copy, which is kept until you've checked everything.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use lab_core::StorageKind;

use super::copy::{self, Entry};
use super::{MARGIN_BYTES, label};
use crate::config::Config;
use crate::images::download::human_bytes;

/// Saved VM domain XML definition (pure controller data model, decoupled from `lab-libvirt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedDefinition {
    pub name: String,
    pub xml: String,
    pub snapshots: Vec<(String, bool)>,
}

impl SavedDefinition {
    /// Return a copy of this definition with every matching path prefix rewritten.
    #[must_use]
    pub fn rewritten(&self, map: &[(PathBuf, PathBuf)]) -> Self {
        Self {
            name: self.name.clone(),
            xml: rewrite_xml_paths(&self.xml, map),
            snapshots: self
                .snapshots
                .iter()
                .map(|(xml, current)| (rewrite_xml_paths(xml, map), *current))
                .collect(),
        }
    }
}

/// Replace path prefixes in XML strings (`map` is `(old folder, new folder)`).
pub fn rewrite_xml_paths(xml: &str, map: &[(PathBuf, PathBuf)]) -> String {
    let mut pairs: Vec<(String, String)> = map
        .iter()
        .map(|(o, n)| {
            (
                lab_core::xml::esc(o.to_string_lossy().trim_end_matches('/')),
                lab_core::xml::esc(n.to_string_lossy().trim_end_matches('/')),
            )
        })
        .filter(|(o, _)| !o.is_empty())
        .collect();
    pairs.sort_by_key(|(o, _)| std::cmp::Reverse(o.len()));
    let bytes = xml.as_bytes();
    let mut out = String::with_capacity(xml.len());
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        let starts_value = i > 0 && matches!(bytes[i - 1], b'"' | b'\'' | b'>');
        if starts_value && bytes[i] == b'/' {
            let hit = pairs.iter().find(|(o, _)| {
                xml[i..].starts_with(o.as_str())
                    && matches!(bytes.get(i + o.len()), Some(b'/' | b'"' | b'\'' | b'<'))
            });
            if let Some((o, n)) = hit {
                out.push_str(&xml[last..i]);
                out.push_str(n);
                i += o.len();
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&xml[last..]);
    out
}

/// Read the backing-file path and format of a qcow2 image via `qemu-img info --output=json`.
fn backing_of(path: &Path) -> anyhow::Result<Option<(String, String)>> {
    let out = std::process::Command::new("qemu-img")
        .args(["info", "--output=json", "-U", "--"])
        .arg(path)
        .output()
        .with_context(|| format!("failed to run qemu-img info on {}", path.display()))?;
    if !out.status.success() {
        bail!(
            "qemu-img info failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout)
        .with_context(|| format!("invalid qemu-img JSON for {}", path.display()))?;
    let Some(backing) = val.get("backing-filename").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let fmt = val
        .get("backing-filename-format")
        .and_then(|v| v.as_str())
        .unwrap_or("qcow2");
    Ok(Some((backing.to_owned(), fmt.to_owned())))
}

/// Re-point a qcow2 overlay's backing header without modifying data (`qemu-img rebase -u`).
fn rebase_unsafe(path: &Path, backing: &Path, format: &str) -> anyhow::Result<()> {
    let out = std::process::Command::new("qemu-img")
        .args(["rebase", "-u", "-F", format, "-b"])
        .arg(backing)
        .arg("--")
        .arg(path)
        .output()
        .with_context(|| format!("failed to run qemu-img rebase on {}", path.display()))?;
    if !out.status.success() {
        bail!(
            "qemu-img rebase failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// What to move.
#[derive(Debug, Clone)]
pub struct Request {
    pub config_path: PathBuf,
    pub kind: StorageKind,
    pub to: PathBuf,
    /// The removable drive's mountpoint the new folder is on (library/archive only).
    pub mount: Option<PathBuf>,
    pub dry_run: bool,
}

/// A libvirt domain as far as moving files goes.
#[derive(Debug, Clone)]
pub struct DomainInfo {
    pub name: String,
    pub running: bool,
    /// This Testlab's own (its instance id, or a legacy Testlab domain its database has).
    pub ours: bool,
    pub files: Vec<PathBuf>,
}

/// The host's VMs (libvirt, or a fake in tests).
pub trait Domains {
    fn list(&self) -> anyhow::Result<Vec<DomainInfo>>;
    fn read(&self, name: &str) -> anyhow::Result<SavedDefinition>;
    fn apply(&self, def: &SavedDefinition) -> anyhow::Result<()>;
}

/// No local hypervisor domains (pure-controller `labd` storage migration).
pub struct NoDomains;

impl Domains for NoDomains {
    fn list(&self) -> anyhow::Result<Vec<DomainInfo>> {
        Ok(vec![])
    }
    fn read(&self, name: &str) -> anyhow::Result<SavedDefinition> {
        bail!("no hypervisor to read {name} from")
    }
    fn apply(&self, def: &SavedDefinition) -> anyhow::Result<()> {
        bail!("no hypervisor to define {} on", def.name)
    }
}

/// What a migration will do (printed by `--dry-run`).
#[derive(Debug)]
pub struct Plan {
    pub kind: StorageKind,
    pub from: PathBuf,
    pub to: PathBuf,
    pub entries: Vec<Entry>,
    pub bytes: u64,
    pub files: usize,
    /// Domains to define again with moved paths.
    pub domains: Vec<String>,
    /// labd.toml changes: key → new value (None = remove the line).
    pub config: Vec<(String, Option<String>)>,
    /// Where archive manifests are after the move.
    pub archive_root: PathBuf,
    pub warnings: Vec<String>,
}

impl Plan {
    pub fn map(&self) -> Vec<(PathBuf, PathBuf)> {
        vec![(self.from.clone(), self.to.clone())]
    }
}

/// `p` moved from `from` to `to`, if it's inside `from`.
pub fn moved(p: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = p.strip_prefix(from).ok()?;
    Some(if rest.as_os_str().is_empty() {
        to.to_owned()
    } else {
        to.join(rest)
    })
}

fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            o => out.push(o),
        }
    }
    out
}

fn key_of(kind: StorageKind) -> &'static str {
    match kind {
        StorageKind::Data => "data_dir",
        StorageKind::Library => "library_dir",
        StorageKind::Archive => "archive_dir",
    }
}

/// Is something listening on labd's address?
fn labd_listening(cfg: &Config) -> bool {
    let mut addr = cfg.listen;
    if addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(500)).is_ok()
}

/// Folders on the way to `p` that "others" (qemu) can't pass through.
pub fn blocked_ancestors(p: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut cur = Some(p);
    while let Some(d) = cur {
        if let Ok(m) = std::fs::metadata(d)
            && m.permissions().mode() & 0o001 == 0
        {
            out.push(d.to_owned());
        }
        cur = d.parent();
    }
    out.reverse();
    out
}

/// Canonicalize `p`, or if `p` does not exist yet, canonicalize its nearest existing ancestor
/// and re-append the non-existent trailing path components. Prevents symlink bypasses when
/// checking whether a non-existent destination lies inside the source tree or under `--mount`.
fn canonicalize_with_tail(p: &Path) -> PathBuf {
    let lex = lexical(p);
    if let Ok(c) = std::fs::canonicalize(&lex) {
        return c;
    }
    let mut tail = Vec::new();
    let mut cur = lex.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        cur = parent;
    }
    lex
}

/// Check everything and work out what to do. Changes nothing.
pub fn plan(
    req: &Request,
    cfg: &Config,
    fs: &dyn super::fs::Fs,
    domains: &dyn Domains,
) -> anyhow::Result<Plan> {
    let from = match req.kind {
        StorageKind::Data => cfg.data_dir.clone(),
        StorageKind::Library => cfg.library_dir(),
        StorageKind::Archive => cfg.archive_dir(),
    };
    let to = lexical(&req.to);
    if !to.is_absolute() {
        bail!(
            "the new folder must be an absolute path (got {})",
            req.to.display()
        );
    }
    let from_c = canonicalize_with_tail(&from);
    let to_c = canonicalize_with_tail(&to);
    if from_c == to_c {
        bail!("{} is already {}", label(req.kind), from.display());
    }
    if to_c.starts_with(&from_c) || from_c.starts_with(&to_c) {
        bail!(
            "{} and {} are inside one another; pick a folder outside {}",
            from.display(),
            to.display(),
            from.display()
        );
    }
    if req.mount.is_some() && req.kind == StorageKind::Data {
        bail!(
            "--mount is for library_dir and archive_dir: the data folder must be on a disk that is always there"
        );
    }
    let mut warnings = Vec::new();
    if std::env::vars().any(|(k, _)| k.starts_with("LABD_") && k.ends_with("_DIR")) {
        warnings.push("LABD_*_DIR environment variables are set here; this changes labd.toml only, so check the service's environment too.".into());
    }

    // 1. labd stopped.
    if labd_listening(cfg) {
        bail!(
            "labd is running (something answers on {}). Stop it first: `sudo systemctl stop labd` (wait for jobs to finish), then run this again",
            cfg.listen
        );
    }

    // The new folder: on the drive, empty, room.
    if let Some(m) = &req.mount {
        let m_c = canonicalize_with_tail(m);
        if !to_c.starts_with(&m_c) {
            bail!(
                "{} isn't on the drive mounted at {}",
                to.display(),
                m.display()
            );
        }
        if !super::is_mount_point(fs, m) {
            bail!(
                "no drive is mounted at {}. Plug it in and run `sudo mount {}` first (nothing is ever written into the empty mountpoint)",
                m.display(),
                m.display()
            );
        }
    }
    if to.exists() {
        if !to.is_dir() {
            bail!("{} exists and isn't a folder", to.display());
        }
        if std::fs::read_dir(&to)?.next().is_some() {
            bail!("{} isn't empty; pick an empty or new folder", to.display());
        }
    }
    let entries = if from.is_dir() {
        copy::walk(&from, &|_| true).with_context(|| format!("can't read {}", from.display()))?
    } else {
        vec![]
    };
    let bytes = copy::allocated(&entries);
    let files = entries
        .iter()
        .filter(|e| matches!(e, Entry::File { .. }))
        .count();
    let probe = super::existing_ancestor(fs, &to);
    if let Some((_, free)) = fs.statvfs(&probe) {
        // The same filesystem gains back nothing until the old copy is removed.
        let want = bytes.saturating_add(MARGIN_BYTES);
        if free < want {
            bail!(
                "{} needs about {} free on {}, but only {} is free there",
                label(req.kind),
                human_bytes(want),
                probe.display(),
                human_bytes(free)
            );
        }
    }
    if req.kind == StorageKind::Data {
        let blocked = blocked_ancestors(&probe);
        if !blocked.is_empty() {
            bail!(
                "qemu couldn't reach VM disks in {}: {} don't let others through. Fix: `sudo chmod o+x {}`",
                to.display(),
                blocked
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                blocked
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
    }

    // Domains.
    let mut affected = Vec::new();
    let mut problems = Vec::new();
    for d in domains.list()? {
        let uses: Vec<&PathBuf> = d.files.iter().filter(|f| f.starts_with(&from)).collect();
        if !d.ours {
            if let Some(f) = uses.first() {
                problems.push(format!(
                    "{} isn't this Testlab's machine but uses {}",
                    d.name,
                    f.display()
                ));
            }
            continue;
        }
        let must_stop = req.kind == StorageKind::Data || !uses.is_empty();
        if must_stop && d.running {
            problems.push(format!("{} is running", d.name));
        }
        if !uses.is_empty() {
            affected.push(d.name);
        }
    }
    if !problems.is_empty() {
        bail!(
            "can't move {} yet:\n  - {}\nShut those machines down (Testlab's in the portal while labd runs, or `virsh shutdown NAME`), or detach the files from machines that aren't Testlab's",
            from.display(),
            problems.join("\n  - ")
        );
    }

    // labd.toml.
    let key = key_of(req.kind);
    let mut config = vec![(key.to_owned(), Some(to.to_string_lossy().into_owned()))];
    match req.kind {
        StorageKind::Data => {
            // Explicit paths inside data_dir move with it.
            for (k, v) in [
                ("library_dir", &cfg.library_dir),
                ("archive_dir", &cfg.archive_dir),
            ] {
                if let Some(p) = v
                    && let Some(n) = moved(p, &from, &to)
                {
                    config.push((k.into(), Some(n.to_string_lossy().into_owned())));
                }
            }
        }
        StorageKind::Library | StorageKind::Archive => {
            let mkey = format!("{}_mount", key.trim_end_matches("_dir"));
            config.push((
                mkey,
                req.mount.as_ref().map(|m| m.to_string_lossy().into_owned()),
            ));
        }
    }
    let archive_root = moved(&cfg.archive_dir(), &from, &to).unwrap_or(cfg.archive_dir());
    Ok(Plan {
        kind: req.kind,
        from,
        to,
        entries,
        bytes,
        files,
        domains: affected,
        config,
        archive_root,
        warnings,
    })
}

/// Describe the plan for people.
pub fn describe(p: &Plan) -> String {
    let mut s = format!(
        "Move {} from {} to {}:\n  - copy {} file(s), {} on disk, keeping holes, owners and modes; then check every file's SHA-256\n",
        label(p.kind),
        p.from.display(),
        p.to.display(),
        p.files,
        human_bytes(p.bytes),
    );
    if p.kind == StorageKind::Data {
        s.push_str(
            "  - point overlays in the copy at the copied base images (qemu-img rebase -u)\n",
        );
    }
    s.push_str("  - update stored paths in the PostgreSQL database\n");
    if p.domains.is_empty() {
        s.push_str("  - no virtual machine uses files there\n");
    } else {
        let _ = std::fmt::Write::write_fmt(
            &mut s,
            format_args!(
                "  - define {} machine(s) again with the new paths: {}\n",
                p.domains.len(),
                p.domains.join(", ")
            ),
        );
    }
    for (k, v) in &p.config {
        match v {
            Some(v) => {
                let _ = std::fmt::Write::write_fmt(
                    &mut s,
                    format_args!("  - labd.toml: {k} = \"{v}\"\n"),
                );
            }
            None => {
                let _ =
                    std::fmt::Write::write_fmt(&mut s, format_args!("  - labd.toml: remove {k}\n"));
            }
        }
    }
    let _ = std::fmt::Write::write_fmt(
        &mut s,
        format_args!(
            "  - keep the old copy in {} until you remove it\n",
            p.from.display()
        ),
    );
    for w in &p.warnings {
        let _ = std::fmt::Write::write_fmt(&mut s, format_args!("Note: {w}\n"));
    }
    s
}

fn is_qcow2(p: &Path) -> bool {
    let mut magic = [0u8; 4];
    std::fs::File::open(p)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic))
        .is_ok()
        && magic == *b"QFI\xfb"
}

/// Point qcow2 files in the copy whose base image was under `from` at its copy.
pub fn rebase_copies(p: &Plan) -> anyhow::Result<usize> {
    let mut n = 0;
    for e in &p.entries {
        let Entry::File { rel, .. } = e else { continue };
        let f = p.to.join(rel);
        if !is_qcow2(&f) {
            continue;
        }
        let Some((backing, fmt)) = backing_of(&f)? else {
            continue;
        };
        let b = Path::new(&backing);
        let b = if b.is_relative() {
            continue; // relative backing paths move along with the tree
        } else {
            b
        };
        if let Some(nb) = moved(b, &p.from, &p.to) {
            // Keep the original modification time (rebase writes the header).
            let mtime = std::fs::metadata(&f).and_then(|m| m.modified()).ok();
            rebase_unsafe(&f, &nb, &fmt)?;
            if let (Some(t), Ok(h)) = (mtime, std::fs::File::options().write(true).open(&f)) {
                let _ = h.set_modified(t);
            }
            n += 1;
        }
    }
    Ok(n)
}

/// Rewrite every stored path under `from` in labd's database inside a single transaction so
/// a mid-loop failure leaves every table untouched.
pub async fn rewrite_db(db: &crate::db::Db, from: &Path, to: &Path) -> anyhow::Result<u64> {
    // (select, update) per column holding a path. Literal SQL only.
    const COLUMNS: [(&str, &str); 5] = [
        (
            "SELECT id, path FROM images",
            "UPDATE images SET path = $1 WHERE id = $2",
        ),
        (
            "SELECT machine_id, seed_path FROM machine_guest",
            "UPDATE machine_guest SET seed_path = $1 WHERE machine_id = $2",
        ),
        (
            "SELECT machine_id, path FROM machine_archives",
            "UPDATE machine_archives SET path = $1 WHERE machine_id = $2",
        ),
        (
            "SELECT id, staging_path FROM upload_sessions",
            "UPDATE upload_sessions SET staging_path = $1 WHERE id = $2",
        ),
        (
            "SELECT id, file_path FROM console_recordings",
            "UPDATE console_recordings SET file_path = $1 WHERE id = $2",
        ),
    ];
    let mut tx = db.begin().await?;
    let mut n = 0;
    for (select, update) in COLUMNS {
        let rows: Vec<(uuid::Uuid, Option<String>)> =
            sqlx::query_as(select).fetch_all(&mut *tx).await?;
        for (id, path) in rows {
            let Some(path) = path else { continue };
            if let Some(np) = moved(Path::new(&path), from, to) {
                sqlx::query(update)
                    .bind(np.to_string_lossy().into_owned())
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                n += 1;
            }
        }
    }
    tx.commit().await?;
    Ok(n)
}

/// Rewrite paths under `from` inside a JSON value: plain path strings, and paths inside
/// XML strings (a domain definition).
pub fn rewrite_json(v: &mut serde_json::Value, map: &[(PathBuf, PathBuf)]) -> bool {
    match v {
        serde_json::Value::String(s) => {
            let new = if s.starts_with('/') {
                map.iter()
                    .find_map(|(f, t)| moved(Path::new(s.as_str()), f, t))
                    .map(|p| p.to_string_lossy().into_owned())
            } else if s.contains('<') {
                let x = rewrite_xml_paths(s, map);
                (x != *s).then_some(x)
            } else {
                None
            };
            match new {
                Some(n) => {
                    *s = n;
                    true
                }
                None => false,
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().fold(false, |c, x| rewrite_json(x, map) | c),
        serde_json::Value::Object(o) => o.values_mut().fold(false, |c, x| rewrite_json(x, map) | c),
        _ => false,
    }
}

/// Rewrite paths in the archive's manifests (`<root>/{machines,images}/*/manifest.json`).
pub fn rewrite_manifests(root: &Path, map: &[(PathBuf, PathBuf)]) -> anyhow::Result<usize> {
    let mut n = 0;
    for sub in ["machines", "images"] {
        let Ok(rd) = std::fs::read_dir(root.join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            let f = e.path().join(crate::services::archive::MANIFEST);
            let Ok(text) = std::fs::read_to_string(&f) else {
                continue;
            };
            let mut v: serde_json::Value = serde_json::from_str(&text)
                .with_context(|| format!("{} is damaged", f.display()))?;
            if rewrite_json(&mut v, map) {
                let meta = std::fs::metadata(&f)?;
                let tmp = f.with_extension("json.tmp");
                std::fs::write(&tmp, serde_json::to_string_pretty(&v)?)?;
                std::fs::set_permissions(&tmp, meta.permissions())?;
                let _ = rustix::fs::chown(
                    &tmp,
                    Some(rustix::fs::Uid::from_raw(meta.uid())),
                    Some(rustix::fs::Gid::from_raw(meta.gid())),
                );
                std::fs::rename(&tmp, &f)?;
                n += 1;
            }
        }
    }
    Ok(n)
}

/// Set (or with `None` remove) top-level keys of a TOML file, keeping comments, formatting
/// and every other table/key intact.
pub fn edit_toml(text: &str, changes: &[(String, Option<String>)]) -> String {
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
        return text.to_owned();
    };
    let table = doc.as_table_mut();
    let mut added: Vec<(&str, &str)> = Vec::new();
    for (k, v) in changes {
        if let Some(existing) = table.get_mut(k.as_str()) {
            match v {
                Some(val) => {
                    let decor = existing
                        .as_value()
                        .map(|v| v.decor().clone())
                        .unwrap_or_default();
                    let mut new_val = toml_edit::Value::from(val.as_str());
                    *new_val.decor_mut() = decor;
                    *existing = toml_edit::Item::Value(new_val);
                }
                None => {
                    table.remove(k.as_str());
                }
            }
        } else if let Some(val) = v {
            added.push((k.as_str(), val.as_str()));
        }
    }
    if !added.is_empty() {
        let has_top_level_values = table.iter().any(|(_, item)| !item.is_table_like());
        let prefix = if has_top_level_values {
            "\n# Set by `labd migrate-storage`.\n"
        } else {
            "# Set by `labd migrate-storage`.\n"
        };
        for (idx, (k, val)) in added.into_iter().enumerate() {
            table.insert(k, toml_edit::value(val));
            if idx == 0
                && let Some(mut key) = table.key_mut(k)
            {
                key.leaf_decor_mut().set_prefix(prefix);
            }
        }
    }
    let mut out = doc.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn stamp() -> String {
    crate::db::fmt_ts(crate::db::now())[..19]
        .replace([':', '-'], "")
        .replace('T', "-")
}

/// Copy `src` to `dst` keeping its owner and mode (a backup).
fn backup_file(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::copy(src, dst).with_context(|| format!("can't back up {}", src.display()))?;
    let m = std::fs::metadata(src)?;
    let _ = rustix::fs::chown(
        dst,
        Some(rustix::fs::Uid::from_raw(m.uid())),
        Some(rustix::fs::Gid::from_raw(m.gid())),
    );
    Ok(())
}

/// Remove what the copy created in `to` (it was empty or missing before).
fn remove_copy(to: &Path, existed: bool) {
    if existed {
        if let Ok(rd) = std::fs::read_dir(to) {
            for e in rd.flatten() {
                let p = e.path();
                let _ = if p.is_dir() && !p.is_symlink() {
                    std::fs::remove_dir_all(&p)
                } else {
                    std::fs::remove_file(&p)
                };
            }
        }
    } else {
        let _ = std::fs::remove_dir_all(to);
    }
}

/// Run the whole migration. Prints progress to `out`.
pub async fn run(
    req: &Request,
    cfg: &Config,
    fs: &dyn super::fs::Fs,
    domains: &dyn Domains,
    out: &mut dyn Write,
) -> anyhow::Result<Plan> {
    let p = plan(req, cfg, fs, domains)?;
    writeln!(out, "{}", describe(&p))?;
    if req.dry_run {
        writeln!(out, "Dry run: nothing was changed.")?;
        return Ok(p);
    }
    let to_existed = p.to.exists();
    let entries = if p.from.is_dir() {
        copy::walk(&p.from, &|_| true)?
    } else {
        vec![]
    };
    let p = Plan { entries, ..p };

    // 2. Copy + verify.
    writeln!(out, "Copying {} ...", human_bytes(p.bytes))?;
    let total = copy::allocated(&p.entries).max(1);
    let mut last = 0u64;
    let mut tick = |done: u64, what: &str, out: &mut dyn Write| {
        let pct = done.saturating_mul(100) / total;
        if pct >= last + 10 {
            last = pct - pct % 10;
            let _ = writeln!(out, "  {what} {}%", last.min(100));
        }
    };
    let r = if p.from.is_dir() {
        let mut buf = Vec::new();
        let r = copy::copy_tree(&p.from, &p.to, &p.entries, &mut |d| {
            tick(d, "copied", &mut buf);
        });
        out.write_all(&buf)?;
        r
    } else {
        // Nothing there yet (e.g. no ISO downloaded): just the new folder, owned like the
        // nearest existing parent of the old one (the data folder: labd's).
        let like = p
            .from
            .ancestors()
            .find(|a| a.is_dir())
            .unwrap_or(Path::new("/"))
            .to_owned();
        std::fs::create_dir_all(&p.to)
            .and_then(|()| copy::copy_meta(&std::fs::metadata(&like)?, &p.to))
    };
    if let Err(e) = r {
        remove_copy(&p.to, to_existed);
        bail!("copying failed: {e} (nothing was changed; the partial copy was removed)");
    }
    writeln!(out, "Checking the copy (SHA-256 of every file) ...")?;
    if let Err(e) = copy::verify_tree(&p.from, &p.to, &p.entries, true, &mut |_| {}) {
        remove_copy(&p.to, to_existed);
        bail!(
            "the copy doesn't match: {e} (nothing was changed; the copy was removed). Run `labctl doctor` and check the disks"
        );
    }

    // 3..6, undone on failure.
    let mut applied: Vec<SavedDefinition> = Vec::new();
    let mut db_rewritten = false;
    let result: anyhow::Result<()> = async {
        let n = rebase_copies(&p)?;
        if n > 0 {
            writeln!(out, "Pointed {n} disk(s) at their copied base image.")?;
        }
        let map = p.map();
        let db = crate::db::open(&cfg.database_url).await?;
        let n = rewrite_db(&db, &p.from, &p.to).await?;
        db.close().await;
        if n > 0 {
            db_rewritten = true;
            writeln!(out, "Updated {n} path(s) in the database.")?;
        }
        if p.archive_root.is_dir() {
            let n = rewrite_manifests(&p.archive_root, &map)?;
            if n > 0 {
                writeln!(out, "Updated {n} archive manifest(s).")?;
            }
        }
        for name in &p.domains {
            let old = domains.read(name)?;
            let new = old.rewritten(&map);
            domains
                .apply(&new)
                .with_context(|| format!("couldn't define {name} with the new paths"))?;
            applied.push(old);
            writeln!(out, "Defined {name} with the new paths.")?;
        }
        let cfg_text = std::fs::read_to_string(&req.config_path)
            .with_context(|| format!("can't read {}", req.config_path.display()))?;
        let b = PathBuf::from(format!(
            "{}.pre-migrate-{}",
            req.config_path.display(),
            stamp()
        ));
        backup_file(&req.config_path, &b)?;
        let new_text = edit_toml(&cfg_text, &p.config);
        Config::from_toml(&new_text).context("the edited labd.toml doesn't parse")?;
        let tmp = req.config_path.with_extension("toml.tmp");
        std::fs::write(&tmp, &new_text)?;
        let m = std::fs::metadata(&req.config_path)?;
        std::fs::set_permissions(&tmp, m.permissions())?;
        let _ = rustix::fs::chown(
            &tmp,
            Some(rustix::fs::Uid::from_raw(m.uid())),
            Some(rustix::fs::Gid::from_raw(m.gid())),
        );
        std::fs::rename(&tmp, &req.config_path)?;
        writeln!(
            out,
            "Updated {} (the old one is {}).",
            req.config_path.display(),
            b.display()
        )?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        for old in applied.iter().rev() {
            if let Err(e2) = domains.apply(old) {
                writeln!(out, "!! couldn't put {} back as it was: {e2}", old.name)?;
            }
        }
        if db_rewritten && let Ok(db) = crate::db::open(&cfg.database_url).await {
            let _ = rewrite_db(&db, &p.to, &p.from).await;
            db.close().await;
        }
        // Manifests in a moved archive go with the copy; in place they're rewritten back.
        if !p.archive_root.starts_with(&p.to) && p.archive_root.is_dir() {
            let back = vec![(p.to.clone(), p.from.clone())];
            let _ = rewrite_manifests(&p.archive_root, &back);
        }
        remove_copy(&p.to, to_existed);
        bail!(
            "{e:#}\nEverything was put back as it was; {} is unchanged",
            p.from.display()
        );
    }

    writeln!(
        out,
        "\nDone: {} is now {}.\n\nNext:\n  1. sudo deploy/install.sh --skip-build   (lets labd write to the new folder; starts labd)\n  2. labctl doctor\n  3. Check your machines in the portal. The old copy is still in {}; when all is well, remove it:\n       sudo rm -rf {}",
        label(p.kind),
        p.to.display(),
        p.from.display(),
        p.from.display()
    )?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::fs::RealFs;
    use std::sync::Mutex;

    #[test]
    fn moved_paths() {
        let (f, t) = (Path::new("/a/data"), Path::new("/b/new"));
        assert_eq!(
            moved(Path::new("/a/data/x/y"), f, t),
            Some("/b/new/x/y".into())
        );
        assert_eq!(moved(Path::new("/a/data"), f, t), Some("/b/new".into()));
        assert_eq!(moved(Path::new("/a/data2/x"), f, t), None);
    }

    #[test]
    fn toml_edits_keep_everything_else() {
        let text = "# my config\nlisten = \"127.0.0.1:7610\"\ndata_dir = \"/old\" # here\n\n[auth]\ndata_dir = \"not me\"\n";
        let out = edit_toml(
            text,
            &[
                ("data_dir".into(), Some("/new".into())),
                ("archive_dir".into(), Some("/x/archive".into())),
                ("archive_mount".into(), None),
            ],
        );
        assert_eq!(
            out,
            "# my config\nlisten = \"127.0.0.1:7610\"\ndata_dir = \"/new\" # here\n\n# Set by `labd migrate-storage`.\narchive_dir = \"/x/archive\"\n\n[auth]\ndata_dir = \"not me\"\n"
        );
        let out = edit_toml(
            &out,
            &[
                ("archive_mount".into(), Some("/x".into())),
                ("archive_dir".into(), None),
            ],
        );
        assert!(
            out.contains("archive_mount = \"/x\"") && !out.contains("archive_dir ="),
            "{out}"
        );
        assert!(out.contains("[auth]\ndata_dir = \"not me\""));
    }

    #[test]
    fn toml_edits_handle_multiline_strings_and_escaping() {
        let text = "note = \"\"\"\n[not_a_table]\n\"\"\"\ndata_dir = \"/old\"\n\n[auth]\ndata_dir = \"keep\"\n";
        let out = edit_toml(
            text,
            &[
                ("data_dir".into(), Some("/new/with \"quotes\"\\dir".into())),
                ("library_dir".into(), Some("/lib".into())),
            ],
        );
        let parsed: toml::Value = toml::from_str(&out).expect("valid TOML");
        assert_eq!(parsed["note"].as_str(), Some("[not_a_table]\n"));
        assert_eq!(
            parsed["data_dir"].as_str(),
            Some("/new/with \"quotes\"\\dir")
        );
        assert_eq!(parsed["library_dir"].as_str(), Some("/lib"));
        assert_eq!(parsed["auth"]["data_dir"].as_str(), Some("keep"));

        // Empty config file gets the new key cleanly.
        let empty = edit_toml("", &[("data_dir".into(), Some("/data".into()))]);
        let parsed_empty: toml::Value = toml::from_str(&empty).expect("valid TOML");
        assert_eq!(parsed_empty["data_dir"].as_str(), Some("/data"));
    }

    #[test]
    fn json_rewrite_touches_paths_and_xml_only() {
        let map = vec![(PathBuf::from("/old"), PathBuf::from("/new"))];
        let mut v = serde_json::json!({
            "path": "/old/images/golden/w.qcow2",
            "other": "/old2/x",
            "note": "see /old/x",
            "definition": "<disk><source file='/old/machines/m/disk.qcow2'/></disk>",
            "list": ["/old"],
        });
        assert!(rewrite_json(&mut v, &map));
        assert_eq!(v["path"], "/new/images/golden/w.qcow2");
        assert_eq!(v["other"], "/old2/x");
        assert_eq!(v["note"], "see /old/x");
        assert_eq!(
            v["definition"],
            "<disk><source file='/new/machines/m/disk.qcow2'/></disk>"
        );
        assert_eq!(v["list"][0], "/new");
    }

    struct FakeDomains {
        doms: Vec<DomainInfo>,
        defs: Mutex<Vec<SavedDefinition>>,
        fail_apply: Option<String>,
    }

    impl Domains for FakeDomains {
        fn list(&self) -> anyhow::Result<Vec<DomainInfo>> {
            Ok(self.doms.clone())
        }
        fn read(&self, name: &str) -> anyhow::Result<SavedDefinition> {
            self.defs
                .lock()
                .unwrap()
                .iter()
                .find(|d| d.name == name)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no {name}"))
        }
        fn apply(&self, def: &SavedDefinition) -> anyhow::Result<()> {
            if self.fail_apply.as_deref() == Some(def.name.as_str()) {
                bail!("boom");
            }
            let mut d = self.defs.lock().unwrap();
            d.retain(|x| x.name != def.name);
            d.push(def.clone());
            Ok(())
        }
    }

    fn dom(name: &str, running: bool, ours: bool, file: &Path) -> (DomainInfo, SavedDefinition) {
        (
            DomainInfo {
                name: name.into(),
                running,
                ours,
                files: vec![file.to_owned()],
            },
            SavedDefinition {
                name: name.into(),
                xml: format!(
                    "<domain><name>{name}</name><metadata><testlab:machine xmlns:testlab='https://testlab/1' instance='abc' owner='x'/></metadata><devices><disk><source file='{}'/></disk></devices></domain>",
                    file.display()
                ),
                snapshots: vec![],
            },
        )
    }

    struct Setup {
        _tmp: tempfile::TempDir,
        tdb: crate::db::TestDb,
        root: PathBuf,
        cfg: Config,
        config_path: PathBuf,
    }

    async fn setup() -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let tdb = crate::db::TestDb::create().await.unwrap();
        let root = tmp.path().to_owned();
        let data = root.join("data");
        std::fs::create_dir_all(data.join("machines/tl-a")).unwrap();
        std::fs::create_dir_all(data.join("images/golden")).unwrap();
        std::fs::create_dir_all(data.join("images/iso")).unwrap();
        std::fs::write(data.join("machines/tl-a/disk.qcow2"), b"overlay").unwrap();
        std::fs::write(data.join("images/golden/g.qcow2"), b"golden").unwrap();
        std::fs::write(data.join("images/iso/x.iso"), vec![7u8; 100_000]).unwrap();
        let config_path = root.join("labd.toml");
        std::fs::write(
            &config_path,
            format!(
                "listen = \"127.0.0.1:1\"\ndata_dir = \"{}\"\ndatabase_url = \"{}\"\n",
                data.display(),
                tdb.url
            ),
        )
        .unwrap();
        let cfg = Config::load(&config_path, true).unwrap();
        sqlx::query("INSERT INTO images (id, kind, catalog_id, name, path, managed, state, created_at) VALUES ('00000000-0000-0000-0000-000000000001', 'iso', 'c', 'n', $1, TRUE, 'ready', '2026-01-01T00:00:00Z')")
            .bind(data.join("images/iso/x.iso").to_string_lossy().into_owned())
            .execute(&*tdb)
            .await
            .unwrap();
        Setup {
            _tmp: tmp,
            tdb,
            root,
            cfg,
            config_path,
        }
    }

    async fn image_path(cfg_path: &Path) -> String {
        let cfg = Config::load(cfg_path, true).unwrap();
        let db = crate::db::open_with_max_connections(&cfg.database_url, 2)
            .await
            .unwrap();
        let (p,): (String,) = sqlx::query_as(
            "SELECT path FROM images WHERE id = '00000000-0000-0000-0000-000000000001'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        db.close().await;
        p
    }

    #[tokio::test]
    async fn moves_data_dir_with_db_domains_and_config() {
        let s = setup().await;
        let data = s.cfg.data_dir.clone();
        let new = s.root.join("fast/testlab");
        let (d1, x1) = dom("tl-a", false, true, &data.join("machines/tl-a/disk.qcow2"));
        let (d2, x2) = dom(
            "win11-legacy",
            true,
            false,
            Path::new("/var/lib/libvirt/images/w.qcow2"),
        );
        let doms = FakeDomains {
            doms: vec![d1, d2],
            defs: Mutex::new(vec![x1, x2.clone()]),
            fail_apply: None,
        };
        let req = Request {
            config_path: s.config_path.clone(),
            kind: StorageKind::Data,
            to: new.clone(),
            mount: None,
            dry_run: true,
        };
        let mut out = Vec::new();
        let p = run(&req, &s.cfg, &RealFs, &doms, &mut out).await.unwrap();
        assert_eq!(p.domains, vec!["tl-a".to_owned()]);
        assert!(!new.exists(), "dry run changes nothing");

        let req = Request {
            dry_run: false,
            ..req
        };
        let mut out = Vec::new();
        run(&req, &s.cfg, &RealFs, &doms, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("sudo rm -rf"), "{text}");
        assert!(new.join("images/iso/x.iso").is_file());
        assert!(data.join("images/iso/x.iso").is_file(), "old copy kept");
        let defs = doms.defs.lock().unwrap().clone();
        let a = defs.iter().find(|d| d.name == "tl-a").unwrap();
        assert!(
            a.xml
                .contains(&new.join("machines/tl-a/disk.qcow2").display().to_string())
        );
        assert!(a.xml.contains("instance='abc'"), "metadata kept: {}", a.xml);
        assert_eq!(defs.iter().find(|d| d.name == "win11-legacy").unwrap(), &x2);
        let toml = std::fs::read_to_string(&s.config_path).unwrap();
        assert!(
            toml.contains(&format!("data_dir = \"{}\"", new.display())),
            "{toml}"
        );
        assert_eq!(
            image_path(&s.config_path).await,
            new.join("images/iso/x.iso").to_string_lossy()
        );
    }

    #[tokio::test]
    async fn rewrites_console_recordings_and_upload_sessions_and_rejects_symlink_inside_source() {
        let s = setup().await;
        let data = s.cfg.data_dir.clone();
        let new = s.root.join("migrated/data");

        // 1. Symlink whose ancestor points into `data_dir` must be caught even when `to` does not exist yet.
        #[cfg(unix)]
        {
            let link = s.root.join("link-to-data");
            std::os::unix::fs::symlink(&data, &link).unwrap();
            let via_symlink = Request {
                config_path: s.config_path.clone(),
                kind: StorageKind::Data,
                to: link.join("nested/nonexistent"),
                mount: None,
                dry_run: true,
            };
            let err = plan(&via_symlink, &s.cfg, &RealFs, &NoDomains)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("inside one another"),
                "expected symlink inside-source rejection, got: {err}"
            );
        }

        // 2. Seed a machine + console_recordings row + upload_sessions row under `data_dir`.
        let (user, _) = crate::db::upsert_user(&s.tdb, "ops@example.com", "Ops")
            .await
            .unwrap();
        crate::db::ensure_local_node(&s.tdb, lab_core::ProviderKind::Libvirt, 4096)
            .await
            .unwrap();
        let machine_id = uuid::Uuid::new_v4();
        let rec_id = uuid::Uuid::new_v4();
        let upload_id = uuid::Uuid::new_v4();
        let old_rec_path = data.join(format!("recordings/{rec_id}.guac"));
        let old_stage_path = data.join(format!("images/iso/.staging/{upload_id}.part"));

        sqlx::query(
            "INSERT INTO machines (id, name, os, os_variant, owner_id, provider, backend_ref, state, vcpus, memory_mib, disk_gib, created_at, state_changed_at, node_id)
             VALUES ($1, 'rec-vm', 'linux', 'ubuntu-24.04', $2, 'libvirt', 'tl-rec-vm', 'stopped', 2, 2048, 20, $3, $3, 'local')",
        )
        .bind(machine_id)
        .bind(user.id)
        .bind(crate::db::now())
        .execute(&*s.tdb)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO console_recordings (id, machine_id, machine_name, started_by, started_at, protocol, file_path)
             VALUES ($1, $2, 'rec-vm', 'ops@example.com', $3, 'vnc', $4)",
        )
        .bind(rec_id)
        .bind(machine_id)
        .bind(crate::db::now())
        .bind(old_rec_path.to_string_lossy().into_owned())
        .execute(&*s.tdb)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO upload_sessions (id, purpose, target_kind, storage_backend, object_key, staging_path, part_size_bytes, max_bytes, written_bytes, created_at, expires_at)
             VALUES ($1, 'iso', 'library', 'local_fs', 'library/pending/test.iso', $2, 67108864, 1024, 0, $3, $4)",
        )
        .bind(upload_id)
        .bind(old_stage_path.to_string_lossy().into_owned())
        .bind(crate::db::now())
        .bind(crate::db::now() + time::Duration::hours(1))
        .execute(&*s.tdb)
        .await
        .unwrap();

        let rewritten = rewrite_db(&s.tdb, &data, &new).await.unwrap();
        assert_eq!(rewritten, 3, "image + console_recording + upload_session");

        let new_rec_path: String =
            sqlx::query_scalar("SELECT file_path FROM console_recordings WHERE id = $1")
                .bind(rec_id)
                .fetch_one(&*s.tdb)
                .await
                .unwrap();
        assert_eq!(
            new_rec_path,
            new.join(format!("recordings/{rec_id}.guac"))
                .to_string_lossy()
        );

        let new_stage_path: String =
            sqlx::query_scalar("SELECT staging_path FROM upload_sessions WHERE id = $1")
                .bind(upload_id)
                .fetch_one(&*s.tdb)
                .await
                .unwrap();
        assert_eq!(
            new_stage_path,
            new.join(format!("images/iso/.staging/{upload_id}.part"))
                .to_string_lossy()
        );
    }

    #[tokio::test]
    async fn refuses_running_machines_foreign_users_and_busy_targets() {
        let s = setup().await;
        let data = s.cfg.data_dir.clone();
        let base = Request {
            config_path: s.config_path.clone(),
            kind: StorageKind::Data,
            to: s.root.join("new"),
            mount: None,
            dry_run: false,
        };
        let (d1, x1) = dom("tl-a", true, true, &data.join("machines/tl-a/disk.qcow2"));
        let doms = FakeDomains {
            doms: vec![d1],
            defs: Mutex::new(vec![x1]),
            fail_apply: None,
        };
        let e = plan(&base, &s.cfg, &RealFs, &doms).unwrap_err().to_string();
        assert!(e.contains("tl-a is running"), "{e}");

        let (d2, x2) = dom("custom-vm", false, false, &data.join("images/iso/x.iso"));
        let doms = FakeDomains {
            doms: vec![d2],
            defs: Mutex::new(vec![x2]),
            fail_apply: None,
        };
        let e = plan(&base, &s.cfg, &RealFs, &doms).unwrap_err().to_string();
        assert!(e.contains("isn't this Testlab's"), "{e}");

        std::fs::create_dir_all(s.root.join("new/x")).unwrap();
        let e = plan(&base, &s.cfg, &RealFs, &NoDomains)
            .unwrap_err()
            .to_string();
        assert!(e.contains("isn't empty"), "{e}");
        let inside = Request {
            to: data.join("sub"),
            ..base.clone()
        };
        assert!(plan(&inside, &s.cfg, &RealFs, &NoDomains).is_err());

        // A drive that isn't mounted: refused, nothing created.
        let mnt = s.root.join("labstore");
        std::fs::create_dir(&mnt).unwrap();
        let lib = Request {
            kind: StorageKind::Library,
            to: mnt.join("library"),
            mount: Some(mnt.clone()),
            ..base.clone()
        };
        let e = plan(&lib, &s.cfg, &RealFs, &NoDomains)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no drive is mounted"), "{e}");
        assert!(!mnt.join("library").exists());

        // labd running: refused.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = s.cfg.clone();
        cfg.listen = l.local_addr().unwrap();
        let ok = Request {
            to: s.root.join("new2"),
            ..base
        };
        let e = plan(&ok, &cfg, &RealFs, &NoDomains)
            .unwrap_err()
            .to_string();
        assert!(e.contains("labd is running"), "{e}");
    }

    #[tokio::test]
    async fn library_move_and_rollback_on_failure() {
        let s = setup().await;
        let data = s.cfg.data_dir.clone();
        let iso = data.join("images/iso/x.iso");
        let (d1, x1) = dom("tl-a", false, true, &iso);
        let doms = FakeDomains {
            doms: vec![d1],
            defs: Mutex::new(vec![x1.clone()]),
            fail_apply: Some("tl-a".into()),
        };
        let lib = s.root.join("store/library");
        let req = Request {
            config_path: s.config_path.clone(),
            kind: StorageKind::Library,
            to: lib.clone(),
            mount: None,
            dry_run: false,
        };
        let before = std::fs::read_to_string(&s.config_path).unwrap();
        let e = run(&req, &s.cfg, &RealFs, &doms, &mut Vec::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("put back"), "{e}");
        assert!(!lib.exists(), "copy removed");
        assert_eq!(std::fs::read_to_string(&s.config_path).unwrap(), before);
        assert_eq!(
            image_path(&s.config_path).await,
            iso.to_string_lossy(),
            "db restored"
        );

        let doms = FakeDomains {
            fail_apply: None,
            ..doms
        };
        run(&req, &s.cfg, &RealFs, &doms, &mut Vec::new())
            .await
            .unwrap();
        assert!(lib.join("x.iso").is_file());
        assert_eq!(
            image_path(&s.config_path).await,
            lib.join("x.iso").to_string_lossy()
        );
        let toml = std::fs::read_to_string(&s.config_path).unwrap();
        assert!(
            toml.contains(&format!("library_dir = \"{}\"", lib.display())),
            "{toml}"
        );
        let cfg = Config::load(&s.config_path, true).unwrap();
        assert_eq!(cfg.library_dir(), lib);
        assert!(
            doms.defs.lock().unwrap()[0]
                .xml
                .contains(&lib.join("x.iso").display().to_string())
        );
    }

    #[tokio::test]
    async fn archive_move_with_nothing_archived_yet_and_manifests() {
        let s = setup().await;
        let new = s.root.join("store/archive");
        let req = Request {
            config_path: s.config_path.clone(),
            kind: StorageKind::Archive,
            to: new.clone(),
            mount: None,
            dry_run: false,
        };
        run(&req, &s.cfg, &RealFs, &NoDomains, &mut Vec::new())
            .await
            .unwrap();
        assert!(new.is_dir());
        let cfg = Config::load(&s.config_path, true).unwrap();
        assert_eq!(cfg.archive_dir(), new);

        // Moving data_dir rewrites archive manifests (golden path, definition) elsewhere.
        let m = new.join("machines/box-1");
        std::fs::create_dir_all(&m).unwrap();
        let golden = cfg.data_dir.join("images/golden/g.qcow2");
        std::fs::write(
            m.join("manifest.json"),
            serde_json::json!({"export": {"base_image": golden, "definition": format!("<disk><backingStore><source file='{}'/></backingStore></disk>", golden.display())}}).to_string(),
        )
        .unwrap();
        let fast = s.root.join("fast");
        let req = Request {
            kind: StorageKind::Data,
            to: fast.clone(),
            ..req
        };
        run(&req, &cfg, &RealFs, &NoDomains, &mut Vec::new())
            .await
            .unwrap();
        let text = std::fs::read_to_string(m.join("manifest.json")).unwrap();
        let moved_golden = fast.join("images/golden/g.qcow2").display().to_string();
        assert_eq!(text.matches(&moved_golden).count(), 2, "{text}");
        let cfg = Config::load(&s.config_path, true).unwrap();
        assert_eq!(
            cfg.archive_dir(),
            new,
            "explicit archive outside data stays"
        );
    }

    #[tokio::test]
    async fn rewrite_db_updates_upload_sessions_and_rolls_back_atomically_on_failure() {
        let test_db = crate::db::TestDb::create().await.unwrap();
        let db = &test_db.pool;
        let from = PathBuf::from("/old/store");
        let to = PathBuf::from("/new/store");

        let img_id = uuid::Uuid::new_v4();
        let img_old = "/old/store/images/iso/a.iso";
        sqlx::query(
            "INSERT INTO images (id, catalog_id, kind, name, path, state, managed, created_at)
             VALUES ($1, 'ubuntu-24.04-server', 'iso', 'Ubuntu', $2, 'ready', TRUE, NOW())",
        )
        .bind(img_id)
        .bind(img_old)
        .execute(db)
        .await
        .unwrap();

        let upload_id = uuid::Uuid::new_v4();
        let staging_old = "/old/store/images/iso/.staging/u1.part";
        crate::db::insert_upload_session(
            db,
            &crate::db::NewUploadSession {
                id: upload_id,
                node_id: None,
                user_id: None,
                job_id: None,
                purpose: lab_core::UploadPurpose::Iso,
                target_kind: crate::db::UploadTargetKind::Library,
                storage_backend: crate::config::ArtifactBackend::LocalFs,
                object_key: "library/sha256/abc.iso",
                r2_upload_id: None,
                part_size_bytes: 64 << 20,
                expected_sha256: None,
                max_bytes: 1024,
                staging_path: Some(staging_old),
                expires_at: crate::db::now() + time::Duration::hours(1),
            },
        )
        .await
        .unwrap();

        // Add a CHECK constraint that fails when upload_sessions.staging_path is updated so
        // images (updated first in the loop) would be left half-migrated without a transaction.
        sqlx::query(
            "ALTER TABLE upload_sessions
             ADD CONSTRAINT fail_new_staging_path
             CHECK (staging_path IS NULL OR staging_path NOT LIKE '/new/%')",
        )
        .execute(db)
        .await
        .unwrap();

        let err = rewrite_db(db, &from, &to).await;
        assert!(
            err.is_err(),
            "mid-loop constraint error must fail rewrite_db"
        );

        // Transaction rolled back: images.path and upload_sessions.staging_path are unchanged.
        let img_after_fail: String = sqlx::query_scalar("SELECT path FROM images WHERE id = $1")
            .bind(img_id)
            .fetch_one(db)
            .await
            .unwrap();
        assert_eq!(img_after_fail, img_old, "images.path must roll back");
        let staging_after_fail: Option<String> =
            sqlx::query_scalar("SELECT staging_path FROM upload_sessions WHERE id = $1")
                .bind(upload_id)
                .fetch_one(db)
                .await
                .unwrap();
        assert_eq!(staging_after_fail.as_deref(), Some(staging_old));

        // Drop the artificial constraint and verify both tables rewrite atomically.
        sqlx::query("ALTER TABLE upload_sessions DROP CONSTRAINT fail_new_staging_path")
            .execute(db)
            .await
            .unwrap();
        let rewritten = rewrite_db(db, &from, &to).await.unwrap();
        assert_eq!(rewritten, 2);

        let img_after: String = sqlx::query_scalar("SELECT path FROM images WHERE id = $1")
            .bind(img_id)
            .fetch_one(db)
            .await
            .unwrap();
        assert_eq!(img_after, "/new/store/images/iso/a.iso");
        let staging_after: Option<String> =
            sqlx::query_scalar("SELECT staging_path FROM upload_sessions WHERE id = $1")
                .bind(upload_id)
                .fetch_one(db)
                .await
                .unwrap();
        assert_eq!(
            staging_after.as_deref(),
            Some("/new/store/images/iso/.staging/u1.part")
        );
    }
}
