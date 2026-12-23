//! Integration tests against the host's real libvirt (`qemu:///system`).
//!
//! Run with: `cargo test -p lab-libvirt -- --ignored --test-threads=1`
//!
//! Rules: every domain is named `tl-test-*`, all data lives under
//! `$LAB_TEST_ROOT` (default `/srv/testlab/test-scratch`; a root inside production
//! data is refused), and a Drop guard removes domain + files even
//! when an assertion fails. Pre-existing VMs (`win11-legacy`) are only
//! listed.

#![expect(
    clippy::print_stderr,
    reason = "live libvirt integration tests log step progress to stderr"
)]
#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use lab_core::{
    ConsoleProtocol, ConsoleScope, CreateSpec, GuestProvider, LabError, MachineState,
    NetworkProvider, OsFamily, Provider, Resources, SnapshotProvider, WifiProvider,
};
use lab_libvirt::{LibvirtConfig, LibvirtProvider};

const URI: &str = "qemu:///system";
/// The `labd` instance id these tests act as.
const TEST_INSTANCE: &str = "lab-libvirt-integration-tests";
const ALPINE_URL: &str =
    "https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/cloud/alpine-3.25.0-x86_64-tiny-r0.qcow2";
const ALPINE_FILE: &str = "alpine-3.25.0-x86_64-tiny-r0.qcow2";

/// Scratch root: `$LAB_TEST_ROOT` or `/srv/testlab/test-scratch`; never production data.
fn test_root() -> PathBuf {
    lab_libvirt::testing::live_test_root()
}

fn machines_dir() -> PathBuf {
    test_root().join("machines")
}

/// The tiny Alpine nocloud image (~95 MB), downloaded once into the cache.
fn alpine_base() -> PathBuf {
    let cache = test_root().join("cache");
    let img = cache.join(ALPINE_FILE);
    if !img.exists() {
        std::fs::create_dir_all(&cache).unwrap();
        let part = cache.join(format!("{ALPINE_FILE}.part"));
        let st = std::process::Command::new("curl")
            .args(["-sSfL", "-o"])
            .arg(&part)
            .arg(ALPINE_URL)
            .status()
            .expect("curl");
        assert!(st.success(), "downloading {ALPINE_URL} failed");
        std::fs::rename(&part, &img).unwrap();
    }
    img
}

async fn provider() -> LibvirtProvider {
    provider_as(TEST_INSTANCE).await
}

/// A provider acting as the labd with instance id `instance`.
async fn provider_as(instance: &str) -> LibvirtProvider {
    let mut cfg = LibvirtConfig::new(machines_dir());
    cfg.instance_id = instance.to_owned();
    LibvirtProvider::connect(URI, cfg)
        .await
        .expect("connect to libvirt")
}

/// Removes the domain and its directory on drop, whatever happened in the test.
struct TestDomain {
    name: String,
}

impl TestDomain {
    fn new(kind: &str) -> Self {
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
        let name = format!("tl-test-{kind}-{suffix}");
        assert!(name.starts_with("tl-test-"));
        Self { name }
    }
}

