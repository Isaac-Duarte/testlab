//! An in-memory [`Provider`] for tests and UI development (`dev_fake_provider = true`).
//! It records every call so tests can assert which methods were (not) used.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    CloneSpec, ConsoleEndpoint, ConsoleProtocol, ConsoleScope, CreateSpec, DiscoveredMachine,
    DomainSample, ExecOutput, LabError, LabResult, MachineState, OsFamily, Ownership, Provider,
    ProviderKind, Resources, Snapshot,
};

#[derive(Debug, Clone)]
pub struct FakeVm {
    pub state: MachineState,
    pub resources: Resources,
    pub os: Option<OsFamily>,
    pub snapshots: Vec<Snapshot>,
    /// Names of the snapshots taken while it ran: going back to one of them leaves it
    /// running (with its memory), to any other leaves it shut off, as with libvirt.
    pub running_snapshots: Vec<String>,
    /// Whose VM it is, mirroring the libvirt provider's classes: `create()` makes `Ours`,
    /// `add_existing` `Unmanaged`, `add_legacy` `Legacy`.
    pub ownership: Ownership,
    /// Another labd instance's VM (see `add_foreign`): never listed, every call refused.
    pub foreign: bool,
    /// What `apply_network` last set; kept across stop/start like libvirt's
    /// definition (shaping only means something while it runs).
    pub net: lab_core::NetworkPlan,
    /// Bumped by every start: the host-side device ("tap") of a new boot is a new one.
    pub boots: u32,
}

pub struct FakeProvider {
    kind: ProviderKind,
    vms: Mutex<HashMap<String, FakeVm>>,
    calls: Mutex<Vec<String>>,
    /// Artificial latency for `create()`, to test progress and cancellation.
    pub create_delay: Mutex<Duration>,
    /// Artificial latency for every other call that changes a VM (start, stop, reboot,
    /// delete, snapshot, revert), so jobs are visibly "running" for a moment (e2e fake mode).
    pub op_delay: Mutex<Duration>,
    /// If set, the next mutating call fails with this backend error.
    pub fail_next: Mutex<Option<String>>,
    /// If set, the next call of this method (e.g. "snapshot") fails with this message.
    pub fail_method: Mutex<Option<(String, String)>>,
    /// If set, the next call of this method fails with the exact [`LabError`].
    pub fail_method_error: Mutex<Option<(String, LabError)>>,
    /// Optional hook invoked on every mutating method call (e.g. to simulate a mid-RPC disconnect).
    pub on_mutate: Mutex<Option<MutateHook>>,
    /// Guests never report a network address (e.g. still installing).
    pub no_ip: std::sync::atomic::AtomicBool,
    /// Guests ignore graceful shutdown: `stop(force = false)` never returns.
    pub ignore_shutdown: std::sync::atomic::AtomicBool,
    /// What `consoles()` returns for every VM (default: one VNC display on 127.0.0.1:5900).
    pub consoles: Mutex<Option<Vec<ConsoleEndpoint>>>,
    /// What `hostname` run through `exec` prints, per VM (default: "fake-guest").
    pub hostnames: Mutex<HashMap<String, String>>,
    /// Every `exec` call: (`backend_ref`, program, args).
    pub execs: Mutex<Vec<(String, String, Vec<String>)>>,
    /// Every `push_file` call: (`backend_ref`, guest path, bytes).
    pub pushes: Mutex<Vec<(String, String, u64)>>,
    /// Answers `exec` calls (program, args) before the defaults; None = use the default.
    pub exec_handler: Mutex<Option<ExecHandler>>,
    /// Like `exec_handler`, but also told which VM (`backend_ref`) runs the program; asked
    /// first. See [`FakeLinuxAgent`].
    pub guest_handler: Mutex<Option<GuestHandler>>,
    /// What `pull_file` writes for a guest path (default: empty).
    pub guest_files: Mutex<HashMap<String, Vec<u8>>>,
    /// Optional custom PNG bytes returned by `screenshot` (default: valid 1x1 RGB PNG).
    pub screenshot_bytes: Mutex<Option<Vec<u8>>>,
    /// Optional per-VM [`DomainSample`] returned by `domain_stats` for running `Ours` VMs
    /// (default: empty so existing tests and E2E fixtures see no stats).
    pub domain_samples: Mutex<HashMap<String, DomainSample>>,
    /// Every `send_key` call: (`backend_ref`, keycodes).
    pub sent_keys: Mutex<Vec<(String, Vec<u32>)>>,
    /// Every `send_mouse` call: (`backend_ref`, pointer event batch).
    pub sent_mouse: Mutex<Vec<(String, Vec<lab_core::MouseInputEvent>)>>,
    /// Queued boolean answers returned by `guest_ping` before falling back to VM running state.
    pub ping_responses: Mutex<VecDeque<bool>>,
}

/// See [`FakeProvider::guest_handler`]: (`backend_ref`, program, args).
pub type GuestHandler =
    std::sync::Arc<dyn Fn(&str, &str, &[String]) -> Option<ExecOutput> + Send + Sync>;

/// See [`FakeProvider::exec_handler`].
pub type ExecHandler = std::sync::Arc<dyn Fn(&str, &[String]) -> Option<ExecOutput> + Send + Sync>;

/// See [`FakeProvider::on_mutate`].
pub type MutateHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// The script of a `powershell.exe ... -EncodedCommand <base64 UTF-16LE>` call.
pub fn decode_powershell(args: &[String]) -> Option<String> {
    use base64::Engine as _;
    let i = args.iter().position(|a| a == "-EncodedCommand")?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(args.get(i + 1)?)
        .ok()?;
    let units: Vec<u16> = raw
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]))
        .collect();
    String::from_utf16(&units).ok()
}

