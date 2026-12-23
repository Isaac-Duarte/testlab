//! Per-domain async loopback TCP server for the virtual ACPI battery UART (`0x02D0`).
//!
//! Each VM with virtual battery hardware gets one loopback TCP listener managed by
//! [`BatteryAcpiManager`] serving QEMU `isa-serial` (`index=2,iobase=0x02d0,irq=0,chardev=tlbat0`).
//! Live updates via [`BatteryAcpiManager::ensure_running`] bump monotonic `u8` epoch counters
//! (`ac_epoch`, `info_epoch`, `status_epoch`) whenever relevant fields change so the guest's 1 s
//! `\_TZ.BTZN` poller triggers targeted ACPI `Notify` events (`AC0 0x80`, `BAT0 0x81`, `BAT0 0x80`)
//! without reconnecting or rebooting.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use lab_core::{BatteryConfig, LabError, LabResult};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::acpi::{
    DEFAULT_PACK_TEMP_DECIK, UART_CMD_AC_PSR, UART_CMD_BAT_BIX_NUMS, UART_CMD_BAT_BST,
    UART_CMD_BAT_STA, UART_CMD_BAT_STR_PREFIX, UART_CMD_POLL, bix_numeric_values, bst_values,
    sanitize_ascii,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Live battery state + monotonic `u8` ACPI notification epochs served over loopback UART.
struct VirtualBatteryState {
    config: BatteryConfig,
    ac_epoch: u8,
    info_epoch: u8,
    status_epoch: u8,
}

impl VirtualBatteryState {
    fn new(config: BatteryConfig) -> Self {
        Self {
            config,
            ac_epoch: 0,
            info_epoch: 0,
            status_epoch: 0,
        }
    }

    fn config(&self) -> BatteryConfig {
        self.config.clone()
    }

    fn set_config(&mut self, next: BatteryConfig) {
        let prev = &self.config;
        let ac_changed = prev.ac_online != next.ac_online;
        let info_changed = prev.present != next.present
            || bix_numeric_values(prev) != bix_numeric_values(&next)
            || prev.model != next.model
            || prev.serial != next.serial
            || prev.chemistry != next.chemistry
            || prev.oem != next.oem;
        let status_changed = prev.present != next.present
            || prev.ac_online != next.ac_online
            || bst_values(prev) != bst_values(&next);

        if ac_changed {
            self.ac_epoch = self.ac_epoch.wrapping_add(1);
        }
        if info_changed {
            self.info_epoch = self.info_epoch.wrapping_add(1);
        }
        if status_changed {
            self.status_epoch = self.status_epoch.wrapping_add(1);
        }
        self.config = next;
    }

    fn handle_request(&self, req: u8) -> Option<Vec<u8>> {
        match req {
            UART_CMD_POLL => {
                let [t_hi, t_lo] = DEFAULT_PACK_TEMP_DECIK.to_be_bytes();
                Some(vec![
                    self.ac_epoch,
                    self.info_epoch,
                    self.status_epoch,
                    t_hi,
                    t_lo,
                ])
            }
            UART_CMD_AC_PSR => Some(vec![u8::from(self.config.ac_online)]),
            UART_CMD_BAT_STA => Some(vec![if self.config.present { 0x1F } else { 0x0F }]),
            UART_CMD_BAT_BST => {
                let mut out = Vec::with_capacity(16);
                for v in bst_values(&self.config) {
                    out.extend_from_slice(&v.to_be_bytes());
                }
                Some(out)
            }
            UART_CMD_BAT_BIX_NUMS => {
                let mut out = Vec::with_capacity(24);
                for v in bix_numeric_values(&self.config) {
                    out.extend_from_slice(&v.to_be_bytes());
                }
                Some(out)
            }
            r if (r & 0xF0) == UART_CMD_BAT_STR_PREFIX => {
                let s = match r & 0x0F {
                    0 => &self.config.model,
                    1 => &self.config.serial,
                    2 => &self.config.chemistry,
                    3 => &self.config.oem,
                    _ => return None,
                };
                let bytes = sanitize_ascii(s);
                let mut out = Vec::with_capacity(1 + bytes.len());
                out.push(u8::try_from(bytes.len()).unwrap_or(0));
                out.extend_from_slice(&bytes);
                Some(out)
            }
            _ => None,
        }
    }
}

struct BatteryEntry {
    port: u16,
    state: Arc<RwLock<VirtualBatteryState>>,
    shutdown: watch::Sender<bool>,
}