impl Drop for TestDomain {
    fn drop(&mut self) {
        assert!(
            self.name.starts_with("tl-test-"),
            "refusing to clean up {}",
            self.name
        );
        if let Ok(conn) = virt::connect::Connect::open(Some(URI))
            && let Ok(dom) = conn.lookup_domain_by_name(&self.name)
        {
            eprintln!("cleanup guard: removing leftover domain {}", self.name);
            let _ = dom.destroy();
            let _ = dom.undefine_flags(
                virt::sys::VIR_DOMAIN_UNDEFINE_MANAGED_SAVE
                    | virt::sys::VIR_DOMAIN_UNDEFINE_SNAPSHOTS_METADATA
                    | virt::sys::VIR_DOMAIN_UNDEFINE_CHECKPOINTS_METADATA
                    | virt::sys::VIR_DOMAIN_UNDEFINE_NVRAM
                    | virt::sys::VIR_DOMAIN_UNDEFINE_TPM,
            );
        }
        let dir = machines_dir().join(&self.name);
        if dir.exists() {
            eprintln!("cleanup guard: removing {}", dir.display());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

fn spec(name: &str, os: OsFamily, base: Option<&Path>) -> CreateSpec {
    CreateSpec {
        backend_name: name.to_owned(),
        os,
        os_variant: "integration-test".into(),
        resources: Resources {
            vcpus: 1,
            memory_mib: 1024,
            disk_gib: 1,
        },
        base_image: base.map(|b| b.to_string_lossy().into_owned()),
        install_media: vec![],
        network: String::new(),
        hardware: lab_core::MachineHardwareConfig::default(),
    }
}

async fn wait_state(p: &LibvirtProvider, name: &str, want: MachineState) {
    for _ in 0..60 {
        if p.state(name).await.unwrap() == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{name} never reached {want:?}");
}

const PROBE_OFFSET: &str = "1048576"; // 1 MiB into the disk

fn qemu_img_snapshots(f: &Path) -> Vec<String> {
    let out = std::process::Command::new("qemu-img")
        .args(["snapshot", "-U", "-l"])
        .arg(f)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(2)
        .filter_map(|l| l.split_whitespace().nth(1).map(str::to_owned))
        .collect()
}

fn read_sector(f: &Path) -> String {
    let out = std::process::Command::new("qemu-io")
        .args(["-U", "-r", "-f", "qcow2", "-c"])
        .arg(format!("read -v {PROBE_OFFSET} 512"))
        .arg(f)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Drop the timing line ("read 512/512 bytes ... ops/sec").
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.contains("ops/sec") && !l.starts_with("read "))
        .collect::<Vec<_>>()
        .join("\n")
}

fn qemu_io_write(f: &Path) {
    let out = std::process::Command::new("qemu-io")
        .args(["-f", "qcow2", "-c"])
        .arg(format!("write -P 0x5a {PROBE_OFFSET} 512"))
        .arg(f)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "qemu-io write failed (owner uid {}): {}",
        file_owner(f),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn file_owner(p: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).unwrap().uid()
}

#[tokio::test]
#[ignore = "needs libvirt on the host"]
async fn linked_clone_lifecycle_with_snapshots() {
    let base = alpine_base();
    let base_owner = file_owner(&base);
    let p = provider().await;
    let t = TestDomain::new("alpine");
    let name = t.name.as_str();

    // create: linked clone from the Alpine image
    let r = p
        .create(&spec(name, OsFamily::Linux, Some(&base)))
        .await
        .unwrap();
    assert_eq!(r, name);
    let dir = machines_dir().join(name);
    let disk = dir.join("disk0.qcow2");
    let nvram = dir.join("VARS.qcow2");
    assert!(disk.is_file() && nvram.is_file());
    let info = std::process::Command::new("qemu-img")
        .args(["info", "-U", "--output=json"])
        .arg(&disk)
        .output()
        .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(info["backing-filename"], base.to_string_lossy().as_ref());
    assert_eq!(
        info["virtual-size"],
        1u64 << 30,
        "overlay grown to disk_gib"
    );
    assert_eq!(p.state(name).await.unwrap(), MachineState::Stopped);

    // creating it twice is refused
    let dup = p
        .create(&spec(name, OsFamily::Linux, Some(&base)))
        .await
        .unwrap_err();
    assert_eq!(dup.code(), "invalid");

    let listed = p.list().await.unwrap();
    let me = listed.iter().find(|m| m.backend_ref == name).unwrap();
    assert_eq!(me.os_hint, Some(OsFamily::Linux));
    assert_eq!(me.resources.vcpus, 1);
    assert_eq!(me.resources.memory_mib, 1024);
    assert_eq!(me.resources.disk_gib, 1);
    assert!(me.managed, "Testlab-created domains are managed");

    // start -> Running, VNC console with a password
    p.start(name).await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    p.start(name).await.expect("start is idempotent");
    let consoles = p.consoles(name).await.unwrap();
    let vnc = consoles
        .iter()
        .find(|c| c.protocol == ConsoleProtocol::Vnc)
        .expect("vnc console");
    assert_eq!(vnc.host, "127.0.0.1");
    assert_eq!(vnc.scope, ConsoleScope::HostLoopback);
    assert!(vnc.port >= 5900);
    assert_eq!(vnc.password.as_ref().map(String::len), Some(8));

    // IP via DHCP lease fallback (no agent in this image) -> SSH console appears.
    let mut ip = None;
    for _ in 0..90 {
        ip = p.ip_address(name).await.unwrap();
        if ip.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let ip = ip.expect("guest got a DHCP lease on the default network");
    assert!(ip.starts_with("192.168.") || ip.contains(':'), "{ip}");
    let consoles = p.consoles(name).await.unwrap();
    let ssh = consoles
        .iter()
        .find(|c| c.protocol == ConsoleProtocol::Ssh)
        .expect("ssh console once the IP is known");
    assert_eq!((ssh.host.as_str(), ssh.port), (ip.as_str(), 22));
    assert_eq!(ssh.scope, ConsoleScope::GuestNetwork);

    // no guest agent in this image: clear, actionable error
    let e = p.exec(name, "/bin/true", &[], None).await.unwrap_err();
    assert_eq!(e.code(), "backend", "{e}");
    assert!(e.hint().unwrap().contains("guest agent"), "{:?}", e.hint());

    // snapshot "clean" while running, revert to it
    p.snapshot(name, "clean", "fresh clone").await.unwrap();
    let snaps = p.snapshots(name).await.unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].name, "clean");
    assert_eq!(snaps[0].description, "fresh clone");
    assert!(snaps[0].is_current);
    let dup = p.snapshot(name, "clean", "").await.unwrap_err();
    assert_eq!(dup.code(), "invalid");
    assert_eq!(
        p.snapshot(name, "../evil", "").await.unwrap_err().code(),
        "invalid"
    );
    p.revert(name, "clean").await.unwrap();
    wait_state(&p, name, MachineState::Running).await;

    // stop(force) -> Stopped; offline snapshot; revert across states
    p.stop(name, true).await.unwrap();
    assert_eq!(p.state(name).await.unwrap(), MachineState::Stopped);
    assert_eq!(
        p.consoles(name).await.unwrap(),
        [] as [lab_core::ConsoleEndpoint; 0]
    );
    assert_eq!(p.ip_address(name).await.unwrap(), None);
    p.snapshot(name, "offline", "stopped state").await.unwrap();
    // Both snapshots live inside the overlay and the qcow2 NVRAM (internal snapshots).
    for f in [&disk, &nvram] {
        let tags = qemu_img_snapshots(f);
        assert!(
            tags.contains(&"clean".to_owned()) && tags.contains(&"offline".to_owned()),
            "{f:?}: {tags:?}"
        );
    }
    // Scribble on the stopped disk, then prove revert brings the old content back.
    let before = read_sector(&disk);
    qemu_io_write(&disk);
    assert_ne!(read_sector(&disk), before, "scribble landed");
    p.revert(name, "offline").await.unwrap();
    assert_eq!(
        read_sector(&disk),
        before,
        "revert restored the disk content"
    );

    p.revert(name, "clean").await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    p.revert(name, "offline").await.unwrap();
    wait_state(&p, name, MachineState::Stopped).await;
    p.delete_snapshot(name, "offline").await.unwrap();
    let names: Vec<_> = p
        .snapshots(name)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["clean"]);
    assert!(matches!(
        p.revert(name, "nope").await.unwrap_err(),
        LabError::NotFound { .. }
    ));

    // the clean snapshot really is internal (inside the overlay), not extra files
    let snapdir = dir.join("snapshots");
    assert!(!snapdir.exists(), "internal snapshots need no extra files");

    // delete (running, with a snapshot): domain + overlay + NVRAM gone, base untouched
    p.start(name).await.unwrap();
    p.delete(name).await.unwrap();
    assert!(matches!(
        p.state(name).await.unwrap_err(),
        LabError::NotFound { .. }
    ));
    assert!(!disk.exists(), "overlay removed");
    assert!(!nvram.exists(), "nvram removed");
    assert!(!dir.exists(), "machine dir removed");
    assert!(base.is_file(), "base image must survive");
    assert_eq!(
        file_owner(&base),
        base_owner,
        "base image ownership unchanged"
    );
}

#[tokio::test]
#[ignore = "needs libvirt on the host"]
async fn windows_template_secure_boot_tpm_snapshot_revert() {
    let p = provider().await;
    let t = TestDomain::new("win");
    let name = t.name.as_str();
    // Blank 1 GiB disk, no media: firmware runs (no OS) which is enough to exercise
    // SB + SMM + TPM + Hyper-V config and running/stopped snapshots.
    p.create(&spec(name, OsFamily::Windows, None))
        .await
        .unwrap();
    let listed = p.list().await.unwrap();
    let me = listed.iter().find(|m| m.backend_ref == name).unwrap();
    assert_eq!(me.os_hint, Some(OsFamily::Windows));

    p.start(name).await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    p.snapshot(name, "clean", "before agent").await.unwrap();
    p.revert(name, "clean").await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    p.stop(name, true).await.unwrap();
    // revert a stopped VM to the running checkpoint
    p.revert(name, "clean").await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    p.reboot(name).await.unwrap();
    p.stop(name, true).await.unwrap();
    p.delete(name).await.unwrap();
    assert!(!machines_dir().join(name).exists());
}

/// NoCloud seed ISO that makes the Alpine image install + start qemu-guest-agent.
fn qga_seed_iso() -> PathBuf {
    let cache = test_root().join("cache");
    let iso = cache.join("seed-qga.iso");
    if iso.exists() {
        return iso;
    }
    let src = cache.join("seed-qga");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("meta-data"),
        "instance-id: tl-test-qga\nlocal-hostname: tl-test-qga\n",
    )
    .unwrap();
    std::fs::write(
        src.join("user-data"),
        "#cloud-config\npackages:\n  - qemu-guest-agent\nruncmd:\n  - rc-update add qemu-guest-agent default\n  - rc-service qemu-guest-agent start\n",
    )
    .unwrap();
    let st = std::process::Command::new("xorriso")
        .args(["-as", "mkisofs", "-quiet", "-V", "cidata", "-J", "-r", "-o"])
        .arg(&iso)
        .arg(src.join("user-data"))
        .arg(src.join("meta-data"))
        .status()
        .expect("xorriso");
    assert!(st.success());
    iso
}

