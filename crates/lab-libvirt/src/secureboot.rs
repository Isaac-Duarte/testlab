//! Secure Boot key enrollment for Windows UEFI NVRAM templates.
//!
//! Distros ship the Secure Boot OVMF build with an *empty* NVRAM template: a VM booted from
//! it is in Secure Boot "setup mode" (no Platform Key), so Secure Boot isn't enforced and
//! `Confirm-SecureBootUEFI` is False. Fedora and Debian also ship a template with Microsoft's
//! keys enrolled; Arch doesn't. When no such template is installed, Testlab makes one itself
//! from the empty template ([`enroll_microsoft_keys`]), the way `virt-fw-vars --enroll-ms`
//! does:
//!
//! * **PK**: Testlab's own certificate (`certs/testlab-pk.der`; its private key was discarded
//!   when it was made, so nothing can replace the keys from inside a VM, like an OEM PK),
//! * **KEK**: Microsoft Corporation KEK CA 2011 and KEK 2K CA 2023,
//! * **db**: Microsoft Windows Production PCA 2011 and Windows UEFI CA 2023 (Windows boot
//!   manager), Microsoft UEFI CA 2011 and 2023 (third-party: shim, option ROMs),
//! * `SecureBootEnable` = 1, `CustomMode` = 0. No dbx: Windows Update maintains it.
//!
//! The Microsoft certificates are the public ones from <https://www.microsoft.com/pkiops/certs/>
//! (SHA-1 thumbprints are checked by the tests). The variables are written straight into the
//! EDK2 authenticated variable store of the template's firmware volume, which is how
//! OVMF finds them at boot: PK present means user mode, so Secure Boot is enforced.
//!
//! Only the per-machine copy made at create time comes from the template: machines that
//! exist keep the NVRAM they have.

use uuid::{Uuid, uuid};

/// `EFI_GLOBAL_VARIABLE` (PK, KEK).
const GLOBAL: Uuid = uuid!("8be4df61-93ca-11d2-aa0d-00e098032b8c");
/// `EFI_IMAGE_SECURITY_DATABASE_GUID` (db, dbx).
const IMAGE_SECURITY_DB: Uuid = uuid!("d719b2cb-3d3a-4596-a3bc-dad00e67656f");
/// EDK2's `SecureBootEnable` switch.
const SECURE_BOOT_ENABLE: Uuid = uuid!("f0a30bc7-af08-4556-99c4-001009c93a44");
/// EDK2's `CustomMode` switch.
const CUSTOM_MODE: Uuid = uuid!("c076ec0c-7028-4399-a072-71ee5c448b9f");
/// `EFI_CERT_X509_GUID`.
const CERT_X509: Uuid = uuid!("a5c059a1-94e4-4aa7-87b5-ab155c2bf072");
/// Owner of Microsoft's KEK and db entries (as in Microsoft's own signed updates).
const MICROSOFT_OWNER: Uuid = uuid!("77fa9abd-0359-4d32-bd60-28f4e78f784b");
/// Owner of Testlab's PK entry.
const TESTLAB_OWNER: Uuid = uuid!("6e0ab5f9-4f0c-4b7d-9a5e-7465737a6c62");
/// gEfiSystemNvDataFvGuid: the firmware volume holding the variable store.
const NV_DATA_FV: Uuid = uuid!("fff12b8d-7696-4c8b-a985-2747075b4f50");
/// gEfiAuthenticatedVariableGuid: variable store with authenticated variable headers.
const AUTH_VARIABLE_STORE: Uuid = uuid!("aaf32c78-947b-439a-a180-2e144ec37792");

const NV: u32 = 0x01;
const BS: u32 = 0x02;
const RT: u32 = 0x04;
const TIME_BASED_AUTH: u32 = 0x20;

const VAR_START_ID: u16 = 0x55aa;
const VAR_ADDED: u8 = 0x3f;
/// Size of `AUTHENTICATED_VARIABLE_HEADER`.
const AUTH_HEADER: usize = 60;

/// One certificate that goes into a key database.
pub struct Cert {
    pub name: &'static str,
    pub der: &'static [u8],
}

pub const TESTLAB_PK: Cert = Cert {
    name: "Testlab Platform Key",
    der: include_bytes!("../certs/testlab-pk.der"),
};

pub const KEK: [Cert; 2] = [
    Cert {
        name: "Microsoft Corporation KEK CA 2011",
        der: include_bytes!("../certs/MicCorKEKCA2011_2011-06-24.der"),
    },
    Cert {
        name: "Microsoft Corporation KEK 2K CA 2023",
        der: include_bytes!("../certs/microsoft-corporation-kek-2k-ca-2023.der"),
    },
];

