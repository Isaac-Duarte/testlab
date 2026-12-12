//! First-boot "seed" discs: the Windows answer files (build + per-clone) and the cloud-init
//! NoCloud seed for Linux clones, written into a small ISO with `xorriso`.

use std::path::{Path, PathBuf};

use lab_core::{LabError, LabResult};
use uuid::Uuid;

use crate::catalog::WindowsSettings;

pub const WIN_BUILD_UNATTEND: &str = include_str!("templates/win-build-autounattend.xml");
pub const WIN_CLONE_UNATTEND: &str = include_str!("templates/win-clone-unattend.xml");
pub const WIN_SETUP_PS1: &str = include_str!("templates/win-setup.ps1");
/// Baked into goldens; passed to `sysprep /unattend` (runs the seed's specialize script).
pub const WIN_GENERALIZE_UNATTEND: &str = include_str!("templates/win-generalize-unattend.xml");
/// Baked into goldens as `C:\Windows\Setup\Scripts\testlab-specialize.ps1`.
pub const WIN_SPECIALIZE_BOOTSTRAP: &str = include_str!("templates/win-specialize-bootstrap.ps1");
/// On every Windows clone's seed disc as `testlab\specialize.ps1`.
pub const WIN_CLONE_SPECIALIZE: &str = include_str!("templates/win-clone-specialize.ps1");

/// Linux desktop build: installs the desktop on the cloud image, run by cloud-init.
pub const LINUX_DESKTOP_SETUP: &str = include_str!("templates/linux-desktop-setup.sh");
/// Run by labd in a Linux build machine before it becomes a golden image.
pub const LINUX_GENERALIZE: &str = include_str!("templates/linux-generalize.sh");
/// Where the desktop setup script goes in the build machine, and its log and exit code.
pub const LINUX_SETUP_PATH: &str = "/usr/local/sbin/testlab-desktop-setup";
pub const LINUX_SETUP_LOG: &str = "/var/log/testlab-setup.log";
pub const LINUX_SETUP_DONE: &str = "/var/lib/testlab-setup.done";

/// Local account created in every clone.
pub const GUEST_USER: &str = "labadmin";

pub const XORRISO_HINT: &str = "Install xorriso on the host (Arch: `sudo pacman -S xorriso`, \
    Debian/Ubuntu: `sudo apt install xorriso`, Fedora: `sudo dnf install xorriso`), then try again. \
    `lab-node doctor` checks for it.";

/// Escape for XML text.
pub fn xml_esc(s: &str) -> String {
    lab_core::xml::esc(s)
}

fn fill(template: &str, vars: &[(&str, String)]) -> String {
    let mut out = template.to_owned();
    for (k, v) in vars {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
    }
    debug_assert!(!out.contains("{{"), "unfilled placeholder");
    out
}

/// `PathAndCredentials` entries for the virtio storage + network drivers (folder `drivers`,
/// e.g. `w11` or `2k25`) on whichever drive letter the virtio-win disc gets in Windows PE
/// (D: to H:; missing paths are skipped).
fn driver_paths(drivers: &str) -> String {
    let mut out = Vec::new();
    let mut key = 1;
    for drive in ['D', 'E', 'F', 'G', 'H'] {
        for drv in ["viostor", "NetKVM"] {
            out.push(format!(
                "        <PathAndCredentials wcm:action=\"add\" wcm:keyValue=\"{key}\"><Path>{drive}:\\{drv}\\{}\\amd64</Path></PathAndCredentials>",
                xml_esc(drivers)
            ));
            key += 1;
        }
    }
    out.join("\n")
}

/// `autounattend.xml` for the golden-image build.
pub fn windows_build_unattend(w: &WindowsSettings, computer_name: &str) -> String {
    let (key_xml, key_note) = match &w.product_key {
        Some(k) => (
            format!(
                "        <ProductKey>\n          <Key>{}</Key>\n          <WillShowUI>OnError</WillShowUI>\n        </ProductKey>",
                xml_esc(k)
            ),
            " with the generic installation key",
        ),
        None => (
            "        <!-- No product key: evaluation media installs without one. -->".to_owned(),
            " without a product key (evaluation media)",
        ),
    };
    fill(
        WIN_BUILD_UNATTEND,
        &[
            ("LOCALE", xml_esc(&w.locale)),
            ("DRIVER_PATHS", driver_paths(&w.drivers)),
            ("IMAGE_NAME", xml_esc(&w.image_name)),
            ("PRODUCT_KEY_XML", key_xml),
            ("KEY_NOTE", key_note.to_owned()),
            ("COMPUTER_NAME", xml_esc(computer_name)),
        ],
    )
}

