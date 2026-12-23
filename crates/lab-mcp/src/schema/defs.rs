//! Compact declarative definitions for all 73 MCP tools.

use serde_json::{Map, Value, json};

use super::{
    bool_def, bool_p, empty_object, enum_def, enum_p, int_def, int_p, intent_prop, machine_job,
    machine_only, machine_prop, num_p, obj, obj_p, pack_prop, settle_options_schema, str_arr,
    str_arr_def, str_def, str_len, str_p, timeout_prop, tool, wait_prop,
};
use crate::protocol::{ToolAnnotations, ToolDefinition};

fn packs_prop() -> Value {
    json!({
        "type": "array",
        "description": "Optional ordered list of software packs to install automatically after initial setup.",
        "items": obj(&["pack"], &[
            ("pack", pack_prop()),
            ("profile", str_p("Optional pack profile name, UUID, or prefix.")),
            ("options", obj_p("Optional install-time option overrides.")),
        ])
    })
}

fn network_condition_prop(desc: &str) -> Value {
    json!({
        "description": desc,
        "oneOf": [
            { "type": "string" },
            obj(&["mode"], &[
                ("mode", json!({ "type": "string", "enum": ["normal", "offline", "isolated", "slow"] })),
                ("group", json!({ "type": "string" })),
                ("preset", json!({ "type": "string" })),
                ("shaping", obj(&["delay_ms"], &[
                    ("delay_ms", json!({ "type": "integer", "minimum": 0 })),
                    ("jitter_ms", json!({ "type": "integer", "minimum": 0 })),
                    ("loss_pct", json!({ "type": "number", "minimum": 0 })),
                    ("rate_kbit", json!({ "type": "integer", "minimum": 1 })),
                ])),
            ])
        ]
    })
}

fn thermal_sensor_schema() -> Value {
    obj(
        &["id", "name", "temperature_c"],
        &[
            (
                "id",
                str_len(
                    Some(1),
                    Some(32),
                    "Unique lowercase slug id (e.g. 'cpu', 'ambient', 'exhaust').",
                ),
            ),
            (
                "name",
                str_len(
                    Some(1),
                    Some(16),
                    "ASCII display name exported in the IPMI SDR (1-16 chars, e.g. 'CPU Temp').",
                ),
            ),
            (
                "temperature_c",
                num_p(
                    Some(-128.0),
                    Some(127.0),
                    "Reading in degrees Celsius (-128 to 127).",
                ),
            ),
            (
                "warning_c",
                num_p(
                    Some(-128.0),
                    Some(127.0),
                    "Optional Upper Non-Critical warning threshold (°C).",
                ),
            ),
            (
                "critical_c",
                num_p(
                    Some(-128.0),
                    Some(127.0),
                    "Optional Upper Critical threshold (°C; must exceed warning_c).",
                ),
            ),
            (
                "fault",
                bool_def(
                    false,
                    "When true, report the sensor as unavailable/faulted to the guest OS.",
                ),
            ),
        ],
    )
}

fn thermal_create_prop() -> Value {
    json!({
        "description": "Optional initial virtual IPMI thermal sensors (KVM Linux/Windows): pass true for defaults, a preset string ('normal', 'warm', 'throttling', 'overheat', 'cold'), or a { enabled, preset, sensors } object.",
        "oneOf": [
            { "type": "boolean" },
            { "type": "string" },
            obj(&[], &[
                ("enabled", bool_p("Enable virtual IPMI thermal hardware.")),
                ("preset", str_p("Built-in thermal preset id ('normal', 'warm', 'throttling', 'overheat', 'cold').")),
                ("sensors", json!({ "type": "array", "items": thermal_sensor_schema() })),
            ])
        ]
    })
}

const BATTERY_PRESETS: &[&str] = &[
    "healthy_ac",
    "discharging",
    "charging",
    "low",
    "critical",
    "degraded",
    "worn_out",
    "missing",
];

const BATTERY_STATES: &[&str] = &[
    "full",
    "charging",
    "discharging",
    "not_charging",
    "critical",
];

fn battery_override_props(preset_desc: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("preset", enum_p(BATTERY_PRESETS, preset_desc)),
        (
            "ac_online",
            bool_p("Whether the virtual AC adapter (ACPI0003) is plugged in."),
        ),
        (
            "present",
            bool_p("Whether a battery pack is physically inserted (PNP0C0A _STA present bit)."),
        ),
        (
            "charge_percent",
            num_p(
                Some(0.0),
                Some(100.0),
                "State of charge percentage (0-100).",
            ),
        ),
        (
            "state",
            enum_p(
                BATTERY_STATES,
                "Operational battery state reported via ACPI _BST.",
            ),
        ),
        (
            "rate_mw",
            int_p(
                Some(0),
                Some(500_000),
                "Instantaneous charge or discharge power rate in milliwatts (0-500000).",
            ),
        ),
        (
            "design_capacity_mwh",
            int_p(
                Some(100),
                Some(1_000_000),
                "Original factory design capacity in milliwatt-hours (100-1000000).",
            ),
        ),
        (
            "full_charge_capacity_mwh",
            int_p(
                Some(100),
                Some(1_000_000),
                "Current full-charge capacity in milliwatt-hours (100-1000000; mutually exclusive with health_percent).",
            ),
        ),
        (
            "health_percent",
            num_p(
                Some(1.0),
                Some(150.0),
                "Convenience battery health percentage (1-150) computing full_charge_capacity_mwh from design_capacity_mwh (mutually exclusive with full_charge_capacity_mwh).",
            ),
        ),
        (
            "cycle_count",
            int_p(
                Some(0),
                Some(100_000),
                "Cumulative charge/discharge cycle count reported in ACPI _BIX (0-100000).",
            ),
        ),
        (
            "design_voltage_mv",
            int_p(
                Some(1_000),
                Some(60_000),
                "Nominal design voltage in millivolts (1000-60000).",
            ),
        ),
        (
            "voltage_mv",
            int_p(
                Some(0),
                Some(60_000),
                "Current terminal voltage in millivolts (1000-60000 when present, or 0 when absent).",
            ),
        ),
        (
            "warning_percent",
            int_p(
                Some(0),
                Some(100),
                "Low-battery warning threshold percentage (0-100, >= low_percent).",
            ),
        ),
        (
            "low_percent",
            int_p(
                Some(0),
                Some(100),
                "Critical low-battery threshold percentage (0-100, <= warning_percent).",
            ),
        ),
        (
            "model",
            str_len(
                Some(1),
                Some(32),
                "Battery model identifier exported in ACPI _BIX (1-32 printable ASCII chars).",
            ),
        ),
        (
            "serial",
            str_len(
                Some(1),
                Some(32),
                "Battery serial number exported in ACPI _BIX (1-32 printable ASCII chars).",
            ),
        ),
        (
            "chemistry",
            str_len(
                Some(1),
                Some(32),
                "Battery chemistry string exported in ACPI _BIX (e.g. 'LION', 1-32 printable ASCII chars).",
            ),
        ),
        (
            "oem",
            str_len(
                Some(1),
                Some(32),
                "Battery OEM / manufacturer name exported in ACPI _BIX (1-32 printable ASCII chars).",
            ),
        ),
    ]
}

