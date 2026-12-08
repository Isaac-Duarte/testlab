//! Agent installers on the Testlab host: checking a file is the kind of installer its OS
//! needs, and "download latest from ControlUp" (the default source; an admin-uploaded file
//! is the alternative). A downloaded installer is kept in the profile like an uploaded one
//! (size, sha256, date, and where it came from) and refreshed when it's a day old.

use std::path::Path;
use std::time::Duration;

use lab_core::{AgentOsMethod, InstallerFile, InstallerSource, LabError, LabResult, OsFamily};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use super::{ProfileRecord, installer_dir, os_label, set_installer, validate_file_name};
use crate::db::{self, Db};
use crate::error::internal;

/// Biggest installer accepted (upload or download).
pub const MAX_INSTALLER_BYTES: u64 = 2 << 30;

/// A downloaded installer older than this is fetched again before an install.
pub const REFRESH_AFTER: Duration = Duration::from_secs(24 * 3600);

/// Who "uploaded" an installer that an install downloaded by itself.
pub const DOWNLOADED_BY: &str = "testlab";

/// Windows Installer packages are OLE compound files.
const MSI_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Check the first bytes of an installer are what `os` expects, so a saved web page (or a
/// truncated download) is caught here rather than as a confusing msiexec error.
pub fn check_kind(os: &OsFamily, file_name: &str, head: &[u8]) -> LabResult<()> {
    let (ok, want) = match os {
        OsFamily::Windows => (
            head.starts_with(&MSI_MAGIC),
            "a Windows Installer package (.msi), e.g. agentmanagersetup.msi",
        ),
        // Linux: ControlUp's install script, a binary, or a .deb.
        OsFamily::Linux => (
            head.starts_with(b"#!") || head.starts_with(b"\x7fELF") || head.starts_with(b"!<arch>"),
            "ControlUp's Linux install script (sip-install-v2.sh) or a .deb",
        ),
        OsFamily::MacOs => (
            head.starts_with(b"xar!"),
            "a macOS installer package (.pkg)",
        ),
        OsFamily::ChromeOs => (true, ""),
    };
    if ok {
        return Ok(());
    }
    let looks_html = {
        let t = String::from_utf8_lossy(&head[..head.len().min(64)]).to_ascii_lowercase();
        t.trim_start().starts_with("<!doctype") || t.trim_start().starts_with("<html")
    };
    Err(LabError::invalid(
        format!(
            "{file_name} isn't {want}{}",
            if looks_html { " (it's a web page)" } else { "" }
        ),
        Some(&format!(
            "Use the installer file itself for {}; download it again if it may be damaged.",
            os_label(os)
        )),
    ))
}

/// A safe local file name from the last part of a download address
/// (`ControlUp%20Agent%20Manager.pkg` → `ControlUp-Agent-Manager.pkg`).
pub fn file_name_from_url(url: &str, os: &OsFamily) -> String {
    let fallback = match os {
        OsFamily::Windows => "agentmanagersetup.msi",
        OsFamily::Linux => "sip-install-v2.sh",
        OsFamily::MacOs => "ControlUp-Agent-Manager.pkg",
        OsFamily::ChromeOs => "installer",
    };
    let last = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.path_segments()?.next_back().map(str::to_owned))
        .unwrap_or_default();
    let mut bytes = Vec::new();
    let raw = last.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let Some(b) = std::str::from_utf8(&raw[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            bytes.push(b);
            i += 3;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    let name: String = String::from_utf8_lossy(&bytes)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    validate_file_name(&name).unwrap_or_else(|_| fallback.to_owned())
}

/// Does an install need to (re)download first?
pub fn needs_download(method: &AgentOsMethod, dir: &Path) -> bool {
    if method.source != InstallerSource::Download {
        return false;
    }
    let Some(i) = &method.installer else {
        return true;
    };
    if i.source_url.as_deref() != Some(method.download_url.as_str())
        || !dir.join(&i.file_name).is_file()
    {
        return true;
    }
    let age = db::now() - i.uploaded_at;
    age.whole_seconds() < 0 || age.whole_seconds() as u64 >= REFRESH_AFTER.as_secs()
}

fn net_err(url: &str, e: impl std::fmt::Display) -> LabError {
    LabError::backend(
        format!("Couldn't download the agent installer from {url}: {e}"),
        Some(
            "Check the Testlab host can reach the internet (and the address is right), or upload the installer on the Agent profiles page instead.",
        ),
    )
}

/// Download the installer for `os` from `url` into the profile (replacing the one there),
/// check it, and record its size, sha256 and date. Returns the updated profile.
pub async fn download(
    db: &Db,
    data_dir: &Path,
    profile: Uuid,
    os: &OsFamily,
    url: &str,
    by: &str,
) -> LabResult<(ProfileRecord, InstallerFile)> {
    let client = crate::images::download::client()?;
    let file_name = file_name_from_url(url, os);
    let dir = installer_dir(data_dir, profile, os);
    tokio::fs::create_dir_all(&dir).await.map_err(internal)?;
    let part = dir.join(format!(".download-{}", Uuid::new_v4()));
    let res = async {
        let mut resp = client
            .get(url)
            .timeout(Duration::from_secs(30 * 60))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| net_err(url, e))?;
        if resp
            .content_length()
            .is_some_and(|l| l > MAX_INSTALLER_BYTES)
        {
            return Err(net_err(url, "the file is over 2 GiB"));
        }
        let mut f = tokio::fs::File::create(&part).await.map_err(internal)?;
        let mut hash = Sha256::new();
        let mut head: Vec<u8> = Vec::with_capacity(64);
        let mut size: u64 = 0;
        while let Some(chunk) = resp.chunk().await.map_err(|e| net_err(url, e))? {
            size += chunk.len() as u64;
            if size > MAX_INSTALLER_BYTES {
                return Err(net_err(url, "the file is over 2 GiB"));
            }
            if head.len() < 64 {
                let take = (64 - head.len()).min(chunk.len());
                head.extend_from_slice(&chunk[..take]);
            }
            hash.update(&chunk);
            f.write_all(&chunk).await.map_err(internal)?;
        }
        f.sync_all().await.map_err(internal)?;
        if size == 0 {
            return Err(net_err(url, "the server sent an empty file"));
        }
        check_kind(os, &file_name, &head)?;
        Ok((size, hex::encode(hash.finalize())))
    }
    .await;
    let (size, sha256) = match res {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e);
        }
    };
    store(
        db,
        &dir,
        profile,
        os,
        &part,
        InstallerFile {
            file_name,
            size_bytes: size,
            sha256,
            uploaded_at: db::now(),
            uploaded_by: by.to_owned(),
            source_url: Some(url.to_owned()),
        },
    )
    .await
}

