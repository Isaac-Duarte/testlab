# ADR-0003: Each labd only adopts its own machines (WP-17)

**Context.** Several labds share one libvirt host (`qemu:///system`): production (systemd
`labd`) and the dev instances build agents run. Before WP-17 a domain counted as "managed"
if it had Testlab metadata or the `tl-` name prefix, so production's reconciler adopted a dev
agent's clones (they showed up in the portal, then vanished when the agent deleted them), and
either labd could start, stop or delete the other's VMs.

**Decision.**

1. **Instance id.** Each labd has a random UUID, created on first start and kept in its
   database (`labd_instance` table, migration `0005_instance.sql`, `db::instance_id`). It is
   logged at startup and returned by `GET /api/health` as `instance_id`.
2. **Stamp.** Every domain labd defines (machines and golden-image build VMs; they all go
   through `LibvirtProvider::create`) carries it: `<testlab:machine ... instance='<uuid>'/>`.
   `LibvirtConfig::instance_id` is required; `connect` refuses an empty one.
3. **Classes** (`lab_libvirt::guard::classify`):

   | Class | How recognised | Listed | Allowed |
   |---|---|---|---|
   | ours | metadata `instance` = ours | yes (`Ownership::Ours`) | everything |
   | foreign | metadata `instance` = another id | **no** | **nothing** (every call refused, reads included) |
   | legacy | Testlab metadata without `instance`, or just the `tl-` prefix | yes (`Ownership::Legacy`) | read only, until claimed |
   | pre-existing | neither | yes (`Ownership::Unmanaged`) | read and use if imported; never delete |

   `guard::ensure_access` enforces this in every per-domain provider call (`Read`: state,
   snapshots, IP; `Use`: lifecycle, snapshots, consoles, guest agent; `Destroy`: delete,
   `send_key`, which also keeps the old name-prefix check before any libvirt call).
4. **Legacy → ours** only through `Provider::claim` (new trait method, default no-op), which
   `virDomainSetMetadata`s our instance id into the Testlab element (other attributes kept;
   persistent + live definition). The reconciler claims a legacy domain **only if this labd's
   database has a row for it that labd created**. A row the reconciler adopted (`imported`, or
   `os_variant = "imported"` = re-adopted Testlab machine) does not count: those are exactly the
   ghost rows the bug created. Unclaimed legacy domains are ignored like foreign ones. A revert
   to a snapshot older than the claim brings back an un-stamped definition; `revert` re-stamps
   it (and the reconciler would claim it again anyway).
5. **Ghost rows.** When an *adopted* row's machine is missing from the listing (gone, foreign,
   or legacy-but-not-ours), the reconciler removes the row (`machine.forget` audit entry,
   `MachineDeleted` event). Rows labd created itself are never removed this way: they are
   marked `unknown` as before. Golden-build cleanup after a restart only deletes our own
   running build VMs.

**Upgrading production.** On first start the new labd creates its instance id. Its existing
machines are legacy domains with rows it created, so the first reconcile pass (right at
startup) claims each one (`machine.claim` audit) and they keep working. Rows it adopted from
dev instances by mistake are removed on the same pass, whether or not the dev VM still exists;
the dev VMs themselves are not touched. Dev instances upgraded the same way claim their own
legacy clones; a legacy clone nobody's database created stays unclaimed and invisible to
every labd (delete it with `virsh` if it is junk).

**Trade-offs.** A Testlab machine that production had *re-adopted* after a database reset
(before WP-17) is indistinguishable from a dev clone it adopted, so it is forgotten too; the
VM stays on the host. Pre-existing VMs imported with `import_existing_vms` whose VM is
removed now lose their row instead of showing `unknown`. Anything stamped is tied to its
labd's database: restoring a database backup keeps the id; starting from an empty database
creates a new id, and the old machines become foreign to it.

**Contract change (additive).** `lab_core::Ownership`, `DiscoveredMachine::ownership`
(`managed` kept, = ours or legacy), `Provider::claim` (default `Ok(())`),
`Health::instance_id: Option<String>`.
