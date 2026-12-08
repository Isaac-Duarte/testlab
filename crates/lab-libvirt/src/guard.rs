//! Safety guards: which domains Testlab may destroy, and which files it may delete.
//!
//! The host also runs people's hand-made VMs (e.g. `win11-controlup`, `chromeos-flex`).
//! Testlab may *list* and *use* them, but destructive operations are limited to domains
//! named with the configured prefix, and file deletion is limited to the machine's own
//! directory `<machines_dir>/<domain name>/`. Base images are never deleted.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use lab_core::{LabError, LabResult};

const MAX_NAME: usize = 63;

fn name_chars_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_NAME
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !s.starts_with(['.', '-'])
}

/// A name Testlab may create: safe as a file name and carrying the prefix.
pub fn validate_new_name(name: &str, prefix: &str) -> LabResult<()> {
    if !name_chars_ok(name) {
        return Err(LabError::invalid(
            format!("'{name}' is not a valid machine name"),
            Some("Use 1-63 letters, digits, '-', '_' or '.', not starting with '.' or '-'."),
        ));
    }
    ensure_managed(name, prefix)
}

/// Refuse to touch a domain Testlab did not create.
pub fn ensure_managed(name: &str, prefix: &str) -> LabResult<()> {
    if prefix.is_empty() || !name.starts_with(prefix) || !name_chars_ok(name) {
        return Err(LabError::invalid(
            format!("'{name}' was not created by Testlab, so Testlab won't delete or rebuild it"),
            Some(&format!(
                "Only machines whose name starts with '{prefix}' can be deleted here. \
                 Remove other VMs yourself with virt-manager or `virsh undefine`."
            )),
        ));
    }
    Ok(())
}

pub fn validate_snapshot_name(name: &str) -> LabResult<()> {
    if !name_chars_ok(name) {
        return Err(LabError::invalid(
            format!("'{name}' is not a valid snapshot name"),
            Some("Use 1-63 letters, digits, '-', '_' or '.', e.g. 'clean' or 'before-agent'."),
        ));
    }
    Ok(())
}

/// The directory that holds everything Testlab created for one machine.
pub fn machine_dir(machines_dir: &Path, name: &str) -> PathBuf {
    machines_dir.join(name)
}

fn has_parent_refs(p: &Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir))
}

/// Filter `candidates` down to files that are safe to delete:
/// absolute, no `..`, regular files (not symlinks/dirs), resolving inside `machine_dir`
/// and not one of the `protected` paths (base images). Missing files are skipped.
pub fn deletable_files(
    candidates: &[PathBuf],
    machine_dir: &Path,
    protected: &[PathBuf],
) -> Vec<PathBuf> {
    let Ok(root) = machine_dir.canonicalize() else {
        return vec![];
    };
    let protected: BTreeSet<PathBuf> = protected
        .iter()
        .flat_map(|p| [p.clone(), p.canonicalize().unwrap_or_else(|_| p.clone())])
        .collect();
    let mut out = BTreeSet::new();
    for c in candidates {
        if !c.is_absolute() || has_parent_refs(c) || protected.contains(c) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(c) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Ok(canon) = c.canonicalize() else {
            continue;
        };
        if canon == root || !canon.starts_with(&root) || protected.contains(&canon) {
            continue;
        }
        out.insert(canon);
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(validate_new_name("tl-alice-win11-3f2a", "tl-").is_ok());
        assert!(validate_new_name("win11-controlup", "tl-").is_err());
        assert!(validate_new_name("tl-../../etc", "tl-").is_err());
        assert!(validate_new_name("tl-a b", "tl-").is_err());
        assert!(validate_new_name(&format!("tl-{}", "x".repeat(80)), "tl-").is_err());
        assert!(validate_snapshot_name("clean").is_ok());
        assert!(validate_snapshot_name("a/b").is_err());
        assert!(validate_snapshot_name("").is_err());
        assert!(validate_snapshot_name(".hidden").is_err());
    }

    #[test]
    fn managed_prefix_guard() {
        let e = ensure_managed("win11-controlup", "tl-").unwrap_err();
        assert_eq!(e.code(), "invalid");
        assert!(e.hint().unwrap().contains("tl-"));
        assert!(ensure_managed("chromeos-flex", "tl-").is_err());
        assert!(ensure_managed("tl-test-x", "tl-").is_ok());
        // An empty prefix would match everything: refuse.
        assert!(ensure_managed("anything", "").is_err());
    }

    #[test]
    fn deletion_is_confined_to_machine_dir() {
        let tmp = std::env::temp_dir().join(format!("lab-libvirt-guard-{}", uuid::Uuid::new_v4()));
        let machines = tmp.join("machines");
        let mine = machines.join("tl-a");
        let other = machines.join("tl-b");
        let outside = tmp.join("images");
        for d in [&mine, &other, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let disk = mine.join("disk0.qcow2");
        let nvram = mine.join("VARS.qcow2");
        let base_in_mine = mine.join("base.qcow2");
        let other_disk = other.join("disk0.qcow2");
        let base = outside.join("golden.qcow2");
        for f in [&disk, &nvram, &base_in_mine, &other_disk, &base] {
            std::fs::write(f, b"x").unwrap();
        }
        let link = mine.join("sneaky.qcow2");
        std::os::unix::fs::symlink(&base, &link).unwrap();

        let candidates = vec![
            disk.clone(),
            nvram.clone(),
            base.clone(),
            other_disk.clone(),
            link.clone(),
            base_in_mine.clone(),
            mine.join("../tl-b/disk0.qcow2"),
            PathBuf::from("relative.qcow2"),
            mine.join("missing.qcow2"),
            mine.clone(),
        ];
        let got = deletable_files(&candidates, &mine, &[base_in_mine.clone(), base.clone()]);
        let canon = |p: &PathBuf| p.canonicalize().unwrap();
        assert_eq!(got, {
            let mut v = vec![canon(&disk), canon(&nvram)];
            v.sort();
            v
        });
        // Nothing allowed if the machine dir does not exist.
        assert!(deletable_files(&candidates, &machines.join("tl-zzz"), &[]).is_empty());
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
