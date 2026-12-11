# ADR-0004: Base images made from machines (WP-21)

**Context.** Base images ("goldens") were only built unattended from an installer ISO.
People want to set up a Windows machine their way (apps, settings, an endpoint agent
installed with deferred start / `ONLYSTARTONBOOT=1`) and create new machines from it.
*(Extended by [ADR-0007](0007-distributed-nodes-and-postgres.md) for distributed `lab-node` flattening + 64 MiB multipart upload, and [ADR-0008](0008-generic-software-packs.md) for generic `pre_image_generalize` hooks and `images.baked_packs_json`.)*
Windows must be generalized with sysprep for that, which changes the machine it runs on:
after `sysprep /generalize /oobe /shutdown` the next boot is a new Windows setup.

**Options.**

1. Sysprep the machine itself, keep the result as the image. Simple, but the machine is
   used up.
2. Sysprep a temporary copy (a new `tl-*` domain on an overlay of the machine's disk). The
   machine survives, but the copy has to *boot* before sysprep can run: an agent installed
   with ONLYSTARTONBOOT would start and register on that boot (exactly what the flag is
   meant to avoid), and the copy appears on the network with the machine's name. A copy
   of a running machine also isn't consistent without shutting the machine down first.
3. Sysprep the machine itself **under a safety snapshot**, flatten its disk, then go back
   to the snapshot.

**Decision: option 3.** The job (`JobKind::MakeImage`, `POST /api/machines/{id}/make-image`,
`labd/src/images/custom.rs`):

1. takes the internal snapshot `before-base-image` of the machine (with its memory if it is
   running; WP-02 internal snapshots include memory and NVRAM),
2. starts it if it was stopped and waits for the guest agent,
3. runs sysprep `/generalize /oobe /shutdown /mode:vm` with the same answer file a catalog
   golden build bakes in (`win-generalize-unattend.xml`; labd writes its current copy and the
   bootstrap script into the machine first, removes the machine's own first-boot leftovers and
   Store apps installed for one user only, and refuses while updates wait for a restart),
4. flattens the shut-down disk into `images/golden/custom-<id>.qcow2` with `qemu-img convert`
   (no backing file, no snapshots, uncompressed, read-only): independent of the catalog image
   the machine came from, which can then be deleted or rebuilt,
5. reverts to the snapshot (the machine is running again, exactly where it was, if it was
   running) and deletes it.

So the machine survives, a running machine with an ONLYSTARTONBOOT agent never boots, and
nothing new appears on the network. Costs: the machine is unavailable for the job (about
15 minutes; its console disconnects), and the snapshot temporarily needs the machine's memory
size on disk. A failure or cancel after step 1 reverts and deletes the snapshot too; if that
fails, the snapshot stays and the error says to go back to it. If labd stops mid-job, the
image row is marked failed at startup and the machine keeps the `before-base-image`
snapshot: going back to it restores the machine (a new attempt refuses until it is gone).
A cancel during step 4 takes effect once the copy finishes.

If the machine was **stopped** with an ONLYSTARTONBOOT agent it has to boot for sysprep, and
the agent starts then. The UI says so: make the image while the machine runs.

**Clones of a custom image** boot like clones of a catalog golden: their seed disc sets the
host name, local account and password, auto sign-in, SSH firewall rule and RDP. The image
already has the local account (`labadmin`); the clone specialize script (on every clone's seed
disc) now sets that account's password to the clone's own and drops it from the copied
answer file, so Windows Setup doesn't try to create it again. The user's profile, apps and
machine-wide settings come along. A clone gets at least the source machine's disk size. The
image remembers the agent profile/version if the agent was installed, and clones start with
the agent marked installed.

**Store apps (seen live, fixed in WP-24).** sysprep refuses any Store app package installed for a user but not provisioned for all users, and the Store's own updates of inbox apps count (on a fresh Win11 clone: Notepad, Calculator, Terminal, Photos, the Store, about 35 packages, within minutes of going online). WP-24 (PM decision) blocks automatic Store updates on every Testlab Windows machine: the machine policy `HKLM\SOFTWARE\Policies\Microsoft\WindowsStore` `AutoDownload` = 2 ("Turn off Automatic Download and Install of updates"; 4 would force them on), plus the Store's own per-machine setting `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsStore\WindowsUpdate` `AutoDownload` = 2 for editions that ignore the policy, and `CloudContent\DisableWindowsConsumerFeatures` = 1 (no suggested apps installed per user). The golden build sets them in its specialize pass (new goldens), and the clone specialize script on every clone's seed disc sets them again, so clones of goldens built earlier get them from their first boot without a rebuild. No per-machine switch; the docs say how to delete the values on one machine. The job keeps signing everyone out and removing any per-user Store package as a fallback (an app updated by hand, a machine created before WP-24); the source machine gets them back with the snapshot. Rejected: re-provisioning the updated packages (needs the package files). **Matching bug (found in WP-24 live).** The WP-21 check compared `Get-AppxProvisionedPackage` names with installed packages' full names. Provisioned bundles are named `..._neutral_~_...` and carry a bundle version (Calculator 2021.x for package 11.x, Terminal 3001.x for 1.x), so on a fresh Win11 clone 41 of the 43 packages it flagged were provisioned inbox apps, Notepad, Calculator and Terminal included; that is most of what WP-21 saw removed. The job now treats a package as provisioned when its full name is in `C:\ProgramData\Microsoft\Windows\AppxProvisioning.xml` (`Provisioned/Package/@FullName`) or its name and version match a provisioned package. On that clone, only StartExperiencesApp and WidgetsPlatformRuntime (Windows components) remain.

**Linux** is refused for now ("Linux machines can't become base images yet"). The same
snapshot-revert scheme would work with `cloud-init clean` + machine-id reset instead of
sysprep; left for later.

**Model.** A custom image is an `images` row with `kind = golden`, `custom = 1` and the
catalog OS it is based on as `catalog_id` (migration `0007_custom_images.sql`): name,
description, OS, creator, source machine (name kept if it is deleted), disk size, agent.
Catalog lookups (`find_image`) skip custom rows, so a custom image never replaces the catalog
image. `CreateMachineRequest::base_image_id` picks one. Permissions: the machine's owner or
an admin makes one; everyone can use it; its creator or an admin renames or deletes it
(`PATCH`/`DELETE /api/images/{id}`), and deleting is refused while machines are cloned from
it (ADR-0002 #9).

**Contract change (additive).** `Provider::flatten_disk` (default: unsupported; libvirt:
`qemu-img convert` of the domain's system disk), `JobKind::MakeImage`,
`Image::custom: Option<CustomImageInfo>`, `MakeImageRequest`/`MakeImageResponse`,
`UpdateImageRequest`, `CreateMachineRequest::base_image_id`,
`MachineAgent::starts_on_next_boot`.
