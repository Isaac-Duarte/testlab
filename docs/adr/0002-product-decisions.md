# ADR-0002: Product decisions from the prototype review (2026-12-08)

Approved by the product owner ("do what you recommend").

1. **Quotas:** CPU/RAM count running machines only; disk counts all machines. Admins are exempt from quotas (admission control still applies).
2. **Visibility:** everyone can *see* every machine. Only the owner, users the owner shares with, and admins can *open the console* or *change* a machine.
3. **Expiry:** off by default. Reminder 1 day before expiry, then the machine is stopped and kept 7 days (restorable), then deleted with its snapshots.
4. **Bridged "Office LAN" network:** available, admin-only (puts test VMs on the real LAN).
5. **Agent support:** Windows (.msi) and Linux (.deb) first. ChromeOS, Fedora/RHEL (.rpm) and macOS (.pkg) are shown as "installer needed" until the owner supplies installers and steps.
6. **Registration code:** reveal is admin-only and every reveal is audit-logged. Real "where to find it" steps come from the owner.
7. **Docker FORWARD fix:** applied once by the installer via the libvirt network hook (persists across reboots); the app only checks it and shows the fix.
8. **Storage move:** a guided `labctl migrate-storage` command, not a UI button.
9. **Base images:** they can't be deleted while any machine (linked clone) uses them.
10. **Audit log:** shown in local time, with UTC on hover; kept for 1 year.
11. **Help contact:** "Ask an admin", with admin names listed automatically; an optional team channel goes in settings.