/// End-to-end guest agent: exec with exit code / stdout / stderr, push + pull, agent IP.
#[tokio::test]
#[ignore = "needs libvirt on the host and internet for the guest (apk add)"]
async fn guest_agent_exec_and_file_copy() {
    let base = alpine_base();
    let seed = qga_seed_iso();
    let p = provider().await;
    let t = TestDomain::new("qga");
    let name = t.name.as_str();
    let mut s = spec(name, OsFamily::Linux, Some(&base));
    s.install_media = vec![seed.to_string_lossy().into_owned()];
    p.create(&s).await.unwrap();
    p.start(name).await.unwrap();

    // Wait for cloud-init to install and start the agent.
    let mut last = None;
    for _ in 0..120 {
        match p
            .exec(name, "/bin/true", &[], Some(Duration::from_secs(20)))
            .await
        {
            Ok(_) => {
                last = None;
                break;
            }
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    assert!(last.is_none(), "guest agent never came up: {last:?}");

    let out = p
        .exec(
            name,
            "/bin/sh",
            &["-c".into(), "echo hello; echo oops >&2; exit 3".into()],
            Some(Duration::from_secs(60)),
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, 3);
    assert_eq!(out.stdout, "hello\n");
    assert_eq!(out.stderr, "oops\n");

    let work = test_root().join("work").join(name);
    std::fs::create_dir_all(&work).unwrap();
    let src = work.join("payload.bin");
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(&src, &data).unwrap();
    assert_eq!(
        p.push_file(name, &src, "/tmp/").await.unwrap(),
        data.len() as u64
    );
    let out = p
        .exec(
            name,
            "/usr/bin/sha256sum",
            &["/tmp/payload.bin".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0, "{out:?}");
    let back = work.join("back.bin");
    assert_eq!(
        p.pull_file(name, "/tmp/payload.bin", &back).await.unwrap(),
        data.len() as u64
    );
    assert_eq!(std::fs::read(&back).unwrap(), data);
    let e = p
        .pull_file(name, "/no/such/file", &work.join("x"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), "backend");
    std::fs::remove_dir_all(&work).unwrap();

    let ip = p
        .ip_address(name)
        .await
        .unwrap()
        .expect("agent reports an IP");
    assert!(!ip.starts_with("127.") && !ip.starts_with("fe80"));

    p.stop(name, false)
        .await
        .expect("graceful shutdown via ACPI/agent");
    assert_eq!(p.state(name).await.unwrap(), MachineState::Stopped);
    p.delete(name).await.unwrap();
    assert!(seed.is_file(), "install media are never deleted");
}

/// A hand-made style domain (libvirt-chosen firmware, raw NVRAM) like the user's own VMs:
/// internal snapshots are refused by libvirt, so the provider falls back to external ones.
#[tokio::test]
#[ignore = "needs libvirt on the host"]
async fn external_snapshot_fallback_for_raw_nvram_domains() {
    let base = alpine_base();
    let p = provider().await;
    let t = TestDomain::new("ext");
    let name = t.name.as_str();
    let dir = machines_dir().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let disk = dir.join("disk0.qcow2");
    let st = std::process::Command::new("qemu-img")
        .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
        .arg(&base)
        .arg(&disk)
        .status()
        .unwrap();
    assert!(st.success());
    let xml = format!(
        "<domain type='kvm'><name>{name}</name><memory unit='MiB'>512</memory><vcpu>1</vcpu>
          <os firmware='efi'><type arch='x86_64' machine='q35'>hvm</type></os>
          <features><acpi/><apic/></features><cpu mode='host-passthrough'/>
          <devices>
            <disk type='file' device='disk'><driver name='qemu' type='qcow2'/>
              <source file='{}'/><target dev='vda' bus='virtio'/></disk>
            <disk type='file' device='cdrom'><target dev='sda' bus='sata'/><readonly/></disk>
            <graphics type='vnc' autoport='yes' listen='127.0.0.1'/>
          </devices></domain>",
        disk.display()
    );
    let conn = virt::connect::Connect::open(Some(URI)).unwrap();
    conn.define_domain_xml(&xml).unwrap();
    // Prefix, no Testlab metadata: a legacy domain, which labd claims before using it.
    assert!(
        p.start(name).await.is_err(),
        "unclaimed legacy domains are refused"
    );
    p.claim(name).await.unwrap();

    p.start(name).await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    p.snapshot(name, "clean", "external, with memory")
        .await
        .unwrap();
    assert!(dir.join("snapshots/clean.mem").exists());
    assert!(dir.join("snapshots/clean-vda.qcow2").exists());
    p.revert(name, "clean").await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    p.stop(name, true).await.unwrap();
    p.snapshot(name, "off", "external, disk only")
        .await
        .unwrap();
    p.revert(name, "clean").await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    p.stop(name, true).await.unwrap();
    p.delete_snapshot(name, "off").await.unwrap();
    assert_eq!(p.snapshots(name).await.unwrap().len(), 1);

    // Delete with an external snapshot still present: every file in the dir goes.
    p.delete(name).await.unwrap();
    assert!(
        !dir.exists(),
        "leftovers: {:?}",
        std::fs::read_dir(&dir).map(std::iter::Iterator::count)
    );
    assert!(base.is_file());
}

#[tokio::test]
#[ignore = "needs libvirt on the host"]
async fn list_includes_existing_vms_read_only() {
    let p = provider().await;
    let all = p.list().await.unwrap();
    let win = all
        .iter()
        .find(|m| m.backend_ref == "win11-legacy")
        .expect("win11-legacy is listed");
    assert_eq!(win.os_hint, Some(OsFamily::Windows));
    assert!(!win.managed, "pre-existing VMs are not Testlab-managed");
    assert!(win.resources.vcpus > 0 && win.resources.memory_mib > 0);
    assert!(win.resources.disk_gib > 0, "{:?}", win.resources);
    // Read-only peeks are fine.
    let _ = p.state("win11-legacy").await.unwrap();
    let _ = p.snapshots("win11-legacy").await.unwrap();
}

#[tokio::test]
#[ignore = "needs libvirt on the host"]
async fn delete_refuses_foreign_domains() {
    let p = provider().await;
    // The prefix guard runs before any libvirt call, so these never touch the VMs.
    for name in ["win11-legacy", "custom-vm"] {
        let e = p.delete(name).await.unwrap_err();
        assert_eq!(e.code(), "invalid");
        assert!(e.hint().unwrap().contains("tl-"));
    }
    let names: Vec<_> = p
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.backend_ref)
        .collect();
    assert!(names.contains(&"win11-legacy".to_owned()));
}

/// Two `labd` instances share the host: each lists and acts on only its own `tl-test-*`
/// domain, and a legacy (no instance id) domain can be claimed by one of them, after which
/// the other no longer sees it. Nothing boots: blank disks, define/undefine only.
#[tokio::test]
#[ignore = "needs libvirt on the host"]
async fn two_instances_never_see_or_touch_each_others_domains() {
    use lab_core::Ownership;
    async fn listing(p: &LibvirtProvider) -> Vec<(String, lab_core::Ownership)> {
        p.list()
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.backend_ref.starts_with("tl-test-"))
            .map(|m| (m.backend_ref, m.ownership))
            .collect()
    }
    let run = &uuid::Uuid::new_v4().simple().to_string()[..6];
    let (ia, ib) = (
        format!("test-instance-a-{run}"),
        format!("test-instance-b-{run}"),
    );
    let a = provider_as(&ia).await;
    let b = provider_as(&ib).await;
    let ta = TestDomain::new("inst-a");
    let tb = TestDomain::new("inst-b");
    let tl = TestDomain::new("legacy");
    a.create(&spec(&ta.name, OsFamily::Linux, None))
        .await
        .unwrap();
    b.create(&spec(&tb.name, OsFamily::Linux, None))
        .await
        .unwrap();
    eprintln!("instance A = {ia} defined {}", ta.name);
    eprintln!("instance B = {ib} defined {}", tb.name);
    let la = listing(&a).await;
    let lb = listing(&b).await;
    eprintln!("A lists: {la:?}");
    eprintln!("B lists: {lb:?}");
    assert!(la.contains(&(ta.name.clone(), Ownership::Ours)));
    assert!(lb.contains(&(tb.name.clone(), Ownership::Ours)));
    assert!(!la.iter().any(|(n, _)| *n == tb.name), "A must not see B's");
    assert!(!lb.iter().any(|(n, _)| *n == ta.name), "B must not see A's");

    // Every per-domain call on the other instance's domain is refused.
    for (p, other) in [(&a, &tb.name), (&b, &ta.name)] {
        let mut refused = vec![];
        let mut check = |what: &str, r: Result<(), LabError>| {
            let e = r.expect_err(what);
            assert!(
                e.to_string().contains("another Testlab instance"),
                "{what}: {e}"
            );
            refused.push(what.to_owned());
        };
        check("delete", p.delete(other).await);
        check("start", p.start(other).await);
        check("stop", p.stop(other, true).await);
        check("reboot", p.reboot(other).await);
        check("snapshot", p.snapshot(other, "x", "").await);
        check("revert", p.revert(other, "x").await);
        check("delete_snapshot", p.delete_snapshot(other, "x").await);
        check("claim", p.claim(other).await);
        check("send_key", p.send_key(other, &[28]).await);
        check("state", p.state(other).await.map(|_| ()));
        check("snapshots", p.snapshots(other).await.map(|_| ()));
        check("consoles", p.consoles(other).await.map(|_| ()));
        check("ip_address", p.ip_address(other).await.map(|_| ()));
        check("exec", p.exec(other, "true", &[], None).await.map(|_| ()));
        eprintln!("refused on {other}: {}", refused.join(", "));
    }
    // ... and both domains are still there.
    let conn = virt::connect::Connect::open(Some(URI)).unwrap();
    assert!(conn.lookup_domain_by_name(&ta.name).is_ok());
    assert!(conn.lookup_domain_by_name(&tb.name).is_ok());

    // A domain from a Testlab before instance ids (prefix, no metadata): both see it as
    // legacy, neither may use or delete it until one claims it.
    let xml = format!(
        "<domain type='kvm'><name>{}</name><memory unit='MiB'>256</memory><vcpu>1</vcpu>
          <os><type arch='x86_64' machine='q35'>hvm</type></os></domain>",
        tl.name
    );
    conn.define_domain_xml(&xml).unwrap();
    for p in [&a, &b] {
        let l = listing(p).await;
        assert!(l.contains(&(tl.name.clone(), Ownership::Legacy)), "{l:?}");
        assert!(p.delete(&tl.name).await.is_err());
        assert!(p.start(&tl.name).await.is_err());
    }
    a.claim(&tl.name).await.unwrap();
    let la = listing(&a).await;
    let lb = listing(&b).await;
    eprintln!(
        "after A claimed {}: A lists {la:?}, B lists {lb:?}",
        tl.name
    );
    assert!(la.contains(&(tl.name.clone(), Ownership::Ours)));
    assert!(!lb.iter().any(|(n, _)| *n == tl.name));
    assert!(b.claim(&tl.name).await.is_err(), "B can't steal it back");
    let meta = conn
        .lookup_domain_by_name(&tl.name)
        .unwrap()
        .xml_desc(virt::sys::VIR_DOMAIN_XML_INACTIVE)
        .unwrap();
    assert!(meta.contains(&format!("instance=\"{ia}\"")), "{meta}");

    // Each instance deletes its own.
    a.delete(&ta.name).await.unwrap();
    a.delete(&tl.name).await.unwrap();
    b.delete(&tb.name).await.unwrap();
    for n in [&ta.name, &tb.name, &tl.name] {
        assert!(conn.lookup_domain_by_name(n).is_err(), "{n} left over");
        assert!(!machines_dir().join(n).exists());
    }
    eprintln!("all three tl-test domains deleted by their owners");
}

/// `tc` for the network test: `$LAB_TC_COMMAND` (e.g. labd's tests/tc-via-docker when the
/// build user has no `CAP_NET_ADMIN`), else plain `tc`.
fn tc_command() -> Vec<String> {
    match std::env::var("LAB_TC_COMMAND") {
        Ok(c) if !c.trim().is_empty() => c.split_whitespace().map(str::to_owned).collect(),
        _ => vec!["tc".into()],
    }
}

fn tc_show(dev: &str) -> String {
    let out = std::process::Command::new("tc")
        .args(["qdisc", "show", "dev", dev])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Link state, the isolation filter, and `tc` shaping on a running blank domain (it boots
/// nothing, but QEMU runs its NIC). Only this test's own tap is ever shaped: it comes from
/// the domain's live definition, and the test checks it belongs to no other domain.
#[tokio::test]
#[ignore = "needs libvirt on the host"]
async fn network_conditions_on_a_running_domain() {
    use lab_core::{NetworkPlan, network::preset};
    let mut cfg = LibvirtConfig::new(machines_dir());
    cfg.instance_id = TEST_INSTANCE.to_owned();
    cfg.tc_command = tc_command();
    let p = LibvirtProvider::connect(URI, cfg).await.unwrap();
    let t = TestDomain::new("net");
    let name = t.name.as_str();
    p.create(&spec(name, OsFamily::Linux, None)).await.unwrap();
    let virsh = |args: &[&str]| {
        let o = std::process::Command::new("virsh")
            .args(["-c", URI])
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    };

    // Stopped: offline goes into the definition, so it boots unplugged.
    let off = NetworkPlan {
        link_up: false,
        ..NetworkPlan::normal()
    };
    let nic = p.apply_network(name, &off).await.unwrap();
    assert!(nic.tap.is_none());
    let mac = nic.mac.clone().expect("mac");
    assert!(virsh(&["dumpxml", "--inactive", name]).contains("<link state='down'/>"));
    p.start(name).await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    let nic = p.nic(name).await.unwrap();
    let tap = nic.tap.clone().expect("a running domain has a tap");
    eprintln!("{name}: mac {mac}, tap {tap}");
    // The tap is this domain's and nobody else's.
    for other in virsh(&["list", "--name"]).lines().map(str::trim) {
        if !other.is_empty() && other != name {
            assert!(
                !virsh(&["domiflist", other])
                    .split_whitespace()
                    .any(|w| w == tap),
                "{tap} also belongs to {other}"
            );
        }
    }
    assert!(virsh(&["domif-getlink", name, &mac]).contains("down"));

    // Running: back up, then isolated with a peer, then normal again (live, no restart).
    p.apply_network(name, &NetworkPlan::normal()).await.unwrap();
    assert!(virsh(&["domif-getlink", name, &mac]).contains("up"));
    let peer = "52:54:00:0f:15:01".to_owned();
    let iso = NetworkPlan {
        isolate_peers: Some(vec![mac.clone(), peer.clone()]),
        ..NetworkPlan::normal()
    };
    p.apply_network(name, &iso).await.unwrap();
    let live = virsh(&["dumpxml", name]);
    assert!(
        live.contains(lab_libvirt::netcond::ISOLATED_FILTER),
        "{live}"
    );
    assert!(live.contains(&peer), "{live}");
    let bindings = virsh(&["nwfilter-binding-list"]);
    assert!(
        bindings.contains(&tap),
        "no filter binding for {tap}: {bindings}"
    );
    // Changing the group live re-instantiates the filter.
    let iso2 = NetworkPlan {
        isolate_peers: Some(vec![mac.clone()]),
        ..NetworkPlan::normal()
    };
    p.apply_network(name, &iso2).await.unwrap();
    assert!(!virsh(&["dumpxml", name]).contains(&peer));
    p.apply_network(name, &NetworkPlan::normal()).await.unwrap();
    assert!(!virsh(&["dumpxml", name]).contains("filterref"));
    assert!(!virsh(&["nwfilter-binding-list"]).contains(&tap));

    // Slow: netem + tbf + ingress police on the tap, cleared by normal.
    let slow = NetworkPlan {
        shaping: Some(preset("slow_wan").unwrap().shaping),
        ..NetworkPlan::normal()
    };
    match p.apply_network(name, &slow).await {
        Ok(_) => {
            let q = tc_show(&tap);
            eprintln!("tc after slow_wan: {q}");
            assert!(q.contains("netem") && q.contains("delay 300ms"), "{q}");
            assert!(q.contains("tbf") && q.contains("ingress"), "{q}");
            // Re-applying replaces, never stacks.
            p.apply_network(name, &slow).await.unwrap();
            assert_eq!(tc_show(&tap).matches("netem").count(), 1);
            p.apply_network(name, &NetworkPlan::normal()).await.unwrap();
            let q = tc_show(&tap);
            assert!(!q.contains("netem") && !q.contains("ingress"), "{q}");
        }
        Err(e) => {
            // No CAP_NET_ADMIN and no LAB_TC_COMMAND: the error says what to do.
            eprintln!("slow refused: {e:?}");
            assert!(
                e.hint().unwrap_or_default().contains("CAP_NET_ADMIN"),
                "{e:?}"
            );
        }
    }
    p.stop(name, true).await.unwrap();
    p.delete(name).await.unwrap();
}

#[tokio::test]
#[ignore = "needs libvirt and a physical USB Wi-Fi dongle on the host"]
async fn usb_wifi_passthrough_discovery_attach_hotplug_and_detach() {
    let p = provider().await;
    let adapters = p.list_wifi_adapters().await.unwrap();
    eprintln!("discovered USB Wi-Fi adapters: {adapters:#?}");
    let adapter = adapters
        .iter()
        .find(|a| a.attached_domain.is_none())
        .expect("at least one free physical USB Wi-Fi adapter must be plugged into the host");

    let t = TestDomain::new("wifi");
    let name = t.name.as_str();
    p.create(&spec(name, OsFamily::Windows, None))
        .await
        .unwrap();

    // 1. Stopped attach writes <hostdev> to persistent config.
    let attached = p
        .attach_wifi(
            name,
            &adapter.id,
            Some(&adapter.vendor_id),
            Some(&adapter.product_id),
        )
        .await
        .unwrap();
    assert_eq!(attached.adapter_id, adapter.id);
    assert_eq!(attached.vendor_id, adapter.vendor_id);
    assert_eq!(attached.product_id, adapter.product_id);
    assert!(attached.active);
    let stopped_state = p
        .wifi_state(name)
        .await
        .unwrap()
        .expect("wifi attached on stopped domain");
    assert_eq!(stopped_state.adapter_id, adapter.id);

    // 2. Start Windows Secure Boot + TPM VM with USB Wi-Fi attached.
    p.start(name).await.unwrap();
    wait_state(&p, name, MachineState::Running).await;
    let live_state = p.wifi_state(name).await.unwrap().expect("wifi attached");
    assert_eq!(live_state.adapter_id, adapter.id);

    // Discovery must keep reporting the dongle even while the host kernel driver is unbound.
    let while_attached = p.list_wifi_adapters().await.unwrap();
    let owned = while_attached
        .iter()
        .find(|a| a.id == adapter.id)
        .expect("attached USB Wi-Fi adapter must remain visible in host inventory");
    assert_eq!(owned.attached_domain.as_deref(), Some(name));
    eprintln!("while attached to running VM: {owned:#?}");

    // 3. Live hot-unplug while running.
    p.detach_wifi(name).await.unwrap();
    assert!(p.wifi_state(name).await.unwrap().is_none());

    // Poll until the USB device re-appears as detached in sysfs before hot-plugging back in.
    let reenum_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let cur = p.list_wifi_adapters().await.unwrap();
        if cur
            .iter()
            .any(|a| a.id == adapter.id && a.attached_domain.is_none())
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < reenum_deadline,
            "USB Wi-Fi adapter '{}' did not reappear after live detach",
            adapter.id
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 4. Live hot-plug back into the running VM (exercises fresh bus/dev resolution after re-enum).
    let reattached = p
        .attach_wifi(
            name,
            &adapter.id,
            Some(&adapter.vendor_id),
            Some(&adapter.product_id),
        )
        .await
        .unwrap();
    assert_eq!(reattached.adapter_id, adapter.id);
    assert!(p.wifi_state(name).await.unwrap().is_some());

    // 5. Detach, stop, and delete cleanly so the dongle returns to the host.
    p.detach_wifi(name).await.unwrap();
    p.stop(name, true).await.unwrap();
    p.delete(name).await.unwrap();
}
