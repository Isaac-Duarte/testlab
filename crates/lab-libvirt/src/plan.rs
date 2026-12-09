//! Turn a [`CreateSpec`] into a [`DomainPlan`]: the per-OS template decisions.

use std::path::{Path, PathBuf};

use lab_core::{CreateSpec, LabError, LabResult, OsFamily};

use crate::firmware::{Firmware, FirmwareSet};
use crate::xml::{DiskBus, DomainPlan, Graphics, TestlabMeta};

pub const DISK_FILE: &str = "disk0.qcow2";
pub const NVRAM_FILE: &str = "VARS.qcow2";

pub struct PlanInputs<'a> {
    pub spec: &'a CreateSpec,
    pub network: String,
    pub firmware: &'a FirmwareSet,
    pub machine_dir: &'a Path,
    pub render_node: Option<String>,
    pub created: String,
    pub uuid: uuid::Uuid,
    pub console_password: String,
    /// Canonical base image path, if linked-cloning.
    pub base_image: Option<PathBuf>,
    pub install_media: Vec<PathBuf>,
    /// The labd instance id stamped into the domain's Testlab metadata.
    pub instance: String,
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
    let gpu_graphics = Graphics::SpiceGl {
        render_node: i.render_node.clone(),
    };
    let (firmware, tpm, hyperv, disk_bus, graphics) = match spec.os {
        OsFamily::Windows => (
            need(i.firmware.secure.as_ref(), "Secure Boot")?,
            true,
            true,
            DiskBus::Virtio,
            Graphics::Vnc,
        ),
        OsFamily::Linux => (
            need(i.firmware.uefi.as_ref(), "plain")?,
            false,
            false,
            DiskBus::Virtio,
            if spec.gpu {
                gpu_graphics
            } else {
                Graphics::Vnc
            },
        ),
        // Same as the GPU Linux template; SATA disk + TPM mirror the working
        // hand-built `chromeos-flex` domain on the reference host.
        OsFamily::ChromeOs => (
            need(i.firmware.uefi.as_ref(), "plain")?,
            true,
            false,
            DiskBus::Sata,
            gpu_graphics,
        ),
        OsFamily::MacOs => return Err(macos_unsupported()),
    };
    let gpu = matches!(graphics, Graphics::SpiceGl { .. });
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
        graphics,
        tpm,
        hyperv,
        console_password: i.console_password,
        meta: TestlabMeta {
            os: spec.os,
            variant: spec.os_variant.clone(),
            base: i.base_image.map(|b| b.to_string_lossy().into_owned()),
            created: i.created,
            gpu,
            instance: i.instance,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::parse_domain;
    use crate::xml::render_domain;
    use lab_core::Resources;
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

    fn spec(os: OsFamily, gpu: bool, base: bool) -> CreateSpec {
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
            gpu,
        }
    }

    fn render(s: &CreateSpec) -> String {
        let p = plan(PlanInputs {
            spec: s,
            network: "default".into(),
            firmware: &fwset(),
            machine_dir: Path::new("/m/tl-alice-box-3f2a"),
            render_node: Some("/dev/dri/renderD128".into()),
            created: "2026-12-08T00:00:00Z".into(),
            uuid: uuid::Uuid::nil(),
            console_password: "pw<&>".into(),
            base_image: s.base_image.as_ref().map(PathBuf::from),
            install_media: s.install_media.iter().map(PathBuf::from).collect(),
            instance: "0f0e0d0c-test-inst".into(),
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
        let s = spec(OsFamily::Windows, false, false);
        let p = plan(PlanInputs {
            spec: &s,
            network: "default".into(),
            firmware: &fw,
            machine_dir: Path::new("/m/tl-alice-box-3f2a"),
            render_node: None,
            created: "2026-12-08T00:00:00Z".into(),
            uuid: uuid::Uuid::nil(),
            console_password: "pw".into(),
            base_image: None,
            install_media: vec![],
            instance: "0f0e0d0c-test-inst".into(),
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
        let xml = render(&spec(OsFamily::Windows, false, false));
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
        assert_eq!(
            find(&doc, &["devices", "interface", "model"])
                .unwrap()
                .attribute("type"),
            Some("virtio")
        );
        assert_eq!(
            find(&doc, &["clock"]).unwrap().attribute("offset"),
            Some("localtime")
        );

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
    fn linux_template_without_gpu() {
        let xml = render(&spec(OsFamily::Linux, false, true));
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
        let f = parse_domain(&xml).unwrap();
        assert_eq!(f.os_hint(), OsFamily::Linux);
        assert_eq!(
            f.testlab.unwrap().base.as_deref(),
            Some("/golden/base.qcow2")
        );
    }

    fn assert_gpu_graphics(doc: &Document) {
        let g = all(doc, "graphics");
        let spice = g
            .iter()
            .find(|n| n.attribute("type") == Some("spice"))
            .unwrap();
        assert_eq!(spice.attribute("listen"), Some("127.0.0.1"));
        assert_eq!(spice.attribute("autoport"), Some("yes"));
        let egl = g
            .iter()
            .find(|n| n.attribute("type") == Some("egl-headless"))
            .unwrap();
        let gl = egl.children().find(|c| c.has_tag_name("gl")).unwrap();
        assert_eq!(gl.attribute("rendernode"), Some("/dev/dri/renderD128"));
        let model = find(doc, &["devices", "video", "model"]).unwrap();
        assert_eq!(model.attribute("type"), Some("virtio"));
        assert_eq!(
            model
                .children()
                .find(|c| c.has_tag_name("acceleration"))
                .unwrap()
                .attribute("accel3d"),
            Some("yes")
        );
        assert!(
            all(doc, "target")
                .iter()
                .any(|t| t.attribute("name") == Some("com.redhat.spice.0"))
        );
        assert!(
            all(doc, "target")
                .iter()
                .any(|t| t.attribute("name") == Some("org.qemu.guest_agent.0"))
        );
    }

    #[test]
    fn linux_gpu_template() {
        let xml = render(&spec(OsFamily::Linux, true, true));
        let doc = Document::parse(&xml).unwrap();
        assert_gpu_graphics(&doc);
        assert!(xml.contains("gpu='yes'"));
    }

    #[test]
    fn chromeos_template_is_gpu_even_without_flag() {
        let xml = render(&spec(OsFamily::ChromeOs, false, false));
        let doc = Document::parse(&xml).unwrap();
        assert_gpu_graphics(&doc);
        let disk_target = all(&doc, "disk")[0]
            .children()
            .find(|c| c.has_tag_name("target"))
            .unwrap();
        assert_eq!(disk_target.attribute("bus"), Some("sata"));
        // ISOs follow the SATA system disk.
        let cd_target = all(&doc, "disk")[1]
            .children()
            .find(|c| c.has_tag_name("target"))
            .unwrap();
        assert_eq!(cd_target.attribute("dev"), Some("sdb"));
        assert!(find(&doc, &["devices", "tpm"]).is_some());
        assert_eq!(parse_domain(&xml).unwrap().os_hint(), OsFamily::ChromeOs);
    }

    #[test]
    fn macos_is_unsupported() {
        let s = spec(OsFamily::MacOs, false, false);
        let e = plan(PlanInputs {
            spec: &s,
            network: "default".into(),
            firmware: &fwset(),
            machine_dir: Path::new("/m/x"),
            render_node: None,
            created: String::new(),
            uuid: uuid::Uuid::nil(),
            console_password: String::new(),
            base_image: None,
            install_media: vec![],
            instance: String::new(),
        })
        .unwrap_err();
        assert_eq!(e.code(), "unsupported");
    }

    #[test]
    fn missing_firmware_has_hint() {
        let s = spec(OsFamily::Windows, false, false);
        let e = plan(PlanInputs {
            spec: &s,
            network: "default".into(),
            firmware: &FirmwareSet::default(),
            machine_dir: Path::new("/m/x"),
            render_node: None,
            created: String::new(),
            uuid: uuid::Uuid::nil(),
            console_password: String::new(),
            base_image: None,
            install_media: vec![],
            instance: String::new(),
        })
        .unwrap_err();
        assert!(e.hint().unwrap().contains("edk2-ovmf"));
    }

    #[test]
    fn hostile_values_are_escaped() {
        let mut s = spec(OsFamily::Linux, false, false);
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
}