fn battery_create_prop() -> Value {
    let mut obj_props = vec![(
        "enabled",
        bool_p("Enable virtual ACPI battery and AC adapter hardware."),
    )];
    obj_props.extend(battery_override_props(
        "Built-in battery preset id applied as the starting state before any explicit field overrides.",
    ));
    json!({
        "description": "Optional initial virtual ACPI battery & AC adapter (KVM Linux/Windows): pass true for defaults, a preset string ('healthy_ac', 'discharging', 'charging', 'low', 'critical', 'degraded', 'worn_out', 'missing'), or a SetBatteryRequest object.",
        "oneOf": [
            { "type": "boolean" },
            { "type": "string" },
            obj(&[], &obj_props),
        ]
    })
}

fn set_battery_schema() -> Value {
    let mut props = vec![
        ("machine", machine_prop()),
        (
            "enabled",
            bool_p("Enable or disable virtual ACPI battery and AC adapter hardware."),
        ),
    ];
    props.extend(battery_override_props(
        "Built-in battery preset id applied as the starting state before any explicit field overrides.",
    ));
    obj(&["machine"], &props)
}

fn update_battery_schema() -> Value {
    let mut props = vec![("machine", machine_prop())];
    props.extend(battery_override_props(
        "Optional built-in battery preset id applied before any explicit field overrides.",
    ));
    obj(&["machine"], &props)
}

fn create_machine_schema(batch: bool) -> Value {
    let mut props: Vec<(&str, Value)> = Vec::with_capacity(24);
    props.push((
        "name",
        str_p(if batch {
            "Base machine name; machines are created as <name>-1 through <name>-<count>. Must start with --prefix if configured."
        } else {
            "Machine name (letters, digits, '.', '_', '-'; max 48 chars). Must start with the configured prefix if set."
        }),
    ));
    if batch {
        props.push((
            "count",
            int_p(Some(2), Some(10), "Number of machines to create (2-10)."),
        ));
    }
    props.extend([
        ("os_variant", str_p(if batch {
            "Catalog OS id (e.g. 'ubuntu-24.04-server', 'win11-24h2'). Optional when base_image_id or iso_image_id is provided."
        } else {
            "OS catalog id (e.g. 'ubuntu-24.04-server', 'win11-24h2'). Required unless base_image_id or iso_image_id is provided."
        })),
        ("os", enum_p(&["linux", "windows"], "Optional OS family ('linux' or 'windows'). Used when booting from an ISO without an OS family or overriding the ISO's OS family.")),
        ("base_image_id", str_p("Optional custom base image name, UUID, or unique id prefix to clone instead of the catalog image. Mutually exclusive with iso_image_id.")),
        ("iso_image_id", str_p("Optional ready ISO image name, UUID, or unique id prefix to boot a blank disk for interactive console installation. Mutually exclusive with base_image_id.")),
        ("disk_bus", enum_p(&["virtio", "sata"], "Primary system disk controller bus ('virtio' or 'sata'). Omit for OS/mode default ('sata' for Windows ISO boot, 'virtio' otherwise).")),
        ("secure_boot", bool_p("UEFI Secure Boot override. Omit for OS default (true for Windows, false for Linux).")),
        ("tpm", bool_p("Emulated TPM 2.0 override. Omit for OS default (true for Windows, false for Linux).")),
        ("attach_virtio_win", bool_p("When booting from iso_image_id, also attach the virtio-win driver ISO as a second optical drive (default: true for Windows when ready, false for Linux).")),
        ("size", enum_p(&["small", "medium", "large", "custom"], "Size preset ('small', 'medium', 'large', or 'custom'). When omitted, automatically picks the smallest preset that satisfies the OS minimum.")),
        ("vcpus", int_p(Some(1), None, "Custom vCPU count (requires memory_mib and disk_gib).")),
        ("memory_mib", int_p(Some(512), None, "Custom memory in MiB (requires vcpus and disk_gib).")),
        ("disk_gib", int_p(Some(8), None, "Custom disk size in GiB (requires vcpus and memory_mib).")),
        ("packs", packs_prop()),
        ("take_clean_snapshot", bool_def(true, "Take a 'clean' snapshot once initial setup finishes (default: true).")),
        ("expires_in_days", int_p(Some(1), Some(365), "Auto-delete after this many days (1-365).")),
        ("node_id", str_p(if batch {
            "Optional target compute node id to pin the entire batch to (see list_nodes). Omit to spread automatically across eligible nodes."
        } else {
            "Optional target compute node id to pin placement to (see list_nodes). Omit for automatic scheduling."
        })),
        ("node_labels", str_arr("Optional required compute node labels (e.g. ['gpu', 'region=us-east']); scheduler restricts placement to nodes carrying every listed label.")),
        ("tags", str_arr("Optional machine tags (up to 16 lowercase labels using [a-z0-9._-], e.g. 'qa-env').")),
        ("group_id", str_p("Optional project/team group UUID to associate the machine(s) with.")),
        ("visibility", enum_p(&["private", "group", "everyone"], "Machine visibility ('private' by default, 'group' to share with group_id members, or 'everyone').")),
        ("network_condition", network_condition_prop("Optional initial network condition applied after setup: either a mode/preset string ('normal', 'offline', 'isolated', 'slow_wan', etc.) or a NetworkCondition object.")),
        ("thermal", thermal_create_prop()),
        ("battery", battery_create_prop()),
        ("battery_preset", enum_p(BATTERY_PRESETS, "Optional built-in virtual battery preset id ('healthy_ac', 'discharging', 'charging', 'low', 'critical', 'degraded', 'worn_out', 'missing') to enable at creation (KVM Linux/Windows).")),
        ("wifi", bool_p("Attach an available physical USB Wi-Fi passthrough adapter from the KVM compute node on creation (Linux and Windows KVM only; see list_wifi_adapters).")),
        ("wait", wait_prop()),
        ("timeout_secs", timeout_prop(600)),
    ]);
    let req: &[&str] = if batch { &["name", "count"] } else { &["name"] };
    obj(req, &props)
}

fn pointer_step_schema(action: &str, with_modifiers: bool, with_button: bool) -> Value {
    let mut props = Map::new();
    props.insert("action".into(), json!({ "const": action }));
    props.insert("x".into(), json!({ "type": "integer", "minimum": 0 }));
    props.insert("y".into(), json!({ "type": "integer", "minimum": 0 }));
    props.insert("target_ref".into(), json!({ "type": "string" }));
    props.insert("epoch".into(), json!({ "type": "integer", "minimum": 0 }));
    if with_button {
        props.insert(
            "button".into(),
            json!({ "type": "string", "enum": ["left", "middle", "right"] }),
        );
    }
    if with_modifiers {
        props.insert(
            "modifiers".into(),
            json!({ "type": "array", "items": { "type": "string" } }),
        );
    }
    json!({ "type": "object", "required": ["action"], "properties": props, "additionalProperties": false })
}