/// `Autounattend.xml` for a clone's first boot (specialize + oobeSystem). On Windows Server
/// (`server`) the built-in Administrator gets the same password: Server's setup screens ask
/// for it otherwise, and the clone would wait there.
pub fn windows_clone_unattend(
    locale: &str,
    computer_name: &str,
    user: &str,
    password: &str,
    server: bool,
) -> String {
    let admin = if server {
        format!(
            "        <AdministratorPassword>\n          <Value>{}</Value>\n          <PlainText>true</PlainText>\n        </AdministratorPassword>",
            xml_esc(password)
        )
    } else {
        "        <!-- Windows client: the built-in Administrator stays disabled. -->".to_owned()
    };
    fill(
        WIN_CLONE_UNATTEND,
        &[
            ("LOCALE", xml_esc(locale)),
            ("COMPUTER_NAME", xml_esc(computer_name)),
            ("USERNAME", xml_esc(user)),
            ("PASSWORD", xml_esc(password)),
            ("ADMIN_PASSWORD_XML", admin),
        ],
    )
}

/// YAML `write_files` entries embedded in Linux `user-data` to refresh `/etc/machine-id`
/// and SSH host keys on first boot of a cloned VM (detected via DMI `product_uuid` change).
const LINUX_CLONE_ID_WRITE_FILES: &str = r#"write_files:
  - path: /usr/local/sbin/testlab-clone-id
    permissions: "0755"
    owner: root:root
    content: |
      #!/bin/sh
      set -eu
      STAMP=/var/lib/testlab/vm-uuid
      UUID=$(cat /sys/class/dmi/id/product_uuid 2>/dev/null || true)
      [ -n "$UUID" ] || exit 0
      mkdir -p /var/lib/testlab
      if [ -f "$STAMP" ] && [ "$(cat "$STAMP")" = "$UUID" ]; then
        exit 0
      fi
      if [ -f "$STAMP" ]; then
        rm -f /etc/machine-id
        systemd-machine-id-setup
        rm -f /etc/ssh/ssh_host_*
        if command -v ssh-keygen >/dev/null 2>&1; then
          ssh-keygen -A
        fi
      fi
      printf '%s\n' "$UUID" > "$STAMP"
  - path: /etc/systemd/system/testlab-clone-id.service
    permissions: "0644"
    owner: root:root
    content: |
      [Unit]
      Description=Testlab clone identity refresh
      After=local-fs.target
      Before=network-pre.target systemd-networkd.service ssh.service sshd.service

      [Service]
      Type=oneshot
      ExecStart=/usr/local/sbin/testlab-clone-id

      [Install]
      WantedBy=multi-user.target
"#;

/// cloud-init NoCloud `user-data` for a Linux clone.
pub fn cloud_init_user_data(
    hostname: &str,
    user: &str,
    password: &str,
    ssh_keys: &[String],
) -> String {
    // Every interpolated value is JSON-quoted, which is valid YAML.
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let keys = if ssh_keys.is_empty() {
        String::new()
    } else {
        let list: Vec<String> = ssh_keys.iter().map(|k| q(k.trim())).collect();
        format!("    ssh_authorized_keys: [{}]\n", list.join(", "))
    };
    format!(
        "#cloud-config
hostname: {h}
manage_etc_hosts: true
users:
  - name: {u}
    gecos: Testlab administrator
    groups: [sudo, adm]
    shell: /bin/bash
    sudo: \"ALL=(ALL) NOPASSWD:ALL\"
    lock_passwd: false
    plain_text_passwd: {p}
{keys}chpasswd:
  expire: false
  users:
    - name: {u}
      password: {p}
      type: text
ssh_pwauth: true
package_update: true
packages: [qemu-guest-agent]
{LINUX_CLONE_ID_WRITE_FILES}runcmd:
  - [/usr/local/sbin/testlab-clone-id]
  - [systemctl, enable, testlab-clone-id.service]
  - [systemctl, enable, --now, qemu-guest-agent]
  - [sync]
final_message: \"Testlab: cloud-init finished after $UPTIME seconds\"
",
        h = q(hostname),
        u = q(user),
        p = q(password),
    )
}

