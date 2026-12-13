//! VM lifecycle and job cancellation MCP tool definitions.

use serde_json::{Value, json};

use super::{machine_prop, timeout_prop, wait_prop};
use crate::protocol::{ToolAnnotations, ToolDefinition};

fn packs_prop() -> Value {
    json!({
        "type": "array",
        "description": "Optional ordered list of software packs to install automatically after initial setup.",
        "items": {
            "type": "object",
            "required": ["pack"],
            "properties": {
                "pack": {
                    "type": "string",
                    "description": "Software pack slug, name, or UUID."
                },
                "profile": {
                    "type": "string",
                    "description": "Optional pack profile name, UUID, or prefix."
                },
                "options": {
                    "type": "object",
                    "description": "Optional install-time option overrides."
                }
            },
            "additionalProperties": false
        }
    })
}

fn network_condition_prop(description: &str) -> Value {
    json!({
        "description": description,
        "oneOf": [
            { "type": "string" },
            {
                "type": "object",
                "required": ["mode"],
                "properties": {
                    "mode": { "type": "string", "enum": ["normal", "offline", "isolated", "slow"] },
                    "group": { "type": "string" },
                    "preset": { "type": "string" },
                    "shaping": {
                        "type": "object",
                        "required": ["delay_ms"],
                        "properties": {
                            "delay_ms": { "type": "integer", "minimum": 0 },
                            "jitter_ms": { "type": "integer", "minimum": 0 },
                            "loss_pct": { "type": "number", "minimum": 0 },
                            "rate_kbit": { "type": "integer", "minimum": 1 }
                        },
                        "additionalProperties": false
                    }
                },
                "additionalProperties": false
            }
        ]
    })
}

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "create_machine",
            description: "Create a new VM from an OS catalog entry, custom base image, or installer ISO. Respects the configured machine prefix when set.",
            input_schema: json!({
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Machine name (letters, digits, '.', '_', '-'; max 48 chars). Must start with the configured prefix if set."
                    },
                    "os_variant": {
                        "type": "string",
                        "description": "OS catalog id (e.g. 'ubuntu-24.04-server', 'win11-24h2'). Required unless base_image_id or iso_image_id is provided."
                    },
                    "os": {
                        "type": "string",
                        "enum": ["linux", "windows"],
                        "description": "Optional OS family ('linux' or 'windows'). Used when booting from an ISO without an OS family or overriding the ISO's OS family."
                    },
                    "base_image_id": {
                        "type": "string",
                        "description": "Optional custom base image name, UUID, or unique id prefix to clone instead of the catalog image. Mutually exclusive with iso_image_id."
                    },
                    "iso_image_id": {
                        "type": "string",
                        "description": "Optional ready ISO image name, UUID, or unique id prefix to boot a blank disk for interactive console installation. Mutually exclusive with base_image_id."
                    },
                    "disk_bus": {
                        "type": "string",
                        "enum": ["virtio", "sata"],
                        "description": "Primary system disk controller bus ('virtio' or 'sata'). Omit for OS/mode default ('sata' for Windows ISO boot, 'virtio' otherwise)."
                    },
                    "secure_boot": {
                        "type": "boolean",
                        "description": "UEFI Secure Boot override. Omit for OS default (true for Windows, false for Linux)."
                    },
                    "tpm": {
                        "type": "boolean",
                        "description": "Emulated TPM 2.0 override. Omit for OS default (true for Windows, false for Linux)."
                    },
                    "attach_virtio_win": {
                        "type": "boolean",
                        "description": "When booting from iso_image_id, also attach the virtio-win driver ISO as a second optical drive (default: true for Windows when ready, false for Linux)."
                    },
                    "size": {
                        "type": "string",
                        "enum": ["small", "medium", "large", "custom"],
                        "description": "Size preset ('small', 'medium', 'large', or 'custom'). When omitted, automatically picks the smallest preset that satisfies the OS minimum (e.g. 'small' for Ubuntu Server/Windows, 'medium' for Ubuntu Desktop)."
                    },
                    "vcpus": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Custom vCPU count (requires memory_mib and disk_gib)."
                    },
                    "memory_mib": {
                        "type": "integer",
                        "minimum": 512,
                        "description": "Custom memory in MiB (requires vcpus and disk_gib)."
                    },
                    "disk_gib": {
                        "type": "integer",
                        "minimum": 8,
                        "description": "Custom disk size in GiB (requires vcpus and memory_mib)."
                    },
                    "packs": packs_prop(),
                    "take_clean_snapshot": {
                        "type": "boolean",
                        "default": true,
                        "description": "Take a 'clean' snapshot once initial setup finishes (default: true)."
                    },
                    "expires_in_days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 365,
                        "description": "Auto-delete the machine after this many days (1-365)."
                    },
                    "node_id": {
                        "type": "string",
                        "description": "Optional target compute node id to pin placement to (see list_nodes). Omit for automatic scheduling."
                    },
                    "node_labels": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional required compute node labels (e.g. ['gpu', 'region=us-east']); scheduler restricts placement to nodes carrying every listed label."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional machine tags (up to 16 lowercase labels using [a-z0-9._-], e.g. 'qa-env')."
                    },
                    "group_id": {
                        "type": "string",
                        "description": "Optional project/team group UUID to associate the machine with."
                    },
                    "visibility": {
                        "type": "string",
                        "enum": ["private", "group", "everyone"],
                        "description": "Machine visibility ('private' by default, 'group' to share with group_id members, or 'everyone')."
                    },
                    "network_condition": network_condition_prop(
                        "Optional initial network condition applied after setup: either a mode/preset string ('normal', 'offline', 'isolated', 'slow_wan', etc.) or a NetworkCondition object.",
                    ),
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Create Machine"),
        },
        ToolDefinition {
            name: "create_machines",
            description: "Create a batch of 2-10 machines with identical OS, size, software packs, and network choices (named <name>-1 through <name>-<count>). Quota and host RAM are checked up front for all machines.",
            input_schema: json!({
                "type": "object",
                "required": ["name", "count"],
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Base machine name; machines are created as <name>-1 through <name>-<count>. Must start with --prefix if configured."
                    },
                    "count": {
                        "type": "integer",
                        "minimum": 2,
                        "maximum": 10,
                        "description": "Number of machines to create (2-10)."
                    },
                    "os_variant": {
                        "type": "string",
                        "description": "Catalog OS id (e.g. 'ubuntu-24.04-server', 'win11-24h2'). Optional when base_image_id or iso_image_id is provided."
                    },
                    "os": {
                        "type": "string",
                        "enum": ["linux", "windows"],
                        "description": "Optional OS family ('linux' or 'windows'). Used when booting from an ISO without an OS family or overriding the ISO's OS family."
                    },
                    "base_image_id": {
                        "type": "string",
                        "description": "Custom base image UUID, prefix, or name to clone instead of the catalog image. Mutually exclusive with iso_image_id."
                    },
                    "iso_image_id": {
                        "type": "string",
                        "description": "Ready ISO image name, UUID, or unique id prefix to boot a blank disk for interactive console installation. Mutually exclusive with base_image_id."
                    },
                    "disk_bus": {
                        "type": "string",
                        "enum": ["virtio", "sata"],
                        "description": "Primary system disk controller bus ('virtio' or 'sata'). Omit for OS/mode default ('sata' for Windows ISO boot, 'virtio' otherwise)."
                    },
                    "secure_boot": {
                        "type": "boolean",
                        "description": "UEFI Secure Boot override. Omit for OS default (true for Windows, false for Linux)."
                    },
                    "tpm": {
                        "type": "boolean",
                        "description": "Emulated TPM 2.0 override. Omit for OS default (true for Windows, false for Linux)."
                    },
                    "attach_virtio_win": {
                        "type": "boolean",
                        "description": "When booting from iso_image_id, also attach the virtio-win driver ISO as a second optical drive (default: true for Windows when ready, false for Linux)."
                    },
                    "size": {
                        "type": "string",
                        "enum": ["small", "medium", "large", "custom"],
                        "description": "Size preset ('small', 'medium', 'large', or 'custom'). Defaults to the smallest preset fitting the OS."
                    },
                    "vcpus": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Custom vCPU count (requires memory_mib and disk_gib)."
                    },
                    "memory_mib": {
                        "type": "integer",
                        "minimum": 512,
                        "description": "Custom memory in MiB (requires vcpus and disk_gib)."
                    },
                    "disk_gib": {
                        "type": "integer",
                        "minimum": 8,
                        "description": "Custom disk size in GiB (requires vcpus and memory_mib)."
                    },
                    "packs": packs_prop(),
                    "take_clean_snapshot": {
                        "type": "boolean",
                        "default": true,
                        "description": "Take a 'clean' snapshot once initial setup finishes (default: true)."
                    },
                    "expires_in_days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 365,
                        "description": "Auto-delete the machines after this many days (1-365)."
                    },
                    "node_id": {
                        "type": "string",
                        "description": "Optional target compute node id to pin the entire batch to (see list_nodes). Omit to spread automatically across eligible nodes."
                    },
                    "node_labels": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional required compute node labels; scheduler restricts placement to nodes carrying every listed label."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional machine tags applied to every machine in the batch."
                    },
                    "group_id": {
                        "type": "string",
                        "description": "Optional project/team group UUID to associate the batch with."
                    },
                    "visibility": {
                        "type": "string",
                        "enum": ["private", "group", "everyone"],
                        "description": "Machine visibility ('private' by default, 'group' to share with group_id members, or 'everyone')."
                    },
                    "network_condition": network_condition_prop(
                        "Optional initial network condition applied after setup: either a mode/preset string or a NetworkCondition object.",
                    ),
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Create Machines Batch"),
        },
        ToolDefinition {
            name: "cancel_job",
            description: "Request cancellation of a queued or running background job (create, clone, build, pack install, etc.). Cancelling a machine create or clone job automatically cleans up the partly created machine.",
            input_schema: json!({
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Job UUID to cancel."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Cancel Job"),
        },
        ToolDefinition {
            name: "set_expiry",
            description: "Set or clear a machine's automatic deletion date (1-365 days from now, or never=true to keep indefinitely).",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "expires_in_days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 365,
                        "description": "Days from now until automatic deletion (1-365; mutually exclusive with never=true)."
                    },
                    "never": {
                        "type": "boolean",
                        "default": false,
                        "description": "Clear automatic deletion so the machine is kept until deleted manually."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Set Machine Expiry"),
        },
        ToolDefinition {
            name: "keep_running",
            description: "Toggle keep-running protection against idle auto-stop on a machine.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "keep_running"],
                "properties": {
                    "machine": machine_prop(),
                    "keep_running": {
                        "type": "boolean",
                        "description": "true to prevent idle auto-stop, false to re-enable normal idle auto-stop."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Set Keep Running"),
        },
        ToolDefinition {
            name: "rename_machine",
            description: "Rename a machine's display name in Testlab (owner or admin). Does not change the hypervisor backend handle or guest OS hostname, and works while running, stopped, hibernated, or archived.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "name"],
                "properties": {
                    "machine": machine_prop(),
                    "name": {
                        "type": "string",
                        "description": "New machine name (1-48 chars, [A-Za-z0-9._-], starting with a letter or digit; must match any token --prefix)."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Rename Machine"),
        },
        ToolDefinition {
            name: "start_machine",
            description: "Start a stopped machine or resume a hibernated machine, optionally waiting until the QEMU guest agent responds.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "wait_for_guest": {
                        "type": "boolean",
                        "default": false,
                        "description": "After the start job completes, also wait until the QEMU guest agent answers guest-ping (requires wait=true)."
                    },
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Start Machine"),
        },
        ToolDefinition {
            name: "stop_machine",
            description: "Shut down a running machine (graceful by default, or immediate power-off with force=true). On a hibernated machine, force=true discards the saved state.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "force": {
                        "type": "boolean",
                        "default": false,
                        "description": "Power off immediately instead of requesting a graceful OS shutdown (or discard saved hibernation state)."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Stop Machine"),
        },
        ToolDefinition {
            name: "hibernate_machine",
            description: "Hibernate a running machine (libvirt managedSave): saves memory state to disk and powers off the VM so it holds no RAM or vCPUs. Call start_machine later to resume where it left off, or stop_machine with force=true to discard the saved state.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Hibernate Machine"),
        },
        ToolDefinition {
            name: "restart_machine",
            description: "Reboot a running machine, optionally waiting for the guest agent to drop and come back after reboot.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "wait_for_guest": {
                        "type": "boolean",
                        "default": false,
                        "description": "After rebooting, wait for the QEMU guest agent to disconnect and respond again (requires wait=true)."
                    },
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Restart Machine"),
        },
        ToolDefinition {
            name: "resize_machine",
            description: "Change a machine's vCPU count, memory, and/or disk size (disk is grow-only). The machine must be stopped unless restart=true.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "size": {
                        "type": "string",
                        "enum": ["small", "medium", "large"],
                        "description": "Optional size preset ('small', 'medium', or 'large'). Preserves the machine's current disk size if the preset's disk is smaller. Individual vcpus/memory_mib/disk_gib fields override the preset."
                    },
                    "vcpus": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 64,
                        "description": "New virtual CPU count (1-64). Overrides size preset if both given."
                    },
                    "memory_mib": {
                        "type": "integer",
                        "minimum": 512,
                        "maximum": 262_144,
                        "description": "New memory allocation in MiB (512-262144). Overrides size preset if both given."
                    },
                    "disk_gib": {
                        "type": "integer",
                        "minimum": 8,
                        "description": "New virtual disk size in GiB (grow-only; shrinking is refused). Overrides size preset if both given."
                    },
                    "restart": {
                        "type": "boolean",
                        "default": false,
                        "description": "If the machine is running, stop it first, apply the new size, and start it again (default: false)."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Resize Machine"),
        },
        ToolDefinition {
            name: "clone_machine",
            description: "Fork/clone an existing machine (running, stopped, or hibernated warm checkpoint) or one of its snapshots into a new independent copy-on-write machine.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "name"],
                "properties": {
                    "machine": machine_prop(),
                    "name": {
                        "type": "string",
                        "description": "Name for the new forked machine (1-48 chars, [A-Za-z0-9._-], starting with a letter or digit; must match any token --prefix)."
                    },
                    "snapshot": {
                        "type": "string",
                        "description": "Optional snapshot name on the source machine to fork from. Omit to fork its current state."
                    },
                    "from_snapshot": {
                        "type": "string",
                        "description": "Optional alias for snapshot used by checkpoint-oriented CUA callers (snapshot takes precedence if both are provided)."
                    },
                    "warm_checkpoint": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, request cloning a hibernated checkpoint. On libvirt/KVM, saved RAM state is not cloned so the child clones disk state and cold-boots cleanly with a job warning."
                    },
                    "start": {
                        "type": "boolean",
                        "default": false,
                        "description": "Start the forked machine automatically once disk cloning finishes (default: false)."
                    },
                    "notes": {
                        "type": "string",
                        "description": "Optional notes for the forked machine."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Clone Machine"),
        },
        ToolDefinition {
            name: "move_machine",
            description: "Move a machine to another compatible online compute node by exporting its disks through central storage and restoring them on the target node.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "target_node_id"],
                "properties": {
                    "machine": machine_prop(),
                    "target_node_id": {
                        "type": "string",
                        "description": "Destination compute node id (see list_nodes)."
                    },
                    "keep_running": {
                        "type": "boolean",
                        "description": "Whether to start the machine on the destination node once the move completes. Omit to preserve its current running state."
                    },
                    "force_break_isolated": {
                        "type": "boolean",
                        "description": "Confirm moving a machine out of a node-local isolated network even when sibling VMs remain on the source node."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Move Machine"),
        },
        ToolDefinition {
            name: "attach_media",
            description: "Insert or swap a ready ISO image into a machine's virtual optical drive (running or stopped).",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "image"],
                "properties": {
                    "machine": machine_prop(),
                    "image": {
                        "type": "string",
                        "description": "Ready ISO image name, UUID, or unique UUID prefix (see list_images)."
                    },
                    "target_dev": {
                        "type": "string",
                        "description": "Optional optical drive target device (e.g. 'sda', 'sdb'). Omit to use the primary optical drive slot."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Attach Media"),
        },
        ToolDefinition {
            name: "eject_media",
            description: "Eject an inserted ISO image from a machine's virtual optical drive (running or stopped).",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "target_dev": {
                        "type": "string",
                        "description": "Optional optical drive target device (e.g. 'sda', 'sdb'). Omit to eject the first occupied optical drive."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Eject Media"),
        },
        ToolDefinition {
            name: "delete_machine",
            description: "Permanently delete a machine along with its disks and snapshots.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::destructive("Delete Machine"),
        },
    ]
}
