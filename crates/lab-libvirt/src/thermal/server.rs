//! Per-domain async loopback TCP servers for virtual thermal sensors.
//!
//! Each VM with virtual thermal sensors gets two loopback TCP listeners managed together by
//! [`ThermalBmcManager`] sharing one live [`VirtualBmc`] state:
//! 1. **IPMI 2.0 BMC (`bmc_port`)**: serves QEMU `ipmi-bmc-extern` over `isa-ipmi-kcs`
//!    (`Microsoft_IPMI`, `ipmitool`, `ipmi_hwmon`).
//! 2. **ACPI Thermal Zone UART (`acpi_port`)**: serves QEMU `isa-serial` (`0x02E0`) polled by
//!    our ACPI SSDT `\_TZ.TZ00`..`TZ0F` `_TMP` methods (Windows PDH
//!    `\Thermal Zone Information(*)\Temperature`, `MSAcpi_ThermalZoneTemperature`, and Linux
//!    `/sys/class/thermal/thermal_zone*/temp`).

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use lab_core::{LabError, LabResult, ThermalConfig};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::acpi::{UART_REQ_TEMP_PREFIX, celsius_to_decikelvin};
use super::ipmi::VirtualBmc;
use super::wire::{
    ExternDecoder, ExternFrame, VM_CMD_VERSION, VM_PROTOCOL_VERSION, encode_command,
    encode_response,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound loopback TCP ports for one domain's virtual thermal hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ThermalPorts {
    /// Loopback port backing QEMU `ipmi-bmc-extern`.
    pub(crate) bmc_port: u16,
    /// Loopback port backing QEMU `isa-serial` (`0x02E0`) for ACPI `ThermalZone` `_TMP`.
    pub(crate) acpi_port: u16,
}

struct BmcEntry {
    ports: ThermalPorts,
    bmc: Arc<RwLock<VirtualBmc>>,
    shutdown: watch::Sender<bool>,
}

/// Manages live virtual IPMI BMC and ACPI thermal UART listeners for KVM domains on this node.
#[derive(Default)]
pub(crate) struct ThermalBmcManager {
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    entries: Mutex<HashMap<String, BmcEntry>>,
}

impl ThermalBmcManager {
    /// Capture the Tokio runtime handle so blocking libvirt paths can spawn async listeners.
    pub(crate) fn new(handle: tokio::runtime::Handle) -> Self {
        Self {
            runtime: Mutex::new(Some(handle)),
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn runtime_handle(&self) -> LabResult<tokio::runtime::Handle> {
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            return Ok(h);
        }
        self.runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                LabError::backend("thermal BMC manager has no Tokio runtime handle", None)
            })
    }

    /// Ensure both virtual thermal listeners (IPMI BMC + ACPI UART) are running for `domain` on
    /// `preferred_bmc_port` / `preferred_acpi_port` (`0` = allocate an unused loopback port).
    pub(crate) fn ensure_running(
        &self,
        domain: &str,
        preferred_bmc_port: u16,
        preferred_acpi_port: u16,
        config: ThermalConfig,
        uuid: uuid::Uuid,
    ) -> LabResult<ThermalPorts> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get(domain)
            && (preferred_bmc_port == 0 || entry.ports.bmc_port == preferred_bmc_port)
            && (preferred_acpi_port == 0 || entry.ports.acpi_port == preferred_acpi_port)
        {
            entry
                .bmc
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_config(config);
            return Ok(entry.ports);
        }
        // Replace any stale listeners bound to different ports.
        if let Some(old) = entries.remove(domain) {
            let _ = old.shutdown.send(true);
        }

        let (bmc_std, bmc_port) = bind_loopback("IPMI BMC", preferred_bmc_port)?;
        let (acpi_std, acpi_port) = bind_loopback("ACPI thermal UART", preferred_acpi_port)?;

        let handle = self.runtime_handle()?;
        let _guard = handle.enter();
        let bmc_listener = TcpListener::from_std(bmc_std).map_err(|e| {
            LabError::backend(
                format!("failed to register thermal BMC socket with Tokio: {e}"),
                None,
            )
        })?;
        let acpi_listener = TcpListener::from_std(acpi_std).map_err(|e| {
            LabError::backend(
                format!("failed to register ACPI thermal UART socket with Tokio: {e}"),
                None,
            )
        })?;

        let bmc = Arc::new(RwLock::new(VirtualBmc::new(config, uuid)));
        let (shutdown_tx, bmc_rx) = watch::channel(false);
        let acpi_rx = shutdown_tx.subscribe();

        let bmc_domain = domain.to_owned();
        let bmc_ref = Arc::clone(&bmc);
        handle.spawn(async move {
            run_bmc_listener(bmc_domain, bmc_listener, bmc_ref, bmc_rx).await;
        });

        let acpi_domain = domain.to_owned();
        let acpi_ref = Arc::clone(&bmc);
        handle.spawn(async move {
            run_acpi_uart_listener(acpi_domain, acpi_listener, acpi_ref, acpi_rx).await;
        });

        let ports = ThermalPorts {
            bmc_port,
            acpi_port,
        };
        entries.insert(
            domain.to_owned(),
            BmcEntry {
                ports,
                bmc,
                shutdown: shutdown_tx,
            },
        );
        Ok(ports)
    }

    /// Return the live thermal config currently served for `domain`, if active.
    pub(crate) fn current_config(&self, domain: &str) -> Option<ThermalConfig> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.get(domain).map(|e| {
            e.bmc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .config()
        })
    }

    /// Stop and remove the virtual thermal listeners for `domain`, releasing both loopback ports.
    pub(crate) fn stop(&self, domain: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.remove(domain) {
            let _ = entry.shutdown.send(true);
        }
    }
}

