//! Parsing macOS `pkgutil` / `launchctl` status output into the shared [`Status`] model.

use std::collections::HashSet;

use super::DEFAULT_PRODUCT;
use crate::agent::windows::{Product, Service, Status};

/// One macOS installer package receipt from `pkgutil --pkgs` / `pkgutil --pkg-info`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MacPackage {
    pub id: String,
    pub version: String,
}

/// One macOS `launchd` daemon from `launchctl list` / `/Library/LaunchDaemons/*`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchDaemon {
    pub label: String,
    /// `"Running"` or `"Stopped"`.
    pub status: String,
    pub plist: Option<String>,
}

/// What [`super::status_script`] found on a macOS guest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MacOsStatus {
    pub os: Option<String>,
    pub packages: Vec<MacPackage>,
    pub daemons: Vec<LaunchDaemon>,
    pub paths: Vec<String>,
}

/// Package identifiers we will pass to `pkgutil --forget` as positional arguments.
pub fn is_pkg_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 160
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
}

fn friendly_daemon_name(label: &str) -> String {
    let lower = label.to_ascii_lowercase();
    if lower.contains("manager") {
        "ControlUp Agent Manager".to_owned()
    } else if lower.contains("controlup") || lower.contains("avacee") || lower.contains("sip") {
        "ControlUp Edge DX Agent".to_owned()
    } else {
        label.to_owned()
    }
}

fn friendly_pkg_name(id: &str) -> String {
    let lower = id.to_ascii_lowercase();
    if lower.contains("manager") {
        "ControlUp Agent Manager".to_owned()
    } else if lower.contains("controlup") || lower.contains("avacee") || lower.contains("sip") {
        "ControlUp Edge DX Agent".to_owned()
    } else {
        id.to_owned()
    }
}

impl MacOsStatus {
    pub fn parse(stdout: &str) -> Option<Self> {
        if !stdout.lines().any(|l| l.trim_end() == "end") {
            return None;
        }
        let mut s = Self::default();
        let mut seen_pkgs = HashSet::new();
        let mut seen_daemons = HashSet::new();
        for line in stdout.lines() {
            let f: Vec<&str> = line.trim_end_matches('\r').split('\t').collect();
            match f.first().copied() {
                Some("os") if f.len() >= 2 => {
                    let os = f[1].trim();
                    if !os.is_empty() {
                        s.os = Some(os.to_owned());
                    }
                }
                Some("pkg") if f.len() >= 2 => {
                    let id = f[1].trim();
                    if !is_pkg_id(id) || !seen_pkgs.insert(id.to_owned()) {
                        continue;
                    }
                    let version = f.get(2).copied().unwrap_or_default().trim().to_owned();
                    s.packages.push(MacPackage {
                        id: id.to_owned(),
                        version,
                    });
                }
                Some("daemon") if f.len() >= 3 => {
                    let label = f[1].trim();
                    let status = f[2].trim();
                    if label.is_empty() || !seen_daemons.insert(label.to_owned()) {
                        continue;
                    }
                    let plist = f
                        .get(3)
                        .copied()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_owned);
                    s.daemons.push(LaunchDaemon {
                        label: label.to_owned(),
                        status: if status.is_empty() {
                            "Unknown".to_owned()
                        } else {
                            status.to_owned()
                        },
                        plist,
                    });
                }
                Some("path") if f.len() >= 2 => {
                    let p = f[1].trim();
                    if !p.is_empty() {
                        s.paths.push(p.to_owned());
                    }
                }
                _ => {}
            }
        }
        Some(s)
    }

    pub fn installed(&self) -> bool {
        !self.packages.is_empty() || !self.daemons.is_empty() || !self.paths.is_empty()
    }

    /// Package IDs to forget, Agent Manager first (matching Windows/Linux uninstall order).
    pub fn packages_to_forget(&self) -> Vec<String> {
        let mut v: Vec<&MacPackage> = self.packages.iter().collect();
        v.sort_by_key(|p| !p.id.to_ascii_lowercase().contains("manager"));
        let mut ids: Vec<String> = v.into_iter().map(|p| p.id.clone()).collect();
        ids.dedup();
        ids
    }

    /// Convert to the shared [`Status`] representation used by `agent/jobs.rs` and `agent/logs.rs`.
    pub fn to_status(&self) -> Status {
        let primary = self
            .packages
            .iter()
            .find(|p| !p.id.to_ascii_lowercase().contains("manager"))
            .or_else(|| self.packages.first());
        let (product, version, product_code) = match primary {
            Some(p) => (
                Some(friendly_pkg_name(&p.id)),
                (!p.version.is_empty()).then(|| p.version.clone()),
                Some(p.id.clone()),
            ),
            None if self.installed() => (Some(DEFAULT_PRODUCT.to_owned()), None, None),
            None => (None, None, None),
        };
        Status {
            product,
            version,
            product_code,
            products: self
                .packages
                .iter()
                .map(|p| Product {
                    name: Some(friendly_pkg_name(&p.id)),
                    version: (!p.version.is_empty()).then(|| p.version.clone()),
                    code: Some(p.id.clone()),
                })
                .collect(),
            services: self
                .daemons
                .iter()
                .map(|d| Service {
                    name: d.label.clone(),
                    display: friendly_daemon_name(&d.label),
                    status: d.status.clone(),
                })
                .collect(),
        }
    }
}
