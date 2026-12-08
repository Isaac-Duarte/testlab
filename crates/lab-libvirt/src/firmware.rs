//! UEFI firmware discovery from the QEMU firmware descriptors
//! (`/usr/share/qemu/firmware/*.json`, overridable from `/etc/qemu/firmware`).
//!
//! We pick the loader and NVRAM template ourselves (instead of libvirt's automatic
//! `firmware='efi'` selection) because we want the per-machine NVRAM stored as **qcow2**
//! in the machine's directory: libvirt 12 only allows internal snapshots of UEFI domains
//! when the NVRAM is qcow2, and distros ship raw templates only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Chosen loader + NVRAM template for one firmware flavour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    pub code: PathBuf,
    pub code_format: String,
    pub vars_template: PathBuf,
    pub vars_format: String,
    pub secure_boot: bool,
    /// The VARS template has Microsoft keys enrolled (Secure Boot actually enforced).
    pub enrolled_keys: bool,
}

/// The two flavours Testlab needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FirmwareSet {
    /// Plain UEFI (Linux, ChromeOS Flex).
    pub uefi: Option<Firmware>,
    /// UEFI with Secure Boot + SMM (Windows 11).
    pub secure: Option<Firmware>,
}

pub const DESCRIPTOR_DIRS: &[&str] = &["/usr/share/qemu/firmware", "/etc/qemu/firmware"];

impl FirmwareSet {
    /// Scan the standard descriptor directories. Later directories override files with the
    /// same name (same rule QEMU/libvirt use); files are considered in name order.
    pub fn detect() -> FirmwareSet {
        let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
        for dir in DESCRIPTOR_DIRS {
            let Ok(rd) = std::fs::read_dir(dir) else {
                continue;
            };
            for e in rd.flatten() {
                let path = e.path();
                if path.extension().and_then(|s| s.to_str()) == Some("json") {
                    files.insert(e.file_name().to_string_lossy().into_owned(), path);
                }
            }
        }
        let docs: Vec<String> = files
            .values()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .collect();
        Self::from_descriptors(docs.iter().map(String::as_str), |p| p.exists())
    }

    /// Pure selection logic over descriptor JSON documents (in priority order).
    pub fn from_descriptors<'a>(
        docs: impl IntoIterator<Item = &'a str>,
        exists: impl Fn(&Path) -> bool,
    ) -> FirmwareSet {
        let mut set = FirmwareSet::default();
        let mut secure_without_keys: Option<Firmware> = None;
        for doc in docs {
            let Some(fw) = parse_descriptor(doc) else {
                continue;
            };
            if !exists(&fw.code) || !exists(&fw.vars_template) {
                continue;
            }
            if fw.secure_boot {
                if fw.enrolled_keys {
                    if set.secure.is_none() {
                        set.secure = Some(fw);
                    }
                } else if secure_without_keys.is_none() {
                    secure_without_keys = Some(fw);
                }
            } else if set.uefi.is_none() {
                set.uefi = Some(fw);
            }
        }
        if set.secure.is_none() {
            set.secure = secure_without_keys;
        }
        set
    }
}

