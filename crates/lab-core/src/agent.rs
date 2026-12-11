//! Shared guest-agent helper constants.

/// Actionable user-facing hint attached to guest-agent failures when QGA is unavailable.
pub const AGENT_HINT: &str = "Install the QEMU guest agent inside the VM (Windows: run \
    virtio-win-guest-tools.exe from the virtio-win ISO; Linux: install the \
    'qemu-guest-agent' package and enable its service), then try again.";
