//! Where live (`--ignored`) tests may keep their scratch files: `$LAB_TEST_ROOT`, default
//! [`DEFAULT_TEST_ROOT`]. Never inside production data: [`live_test_root`] refuses a root
//! inside `/srv/controlup/testlab-data` or inside the `data_dir` of `/etc/labd/labd.toml`
//! (read only, if readable), so a test can never create or delete files there.

use std::path::{Component, Path, PathBuf};

/// Default scratch root of the live tests.
pub const DEFAULT_TEST_ROOT: &str = "/srv/controlup/test-scratch";
/// The production data folder on the reference host.
pub const PRODUCTION_DATA_DIR: &str = "/srv/controlup/testlab-data";
const PRODUCTION_CONFIG: &str = "/etc/labd/labd.toml";

/// `p` without `.`/`..` components (lexically), so `a/../b` can't sneak past a prefix check.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Ok if `root` is an absolute folder outside every one of `production` (and doesn't
/// contain one either); else why not.
pub fn check_test_root(root: &Path, production: &[PathBuf]) -> Result<(), String> {
    if !root.is_absolute() {
        return Err(format!(
            "LAB_TEST_ROOT must be an absolute path (got {})",
            root.display()
        ));
    }
    let r = normalize(root);
    let r = std::fs::canonicalize(&r).unwrap_or(r);
    for p in production {
        let p = std::fs::canonicalize(p).unwrap_or_else(|_| normalize(p));
        if r.starts_with(&p) || p.starts_with(&r) {
            return Err(format!(
                "refusing to run live tests with LAB_TEST_ROOT={}: it overlaps the production data folder {}. \
                 Point LAB_TEST_ROOT at a scratch folder such as {DEFAULT_TEST_ROOT}.",
                root.display(),
                p.display()
            ));
        }
    }
    Ok(())
}

/// The production data folders to stay out of: the reference host's, and the `data_dir`
/// of the production config if it can be read.
pub fn production_dirs() -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from(PRODUCTION_DATA_DIR)];
    if let Ok(text) = std::fs::read_to_string(PRODUCTION_CONFIG) {
        for line in text.lines() {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("data_dir")
                && let Some(v) = rest.trim_start().strip_prefix('=')
            {
                let v = v.trim().trim_matches('"');
                if !v.is_empty() {
                    out.push(PathBuf::from(v));
                }
            }
        }
    }
    out
}

/// The live tests' scratch root (`$LAB_TEST_ROOT` or [`DEFAULT_TEST_ROOT`]). Panics with a
/// clear message if it overlaps production data.
pub fn live_test_root() -> PathBuf {
    let root = std::env::var_os("LAB_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_TEST_ROOT));
    if let Err(e) = check_test_root(&root, &production_dirs()) {
        panic!("{e}");
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_is_refused() {
        let prod = vec![PathBuf::from("/srv/controlup/testlab-data")];
        for bad in [
            "/srv/controlup/testlab-data/test",
            "/srv/controlup/testlab-data",
            "/srv/controlup/test-scratch/../testlab-data/x",
            "/srv/controlup",
            "relative/dir",
        ] {
            assert!(check_test_root(Path::new(bad), &prod).is_err(), "{bad}");
        }
        assert!(check_test_root(Path::new("/srv/controlup/test-scratch"), &prod).is_ok());
        assert!(check_test_root(Path::new("/srv/controlup/testlab-data2"), &prod).is_ok());
    }

    #[test]
    fn default_root_is_allowed() {
        assert!(check_test_root(Path::new(DEFAULT_TEST_ROOT), &production_dirs()).is_ok());
    }
}
