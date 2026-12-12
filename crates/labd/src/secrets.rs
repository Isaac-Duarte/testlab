//! Secrets at rest: agent registration codes and guest passwords are sealed with
//! ChaCha20-Poly1305 under a 32-byte key kept in a file outside the database
//! (`key_file`, default `/etc/labd/key`; created with mode 0600 on first start).
//!
//! A sealed value is `v1:` + base64(nonce ‖ ciphertext). Each value is bound to its purpose
//! (e.g. `guest_password:<machine id>`) as associated data, so a sealed value copied to
//! another row or column doesn't open.
//!
//! Losing the key means re-entering every registration code (guest passwords of existing
//! machines become unreadable; the machines still work). Back the key file up with the
//! database: deploy/README.md says how.
//!
//! [`redact`] / [`redact_bytes`] scrub known secret values out of text and files before
//! anything is logged or handed out.

use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, Generate, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use lab_core::{LabError, LabResult};
use zeroize::Zeroizing;

use crate::db::Db;
use crate::error::internal;

const PREFIX: &str = "v1:";
const NONCE_LEN: usize = 12;

/// What a redacted secret is replaced with.
pub const REDACTED: &str = "<redacted>";

/// The key that seals and opens secrets. Cheap to share (`Arc`).
pub struct SecretBox {
    cipher: ChaCha20Poly1305,
    path: PathBuf,
}

impl std::fmt::Debug for SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretBox")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// How [`SecretBox::load_or_create`] got its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOrigin {
    Loaded,
    Created,
}

impl SecretBox {
    /// A box with a random key that lives only in memory (tests).
    pub fn ephemeral() -> Self {
        let key = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
        Self::from_key(&key, Path::new("(in memory)"))
    }

    /// Read the key file, or create it (32 random bytes, hex, mode 0600) if it's missing.
    pub fn load_or_create(path: &Path) -> anyhow::Result<(Self, KeyOrigin)> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let text = Zeroizing::new(text);
                warn_if_readable_by_others(path);
                let key = parse_key(&text).map_err(|e| {
                    anyhow::anyhow!(
                        "the key file {} is damaged: {e}. Restore it from your backup (see deploy/README.md, \"Backing up the key\"). Moving it away makes labd create a new key, and then every registration code must be entered again.",
                        path.display()
                    )
                })?;
                Ok((Self::from_key(&key, path), KeyOrigin::Loaded))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
                write_new_key(path, &key[..])?;
                Ok((Self::from_key(&key, path), KeyOrigin::Created))
            }
            Err(e) => Err(anyhow::anyhow!(
                "can't read the key file {}: {e}. labd needs it to read registration codes and guest passwords; check it's readable by the labd user.",
                path.display()
            )),
        }
    }

    fn from_key(key: &Zeroizing<[u8; 32]>, path: &Path) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new((&**key).into()),
            path: path.to_owned(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Seal `plaintext` for `purpose` (e.g. `agent_code:<profile id>`).
    pub fn seal(&self, purpose: &str, plaintext: &str) -> LabResult<String> {
        let nonce = Nonce::generate();
        let ct = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: purpose.as_bytes(),
                },
            )
            .map_err(|_| LabError::Other("couldn't encrypt a secret".into()))?;
        let mut raw = nonce.to_vec();
        raw.extend_from_slice(&ct);
        Ok(format!("{PREFIX}{}", B64.encode(raw)))
    }

    /// Open a value made by [`seal`](Self::seal) for the same `purpose`.
    pub fn open(&self, purpose: &str, sealed: &str) -> LabResult<String> {
        let undecryptable = || LabError::Conflict {
            message: "A stored secret can't be decrypted with this server's key".into(),
            hint: Some(format!(
                "The key file ({}) was replaced or doesn't match the database. Restore the original key from backup, or (for an agent profile) enter the registration code again.",
                self.path.display()
            )),
        };
        let raw = sealed
            .strip_prefix(PREFIX)
            .and_then(|b| B64.decode(b).ok())
            .filter(|r| r.len() > NONCE_LEN)
            .ok_or_else(undecryptable)?;
        let (nonce, ct) = raw.split_at(NONCE_LEN);
        let pt = self
            .cipher
            .decrypt(
                &Nonce::from(<[u8; NONCE_LEN]>::try_from(nonce).map_err(|_| undecryptable())?),
                Payload {
                    msg: ct,
                    aad: purpose.as_bytes(),
                },
            )
            .map_err(|_| undecryptable())?;
        String::from_utf8(pt).map_err(|_| undecryptable())
    }
}

pub fn is_sealed(v: &str) -> bool {
    v.starts_with(PREFIX)
}

