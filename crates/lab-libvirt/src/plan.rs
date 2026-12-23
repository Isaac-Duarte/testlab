//! Turn a [`CreateSpec`] into a [`DomainPlan`]: the per-OS template decisions.

use std::path::{Path, PathBuf};

use lab_core::{CreateSpec, LabError, LabResult, OsFamily};

use crate::battery::BatteryAttachment;
use crate::firmware::{Firmware, FirmwareSet};
use crate::thermal::ThermalBmcAttachment;
use crate::xml::{DomainPlan, TestlabMeta};

pub const DISK_FILE: &str = "disk0.qcow2";
pub const NVRAM_FILE: &str = "VARS.qcow2";

pub struct PlanInputs<'a> {
    pub spec: &'a CreateSpec,
    pub network: String,
    pub firmware: &'a FirmwareSet,
    pub machine_dir: &'a Path,
    pub created: String,
    pub uuid: uuid::Uuid,
    pub console_password: String,
    /// Canonical base image path, if linked-cloning.
    pub base_image: Option<PathBuf>,
    pub install_media: Vec<PathBuf>,
    /// The labd instance id stamped into the domain's Testlab metadata.
    pub instance: String,
    /// Optional loopback TCP BMC attachment for Testlab's virtual thermal IPMI sensors.
    pub thermal_bmc: Option<ThermalBmcAttachment>,
    /// Optional loopback TCP UART attachment for Testlab's virtual ACPI battery & AC adapter.
    pub battery: Option<BatteryAttachment>,
}

const FIRMWARE_HINT: &str = "Install the UEFI firmware package (Arch: `pacman -S edk2-ovmf`, \
    Debian/Ubuntu: `apt install ovmf`) and restart labd.";

fn need(fw: Option<&Firmware>, what: &str) -> LabResult<Firmware> {
    fw.cloned().ok_or_else(|| {
        LabError::backend(
            format!("no {what} UEFI firmware found in /usr/share/qemu/firmware"),
            Some(FIRMWARE_HINT),
        )
    })
}

pub fn macos_unsupported() -> LabError {
    LabError::unsupported("creating a macOS VM on the KVM host (macOS runs on the Tart node)")
}