impl Default for FakeProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// What every fake snapshot takes on disk.
pub const FAKE_SNAPSHOT_BYTES: u64 = 512 << 20;

/// Methods that change a backend. The reconciler must never call these.
pub const MUTATING_METHODS: &[&str] = &[
    "create",
    "start",
    "stop",
    "hibernate",
    "discard_saved_state",
    "sync_time",
    "reboot",
    "delete",
    "snapshot",
    "revert",
    "delete_snapshot",
    "exec",
    "push_file",
    "pull_file",
    "send_key",
    "send_mouse",
    "export",
    "remove_exported",
    "import_export",
    "discard_export",
    "flatten_disk",
    "apply_network",
    "resize",
    "clone_machine",
];

/// The error the fake (like the libvirt provider) gives for another instance's VM.
pub const FOREIGN_ERROR: &str = "belongs to another Testlab instance";

impl FakeProvider {
    pub fn new() -> Self {
        Self::with_kind(ProviderKind::Libvirt)
    }

    pub fn with_kind(kind: ProviderKind) -> Self {
        Self {
            kind,
            vms: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
            create_delay: Mutex::new(Duration::ZERO),
            op_delay: Mutex::new(Duration::ZERO),
            fail_next: Mutex::new(None),
            fail_method: Mutex::new(None),
            fail_method_error: Mutex::new(None),
            on_mutate: Mutex::new(None),
            no_ip: std::sync::atomic::AtomicBool::default(),
            ignore_shutdown: std::sync::atomic::AtomicBool::default(),
            consoles: Mutex::new(None),
            hostnames: Mutex::default(),
            execs: Mutex::default(),
            pushes: Mutex::default(),
            exec_handler: Mutex::new(None),
            guest_handler: Mutex::new(None),
            guest_files: Mutex::default(),
            screenshot_bytes: Mutex::new(None),
            domain_samples: Mutex::default(),
            sent_keys: Mutex::default(),
            sent_mouse: Mutex::default(),
            ping_responses: Mutex::default(),
        }
    }

    /// Pretend a VM already exists on the backend (e.g. made by hand with virt-manager).
    pub fn add_existing(&self, backend_ref: &str, state: MachineState, resources: Resources) {
        self.add(backend_ref, state, resources, Ownership::Unmanaged, false);
    }

    /// Pretend this labd made a VM that the database may not know (e.g. after a DB reset).
    pub fn add_ours(&self, backend_ref: &str, state: MachineState, resources: Resources) {
        self.add(backend_ref, state, resources, Ownership::Ours, false);
    }

    /// Pretend a Testlab from before instance ids made a VM (claimable, see `claim`).
    pub fn add_legacy(&self, backend_ref: &str, state: MachineState, resources: Resources) {
        self.add(backend_ref, state, resources, Ownership::Legacy, false);
    }

    /// Pretend another labd instance on the same host made a VM.
    pub fn add_foreign(&self, backend_ref: &str, state: MachineState, resources: Resources) {
        self.add(backend_ref, state, resources, Ownership::Ours, true);
    }

    fn add(
        &self,
        backend_ref: &str,
        state: MachineState,
        resources: Resources,
        ownership: Ownership,
        foreign: bool,
    ) {
        self.vms.lock().unwrap().insert(
            backend_ref.to_owned(),
            FakeVm {
                state,
                resources,
                os: None,
                snapshots: vec![],
                running_snapshots: vec![],
                ownership,
                foreign,
                net: lab_core::NetworkPlan::normal(),
                boots: 0,
            },
        );
    }

    /// Change whose VM it is (e.g. to simulate a VM made before instance ids, or one that
    /// turns out to be another labd's).
    pub fn set_ownership(&self, backend_ref: &str, ownership: Ownership, foreign: bool) {
        if let Some(vm) = self.vms.lock().unwrap().get_mut(backend_ref) {
            vm.ownership = ownership;
            vm.foreign = foreign;
        }
    }

    /// Like the libvirt provider: another instance's VMs are refused for everything,
    /// unclaimed legacy ones for anything but reading.
    fn check_access(&self, backend_ref: &str, mutating: bool) -> LabResult<()> {
        let vms = self.vms.lock().unwrap();
        let Some(vm) = vms.get(backend_ref) else {
            return Ok(());
        };
        if vm.foreign {
            return Err(LabError::invalid(
                format!("'{backend_ref}' {FOREIGN_ERROR}"),
                Some("This is the fake provider."),
            ));
        }
        if mutating && vm.ownership == Ownership::Legacy {
            return Err(LabError::invalid(
                format!("'{backend_ref}' was made by an older Testlab and isn't claimed"),
                Some("This is the fake provider."),
            ));
        }
        Ok(())
    }

    pub fn vm(&self, backend_ref: &str) -> Option<FakeVm> {
        self.vms.lock().unwrap().get(backend_ref).cloned()
    }

    pub fn set_state(&self, backend_ref: &str, state: MachineState) {
        if let Some(vm) = self.vms.lock().unwrap().get_mut(backend_ref) {
            vm.state = state;
        }
    }

    /// Inject a [`DomainSample`] reading returned by `domain_stats` for `backend_ref`.
    pub fn set_domain_sample(&self, backend_ref: &str, sample: DomainSample) {
        self.domain_samples
            .lock()
            .unwrap()
            .insert(backend_ref.to_owned(), sample);
    }