/// Parse one descriptor. Returns None unless it is a plain x86_64 q35 UEFI flash build
/// with a separate NVRAM template (no SEV/TDX/stateless builds).
fn parse_descriptor(doc: &str) -> Option<Firmware> {
    let v: Value = serde_json::from_str(doc).ok()?;
    let strs = |key: &str| -> Vec<String> {
        v.get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    if !strs("interface-types").iter().any(|s| s == "uefi") {
        return None;
    }
    let features = strs("features");
    let has = |f: &str| features.iter().any(|s| s == f);
    if has("amd-sev-es") || has("amd-sev-snp") || has("intel-tdx") {
        return None;
    }
    let targets_q35 = v.get("targets")?.as_array()?.iter().any(|t| {
        t.get("architecture").and_then(Value::as_str) == Some("x86_64")
            && t.get("machines")
                .and_then(Value::as_array)
                .is_some_and(|m| {
                    m.iter()
                        .filter_map(Value::as_str)
                        .any(|g| g.starts_with("pc-q35") || g == "q35")
                })
    });
    if !targets_q35 {
        return None;
    }
    let mapping = v.get("mapping")?;
    if mapping.get("device").and_then(Value::as_str) != Some("flash") {
        return None;
    }
    if mapping
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("split")
        != "split"
    {
        return None;
    }
    let exe = mapping.get("executable")?;
    let vars = mapping.get("nvram-template")?;
    let secure_boot = has("secure-boot");
    Some(Firmware {
        code: PathBuf::from(exe.get("filename")?.as_str()?),
        code_format: exe
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("raw")
            .to_owned(),
        vars_template: PathBuf::from(vars.get("filename")?.as_str()?),
        vars_format: vars
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("raw")
            .to_owned(),
        secure_boot,
        enrolled_keys: secure_boot && has("enrolled-keys"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARCH_PLAIN: &str = r#"{
        "interface-types": ["uefi"],
        "mapping": {"device": "flash",
            "executable": {"filename": "/usr/share/edk2/x64/OVMF_CODE.4m.fd", "format": "raw"},
            "nvram-template": {"filename": "/usr/share/edk2/x64/OVMF_VARS.4m.fd", "format": "raw"}},
        "targets": [{"architecture": "x86_64", "machines": ["pc-i440fx-*", "pc-q35-*"]}],
        "features": ["acpi-s3", "amd-sev", "verbose-dynamic"]}"#;
    const ARCH_SECURE: &str = r#"{
        "interface-types": ["uefi"],
        "mapping": {"device": "flash",
            "executable": {"filename": "/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd", "format": "raw"},
            "nvram-template": {"filename": "/usr/share/edk2/x64/OVMF_VARS.4m.fd", "format": "raw"}},
        "targets": [{"architecture": "x86_64", "machines": ["pc-q35-*"]}],
        "features": ["requires-smm", "secure-boot", "verbose-dynamic"]}"#;
    const ENROLLED: &str = r#"{
        "interface-types": ["uefi"],
        "mapping": {"device": "flash",
            "executable": {"filename": "/fw/CODE.secboot.fd", "format": "raw"},
            "nvram-template": {"filename": "/fw/VARS.ms.fd", "format": "raw"}},
        "targets": [{"architecture": "x86_64", "machines": ["pc-q35-*"]}],
        "features": ["enrolled-keys", "requires-smm", "secure-boot"]}"#;
    const MICROVM: &str = r#"{
        "interface-types": ["uefi"],
        "mapping": {"device": "memory", "filename": "/fw/MICROVM.fd"},
        "targets": [{"architecture": "x86_64", "machines": ["microvm"]}],
        "features": []}"#;
    const SEV: &str = r#"{
        "interface-types": ["uefi"],
        "mapping": {"device": "flash",
            "executable": {"filename": "/fw/sev.fd", "format": "raw"},
            "nvram-template": {"filename": "/fw/sevvars.fd", "format": "raw"}},
        "targets": [{"architecture": "x86_64", "machines": ["pc-q35-*"]}],
        "features": ["amd-sev-es"]}"#;

    #[test]
    fn arch_host_layout() {
        let set = FirmwareSet::from_descriptors([MICROVM, ARCH_SECURE, ARCH_PLAIN], |_| true);
        let plain = set.uefi.unwrap();
        assert_eq!(plain.code, Path::new("/usr/share/edk2/x64/OVMF_CODE.4m.fd"));
        assert!(!plain.secure_boot);
        let sec = set.secure.unwrap();
        assert_eq!(
            sec.code,
            Path::new("/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd")
        );
        assert!(sec.secure_boot);
        assert!(!sec.enrolled_keys);
    }

    #[test]
    fn prefers_enrolled_keys() {
        let set = FirmwareSet::from_descriptors([ARCH_SECURE, SEV, ENROLLED], |_| true);
        let sec = set.secure.unwrap();
        assert!(sec.enrolled_keys);
        assert_eq!(sec.vars_template, Path::new("/fw/VARS.ms.fd"));
        assert!(set.uefi.is_none());
    }

    #[test]
    fn skips_missing_files_and_garbage() {
        let set = FirmwareSet::from_descriptors(["not json", ARCH_PLAIN], |_| false);
        assert_eq!(set, FirmwareSet::default());
    }
}