fn parse_key(text: &str) -> Result<Zeroizing<[u8; 32]>, String> {
    let bytes = Zeroizing::new(hex::decode(text.trim()).map_err(|_| "it isn't hex".to_owned())?);
    <[u8; 32]>::try_from(bytes.as_slice())
        .map(Zeroizing::new)
        .map_err(|_| format!("it holds {} bytes instead of 32", bytes.len()))
}

fn write_new_key(path: &Path, key: &[u8]) -> anyhow::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).map_err(|e| {
            anyhow::anyhow!(
                "can't create {} for the key file: {e}. Create it (owned by the labd user) or set key_file / LABD_KEY_FILE to a writable path.",
                dir.display()
            )
        })?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| {
        anyhow::anyhow!(
            "can't create the key file {}: {e}. Check labd may write there, or set key_file / LABD_KEY_FILE.",
            path.display()
        )
    })?;
    let encoded = Zeroizing::new(hex::encode(key));
    writeln!(f, "{}", *encoded)?;
    f.sync_all()?;
    Ok(())
}

fn warn_if_readable_by_others(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = std::fs::metadata(path)
            && m.permissions().mode() & 0o077 != 0
        {
            tracing::warn!(
                key_file = %path.display(),
                "the key file can be read by other users; run: chmod 600 {}",
                path.display()
            );
        }
    }
}

// ---------- redaction ----------

/// Secret values worth scrubbing (skips empty and very short ones, which would mangle text),
/// ordered longest-first so shorter substrings cannot leave fragments of longer secrets unredacted.
fn scrubbable<'a>(secrets: &'a [&'a str]) -> Vec<&'a str> {
    let mut vals: Vec<&'a str> = secrets
        .iter()
        .copied()
        .filter(|s| s.trim().len() >= 3)
        .collect();
    vals.sort_by_key(|s| std::cmp::Reverse(s.len()));
    vals.dedup();
    vals
}

/// `text` with every secret replaced by [`REDACTED`].
pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for s in scrubbable(secrets) {
        if out.contains(s) {
            out = out.replace(s, REDACTED);
        }
    }
    out
}

/// A [`LabError`] whose message and hint have the secrets scrubbed.
pub fn redact_error(e: LabError, secrets: &[&str]) -> LabError {
    let message = redact(&e.to_string(), secrets);
    let hint = e.hint().map(|h| redact(h, secrets));
    let field = e.field().map(str::to_owned);
    match e {
        LabError::NotFound { .. } => LabError::NotFound { what: message },
        LabError::Invalid { .. } => LabError::Invalid {
            message,
            hint,
            field,
        },
        LabError::Capacity { .. } => LabError::Capacity { message, hint },
        LabError::Conflict { .. } => LabError::Conflict { message, hint },
        LabError::Forbidden { .. } => LabError::Forbidden { message, hint },
        LabError::Backend { .. } => LabError::Backend {
            message: message
                .strip_prefix("backend error: ")
                .unwrap_or(&message)
                .to_owned(),
            hint,
        },
        LabError::Unsupported { action, hint } => LabError::Unsupported {
            action: redact(&action, secrets),
            hint: hint.map(|h| redact(&h, secrets)),
        },
        LabError::Unauthenticated { hint } => LabError::Unauthenticated {
            hint: redact(&hint, secrets),
        },
        LabError::Other(_) => LabError::Other(message.into()),
    }
}

/// Scrub secrets out of a file's bytes, in UTF-8 and UTF-16LE (Windows logs, e.g. MSI's).
/// Returns how many occurrences were replaced.
pub fn redact_bytes(data: &mut Vec<u8>, secrets: &[&str]) -> usize {
    let mut n = 0;
    for s in scrubbable(secrets) {
        let utf8 = s.as_bytes().to_vec();
        n += replace_all(data, &utf8, REDACTED.as_bytes());
        let utf16: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let red16: Vec<u8> = REDACTED.encode_utf16().flat_map(u16::to_le_bytes).collect();
        n += replace_all(data, &utf16, &red16);
    }
    n
}