pub const DB: [Cert; 4] = [
    Cert {
        name: "Microsoft Windows Production PCA 2011",
        der: include_bytes!("../certs/MicWinProPCA2011_2011-10-19.der"),
    },
    Cert {
        name: "Windows UEFI CA 2023",
        der: include_bytes!("../certs/windows-uefi-ca-2023.der"),
    },
    Cert {
        name: "Microsoft Corporation UEFI CA 2011",
        der: include_bytes!("../certs/MicCorUEFCA2011_2011-06-27.der"),
    },
    Cert {
        name: "Microsoft UEFI CA 2023",
        der: include_bytes!("../certs/microsoft-uefi-ca-2023.der"),
    },
];

/// Version of what [`enroll_microsoft_keys`] writes; part of the generated file's name, so a
/// change makes a new file instead of reusing an old one.
pub const ENROLL_VERSION: u32 = 1;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn guid_at(b: &[u8], o: usize) -> Option<Uuid> {
    Some(Uuid::from_bytes_le(b.get(o..o + 16)?.try_into().ok()?))
}

fn pad4(n: usize) -> usize {
    (4 - n % 4) % 4
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// `EFI_SIGNATURE_LIST`s, one per certificate (they differ in size).
pub fn signature_lists(owner: Uuid, certs: &[&Cert]) -> Vec<u8> {
    let mut out = Vec::new();
    for c in certs {
        let sig_size = 16 + c.der.len();
        out.extend_from_slice(&CERT_X509.to_bytes_le());
        out.extend_from_slice(&((28 + sig_size) as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(sig_size as u32).to_le_bytes());
        out.extend_from_slice(&owner.to_bytes_le());
        out.extend_from_slice(c.der);
    }
    out
}

/// A variable as the store keeps it: `AUTHENTICATED_VARIABLE_HEADER`, name, data. On x86,
/// EDK2 doesn't pad the name or the data (`GET_PAD_SIZE` with `ALIGNMENT` 1); only the next
/// header starts at a multiple of 4 (`HEADER_ALIGN`). Padding the name shifts the data, and
/// OVMF then reads a garbled PK and no db at all (seen live: every boot loader refused).
fn variable(name: &str, vendor: Uuid, attributes: u32, data: &[u8]) -> Vec<u8> {
    let name = utf16z(name);
    let mut v = Vec::with_capacity(AUTH_HEADER + name.len() + data.len() + 8);
    v.extend_from_slice(&VAR_START_ID.to_le_bytes());
    v.push(VAR_ADDED);
    v.push(0);
    v.extend_from_slice(&attributes.to_le_bytes());
    v.extend_from_slice(&0u64.to_le_bytes()); // MonotonicCount
    // EFI_TIME of authenticated variables: 2010-01-01 00:00:00, older than any signed
    // update, so Microsoft's db/dbx updates (time-based, appended) still apply.
    if attributes & TIME_BASED_AUTH != 0 {
        v.extend_from_slice(&2010u16.to_le_bytes());
        v.extend_from_slice(&[1, 1, 0, 0, 0, 0]);
        v.extend_from_slice(&[0; 8]);
    } else {
        v.extend_from_slice(&[0; 16]);
    }
    v.extend_from_slice(&0u32.to_le_bytes()); // PubKeyIndex
    v.extend_from_slice(&(name.len() as u32).to_le_bytes());
    v.extend_from_slice(&(data.len() as u32).to_le_bytes());
    v.extend_from_slice(&vendor.to_bytes_le());
    debug_assert_eq!(v.len(), AUTH_HEADER);
    v.extend_from_slice(&name);
    v.extend_from_slice(data);
    // The next header is 4-aligned; the gap stays erased flash (0xff), as EDK2 leaves it.
    v.resize(v.len() + pad4(v.len()), 0xff);
    v
}

/// A variable found in a store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredVariable {
    pub name: String,
    pub vendor: Uuid,
    pub attributes: u32,
    pub state: u8,
    pub data: Vec<u8>,
}

/// Where the variable store is and what is in it.
struct Store {
    /// Offset of the first byte after the last variable (aligned).
    end: usize,
    /// Offset just past the store.
    limit: usize,
    vars: Vec<StoredVariable>,
}

fn parse_store(fd: &[u8]) -> Result<Store, String> {
    let bad = |what: &str| format!("not an OVMF variable store: {what}");
    if fd.get(40..44) != Some(b"_FVH") {
        return Err(bad("no firmware volume header"));
    }
    if guid_at(fd, 16) != Some(NV_DATA_FV) {
        return Err(bad("the firmware volume isn't the NV data volume"));
    }
    let hl = u16_at(fd, 48).ok_or_else(|| bad("short header"))? as usize;
    match guid_at(fd, hl) {
        Some(g) if g == AUTH_VARIABLE_STORE => {}
        Some(_) => return Err(bad("the store doesn't hold authenticated variables")),
        None => return Err(bad("short store header")),
    }
    let size_off = hl
        .checked_add(16)
        .ok_or_else(|| bad("store header offset overflow"))?;
    let size = u32_at(fd, size_off).ok_or_else(|| bad("short store header"))? as usize;
    let fmt_off = hl
        .checked_add(20)
        .ok_or_else(|| bad("store header offset overflow"))?;
    let state_off = hl
        .checked_add(21)
        .ok_or_else(|| bad("store header offset overflow"))?;
    if fd.get(fmt_off) != Some(&0x5a) || fd.get(state_off) != Some(&0xfe) {
        return Err(bad("the store isn't formatted and healthy"));
    }
    let limit = hl
        .checked_add(size)
        .ok_or_else(|| bad("store size overflow"))?;
    if limit > fd.len() {
        return Err(bad("the store is larger than the file"));
    }
    let raw_off = hl
        .checked_add(28)
        .ok_or_else(|| bad("store header offset overflow"))?;
    let mut off = raw_off
        .checked_add(pad4(raw_off))
        .ok_or_else(|| bad("store header alignment overflow"))?;
    if off > limit {
        return Err(bad("variable store smaller than header"));
    }
    let mut vars = Vec::new();
    while off
        .checked_add(AUTH_HEADER)
        .is_some_and(|hdr_end| hdr_end <= limit)
        && u16_at(fd, off) == Some(VAR_START_ID)
    {
        let state = fd[off + 2];
        let attributes = u32_at(fd, off + 4).unwrap_or(0);
        let name_size = u32_at(fd, off + 36).unwrap_or(0) as usize;
        let data_size = u32_at(fd, off + 40).unwrap_or(0) as usize;
        let vendor = guid_at(fd, off + 44).unwrap_or_default();
        let name_at = off
            .checked_add(AUTH_HEADER)
            .ok_or_else(|| bad("variable header overflow"))?;
        let data_at = name_at
            .checked_add(name_size)
            .ok_or_else(|| bad("variable name size overflow"))?;
        let end = data_at
            .checked_add(data_size)
            .ok_or_else(|| bad("variable data size overflow"))?;
        let next = end
            .checked_add(pad4(end))
            .ok_or_else(|| bad("variable alignment overflow"))?;
        if next > limit {
            return Err(bad("a variable runs past the end of the store"));
        }
        let name: Vec<u16> = fd[name_at..data_at]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|c| *c != 0)
            .collect();
        vars.push(StoredVariable {
            name: String::from_utf16_lossy(&name),
            vendor,
            attributes,
            state,
            data: fd[data_at..end].to_vec(),
        });
        off = next;
    }
    if fd[off..limit].iter().any(|b| *b != 0xff) {
        return Err(bad("unexpected data after the last variable"));
    }
    Ok(Store {
        end: off,
        limit,
        vars,
    })
}

