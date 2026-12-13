//! `lab-node join <server_url>`: zero-restart worker node enrollment (§7.3).
//!
//! Flow:
//! 1. Resolve one-time join token from `--token`, `--token-stdin`, or `LAB_JOIN_TOKEN` (never URL
//!    query strings).
//! 2. Run role-scoped `lab-node doctor` preflight (unless `--skip-doctor`).
//! 3. Send `POST /api/node/join` with `Authorization: Bearer <join_token>` + hardware manifest.
//! 4. Write `0600` persistent node token + `config.toml`.
//! 5. Verify live WebSocket Protocol v2 `Hello`/`Welcome` handshake (15s timeout).
//! 6. Optionally install and start the OS service (unless `--no-service`).

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::{SinkExt as _, StreamExt as _};
use lab_core::{
    NodeCapabilities, NodeCapacity, NodeJoinRequest, NodeJoinResponse, OsFamily, ProviderKind,
};
use lab_node_proto::protocol::{HANDSHAKE_TIMEOUT, NodeMessage, PROTOCOL_VERSION};
use lab_node_worker::client::build_ws_tls_config;
use tokio_tungstenite::tungstenite::Message as TungMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use zeroize::Zeroizing;

use crate::config::{
    WorkerConfig, server_url_to_http_base, server_url_to_ws_url, write_secret_file_0600,
};
use crate::doctor;
use crate::http::build_control_client;
use crate::service;

/// Options for executing `lab-node join`.
#[derive(Debug, Clone)]
pub struct JoinOptions {
    pub server_url: String,
    pub token: Option<String>,
    pub token_stdin: bool,
    pub node_name: Option<String>,
    pub config_path: PathBuf,
    pub token_path: PathBuf,
    pub data_dir: PathBuf,
    pub ca_cert: Option<PathBuf>,
    pub insecure_http: bool,
    pub allow_storage_origin: Option<String>,
    pub local_artifact_dir: Option<PathBuf>,
    pub memory_reserve_mib: Option<u64>,
    pub max_vms: Option<u32>,
    pub cf_client_id: Option<String>,
    pub cf_client_secret_file: Option<PathBuf>,
    pub skip_doctor: bool,
    pub no_service: bool,
}