fn replace_all(data: &mut Vec<u8>, needle: &[u8], with: &[u8]) -> usize {
    if needle.is_empty() || data.len() < needle.len() {
        return 0;
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    let mut n = 0;
    while i < data.len() {
        if data[i..].starts_with(needle) {
            out.extend_from_slice(with);
            i += needle.len();
            n += 1;
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    if n > 0 {
        *data = out;
    }
    n
}

// ---------- legacy plaintext guest password migration ----------

pub fn guest_password_purpose(machine_id: &str) -> String {
    format!("guest_password:{machine_id}")
}

/// Seal any legacy guest passwords still stored in plain text (migration 0004 added the
/// `password_sealed` flag). Runs at every start and returns how many rows were sealed.
pub async fn seal_plaintext_guest_passwords(db: &Db, sb: &SecretBox) -> LabResult<u64> {
    let rows: Vec<(uuid::Uuid, String)> = sqlx::query_as(
        "SELECT machine_id, password FROM machine_guest WHERE password_sealed = FALSE",
    )
    .fetch_all(db)
    .await
    .map_err(internal)?;
    let mut n = 0;
    for (id, pw) in rows {
        let sealed = sb.seal(&guest_password_purpose(&id.to_string()), &pw)?;
        sqlx::query(
            "UPDATE machine_guest SET password = $2, password_sealed = TRUE
             WHERE machine_id = $1 AND password_sealed = FALSE",
        )
        .bind(id)
        .bind(sealed)
        .execute(db)
        .await
        .map_err(internal)?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_purpose_binding() {
        let b = SecretBox::ephemeral();
        let s = b.seal("agent_code:1", "ABCD-1234").unwrap();
        assert!(is_sealed(&s));
        assert!(!s.contains("ABCD-1234"));
        assert_ne!(
            s,
            b.seal("agent_code:1", "ABCD-1234").unwrap(),
            "random nonce"
        );
        assert_eq!(b.open("agent_code:1", &s).unwrap(), "ABCD-1234");
        // Another purpose, another key, or a tampered value don't open.
        assert!(b.open("agent_code:2", &s).is_err());
        assert!(SecretBox::ephemeral().open("agent_code:1", &s).is_err());
        let mut bad = s;
        bad.pop();
        bad.push('A');
        assert!(b.open("agent_code:1", &bad).is_err());
        let e = b.open("agent_code:1", "plain").unwrap_err();
        assert_eq!(e.code(), "conflict");
        assert!(e.hint().unwrap().contains("key file"));
    }

    #[test]
    fn key_file_created_0600_and_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/key");
        let (a, o) = SecretBox::load_or_create(&path).unwrap();
        assert_eq!(o, KeyOrigin::Created);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let sealed = a.seal("p", "secret").unwrap();
        let (b, o) = SecretBox::load_or_create(&path).unwrap();
        assert_eq!(o, KeyOrigin::Loaded);
        assert_eq!(b.open("p", &sealed).unwrap(), "secret");
        std::fs::write(&path, "nothex").unwrap();
        let e = SecretBox::load_or_create(&path).unwrap_err().to_string();
        assert!(e.contains("damaged") && e.contains("backup"), "{e}");
    }

    #[test]
    fn redaction() {
        let s = ["T3NANT", "C0DE-99", ""];
        assert_eq!(
            redact("TENANT=T3NANT DEVREGCODE=C0DE-99", &s),
            "TENANT=<redacted> DEVREGCODE=<redacted>"
        );
        assert_eq!(redact("nothing here", &s), "nothing here");
        let e = redact_error(LabError::backend("x C0DE-99 y", Some("T3NANT")), &s);
        assert_eq!(e.to_string(), "backend error: x <redacted> y");
        assert_eq!(e.hint(), Some("<redacted>"));

        let mut utf8 = b"a C0DE-99 b".to_vec();
        let mut utf16: Vec<u8> = "x=C0DE-99;t=T3NANT"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(redact_bytes(&mut utf8, &s), 1);
        assert_eq!(utf8, b"a <redacted> b");
        assert_eq!(redact_bytes(&mut utf16, &s), 2);
        let back = String::from_utf16(
            &utf16
                .chunks(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(back, "x=<redacted>;t=<redacted>");
    }

    #[test]
    fn redaction_orders_longest_first_and_redacts_all_error_variants() {
        // Shorter substring secret listed first must not leak the suffix of the longer secret.
        let secrets = ["secret", "secret-full-token-999"];
        assert_eq!(
            redact("token=secret-full-token-999 short=secret", &secrets),
            "token=<redacted> short=<redacted>"
        );

        let mut bytes = b"token=secret-full-token-999 short=secret".to_vec();
        let n = redact_bytes(&mut bytes, &secrets);
        assert_eq!(n, 2);
        assert_eq!(bytes, b"token=<redacted> short=<redacted>");

        let mut utf16: Vec<u8> = "token=secret-full-token-999"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let n16 = redact_bytes(&mut utf16, &secrets);
        assert_eq!(n16, 1);
        let decoded = String::from_utf16(
            &utf16
                .chunks(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(decoded, "token=<redacted>");

        let unsup = redact_error(
            LabError::Unsupported {
                action: "run secret-full-token-999".into(),
                hint: Some("do not pass secret".into()),
            },
            &secrets,
        );
        assert!(!unsup.to_string().contains("secret"), "{unsup}");
        assert_eq!(unsup.hint(), Some("do not pass <redacted>"));

        let unauth = redact_error(
            LabError::Unauthenticated {
                hint: "bad secret-full-token-999".into(),
            },
            &secrets,
        );
        assert_eq!(unauth.hint(), Some("bad <redacted>"));
    }
}
