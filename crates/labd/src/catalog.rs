//! The OS catalog (`catalog.toml`, embedded at build time): what can be created, where its
//! installer or image comes from, and how it is installed.

use std::sync::OnceLock;

use lab_core::{LabError, LabResult, OsFamily, Resources};
use serde::Deserialize;

pub const CATALOG_TOML: &str = include_str!("../catalog.toml");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub os: Vec<OsEntry>,
    #[serde(default)]
    pub media: Vec<MediaEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMethod {
    Autounattend,
    CloudInit,
    /// A golden built by booting another entry's cloud image with a build seed.
    CloudBuild,
    /// Remote Apple Silicon Mac node cloning a Tart OCI base image.
    Tart,
    Manual,
}

/// What a `cloud_build` installs on the cloud image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudBuildKind {
    /// Ubuntu's GNOME desktop (`ubuntu-desktop-minimal`), signed in automatically.
    Desktop,
}

/// Where the installer/image file comes from.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// `iso`: an admin must provide (register) the file; there's no stable download.
    #[serde(default)]
    pub provide: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
    /// Web page where an admin downloads it by hand (shown on the Images screen).
    #[serde(default)]
    pub page: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    /// File name to save the download as (and its name in the `sha256_url` list).
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    /// A `SHA256SUMS`-style list (`<hex>  [*]<file>` per line).
    #[serde(default)]
    pub sha256_url: Option<String>,
    /// OCI image reference pulled/cloned by Tart on a remote Mac node.
    #[serde(default)]
    pub oci: Option<String>,
}