pub fn plan(i: PlanInputs<'_>) -> LabResult<DomainPlan> {
    let spec = i.spec;
    let r = &spec.resources;
    if r.vcpus == 0 || r.memory_mib < 256 {
        return Err(LabError::invalid(
            "a machine needs at least 1 vCPU and 256 MiB of memory",
            Some("Pick a size preset, or raise the CPU / memory values."),
        ));
    }
    if spec.base_image.is_none() && r.disk_gib == 0 {
        return Err(LabError::invalid(
            "disk size must be at least 1 GiB",
            Some("Pick a size preset or enter a disk size."),
        ));
    }
    if spec.os == OsFamily::MacOs {
        return Err(macos_unsupported());
    }
    let hyperv = spec.os == OsFamily::Windows;
    let secure_boot = spec.hardware.secure_boot.unwrap_or(hyperv);
    let tpm = spec.hardware.tpm.unwrap_or(hyperv);
    let disk_bus = spec.hardware.disk_bus;
    let firmware = if secure_boot {
        need(i.firmware.secure.as_ref(), "Secure Boot")?
    } else {
        need(i.firmware.uefi.as_ref(), "plain")?
    };
    Ok(DomainPlan {
        name: spec.backend_name.clone(),
        uuid: i.uuid,
        title: format!("Testlab: {}", spec.os_variant),
        description: format!(
            "Created by Testlab ({}). Manage it from the Testlab portal; hand edits may be lost.",
            spec.os_variant
        ),
        vcpus: r.vcpus,
        memory_mib: r.memory_mib,
        disk_path: i.machine_dir.join(DISK_FILE),
        disk_bus,
        boot_from_cdrom: i.base_image.is_none() && !i.install_media.is_empty(),
        cdroms: i.install_media,
        network: i.network,
        firmware,
        nvram_path: i.machine_dir.join(NVRAM_FILE),
        tpm,
        hyperv,
        console_password: i.console_password,
        thermal_bmc: i.thermal_bmc,
        battery: i.battery,
        meta: TestlabMeta {
            os: spec.os,
            variant: spec.os_variant.clone(),
            base: i.base_image.map(|b| b.to_string_lossy().into_owned()),
            created: i.created,
            instance: i.instance,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::parse_domain;
    use crate::xml::render_domain;
    use lab_core::{DiskBus, MachineHardwareConfig, Resources};
    use roxmltree::{Document, Node};

    fn fwset() -> FirmwareSet {
        FirmwareSet {
            uefi: Some(Firmware {
                code: "/fw/OVMF_CODE.4m.fd".into(),
                code_format: "raw".into(),
                vars_template: "/fw/OVMF_VARS.4m.fd".into(),
                vars_format: "raw".into(),
                secure_boot: false,
                enrolled_keys: false,
                generated_keys: false,
            }),
            secure: Some(Firmware {
                code: "/fw/OVMF_CODE.secboot.4m.fd".into(),
                code_format: "raw".into(),
                vars_template: "/fw/OVMF_VARS.ms.fd".into(),
                vars_format: "raw".into(),
                secure_boot: true,
                enrolled_keys: true,
                generated_keys: false,
            }),
        }
    }

    fn spec(os: OsFamily, base: bool) -> CreateSpec {
        CreateSpec {
            backend_name: "tl-alice-box-3f2a".into(),
            os,
            os_variant: "test-variant".into(),
            resources: Resources {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 80,
            },
            base_image: base.then(|| "/golden/base.qcow2".into()),
            install_media: vec!["/iso/os.iso".into(), "/iso/virtio-win.iso".into()],
            network: "default".into(),
            hardware: MachineHardwareConfig::default(),
        }
    }

    fn render(s: &CreateSpec) -> String {
        let p = plan(PlanInputs {
            spec: s,
            network: "default".into(),
            firmware: &fwset(),
            machine_dir: Path::new("/m/tl-alice-box-3f2a"),
            created: "2026-12-08T00:00:00Z".into(),
            uuid: uuid::Uuid::nil(),
            console_password: "pw<&>".into(),
            base_image: s.base_image.as_ref().map(PathBuf::from),
            install_media: s.install_media.iter().map(PathBuf::from).collect(),
            instance: "0f0e0d0c-test-inst".into(),
            thermal_bmc: None,
            battery: None,
        })
        .unwrap();
        render_domain(&p)
    }

    fn find<'a, 'i>(doc: &'a Document<'i>, path: &[&str]) -> Option<Node<'a, 'i>> {
        let mut cur = doc.root_element();
        for tag in path {
            cur = cur.children().find(|c| c.has_tag_name(*tag))?;
        }
        Some(cur)
    }

    fn all<'a, 'i>(doc: &'a Document<'i>, tag: &str) -> Vec<Node<'a, 'i>> {
        doc.descendants().filter(|n| n.has_tag_name(tag)).collect()
    }

    #[test]
    fn testlab_enrolled_keys_dont_ask_libvirt_for_them() {
        let mut fw = fwset();
        if let Some(s) = fw.secure.as_mut() {
            s.generated_keys = true;
            s.vars_template = "/data/firmware/OVMF_VARS.testlab-ms-v1.x.fd".into();
        }
        let s = spec(OsFamily::Windows, false);
        let p = plan(PlanInputs {
            spec: &s,
            network: "default".into(),
            firmware: &fw,
            machine_dir: Path::new("/m/tl-alice-box-3f2a"),
            created: "2026-12-08T00:00:00Z".into(),
            uuid: uuid::Uuid::nil(),
            console_password: "pw".into(),
            base_image: None,
            install_media: vec![],
            instance: "0f0e0d0c-test-inst".into(),
            thermal_bmc: None,
            battery: None,
        })
        .unwrap();
        let xml = render_domain(&p);
        assert!(
            xml.contains("<feature enabled='no' name='enrolled-keys'/>"),
            "{xml}"
        );
        assert!(xml.contains("<feature enabled='yes' name='secure-boot'/>"));
        assert_eq!(
            p.firmware.vars_template,
            Path::new("/data/firmware/OVMF_VARS.testlab-ms-v1.x.fd")
        );
    }

    #[test]
    fn windows_template() {
        let xml = render(&spec(OsFamily::Windows, false));
        let doc = Document::parse(&xml).expect("well-formed");
        let os = find(&doc, &["os"]).unwrap();
        assert_eq!(os.attribute("firmware"), Some("efi"));
        assert_eq!(
            find(&doc, &["os", "type"]).unwrap().attribute("machine"),
            Some("q35")
        );
        let feats: Vec<_> = all(&doc, "feature")
            .iter()
            .map(|f| {
                (
                    f.attribute("name").unwrap(),
                    f.attribute("enabled").unwrap(),
                )
            })
            .collect();
        assert!(feats.contains(&("secure-boot", "yes")));
        assert!(feats.contains(&("enrolled-keys", "yes")));
        let loader = find(&doc, &["os", "loader"]).unwrap();
        assert_eq!(loader.attribute("secure"), Some("yes"));
        assert_eq!(loader.text(), Some("/fw/OVMF_CODE.secboot.4m.fd"));
        let nvram = find(&doc, &["os", "nvram"]).unwrap();
        assert_eq!(nvram.attribute("format"), Some("qcow2"));
        assert_eq!(nvram.text(), Some("/m/tl-alice-box-3f2a/VARS.qcow2"));
        assert!(find(&doc, &["features", "smm"]).is_some());
        assert!(find(&doc, &["features", "hyperv", "synic"]).is_some());
        assert_eq!(
            find(&doc, &["cpu"]).unwrap().attribute("mode"),
            Some("host-passthrough")
        );
        let tpm = find(&doc, &["devices", "tpm"]).unwrap();
        assert_eq!(tpm.attribute("model"), Some("tpm-crb"));
        let be = tpm.children().find(|c| c.has_tag_name("backend")).unwrap();
        assert_eq!(be.attribute("type"), Some("emulator"));
        assert_eq!(be.attribute("version"), Some("2.0"));

        let disks = all(&doc, "disk");
        assert_eq!(disks.len(), 3);
        let drv = disks[0]
            .children()
            .find(|c| c.has_tag_name("driver"))
            .unwrap();
        assert_eq!(drv.attribute("cache"), Some("none"));
        assert_eq!(drv.attribute("discard"), Some("unmap"));
        let tgt = |d: &Node| {
            let t = d.children().find(|c| c.has_tag_name("target")).unwrap();
            (
                t.attribute("dev").unwrap().to_owned(),
                t.attribute("bus").unwrap().to_owned(),
            )
        };
        assert_eq!(tgt(&disks[0]), ("vda".into(), "virtio".into()));
        assert_eq!(tgt(&disks[1]), ("sda".into(), "sata".into()));
        assert_eq!(tgt(&disks[2]), ("sdb".into(), "sata".into()));
        assert_eq!(disks[1].attribute("device"), Some("cdrom"));
        // Fresh install: first ISO boots first, then the disk.
        let boot = |d: &Node| {
            d.children()
                .find(|c| c.has_tag_name("boot"))
                .and_then(|b| b.attribute("order"))
                .map(str::to_owned)
        };
        assert_eq!(boot(&disks[1]), Some("1".into()));
        assert_eq!(boot(&disks[0]), Some("2".into()));
        assert_eq!(boot(&disks[2]), None);

        let g = find(&doc, &["devices", "graphics"]).unwrap();
        assert_eq!(g.attribute("type"), Some("vnc"));
        assert_eq!(g.attribute("listen"), Some("127.0.0.1"));
        assert_eq!(g.attribute("autoport"), Some("yes"));
        assert_eq!(g.attribute("passwd"), Some("pw<&>"));
        assert_eq!(
            find(&doc, &["devices", "video", "model"])
                .unwrap()
                .attribute("type"),
            Some("virtio")
        );
        let ch = find(&doc, &["devices", "channel", "target"]).unwrap();
        assert_eq!(ch.attribute("name"), Some("org.qemu.guest_agent.0"));
        let balloon = find(&doc, &["devices", "memballoon"]).unwrap();
        assert_eq!(balloon.attribute("model"), Some("virtio"));
        let bstats = find(&doc, &["devices", "memballoon", "stats"]).unwrap();
        assert_eq!(bstats.attribute("period"), Some("5"));
        assert_eq!(
            find(&doc, &["devices", "interface", "model"])
                .unwrap()
                .attribute("type"),
            Some("virtio")
        );
        let clock = find(&doc, &["clock"]).unwrap();
        assert_eq!(clock.attribute("offset"), Some("utc"));
        let hv_timer = clock
            .children()
            .find(|c| c.has_tag_name("timer") && c.attribute("name") == Some("hypervclock"))
            .unwrap();
        assert_eq!(hv_timer.attribute("present"), Some("yes"));

        // Round-trip through our own parser: identifiable + inferred as Windows.
        let f = parse_domain(&xml).unwrap();
        assert_eq!(f.os_hint(), OsFamily::Windows);
        // The defining labd's instance id round-trips through metadata.
        assert_eq!(
            f.testlab.as_ref().unwrap().instance.as_deref(),
            Some("0f0e0d0c-test-inst")
        );
        assert_eq!(
            f.testlab.as_ref().unwrap().variant.as_deref(),
            Some("test-variant")
        );
        assert!(f.supports_internal_snapshots());
        assert_eq!(f.memory_mib, 8192);
        assert_eq!(f.vcpus, 4);
    }

    #[test]
    fn linux_template() {
        let xml = render(&spec(OsFamily::Linux, true));
        let doc = Document::parse(&xml).unwrap();
        let feats: Vec<_> = all(&doc, "feature")
            .iter()
            .map(|f| {
                (
                    f.attribute("name").unwrap(),
                    f.attribute("enabled").unwrap(),
                )
            })
            .collect();
        assert!(feats.contains(&("secure-boot", "no")));
        assert!(find(&doc, &["features", "hyperv"]).is_none());
        assert!(find(&doc, &["features", "smm"]).is_none());
        assert!(find(&doc, &["devices", "tpm"]).is_none());
        assert_eq!(
            find(&doc, &["os", "loader"]).unwrap().text(),
            Some("/fw/OVMF_CODE.4m.fd")
        );
        let g = all(&doc, "graphics");
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].attribute("type"), Some("vnc"));
        // Linked clone: disk boots first, ISOs have no boot entry.
        let disks = all(&doc, "disk");
        assert_eq!(
            disks[0]
                .children()
                .find(|c| c.has_tag_name("boot"))
                .unwrap()
                .attribute("order"),
            Some("1")
        );
        assert!(
            disks[1..]
                .iter()
                .all(|d| d.children().all(|c| !c.has_tag_name("boot")))
        );
        let clock = find(&doc, &["clock"]).unwrap();
        assert_eq!(clock.attribute("offset"), Some("utc"));
        assert!(
            clock
                .children()
                .all(|c| c.attribute("name") != Some("hypervclock"))
        );
        let f = parse_domain(&xml).unwrap();
        assert_eq!(f.os_hint(), OsFamily::Linux);
        assert_eq!(
            f.testlab.unwrap().base.as_deref(),
            Some("/golden/base.qcow2")
        );
    }

    #[test]
    fn macos_is_unsupported() {
        let s = spec(OsFamily::MacOs, false);
        let e = plan(PlanInputs {
            spec: &s,
            network: "default".into(),
            firmware: &fwset(),
            machine_dir: Path::new("/m/x"),
            created: String::new(),
            uuid: uuid::Uuid::nil(),
            console_password: String::new(),
            base_image: None,
            install_media: vec![],
            instance: String::new(),
            thermal_bmc: None,
            battery: None,
        })
        .unwrap_err();
        assert_eq!(e.code(), "unsupported");
    }

    #[test]
    fn missing_firmware_has_hint() {
        let s = spec(OsFamily::Windows, false);
        let e = plan(PlanInputs {
            spec: &s,
            network: "default".into(),
            firmware: &FirmwareSet::default(),
            machine_dir: Path::new("/m/x"),
            created: String::new(),
            uuid: uuid::Uuid::nil(),
            console_password: String::new(),
            base_image: None,
            install_media: vec![],
            instance: String::new(),
            thermal_bmc: None,
            battery: None,
        })
        .unwrap_err();
        assert!(e.hint().unwrap().contains("edk2-ovmf"));
    }

    #[test]
    fn hostile_values_are_escaped() {
        let mut s = spec(OsFamily::Linux, false);
        s.os_variant = "x'/><evil a='".into();
        s.install_media = vec!["/iso/a&b<c>.iso".into()];
        let xml = render(&s);
        let doc = Document::parse(&xml).expect("still well-formed");
        assert!(all(&doc, "evil").is_empty());
        let cd = all(&doc, "disk")[1]
            .children()
            .find(|c| c.has_tag_name("source"))
            .unwrap();
        assert_eq!(cd.attribute("file"), Some("/iso/a&b<c>.iso"));
        assert_eq!(
            find(&doc, &["title"]).unwrap().text(),
            Some("Testlab: x'/><evil a='")
        );
    }

    #[test]
    fn hardware_overrides_and_empty_cdrom_tray() {
        // 1. Windows ISO boot on SATA with Secure Boot & TPM enabled: disk=sda, cd0=sdb (boot 1), cd1=sdc.
        let mut win_sata = spec(OsFamily::Windows, false);
        win_sata.hardware = MachineHardwareConfig {
            disk_bus: DiskBus::Sata,
            secure_boot: Some(true),
            tpm: Some(true),
            thermal_sensors: None,
            battery: None,
        };
        let xml = render(&win_sata);
        let doc = Document::parse(&xml).unwrap();
        let disks = all(&doc, "disk");
        assert_eq!(disks.len(), 3);
        let tgt = |d: &Node| {
            let t = d.children().find(|c| c.has_tag_name("target")).unwrap();
            (
                t.attribute("dev").unwrap().to_owned(),
                t.attribute("bus").unwrap().to_owned(),
            )
        };
        let boot = |d: &Node| {
            d.children()
                .find(|c| c.has_tag_name("boot"))
                .and_then(|b| b.attribute("order"))
                .map(str::to_owned)
        };
        assert_eq!(tgt(&disks[0]), ("sda".into(), "sata".into()));
        assert_eq!(boot(&disks[0]), Some("2".into()));
        assert_eq!(tgt(&disks[1]), ("sdb".into(), "sata".into()));
        assert_eq!(boot(&disks[1]), Some("1".into()));
        assert_eq!(tgt(&disks[2]), ("sdc".into(), "sata".into()));
        assert_eq!(boot(&disks[2]), None);

        // 2. Windows with Secure Boot and TPM disabled: plain UEFI loader, no <smm>, no <tpm>, still Hyper-V.
        let mut win_no_sb = spec(OsFamily::Windows, true);
        win_no_sb.install_media.clear();
        win_no_sb.hardware = MachineHardwareConfig {
            disk_bus: DiskBus::Virtio,
            secure_boot: Some(false),
            tpm: Some(false),
            thermal_sensors: None,
            battery: None,
        };
        let xml2 = render(&win_no_sb);
        let doc2 = Document::parse(&xml2).unwrap();
        assert_eq!(
            find(&doc2, &["os", "loader"]).unwrap().text(),
            Some("/fw/OVMF_CODE.4m.fd")
        );
        assert!(find(&doc2, &["features", "smm"]).is_none());
        assert!(find(&doc2, &["devices", "tpm"]).is_none());
        assert!(find(&doc2, &["features", "hyperv"]).is_some());
        // Empty install_media still emits 1 empty SATA CD-ROM tray at sda.
        let disks2 = all(&doc2, "disk");
        assert_eq!(disks2.len(), 2);
        assert_eq!(tgt(&disks2[0]), ("vda".into(), "virtio".into()));
        assert_eq!(boot(&disks2[0]), Some("1".into()));
        assert_eq!(disks2[1].attribute("device"), Some("cdrom"));
        assert_eq!(tgt(&disks2[1]), ("sda".into(), "sata".into()));
        assert!(
            disks2[1]
                .children()
                .all(|c| !c.has_tag_name("source") && !c.has_tag_name("boot"))
        );

        // 3. Linux with Secure Boot + TPM + SATA and empty install_media -> empty tray at sdb.
        let mut linux_sata = spec(OsFamily::Linux, true);
        linux_sata.install_media.clear();
        linux_sata.hardware = MachineHardwareConfig {
            disk_bus: DiskBus::Sata,
            secure_boot: Some(true),
            tpm: Some(true),
            thermal_sensors: None,
            battery: None,
        };
        let xml3 = render(&linux_sata);
        let doc3 = Document::parse(&xml3).unwrap();
        assert_eq!(
            find(&doc3, &["os", "loader"]).unwrap().text(),
            Some("/fw/OVMF_CODE.secboot.4m.fd")
        );
        assert!(find(&doc3, &["features", "smm"]).is_some());
        assert!(find(&doc3, &["devices", "tpm"]).is_some());
        assert!(find(&doc3, &["features", "hyperv"]).is_none());
        let disks3 = all(&doc3, "disk");
        assert_eq!(disks3.len(), 2);
        assert_eq!(tgt(&disks3[0]), ("sda".into(), "sata".into()));
        assert_eq!(tgt(&disks3[1]), ("sdb".into(), "sata".into()));
        assert_eq!(disks3[1].attribute("device"), Some("cdrom"));
        assert!(disks3[1].children().all(|c| !c.has_tag_name("source")));
    }

    #[test]
    fn render_domain_merges_thermal_and_battery_into_single_qemu_commandline() {
        let s = spec(OsFamily::Windows, true);
        let p = plan(PlanInputs {
            spec: &s,
            network: "default".into(),
            firmware: &fwset(),
            machine_dir: Path::new("/m/tl-both"),
            created: "2026-12-08T00:00:00Z".into(),
            uuid: uuid::Uuid::nil(),
            console_password: "pw".into(),
            base_image: Some("/golden/base.qcow2".into()),
            install_media: vec![],
            instance: "inst-1".into(),
            thermal_bmc: Some(ThermalBmcAttachment {
                bmc_port: 43001,
                acpi_port: 43002,
                ssdt_path: PathBuf::from("/m/tl-both/thermal-ssdt.aml"),
                reconnect_ms: true,
            }),
            battery: Some(BatteryAttachment {
                acpi_port: 43003,
                ssdt_path: PathBuf::from("/m/tl-both/battery-ssdt.aml"),
                reconnect_ms: true,
            }),
        })
        .unwrap();
        let xml = render_domain(&p);
        Document::parse(&xml).expect("valid XML");
        assert!(xml.contains(crate::thermal::QEMU_NS));
        assert_eq!(xml.matches("<qemu:commandline>").count(), 1);
        assert_eq!(xml.matches("</qemu:commandline>").count(), 1);
        assert_eq!(crate::thermal::extract_bmc_port(&xml), Some(43001));
        assert_eq!(crate::thermal::extract_acpi_port(&xml), Some(43002));
        assert_eq!(crate::battery::extract_battery_port(&xml), Some(43003));
        assert!(xml.contains("thermal-ssdt.aml"));
        assert!(xml.contains("battery-ssdt.aml"));
    }
}