/// Move a finished file (`part`, in `dir`) into place as the profile's installer for `os`,
/// removing the old one if it had another name.
pub async fn store(
    db: &Db,
    dir: &Path,
    profile: Uuid,
    os: &OsFamily,
    part: &Path,
    file: InstallerFile,
) -> LabResult<(ProfileRecord, InstallerFile)> {
    let source = if file.source_url.is_some() {
        InstallerSource::Download
    } else {
        InstallerSource::Upload
    };
    let old = super::require_profile(db, profile)
        .await
        .map(|p| super::method_for(&p.methods, os).installer.clone())
        .inspect_err(|_| {
            let _ = std::fs::remove_file(part);
        })?;
    tokio::fs::rename(part, dir.join(&file.file_name))
        .await
        .map_err(internal)?;
    if let Some(o) = old
        && o.file_name != file.file_name
    {
        let _ = tokio::fs::remove_file(dir.join(&o.file_name)).await;
    }
    let p = set_installer(db, profile, os, file.clone(), source).await?;
    Ok((p, file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        let mut msi = MSI_MAGIC.to_vec();
        msi.extend_from_slice(b"rest");
        assert!(check_kind(&OsFamily::Windows, "a.msi", &msi).is_ok());
        let e = check_kind(&OsFamily::Windows, "a.msi", b"<!DOCTYPE html><html>").unwrap_err();
        assert!(e.to_string().contains("web page"), "{e}");
        assert!(check_kind(&OsFamily::Linux, "s.sh", b"#!/bin/bash\n").is_ok());
        assert!(check_kind(&OsFamily::MacOs, "a.pkg", b"xar!\0\x1c").is_ok());
        assert!(check_kind(&OsFamily::MacOs, "a.pkg", b"PK\x03\x04").is_err());
    }

    #[test]
    fn names_from_urls() {
        assert_eq!(
            file_name_from_url(super::super::WINDOWS_DOWNLOAD_URL, &OsFamily::Windows),
            "agentmanagersetup.msi"
        );
        assert_eq!(
            file_name_from_url(super::super::MAC_DOWNLOAD_URL, &OsFamily::MacOs),
            "ControlUp-Agent-Manager.pkg"
        );
        assert_eq!(
            file_name_from_url("https://example.com/", &OsFamily::Windows),
            "agentmanagersetup.msi"
        );
        assert_eq!(
            file_name_from_url("https://example.com/x/..%2F..%2Fetc", &OsFamily::Linux),
            "sip-install-v2.sh"
        );
    }
}