/// Probe initial host capabilities advertised in `POST /api/node/join`.
pub fn local_capabilities() -> NodeCapabilities {
    #[cfg(target_os = "linux")]
    {
        NodeCapabilities {
            live_snapshots: true,
            hibernate: true,
            send_key: true,
            send_mouse: true,
            net_offline: true,
            net_isolated: true,
            net_slow_tc: lab_libvirt::node_probe::has_cap_net_admin(),
            flatten_disk: true,
            archive_export: true,
            domain_stats: true,
            cdrom_media: true,
            remote_update: false,
        }
    }
    #[cfg(target_os = "macos")]
    {
        NodeCapabilities {
            hibernate: true,
            ..NodeCapabilities::default()
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        NodeCapabilities::default()
    }
}

/// Resolve the one-time join token from `--token`, `--token-stdin`, or `LAB_JOIN_TOKEN` env.
pub fn resolve_join_token(
    cli_token: Option<&str>,
    token_stdin: bool,
    stdin: &mut dyn BufRead,
    env_token: Option<String>,
) -> anyhow::Result<Zeroizing<String>> {
    let raw = if let Some(t) = cli_token {
        t.to_owned()
    } else if token_stdin {
        let mut line = String::new();
        stdin
            .read_line(&mut line)
            .context("failed to read join token from stdin")?;
        line
    } else if let Some(t) = env_token {
        t
    } else {
        bail!("missing join token: pass --token <token>, --token-stdin, or set LAB_JOIN_TOKEN");
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("join token must not be empty");
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

/// Detect the local host provider kind, supported OSes, and hostname.
pub fn local_provider_kind() -> ProviderKind {
    #[cfg(target_os = "macos")]
    {
        ProviderKind::Tart
    }
    #[cfg(not(target_os = "macos"))]
    {
        ProviderKind::Libvirt
    }
}

/// Detect supported guest OS families for this platform.
pub fn local_supported_os() -> Vec<OsFamily> {
    #[cfg(target_os = "macos")]
    {
        vec![OsFamily::MacOs]
    }
    #[cfg(not(target_os = "macos"))]
    {
        vec![OsFamily::Windows, OsFamily::Linux]
    }
}

/// Detect host hostname best-effort.
pub fn local_hostname() -> String {
    #[cfg(target_os = "linux")]
    {
        lab_libvirt::node_probe::read_hostname()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "lab-node".into())
    }
}

/// Origin-pin `NodeJoinResponse.ws_url` against the operator-supplied `http_base` server URL.
///
/// Enforces matching `(host, port)` and requires `wss://` whenever `http_base` uses `https://`
/// so a compromised response or misconfigured proxy cannot redirect `node_token` and
/// `CF-Access-Client-Secret` to an attacker-controlled or unintended origin.
pub fn pin_ws_url_to_server(
    http_base: &str,
    joined_ws_url: &str,
    insecure_http: bool,
) -> anyhow::Result<String> {
    if joined_ws_url.trim().is_empty() {
        return server_url_to_ws_url(http_base, insecure_http);
    }
    let validated = crate::config::validate_server_url(joined_ws_url, insecure_http)?;
    let base = reqwest::Url::parse(http_base)
        .with_context(|| format!("invalid server URL {http_base:?}"))?;
    let ws = reqwest::Url::parse(&validated)
        .with_context(|| format!("invalid WebSocket URL {validated:?}"))?;

    match (base.scheme(), ws.scheme()) {
        ("https", "wss") | ("http", "ws" | "wss") => {}
        ("https", other) => {
            bail!(
                "refusing WebSocket scheme {other:?} returned by controller for HTTPS server {http_base:?}; expected wss://"
            );
        }
        (_, other) => {
            bail!("refusing non-WebSocket scheme {other:?} in controller ws_url {validated:?}");
        }
    }

    if ws.host_str() != base.host_str()
        || ws.port_or_known_default() != base.port_or_known_default()
    {
        bail!(
            "controller returned ws_url {validated:?} whose origin does not match server URL {http_base:?}"
        );
    }
    Ok(validated)
}

/// Run the full `lab-node join` onboarding flow.
pub async fn run_join(
    opts: JoinOptions,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
) -> anyhow::Result<WorkerConfig> {
    let env_token = std::env::var("LAB_JOIN_TOKEN").ok();
    let join_token = resolve_join_token(opts.token.as_deref(), opts.token_stdin, stdin, env_token)?;

    let http_base = server_url_to_http_base(&opts.server_url, opts.insecure_http)?;

    // 1. Preflight doctor check unless explicitly skipped.
    if !opts.skip_doctor {
        let checks = doctor::collect_checks(&opts.data_dir).await;
        let code = lab_core::doctor::report::exit_code(&checks);
        if code == 2 {
            doctor::render_results(&checks, false, false, out)?;
            bail!(
                "preflight doctor check failed; resolve the failures above or pass --skip-doctor to override"
            );
        }
    }

    let defaults = WorkerConfig::default();
    let memory_reserve_mib = opts
        .memory_reserve_mib
        .unwrap_or(defaults.memory_reserve_mib);
    let max_vms = opts.max_vms.or(defaults.max_vms);
    let hostname = local_hostname();

    // 2. Exchange one-time join token at POST /api/node/join (token strictly in Authorization header).
    let client = build_control_client(opts.ca_cert.as_deref())?;
    let join_url = format!("{http_base}/api/node/join");
    let body = NodeJoinRequest {
        name: opts.node_name.clone(),
        hostname: hostname.clone(),
        provider: local_provider_kind(),
        arch: std::env::consts::ARCH.to_owned(),
        node_version: env!("CARGO_PKG_VERSION").to_owned(),
        capabilities: local_capabilities(),
        memory_reserve_mib: Some(memory_reserve_mib),
        max_vms,
        labels: Vec::new(),
    };

    let mut req = client
        .post(&join_url)
        .bearer_auth(join_token.as_str())
        .json(&body);

    let cf_service_token = match (&opts.cf_client_id, &opts.cf_client_secret_file) {
        (Some(cid), Some(sec_path)) => {
            let secret = crate::config::read_secret_file(sec_path)?;
            req = req
                .header("CF-Access-Client-Id", cid)
                .header("CF-Access-Client-Secret", secret.as_str());
            Some((cid.clone(), secret))
        }
        (None, None) => None,
        _ => bail!("both --cf-client-id and --cf-client-secret-file must be provided together"),
    };

    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to connect to {join_url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!(
            "controller rejected POST /api/node/join (HTTP {status}): {}",
            text.trim()
        );
    }
    let joined: NodeJoinResponse = resp
        .json()
        .await
        .context("controller returned invalid JSON from POST /api/node/join")?;
    if joined.protocol_version != PROTOCOL_VERSION {
        bail!(
            "protocol version mismatch: controller={}, lab-node={PROTOCOL_VERSION}",
            joined.protocol_version
        );
    }

    // 3. Persist 0600 node token and WorkerConfig.
    write_secret_file_0600(&opts.token_path, &joined.node_token)?;
    let mut cfg = WorkerConfig {
        server_url: http_base.clone(),
        node_id: joined.node_id.clone(),
        node_name: opts.node_name.unwrap_or_else(|| joined.node_id.clone()),
        token_file: opts.token_path.clone(),
        ca_cert: opts.ca_cert.clone(),
        insecure_http: opts.insecure_http,
        allow_storage_origin: opts.allow_storage_origin.clone(),
        local_artifact_dir: opts.local_artifact_dir.clone(),
        data_dir: opts.data_dir.clone(),
        memory_reserve_mib,
        max_vms,
        cf_client_id: opts.cf_client_id.clone(),
        cf_client_secret_file: opts.cf_client_secret_file.clone(),
        ..WorkerConfig::default()
    };
    cfg.validate()?;
    cfg.save(&opts.config_path)?;

    // 4. Verify live WebSocket Hello -> Welcome handshake (15s bound), strictly origin-pinned to
    //    `http_base` so `node_token` and `CF-Access-Client-Secret` are never sent to another host/port.
    let ws_url = pin_ws_url_to_server(&http_base, &joined.ws_url, opts.insecure_http)?;
    let welcome_instance_id = verify_live_ws_handshake(
        &ws_url,
        &cfg.node_id,
        &cfg.node_name,
        &joined.node_token,
        cf_service_token.as_ref(),
        cfg.ca_cert.as_deref(),
        &hostname,
        memory_reserve_mib,
        max_vms,
    )
    .await?;

    writeln!(
        out,
        "Joined node '{}' ({}) to {} (controller instance {}, config written to {})",
        cfg.node_id,
        cfg.node_name,
        cfg.server_url,
        welcome_instance_id,
        opts.config_path.display()
    )?;

    // 5. Optionally install OS service.
    if !opts.no_service {
        service::install_service(&opts.config_path, &cfg, false, false, out).await?;
    }

    Ok(cfg)
}

/// Open a one-shot Protocol v2 WebSocket connection, complete `Hello` -> `Welcome` within
/// [`HANDSHAKE_TIMEOUT`], and return `Welcome.labd_instance_id`.
#[expect(
    clippy::too_many_arguments,
    reason = "handshake probe keeps transport URL, TLS config, node identity, capabilities, and capacity explicit"
)]
pub async fn verify_live_ws_handshake(
    ws_url: &str,
    node_id: &str,
    node_name: &str,
    node_token: &str,
    cf_token: Option<&(String, Zeroizing<String>)>,
    ca_cert: Option<&std::path::Path>,
    hostname: &str,
    memory_reserve_mib: u64,
    max_vms: Option<u32>,
) -> anyhow::Result<String> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let mut req = ws_url
        .into_client_request()
        .with_context(|| format!("invalid WebSocket URL {ws_url:?}"))?;
    let headers = req.headers_mut();
    headers.insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {node_token}"))
            .context("invalid Authorization header")?,
    );
    headers.insert(
        "User-Agent",
        HeaderValue::from_static(concat!("lab-node/", env!("CARGO_PKG_VERSION"))),
    );
    if let Some((cid, csec)) = cf_token {
        headers.insert(
            "CF-Access-Client-Id",
            HeaderValue::from_str(cid).context("invalid CF-Access-Client-Id")?,
        );
        headers.insert(
            "CF-Access-Client-Secret",
            HeaderValue::from_str(csec.as_str()).context("invalid CF-Access-Client-Secret")?,
        );
    }

    let tls_connector = match ca_cert {
        Some(path) => {
            let tls_cfg = build_ws_tls_config(path)
                .map_err(|e| anyhow::anyhow!("failed loading --ca-cert: {e}"))?;
            Some(tokio_tungstenite::Connector::Rustls(tls_cfg))
        }
        None => None,
    };

    let (mut ws, _) = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        match tls_connector {
            Some(conn) => {
                tokio_tungstenite::connect_async_tls_with_config(req, None, false, Some(conn)).await
            }
            None => tokio_tungstenite::connect_async(req).await,
        }
    })
    .await
    .context("timed out connecting to controller WebSocket")?
    .context("failed connecting to controller WebSocket")?;

    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: node_id.to_owned(),
        node_name: node_name.to_owned(),
        node_version: env!("CARGO_PKG_VERSION").to_owned(),
        provider: local_provider_kind(),
        arch: std::env::consts::ARCH.to_owned(),
        supported_os: local_supported_os(),
        capabilities: local_capabilities(),
        target_triple: lab_node_worker::current_target_triple().map(str::to_owned),
        boot_id: Some(uuid::Uuid::new_v4().to_string()),
        min_protocol_version: Some(lab_node_proto::protocol::MIN_UPDATE_PROTOCOL_VERSION),
        max_protocol_version: Some(PROTOCOL_VERSION),
        update_report: None,
        capacity: NodeCapacity {
            hostname: hostname.to_owned(),
            memory_total_mib: 0,
            memory_available_mib: 0,
            memory_reserved_mib: memory_reserve_mib,
            disk_total_gib: 0,
            disk_free_gib: 0,
            cpu_threads: std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
            max_vms: max_vms.unwrap_or(0),
            running_vms: 0,
            cached_images: Vec::new(),
            ..NodeCapacity::default()
        },
    };
    let hello_text = serde_json::to_string(&hello)?;
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        ws.send(TungMessage::Text(hello_text.into())),
    )
    .await
    .context("timed out sending Hello frame")?
    .context("failed sending Hello frame")?;

    let welcome_msg = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        while let Some(frame) = ws.next().await {
            match frame.context("WebSocket read error during handshake")? {
                TungMessage::Text(t) => return Ok(t.to_string()),
                TungMessage::Ping(p) => {
                    let _ = ws.send(TungMessage::Pong(p)).await;
                }
                TungMessage::Pong(_) | TungMessage::Frame(_) => {}
                TungMessage::Close(c) => {
                    bail!("controller closed WebSocket before Welcome: {c:?}");
                }
                TungMessage::Binary(_) => {
                    bail!("unexpected binary frame before Welcome");
                }
            }
        }
        bail!("controller closed connection before sending Welcome")
    })
    .await
    .context("timed out waiting for Welcome frame")??;

    let parsed: NodeMessage =
        serde_json::from_str(&welcome_msg).context("invalid Welcome JSON from controller")?;
    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(None)).await;

    match parsed {
        NodeMessage::Welcome {
            protocol_version,
            labd_instance_id,
            ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                bail!(
                    "Welcome protocol version mismatch: server={protocol_version}, node={PROTOCOL_VERSION}"
                );
            }
            if labd_instance_id.trim().is_empty() {
                bail!("controller Welcome returned empty labd_instance_id");
            }
            Ok(labd_instance_id)
        }
        other => bail!("expected Welcome from controller, got {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn resolves_join_token_from_flag_stdin_or_env() {
        let mut empty = Cursor::new(b"" as &[u8]);
        assert_eq!(
            resolve_join_token(Some("labjoin_1"), false, &mut empty, None)
                .unwrap()
                .as_str(),
            "labjoin_1"
        );

        let mut stdin = Cursor::new(b"  labjoin_from_stdin\n" as &[u8]);
        assert_eq!(
            resolve_join_token(None, true, &mut stdin, None)
                .unwrap()
                .as_str(),
            "labjoin_from_stdin"
        );

        assert_eq!(
            resolve_join_token(None, false, &mut empty, Some("labjoin_env".into()))
                .unwrap()
                .as_str(),
            "labjoin_env"
        );

        assert!(resolve_join_token(None, false, &mut empty, None).is_err());
    }

    #[tokio::test]
    async fn join_exchanges_token_writes_0600_and_verifies_live_ws_handshake() {
        // Spawn a tiny loopback mock controller serving POST /api/node/join and WS /api/node/ws.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{addr}/api/node/ws");

        let ws_url_for_http = ws_url.clone();
        let server_task = tokio::spawn(async move {
            // 1. Handle POST /api/node/join on the same origin as the WebSocket endpoint.
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("POST /api/node/join HTTP/1.1"), "{req}");
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer labjoin_1234abcd_secret"),
                "{req}"
            );
            let body = serde_json::to_string(&NodeJoinResponse {
                node_id: "kvm-test-1".into(),
                node_token: "labnode_deadbeef_persistent".into(),
                ws_url: ws_url_for_http,
                protocol_version: PROTOCOL_VERSION,
            })
            .unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            drop(sock);

            // 2. Handle live WebSocket Hello -> Welcome handshake on the same origin.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok());
                    assert_eq!(auth, Some("Bearer labnode_deadbeef_persistent"));
                    Ok(resp)
                },
            )
            .await
            .unwrap();

            let first = ws.next().await.unwrap().unwrap();
            let TungMessage::Text(txt) = first else {
                panic!("expected Hello text frame");
            };
            let hello: NodeMessage = serde_json::from_str(&txt).unwrap();
            match hello {
                NodeMessage::Hello {
                    protocol_version,
                    node_id,
                    ..
                } => {
                    assert_eq!(protocol_version, PROTOCOL_VERSION);
                    assert_eq!(node_id, "kvm-test-1");
                }
                other => panic!("expected Hello, got {other:?}"),
            }

            let welcome = NodeMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
                labd_instance_id: "labd-inst-uuid-1".into(),
                effective_max_vms: None,
                memory_reserve_mib: 8192,
                artifact_chunk_bytes: 64 * 1024 * 1024,
                artifact_storage_origin: None,
                controller_version: None,
                update_only: false,
            };
            ws.send(TungMessage::Text(
                serde_json::to_string(&welcome).unwrap().into(),
            ))
            .await
            .unwrap();
        });

        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.toml");
        let token_path = tmp.path().join("node.token");
        let mut stdin = Cursor::new(b"" as &[u8]);
        let mut out = Vec::new();

        let cfg = run_join(
            JoinOptions {
                server_url: format!("http://{addr}"),
                token: Some("labjoin_1234abcd_secret".into()),
                token_stdin: false,
                node_name: Some("Test KVM 1".into()),
                config_path: config_path.clone(),
                token_path: token_path.clone(),
                data_dir: tmp.path().join("data"),
                ca_cert: None,
                insecure_http: false,
                allow_storage_origin: None,
                local_artifact_dir: None,
                memory_reserve_mib: Some(4096),
                max_vms: None,
                cf_client_id: None,
                cf_client_secret_file: None,
                skip_doctor: true,
                no_service: true,
            },
            &mut stdin,
            &mut out,
        )
        .await
        .unwrap();

        server_task.await.unwrap();

        assert_eq!(cfg.node_id, "kvm-test-1");
        assert_eq!(cfg.node_name, "Test KVM 1");
        assert_eq!(
            crate::config::read_secret_file(&token_path)
                .unwrap()
                .as_str(),
            "labnode_deadbeef_persistent"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("labd-inst-uuid-1"), "{output}");
    }

    #[test]
    fn pin_ws_url_rejects_foreign_host_port_and_tls_downgrade() {
        // Exact same origin passes.
        assert_eq!(
            pin_ws_url_to_server(
                "https://lab.example:8443",
                "wss://lab.example:8443/api/node/ws",
                false
            )
            .unwrap(),
            "wss://lab.example:8443/api/node/ws"
        );
        // Empty ws_url derives from server_url.
        assert_eq!(
            pin_ws_url_to_server("https://lab.example", "", false).unwrap(),
            "wss://lab.example/api/node/ws"
        );
        // Foreign host rejected.
        assert!(
            pin_ws_url_to_server(
                "https://lab.example",
                "wss://attacker.example/api/node/ws",
                false
            )
            .is_err()
        );
        // Different port rejected.
        assert!(
            pin_ws_url_to_server(
                "https://lab.example:8443",
                "wss://lab.example:9443/api/node/ws",
                false
            )
            .is_err()
        );
        // TLS downgrade (https -> ws) rejected even when insecure_http=true.
        assert!(
            pin_ws_url_to_server("https://lab.example", "ws://lab.example/api/node/ws", true)
                .is_err()
        );
        // Loopback hijack rejected.
        assert!(
            pin_ws_url_to_server(
                "https://lab.example",
                "ws://127.0.0.1:7610/api/node/ws",
                true
            )
            .is_err()
        );
    }
}