/// Manages per-domain loopback TCP ACPI battery UART listeners for KVM domains on this node.
#[derive(Default)]
pub(crate) struct BatteryAcpiManager {
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    entries: Mutex<HashMap<String, BatteryEntry>>,
    /// Last configured battery profile remembered across VM stop/start cycles until disabled or
    /// deleted.
    last_configs: Mutex<HashMap<String, BatteryConfig>>,
}

impl BatteryAcpiManager {
    /// Capture the Tokio runtime handle so blocking libvirt paths can spawn async listeners.
    pub(crate) fn new(handle: tokio::runtime::Handle) -> Self {
        Self {
            runtime: Mutex::new(Some(handle)),
            entries: Mutex::new(HashMap::new()),
            last_configs: Mutex::new(HashMap::new()),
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
                LabError::backend("battery ACPI manager has no Tokio runtime handle", None)
            })
    }

    /// Ensure the virtual battery ACPI UART listener is running for `domain` on `preferred_port`
    /// (`0` = allocate an unused loopback port; falls back to an ephemeral port if `preferred_port`
    /// is occupied by another process, suitable before VM start when domain XML can be updated).
    pub(crate) fn ensure_running(
        &self,
        domain: &str,
        preferred_port: u16,
        config: BatteryConfig,
    ) -> LabResult<u16> {
        self.ensure_running_inner(domain, preferred_port, config, true)
    }

    /// Ensure the virtual battery ACPI UART listener is running for a **running** `domain` on the
    /// exact `required_port` embedded in its active QEMU command line.
    ///
    /// Never silently falls back to an unreachable ephemeral port: if `required_port` was taken by
    /// another process, returns an actionable error asking the user to restart the VM.
    pub(crate) fn ensure_running_exact(
        &self,
        domain: &str,
        required_port: u16,
        config: BatteryConfig,
    ) -> LabResult<u16> {
        if required_port == 0 {
            return Err(LabError::conflict(
                format!(
                    "virtual battery UART port for running machine '{domain}' is unknown; restart it to re-bind"
                ),
                Some(
                    "Stop and start the machine so Testlab can attach a fresh loopback battery port.",
                ),
            ));
        }
        self.ensure_running_inner(domain, required_port, config, false)
    }

    fn ensure_running_inner(
        &self,
        domain: &str,
        preferred_port: u16,
        config: BatteryConfig,
        allow_ephemeral_fallback: bool,
    ) -> LabResult<u16> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get(domain)
            && (preferred_port == 0 || entry.port == preferred_port)
        {
            entry
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_config(config.clone());
            self.last_configs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(domain.to_owned(), config);
            return Ok(entry.port);
        }
        // Replace any stale listener bound to a different port.
        if let Some(old) = entries.remove(domain) {
            let _ = old.shutdown.send(true);
        }

        let (std_listener, port) = match bind_loopback(preferred_port) {
            Ok(bound) => bound,
            Err(_) if preferred_port != 0 && allow_ephemeral_fallback => bind_loopback(0)?,
            Err(e) if preferred_port != 0 => {
                return Err(LabError::conflict(
                    format!(
                        "virtual battery loopback port 127.0.0.1:{preferred_port} for running machine '{domain}' is already in use ({e})"
                    ),
                    Some(
                        "Restart the machine so Testlab can allocate a fresh loopback battery port.",
                    ),
                ));
            }
            Err(e) => return Err(e),
        };

        let handle = self.runtime_handle()?;
        let _guard = handle.enter();
        let listener = TcpListener::from_std(std_listener).map_err(|e| {
            LabError::backend(
                format!("failed to register ACPI battery UART socket with Tokio: {e}"),
                None,
            )
        })?;

        self.last_configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(domain.to_owned(), config.clone());

        let state = Arc::new(RwLock::new(VirtualBatteryState::new(config)));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let task_domain = domain.to_owned();
        let task_state = Arc::clone(&state);
        handle.spawn(async move {
            run_battery_uart_listener(task_domain, listener, task_state, shutdown_rx).await;
        });

        entries.insert(
            domain.to_owned(),
            BatteryEntry {
                port,
                state,
                shutdown: shutdown_tx,
            },
        );
        Ok(port)
    }

    /// Record `config` for a stopped VM without opening (or keeping open) an active loopback TCP
    /// listener; the next VM start will bind the listener and serve `config`.
    pub(crate) fn set_stopped_config(&self, domain: &str, config: BatteryConfig) {
        self.suspend(domain);
        self.last_configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(domain.to_owned(), config);
    }

    /// Probe an unused host loopback TCP port for a stopped domain's XML without keeping a socket
    /// open while the VM is powered off.
    pub(crate) fn allocate_ephemeral_port() -> LabResult<u16> {
        let (_listener, port) = bind_loopback(0)?;
        Ok(port)
    }

    /// Return the live (or last applied) battery config for `domain`, if known.
    pub(crate) fn current_config(&self, domain: &str) -> Option<BatteryConfig> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get(domain) {
            return Some(
                entry
                    .state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .config(),
            );
        }
        drop(entries);
        self.last_configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(domain)
            .cloned()
    }

    /// Stop the active TCP listener for a stopped VM while remembering its last battery config so
    /// the next start restores it cleanly.
    pub(crate) fn suspend(&self, domain: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.remove(domain) {
            let _ = entry.shutdown.send(true);
        }
    }

    /// Stop the listener and forget all cached battery state for `domain` (on disable or delete).
    pub(crate) fn stop(&self, domain: &str) {
        self.suspend(domain);
        self.last_configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(domain);
    }
}

