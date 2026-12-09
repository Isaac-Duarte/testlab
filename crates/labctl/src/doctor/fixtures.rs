//! Fixture strings captured from real hosts, shared by the doctor unit tests.

/// `nvidia-smi -q` from an RTX A6000, driver 620 (serials/UUIDs removed).
pub(super) const NVIDIA_SMI_Q: &str = include_str!("../../fixtures/nvidia-smi-q-a6000.txt");

/// `tailscale status --json` (trimmed).
pub(super) const TAILSCALE_RUNNING: &str = r#"{
  "Version": "1.104.7",
  "TUN": true,
  "BackendState": "Running",
  "TailscaleIPs": ["100.72.124.41", "fd7a:115c:a1e0::3133:7c2a"],
  "Self": {"ID": "n1", "HostName": "tumbleweed", "DNSName": "tumbleweed.tail26e6c8.ts.net.", "Online": true},
  "Peer": {}
}"#;