impl Source {
    pub fn downloadable(&self) -> bool {
        self.url.is_some()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsSettings {
    /// Edition to install: the image's NAME inside `sources/install.wim` (or `.esd`).
    pub image_name: String,
    /// Setup key for that edition (Microsoft's public generic or KMS client key: installs
    /// without activating). None for evaluation media, which installs without a key (and
    /// refuses one that doesn't match).
    #[serde(default)]
    pub product_key: Option<String>,
    #[serde(default = "default_locale")]
    pub locale: String,
    /// Folder of the virtio-win drivers for this Windows version (`w10`, `w11`, `2k22`,
    /// `2k25`: `viostor\<drivers>\amd64` on the virtio-win disc).
    #[serde(default = "default_drivers")]
    pub drivers: String,
    /// Windows Server: OOBE needs the built-in Administrator's password, which clones get
    /// set to the machine's password.
    #[serde(default)]
    pub server: bool,
}

fn default_locale() -> String {
    "en-US".into()
}

fn default_drivers() -> String {
    "w11".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OsEntry {
    pub id: String,
    pub os: OsFamily,
    pub name: String,
    #[serde(default)]
    pub variant: String,
    #[serde(default)]
    pub description: String,
    pub install: InstallMethod,
    #[serde(default)]
    pub source: Source,
    #[serde(default)]
    pub windows: Option<WindowsSettings>,
    #[serde(default)]
    pub needs: Vec<String>,
    pub min: Resources,
    pub minutes: u32,
    #[serde(default)]
    pub build_minutes: Option<u32>,
    #[serde(default)]
    pub unavailable: Option<String>,
    /// `cloud_build` only: what the build installs.
    #[serde(default)]
    pub build: Option<CloudBuildKind>,
}

impl OsEntry {
    /// Linux cloud images are cloned directly: the verified download *is* the golden image.
    pub fn download_is_golden(&self) -> bool {
        self.install == InstallMethod::CloudInit
    }

    /// Linux desktop images (GDM + GNOME Shell) boot a graphical session on top of the OS.
    pub fn is_linux_desktop(&self) -> bool {
        self.os == OsFamily::Linux && self.build == Some(CloudBuildKind::Desktop)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub source: Source,
}

/// A catalog id resolved to what it describes.
#[derive(Debug, Clone, Copy)]
pub enum Entry<'a> {
    Os(&'a OsEntry),
    Media(&'a MediaEntry),
}

impl<'a> Entry<'a> {
    pub fn id(&self) -> &'a str {
        match self {
            Entry::Os(o) => &o.id,
            Entry::Media(m) => &m.id,
        }
    }
    pub fn name(&self) -> &'a str {
        match self {
            Entry::Os(o) => &o.name,
            Entry::Media(m) => &m.name,
        }
    }
    pub fn source(&self) -> &'a Source {
        match self {
            Entry::Os(o) => &o.source,
            Entry::Media(m) => &m.source,
        }
    }
}

impl Catalog {
    pub fn parse(toml_str: &str) -> LabResult<Self> {
        let c: Self = toml::from_str(toml_str).map_err(|e| {
            LabError::invalid(
                format!("the OS catalog is not valid: {e}"),
                Some("Fix catalog.toml (see the comments at its top) and rebuild labd."),
            )
        })?;
        c.validate()?;
        Ok(c)
    }

    /// The catalog built into this labd.
    pub fn embedded() -> &'static Self {
        static C: OnceLock<Catalog> = OnceLock::new();
        C.get_or_init(|| Self::parse(CATALOG_TOML).expect("embedded catalog.toml is valid"))
    }

    fn validate(&self) -> LabResult<()> {
        let mut seen = std::collections::HashSet::new();
        let ids = self
            .os
            .iter()
            .map(|o| o.id.as_str())
            .chain(self.media.iter().map(|m| m.id.as_str()));
        for id in ids {
            let ok = !id.is_empty()
                && id.len() <= 64
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
            if !ok || !seen.insert(id) {
                return Err(LabError::invalid(
                    format!("catalog id \"{id}\" is invalid or used twice"),
                    Some("Ids use letters, digits, '.', '_' and '-' and must be unique."),
                ));
            }
        }
        for o in &self.os {
            for n in &o.needs {
                if self.entry(n).is_none() {
                    return Err(LabError::invalid(
                        format!("catalog entry {} needs unknown id {n}", o.id),
                        None,
                    ));
                }
            }
            if o.install == InstallMethod::Autounattend && o.windows.is_none() {
                return Err(LabError::invalid(
                    format!(
                        "catalog entry {} (autounattend) has no `windows:` settings",
                        o.id
                    ),
                    None,
                ));
            }
            if o.install == InstallMethod::CloudBuild {
                let base: Vec<&OsEntry> = o
                    .needs
                    .iter()
                    .filter_map(|n| self.os_entry(n))
                    .filter(|b| b.install == InstallMethod::CloudInit && b.os == o.os)
                    .collect();
                if base.len() != 1 || o.needs.len() != 1 || o.build.is_none() {
                    return Err(LabError::invalid(
                        format!(
                            "catalog entry {} (cloud_build) needs exactly one cloud_init entry of the same OS under `needs`, and `build:`",
                            o.id
                        ),
                        None,
                    ));
                }
            }
            if let Some(w) = &o.windows {
                let ok = !w.drivers.is_empty()
                    && w.drivers
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '.');
                let key_ok = w.product_key.as_deref().is_none_or(|k| {
                    k.len() == 29
                        && k.split('-').count() == 5
                        && k.split('-')
                            .all(|g| g.len() == 5 && g.chars().all(|c| c.is_ascii_alphanumeric()))
                });
                if !ok || !key_ok || w.image_name.trim().is_empty() {
                    return Err(LabError::invalid(
                        format!(
                            "catalog entry {} has invalid `windows:` settings (image_name, product_key XXXXX-XXXXX-XXXXX-XXXXX-XXXXX, drivers)",
                            o.id
                        ),
                        None,
                    ));
                }
            }
            if o.install == InstallMethod::CloudInit && !o.source.downloadable() {
                return Err(LabError::invalid(
                    format!("catalog entry {} (cloud_init) has no download url", o.id),
                    None,
                ));
            }
            if o.install == InstallMethod::Tart
                && o.source.oci.as_deref().is_none_or(|s| s.trim().is_empty())
            {
                return Err(LabError::invalid(
                    format!(
                        "catalog entry {} (tart) has no `source.oci` image reference",
                        o.id
                    ),
                    None,
                ));
            }
        }
        for s in self
            .os
            .iter()
            .map(|o| &o.source)
            .chain(self.media.iter().map(|m| &m.source))
        {
            if s.url.is_some() && s.file.is_none() {
                return Err(LabError::invalid(
                    "every catalog download needs a `file` name",
                    None,
                ));
            }
            if let Some(f) = &s.file
                && (f.contains('/') || f.starts_with('.') || f.is_empty())
            {
                return Err(LabError::invalid(
                    format!("catalog file name {f:?} must be a plain file name"),
                    None,
                ));
            }
        }
        Ok(())
    }