/// cloud-init NoCloud `network-config` (Netplan v2) matching any Ethernet interface by
/// name prefix (`e*`) rather than pinning to the first boot's MAC address, and using
/// MAC-based DHCP client identifiers so clones with fresh MACs immediately get DHCP leases.
pub fn cloud_init_network_config() -> String {
    "\
version: 2
ethernets:
  default:
    match:
      name: \"e*\"
    dhcp4: true
    dhcp-identifier: mac
"
    .to_owned()
}

/// cloud-init `user-data` for a Linux desktop build machine: no account (nobody
/// signs in; labd talks to it through the guest agent), the guest agent, then the desktop
/// setup script, whose exit code ends up in [`LINUX_SETUP_DONE`].
pub fn desktop_build_user_data(hostname: &str, user: &str) -> String {
    let script = LINUX_DESKTOP_SETUP.replace("{{USER}}", user);
    let doc = serde_json::json!({
        "hostname": hostname,
        "users": [],
        "ssh_pwauth": false,
        "package_update": true,
        "packages": ["qemu-guest-agent"],
        "write_files": [{
            "path": LINUX_SETUP_PATH,
            "permissions": "0755",
            "owner": "root:root",
            "content": script,
        }],
        "runcmd": [
            ["systemctl", "enable", "--now", "qemu-guest-agent"],
            ["sh", "-c", format!(
                "{LINUX_SETUP_PATH} > {LINUX_SETUP_LOG} 2>&1; echo $? > {LINUX_SETUP_DONE}"
            )],
        ],
        "final_message": "Testlab: desktop build cloud-init finished after $UPTIME seconds",
    });
    let json = serde_json::to_string_pretty(&doc).expect("plain JSON values serialize");
    format!("#cloud-config\n{json}\n")
}

pub fn cloud_init_meta_data(instance_id: Uuid, hostname: &str) -> String {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    format!(
        "instance-id: {}\nlocal-hostname: {}\n",
        q(&instance_id.to_string()),
        q(hostname)
    )
}

/// Synchronous RAII guard that deletes a temporary directory on error or future cancellation.
struct DirCleanupGuard(Option<PathBuf>);

impl DirCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

/// Synchronous RAII guard that deletes a temporary file on error or future cancellation.
struct FileCleanupGuard(Option<PathBuf>);

impl FileCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

async fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        builder.mode(0o700);
    }
    builder.create(path).await
}

async fn create_private_dirs(path: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        builder.mode(0o700);
    }
    builder.create(path).await
}

async fn write_private_file(path: &Path, body: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;

    let mut opts = tokio::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut f = opts.open(path).await?;
    f.write_all(body.as_bytes()).await?;
    f.flush().await
}

fn unique_part_path(parent: &Path, target: &Path, nonce: &str) -> PathBuf {
    let mut name = target
        .file_name()
        .map_or_else(|| std::ffi::OsString::from("seed.iso"), ToOwned::to_owned);
    name.push(format!(".{nonce}.part"));
    parent.join(name)
}

/// Write `files` (relative path, contents) into a fresh ISO at `iso` with volume `label`.
/// Builds in a private (`0700`) temporary directory next to `iso` and writes to a unique
/// `.part` sibling, cleaning both up synchronously if the call errors or is cancelled.
pub async fn write_iso(iso: &Path, label: &str, files: &[(&str, String)]) -> LabResult<()> {
    write_iso_with_program("xorriso", iso, label, files, None).await
}

#[cfg(test)]
type OnStagedHook = Box<dyn FnOnce(&Path, &Path) + Send>;