impl Drop for BatteryAcpiManager {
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

fn bind_loopback(preferred_port: u16) -> LabResult<(StdTcpListener, u16)> {
    let std_listener = StdTcpListener::bind(SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        preferred_port,
    )))
    .map_err(|e| {
        LabError::backend(
            format!("failed to bind virtual ACPI battery UART on 127.0.0.1:{preferred_port}: {e}"),
            Some("Ensure loopback ports are available on this KVM compute node."),
        )
    })?;
    std_listener.set_nonblocking(true).map_err(|e| {
        LabError::backend(
            format!("failed to configure ACPI battery UART socket: {e}"),
            None,
        )
    })?;
    let port = std_listener
        .local_addr()
        .map_err(|e| {
            LabError::backend(format!("failed to read ACPI battery UART port: {e}"), None)
        })?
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
        changed = shutdown.changed() => {
            changed.is_ok() && !*shutdown.borrow()
        }
        res = tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(bytes)) => {
            matches!(res, Ok(Ok(())))
        }
    }
}

async fn run_battery_uart_listener(
    domain: String,
    listener: TcpListener,
    state: Arc<RwLock<VirtualBatteryState>>,
    mut shutdown: watch::Receiver<bool>,
) {
    tracing::debug!(domain = %domain, "virtual ACPI battery UART listener started");
    loop {
        let accepted = tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            res = listener.accept() => res,
        };
        match accepted {
            Ok((stream, peer)) => {
                if !peer.ip().is_loopback() {
                    tracing::warn!(
                        domain = %domain,
                        %peer,
                        "rejected non-loopback ACPI battery UART connection"
                    );
                    continue;
                }
                let _ = stream.set_nodelay(true);
                serve_battery_uart_connection(&domain, stream, &state, &mut shutdown).await;
                if *shutdown.borrow() || shutdown.has_changed().is_err() {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(domain = %domain, error = %e, "ACPI battery UART accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    tracing::debug!(domain = %domain, "virtual ACPI battery UART listener stopped");
}

async fn serve_battery_uart_connection(
    domain: &str,
    mut stream: TcpStream,
    state: &Arc<RwLock<VirtualBatteryState>>,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut buf = [0u8; 64];
    loop {
        let n = tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
                continue;
            }
            res = stream.read(&mut buf) => match res {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) => {
                    tracing::debug!(domain = %domain, error = %e, "ACPI battery UART read ended");
                    return;
                }
            }
        };
        for &req in &buf[..n] {
            let reply = state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .handle_request(req);
            if let Some(bytes) = reply
                && !write_with_timeout(&mut stream, &bytes, shutdown).await
            {
                tracing::debug!(
                    domain = %domain,
                    "ACPI battery UART write failed or timed out"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::BatteryState;

    async fn poll(stream: &mut TcpStream) -> (u8, u8, u8, u16) {
        stream.write_all(&[UART_CMD_POLL]).await.unwrap();
        let mut resp = [0u8; 5];
        stream.read_exact(&mut resp).await.unwrap();
        (
            resp[0],
            resp[1],
            resp[2],
            u16::from_be_bytes([resp[3], resp[4]]),
        )
    }

    async fn read_u8(stream: &mut TcpStream, cmd: u8) -> u8 {
        stream.write_all(&[cmd]).await.unwrap();
        let mut b = [0u8; 1];
        stream.read_exact(&mut b).await.unwrap();
        b[0]
    }

    async fn read_bst(stream: &mut TcpStream) -> [u32; 4] {
        stream.write_all(&[UART_CMD_BAT_BST]).await.unwrap();
        let mut buf = [0u8; 16];
        stream.read_exact(&mut buf).await.unwrap();
        [
            u32::from_be_bytes(buf[0..4].try_into().unwrap()),
            u32::from_be_bytes(buf[4..8].try_into().unwrap()),
            u32::from_be_bytes(buf[8..12].try_into().unwrap()),
            u32::from_be_bytes(buf[12..16].try_into().unwrap()),
        ]
    }

    async fn read_bix_nums(stream: &mut TcpStream) -> [u32; 6] {
        stream.write_all(&[UART_CMD_BAT_BIX_NUMS]).await.unwrap();
        let mut buf = [0u8; 24];
        stream.read_exact(&mut buf).await.unwrap();
        [
            u32::from_be_bytes(buf[0..4].try_into().unwrap()),
            u32::from_be_bytes(buf[4..8].try_into().unwrap()),
            u32::from_be_bytes(buf[8..12].try_into().unwrap()),
            u32::from_be_bytes(buf[12..16].try_into().unwrap()),
            u32::from_be_bytes(buf[16..20].try_into().unwrap()),
            u32::from_be_bytes(buf[20..24].try_into().unwrap()),
        ]
    }

    async fn read_str(stream: &mut TcpStream, idx: u8) -> String {
        stream
            .write_all(&[UART_CMD_BAT_STR_PREFIX | idx])
            .await
            .unwrap();
        let mut len_b = [0u8; 1];
        stream.read_exact(&mut len_b).await.unwrap();
        let mut data = vec![0u8; usize::from(len_b[0])];
        stream.read_exact(&mut data).await.unwrap();
        String::from_utf8(data).unwrap()
    }

    #[tokio::test]
    async fn loopback_uart_serves_live_battery_state_and_epoch_bumps() {
        let mgr = BatteryAcpiManager::new(tokio::runtime::Handle::current());
        let initial = BatteryConfig::default_enabled();
        let port = mgr
            .ensure_running("tl-test-bat", 0, initial.clone())
            .unwrap();

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();

        assert_eq!(poll(&mut client).await, (0, 0, 0, DEFAULT_PACK_TEMP_DECIK));
        assert_eq!(read_u8(&mut client, UART_CMD_AC_PSR).await, 1);
        assert_eq!(read_u8(&mut client, UART_CMD_BAT_STA).await, 0x1F);
        assert_eq!(read_bst(&mut client).await, [0x00, 0, 60_000, 12_540]);
        assert_eq!(
            read_bix_nums(&mut client).await,
            [60_000, 60_000, 11_400, 6_000, 3_000, 12]
        );
        assert_eq!(read_str(&mut client, 0).await, "TL-BAT01");
        assert_eq!(read_str(&mut client, 1).await, "TL000001");
        assert_eq!(read_str(&mut client, 2).await, "LION");
        assert_eq!(read_str(&mut client, 3).await, "Testlab");

        // No-op update must NOT bump any epoch.
        assert_eq!(
            mgr.ensure_running("tl-test-bat", port, initial.clone())
                .unwrap(),
            port
        );
        assert_eq!(poll(&mut client).await, (0, 0, 0, DEFAULT_PACK_TEMP_DECIK));

        // 1. Charge/state/rate change bumps ONLY status_epoch.
        let mut charging = initial.clone();
        charging.charge_percent = 50.0;
        charging.state = BatteryState::Charging;
        charging.rate_mw = 30_000;
        charging.voltage_mv = 12_100;
        mgr.ensure_running("tl-test-bat", port, charging.clone())
            .unwrap();
        assert_eq!(poll(&mut client).await, (0, 0, 1, DEFAULT_PACK_TEMP_DECIK));
        assert_eq!(read_bst(&mut client).await, [0x02, 30_000, 30_000, 12_100]);

        // 2. Unplug AC -> bumps ac_epoch AND status_epoch (not info_epoch).
        let mut discharging = charging.clone();
        discharging.ac_online = false;
        discharging.state = BatteryState::Discharging;
        discharging.rate_mw = 15_000;
        mgr.ensure_running("tl-test-bat", port, discharging.clone())
            .unwrap();
        assert_eq!(poll(&mut client).await, (1, 0, 2, DEFAULT_PACK_TEMP_DECIK));
        assert_eq!(read_u8(&mut client, UART_CMD_AC_PSR).await, 0);
        assert_eq!(read_bst(&mut client).await, [0x01, 15_000, 30_000, 12_100]);

        // 3. Degraded health + new metadata strings -> bumps info_epoch AND status_epoch
        //    (remaining_mwh shrinks with full_charge_capacity_mwh).
        let mut degraded = discharging.clone();
        degraded.full_charge_capacity_mwh = 30_000;
        degraded.cycle_count = 920;
        degraded.model = "WORN-99".into();
        degraded.oem = "AcmePower".into();
        mgr.ensure_running("tl-test-bat", port, degraded.clone())
            .unwrap();
        assert_eq!(poll(&mut client).await, (1, 1, 3, DEFAULT_PACK_TEMP_DECIK));
        assert_eq!(
            read_bix_nums(&mut client).await,
            [60_000, 30_000, 11_400, 3_000, 1_500, 920]
        );
        assert_eq!(read_bst(&mut client).await, [0x01, 15_000, 15_000, 12_100]);
        assert_eq!(read_str(&mut client, 0).await, "WORN-99");
        assert_eq!(read_str(&mut client, 3).await, "AcmePower");

        // 4. Metadata-only change (serial) -> bumps ONLY info_epoch.
        let mut reserial = degraded.clone();
        reserial.serial = "SN-9999".into();
        mgr.ensure_running("tl-test-bat", port, reserial.clone())
            .unwrap();
        assert_eq!(poll(&mut client).await, (1, 2, 3, DEFAULT_PACK_TEMP_DECIK));
        assert_eq!(read_str(&mut client, 1).await, "SN-9999");

        // 5. Remove battery + plug AC -> bumps ac_epoch, info_epoch, AND status_epoch.
        let mut missing = reserial;
        missing.ac_online = true;
        missing.present = false;
        missing.state = BatteryState::NotCharging;
        missing.rate_mw = 0;
        missing.voltage_mv = 0;
        mgr.ensure_running("tl-test-bat", port, missing).unwrap();
        assert_eq!(poll(&mut client).await, (2, 3, 4, DEFAULT_PACK_TEMP_DECIK));
        assert_eq!(read_u8(&mut client, UART_CMD_AC_PSR).await, 1);
        assert_eq!(read_u8(&mut client, UART_CMD_BAT_STA).await, 0x0F);
        assert_eq!(
            read_bst(&mut client).await,
            [0, u32::MAX, u32::MAX, u32::MAX]
        );

        // Suspend releases listener while remembering config; stop forgets config.
        mgr.suspend("tl-test-bat");
        assert!(mgr.current_config("tl-test-bat").is_some());
        mgr.stop("tl-test-bat");
        assert!(mgr.current_config("tl-test-bat").is_none());
    }

    #[tokio::test]
    async fn dropped_shutdown_sender_exits_listener_and_connection_without_busy_loop() {
        let (std_listener, port) = bind_loopback(0).unwrap();
        let listener = TcpListener::from_std(std_listener).unwrap();
        let state = Arc::new(RwLock::new(VirtualBatteryState::new(
            BatteryConfig::default_enabled(),
        )));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let task = tokio::spawn(run_battery_uart_listener(
            "tl-drop-test".into(),
            listener,
            state,
            shutdown_rx,
        ));
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        assert_eq!(read_u8(&mut client, UART_CMD_AC_PSR).await, 1);

        // Dropping sender without sending `true` must cleanly terminate both connection and listener.
        drop(shutdown_tx);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("listener task exited promptly on dropped shutdown sender")
            .unwrap();
    }

    #[tokio::test]
    async fn ensure_running_exact_errors_when_port_is_stolen_and_stopped_config_binds_no_socket() {
        let mgr = BatteryAcpiManager::new(tokio::runtime::Handle::current());

        // Occupying a loopback port must cause ensure_running_exact to return an actionable error
        // rather than silently binding a different ephemeral port.
        let (occupier, stolen_port) = bind_loopback(0).unwrap();
        let err = mgr
            .ensure_running_exact("tl-running", stolen_port, BatteryConfig::default_enabled())
            .unwrap_err();
        assert_eq!(err.code(), "conflict", "{err}");
        assert!(
            err.to_string().contains(&stolen_port.to_string()),
            "error should cite the occupied port: {err}"
        );
        drop(occupier);

        // set_stopped_config updates stored config without opening any listener socket.
        let mut cfg = BatteryConfig::default_enabled();
        cfg.charge_percent = 42.0;
        mgr.set_stopped_config("tl-stopped", cfg);
        assert_eq!(
            mgr.current_config("tl-stopped").map(|c| c.charge_percent),
            Some(42.0)
        );
        assert!(
            mgr.entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "stopped config must not bind an active listener"
        );
    }
}