    /// Remove any injected [`DomainSample`] reading for `backend_ref`.
    pub fn clear_domain_sample(&self, backend_ref: &str) {
        self.domain_samples.lock().unwrap().remove(backend_ref);
    }

    /// Every method called so far, as `"name"` or `"name:backend_ref"`.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    fn record(&self, method: &str, backend_ref: &str) {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{method}:{backend_ref}"));
    }

    fn mutate(&self, method: &str, backend_ref: &str) -> LabResult<()> {
        self.record(method, backend_ref);
        let hook = self.on_mutate.lock().unwrap().clone();
        if let Some(cb) = hook {
            cb(method);
        }
        self.check_access(backend_ref, true)?;
        if let Some(msg) = self.fail_next.lock().unwrap().take() {
            return Err(LabError::backend(msg, Some("This is the fake provider.")));
        }
        let mut fm = self.fail_method.lock().unwrap();
        if fm.as_ref().is_some_and(|(m, _)| m == method) {
            let (_, msg) = fm.take().unwrap_or_default();
            return Err(LabError::backend(msg, Some("This is the fake provider.")));
        }
        drop(fm);
        let mut fme = self.fail_method_error.lock().unwrap();
        if fme.as_ref().is_some_and(|(m, _)| m == method)
            && let Some((_, err)) = fme.take()
        {
            return Err(err);
        }
        Ok(())
    }

    /// Sleep for `op_delay` (if any).
    async fn pause(&self) {
        let delay = *self.op_delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    fn with_vm<T>(
        &self,
        backend_ref: &str,
        f: impl FnOnce(&mut FakeVm) -> LabResult<T>,
    ) -> LabResult<T> {
        self.check_access(backend_ref, false)?;
        let mut vms = self.vms.lock().unwrap();
        let vm = vms
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(format!("VM {backend_ref}")))?;
        f(vm)
    }

    /// A tenth of the disk, plus what the snapshots take.
    fn fake_disk_used(vm: &FakeVm) -> u64 {
        vm.resources.disk_gib * (1 << 30) / 10 + vm.snapshots.len() as u64 * FAKE_SNAPSHOT_BYTES
    }

    /// A stable MAC address per VM.
    pub fn fake_mac(backend_ref: &str) -> String {
        let n = backend_ref
            .bytes()
            .fold(11u32, |a, b| a.wrapping_mul(131).wrapping_add(u32::from(b)));
        let b = n.to_be_bytes();
        format!("52:54:00:{:02x}:{:02x}:{:02x}", b[1], b[2], b[3])
    }

    fn fake_ip(backend_ref: &str) -> String {
        let n = backend_ref
            .bytes()
            .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b)));
        format!("192.168.122.{}", 10 + n % 200)
    }
}