async fn write_iso_with_program(
    program: &str,
    iso: &Path,
    label: &str,
    files: &[(&str, String)],
    #[cfg(test)] on_staged: Option<OnStagedHook>,
    #[cfg(not(test))] _on_staged: Option<()>,
) -> LabResult<()> {
    let parent = iso
        .parent()
        .ok_or_else(|| LabError::backend("seed path has no parent directory", None))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| LabError::backend(format!("can't create {}: {e}", parent.display()), None))?;
    let nonce = Uuid::new_v4().simple().to_string();
    let short = &nonce[..12];
    let stage = parent.join(format!(".stage-{short}"));
    let tmp = unique_part_path(parent, iso, short);

    // Declared before child spawn so on drop/cancel the child is killed first,
    // then `tmp_guard` removes `.part` and `stage_guard` removes `.stage-*`.
    let mut stage_guard = DirCleanupGuard::new(stage.clone());
    let mut tmp_guard = FileCleanupGuard::new(tmp.clone());

    create_private_dir(&stage).await.map_err(|e| io_err(&e))?;
    for (rel, body) in files {
        let p = stage.join(rel);
        if let Some(d) = p.parent()
            && d != stage
        {
            create_private_dirs(d).await.map_err(|e| io_err(&e))?;
        }
        write_private_file(&p, body).await.map_err(|e| io_err(&e))?;
    }

    #[cfg(test)]
    if let Some(hook) = on_staged {
        hook(&stage, &tmp);
    }

    let out = tokio::process::Command::new(program)
        .kill_on_drop(true)
        .args([
            "-as",
            "mkisofs",
            "-quiet",
            "-J",
            "-joliet-long",
            "-r",
            "-V",
            label,
            "-o",
        ])
        .arg(&tmp)
        .arg(&stage)
        .output()
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                LabError::backend("xorriso is not installed on the host", Some(XORRISO_HINT))
            } else {
                LabError::backend(format!("could not run xorriso: {e}"), Some(XORRISO_HINT))
            }
        })?;
    if !out.status.success() {
        return Err(LabError::backend(
            format!(
                "xorriso failed to write the seed disc: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Some("Check free disk space in Testlab's data folder."),
        ));
    }
    tokio::fs::rename(&tmp, iso).await.map_err(|e| io_err(&e))?;
    tmp_guard.disarm();
    if tokio::fs::remove_dir_all(&stage).await.is_ok() {
        stage_guard.disarm();
    }
    Ok(())
}

fn io_err(e: &std::io::Error) -> LabError {
    LabError::backend(format!("couldn't write the seed disc: {e}"), None)
}

/// Is `xorriso` on PATH?
pub fn xorriso_available() -> bool {
    which::which("xorriso").is_ok()
}

/// A password for a guest's local account: 16 characters from upper, lower and digits
/// (always at least one of each, so Windows' complexity rules are met; no quoting issues).
pub fn generate_password() -> String {
    const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const DIGIT: &[u8] = b"23456789";
    let mut bytes = Vec::with_capacity(32);
    while bytes.len() < 32 {
        bytes.extend_from_slice(Uuid::new_v4().as_bytes());
    }
    let all: Vec<u8> = [UPPER, LOWER, DIGIT].concat();
    let mut pw: Vec<u8> = bytes[..16]
        .iter()
        .map(|b| all[*b as usize % all.len()])
        .collect();
    pw[0] = UPPER[bytes[16] as usize % UPPER.len()];
    pw[5] = LOWER[bytes[17] as usize % LOWER.len()];
    pw[10] = DIGIT[bytes[18] as usize % DIGIT.len()];
    String::from_utf8(pw).expect("ascii")
}

