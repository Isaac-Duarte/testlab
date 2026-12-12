//! The guacd handshake:
//!
//! ```text
//! -> select,<protocol>;
//! <- args,VERSION_x_y_z,<name>,<name>,...;
//! -> size,<w>,<h>,<dpi>;  audio,<mime>...;  video,<mime>...;  image,<mime>...;
//! -> timezone,<tz>;        (protocol >= 1.1.0)
//! -> name,<user>;          (protocol >= 1.5.0)
//! -> connect,<version>,<value for each name, in the order guacd asked>;
//! <- ready,<connection id>;
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error::{GuacError, GuacResult};
use crate::protocol::{Instruction, LengthUnit, Parser};

/// A Guacamole protocol version, as announced in the first `args` element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolVersion(pub u8, pub u8, pub u8);

impl ProtocolVersion {
    /// Baseline protocol version without version negotiation.
    pub const V1_0_0: Self = Self(1, 0, 0);
    /// Adds `timezone` to the handshake.
    pub const V1_1_0: Self = Self(1, 1, 0);
    /// Adds `name` to the handshake.
    pub const V1_5_0: Self = Self(1, 5, 0);
    /// The newest version this client speaks (guacd 1.6.0 still announces 1.5.0).
    pub const LATEST: Self = Self::V1_5_0;

    /// `"VERSION_1_5_0"` → `1.5.0`.
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.strip_prefix("VERSION_")?.split('_');
        let v = Self(
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
        );
        it.next().is_none().then_some(v)
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VERSION_{}_{}_{}", self.0, self.1, self.2)
    }
}

/// What the browser can display, sent to guacd before `connect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub audio: Vec<String>,
    pub video: Vec<String>,
    pub image: Vec<String>,
    /// IANA zone, e.g. "Europe/Berlin" (RDP uses it for the session's clock).
    pub timezone: Option<String>,
    /// Who is connecting (shown in guacd's logs and to other users of a shared session).
    pub name: Option<String>,
}

impl Default for ClientInfo {
    /// What every browser guacamole-common-js runs in can handle: raw PCM audio and
    /// JPEG/PNG/WebP images (PNG and JPEG are always supported by guacd).
    fn default() -> Self {
        Self {
            width: 1024,
            height: 768,
            dpi: 96,
            audio: vec!["audio/L8".into(), "audio/L16".into()],
            video: vec![],
            image: vec!["image/jpeg".into(), "image/png".into(), "image/webp".into()],
            timezone: None,
            name: None,
        }
    }
}

/// Which guacd protocol plugin to use, and its parameters (`hostname`, `port`, ...).
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionConfig {
    pub protocol: String,
    pub params: BTreeMap<String, String>,
}

fn is_sensitive_param_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("passphrase")
        || lower.contains("secret")
        || lower.contains("private-key")
        || lower.contains("token")
}

impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct RedactedParams<'a>(&'a BTreeMap<String, String>);

        impl fmt::Debug for RedactedParams<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut map = f.debug_map();
                for (k, v) in self.0 {
                    if is_sensitive_param_key(k) {
                        map.entry(k, &"[REDACTED]");
                    } else {
                        map.entry(k, v);
                    }
                }
                map.finish()
            }
        }

        f.debug_struct("ConnectionConfig")
            .field("protocol", &self.protocol)
            .field("params", &RedactedParams(&self.params))
            .finish()
    }
}

impl ConnectionConfig {
    pub fn new(protocol: impl Into<String>) -> Self {
        Self {
            protocol: protocol.into(),
            params: BTreeMap::new(),
        }
    }

    /// Join an existing `guacd` connection (`select,<connection_id>;`).
    ///
    /// When `read_only` is true, passes `read-only=true` in the `connect` arguments so
    /// `guacd` suppresses keyboard and pointer input for this viewer.
    pub fn join(connection_id: impl Into<String>, read_only: bool) -> Self {
        let mut cfg = Self::new(connection_id);
        if read_only {
            cfg = cfg.set("read-only", "true");
        }
        cfg
    }