#[async_trait]
impl Provider for FakeProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
        self.record("list", "");
        let vms = self.vms.lock().unwrap();
        let mut out: Vec<_> = vms
            .iter()
            .filter(|(_, vm)| !vm.foreign)
            .map(|(r, vm)| DiscoveredMachine {
                backend_ref: r.clone(),
                state: vm.state,
                resources: vm.resources.clone(),
                os_hint: vm.os,
                managed: vm.ownership != Ownership::Unmanaged,
                ownership: vm.ownership,
                disk_used_bytes: Some(Self::fake_disk_used(vm)),
            })
            .collect();
        out.sort_by(|a, b| a.backend_ref.cmp(&b.backend_ref));
        Ok(out)
    }

    async fn state(&self, backend_ref: &str) -> LabResult<MachineState> {
        self.record("state", backend_ref);
        self.with_vm(backend_ref, |vm| Ok(vm.state))
    }

    async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
        self.mutate("create", &spec.backend_name)?;
        let delay = *self.create_delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let mut vms = self.vms.lock().unwrap();
        if vms.contains_key(&spec.backend_name) {
            return Err(LabError::backend(
                format!("{} already exists", spec.backend_name),
                None,
            ));
        }
        vms.insert(
            spec.backend_name.clone(),
            FakeVm {
                state: MachineState::Stopped,
                resources: spec.resources.clone(),
                os: Some(spec.os),
                snapshots: vec![],
                running_snapshots: vec![],
                ownership: Ownership::Ours,
                foreign: false,
                net: lab_core::NetworkPlan::normal(),
                boots: 0,
            },
        );
        Ok(spec.backend_name.clone())
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        self.mutate("start", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            if vm.state != MachineState::Running {
                vm.boots += 1;
            }
            vm.state = MachineState::Running;
            Ok(())
        })
    }

    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()> {
        self.mutate("stop", backend_ref)?;
        self.pause().await;
        if !force
            && self
                .ignore_shutdown
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            std::future::pending::<()>().await;
        }
        self.with_vm(backend_ref, |vm| {
            if vm.state == MachineState::Hibernated && !force {
                return Err(LabError::conflict(
                    format!("'{backend_ref}' is hibernated"),
                    Some("Start it to resume, or use Force stop to discard its saved state."),
                ));
            }
            vm.state = MachineState::Stopped;
            Ok(())
        })
    }

    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        self.mutate("hibernate", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            if vm.state == MachineState::Hibernated {
                return Ok(());
            }
            if vm.state != MachineState::Running {
                return Err(LabError::invalid(
                    format!("'{backend_ref}' is not running"),
                    Some("Start the machine first."),
                ));
            }
            vm.state = MachineState::Hibernated;
            Ok(())
        })
    }

    async fn discard_saved_state(&self, backend_ref: &str) -> LabResult<()> {
        self.mutate("discard_saved_state", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            if vm.state == MachineState::Hibernated {
                vm.state = MachineState::Stopped;
            }
            Ok(())
        })
    }

    async fn reboot(&self, backend_ref: &str) -> LabResult<()> {
        self.mutate("reboot", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            if vm.state != MachineState::Running {
                return Err(LabError::invalid("The machine isn't running", None));
            }
            Ok(())
        })
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        self.mutate("delete", backend_ref)?;
        self.pause().await;
        self.vms
            .lock()
            .unwrap()
            .remove(backend_ref)
            .map(|_| ())
            .ok_or_else(|| LabError::not_found(format!("VM {backend_ref}")))
    }

    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        self.record("snapshots", backend_ref);
        self.with_vm(backend_ref, |vm| Ok(vm.snapshots.clone()))
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        self.mutate("snapshot", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            if vm.state == MachineState::Hibernated {
                return Err(LabError::conflict(
                    format!("'{backend_ref}' is hibernated"),
                    Some("Resume it or use Force stop to discard its saved state before taking a snapshot."),
                ));
            }
            if vm.snapshots.iter().any(|s| s.name == name) {
                return Err(LabError::invalid(
                    format!("A snapshot called \"{name}\" already exists"),
                    Some("Pick a different name."),
                ));
            }
            for s in &mut vm.snapshots {
                s.is_current = false;
            }
            if vm.state == MachineState::Running {
                vm.running_snapshots.push(name.to_owned());
            }
            vm.snapshots.push(Snapshot {
                name: name.to_owned(),
                description: description.to_owned(),
                created_at: time::OffsetDateTime::now_utc(),
                is_current: true,
                created_by: None,
                size_bytes: Some(FAKE_SNAPSHOT_BYTES),
            });
            Ok(())
        })
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        self.mutate("revert", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            if !vm.snapshots.iter().any(|s| s.name == name) {
                return Err(LabError::not_found(format!("Snapshot \"{name}\"")));
            }
            for s in &mut vm.snapshots {
                s.is_current = s.name == name;
            }
            vm.state = if vm.running_snapshots.iter().any(|s| s == name) {
                MachineState::Running
            } else {
                MachineState::Stopped
            };
            Ok(())
        })
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        self.mutate("delete_snapshot", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            let before = vm.snapshots.len();
            vm.snapshots.retain(|s| s.name != name);
            vm.running_snapshots.retain(|s| s != name);
            if vm.snapshots.len() == before {
                return Err(LabError::not_found(format!("Snapshot \"{name}\"")));
            }
            Ok(())
        })
    }

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        self.record("consoles", backend_ref);
        let set = self.consoles.lock().unwrap().clone();
        self.with_vm(backend_ref, |_| {
            if let Some(list) = set {
                return Ok(list);
            }
            Ok(vec![ConsoleEndpoint {
                protocol: ConsoleProtocol::Vnc,
                scope: ConsoleScope::HostLoopback,
                host: "127.0.0.1".into(),
                port: 5900,
                password: None,
                username: None,
            }])
        })
    }

    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>> {
        self.record("ip_address", backend_ref);
        self.with_vm(backend_ref, |vm| {
            let no_ip = self.no_ip.load(std::sync::atomic::Ordering::SeqCst);
            Ok((vm.state == MachineState::Running && !no_ip).then(|| Self::fake_ip(backend_ref)))
        })
    }

    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        self.record("guest_ping", backend_ref);
        self.check_access(backend_ref, false)?;
        if let Some(next) = self.ping_responses.lock().unwrap().pop_front() {
            return Ok(next);
        }
        self.with_vm(backend_ref, |vm| Ok(vm.state == MachineState::Running))
    }

    async fn sync_time(&self, backend_ref: &str) -> LabResult<()> {
        self.mutate("sync_time", backend_ref)?;
        self.with_vm(backend_ref, |vm| {
            if vm.state != MachineState::Running {
                return Err(LabError::invalid(
                    format!("'{backend_ref}' is not running"),
                    Some("Start the machine first."),
                ));
            }
            Ok(())
        })
    }

    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        _timeout: Option<Duration>,
    ) -> LabResult<ExecOutput> {
        self.mutate("exec", backend_ref)?;
        // A program started from PowerShell with a raw command line (the agent's msiexec):
        // record and handle it as the program itself, with the line split back into words.
        let unwrapped = decode_powershell(args).and_then(|script| {
            if !script.contains(crate::agent::windows::RUN_MARKER) {
                return None;
            }
            let start = script.find("$psi.FileName = '")? + "$psi.FileName = '".len();
            let file = script[start..].split('\'').next()?.to_owned();
            let line = crate::agent::windows::run_script_command_line(&script)?;
            Some((file, crate::agent::tokenize(&line).ok()?))
        });
        let (program, args): (&str, &[String]) = match &unwrapped {
            Some((p, a)) => (p.as_str(), a.as_slice()),
            None => (program, args),
        };
        self.execs.lock().unwrap().push((
            backend_ref.to_owned(),
            program.to_owned(),
            args.to_vec(),
        ));
        let guest = self.guest_handler.lock().unwrap().clone();
        if let Some(h) = guest
            && let Some(out) = h(backend_ref, program, args)
        {
            return Ok(out);
        }
        let handler = self.exec_handler.lock().unwrap().clone();
        if let Some(h) = handler
            && let Some(out) = h(program, args)
        {
            return Ok(out);
        }
        // sysprep for a base image: Windows shuts itself down.
        if decode_powershell(args)
            .is_some_and(|s| s.starts_with(crate::images::custom::SYSPREP_MARKER))
        {
            self.set_state(backend_ref, MachineState::Stopped);
            return Ok(ExecOutput {
                exit_code: 0,
                stdout: "sysprep started".into(),
                stderr: String::new(),
            });
        }
        // Linux generalization for a base image: the guest powers itself off.
        if program == "/bin/sh"
            && args
                .get(1)
                .is_some_and(|s| s.starts_with(crate::images::custom::LINUX_GENERALIZE_MARKER))
        {
            self.set_state(backend_ref, MachineState::Stopped);
            return Ok(ExecOutput {
                exit_code: 0,
                stdout: "generalized\n".into(),
                stderr: String::new(),
            });
        }
        // Linux desktop graphical session readiness probe: ready by default so tests stay fast.
        if program == "/bin/sh"
            && args.first().map(String::as_str) == Some("-c")
            && args.get(1).map(String::as_str) == Some(crate::guest::DESKTOP_READY_CMD)
        {
            return Ok(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        // Seconds since boot (Start and Restart wait for the guest agent): a guest
        // that booted moments ago.
        if (program == "/bin/cat" && args.first().map(String::as_str) == Some("/proc/uptime"))
            || args.iter().any(|a| a.contains("LastBootUpTime"))
        {
            return Ok(ExecOutput {
                exit_code: 0,
                stdout: "5.00 4.00\n".into(),
                stderr: String::new(),
            });
        }
        if program.ends_with("hostname") || program.ends_with("hostname.exe") {
            let name = self.hostnames.lock().unwrap().get(backend_ref).cloned();
            return Ok(ExecOutput {
                exit_code: 0,
                stdout: format!("{}\r\n", name.as_deref().unwrap_or("fake-guest")),
                stderr: String::new(),
            });
        }
        Ok(ExecOutput {
            exit_code: 0,
            stdout: format!("{program} {}", args.join(" ")),
            stderr: String::new(),
        })
    }

    async fn push_file(
        &self,
        backend_ref: &str,
        local: &std::path::Path,
        guest_path: &str,
    ) -> LabResult<u64> {
        self.mutate("push_file", backend_ref)?;
        let data = std::fs::read(local).unwrap_or_default();
        let n = data.len() as u64;
        self.guest_files
            .lock()
            .unwrap()
            .insert(guest_path.to_owned(), data);
        self.pushes
            .lock()
            .unwrap()
            .push((backend_ref.to_owned(), guest_path.to_owned(), n));
        Ok(n)
    }

    async fn pull_file(
        &self,
        backend_ref: &str,
        guest_path: &str,
        local: &std::path::Path,
    ) -> LabResult<u64> {
        self.mutate("pull_file", backend_ref)?;
        let data = self
            .guest_files
            .lock()
            .unwrap()
            .get(guest_path)
            .cloned()
            .unwrap_or_default();
        std::fs::write(local, &data).map_err(crate::error::internal)?;
        Ok(data.len() as u64)
    }

    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        self.record("screenshot", backend_ref);
        let ours_and_running = self.with_vm(backend_ref, |vm| {
            if vm.ownership != Ownership::Ours {
                return Err(LabError::forbidden(
                    format!(
                        "'{backend_ref}' wasn't created by this Testlab, so its screen can't be captured"
                    ),
                    None,
                ));
            }
            if vm.state != MachineState::Running {
                return Err(LabError::invalid(
                    format!("'{backend_ref}' is not running"),
                    Some("Start the machine first."),
                ));
            }
            Ok(())
        });
        ours_and_running?;
        let mut fm = self.fail_method.lock().unwrap();
        if fm.as_ref().is_some_and(|(m, _)| m == "screenshot") {
            let (_, msg) = fm.take().unwrap_or_default();
            return Err(LabError::backend(msg, Some("This is the fake provider.")));
        }
        drop(fm);
        if let Some(custom) = self.screenshot_bytes.lock().unwrap().clone() {
            return Ok(custom);
        }
        // Valid 1x1 RGB PNG generated by lab_core::png::encode_rgb8_png.
        lab_core::png::encode_rgb8_png(1, 1, &[0x22, 0x44, 0x66])
    }

    async fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        self.mutate("send_key", backend_ref)?;
        self.with_vm(backend_ref, |vm| {
            if vm.ownership != Ownership::Ours {
                return Err(LabError::forbidden(
                    format!(
                        "'{backend_ref}' wasn't created by this Testlab, so keys can't be sent to it"
                    ),
                    None,
                ));
            }
            if vm.state != MachineState::Running {
                return Err(LabError::invalid(
                    format!("'{backend_ref}' is not running"),
                    Some("Start the machine first."),
                ));
            }
            Ok(())
        })?;
        self.sent_keys
            .lock()
            .unwrap()
            .push((backend_ref.to_owned(), keycodes.to_vec()));
        Ok(())
    }

    async fn send_mouse(
        &self,
        backend_ref: &str,
        events: &[lab_core::MouseInputEvent],
    ) -> LabResult<()> {
        self.mutate("send_mouse", backend_ref)?;
        self.with_vm(backend_ref, |vm| {
            if vm.ownership != Ownership::Ours {
                return Err(LabError::forbidden(
                    format!(
                        "'{backend_ref}' wasn't created by this Testlab, so mouse input can't be sent to it"
                    ),
                    None,
                ));
            }
            if vm.state != MachineState::Running {
                return Err(LabError::invalid(
                    format!("'{backend_ref}' is not running"),
                    Some("Start the machine first."),
                ));
            }
            Ok(())
        })?;
        self.sent_mouse
            .lock()
            .unwrap()
            .push((backend_ref.to_owned(), events.to_vec()));
        Ok(())
    }

    async fn nic(&self, backend_ref: &str) -> LabResult<lab_core::NicInfo> {
        self.record("nic", backend_ref);
        self.with_vm(backend_ref, |vm| {
            Ok(lab_core::NicInfo {
                mac: Some(Self::fake_mac(backend_ref)),
                tap: (vm.state == MachineState::Running).then(|| format!("vnet{}", vm.boots)),
            })
        })
    }

    async fn apply_network(
        &self,
        backend_ref: &str,
        plan: &lab_core::NetworkPlan,
    ) -> LabResult<lab_core::NicInfo> {
        self.mutate("apply_network", backend_ref)?;
        let ours = self.with_vm(backend_ref, |vm| Ok(vm.ownership == Ownership::Ours))?;
        if !ours {
            return Err(LabError::forbidden(
                format!(
                    "'{backend_ref}' wasn't created by this Testlab, so its network is left alone"
                ),
                None,
            ));
        }
        self.with_vm(backend_ref, |vm| {
            vm.net = plan.clone();
            Ok(())
        })?;
        self.nic(backend_ref).await
    }

    async fn claim(&self, backend_ref: &str) -> LabResult<()> {
        self.record("claim", backend_ref);
        self.check_access(backend_ref, false)?;
        self.with_vm(backend_ref, |vm| match vm.ownership {
            Ownership::Ours => Ok(()),
            Ownership::Legacy => {
                vm.ownership = Ownership::Ours;
                Ok(())
            }
            Ownership::Unmanaged => Err(LabError::invalid(
                format!("'{backend_ref}' was not created by Testlab, so it can't be claimed"),
                None,
            )),
        })
    }

    async fn export_size(&self, backend_ref: &str) -> LabResult<u64> {
        self.record("export_size", backend_ref);
        self.with_vm(backend_ref, |vm| Ok(vm.resources.disk_gib * (1 << 30) / 5))
    }

    /// Writes a small `disk0.qcow2` (fake content) and remembers the VM in the definition.
    async fn export(
        &self,
        backend_ref: &str,
        dest: &std::path::Path,
        progress: lab_core::ProgressFn<'_>,
    ) -> LabResult<lab_core::MachineExport> {
        self.mutate("export", backend_ref)?;
        let vm = self.with_vm(backend_ref, |vm| {
            if vm.state == MachineState::Hibernated {
                return Err(LabError::conflict(
                    format!("'{backend_ref}' is hibernated"),
                    Some("Resume and stop it, or use Force stop to discard its saved state before archiving."),
                ));
            }
            if vm.state != MachineState::Stopped {
                return Err(LabError::conflict(
                    format!("'{backend_ref}' is running"),
                    Some("Stop it first."),
                ));
            }
            Ok(vm.clone())
        })?;
        std::fs::create_dir_all(dest).map_err(crate::error::internal)?;
        let data = format!("fake disk of {backend_ref}");
        std::fs::write(dest.join("disk0.qcow2"), &data).map_err(crate::error::internal)?;
        progress(0.5);
        progress(1.0);
        Ok(lab_core::MachineExport {
            backend_ref: backend_ref.to_owned(),
            definition: serde_json::json!({
                "resources": vm.resources,
                "os": vm.os,
            })
            .to_string(),
            files: vec!["disk0.qcow2".into()],
            size_bytes: data.len() as u64,
            base_image: None,
        })
    }

    /// Writes a small fake qcow2 (refused while the VM runs, like libvirt).
    async fn flatten_disk(
        &self,
        backend_ref: &str,
        dest: &std::path::Path,
        progress: lab_core::ProgressFn<'_>,
    ) -> LabResult<u64> {
        self.mutate("flatten_disk", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            if vm.state == MachineState::Hibernated {
                return Err(LabError::conflict(
                    format!("'{backend_ref}' is hibernated"),
                    Some("Resume and stop it, or use Force stop to discard its saved state before making a base image."),
                ));
            }
            if vm.state != MachineState::Stopped {
                return Err(LabError::conflict(
                    format!("'{backend_ref}' is running"),
                    Some("Stop it first."),
                ));
            }
            Ok(())
        })?;
        if dest.exists() {
            return Err(LabError::backend(
                format!("{} already exists", dest.display()),
                None,
            ));
        }
        if let Some(d) = dest.parent() {
            std::fs::create_dir_all(d).map_err(crate::error::internal)?;
        }
        let data = format!("fake flattened disk of {backend_ref}");
        std::fs::write(dest, &data).map_err(crate::error::internal)?;
        progress(0.5);
        progress(1.0);
        Ok(data.len() as u64)
    }

    async fn remove_exported(&self, backend_ref: &str) -> LabResult<()> {
        self.mutate("remove_exported", backend_ref)?;
        self.vms
            .lock()
            .unwrap()
            .remove(backend_ref)
            .map(|_| ())
            .ok_or_else(|| LabError::not_found(format!("VM {backend_ref}")))
    }

    async fn import_export(
        &self,
        src: &std::path::Path,
        export: &lab_core::MachineExport,
        _base_image: Option<&str>,
        progress: lab_core::ProgressFn<'_>,
    ) -> LabResult<String> {
        let name = &export.backend_ref;
        self.mutate("import_export", name)?;
        for f in &export.files {
            if !src.join(f).is_file() {
                return Err(LabError::backend(
                    format!("the archive is missing {f}"),
                    None,
                ));
            }
        }
        let def: serde_json::Value =
            serde_json::from_str(&export.definition).map_err(crate::error::internal)?;
        let resources: Resources =
            serde_json::from_value(def["resources"].clone()).map_err(crate::error::internal)?;
        let mut vms = self.vms.lock().unwrap();
        if vms.contains_key(name) {
            return Err(LabError::conflict(
                format!("a machine called '{name}' already exists on the host"),
                None,
            ));
        }
        vms.insert(
            name.clone(),
            FakeVm {
                state: MachineState::Stopped,
                resources,
                os: serde_json::from_value(def["os"].clone()).unwrap_or(None),
                snapshots: vec![],
                running_snapshots: vec![],
                ownership: Ownership::Ours,
                foreign: false,
                net: lab_core::NetworkPlan::normal(),
                boots: 0,
            },
        );
        progress(1.0);
        Ok(name.clone())
    }

    async fn discard_export(&self, export: &lab_core::MachineExport) -> LabResult<()> {
        self.record("discard_export", &export.backend_ref);
        Ok(())
    }

    async fn domain_stats(&self) -> LabResult<HashMap<String, DomainSample>> {
        self.record("domain_stats", "");
        let vms = self.vms.lock().unwrap();
        let samples = self.domain_samples.lock().unwrap();
        let mut out = HashMap::new();
        for (backend_ref, sample) in samples.iter() {
            if vms.get(backend_ref).is_some_and(|vm| {
                !vm.foreign && vm.ownership == Ownership::Ours && vm.state == MachineState::Running
            }) {
                out.insert(backend_ref.clone(), *sample);
            }
        }
        Ok(out)
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        self.mutate("resize", backend_ref)?;
        self.pause().await;
        self.with_vm(backend_ref, |vm| {
            if vm.ownership != Ownership::Ours {
                return Err(LabError::forbidden(
                    format!(
                        "'{backend_ref}' wasn't created by this Testlab, so it can't be resized"
                    ),
                    None,
                ));
            }
            if vm.state == MachineState::Hibernated {
                return Err(LabError::conflict(
                    format!("'{backend_ref}' is hibernated"),
                    Some("Resume and stop it, or use Force stop to discard its saved state before resizing."),
                ));
            }
            if vm.state != MachineState::Stopped {
                return Err(LabError::conflict(
                    format!("'{backend_ref}' is running"),
                    Some("Stop the machine before resizing it, or choose Stop, resize & start."),
                ));
            }
            if resources.disk_gib < vm.resources.disk_gib {
                return Err(LabError::invalid(
                    format!(
                        "Disk size can only grow (currently {} GiB, asked for {} GiB)",
                        vm.resources.disk_gib, resources.disk_gib
                    ),
                    Some("Keep the disk at its current size or make it larger."),
                )
                .on_field("disk_gib"));
            }
            vm.resources = resources.clone();
            Ok(())
        })
    }

    async fn clone_machine(
        &self,
        spec: &CloneSpec,
        progress: lab_core::ProgressFn<'_>,
    ) -> LabResult<String> {
        self.mutate("clone_machine", &spec.target_backend_name)?;
        self.check_access(&spec.source_backend_ref, false)?;
        self.pause().await;
        let (src_resources, src_os) = {
            let vms = self.vms.lock().unwrap();
            if vms.contains_key(&spec.target_backend_name) {
                return Err(LabError::conflict(
                    format!(
                        "a machine called '{}' already exists",
                        spec.target_backend_name
                    ),
                    Some("Pick another name."),
                ));
            }
            let src = vms
                .get(&spec.source_backend_ref)
                .ok_or_else(|| LabError::not_found(format!("VM {}", spec.source_backend_ref)))?;
            if src.state == MachineState::Hibernated {
                return Err(LabError::conflict(
                    format!("'{}' is hibernated", spec.source_backend_ref),
                    Some("Resume it or use Force stop to discard its saved state before cloning."),
                ));
            }
            if let Some(ref snap) = spec.snapshot
                && !src.snapshots.iter().any(|s| s.name == *snap)
            {
                return Err(LabError::not_found(format!(
                    "snapshot '{snap}' of '{}'",
                    spec.source_backend_ref
                )));
            }
            (src.resources.clone(), src.os)
        };
        progress(0.5);
        let resources = spec.resources.clone().unwrap_or(src_resources);
        self.vms.lock().unwrap().insert(
            spec.target_backend_name.clone(),
            FakeVm {
                state: MachineState::Stopped,
                resources,
                os: src_os,
                snapshots: vec![],
                running_snapshots: vec![],
                ownership: Ownership::Ours,
                foreign: false,
                net: lab_core::NetworkPlan::normal(),
                boots: 0,
            },
        );
        progress(1.0);
        Ok(spec.target_backend_name.clone())
    }
}