/// The guest's host name, unique per machine: the machine name (cleaned) plus 4 hex digits of
/// its id. Windows: at most 15 characters (NetBIOS), upper case; Linux: lower case, max 63.
pub fn guest_hostname(name: &str, id: Uuid, windows: bool) -> String {
    let tag = &id.simple().to_string()[..4];
    let max = if windows { 15 } else { 63 } - tag.len() - 1;
    let mut clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    clean = clean.trim_matches('-').chars().take(max).collect();
    let clean = clean.trim_matches('-');
    let base = if clean.is_empty() { "tl" } else { clean };
    let h = format!("{base}-{tag}");
    if windows {
        h.to_ascii_uppercase()
    } else {
        h.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roxmltree::Document;

    fn win() -> WindowsSettings {
        WindowsSettings {
            image_name: "Windows 11 Pro".into(),
            product_key: Some("VK7JG-NPHTM-C97JM-9MPGT-3V66T".into()),
            locale: "en-US".into(),
            drivers: "w11".into(),
            server: false,
        }
    }

    fn text<'a>(doc: &'a Document, tag: &str) -> Vec<&'a str> {
        doc.descendants()
            .filter(|n| n.has_tag_name(tag))
            .filter_map(|n| n.text())
            .collect()
    }

    #[test]
    fn build_unattend_is_complete_xml() {
        let x = windows_build_unattend(&win(), "TL-GOLDEN");
        assert!(!x.contains("{{"));
        let doc = Document::parse(&x).expect("well-formed");
        let passes: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name("settings"))
            .filter_map(|n| n.attribute("pass"))
            .collect();
        assert_eq!(
            passes,
            ["windowsPE", "specialize", "oobeSystem", "auditUser"]
        );
        let paths = text(&doc, "Path");
        assert!(paths.contains(&"E:\\viostor\\w11\\amd64"));
        assert!(paths.contains(&"E:\\NetKVM\\w11\\amd64"));
        assert_eq!(text(&doc, "Value"), ["Windows 11 Pro"]);
        assert_eq!(text(&doc, "Mode"), ["Audit"]);
        assert_eq!(text(&doc, "ComputerName"), ["TL-GOLDEN"]);
        assert!(x.contains("PreventDeviceEncryption"));
        assert!(x.contains("\\testlab\\setup.ps1"));
        assert_eq!(
            text(&doc, "Key"),
            ["/IMAGE/NAME", "VK7JG-NPHTM-C97JM-9MPGT-3V66T"]
        );
        // Disable automatic Store updates (policy + the Store's own setting), no
        // suggested apps, no Server Manager at sign-in.
        let cmds = text(&doc, "Path").join("\n");
        for want in [
            r#"HKLM\SOFTWARE\Policies\Microsoft\WindowsStore" /v AutoDownload /t REG_DWORD /d 2 "#,
            r#"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsStore\WindowsUpdate" /v AutoDownload /t REG_DWORD /d 2 "#,
            r#"\CloudContent" /v DisableWindowsConsumerFeatures /t REG_DWORD /d 1 "#,
            r#"\ServerManager" /v DoNotOpenAtLogon /t REG_DWORD /d 1 "#,
        ] {
            assert!(cmds.contains(want), "{want}");
        }
        let orders = text(&doc, "Order");
        assert_eq!(
            orders[orders.len() - 7..],
            ["1", "2", "3", "4", "5", "6", "1"]
        );
        // Disk layout ends with C: (Primary, Extend=true) and never creates a trailing Recovery partition.
        let part_types = text(&doc, "Type");
        assert_eq!(part_types, ["EFI", "MSR", "Primary"]);
        assert_eq!(text(&doc, "Extend"), ["true"]);
    }

    #[test]
    fn build_unattend_for_evaluation_media_and_server_drivers() {
        let w = WindowsSettings {
            image_name: "Windows Server 2025 SERVERDATACENTER".into(),
            product_key: None,
            locale: "en-US".into(),
            drivers: "2k25".into(),
            server: true,
        };
        let x = windows_build_unattend(&w, "TL-GOLDEN");
        let doc = Document::parse(&x).expect("well-formed");
        assert!(!doc.descendants().any(|n| n.has_tag_name("ProductKey")));
        assert!(x.contains("without a product key"));
        assert_eq!(
            text(&doc, "Value"),
            ["Windows Server 2025 SERVERDATACENTER"]
        );
        let paths = text(&doc, "Path");
        assert!(paths.contains(&"E:\\viostor\\2k25\\amd64"));
        assert!(paths.contains(&"D:\\NetKVM\\2k25\\amd64"));
        assert!(!x.contains("\\w11\\"));
    }

    #[test]
    fn every_windows_catalog_entry_renders() {
        // The build and clone answer files of each Windows system in the embedded catalog
        // are well-formed and carry its edition, key (or none) and driver folder.
        let c = crate::catalog::Catalog::embedded();
        let mut n = 0;
        for o in c.os.iter().filter(|o| o.windows.is_some()) {
            let w = o.windows.as_ref().unwrap();
            let x = windows_build_unattend(w, "TL-GOLDEN");
            let doc = Document::parse(&x).unwrap_or_else(|e| panic!("{}: {e}", o.id));
            assert_eq!(text(&doc, "Value"), [w.image_name.as_str()], "{}", o.id);
            let keys: Vec<&str> = text(&doc, "Key");
            match &w.product_key {
                Some(k) => assert_eq!(keys, ["/IMAGE/NAME", k.as_str()], "{}", o.id),
                None => assert_eq!(keys, ["/IMAGE/NAME"], "{}", o.id),
            }
            let want = format!("E:\\viostor\\{}\\amd64", w.drivers);
            assert!(text(&doc, "Path").contains(&want.as_str()), "{}", o.id);
            let clone = windows_clone_unattend(&w.locale, "PC-1", "labadmin", "pw", w.server);
            let cdoc = Document::parse(&clone).unwrap();
            let admin = cdoc
                .descendants()
                .any(|n| n.has_tag_name("AdministratorPassword"));
            assert_eq!(admin, w.server, "{}", o.id);
            n += 1;
        }
        assert_eq!(n, 4);
    }

    #[test]
    fn server_clone_sets_the_administrator_password() {
        let x = windows_clone_unattend("en-US", "SRV-1", "labadmin", "Pw1<x>", true);
        let doc = Document::parse(&x).expect("well-formed");
        let admin = doc
            .descendants()
            .find(|n| n.has_tag_name("AdministratorPassword"))
            .expect("AdministratorPassword");
        let value = admin
            .children()
            .find(|n| n.has_tag_name("Value"))
            .and_then(|n| n.text());
        assert_eq!(value, Some("Pw1<x>"));
        // Before LocalAccounts, as the unattend schema orders them.
        let names: Vec<&str> = admin
            .parent()
            .unwrap()
            .children()
            .filter(roxmltree::Node::is_element)
            .map(|n| n.tag_name().name())
            .collect();
        assert_eq!(names, ["AdministratorPassword", "LocalAccounts"]);
        let client = windows_clone_unattend("en-US", "PC-1", "labadmin", "pw", false);
        assert!(!client.contains("<AdministratorPassword>"));
        Document::parse(&client).expect("well-formed");
    }

    #[test]
    fn clone_unattend_escapes_and_sets_account() {
        let x = windows_clone_unattend("en-US", "WIN-<&>-1", "labadmin", "p<w>&\"'", false);
        let doc = Document::parse(&x).expect("well-formed");
        assert_eq!(text(&doc, "ComputerName"), ["WIN-<&>-1"]);
        assert_eq!(text(&doc, "Name"), ["labadmin"]);
        assert_eq!(text(&doc, "Value"), ["p<w>&\"'", "p<w>&\"'"]);
        assert_eq!(text(&doc, "LogonCount"), ["2"]);
        assert!(x.contains("Rename-Computer -NewName 'WIN-&lt;&amp;&gt;-1'"));
        assert!(!x.contains("Audit"));
    }

    #[test]
    fn cloud_init_quotes_everything() {
        let u = cloud_init_user_data(
            "box-1a2b",
            "labadmin",
            "pw: \"x\"",
            &["ssh-ed25519 AAA a@b".into()],
        );
        assert!(u.starts_with("#cloud-config\n"));
        assert!(u.contains("hostname: \"box-1a2b\"\n"), "{u}");
        assert!(u.contains("plain_text_passwd: \"pw: \\\"x\\\"\"\n"), "{u}");
        assert!(
            u.contains("chpasswd:\n  expire: false\n  users:\n    - name: \"labadmin\"\n      password: \"pw: \\\"x\\\"\"\n      type: text\n"),
            "{u}"
        );
        assert!(
            u.contains("ssh_authorized_keys: [\"ssh-ed25519 AAA a@b\"]\n"),
            "{u}"
        );
        assert!(u.contains("packages: [qemu-guest-agent]\n"), "{u}");
        assert!(
            u.contains("path: /usr/local/sbin/testlab-clone-id\n"),
            "{u}"
        );
        assert!(
            u.contains("path: /etc/systemd/system/testlab-clone-id.service\n"),
            "{u}"
        );
        assert!(u.contains("systemd-machine-id-setup\n"), "{u}");
        assert!(u.contains("ssh-keygen -A\n"), "{u}");
        assert!(u.contains("  - [sync]\n"), "{u}");
        let none = cloud_init_user_data("h", "u", "p", &[]);
        assert!(!none.contains("ssh_authorized_keys"));
        let m = cloud_init_meta_data(Uuid::nil(), "h");
        assert!(
            m.contains("instance-id: \"00000000-0000-0000-0000-000000000000\"\n"),
            "{m}"
        );
        assert!(m.contains("local-hostname: \"h\"\n"), "{m}");
        let nc = cloud_init_network_config();
        assert!(nc.contains("version: 2\n"), "{nc}");
        assert!(nc.contains("name: \"e*\"\n"), "{nc}");
        assert!(nc.contains("dhcp4: true\n"), "{nc}");
        assert!(nc.contains("dhcp-identifier: mac\n"), "{nc}");
    }

    #[test]
    fn desktop_build_seed() {
        let u = desktop_build_user_data("tl-golden", "labadmin");
        let body = u
            .strip_prefix("#cloud-config\n")
            .expect("#cloud-config header");
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["hostname"].as_str(), Some("tl-golden"));
        assert_eq!(v["users"].as_array().map(Vec::len), Some(0));
        assert_eq!(v["packages"][0].as_str(), Some("qemu-guest-agent"));
        let script = v["write_files"][0]["content"].as_str().unwrap();
        assert!(script.starts_with("#!/bin/bash\n"));
        assert!(script.contains("apt install -y ubuntu-desktop-minimal"));
        // A package replaced mid-download (404) refreshes the index and retries.
        assert!(script.contains("apt install -y --download-only ubuntu-desktop-minimal"));
        // Clipboard and UI accessibility-tree tools + AT-SPI dconf setting are baked into the image.
        assert!(script.contains("xclip"));
        assert!(script.contains("wmctrl"));
        assert!(script.contains("python3-pyatspi"));
        assert!(script.contains("toolkit-accessibility=true"));
        assert!(script.contains("AutomaticLogin=labadmin"));
        assert!(script.contains("systemctl mask systemd-networkd-wait-online.service"));
        assert!(!script.contains("{{"));
        assert_eq!(v["write_files"][0]["path"].as_str(), Some(LINUX_SETUP_PATH));
        let run = v["runcmd"][1][2].as_str().unwrap();
        assert!(run.contains(LINUX_SETUP_DONE) && run.contains(LINUX_SETUP_LOG));
        // The generalize script makes each clone its own machine.
        for want in [
            "cloud-init clean",
            "truncate -s 0 /etc/machine-id",
            "rm -f /etc/ssh/ssh_host_*",
            "poweroff",
        ] {
            assert!(LINUX_GENERALIZE.contains(want), "{want}");
        }
    }

    #[test]
    fn passwords_meet_windows_complexity() {
        for _ in 0..50 {
            let p = generate_password();
            assert_eq!(p.len(), 16);
            assert!(p.chars().any(|c| c.is_ascii_uppercase()));
            assert!(p.chars().any(|c| c.is_ascii_lowercase()));
            assert!(p.chars().any(|c| c.is_ascii_digit()));
            assert!(p.chars().all(|c| c.is_ascii_alphanumeric()));
        }
        assert_ne!(generate_password(), generate_password());
    }

    #[test]
    fn hostnames() {
        let id = Uuid::parse_str("3f2a0000-0000-0000-0000-000000000000").unwrap();
        assert_eq!(guest_hostname("win11-test", id, true), "WIN11-TEST-3F2A");
        assert_eq!(
            guest_hostname("a-very-long-machine-name", id, true),
            "A-VERY-LON-3F2A"
        );
        assert_eq!(
            guest_hostname("a-very-long-machine-name", id, true).len(),
            15
        );
        assert_eq!(guest_hostname("My_Box.1", id, false), "my-box-1-3f2a");
        assert_eq!(guest_hostname("---", id, false), "tl-3f2a");
    }

    #[tokio::test]
    async fn writes_an_iso_when_xorriso_exists() {
        if !xorriso_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("seed.iso");
        write_iso(
            &iso,
            "cidata",
            &[
                ("user-data", "#cloud-config\n".into()),
                ("sub/x", "y".into()),
            ],
        )
        .await
        .unwrap();
        let bytes = std::fs::read(&iso).unwrap();
        // ISO 9660 primary volume descriptor at 32 KiB, label at offset 40.
        assert_eq!(&bytes[0x8001..0x8006], b"CD001");
        assert!(String::from_utf8_lossy(&bytes[0x8028..0x8048]).starts_with("cidata"));
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no leftovers"
        );
    }

    #[tokio::test]
    async fn write_iso_cancellation_and_errors_leave_zero_leftovers_and_use_private_stage() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("seed.iso");

        // Create a tiny helper script that touches the `-o` .part path and waits until killed
        // when the future is dropped (`kill_on_drop(true)`).
        let helper_dir = tempfile::tempdir().unwrap();
        let helper = helper_dir.path().join("fake-xorriso.sh");
        let (tx, rx) = tokio::sync::oneshot::channel::<(PathBuf, PathBuf)>();

        // 1. Cancellation mid-flight: stage dir (0o700) + secret file (0o600) + .part exist,
        //    then the future is dropped while the child is still running.
        let script = "#!/bin/sh\n\
            out=\"\"\n\
            while [ $# -gt 0 ]; do\n\
                if [ \"$1\" = \"-o\" ]; then shift; out=\"$1\"; fi\n\
                shift\n\
            done\n\
            : > \"$out\"\n\
            exec sleep 60\n";
        std::fs::write(&helper, script).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let iso_for_task = iso.clone();
        let helper_str = helper.to_string_lossy().into_owned();
        let files = [("autounattend.xml", "<secret>pw</secret>".into())];
        let mut fut = Box::pin(write_iso_with_program(
            &helper_str,
            &iso_for_task,
            "TLSEED",
            &files,
            Some(Box::new(move |stage: &Path, tmp: &Path| {
                // Pre-create `.part` so we verify both `.stage-*` and `.part` are cleaned even
                // if dropped before the child finishes writing.
                std::fs::write(tmp, b"partial-iso").unwrap();
                #[cfg(unix)]
                {
                    let stage_mode = std::fs::metadata(stage).unwrap().permissions().mode() & 0o777;
                    assert_eq!(stage_mode, 0o700, "stage dir must be 0o700");
                    let file_mode = std::fs::metadata(stage.join("autounattend.xml"))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777;
                    assert_eq!(file_mode, 0o600, "staged secret file must be 0o600");
                }
                let _ = tx.send((stage.to_path_buf(), tmp.to_path_buf()));
            })),
        ));

        let (stage_path, tmp_path) = tokio::select! {
            res = &mut fut => panic!("expected cancellation before helper exited, got {res:?}"),
            paths = rx => paths.unwrap(),
        };
        assert!(stage_path.exists(), "stage should exist before cancel");
        assert!(tmp_path.exists(), "part file should exist before cancel");
        assert!(
            tmp_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".part"),
            "tmp should be unique .part sibling: {}",
            tmp_path.display()
        );

        // Drop the future: kills child and synchronously removes .stage-* and .part.
        drop(fut);
        assert!(
            !stage_path.exists(),
            ".stage-* must be removed on cancellation"
        );
        assert!(!tmp_path.exists(), ".part must be removed on cancellation");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "zero leftovers after cancellation"
        );

        // 2. Non-zero exit from xorriso also removes .stage-* and .part cleanly.
        let fail_helper = helper_dir.path().join("fail-xorriso.sh");
        let fail_script = "#!/bin/sh\n\
            out=\"\"\n\
            while [ $# -gt 0 ]; do\n\
                if [ \"$1\" = \"-o\" ]; then shift; out=\"$1\"; fi\n\
                shift\n\
            done\n\
            echo partial > \"$out\"\n\
            echo boom >&2\n\
            exit 1\n";
        std::fs::write(&fail_helper, fail_script).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&fail_helper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = write_iso_with_program(
            &fail_helper.to_string_lossy(),
            &iso,
            "TLSEED",
            &[("autounattend.xml", "<secret/>".into())],
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("boom"), "{err}");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "zero leftovers after xorriso failure"
        );
    }
}
