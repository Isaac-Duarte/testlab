//! Loopback TCP connect and RFB 3.8 / 3.7 / 3.3 handshake & security negotiation.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;

use super::{
    ENCODING_DESKTOP_SIZE, ENCODING_RAW, MSG_SET_ENCODINGS, MSG_SET_PIXEL_FORMAT, RfbClient,
};
use crate::auth::{SecurityType, select_security_type, vnc_des_encrypt_challenge};
use crate::frame::PixelFormat;
use crate::{
    MAX_DESKTOP_NAME_LEN, MAX_FRAMEBUFFER_DIM, RFB_VERSION_3_3, RFB_VERSION_3_7, RFB_VERSION_3_8,
    RfbError, RfbPointerState,
};

impl RfbClient {
    /// Connect to a local loopback RFB 3.8 server and complete handshake, authentication,
    /// `SetPixelFormat` (`BGRA32` LE), and `SetEncodings` (`Raw`, `DesktopSize`).
    ///
    /// Strictly refuses non-loopback addresses (`!addr.ip().is_loopback()`) as zero-SSRF defense.
    pub async fn connect_loopback(
        addr: SocketAddr,
        password: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, RfbError> {
        if !addr.ip().is_loopback() {
            return Err(RfbError::NonLoopback(addr));
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let stream = tokio::time::timeout_at(deadline, TcpStream::connect(addr))
            .await
            .map_err(|_| RfbError::Timeout(format!("connecting to loopback RFB {addr}")))??;
        let _ = stream.set_nodelay(true);

        tokio::time::timeout_at(deadline, Self::handshake(stream, password, timeout))
            .await
            .map_err(|_| RfbError::Timeout(format!("RFB handshake with {addr}")))?
    }

    async fn handshake(
        stream: TcpStream,
        password: Option<&str>,
        io_timeout: Duration,
    ) -> Result<Self, RfbError> {
        let mut reader = BufReader::new(stream);

        // 1. ProtocolVersion handshake (12 bytes: "RFB XXX.YYY\n").
        let mut banner = [0u8; 12];
        reader.read_exact(&mut banner).await?;
        let (major, minor) = parse_rfb_version(&banner)?;
        if major < 3 || (major == 3 && minor < 3) {
            return Err(RfbError::Protocol(format!(
                "unsupported RFB protocol version {major}.{minor}"
            )));
        }
        let (client_banner, negotiated_minor) = if major > 3 || minor >= 8 {
            (RFB_VERSION_3_8, 8u16)
        } else if minor >= 7 {
            (RFB_VERSION_3_7, 7u16)
        } else {
            (RFB_VERSION_3_3, 3u16)
        };
        reader.get_mut().write_all(client_banner).await?;
        reader.get_mut().flush().await?;

        // 2. Security negotiation & authentication.
        let has_password = password.is_some_and(|p| !p.is_empty());
        let chosen = if negotiated_minor >= 7 {
            let count = reader.read_u8().await?;
            if count == 0 {
                let reason = read_rfb_string(&mut reader, 4096).await?;
                return Err(RfbError::AuthFailed(reason));
            }
            let mut offered = vec![0u8; usize::from(count)];
            reader.read_exact(&mut offered).await?;
            let Some(sec) = select_security_type(&offered, has_password) else {
                let labels: Vec<String> = offered
                    .iter()
                    .map(|&id| format!("{id} ({})", SecurityType::describe_wire_id(id)))
                    .collect();
                return Err(RfbError::AuthFailed(format!(
                    "server offered no supported RFB security types (offered: [{}])",
                    labels.join(", ")
                )));
            };
            reader.get_mut().write_all(&[sec.wire_id()]).await?;
            reader.get_mut().flush().await?;
            sec
        } else {
            // RFB 3.3: server sends a single 32-bit security type directly.
            let sec_id = reader.read_u32().await?;
            match sec_id {
                0 => {
                    let reason = read_rfb_string(&mut reader, 4096).await?;
                    return Err(RfbError::AuthFailed(reason));
                }
                1 => SecurityType::None,
                2 => SecurityType::VncAuth,
                other => {
                    return Err(RfbError::AuthFailed(format!(
                        "RFB 3.3 server selected unsupported security type {other}"
                    )));
                }
            }
        };

        if chosen == SecurityType::VncAuth {
            let mut challenge = [0u8; 16];
            reader.read_exact(&mut challenge).await?;
            let response = vnc_des_encrypt_challenge(password.unwrap_or("").as_bytes(), &challenge);
            reader.get_mut().write_all(&response).await?;
            reader.get_mut().flush().await?;
        }

        // SecurityResult: always present in 3.8; present for VncAuth in 3.3/3.7.
        if negotiated_minor >= 8 || chosen == SecurityType::VncAuth {
            let result = reader.read_u32().await?;
            if result != 0 {
                let reason = if negotiated_minor >= 8 {
                    read_rfb_string(&mut reader, 4096)
                        .await
                        .unwrap_or_else(|_| format!("status code {result}"))
                } else {
                    format!("status code {result}")
                };
                return Err(RfbError::AuthFailed(reason));
            }
        }

        // 3. ClientInit: shared-flag = 1 so we never disconnect a human Guacamole viewer.
        reader.get_mut().write_all(&[1u8]).await?;
        reader.get_mut().flush().await?;

        // 4. ServerInit.
        let width = reader.read_u16().await?;
        let height = reader.read_u16().await?;
        validate_dimensions(width, height)?;

        let mut pf_wire = [0u8; 16];
        reader.read_exact(&mut pf_wire).await?;
        let _server_pf = PixelFormat::from_wire(&pf_wire);

        let desktop_name = read_rfb_string(&mut reader, MAX_DESKTOP_NAME_LEN).await?;

        // 5. Request clean 32-bit BGRA little-endian pixel format & Raw + DesktopSize encodings.
        let desired_pf = PixelFormat::bgra32_le();
        let mut init_msgs = Vec::with_capacity(20 + 12);
        init_msgs.push(MSG_SET_PIXEL_FORMAT);
        init_msgs.extend_from_slice(&[0u8; 3]);
        init_msgs.extend_from_slice(&desired_pf.to_wire());

        init_msgs.push(MSG_SET_ENCODINGS);
        init_msgs.push(0u8);
        init_msgs.extend_from_slice(&2u16.to_be_bytes());
        init_msgs.extend_from_slice(&ENCODING_RAW.to_be_bytes());
        init_msgs.extend_from_slice(&ENCODING_DESKTOP_SIZE.to_be_bytes());

        reader.get_mut().write_all(&init_msgs).await?;
        reader.get_mut().flush().await?;

        Ok(Self {
            reader,
            width,
            height,
            pixel_format: desired_pf,
            desktop_name,
            io_timeout,
            pointer_state: RfbPointerState::default(),
            held_keysyms: Vec::new(),
            poisoned: false,
        })
    }
}

fn parse_rfb_version(banner: &[u8; 12]) -> Result<(u16, u16), RfbError> {
    if &banner[0..4] != b"RFB " || banner[7] != b'.' || banner[11] != b'\n' {
        return Err(RfbError::Protocol(format!(
            "invalid RFB server banner {:?}",
            String::from_utf8_lossy(banner)
        )));
    }
    if !banner[4..7].iter().all(u8::is_ascii_digit) {
        return Err(RfbError::Protocol("non-numeric RFB major version".into()));
    }
    if !banner[8..11].iter().all(u8::is_ascii_digit) {
        return Err(RfbError::Protocol("non-numeric RFB minor version".into()));
    }
    let major = std::str::from_utf8(&banner[4..7])
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| RfbError::Protocol("non-numeric RFB major version".into()))?;
    let minor = std::str::from_utf8(&banner[8..11])
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| RfbError::Protocol("non-numeric RFB minor version".into()))?;
    Ok((major, minor))
}

pub(super) fn validate_dimensions(width: u16, height: u16) -> Result<(), RfbError> {
    if width == 0 || height == 0 {
        return Err(RfbError::Protocol(format!(
            "RFB server reported empty framebuffer {width}x{height}"
        )));
    }
    if width > MAX_FRAMEBUFFER_DIM || height > MAX_FRAMEBUFFER_DIM {
        return Err(RfbError::Protocol(format!(
            "RFB framebuffer {width}x{height} exceeds maximum {MAX_FRAMEBUFFER_DIM}x{MAX_FRAMEBUFFER_DIM}"
        )));
    }
    Ok(())
}

async fn read_rfb_string(
    reader: &mut BufReader<TcpStream>,
    max_len: usize,
) -> Result<String, RfbError> {
    let len = reader.read_u32().await? as usize;
    if len > max_len {
        return Err(RfbError::Protocol(format!(
            "RFB string length {len} exceeds limit {max_len}"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