impl Drop for ThermalBmcManager {
    fn drop(&mut self) {
        let entries = self
            .entries
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, entry) in entries.drain() {
            let _ = entry.shutdown.send(true);
        }
    }
}

fn bind_loopback(kind: &str, preferred_port: u16) -> LabResult<(StdTcpListener, u16)> {
    let std_listener =
        StdTcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, preferred_port))).map_err(
            |e| {
                LabError::backend(
                    format!("failed to bind virtual {kind} on 127.0.0.1:{preferred_port}: {e}"),
                    Some("Ensure loopback ports are available on this KVM compute node."),
                )
            },
        )?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| LabError::backend(format!("failed to configure {kind} socket: {e}"), None))?;
    let port = std_listener
        .local_addr()
        .map_err(|e| LabError::backend(format!("failed to read {kind} port: {e}"), None))?
        .port();
    Ok((std_listener, port))
}

async fn write_with_timeout(
    stream: &mut TcpStream,
    bytes: &[u8],
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        _ = shutdown.changed() => !*shutdown.borrow(),
        res = tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(bytes)) => {
            matches!(res, Ok(Ok(())))
        }
    }
}

async fn run_bmc_listener(
    domain: String,
    listener: TcpListener,
    bmc: Arc<RwLock<VirtualBmc>>,
    mut shutdown: watch::Receiver<bool>,
) {
    tracing::debug!(domain = %domain, "virtual thermal BMC listener started");
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
                continue;
            }
            res = listener.accept() => res,
        };
        match accepted {
            Ok((stream, peer)) => {
                if !peer.ip().is_loopback() {
                    tracing::warn!(domain = %domain, %peer, "rejected non-loopback thermal BMC connection");
                    continue;
                }
                let _ = stream.set_nodelay(true);
                serve_bmc_connection(&domain, stream, &bmc, &mut shutdown).await;
                if *shutdown.borrow() {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(domain = %domain, error = %e, "thermal BMC accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    tracing::debug!(domain = %domain, "virtual thermal BMC listener stopped");
}

async fn serve_bmc_connection(
    domain: &str,
    mut stream: TcpStream,
    bmc: &Arc<RwLock<VirtualBmc>>,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut decoder = ExternDecoder::default();
    let mut buf = [0u8; 512];
    loop {
        let n = tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
                continue;
            }
            res = stream.read(&mut buf) => match res {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) => {
                    tracing::debug!(domain = %domain, error = %e, "thermal BMC socket read ended");
                    return;
                }
            }
        };
        for frame in decoder.push(&buf[..n]) {
            let reply = match frame {
                ExternFrame::Command(cmd) => match cmd.first().copied() {
                    Some(VM_CMD_VERSION) => {
                        Some(encode_command(&[VM_CMD_VERSION, VM_PROTOCOL_VERSION]))
                    }
                    _ => None,
                },
                ExternFrame::Message {
                    msg_id,
                    netfn_lun,
                    cmd,
                    data,
                } => {
                    let (cc, body) = bmc
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .handle(netfn_lun, cmd, &data);
                    Some(encode_response(msg_id, netfn_lun, cmd, cc, &body))
                }
            };
            if let Some(bytes) = reply
                && !write_with_timeout(&mut stream, &bytes, shutdown).await
            {
                tracing::debug!(domain = %domain, "thermal BMC socket write failed or timed out");
                return;
            }
        }
    }
}