/// A scripted ControlUp agent in fake Linux guests, per VM: answers the Linux agent
/// scripts (`crate::agent::linux`) the way a real Ubuntu guest with ControlUp's install
/// script would. Tests flip its switches; e2e fake mode attaches one to every provider.
#[derive(Debug)]
pub struct FakeLinuxAgent {
    /// VMs (`backend_ref`) that have the agent.
    pub installed: Mutex<std::collections::HashSet<String>>,
    /// The agent's service runs (else it's "failed").
    pub running: std::sync::atomic::AtomicBool,
    /// Exit code of the next install commands.
    pub install_exit: std::sync::atomic::AtomicI32,
    /// Install as a package (`controlup-agent`, a .deb) instead of the install script's files.
    pub as_package: std::sync::atomic::AtomicBool,
    /// Every install command run: (`backend_ref`, program, args).
    pub runs: Mutex<Vec<(String, String, Vec<String>)>>,
    /// Packages the uninstall script was asked to remove.
    pub removed: Mutex<Vec<String>>,
}

/// What a fake Linux guest's log files say once the agent is installed (the e2e logs zip).
pub const FAKE_LINUX_LOG: &str = "2026-12-08T10:00:00 sipagent: started\n";

impl FakeLinuxAgent {
    pub fn attach(provider: &FakeProvider) -> std::sync::Arc<Self> {
        let g = std::sync::Arc::new(Self {
            installed: Mutex::default(),
            running: std::sync::atomic::AtomicBool::new(true),
            install_exit: std::sync::atomic::AtomicI32::new(0),
            as_package: std::sync::atomic::AtomicBool::new(false),
            runs: Mutex::default(),
            removed: Mutex::default(),
        });
        let g2 = g.clone();
        *provider.guest_handler.lock().unwrap() =
            Some(std::sync::Arc::new(move |vm, program, args| {
                g2.answer(vm, program, args)
            }));
        let mut files = provider.guest_files.lock().unwrap();
        for i in 1..=3 {
            files
                .entry(format!("{}/{i:04}.bin", crate::agent::linux::STAGE_DIR))
                .or_insert_with(|| FAKE_LINUX_LOG.as_bytes().to_vec());
        }
        g
    }

