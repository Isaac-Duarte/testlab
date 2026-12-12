//! Integration tests verifying `labd` fails fast at startup with clear errors when configured
//! R2 artifact storage or OIDC authentication cannot be initialized (rather than silently falling
//! back to `LocalFsArtifactStore` or `oidc: None`).

use std::process::{Command, Output};

fn run_labd_with_config(toml_body: &str) -> Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("labd.toml");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("create data_dir");

    // Point `database_url` at an unreachable port so any test that reaches PostgreSQL fails with a
    // DB connection error instead of the expected R2/OIDC backend initialization error.
    let full = format!(
        "data_dir = {:?}\ndatabase_url = \"postgres://testlab:testlab@127.0.0.1:1/testlab\"\n{toml_body}",
        data_dir.display()
    );
    std::fs::write(&cfg_path, full).expect("write labd.toml");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_labd"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LABD_") || k == "DATABASE_URL" {
            cmd.env_remove(k);
        }
    }
    cmd.arg("--config").arg(&cfg_path);
    cmd.output().expect("spawn labd binary")
}

#[test]
fn labd_fails_fast_on_unreadable_r2_secret_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_secret = dir.path().join("missing-r2.secret");
    let output = run_labd_with_config(&format!(
        r#"
[artifacts]
backend = "r2"
endpoint = "https://acct.r2.cloudflarestorage.com"
bucket = "testlab-artifacts"
region = "auto"
access_key_id = "AKIAEXAMPLE"
secret_access_key_file = {:?}
"#,
        missing_secret.display()
    ));

    assert!(
        !output.status.success(),
        "labd must exit non-zero when R2 secret_access_key_file is unreadable"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to initialize configured artifact store"),
        "expected artifact store startup error in stderr, got:\n{stderr}"
    );
    assert!(
        stderr.contains("secret_access_key_file"),
        "expected secret_access_key_file detail in stderr, got:\n{stderr}"
    );
}

#[test]
fn labd_fails_fast_on_unreadable_oidc_secret_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_secret = dir.path().join("missing-oidc.secret");
    let output = run_labd_with_config(&format!(
        r#"
public_origin = "https://lab.example.com"

[auth.oidc]
issuer_url = "https://idp.example.com"
client_id = "testlab"
client_secret_file = {:?}
"#,
        missing_secret.display()
    ));

    assert!(
        !output.status.success(),
        "labd must exit non-zero when OIDC client_secret_file is unreadable"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to initialize configured [auth.oidc] client"),
        "expected OIDC startup error in stderr, got:\n{stderr}"
    );
    assert!(
        stderr.contains("client_secret_file"),
        "expected client_secret_file detail in stderr, got:\n{stderr}"
    );
}

#[test]
fn labd_fails_fast_on_malformed_oidc_issuer_url() {
    let output = run_labd_with_config(
        r#"
public_origin = "https://lab.example.com"

[auth.oidc]
issuer_url = "https://[::1"
client_id = "testlab"
"#,
    );

    assert!(
        !output.status.success(),
        "labd must exit non-zero when OIDC issuer_url is malformed"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to initialize configured [auth.oidc] client"),
        "expected OIDC startup error in stderr, got:\n{stderr}"
    );
    assert!(
        stderr.contains("issuer_url"),
        "expected issuer_url detail in stderr, got:\n{stderr}"
    );
}

#[test]
fn labd_fails_fast_on_r2_missing_bucket() {
    let output = run_labd_with_config(
        r#"
[artifacts]
backend = "r2"
endpoint = "https://acct.r2.cloudflarestorage.com"
region = "auto"
access_key_id = "AKIAEXAMPLE"
secret_access_key = "example-secret-key"
"#,
    );

    assert!(
        !output.status.success(),
        "labd must exit non-zero when R2 bucket is missing"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("bucket"),
        "expected missing R2 bucket detail in stderr, got:\n{stderr}"
    );
}
