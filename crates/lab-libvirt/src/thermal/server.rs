//! Per-domain async loopback TCP server for QEMU `ipmi-bmc-extern`.
//!
//! Each VM with virtual thermal sensors attaches `-chardev socket,id=tlbmc0,host=127.0.0.1,port=<P>,reconnect=1`
//! to its QEMU process. [`ThermalBmcManager`] binds `127.0.0.1:<P>` inside `lab-node` and serves
//! live [`VirtualBmc`] responses over that loopback socket. Updating a sensor's temperature mutates
//! the shared [`VirtualBmc`] in memory, taking effect on the guest's very next IPMI poll.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::sync::{Arc, Mutex, RwLock};

use lab_core::{LabError, LabResult, ThermalConfig};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::ipmi::VirtualBmc;
use super::wire::{
    ExternDecoder, ExternFrame, VM_CMD_VERSION, VM_PROTOCOL_VERSION, encode_command,
    encode_response,
};

struct BmcEntry {
    port: u16,
    bmc: Arc<RwLock<VirtualBmc>>,
    shutdown: watch::Sender<bool>,
}

/// Manages live virtual IPMI BMC listeners for KVM domains on this worker node.
#[derive(Default)]
pub(crate) struct ThermalBmcManager {
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    entries: Mutex<HashMap<String, BmcEntry>>,
}

impl ThermalBmcManager {
    /// Capture the Tokio runtime handle so blocking libvirt paths can spawn async BMC listeners.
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

    /// Ensure a virtual BMC listener is running for `domain` on `preferred_port` (`0` = allocate
    /// an unused loopback port) serving `config`. Returns the bound loopback port.
    pub(crate) fn ensure_running(
        &self,
        domain: &str,
        preferred_port: u16,
        config: ThermalConfig,
        uuid: uuid::Uuid,
    ) -> LabResult<u16> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get(domain)
            && (preferred_port == 0 || entry.port == preferred_port)
        {
            entry
                .bmc
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_config(config);
            return Ok(entry.port);
        }
        // Replace any stale listener bound to a different port.
        if let Some(old) = entries.remove(domain) {
            let _ = old.shutdown.send(true);
        }

        let std_listener = StdTcpListener::bind(SocketAddr::from((
            Ipv4Addr::LOCALHOST,
            preferred_port,
        )))
        .map_err(|e| {
            LabError::backend(
                format!("failed to bind virtual thermal BMC on 127.0.0.1:{preferred_port}: {e}"),
                Some("Ensure loopback ports are available on this KVM compute node."),
            )
        })?;
        std_listener.set_nonblocking(true).map_err(|e| {
            LabError::backend(format!("failed to configure thermal BMC socket: {e}"), None)
        })?;
        let port = std_listener
            .local_addr()
            .map_err(|e| LabError::backend(format!("failed to read thermal BMC port: {e}"), None))?
            .port();

        let handle = self.runtime_handle()?;
        let _guard = handle.enter();
        let listener = TcpListener::from_std(std_listener).map_err(|e| {
            LabError::backend(
                format!("failed to register thermal BMC socket with Tokio: {e}"),
                None,
            )
        })?;

        let bmc = Arc::new(RwLock::new(VirtualBmc::new(config, uuid)));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let dom_label = domain.to_owned();
        let bmc_clone = Arc::clone(&bmc);
        handle.spawn(async move {
            run_listener(dom_label, listener, bmc_clone, shutdown_rx).await;
        });

        entries.insert(
            domain.to_owned(),
            BmcEntry {
                port,
                bmc,
                shutdown: shutdown_tx,
            },
        );
        Ok(port)
    }

    /// Return the live thermal config currently served for `domain`, if a listener is active.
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

    /// Stop and remove the virtual BMC listener for `domain`, releasing its loopback port.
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

async fn run_listener(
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
                serve_connection(&domain, stream, &bmc, &mut shutdown).await;
                if *shutdown.borrow() {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(domain = %domain, error = %e, "thermal BMC accept failed");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
    tracing::debug!(domain = %domain, "virtual thermal BMC listener stopped");
}

async fn serve_connection(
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
                && let Err(e) = stream.write_all(&bytes).await
            {
                tracing::debug!(domain = %domain, error = %e, "thermal BMC socket write failed");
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

    #[tokio::test]
    async fn loopback_bmc_serves_live_temperature_updates() {
        let mgr = ThermalBmcManager::new(tokio::runtime::Handle::current());
        let port = mgr
            .ensure_running(
                "tl-test-thermal",
                0,
                ThermalConfig::default_enabled(),
                uuid::Uuid::nil(),
            )
            .unwrap();

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        // Handshake version command.
        client
            .write_all(&encode_command(&[VM_CMD_VERSION, VM_PROTOCOL_VERSION]))
            .await
            .unwrap();
        let mut resp_buf = [0u8; 128];
        let n = client.read(&mut resp_buf).await.unwrap();
        let mut dec = ExternDecoder::default();
        assert_eq!(
            dec.push(&resp_buf[..n]),
            vec![ExternFrame::Command(vec![
                VM_CMD_VERSION,
                VM_PROTOCOL_VERSION
            ])]
        );

        assert_eq!(read_sensor1(&mut client).await, (0, 42, 0x40, 0x00));

        // Live-update CPU sensor to 99°C without reconnecting.
        let mut hot = ThermalConfig::default_enabled();
        hot.sensors[0].temperature_c = 99.0;
        let same_port = mgr
            .ensure_running("tl-test-thermal", port, hot, uuid::Uuid::nil())
            .unwrap();
        assert_eq!(same_port, port);

        assert_eq!(read_sensor1(&mut client).await, (0, 99, 0x40, 0x18));
        mgr.stop("tl-test-thermal");
    }
}