    pub fn has(&self, vm: &str) -> bool {
        self.installed.lock().unwrap().contains(vm)
    }

    fn answer(&self, vm: &str, program: &str, args: &[String]) -> Option<ExecOutput> {
        use crate::agent::linux;
        use std::sync::atomic::Ordering;
        let (script, pos) = linux::script_of(program, args)?;
        let out = |code: i32, stdout: String| {
            Some(ExecOutput {
                exit_code: code,
                stdout,
                stderr: String::new(),
            })
        };
        let first = script.lines().next().unwrap_or_default();
        match first {
            linux::PREPARE_MARKER | linux::CLEANUP_MARKER => out(0, "ok\n".into()),
            linux::RUN_MARKER => {
                let (_, prog, rest) = linux::run_script_command(pos)?;
                self.runs
                    .lock()
                    .unwrap()
                    .push((vm.to_owned(), prog.to_owned(), rest.to_vec()));
                let code = self.install_exit.load(Ordering::SeqCst);
                if code == 0 {
                    self.installed.lock().unwrap().insert(vm.to_owned());
                }
                // Like the real script: colour codes, and (here) the arguments echoed back,
                // which must be scrubbed before they're logged.
                out(
                    code,
                    format!(
                        "\u{1b}[1;33mControlUp Edge DX Agent Install Script\u{1b}[0m\n+ Registering agent settings: {}\n{}",
                        rest.join(" "),
                        if code == 0 {
                            "+ Script installation complete\n"
                        } else {
                            "- Error: Sipagent process is not running\n"
                        }
                    ),
                )
            }
            linux::STATUS_MARKER => {
                let mut s = String::from("os\tUbuntu 24.04.3 LTS\n");
                if self.has(vm) {
                    let active = if self.running.load(Ordering::SeqCst) {
                        "ActiveState=active\tSubState=running"
                    } else {
                        "ActiveState=failed\tSubState=failed"
                    };
                    if self.as_package.load(Ordering::SeqCst) {
                        s.push_str(
                            "pkg\tdeb\tcontrolup-agent\t1.2.3-1\tControlUp agent (test package)\n",
                        );
                        let _ = std::fmt::Write::write_fmt(
                            &mut s,
                            format_args!(
                                "unit\tId=controlup-agent.service\tDescription=ControlUp Agent\tLoadState=loaded\t{active}\tUnitFileState=enabled\n"
                            ),
                        );
                    } else {
                        let _ = std::fmt::Write::write_fmt(
                            &mut s,
                            format_args!(
                                "unit\tId={}\tDescription=ControlUp Edge DX Service\tLoadState=loaded\t{active}\tUnitFileState=enabled\n",
                                linux::SCRIPT_UNIT
                            ),
                        );
                        let _ = std::fmt::Write::write_fmt(
                            &mut s,
                            format_args!("file\t{}\n", linux::SCRIPT_AGENT),
                        );
                    }
                }
                s.push_str("end\n");
                out(0, s)
            }
            linux::UNINSTALL_MARKER => {
                self.removed.lock().unwrap().extend(pos.iter().cloned());
                self.installed.lock().unwrap().remove(vm);
                out(0, "Removing the agent\nFinished with exit code 0\n".into())
            }
            linux::STAGE_MARKER => {
                let d = linux::STAGE_DIR;
                let mut s = format!(
                    "staged\t{}\t{d}/0001.bin\t120\t120\t0\t\n",
                    linux::INSTALL_OUTPUT
                );
                if self.has(vm) {
                    let _ = std::fmt::Write::write_fmt(
                        &mut s,
                        format_args!(
                            "staged\t/var/log/avacee/sipagent.log\t{d}/0002.bin\t99999999\t40\t1\t\n"
                        ),
                    );
                    let _ = std::fmt::Write::write_fmt(
                        &mut s,
                        format_args!(
                            "staged\t{}/{}.txt\t{d}/0003.bin\t80\t80\t0\t\n",
                            linux::JOURNAL_DIR,
                            linux::SCRIPT_UNIT
                        ),
                    );
                }
                s.push_str("end\n");
                out(0, s)
            }
            _ => None,
        }
    }
}