/// The live (added, not deleted) variables of an OVMF NVRAM image.
pub fn read_variables(fd: &[u8]) -> Result<Vec<StoredVariable>, String> {
    Ok(parse_store(fd)?
        .vars
        .into_iter()
        .filter(|v| v.state == VAR_ADDED)
        .collect())
}

/// A copy of the (raw) OVMF NVRAM template `template` with Microsoft's Secure Boot keys
/// enrolled (see the module docs). Refuses a template that has keys already.
pub fn enroll_microsoft_keys(template: &[u8]) -> Result<Vec<u8>, String> {
    let store = parse_store(template)?;
    let key_vars = ["PK", "KEK", "db", "dbx"];
    if let Some(v) = store
        .vars
        .iter()
        .find(|v| v.state == VAR_ADDED && key_vars.contains(&v.name.as_str()))
    {
        return Err(format!("the template already has {} set", v.name));
    }
    let auth = NV | BS | RT | TIME_BASED_AUTH;
    let kek: Vec<&Cert> = KEK.iter().collect();
    let db: Vec<&Cert> = DB.iter().collect();
    let mut add = Vec::new();
    add.extend(variable(
        "PK",
        GLOBAL,
        auth,
        &signature_lists(TESTLAB_OWNER, &[&TESTLAB_PK]),
    ));
    add.extend(variable(
        "KEK",
        GLOBAL,
        auth,
        &signature_lists(MICROSOFT_OWNER, &kek),
    ));
    add.extend(variable(
        "db",
        IMAGE_SECURITY_DB,
        auth,
        &signature_lists(MICROSOFT_OWNER, &db),
    ));
    add.extend(variable(
        "SecureBootEnable",
        SECURE_BOOT_ENABLE,
        NV | BS,
        &[1],
    ));
    add.extend(variable("CustomMode", CUSTOM_MODE, NV | BS, &[0]));
    if store.end + add.len() > store.limit {
        return Err("the variable store has no room for the keys".into());
    }
    let mut out = template.to_vec();
    out[store.end..store.end + add.len()].copy_from_slice(&add);
    Ok(out)
}

