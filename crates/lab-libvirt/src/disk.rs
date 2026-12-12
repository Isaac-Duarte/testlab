//! Disk image helpers wrapping `qemu-img`.
//!
//! Shelling out to `qemu-img` instead of using libvirt storage pools keeps each machine's
//! overlay disk and qcow2 NVRAM in a plain per-machine directory.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use lab_core::{LabError, LabResult};

const QEMU_IMG_HINT: &str = "Install qemu-img on the host (Arch: `pacman -S qemu-img`).";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageInfo {
    pub format: String,
    pub virtual_size: u64,
}

/// Extended `qemu-img info` metadata needed for copy-on-write cloning and snapshot sizing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetailedImageInfo {
    pub format: String,
    pub virtual_size: u64,
    pub backing_filename: Option<String>,
    pub backing_format: Option<String>,
    pub snapshots: Vec<String>,
    /// Per-snapshot saved VM state size (`vm-state-size`) reported by `qemu-img info`.
    pub snapshot_sizes: HashMap<String, u64>,
}

pub(crate) fn run(args: &[&std::ffi::OsStr]) -> LabResult<String> {
    let out = Command::new("qemu-img").args(args).output().map_err(|e| {
        LabError::backend(format!("could not run qemu-img: {e}"), Some(QEMU_IMG_HINT))
    })?;
    if !out.status.success() {
        return Err(LabError::backend(
            format!(
                "qemu-img {} failed: {}",
                args.first()
                    .map(|a| a.to_string_lossy())
                    .unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Some("Check the disk image paths and free space under the machines directory."),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `qemu-img info` (with `-U`, so images in use by a running VM can be inspected).
pub(crate) fn info(path: &Path) -> LabResult<ImageInfo> {
    let d = detailed_info(path)?;
    Ok(ImageInfo {
        format: d.format,
        virtual_size: d.virtual_size,
    })
}

/// `qemu-img info -U --output=json`, including backing file and internal snapshot list.
pub(crate) fn detailed_info(path: &Path) -> LabResult<DetailedImageInfo> {
    let out = run(&[
        "info".as_ref(),
        "-U".as_ref(),
        "--output=json".as_ref(),
        path.as_os_str(),
    ])?;
    parse_detailed_info(&out)
}

#[cfg(test)]
pub(crate) fn parse_info(json: &str) -> LabResult<ImageInfo> {
    let d = parse_detailed_info(json)?;
    Ok(ImageInfo {
        format: d.format,
        virtual_size: d.virtual_size,
    })
}

pub(crate) fn parse_detailed_info(json: &str) -> LabResult<DetailedImageInfo> {
    let v: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| LabError::backend(format!("unexpected qemu-img output: {e}"), None))?;
    let mut snapshots = Vec::new();
    let mut snapshot_sizes = HashMap::new();
    if let Some(arr) = v.get("snapshots").and_then(serde_json::Value::as_array) {
        for item in arr {
            if let Some(name) = item.get("name").and_then(serde_json::Value::as_str) {
                snapshots.push(name.to_owned());
                if let Some(vm_size) = item
                    .get("vm-state-size")
                    .and_then(serde_json::Value::as_u64)
                {
                    *snapshot_sizes.entry(name.to_owned()).or_insert(0) += vm_size;
                }
            }
        }
    }
    let format = v
        .get("format")
        .and_then(|f| f.as_str())
        .ok_or_else(|| LabError::backend("qemu-img info output is missing 'format'", None))?
        .to_owned();
    let virtual_size = v
        .get("virtual-size")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| LabError::backend("qemu-img info output is missing 'virtual-size'", None))?;
    Ok(DetailedImageInfo {
        format,
        virtual_size,
        backing_filename: v
            .get("backing-filename")
            .and_then(|b| b.as_str())
            .map(str::to_owned),
        backing_format: v
            .get("backing-filename-format")
            .and_then(|f| f.as_str())
            .map(str::to_owned),
        snapshots,
        snapshot_sizes,
    })
}

/// Linked clone: `qemu-img create -f qcow2 -F <fmt> -b <base> <overlay> [size]`.
/// `size` grows the guest disk beyond the base (never shrinks).
pub(crate) fn create_overlay(
    base: &Path,
    base_format: &str,
    overlay: &Path,
    size: Option<u64>,
) -> LabResult<()> {
    let size_s = size.map(|s| s.to_string());
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "create".as_ref(),
        "-q".as_ref(),
        "-f".as_ref(),
        "qcow2".as_ref(),
        "-F".as_ref(),
        base_format.as_ref(),
        "-b".as_ref(),
        base.as_os_str(),
        overlay.as_os_str(),
    ];
    if let Some(s) = &size_s {
        args.push(s.as_ref());
    }
    run(&args).map(|_| ())
}

/// Blank, sparse qcow2 of `gib` GiB.
pub(crate) fn create_blank(path: &Path, gib: u64) -> LabResult<()> {
    let size = format!("{gib}G");
    run(&[
        "create".as_ref(),
        "-q".as_ref(),
        "-f".as_ref(),
        "qcow2".as_ref(),
        path.as_os_str(),
        size.as_ref(),
    ])
    .map(|_| ())
}

/// Copy a (raw) UEFI VARS template into a per-machine qcow2 NVRAM file.
pub(crate) fn convert_to_qcow2(src: &Path, src_format: &str, dest: &Path) -> LabResult<()> {
    run(&[
        "convert".as_ref(),
        "-q".as_ref(),
        "-f".as_ref(),
        src_format.as_ref(),
        "-O".as_ref(),
        "qcow2".as_ref(),
        src.as_os_str(),
        dest.as_os_str(),
    ])
    .map(|_| ())
}

/// Grow a stopped machine's qcow2 virtual disk to `gib` GiB (never shrinks).
pub(crate) fn resize(path: &Path, gib: u64) -> LabResult<()> {
    let size = format!("{gib}G");
    run(&["resize".as_ref(), path.as_os_str(), size.as_ref()]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qemu_img_info() {
        let i = parse_info(r#"{"virtual-size": 402653184, "filename": "a.qcow2", "format": "qcow2", "children": []}"#)
            .unwrap();
        assert_eq!(
            i,
            ImageInfo {
                format: "qcow2".into(),
                virtual_size: 402_653_184
            }
        );
        assert!(parse_info("nope").is_err());
        assert!(parse_info("{}").is_err());
        assert!(parse_info(r#"{"format":"qcow2"}"#).is_err());
        assert!(parse_info(r#"{"virtual-size":1024}"#).is_err());
    }

    #[test]
    fn parses_internal_snapshot_vm_state_sizes() {
        let info = parse_detailed_info(
            r#"{
                "virtual-size": 42949672960,
                "format": "qcow2",
                "snapshots": [
                    {"id": "1", "name": "live-clean", "vm-state-size": 536870912},
                    {"id": "2", "name": "disk-only", "vm-state-size": 0}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(info.snapshots, vec!["live-clean", "disk-only"]);
        assert_eq!(info.snapshot_sizes.get("live-clean"), Some(&536_870_912));
        assert_eq!(info.snapshot_sizes.get("disk-only"), Some(&0));
    }
}