async fn run_acpi_uart_listener(
    domain: String,
    listener: TcpListener,
    bmc: Arc<RwLock<VirtualBmc>>,
    mut shutdown: watch::Receiver<bool>,
) {
    tracing::debug!(domain = %domain, "virtual ACPI thermal UART listener started");
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
                continue;
            }
            res = listener.accept() => res,
        };
        match accepted {
            Ok((stream, peer)) => {
                if !peer.ip().is_loopback() {
                    tracing::warn!(domain = %domain, %peer, "rejected non-loopback ACPI thermal UART connection");
                    continue;
                }
                let _ = stream.set_nodelay(true);
                serve_acpi_uart_connection(&domain, stream, &bmc, &mut shutdown).await;
                if *shutdown.borrow() {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(domain = %domain, error = %e, "ACPI thermal UART accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    tracing::debug!(domain = %domain, "virtual ACPI thermal UART listener stopped");
}

async fn serve_acpi_uart_connection(
    domain: &str,
    mut stream: TcpStream,
    bmc: &Arc<RwLock<VirtualBmc>>,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut buf = [0u8; 64];
    loop {
        let n = tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
                continue;
            }
            res = stream.read(&mut buf) => match res {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) => {
                    tracing::debug!(domain = %domain, error = %e, "ACPI thermal UART read ended");
                    return;
                }
            }
        };
        for &req in &buf[..n] {
            if (req & 0xF0) != UART_REQ_TEMP_PREFIX {
                continue;
            }
            let idx = usize::from(req & 0x0F);
            let decik: u16 = {
                let guard = bmc
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let cfg = guard.config();
                match cfg.sensors.get(idx) {
                    Some(s) if !s.fault => celsius_to_decikelvin(s.temperature_c),
                    _ => 0,
                }
            };
            if !write_with_timeout(&mut stream, &decik.to_be_bytes(), shutdown).await {
                tracing::debug!(domain = %domain, "ACPI thermal UART write failed or timed out");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read_sensor1(stream: &mut TcpStream) -> (u8, i8, u8, u8) {
        let msg_id = 0x07u8;
        let netfn_lun = 0x04u8 << 2;
        let cmd = 0x2Du8;
        let snum = 0x01u8;
        let csum = 0u8.wrapping_sub(
            msg_id
                .wrapping_add(netfn_lun)
                .wrapping_add(cmd)
                .wrapping_add(snum),
        );
        let frame = [
            msg_id,
            netfn_lun,
            cmd,
            snum,
            csum,
            super::super::wire::VM_MSG_CHAR,
        ];
        stream.write_all(&frame).await.unwrap();
        let mut b = [0u8; 128];
        let n = stream.read(&mut b).await.unwrap();
        let mut d = ExternDecoder::default();
        let frames = d.push(&b[..n]);
        let ExternFrame::Message { data, .. } = &frames[0] else {
            panic!("expected message frame");
        };
        (data[0], data[1] as i8, data[2], data[3])
    }

    async fn read_acpi_uart(stream: &mut TcpStream, idx: u8) -> u16 {
        stream
            .write_all(&[UART_REQ_TEMP_PREFIX | idx])
            .await
            .unwrap();
        let mut resp = [0u8; 2];
        stream.read_exact(&mut resp).await.unwrap();
        u16::from_be_bytes(resp)
    }

    #[tokio::test]
    async fn loopback_bmc_and_acpi_uart_serve_live_temperature_updates() {
        let mgr = ThermalBmcManager::new(tokio::runtime::Handle::current());
        let ports = mgr
            .ensure_running(
                "tl-test-thermal",
                0,
                0,
                ThermalConfig::default_enabled(),
                uuid::Uuid::nil(),
            )
            .unwrap();

        let mut bmc_client = TcpStream::connect((Ipv4Addr::LOCALHOST, ports.bmc_port))
            .await
            .unwrap();
        let mut uart_client = TcpStream::connect((Ipv4Addr::LOCALHOST, ports.acpi_port))
            .await
            .unwrap();

        // IPMI handshake version command.
        bmc_client
            .write_all(&encode_command(&[VM_CMD_VERSION, VM_PROTOCOL_VERSION]))
            .await
            .unwrap();
        let mut resp_buf = [0u8; 128];
        let n = bmc_client.read(&mut resp_buf).await.unwrap();
        let mut dec = ExternDecoder::default();
        assert_eq!(
            dec.push(&resp_buf[..n]),
            vec![ExternFrame::Command(vec![
                VM_CMD_VERSION,
                VM_PROTOCOL_VERSION
            ])]
        );

        assert_eq!(read_sensor1(&mut bmc_client).await, (0, 42, 0x40, 0x00));
        assert_eq!(read_acpi_uart(&mut uart_client, 0).await, 3152);
        assert_eq!(read_acpi_uart(&mut uart_client, 1).await, 3012);

        // Live-update CPU sensor to 99°C without reconnecting.
        let mut hot = ThermalConfig::default_enabled();
        hot.sensors[0].temperature_c = 99.0;
        let same_ports = mgr
            .ensure_running(
                "tl-test-thermal",
                ports.bmc_port,
                ports.acpi_port,
                hot,
                uuid::Uuid::nil(),
            )
            .unwrap();
        assert_eq!(same_ports, ports);

        assert_eq!(read_sensor1(&mut bmc_client).await, (0, 99, 0x40, 0x18));
        assert_eq!(read_acpi_uart(&mut uart_client, 0).await, 3722);

        // Faulted sensor reports 0x60 over IPMI and 0 over ACPI UART.
        let mut faulted = ThermalConfig::default_enabled();
        faulted.sensors[0].fault = true;
        mgr.ensure_running(
            "tl-test-thermal",
            ports.bmc_port,
            ports.acpi_port,
            faulted,
            uuid::Uuid::nil(),
        )
        .unwrap();
        assert_eq!(read_sensor1(&mut bmc_client).await.2, 0x60);
        assert_eq!(read_acpi_uart(&mut uart_client, 0).await, 0);

        mgr.stop("tl-test-thermal");
    }
}