/// File name of the generated template for a template with this SHA-256 (hex).
pub fn generated_name(template_sha256_hex: &str) -> String {
    let prefix: String = template_sha256_hex.chars().take(12).collect();
    format!("OVMF_VARS.testlab-ms-v{ENROLL_VERSION}.{prefix}.fd")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty store laid out like edk2-ovmf's `OVMF_VARS.4m.fd` (header part only, smaller).
    fn empty_template() -> Vec<u8> {
        let mut fd = vec![0u8; 0x48];
        fd[16..32].copy_from_slice(&NV_DATA_FV.to_bytes_le());
        fd[32..40].copy_from_slice(&0x84000u64.to_le_bytes());
        fd[40..44].copy_from_slice(b"_FVH");
        fd[48..50].copy_from_slice(&0x48u16.to_le_bytes());
        let size = 0x10000u32;
        let mut store = AUTH_VARIABLE_STORE.to_bytes_le().to_vec();
        store.extend_from_slice(&size.to_le_bytes());
        store.extend_from_slice(&[0x5a, 0xfe, 0, 0, 0, 0, 0, 0]);
        fd.extend_from_slice(&store);
        fd.resize(0x48 + size as usize, 0xff);
        // The FTW area after the store, untouched.
        fd.extend_from_slice(&[0x2b; 64]);
        fd
    }

    fn sha1_hex(der: &[u8]) -> String {
        // Tiny SHA-1, only for the thumbprint checks below.
        let mut h: [u32; 5] = [
            0x6745_2301,
            0xEFCD_AB89,
            0x98BA_DCFE,
            0x1032_5476,
            0xC3D2_E1F0,
        ];
        let mut msg = der.to_vec();
        let bits = (der.len() as u64) * 8;
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bits.to_be_bytes());
        for chunk in msg.chunks(64) {
            let mut w = [0u32; 80];
            for i in 0..16 {
                w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                    20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                    _ => (b ^ c ^ d, 0xCA62_C1D6),
                };
                let t = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(*wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = t;
            }
            for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
                *x = x.wrapping_add(y);
            }
        }
        let mut out = String::with_capacity(40);
        for word in h {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{word:08x}"));
        }
        out
    }

    #[test]
    fn microsoft_certificates_are_the_published_ones() {
        // Thumbprints Microsoft publishes for its Secure Boot certificates.
        let want = [
            (
                "Microsoft Corporation KEK CA 2011",
                "31590bfd89c9d74ed087dfac66334b3931254b30",
            ),
            (
                "Microsoft Corporation KEK 2K CA 2023",
                "459ab6fb5e284d272d5e3e6abc8ed663829d632b",
            ),
            (
                "Microsoft Windows Production PCA 2011",
                "580a6f4cc4e4b669b9ebdc1b2b3e087b80d0678d",
            ),
            (
                "Windows UEFI CA 2023",
                "45a0fa32604773c82433c3b7d59e7466b3ac0c67",
            ),
            (
                "Microsoft Corporation UEFI CA 2011",
                "46def63b5ce61cf8ba0de2e6639c1019d0ed14f3",
            ),
            (
                "Microsoft UEFI CA 2023",
                "b5eeb4a6706048073f0ed296e7f580a790b59eaa",
            ),
        ];
        for c in KEK.iter().chain(DB.iter()) {
            let (_, thumb) = want.iter().find(|(n, _)| *n == c.name).unwrap();
            assert_eq!(&sha1_hex(c.der), thumb, "{}", c.name);
        }
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn enrolls_keys_into_an_empty_store() {
        let t = empty_template();
        assert!(read_variables(&t).unwrap().is_empty());
        let out = enroll_microsoft_keys(&t).unwrap();
        assert_eq!(out.len(), t.len());
        // Header and the area after the store are untouched.
        assert_eq!(out[..0x64], t[..0x64]);
        assert_eq!(out[out.len() - 64..], t[t.len() - 64..]);
        let vars = read_variables(&out).unwrap();
        let names: Vec<&str> = vars.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["PK", "KEK", "db", "SecureBootEnable", "CustomMode"]);
        let pk = &vars[0];
        assert_eq!(pk.vendor, GLOBAL);
        assert_eq!(pk.attributes, 0x27);
        // One EFI_SIGNATURE_LIST holding the PK certificate.
        assert_eq!(
            Uuid::from_bytes_le(pk.data[..16].try_into().unwrap()),
            CERT_X509
        );
        assert_eq!(u32_at(&pk.data, 16).unwrap() as usize, pk.data.len());
        assert_eq!(&pk.data[28 + 16..], TESTLAB_PK.der);
        assert_eq!(vars[2].vendor, IMAGE_SECURITY_DB);
        // db: 4 lists, each list size adds up.
        let mut o = 0;
        let mut n = 0;
        while o < vars[2].data.len() {
            o += u32_at(&vars[2].data, o + 16).unwrap() as usize;
            n += 1;
        }
        assert_eq!((o, n), (vars[2].data.len(), 4));
        assert_eq!(vars[3].data, [1]);
        assert_eq!(vars[3].attributes, 0x03);
        assert_eq!(vars[4].data, [0]);
        // Variables are 4-byte aligned.
        assert!(enroll_microsoft_keys(&out).unwrap_err().contains("PK"));
    }

    #[test]
    fn layout_is_edk2s() {
        // As OVMF itself wrote SecureBootEnable (seen in a VM's NVRAM): 60-byte header,
        // 34-byte name, 1 data byte, one 0xff, next header at the next multiple of 4.
        let v = variable("SecureBootEnable", SECURE_BOOT_ENABLE, NV | BS, &[1]);
        assert_eq!(v.len(), 96);
        assert_eq!(v[60 + 34], 1);
        assert_eq!(v[95], 0xff);
        assert_eq!(u32_at(&v, 36), Some(34));
        // PK: the data follows the 6-byte name directly.
        let t = empty_template();
        let out = enroll_microsoft_keys(&t).unwrap();
        let pk_data = 0x64 + 60 + 6;
        assert_eq!(&out[0x64 + 60..pk_data], &utf16z("PK")[..]);
        assert_eq!(
            Uuid::from_bytes_le(out[pk_data..pk_data + 16].try_into().unwrap()),
            CERT_X509
        );
        let pk_len = u32_at(&out, 0x64 + 40).unwrap() as usize;
        let next = (pk_data + pk_len).div_ceil(4) * 4;
        assert_eq!(u16_at(&out, next), Some(VAR_START_ID));
    }

    #[test]
    fn same_input_same_output() {
        let t = empty_template();
        assert_eq!(
            enroll_microsoft_keys(&t).unwrap(),
            enroll_microsoft_keys(&t).unwrap()
        );
    }

    #[test]
    fn refuses_what_isnt_a_store() {
        assert!(enroll_microsoft_keys(&[0u8; 4096]).is_err());
        let mut t = empty_template();
        t[0x48] ^= 1; // another store GUID
        assert!(enroll_microsoft_keys(&t).is_err());
        let mut t = empty_template();
        t[0x200] = 0; // garbage after the (empty) variable list
        assert!(enroll_microsoft_keys(&t).is_err());

        // Corrupt store with size < 28 (off > limit) must return Err, never panic on fd[off..limit].
        for bad_size in [0u32, 16u32, 27u32] {
            let mut t = empty_template();
            t[0x48 + 16..0x48 + 20].copy_from_slice(&bad_size.to_le_bytes());
            assert!(read_variables(&t).is_err());
            assert!(enroll_microsoft_keys(&t).is_err());
        }
    }

    #[test]
    fn host_template_if_present() {
        // The reference host's edk2-ovmf template: an empty store with room for the keys.
        let p = std::path::Path::new("/usr/share/edk2/x64/OVMF_VARS.4m.fd");
        let Ok(t) = std::fs::read(p) else { return };
        let out = enroll_microsoft_keys(&t).unwrap();
        assert_eq!(read_variables(&out).unwrap().len(), 5);
    }

    #[test]
    fn generated_names() {
        assert_eq!(
            generated_name("0123456789abcdef"),
            "OVMF_VARS.testlab-ms-v1.0123456789ab.fd"
        );
        // Non-ASCII input must never panic on UTF-8 byte boundary slicing.
        let unicode = generated_name("éééééééééééééé");
        assert_eq!(
            unicode,
            format!("OVMF_VARS.testlab-ms-v1.{}.fd", "é".repeat(12))
        );
    }
}