    /// Whether this config joins an existing `guacd` connection (`$<uuid>`) rather than
    /// opening a fresh protocol plugin session.
    pub fn is_join(&self) -> bool {
        self.protocol.starts_with('$')
    }

    /// Mark the connection read-only (`read-only=true`) when `read_only` is true.
    #[must_use]
    pub fn read_only(mut self, read_only: bool) -> Self {
        if read_only {
            self.params
                .insert("read-only".to_owned(), "true".to_owned());
        } else {
            self.params.remove("read-only");
        }
        self
    }

    #[must_use]
    pub fn set(mut self, key: &str, value: impl Into<String>) -> Self {
        self.params.insert(key.to_owned(), value.into());
        self
    }
}

/// A guacd connection that has completed the handshake and is streaming the display.
pub struct GuacdSession<S> {
    pub(crate) stream: S,
    /// Holds any bytes guacd sent right after `ready` (already the first display updates).
    pub(crate) parser: Parser,
    /// guacd's id for this connection (`$` + UUID), from `ready`.
    pub connection_id: String,
    /// The protocol version both sides agreed on.
    pub version: ProtocolVersion,
}

impl<S> fmt::Debug for GuacdSession<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuacdSession")
            .field("connection_id", &self.connection_id)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// Connect to guacd at `addr` (`host:port`) and run the handshake, all within `timeout`.
pub async fn connect(
    addr: &str,
    config: &ConnectionConfig,
    info: &ClientInfo,
    timeout: Duration,
) -> GuacResult<GuacdSession<TcpStream>> {
    let fut = async {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| GuacError::Connect {
                addr: addr.to_owned(),
                source,
            })?;
        let _ = stream.set_nodelay(true);
        handshake(stream, config, info).await
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| GuacError::Timeout("connecting to guacd"))?
}

/// Run the handshake on an already-open stream to guacd.
pub async fn handshake<S>(
    mut stream: S,
    config: &ConnectionConfig,
    info: &ClientInfo,
) -> GuacResult<GuacdSession<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if config.protocol.is_empty() {
        return Err(GuacError::Protocol(
            "empty protocol or connection id".into(),
        ));
    }
    let mut parser = Parser::new(LengthUnit::CodePoints);
    send(
        &mut stream,
        &[Instruction::new("select", [config.protocol.as_str()])],
    )
    .await?;

    let args = match read_non_nop(&mut stream, &mut parser).await? {
        Some(i) if i.opcode == "args" => i.args,
        Some(i) if i.opcode == "error" => return Err(upstream_error(&i)),
        Some(i) => {
            return Err(GuacError::Protocol(format!(
                "expected args, got {:?}",
                i.opcode
            )));
        }
        // guacd drops the connection right after `select` when it has no such plugin, or when
        // joining an existing connection id that has already ended.
        None if config.is_join() => {
            return Err(GuacError::Closed("joining console session"));
        }
        None => {
            return Err(GuacError::ProtocolUnavailable {
                protocol: config.protocol.clone(),
            });
        }
    };

    // The first "arg" is guacd's protocol version (absent from guacd < 1.1.0).
    let mut version = ProtocolVersion::V1_0_0;
    let mut values = Vec::with_capacity(args.len());
    for (i, name) in args.iter().enumerate() {
        if i == 0
            && let Some(theirs) = ProtocolVersion::parse(name)
        {
            version = theirs.min(ProtocolVersion::LATEST);
            values.push(version.to_string());
            continue;
        }
        values.push(config.params.get(name).cloned().unwrap_or_default());
    }
    for key in config.params.keys() {
        if !args.contains(key) {
            tracing::debug!(protocol = %config.protocol, param = %key, "guacd didn't ask for this parameter");
        }
    }

    let mut out = vec![
        Instruction::new(
            "size",
            [
                info.width.max(1).to_string(),
                info.height.max(1).to_string(),
                info.dpi.max(1).to_string(),
            ],
        ),
        Instruction::new("audio", info.audio.iter().cloned()),
        Instruction::new("video", info.video.iter().cloned()),
        Instruction::new("image", info.image.iter().cloned()),
    ];
    if version >= ProtocolVersion::V1_1_0
        && let Some(tz) = &info.timezone
    {
        out.push(Instruction::new("timezone", [tz.as_str()]));
    }
    if version >= ProtocolVersion::V1_5_0
        && let Some(name) = &info.name
    {
        out.push(Instruction::new("name", [name.as_str()]));
    }
    out.push(Instruction::new("connect", values));
    send(&mut stream, &out).await?;

    let connection_id = match read_non_nop(&mut stream, &mut parser).await? {
        Some(i) if i.opcode == "ready" => {
            let id = i.args.into_iter().next().unwrap_or_default();
            if id.is_empty() {
                return Err(GuacError::Protocol(
                    "ready instruction missing connection id".into(),
                ));
            }
            id
        }
        Some(i) if i.opcode == "error" => return Err(upstream_error(&i)),
        Some(i) => {
            return Err(GuacError::Protocol(format!(
                "expected ready, got {:?}",
                i.opcode
            )));
        }
        None => return Err(GuacError::Closed("connecting")),
    };
    Ok(GuacdSession {
        stream,
        parser,
        connection_id,
        version,
    })
}