fn tagged_step(kind_key: &str, kind: &str, req: &[&str], extra: &[(&str, Value)]) -> Value {
    let mut all_req = Vec::with_capacity(1 + req.len());
    all_req.push(kind_key);
    all_req.extend_from_slice(req);
    let mut props = Vec::with_capacity(1 + extra.len());
    props.push((kind_key, json!({ "const": kind })));
    props.extend_from_slice(extra);
    obj(&all_req, &props)
}

fn os_filter_schema() -> Value {
    obj(
        &[],
        &[(
            "os",
            enum_p(&["windows", "linux", "mac_os"], "Optional OS filter."),
        )],
    )
}

pub(super) fn all() -> Vec<ToolDefinition> {
    let mut defs = Vec::with_capacity(73);
    let ro = ToolAnnotations::read_only;
    let wr = ToolAnnotations::write;
    let id = ToolAnnotations::idempotent_write;
    let ds = ToolAnnotations::destructive;

    // ---- Discovery & Jobs (12) ----
    defs.extend([
        tool("host_capacity", "Inspect cluster storage locations and per-node compute capacity (RAM, disk, CPU, draining state, capabilities, cached images) before creating VMs.", ro("Host Capacity"), empty_object()),
        tool("list_nodes", "List enrolled compute nodes with online/offline status, arch, supported OS families, draining/schedulable flags, capabilities, version status, and live hardware capacity.", ro("List Compute Nodes"), empty_object()),
        tool("get_node_metrics", "Read recent time-series performance metrics (host CPU %, load average, RAM, disk, disk/network I/O throughput, running VMs, and WebSocket RTT) for a compute node.", ro("Get Node Metrics"), obj(&["node_id"], &[
            ("node_id", str_p("Compute node id (see list_nodes).")),
            ("limit", int_p(Some(1), Some(360), "Optional maximum number of most-recent telemetry points to return (1-360).")),
        ])),
        tool("list_catalog", "List available OS catalog entries (with readiness status) and VM size presets.", ro("List OS Catalog"), empty_object()),
        tool("list_images", "List installer ISOs, golden images, and reusable custom base images.", ro("List Images"), empty_object()),
        tool("list_machines", "List Testlab machines visible to you, optionally filtered by power state, compute node_id, group_id, tag, or ownership. When a machine prefix is configured, results are scoped to that prefix by default.", ro("List Machines"), obj(&[], &[
            ("state", enum_p(&["creating", "stopped", "starting", "running", "paused", "hibernated", "stopping", "deleting", "error", "unknown", "archived"], "Optional machine state filter.")),
            ("node_id", str_p("Optional compute node id filter (see list_nodes).")),
            ("group_id", str_p("Optional group UUID filter.")),
            ("tag", str_p("Optional machine tag filter (case-insensitive exact tag match).")),
            ("mine_only", bool_def(false, "If true, return only machines owned by the authenticated caller.")),
            ("in_prefix_only", bool_def(true, "When a machine prefix is set, only return machines whose names start with the prefix (default: true). Set false for read-only visibility of all machines (ignored when the server enforces prefix isolation).")),
        ])),
        tool("get_machine", "Get full details for one machine, including its snapshots and recent jobs.", ro("Get Machine"), machine_only()),
        tool("get_machine_metrics", "Read recent time-series performance metrics (guest CPU %, RAM usage, and actual host disk bytes) for a machine.", ro("Get Machine Metrics"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("limit", int_p(Some(1), Some(360), "Optional maximum number of most-recent telemetry points to return (1-360).")),
        ])),
        tool("list_recordings", "List recorded browser console sessions (.guac) for a machine (metadata only; playback requires a human browser session).", ro("List Console Recordings"), machine_only()),
        tool("get_job", "Get the current state, progress, and error details of a background job.", ro("Get Job"), obj(&["job_id"], &[("job_id", str_p("Job UUID."))])),
        tool("get_job_logs", "Read recent log lines for a job (oldest first).", ro("Get Job Logs"), obj(&["job_id"], &[
            ("job_id", str_p("Job UUID.")),
            ("tail", int_def(Some(1), Some(1000), 200, "Maximum number of most-recent log lines to return (1-1000, default: 200).")),
        ])),
        tool("wait_for_job", "Poll a job for up to timeout_secs (default 600, max 3600) until it reaches a terminal state (succeeded, failed, or cancelled). Returns the final job and recent log lines, or if timeout_secs elapses while still running, returns timed_out=true with the current job status, progress, and recent logs so you can decide whether to continue waiting or cancel.", ro("Wait For Job"), obj(&["job_id"], &[
            ("job_id", str_p("Job UUID.")),
            ("timeout_secs", int_def(Some(1), Some(3600), 600, "Maximum seconds to wait before returning (1-3600, default: 600).")),
        ])),
    ]);

    // ---- VM Lifecycle (16) ----
    defs.extend([
        tool("create_machine", "Create a new VM from an OS catalog entry, custom base image, or installer ISO. Respects the configured machine prefix when set.", wr("Create Machine"), create_machine_schema(false)),
        tool("create_machines", "Create a batch of 2-10 machines with identical OS, size, software packs, and network choices (named <name>-1 through <name>-<count>). Quota and host RAM are checked up front for all machines.", wr("Create Machines Batch"), create_machine_schema(true)),
        tool("cancel_job", "Request cancellation of a queued or running background job (create, clone, build, pack install, etc.). Cancelling a machine create or clone job automatically cleans up the partly created machine.", id("Cancel Job"), obj(&["job_id"], &[("job_id", str_p("Job UUID to cancel."))])),
        tool("set_expiry", "Set or clear a machine's automatic deletion date (1-365 days from now, or never=true to keep indefinitely).", id("Set Machine Expiry"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("expires_in_days", int_p(Some(1), Some(365), "Days from now until automatic deletion (1-365; mutually exclusive with never=true).")),
            ("never", bool_def(false, "Clear automatic deletion so the machine is kept until deleted manually.")),
        ])),
        tool("keep_running", "Toggle keep-running protection against idle auto-stop on a machine.", id("Set Keep Running"), obj(&["machine", "keep_running"], &[
            ("machine", machine_prop()),
            ("keep_running", bool_p("true to prevent idle auto-stop, false to re-enable normal idle auto-stop.")),
        ])),
        tool("rename_machine", "Rename a machine's display name in Testlab (owner or admin). Does not change the hypervisor backend handle or guest OS hostname, and works while running, stopped, hibernated, or archived.", wr("Rename Machine"), obj(&["machine", "name"], &[
            ("machine", machine_prop()),
            ("name", str_p("New machine name (1-48 chars, [A-Za-z0-9._-], starting with a letter or digit; must match any token --prefix).")),
        ])),
        tool("start_machine", "Start a stopped machine or resume a hibernated machine, optionally waiting until the QEMU guest agent responds.", id("Start Machine"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("wait", wait_prop()),
            ("wait_for_guest", bool_def(false, "After the start job completes, also wait until the QEMU guest agent answers guest-ping (requires wait=true).")),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("stop_machine", "Shut down a running machine (graceful by default, or immediate power-off with force=true). On a hibernated machine, force=true discards the saved state.", id("Stop Machine"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("force", bool_def(false, "Power off immediately instead of requesting a graceful OS shutdown (or discard saved hibernation state).")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("hibernate_machine", "Hibernate a running machine (libvirt managedSave): saves memory state to disk and powers off the VM so it holds no RAM or vCPUs. Call start_machine later to resume where it left off, or stop_machine with force=true to discard the saved state.", id("Hibernate Machine"), machine_job(600)),
        tool("restart_machine", "Reboot a running machine, optionally waiting for the guest agent to drop and come back after reboot.", wr("Restart Machine"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("wait", wait_prop()),
            ("wait_for_guest", bool_def(false, "After rebooting, wait for the QEMU guest agent to disconnect and respond again (requires wait=true).")),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("resize_machine", "Change a machine's vCPU count, memory, and/or disk size (disk is grow-only). The machine must be stopped unless restart=true.", wr("Resize Machine"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("size", enum_p(&["small", "medium", "large"], "Optional size preset ('small', 'medium', or 'large'). Preserves the machine's current disk size if the preset's disk is smaller. Individual vcpus/memory_mib/disk_gib fields override the preset.")),
            ("vcpus", int_p(Some(1), Some(64), "New virtual CPU count (1-64). Overrides size preset if both given.")),
            ("memory_mib", int_p(Some(512), Some(262_144), "New memory allocation in MiB (512-262144). Overrides size preset if both given.")),
            ("disk_gib", int_p(Some(8), None, "New virtual disk size in GiB (grow-only; shrinking is refused). Overrides size preset if both given.")),
            ("restart", bool_def(false, "If the machine is running, stop it first, apply the new size, and start it again (default: false).")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("clone_machine", "Fork/clone an existing machine (running, stopped, or hibernated warm checkpoint) or one of its snapshots into a new independent copy-on-write machine.", wr("Clone Machine"), obj(&["machine", "name"], &[
            ("machine", machine_prop()),
            ("name", str_p("Name for the new forked machine (1-48 chars, [A-Za-z0-9._-], starting with a letter or digit; must match any token --prefix).")),
            ("snapshot", str_p("Optional snapshot name on the source machine to fork from. Omit to fork its current state.")),
            ("from_snapshot", str_p("Optional alias for snapshot used by checkpoint-oriented CUA callers (snapshot takes precedence if both are provided).")),
            ("warm_checkpoint", bool_def(false, "When true, request cloning a hibernated checkpoint. On libvirt/KVM, saved RAM state is not cloned so the child clones disk state and cold-boots cleanly with a job warning.")),
            ("start", bool_def(false, "Start the forked machine automatically once disk cloning finishes (default: false).")),
            ("notes", str_p("Optional notes for the forked machine.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("move_machine", "Move a machine to another compatible online compute node by exporting its disks through central storage and restoring them on the target node.", wr("Move Machine"), obj(&["machine", "target_node_id"], &[
            ("machine", machine_prop()),
            ("target_node_id", str_p("Destination compute node id (see list_nodes).")),
            ("keep_running", bool_p("Whether to start the machine on the destination node once the move completes. Omit to preserve its current running state.")),
            ("force_break_isolated", bool_p("Confirm moving a machine out of a node-local isolated network even when sibling VMs remain on the source node.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("attach_media", "Insert or swap a ready ISO image into a machine's virtual optical drive (running or stopped).", id("Attach Media"), obj(&["machine", "image"], &[
            ("machine", machine_prop()),
            ("image", str_p("Ready ISO image name, UUID, or unique UUID prefix (see list_images).")),
            ("target_dev", str_p("Optional optical drive target device (e.g. 'sda', 'sdb'). Omit to use the primary optical drive slot.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("eject_media", "Eject an inserted ISO image from a machine's virtual optical drive (running or stopped).", id("Eject Media"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("target_dev", str_p("Optional optical drive target device (e.g. 'sda', 'sdb'). Omit to eject the first occupied optical drive.")),
        ])),
        tool("delete_machine", "Permanently delete a machine along with its disks and snapshots.", ds("Delete Machine"), machine_job(600)),
    ]);

    // ---- Snapshots, Base Images & Network Conditions (8) ----
    defs.extend([
        tool("list_snapshots", "List all snapshots of a machine.", ro("List Snapshots"), machine_only()),
        tool("create_snapshot", "Take a named snapshot of a machine.", wr("Create Snapshot"), obj(&["machine", "name"], &[
            ("machine", machine_prop()),
            ("name", str_p("Snapshot name (letters, digits, '.', '_', '-'; max 64 chars).")),
            ("description", str_def("", "Optional snapshot description.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("revert_snapshot", "Revert a machine to an existing snapshot. Optionally save the current state into a new snapshot first via keep_current_as.", ds("Revert Snapshot"), obj(&["machine", "snapshot"], &[
            ("machine", machine_prop()),
            ("snapshot", str_p("Target snapshot name to revert to.")),
            ("keep_current_as", str_p("Optional snapshot name to save the machine's current state before reverting.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("delete_snapshot", "Delete a snapshot from a machine (the 'clean' snapshot cannot be deleted).", ds("Delete Snapshot"), obj(&["machine", "snapshot"], &[
            ("machine", machine_prop()),
            ("snapshot", str_p("Snapshot name to delete.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("make_base_image", "Save a Windows or Linux machine as a reusable custom base image (generalized via Sysprep / cloud-init or copied as-is with mode='raw').", wr("Make Base Image"), obj(&["machine", "name"], &[
            ("machine", machine_prop()),
            ("name", str_p("Display name for the new base image.")),
            ("description", str_def("", "Optional description for the base image.")),
            ("mode", enum_def(&["auto", "generalize", "raw"], "auto", "Preparation mode: 'auto' (default; generalizes catalog machines, copies ISO-booted/raw machines as-is), 'generalize' (Sysprep / cloud-init clean under a safety snapshot), or 'raw' (flatten disk as-is without generalization).")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(1800)),
        ])),
        tool("delete_image", "Permanently delete a custom base image (creator or admin). Refused for catalog images, pending images, or images still in use by any machine. Respects the configured --prefix when set.", ds("Delete Image"), obj(&["image"], &[
            ("image", str_p("Custom base image name, UUID, or unique UUID prefix.")),
        ])),
        tool("get_network_options", "List supported slow-network presets, custom shaping bounds, cluster-wide availability, and per-node network condition capabilities.", ro("Get Network Options"), empty_object()),
        tool("set_network_condition", "Change a machine's network condition live (normal, offline, isolated, or slow preset/custom shaping).", id("Set Network Condition"), obj(&["machine", "mode"], &[
            ("machine", machine_prop()),
            ("mode", enum_p(&["normal", "offline", "isolated", "slow"], "Network mode.")),
            ("group", str_p("Isolation group name (only valid with mode='isolated').")),
            ("preset", str_p("Slow-network preset id such as 'slow_wan', 'lossy', 'satellite', 'mobile_3g' (only valid with mode='slow', mutually exclusive with custom shaping fields).")),
            ("latency_ms", int_p(Some(0), None, "Added round-trip latency in ms (only valid with mode='slow' without preset).")),
            ("jitter_ms", int_p(Some(0), None, "Latency jitter in ms (only valid with mode='slow' without preset).")),
            ("loss_pct", num_p(Some(0.0), None, "Packet loss percentage (only valid with mode='slow' without preset).")),
            ("rate_kbit", int_p(Some(1), None, "Bandwidth cap each way in kbit/s (only valid with mode='slow' without preset).")),
        ])),
        tool("get_thermal_presets", "List built-in virtual thermal sensor presets ('normal', 'warm', 'throttling', 'overheat', 'cold'), validation bounds, and cluster availability.", ro("Get Thermal Presets"), empty_object()),
        tool("get_thermal_sensors", "Inspect a machine's virtual IPMI thermal sensors, current temperatures (°C), warning/critical thresholds, fault flags, and hardware attachment state.", ro("Get Thermal Sensors"), machine_only()),
        tool("set_thermal_sensors", "Enable or disable virtual IPMI thermal sensors on a machine, apply a preset, or replace the sensor list. Attaching/detaching hardware requires the machine to be stopped; once attached, updates apply live.", id("Set Thermal Sensors"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("enabled", bool_p("Enable or disable virtual IPMI thermal hardware.")),
            ("preset", enum_p(&["normal", "warm", "throttling", "overheat", "cold"], "Built-in thermal preset id (mutually exclusive with sensors).")),
            ("sensors", json!({ "type": "array", "description": "Custom list of 1-16 virtual thermal sensors (mutually exclusive with preset).", "items": thermal_sensor_schema() })),
        ])),
        tool("update_thermal_sensor", "Live-update a single virtual thermal sensor's temperature, warning/critical thresholds, name, or fault state (or switch preset) while the VM runs—visible immediately to Linux hwmon/lm-sensors/ipmitool and Windows IPMI/WMI.", id("Update Thermal Sensor"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("sensor", str_p("Target sensor id or name (e.g. 'cpu', 'ambient', 'exhaust', or 'CPU Temp').")),
            ("preset", enum_p(&["normal", "warm", "throttling", "overheat", "cold"], "Optional preset applied before any per-sensor override.")),
            ("name", str_len(Some(1), Some(16), "Optional replacement ASCII sensor name (1-16 chars).")),
            ("temperature_c", num_p(Some(-128.0), Some(127.0), "New temperature in degrees Celsius (-128 to 127).")),
            ("warning_c", num_p(Some(-128.0), Some(127.0), "New warning (Upper Non-Critical) threshold (°C).")),
            ("clear_warning", bool_p("Set true to clear the warning threshold.")),
            ("critical_c", num_p(Some(-128.0), Some(127.0), "New critical (Upper Critical) threshold (°C).")),
            ("clear_critical", bool_p("Set true to clear the critical threshold.")),
            ("fault", bool_p("Set true to simulate a faulted/unavailable sensor, false to restore normal readings.")),
        ])),
        tool("get_battery_presets", "List built-in virtual ACPI battery presets ('healthy_ac', 'discharging', 'charging', 'low', 'critical', 'degraded', 'worn_out', 'missing'), validation bounds, and cluster availability.", ro("Get Battery Presets"), empty_object()),
        tool("get_battery", "Inspect a machine's virtual ACPI battery and AC adapter state, charge percentage, wear/health percentage, capacities (mWh), cycle count, voltage (mV), identity, and hardware attachment state.", ro("Get Battery"), machine_only()),
        tool("set_battery", "Enable or disable virtual ACPI battery and AC adapter emulation on a machine, apply a preset, or configure explicit charge, AC, presence, health/wear, cycle count, capacity, voltage, threshold, and identity fields. Attaching/detaching hardware requires the machine to be stopped; once attached, updates apply live.", id("Set Battery"), set_battery_schema()),
        tool("update_battery", "Live-update a running machine's virtual ACPI battery and AC adapter state (charge %, AC online/offline, presence, charging/discharging state, power rate, wear/health %, full/design capacity, cycle count, voltage, thresholds, identity, or preset)—visible immediately to Linux /sys/class/power_supply/UPower and Windows CmBatt/powercfg.", id("Update Battery"), update_battery_schema()),
        tool("list_wifi_adapters", "List physical USB Wi-Fi adapters discovered across compute nodes, including USB port path, vendor/product IDs, current lease holder, and availability for passthrough.", ro("List USB Wi-Fi Adapters"), empty_object()),
        tool("get_wifi", "Inspect a machine's attached physical USB Wi-Fi passthrough adapter and all USB Wi-Fi adapters on its compute node.", ro("Get Machine Wi-Fi"), machine_only()),
        tool("attach_wifi", "Attach (or hot-plug) an available physical USB Wi-Fi adapter from the machine's KVM compute node onto a stopped or running machine. Omit adapter_id to claim the first free dongle.", id("Attach USB Wi-Fi"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("adapter_id", str_p("Optional physical USB port path on the machine's node (e.g. '1-9'). Omit to automatically pick the first free USB Wi-Fi adapter.")),
        ])),
        tool("detach_wifi", "Detach (or hot-unplug) any physical USB Wi-Fi passthrough adapter from a stopped or running machine and return it to the compute node's free pool.", id("Detach USB Wi-Fi"), machine_only()),
    ]);

    // ---- Software Packs & Runbooks (9) ----
    defs.extend([
        tool("list_packs", "List available software packs (slugs, IDs, supported OSes, parameter schemas, install options, and Day-2 actions; script bodies are redacted).", ro("List Software Packs"), os_filter_schema()),
        tool("list_pack_profiles", "List configured software pack profiles (names, IDs, pack IDs, non-secret parameter bindings, and whether secrets are configured).", ro("List Pack Profiles"), obj(&[], &[("pack", str_p("Optional software pack slug, name, or UUID to filter profiles."))])),
        tool("list_runbooks", "List available standalone runbook scripts (slugs, IDs, supported OSes, and parameter schemas; script bodies are redacted).", ro("List Runbooks"), os_filter_schema()),
        tool("install_pack", "Install a software pack onto a running machine (taking an automatic safety snapshot when supported). Requires lab:packs.", wr("Install Software Pack"), obj(&["machine", "pack"], &[
            ("machine", machine_prop()),
            ("pack", pack_prop()),
            ("profile", str_p("Optional pack profile name, UUID, or unique prefix (defaults to the pack's default or sole profile when applicable).")),
            ("options", obj_p("Optional install-time option overrides (matching the pack's options schema).")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(900)),
        ])),
        tool("uninstall_pack", "Uninstall a software pack from a running machine. Requires lab:packs.", ds("Uninstall Software Pack"), obj(&["machine", "pack"], &[
            ("machine", machine_prop()),
            ("pack", pack_prop()),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
        tool("check_pack_health", "Check whether a software pack is installed and healthy on a machine. Set cached=true to inspect stored state without running the guest health script. Requires lab:packs.", wr("Check Pack Health"), obj(&["machine", "pack"], &[
            ("machine", machine_prop()),
            ("pack", pack_prop()),
            ("cached", bool_def(false, "If true, return stored machine-pack status without running a fresh guest check.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(120)),
        ])),
        tool("collect_pack_logs", "Collect scrubbed diagnostic logs for a software pack from a running machine and return bounded text excerpts from the resulting zip bundle. Requires lab:packs.", wr("Collect Pack Logs"), obj(&["machine", "pack"], &[
            ("machine", machine_prop()),
            ("pack", pack_prop()),
            ("include_files", bool_def(true, "If true (default), download the logs zip and return bounded text excerpts (64 KiB/file, 256 KiB total).")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(300)),
        ])),
        tool("run_pack_action", "Execute a curated Day-2 operational action defined by an installed software pack on a running machine. Requires lab:packs.", wr("Run Pack Action"), obj(&["machine", "pack", "action"], &[
            ("machine", machine_prop()),
            ("pack", pack_prop()),
            ("action", str_p("Day-2 action slug defined in the pack manifest.")),
            ("params", obj_p("Optional runtime parameter values for the action.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(300)),
        ])),
        tool("run_runbook", "Execute a curated standalone runbook script on a running machine and return its scrubbed output, structured JSON result, and optional diagnostic bundle excerpts. Requires lab:packs.", wr("Run Runbook"), obj(&["machine", "runbook"], &[
            ("machine", machine_prop()),
            ("runbook", str_p("Runbook slug, name, or UUID.")),
            ("params", obj_p("Optional runtime parameter values for the runbook.")),
            ("include_bundle", bool_def(true, "If true (default) and the runbook produces a bundle zip, extract bounded text excerpts.")),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(600)),
        ])),
    ]);

    // ---- Guest Observe, Exec, Files, UI Tree, Wait, Trajectory (9) ----
    let mut region_schema = obj(
        &["x", "y", "width", "height"],
        &[
            (
                "x",
                int_p(Some(0), None, "Crop left edge in full-screen pixels."),
            ),
            (
                "y",
                int_p(Some(0), None, "Crop top edge in full-screen pixels."),
            ),
            ("width", int_p(Some(1), None, "Crop width in pixels.")),
            ("height", int_p(Some(1), None, "Crop height in pixels.")),
        ],
    );
    if let Some(m) = region_schema.as_object_mut() {
        m.insert(
            "description".into(),
            json!("Optional crop rectangle in full-screen pixel coordinates."),
        );
    }
    let condition_schema = json!({
        "type": "object",
        "required": ["kind"],
        "description": "Condition to await, tagged by 'kind'.",
        "oneOf": [
            tagged_step("kind", "screen_change", &[], &[("threshold", num_p(Some(0.0), Some(1.0), "Minimum changed-pixel fraction (0.0..=1.0)."))]),
            tagged_step("kind", "screen_settle", &[], &[("settle", settle_options_schema())]),
            tagged_step("kind", "ui_element", &[], &[
                ("name", str_p("Accessible label substring to match.")),
                ("control_type", str_p("Control role/type (e.g. 'Button', 'Edit').")),
                ("window", str_p("Optional window title substring filter.")),
            ]),
            tagged_step("kind", "window", &["title"], &[("title", str_p("Case-insensitive top-level window title substring."))]),
            tagged_step("kind", "port", &["port"], &[
                ("port", int_p(Some(1), Some(65535), "TCP port number inside the guest.")),
                ("host", str_p("Optional bind host inside guest (default 127.0.0.1).")),
            ]),
            tagged_step("kind", "process", &["name"], &[("name", str_p("Process name substring to match inside the guest."))]),
        ]
    });
    defs.extend([
        tool("guest_wait", "Wait until a running machine's QEMU guest agent answers guest-ping (read-only readiness probe). Set wait_for_reboot=true after initiating a reboot to wait for the agent to drop and come back.", ro("Wait For Guest Agent"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("timeout_secs", int_def(Some(1), Some(600), 120, "Maximum seconds to wait for the guest agent to respond (1-600, default: 120).")),
            ("wait_for_reboot", bool_def(false, "Wait up to 25s for the guest agent to go away first (reboot in progress), then wait until it responds again.")),
        ])),
        tool("guest_exec", "Execute a command inside a running guest via the QEMU guest agent and return exit_code, stdout, stderr, and truncated. Prefer guest_exec over GUI clicks whenever a shell command suffices. Supports explicit shell ('powershell', 'cmd', 'sh', or boolean) and interactive desktop execution (interactive=true).", wr("Execute Guest Command"), obj(&["machine", "command"], &[
            ("machine", machine_prop()),
            ("command", str_p("Shell command string (when shell is enabled) or executable path (when shell=false).")),
            ("args", str_arr_def("Direct executable arguments (used when shell=false).")),
            ("shell", json!({
                "oneOf": [{ "type": "boolean" }, { "type": "string", "enum": ["powershell", "cmd", "sh"] }],
                "default": true,
                "description": "Shell mode: true (default: sh on Linux, PowerShell with clean stderr on Windows), false (direct argv), or explicit 'powershell', 'cmd', or 'sh'."
            })),
            ("interactive", bool_def(false, "Run inside the active logged-in desktop session (e.g. labadmin) instead of the background service session (SYSTEM/root). Requires an unlocked desktop (call guest_unlock first).")),
            ("wait_for_guest", bool_def(false, "Wait until the QEMU guest agent answers guest-ping before executing the command.")),
            ("timeout_secs", int_def(Some(1), Some(600), 60, "Command timeout in seconds (1-600, default: 60).")),
        ])),
        tool("guest_screenshot", "Capture a live lossless PNG or WebP screenshot of a running guest's display and return it as an MCP image content block paired with authoritative coordinate metadata in structuredContent (width, height, full_width, full_height, logical_width, logical_height, scale_factor, crop_x, crop_y, format). Supports optional cropping (region), full-screen pixel grid overlay (grid=true), and aspect-preserving downscaling (max_long_edge).", ro("Capture Guest Screenshot"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("grid", bool_def(false, "Overlay 50px/100px alignment grid lines with full-screen pixel coordinate labels.")),
            ("region", region_schema),
            ("max_long_edge", int_p(Some(64), Some(8192), "Optional maximum long-edge pixel dimension for aspect-preserving downscaling (e.g. 1280 or 1568).")),
            ("format", enum_def(&["png", "webp"], "png", "Lossless output image encoding format ('png' or 'webp'; default: 'png').")),
        ])),
        tool("guest_push_file", "Write a file inside a running guest. Supply exactly one of 'content' (UTF-8 text) or 'content_base64'.", id("Push File To Guest"), obj(&["machine", "path"], &[
            ("machine", machine_prop()),
            ("path", str_p("Absolute destination file path inside the guest.")),
            ("content", str_p("UTF-8 text content to write (mutually exclusive with content_base64).")),
            ("content_base64", str_p("Standard base64-encoded binary content to write (mutually exclusive with content).")),
        ])),
        tool("guest_pull_file", "Read a file from a running guest, returning UTF-8 text (when as_text=true and valid UTF-8) or base64.", ro("Pull File From Guest"), obj(&["machine", "path"], &[
            ("machine", machine_prop()),
            ("path", str_p("Absolute source file path inside the guest.")),
            ("as_text", bool_def(true, "Decode as UTF-8 text when valid (default: true); falls back to base64 if binary or false.")),
            ("max_bytes", int_p(Some(1), Some(16_777_216), "Maximum bytes to read from the guest (default 4 MiB, max 16 MiB).")),
        ])),
        tool("guest_ui_tree", "Inspect visible desktop windows and interactive UI elements with epoch-scoped ref_id handles (e.g. 'e1') and exact framebuffer bounding boxes/centers ready for guest_mouse or guest_act. Defaults to compact YAML text output for token efficiency alongside typed structuredContent (epoch, windows, elements, truncated). Requires an unlocked desktop (call guest_unlock first).", ro("Inspect Guest UI Tree"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("format", enum_def(&["yaml", "json"], "yaml", "Text representation format ('yaml' for compact token-efficient tree, or 'json'; default: 'yaml').")),
            ("window", str_p("Optional case-insensitive window title substring filter.")),
            ("max_depth", int_def(Some(1), Some(6), 3, "Maximum UI tree traversal depth (1-6, default: 3).")),
            ("max_elements", int_def(Some(1), Some(500), 150, "Maximum interactive UI elements to return (1-500, default: 150).")),
        ])),
        tool("guest_focus_window", "Focus and raise a matching desktop window inside a running guest by title substring and/or owning process name.", id("Focus Guest Window"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("title", str_p("Case-insensitive window title substring to match.")),
            ("process_name", str_p("Case-insensitive owning process name filter.")),
            ("intent", intent_prop()),
        ])),
        tool("guest_wait_for", "Wait until a visual, UI accessibility, window, TCP port, or guest process condition becomes true without tight LLM polling loops. Returns matched, elapsed_ms, detail, and optional settle report in structuredContent.", ro("Wait For Guest Condition"), obj(&["machine", "condition"], &[
            ("machine", machine_prop()),
            ("condition", condition_schema),
            ("timeout_ms", int_def(Some(100), Some(300_000), 15_000, "Maximum wait duration in milliseconds (default: 15000).")),
            ("poll_ms", int_def(Some(25), Some(10_000), 250, "Polling cadence in milliseconds (default: 250).")),
            ("intent", intent_prop()),
        ])),
        tool("get_trajectory", "Retrieve secret-redacted, intent-annotated JSONL trajectory events synchronized with a machine's active session or a specific console recording UUID. Provide exactly one of 'machine' or 'recording_id'.", ro("Get Trajectory Events"), obj(&[], &[
            ("machine", machine_prop()),
            ("recording_id", str_p("Console recording UUID (see list_recordings). Mutually exclusive with machine.")),
            ("limit", int_p(Some(1), Some(2000), "Optional maximum number of most-recent trajectory events to return.")),
        ])),
    ]);

    // ---- Guest Input & Clipboard (5) ----
    defs.extend([
        tool("guest_unlock", "Unlock or sign into a running guest's graphical console desktop server-side (reattaching disconnected Windows sessions or signing in via virtual keyboard without exposing credentials) so guest_screenshot and guest_ui_tree show the desktop.", id("Unlock Guest Desktop"), machine_only()),
        tool("guest_send_keys", "Send named keyboard chords (e.g. 'Enter', 'Escape', 'Ctrl+Alt+Delete', 'Win+R', 'Alt+F4') and/or text to a running guest's virtual keyboard. Supports split key actions ('press', 'down', 'up', 'hold' with hold_ms), Unicode typing modes ('ascii', 'clipboard', 'auto'), and release_all to clear stuck keys. Never pass passwords—use guest_type_secret instead.", wr("Send Guest Keys"), obj(&["machine"], &[
            ("machine", machine_prop()),
            ("keys", json!({ "type": "array", "items": { "type": "string" }, "maxItems": 64, "default": [], "description": "Named keys or '+'-joined chords to send in order (e.g. ['Win+R'], ['Ctrl+Alt+Delete'], ['Enter'])." })),
            ("text", str_len(None, Some(2048), "Text to type after keys (US-ASCII evdev by default; set unicode_mode='auto' or 'clipboard' for Unicode or longer text).")),
            ("delay_ms", int_def(Some(0), Some(500), 40, "Milliseconds between keyboard events (0-500, default: 40).")),
            ("action", enum_def(&["press", "down", "up", "hold"], "press", "Key action mode: 'press' (default atomic press+release), 'down', 'up', or 'hold' (requires hold_ms).")),
            ("hold_ms", int_p(Some(1), Some(10_000), "Duration in milliseconds to hold key(s) when action='hold'.")),
            ("unicode_mode", enum_def(&["ascii", "clipboard", "auto"], "ascii", "Strategy for typing text: 'ascii' (direct evdev keycodes), 'clipboard' (save/paste/restore clipboard), or 'auto'.")),
            ("release_all", bool_def(false, "When true, release all currently held keys, modifiers, and mouse buttons before (or instead of) sending keys.")),
            ("intent", intent_prop()),
        ])),
        tool("guest_mouse", "Send pointer actions (click, double_click, triple_click, right_click, middle_click, move, mouse_down, mouse_up, drag, scroll) to a running guest's virtual USB tablet. Target either an epoch-scoped target_ref (+ epoch) from guest_ui_tree or native framebuffer pixel coordinates (x, y) from guest_screenshot.", wr("Send Guest Mouse Input"), obj(&["machine", "action"], &[
            ("machine", machine_prop()),
            ("action", enum_p(&["click", "double_click", "triple_click", "right_click", "middle_click", "move", "mouse_down", "mouse_up", "drag", "scroll"], "Pointer action to perform at (x, y) or target_ref.")),
            ("x", int_p(Some(0), None, "Target X coordinate in framebuffer pixels (0..screen_width). Required unless target_ref is provided.")),
            ("y", int_p(Some(0), None, "Target Y coordinate in framebuffer pixels (0..screen_height). Required unless target_ref is provided.")),
            ("target_ref", str_p("Epoch-scoped UI element reference from guest_ui_tree (e.g. 'e5') resolved server-side to its click center.")),
            ("epoch", int_p(Some(0), None, "UI tree snapshot epoch paired with target_ref for staleness detection.")),
            ("modifiers", str_arr_def("Optional modifier keys held during the pointer action (e.g. ['Ctrl'], ['Shift']).")),
            ("to_x", int_p(Some(0), None, "Destination X coordinate in pixels (required when action='drag').")),
            ("to_y", int_p(Some(0), None, "Destination Y coordinate in pixels (required when action='drag').")),
            ("scroll_delta", int_p(Some(-20), Some(20), "Vertical scroll wheel ticks (positive = up, negative = down; in -20..=20).")),
            ("scroll_dx", int_p(Some(-20), Some(20), "Horizontal scroll wheel ticks (positive = right, negative = left; in -20..=20).")),
            ("screen_width", int_p(Some(1), None, "Optional framebuffer width in pixels (omit along with screen_height to auto-detect from the display).")),
            ("screen_height", int_p(Some(1), None, "Optional framebuffer height in pixels (omit along with screen_width to auto-detect from the display).")),
            ("intent", intent_prop()),
        ])),
        tool("guest_release_inputs", "Panic-release every held keyboard key, modifier (Ctrl/Alt/Shift/Meta), and mouse button on a running guest to recover from stuck input state.", id("Release All Guest Inputs"), machine_only()),
        tool("guest_clipboard", "Read ('get') or write ('set', max 64 KiB UTF-8) the active guest desktop clipboard, optionally sending Ctrl+V (paste=true) after writing. Clipboard contents are never logged.", wr("Access Guest Clipboard"), obj(&["machine", "action"], &[
            ("machine", machine_prop()),
            ("action", enum_p(&["get", "set"], "Whether to read ('get') or write ('set') the clipboard.")),
            ("text", str_p("UTF-8 text to write to the clipboard (required when action='set', max 64 KiB).")),
            ("paste", bool_def(false, "When true with action='set', send Ctrl+V after writing the clipboard.")),
        ])),
    ]);

    // ---- Batched Macro Execution (1) ----
    let act_steps = json!({
        "type": "array",
        "minItems": 1,
        "maxItems": 64,
        "description": "Ordered actions executed strictly sequentially, failing fast on the first error and releasing held inputs on failure.",
        "items": {
            "type": "object",
            "required": ["action"],
            "oneOf": [
                pointer_step_schema("click", true, false),
                pointer_step_schema("double_click", true, false),
                pointer_step_schema("triple_click", true, false),
                pointer_step_schema("right_click", true, false),
                pointer_step_schema("middle_click", true, false),
                pointer_step_schema("move", false, false),
                pointer_step_schema("mouse_down", true, true),
                pointer_step_schema("mouse_up", true, true),
                tagged_step("action", "drag", &["x", "y", "to_x", "to_y"], &[
                    ("x", json!({ "type": "integer", "minimum": 0 })),
                    ("y", json!({ "type": "integer", "minimum": 0 })),
                    ("to_x", json!({ "type": "integer", "minimum": 0 })),
                    ("to_y", json!({ "type": "integer", "minimum": 0 })),
                    ("modifiers", json!({ "type": "array", "items": { "type": "string" } })),
                ]),
                tagged_step("action", "scroll", &[], &[
                    ("x", json!({ "type": "integer", "minimum": 0 })),
                    ("y", json!({ "type": "integer", "minimum": 0 })),
                    ("target_ref", json!({ "type": "string" })),
                    ("epoch", json!({ "type": "integer", "minimum": 0 })),
                    ("delta_y", json!({ "type": "integer", "minimum": -20, "maximum": 20 })),
                    ("delta_x", json!({ "type": "integer", "minimum": -20, "maximum": 20 })),
                    ("modifiers", json!({ "type": "array", "items": { "type": "string" } })),
                ]),
                tagged_step("action", "type", &["text"], &[
                    ("text", json!({ "type": "string", "maxLength": 2048 })),
                    ("delay_ms", json!({ "type": "integer", "minimum": 0, "maximum": 500 })),
                    ("unicode_mode", json!({ "type": "string", "enum": ["ascii", "clipboard", "auto"] })),
                ]),
                tagged_step("action", "key", &["keys"], &[
                    ("keys", json!({ "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 64 })),
                    ("delay_ms", json!({ "type": "integer", "minimum": 0, "maximum": 500 })),
                ]),
                tagged_step("action", "hold_key", &["keys", "hold_ms"], &[
                    ("keys", json!({ "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 16 })),
                    ("hold_ms", json!({ "type": "integer", "minimum": 1, "maximum": 10_000 })),
                ]),
                tagged_step("action", "sleep", &["ms"], &[
                    ("ms", json!({ "type": "integer", "minimum": 1, "maximum": 30_000 })),
                ]),
            ]
        }
    });
    defs.push(tool("guest_act", "Execute a predictable sequence of mouse, keyboard, and sleep steps in one worker-side macro call, optionally gated by visual settle and returning a single post-action (or fail-fast) screenshot plus structured execution/settle metadata.", wr("Execute Guest Action Macro"), obj(&["machine", "steps"], &[
        ("machine", machine_prop()),
        ("steps", act_steps),
        ("settle", settle_options_schema()),
        ("include_screenshot", bool_def(false, "When true, return a post-action (or fail-fast) screenshot image block alongside structuredContent.")),
        ("max_long_edge", int_p(Some(64), Some(8192), "Optional maximum long-edge pixel dimension for the returned screenshot.")),
        ("format", enum_p(&["png", "webp"], "Optional lossless encoding format ('png' or 'webp') for the returned screenshot.")),
        ("screen_width", int_p(Some(1), None, "Optional framebuffer width hint paired with screen_height.")),
        ("screen_height", int_p(Some(1), None, "Optional framebuffer height hint paired with screen_width.")),
        ("intent", intent_prop()),
    ])));

    // ---- HITL, Vault Secrets & Headless Recording (5) ----
    defs.extend([
        tool("guest_request_human", "Pause agent input on a machine and open a human-in-the-loop (HITL) takeover or approval request (e.g. for 2FA, CAPTCHA, or irreversible actions). Returns a pollable approval id ('id' in structuredContent; pass as approval_id to guest_check_human) and human web UI deep-link (/machines/{id}); poll guest_check_human until approved.", wr("Request Human Takeover"), obj(&["machine", "reason"], &[
            ("machine", machine_prop()),
            ("reason", str_len(Some(1), Some(500), "Why human assistance or approval is needed (e.g. 'MFA prompt', 'CAPTCHA challenge').")),
            ("action_summary", str_len(None, Some(500), "Optional concise summary of the gated action awaiting human approval.")),
        ])),
        tool("guest_check_human", "Poll the status of a human-in-the-loop (HITL) approval request by approval_id ('pending', 'approved', 'denied', or 'expired').", ro("Check Human Approval"), obj(&["machine", "approval_id"], &[
            ("machine", machine_prop()),
            ("approval_id", str_p("Approval UUID returned by guest_request_human.")),
        ])),
        tool("guest_type_secret", "Inject an admin-managed vault/pack/runbook secret directly into the focused guest input field server-side (pausing .guac recording while typing) without ever exposing plaintext to the caller, LLM context, or audit logs.", wr("Type Managed Secret"), obj(&["machine", "secret_ref"], &[
            ("machine", machine_prop()),
            ("secret_ref", str_len(Some(1), None, "Logical secret reference (e.g. 'pack:<slug>/<key>' or 'runbook:<slug>/<key>').")),
            ("submit_enter", bool_def(false, "Press Enter after typing the secret (default: false).")),
            ("intent", intent_prop()),
        ])),
        tool("guest_recording_start", "Start a headless .guac console and trajectory recording for a running machine so subsequent agent actions are captured for replay and audit.", wr("Start Headless Recording"), machine_only()),
        tool("guest_recording_stop", "Stop an active headless .guac console recording on a machine.", id("Stop Headless Recording"), machine_only()),
    ]);

    defs
}