    pub fn os_entry(&self, id: &str) -> Option<&OsEntry> {
        self.os.iter().find(|o| o.id == id)
    }

    pub fn entry(&self, id: &str) -> Option<Entry<'_>> {
        self.os_entry(id)
            .map(Entry::Os)
            .or_else(|| self.media.iter().find(|m| m.id == id).map(Entry::Media))
    }

    pub fn require(&self, id: &str) -> LabResult<Entry<'_>> {
        self.entry(id).ok_or_else(|| {
            LabError::invalid(
                format!("\"{id}\" isn't in the OS catalog"),
                Some("List available catalog entries to see valid IDs."),
            )
        })
    }
}

/// Parse a `SHA256SUMS` list and find `file`'s hash.
pub fn find_checksum(list: &str, file: &str) -> Option<String> {
    list.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == file && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_is_valid() {
        let c = Catalog::embedded();
        let win = c.os_entry("win11-24h2").unwrap();
        assert_eq!(win.os, OsFamily::Windows);
        assert_eq!(win.install, InstallMethod::Autounattend);
        assert_eq!(win.needs, vec!["virtio-win".to_owned()]);
        assert!(win.source.provide.is_some() && !win.source.downloadable());
        let ubu = c.os_entry("ubuntu-24.04-server").unwrap();
        assert!(ubu.download_is_golden());
        assert!(ubu.source.sha256_url.is_some());
        assert!(matches!(c.entry("virtio-win"), Some(Entry::Media(_))));
        // Ubuntu Desktop is built on the Ubuntu Server cloud image.
        let desk = c.os_entry("ubuntu-24.04-desktop").unwrap();
        assert_eq!(desk.install, InstallMethod::CloudBuild);
        assert_eq!(desk.build, Some(CloudBuildKind::Desktop));
        assert_eq!(desk.needs, vec!["ubuntu-24.04-server".to_owned()]);
        assert!(desk.unavailable.is_none());
        assert!(desk.min.memory_mib >= 4096);
        // Same ids the web UI's static list uses.
        assert!(c.os_entry("fedora-45-workstation").is_none());
        assert!(c.os_entry("macos-15").is_none());
        let mac = c.os_entry("macos-26").unwrap();
        assert_eq!(mac.os, OsFamily::MacOs);
        assert_eq!(mac.install, InstallMethod::Tart);
        assert_eq!(mac.variant, "Tahoe (Apple Silicon)");
        assert!(mac.unavailable.is_none());
        assert_eq!(
            mac.source.oci.as_deref(),
            Some("ghcr.io/cirruslabs/macos-tahoe-base:latest")
        );
        assert_eq!(
            mac.min,
            Resources {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 50,
            }
        );
        // Additional Windows editions built with the same autounattend flow as Windows 11.
        for (id, drivers, key, server) in [
            ("win11-24h2", "w11", true, false),
            ("win10-22h2", "w10", true, false),
            ("winsrv-2025", "2k25", false, true),
            ("winsrv-2022", "2k22", false, true),
        ] {
            let o = c.os_entry(id).unwrap();
            assert_eq!(o.install, InstallMethod::Autounattend, "{id}");
            assert!(o.unavailable.is_none(), "{id}");
            assert!(o.source.page.is_some() && o.source.hint.is_some(), "{id}");
            assert_eq!(o.needs, ["virtio-win"], "{id}");
            // Clones can't be smaller than the 64 GB build disk.
            assert!(o.min.disk_gib >= 64 && o.min.memory_mib >= 4096, "{id}");
            let w = o.windows.as_ref().unwrap();
            assert_eq!(w.drivers, drivers);
            assert_eq!(w.product_key.is_some(), key, "{id}");
            assert_eq!(w.server, server, "{id}");
        }
        let srv = c.os_entry("winsrv-2025").unwrap();
        assert_eq!(
            srv.windows.as_ref().unwrap().image_name,
            "Windows Server 2025 SERVERDATACENTER"
        );
    }

    #[test]
    fn windows_settings_are_checked() {
        let entry = |w: &str| {
            format!(
                "[[os]]\nid = \"w\"\nos = \"windows\"\nname = \"W\"\ninstall = \"autounattend\"\nwindows = {w}\nmin = {{ vcpus = 1, memory_mib = 512, disk_gib = 8 }}\nminutes = 1\n"
            )
        };
        assert!(Catalog::parse(&entry("{ image_name = \"Windows 10 Pro\" }")).is_ok());
        let ok = "{ image_name = \"Windows 10 Pro\", product_key = \"VK7JG-NPHTM-C97JM-9MPGT-3V66T\", drivers = \"w10\" }";
        assert!(Catalog::parse(&entry(ok)).is_ok());
        assert!(Catalog::parse(&entry("{ image_name = \"X\", product_key = \"ABC\" }")).is_err());
        assert!(Catalog::parse(&entry("{ image_name = \"X\", drivers = \"../w11\" }")).is_err());
        assert!(Catalog::parse(&entry("{ image_name = \" \" }")).is_err());
    }

    #[test]
    fn rejects_bad_catalogs() {
        let dup = "\
[[os]]
id = \"a\"
os = \"linux\"
name = \"A\"
install = \"manual\"
min = { vcpus = 1, memory_mib = 512, disk_gib = 8 }
minutes = 1

[[os]]
id = \"a\"
os = \"linux\"
name = \"B\"
install = \"manual\"
min = { vcpus = 1, memory_mib = 512, disk_gib = 8 }
minutes = 1
";
        assert!(Catalog::parse(dup).is_err());
        let needs = "\
[[os]]
id = \"a\"
os = \"linux\"
name = \"A\"
install = \"manual\"
needs = [\"nope\"]
min = { vcpus = 1, memory_mib = 512, disk_gib = 8 }
minutes = 1
";
        assert!(Catalog::parse(needs).is_err());
        // cloud_build needs exactly one cloud_init entry to build on, and what to build.
        let srv = "\
[[os]]
id = \"s\"
os = \"linux\"
name = \"S\"
install = \"cloud_init\"
source = { url = \"https://x/s.img\", file = \"s.img\" }
min = { vcpus = 1, memory_mib = 512, disk_gib = 8 }
minutes = 1
";
        let ok = format!(
            "{srv}
[[os]]
id = \"d\"
os = \"linux\"
name = \"D\"
install = \"cloud_build\"
build = \"desktop\"
needs = [\"s\"]
min = {{ vcpus = 1, memory_mib = 512, disk_gib = 8 }}
minutes = 1
"
        );
        assert!(
            Catalog::parse(&ok).is_ok(),
            "{:?}",
            Catalog::parse(&ok).err()
        );
        for bad in [
            ok.replace("needs = [\"s\"]", "needs = []"),
            ok.replace("build = \"desktop\"\n", ""),
            ok.replace("needs = [\"s\"]", "needs = [\"d\"]"),
        ] {
            assert!(Catalog::parse(&bad).is_err(), "{bad}");
        }
        let path = "\
os = []
[[media]]
id = \"m\"
name = \"M\"
source = { url = \"https://x/y\", file = \"../etc/passwd\" }
";
        assert!(Catalog::parse(path).is_err());
        assert!(Catalog::parse("os = [").is_err());
        let bad_tart = "\
[[os]]
id = \"macos-26\"
os = \"mac_os\"
name = \"macOS 26\"
install = \"tart\"
min = { vcpus = 4, memory_mib = 8192, disk_gib = 50 }
minutes = 2
";
        assert!(Catalog::parse(bad_tart).is_err());
    }

    #[test]
    fn checksum_lists() {
        let list = "\
0000000000000000000000000000000000000000000000000000000000000000 *other.img
ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789 *ubuntu.img
";
        assert_eq!(
            find_checksum(list, "ubuntu.img").as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        assert_eq!(find_checksum(list, "missing.img"), None);
        assert_eq!(find_checksum("short *ubuntu.img", "ubuntu.img"), None);
    }
}