fn upstream_error(i: &Instruction) -> GuacError {
    GuacError::Upstream {
        message: i.args.first().cloned().unwrap_or_default(),
        status: i.args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0x0200),
    }
}

async fn send<S: AsyncWrite + Unpin>(
    stream: &mut S,
    instructions: &[Instruction],
) -> GuacResult<()> {
    let mut buf = String::new();
    for i in instructions {
        i.encode_into(&mut buf, LengthUnit::CodePoints);
    }
    stream.write_all(buf.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

/// Maximum number of `nop` keepalives skipped while awaiting a handshake reply.
const MAX_HANDSHAKE_NOPS: usize = 16;

async fn read_non_nop<S: AsyncRead + Unpin>(
    stream: &mut S,
    parser: &mut Parser,
) -> GuacResult<Option<Instruction>> {
    for _ in 0..=MAX_HANDSHAKE_NOPS {
        match read_instruction(stream, parser).await? {
            Some(i) if i.opcode == "nop" => {}
            other => return Ok(other),
        }
    }
    Err(GuacError::Protocol(
        "too many nop instructions during handshake".into(),
    ))
}

/// Next instruction from `stream`, or `None` on a clean EOF between instructions.
pub(crate) async fn read_instruction<S: AsyncRead + Unpin>(
    stream: &mut S,
    parser: &mut Parser,
) -> GuacResult<Option<Instruction>> {
    let mut buf = vec![0u8; 8192];
    loop {
        if let Some(i) = parser.next_instruction()? {
            return Ok(Some(i));
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            if parser.buffered() > 0 {
                return Err(GuacError::Closed("sending an instruction"));
            }
            return Ok(None);
        }
        parser.push(&buf[..n]);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::protocol::parse_all;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    /// Read from `s` until `want` instructions have arrived.
    pub(crate) async fn expect_n(
        s: &mut DuplexStream,
        p: &mut Parser,
        want: usize,
    ) -> Vec<Instruction> {
        let mut got = vec![];
        while got.len() < want {
            match read_instruction(s, p).await.unwrap() {
                Some(i) => got.push(i),
                None => panic!("EOF after {got:?}"),
            }
        }
        got
    }

    const VNC_ARGS: &str =
        "4.args,13.VERSION_1_5_0,8.hostname,4.port,9.read-only,8.username,8.password;";

    /// A scripted guacd: answers `select` with `args`, checks the handshake, sends `ready`
    /// (split across writes) plus a first display update in the same write.
    pub(crate) async fn fake_guacd(
        stream: &mut DuplexStream,
        args: &'static str,
    ) -> Vec<Instruction> {
        let mut parser = Parser::new(LengthUnit::CodePoints);
        let select = expect_n(stream, &mut parser, 1).await;
        assert_eq!(select[0], Instruction::new("select", ["vnc"]));
        // Deliver `args` in two pieces, split inside an element.
        let (head, tail) = args.split_at(10);
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        tokio::task::yield_now().await;
        stream.write_all(tail.as_bytes()).await.unwrap();
        let mut seen = vec![];
        loop {
            let instr = expect_n(stream, &mut parser, 1).await.remove(0);
            let done = instr.opcode == "connect";
            seen.push(instr);
            if done {
                break;
            }
        }
        stream
            .write_all(b"5.ready,37.$1b0e0b6c-1bd2-4bd9-9f67-0a7bb4b1c3a1;4.size,1.0,4.1024,3.768;")
            .await
            .unwrap();
        stream.write_all(b"4.sync,4.1234,1.0;").await.unwrap();
        seen
    }

    /// Run [`fake_guacd`] in the background; guacd hangs up when the script is done.
    fn spawn_guacd(
        mut s: DuplexStream,
        args: &'static str,
    ) -> tokio::task::JoinHandle<Vec<Instruction>> {
        tokio::spawn(async move { fake_guacd(&mut s, args).await })
    }

    fn vnc_config() -> ConnectionConfig {
        ConnectionConfig::new("vnc")
            .set("hostname", "127.0.0.1")
            .set("port", "5901")
            .set("password", "s3cr€t")
            .set("not-asked", "ignored")
    }

    #[tokio::test]
    async fn handshake_follows_args_order() {
        let (client, server) = duplex(4096);
        let guacd = spawn_guacd(server, VNC_ARGS);
        let info = ClientInfo {
            width: 1280,
            height: 800,
            dpi: 120,
            timezone: Some("Europe/Berlin".into()),
            name: Some("alice@example.com".into()),
            ..ClientInfo::default()
        };
        let mut sess = handshake(client, &vnc_config(), &info).await.unwrap();
        assert_eq!(sess.connection_id, "$1b0e0b6c-1bd2-4bd9-9f67-0a7bb4b1c3a1");
        assert_eq!(sess.version, ProtocolVersion::V1_5_0);

        let seen = guacd.await.unwrap();
        let ops: Vec<_> = seen.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(
            ops,
            [
                "size", "audio", "video", "image", "timezone", "name", "connect"
            ]
        );
        assert_eq!(seen[0].args, ["1280", "800", "120"]);
        assert_eq!(seen[1].args, ["audio/L8", "audio/L16"]);
        assert_eq!(seen[2].args, [] as [std::string::String; 0]);
        assert_eq!(seen[4].args, ["Europe/Berlin"]);
        assert_eq!(seen[5].args, ["alice@example.com"]);
        // Values in the order guacd listed the names; unknown names get "".
        assert_eq!(
            seen[6].args,
            ["VERSION_1_5_0", "127.0.0.1", "5901", "", "", "s3cr€t"]
        );

        // What guacd sent after `ready` is still there for the relay.
        let mut rest = vec![];
        while let Some(i) = read_instruction(&mut sess.stream, &mut sess.parser)
            .await
            .unwrap()
        {
            rest.push(i);
        }
        assert_eq!(
            rest,
            parse_all(
                "4.size,1.0,4.1024,3.768;4.sync,4.1234,1.0;",
                LengthUnit::CodePoints
            )
            .unwrap()
        );
    }

    #[tokio::test]
    async fn old_guacd_gets_no_timezone_or_name() {
        let (client, server) = duplex(4096);
        let guacd = spawn_guacd(server, "4.args,13.VERSION_1_0_0,8.hostname,4.port;");
        let info = ClientInfo {
            timezone: Some("UTC".into()),
            name: Some("bob".into()),
            ..ClientInfo::default()
        };
        let sess = handshake(client, &vnc_config(), &info).await.unwrap();
        assert_eq!(sess.version, ProtocolVersion::V1_0_0);
        let seen = guacd.await.unwrap();
        let ops: Vec<_> = seen.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["size", "audio", "video", "image", "connect"]);
        assert_eq!(seen[4].args, ["VERSION_1_0_0", "127.0.0.1", "5901"]);
    }

    #[tokio::test]
    async fn newer_guacd_is_answered_with_our_version() {
        let (client, server) = duplex(4096);
        let guacd = spawn_guacd(server, "4.args,13.VERSION_1_9_0,8.hostname;");
        let sess = handshake(client, &vnc_config(), &ClientInfo::default())
            .await
            .unwrap();
        assert_eq!(sess.version, ProtocolVersion::LATEST);
        let seen = guacd.await.unwrap();
        assert_eq!(seen.last().unwrap().args, ["VERSION_1_5_0", "127.0.0.1"]);
    }

    #[tokio::test]
    async fn missing_plugin_is_protocol_unavailable() {
        // guacd 1.6.0 without SPICE: reads `select`, logs, closes without a word.
        let (client, mut server) = duplex(4096);
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let _ = server.read(&mut buf).await;
            drop(server);
        });
        let err = handshake(
            client,
            &ConnectionConfig::new("vnc"),
            &ClientInfo::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, GuacError::ProtocolUnavailable { ref protocol } if protocol == "vnc"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn error_instruction_during_handshake() {
        let (client, mut server) = duplex(4096);
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let _ = server.read(&mut buf).await;
            server
                .write_all(b"5.error,18.Too many sessions.,3.513;")
                .await
                .unwrap();
        });
        let err = handshake(
            client,
            &ConnectionConfig::new("vnc"),
            &ClientInfo::default(),
        )
        .await
        .unwrap_err();
        match err {
            GuacError::Upstream { status, message } => {
                assert_eq!(status, 513);
                assert_eq!(message, "Too many sessions.");
            }
            e => panic!("{e:?}"),
        }
    }

    #[tokio::test]
    async fn connect_reports_unreachable_guacd() {
        // Bind then drop a listener so the port is (almost certainly) closed.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        drop(l);
        let err = connect(
            &addr,
            &ConnectionConfig::new("vnc"),
            &ClientInfo::default(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, GuacError::Connect { .. }), "{err:?}");
        assert!(err.hint().contains("compose"));
    }

    #[test]
    fn version_parsing() {
        assert_eq!(
            ProtocolVersion::parse("VERSION_1_5_0"),
            Some(ProtocolVersion::V1_5_0)
        );
        assert_eq!(ProtocolVersion::parse("hostname"), None);
        assert_eq!(ProtocolVersion::parse("VERSION_1_5"), None);
        assert_eq!(ProtocolVersion::parse("VERSION_1_5_0_1"), None);
        assert_eq!(ProtocolVersion::V1_1_0.to_string(), "VERSION_1_1_0");
        assert!(ProtocolVersion::V1_5_0 > ProtocolVersion::V1_1_0);
    }

    #[tokio::test]
    async fn join_handshake_selects_connection_id_and_sends_read_only() {
        let (client, mut server) = duplex(4096);
        let guacd = tokio::spawn(async move {
            let mut parser = Parser::new(LengthUnit::CodePoints);
            let select = expect_n(&mut server, &mut parser, 1).await;
            assert_eq!(select[0], Instruction::new("select", ["$primary-123"]));
            server
                .write_all(b"4.args,13.VERSION_1_5_0,9.read-only;")
                .await
                .unwrap();
            let mut seen = vec![];
            loop {
                let instr = expect_n(&mut server, &mut parser, 1).await.remove(0);
                let done = instr.opcode == "connect";
                seen.push(instr);
                if done {
                    break;
                }
            }
            server.write_all(b"5.ready,12.$primary-123;").await.unwrap();
            seen
        });

        let cfg = ConnectionConfig::join("$primary-123", true);
        assert!(cfg.is_join());
        let sess = handshake(client, &cfg, &ClientInfo::default())
            .await
            .unwrap();
        assert_eq!(sess.connection_id, "$primary-123");
        let seen = guacd.await.unwrap();
        let connect = seen.iter().find(|i| i.opcode == "connect").unwrap();
        assert_eq!(connect.args, ["VERSION_1_5_0", "true"]);
    }

    #[tokio::test]
    async fn join_closed_session_returns_closed_error() {
        let (client, mut server) = duplex(4096);
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let _ = server.read(&mut buf).await;
            drop(server);
        });
        let err = handshake(
            client,
            &ConnectionConfig::join("$gone", true),
            &ClientInfo::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, GuacError::Closed(_)), "{err:?}");
    }

    #[test]
    fn connection_config_debug_redacts_secrets() {
        let cfg = ConnectionConfig::new("ssh")
            .set("hostname", "127.0.0.1")
            .set("port", "22")
            .set("password", "hunter2-pw")
            .set("private-key", "-----BEGIN PRIVATE KEY-----secret")
            .set("passphrase", "my-passphrase")
            .set("gateway-password", "gw-secret")
            .set("auth-token", "tok-123");
        let debug = format!("{cfg:?}");
        assert!(debug.contains("127.0.0.1"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        for secret in [
            "hunter2-pw",
            "BEGIN PRIVATE KEY",
            "my-passphrase",
            "gw-secret",
            "tok-123",
        ] {
            assert!(!debug.contains(secret), "secret {secret:?} leaked: {debug}");
        }
    }

    #[tokio::test]
    async fn rejects_empty_protocol_and_empty_ready_connection_id() {
        let (client, _server) = duplex(4096);
        let err = handshake(client, &ConnectionConfig::new(""), &ClientInfo::default())
            .await
            .unwrap_err();
        assert!(matches!(err, GuacError::Protocol(_)), "{err:?}");

        for ready_frame in [&b"5.ready;"[..], &b"5.ready,0.;"[..]] {
            let (client, mut server) = duplex(4096);
            tokio::spawn(async move {
                let mut parser = Parser::new(LengthUnit::CodePoints);
                let _ = expect_n(&mut server, &mut parser, 1).await;
                server
                    .write_all(b"4.args,13.VERSION_1_5_0,8.hostname;")
                    .await
                    .unwrap();
                loop {
                    let instr = expect_n(&mut server, &mut parser, 1).await.remove(0);
                    if instr.opcode == "connect" {
                        break;
                    }
                }
                server.write_all(ready_frame).await.unwrap();
            });
            let err = handshake(client, &vnc_config(), &ClientInfo::default())
                .await
                .unwrap_err();
            assert!(matches!(err, GuacError::Protocol(_)), "{err:?}");
        }
    }

    #[tokio::test]
    async fn skips_nop_keepalive_before_ready() {
        let (client, mut server) = duplex(4096);
        tokio::spawn(async move {
            let mut parser = Parser::new(LengthUnit::CodePoints);
            let _ = expect_n(&mut server, &mut parser, 1).await;
            server
                .write_all(b"3.nop;4.args,13.VERSION_1_5_0,8.hostname;")
                .await
                .unwrap();
            loop {
                let instr = expect_n(&mut server, &mut parser, 1).await.remove(0);
                if instr.opcode == "connect" {
                    break;
                }
            }
            server
                .write_all(b"3.nop;5.ready,12.$after-a-nop;")
                .await
                .unwrap();
        });
        let sess = handshake(client, &vnc_config(), &ClientInfo::default())
            .await
            .unwrap();
        assert_eq!(sess.connection_id, "$after-a-nop");
    }
}
