# Backlog

Status: ☐ todo · ◐ in progress · ☑ done (verified by PM on host)

| WP | Phase | Title | Owner | Status | Acceptance |
|---|---|---|---|---|---|
| WP-00 | 0 | Repo, workspace, lab-core contract, CI script, ADR-0001 | PM | ☑ | `./ci.sh` green; TS types generated |
| WP-01 | 0 | Design system artifact | design agent | ☑ | User approved 2026-12-08 |
| WP-01b | 0 | Key-screens prototype artifact + newcomer walkthrough | design agents | ☑ | User approves; walkthrough issues resolved |
| WP-02 | 1 | `lab-libvirt` provider (lifecycle, snapshots, consoles, guest agent exec/copy, import) | build agent | ☑ | Unit tests + `--ignored` integration tests on a throwaway domain; existing VMs listed read-only |
| WP-03 | 1 | `labd` core: axum API, SQLite migrations, Tailscale auth, provider registry, jobs + SSE, OpenAPI, SPA embedding | build agent | ☑ | API tests with a fake provider; `/api/openapi.json` served |
| WP-04 | 1 | `labctl doctor` + `labctl` API client | build agent | ☑ | Doctor reports correctly on this host with fix hints |
| WP-05 | 1 | Web UI: all screens (phase A + B merged: images setup, catalog wizard, Show login, console sign-in, a11y) | build agent | ☑ | Ubuntu end-to-end via UI on real guacd. Open: one real Win11 build+clone on production storage; free-space check before a golden build (backend) |
| WP-05b | 1 | API gaps from UI: catalog, settings, server-side clean snapshot, shared `can_act`, hostname, snapshot/job metadata, `PATCH /api/host` | build agent | ☑ | Merged; permission matrix tested; job-finish busy race fixed by PM |
| WP-06 | 1 | Guacamole tunnel (`lab-guac`) + console API + guacd deploy + dev console page | build agent | ☑ | Live VNC tunnel verified via real guacd 1.6.0. SPICE unsupported by guacd → templates should expose VNC. RDP awaits creds (WP-09). Follow-ups: reconnect on 515 during boot; inactivity timeout |
| WP-07 | 1 | Deploy: systemd unit, Caddy route, guacd compose, install.sh (incl. DOCKER-USER hook) | build agent | ☑ | Packaged + statically verified; awaiting user `sudo deploy/install.sh` (exposed via tailscale serve :7610) |
| WP-08 | 2 | ISO catalog + download manager (SHA256, progress) | build agent | ☑ | Catalog + downloads (SHA256, resume) + register local ISO; verified live |
| WP-09 | 2 | Unattended installs + golden images + linked clones | build agent | ☑ | Win11 golden 15 min unattended; clone → signed-in desktop ~8 min, RDP via guacd; Ubuntu Server clone SSH in ~22 s. Gaps: guest passwords plaintext (encrypt in WP-11), Secure Boot setup mode, images UI (WP-05 B) |
| WP-10 | 2 | Quotas + RAM admission control + capacity meter | | ☐ | |
| WP-11 | 3 | ControlUp agent profiles (encrypted) + Windows install/uninstall/check/logs; admin-editable help text (ADR-0002 #12); automatic vs guided install methods (#13) | build agent | ☑ | Merged; live on a Win11 clone with dummy tenant (installer exit 0, Agent Manager running, revert removes it). Real-tenant test passed 2026-12-08 (install, revert, uninstall of Manager + SIP Agent) (user installed via the UI on production; device appeared in the tenant after a restart, since it was installed with ONLYSTARTONBOOT). Start-on-first-boot status, Event Log (SIP Agent / ControlUp SIP Agent / Agent Manager + MsiInstaller) in Collect logs and base images from machines done in WP-21. Open: malformed custom command hangs to the 20-min timeout |
| WP-12 | 3 | Linux agent install; ChromeOS flow (with user) | | ☐ | |
| WP-13 | 4 | Selkies GPU desktop provider + virgl templates | | ☐ | glxinfo shows A6000 |
| WP-14 | 5 | macOS: lab-mac-agent + Tart provider | | ☐ | |
| WP-15 | 6 | Network profiles/shaping, scenarios, metrics, idle auto-stop | | ☐ | |
| WP-16 | all | Astro Starlight docs + in-app guided tour. Routes: Starlight is served under `/docs/` (labd serves it before the SPA fallback); `/help` stays the SPA's in-app Help page, which links into `/docs/` | | ☐ | Newcomer can finish quick-start unaided |
| WP-17 | all | Each labd only adopts its own machines: instance id in the DB, stamped into every domain; foreign domains never listed or touched; legacy domains claimed only if this DB created them; adopted ghost rows forgotten (ADR-0003) | build agent | ☑ | Fake-provider tests per class; two-instance `--ignored` libvirt test: neither sees nor can delete the other's `tl-test-*` domain |
| WP-18 | all | Storage locations: `library_dir`/`archive_dir` (+ `*_mount` for removable drives; unavailable when unmounted, never writes into an empty mountpoint), free-space checks before builds/downloads/clones/archives, per-location capacity in host API + UI, doctor storage checks, archive/restore machines (+ golden backups, CLI), `migrate-storage` (offline, as root), install.sh ReadWritePaths from config; live tests use `LAB_TEST_ROOT` (default `/srv/controlup/test-scratch`, production refused). Docs: docs/storage.md | build agent | ☑ | Fake-provider + fake-fs tests; `--ignored` libvirt test: `tl-test-*` linked clone → archive → restore → migrate data_dir between scratch dirs, `qemu-img check` + define. Open: Friday USB drive (user), PM verification |
| WP-20 | all | Browser tests: labd E2E fake mode (`--features e2e`, `labd-e2e` binary, loopback only: fake VMs, JSON fixtures, test identity header/cookie, `POST /__test/reset`), Playwright suite in web/e2e (Chromium, headless, deterministic), `./ci.sh` e2e step (`--no-e2e` / `CI_SKIP_E2E=1`). 20a: harness + wizard, machine page, member vs admin, signed out, help-text layout. 20b: more flows, golden screenshots, axe checks. Docs: web/e2e/README.md | build agent | ◐ | 20a: 20 tests, ~18 s; default build checked for fake-mode markers (ci.sh) and refuses the header (`tests::no_backdoor`). 20b (screens): 32 golden screenshots (16 screens × desktop/phone, zero tolerance, varying text normalised), axe WCAG 2.1 A/AA on them in both themes (0 violations), `long-values` fixture with measured layout checks; 5 runs in a row identical. Open: 20b flows |
| WP-21 | 3 | Base image from a machine (Windows): safety snapshot, sysprep with the golden's answer file, flatten to an independent qcow2, revert (ADR-0004); custom images (migration 0007) listed with the catalog, usable in New machine, owner/admin makes, everyone uses, creator/admin renames/deletes (refused while used); `labctl make-image`; Agent tab: "Starts on the next restart" + Restart, Start on first boot explained with Make base image link, Event Log in Collect logs | build agent | ◐ | Fake-provider API tests (job, permissions, refusals, failure + cancel put the machine back, agent carried to clones); e2e `base-images.spec.ts` + 3 screens. Live: see the WP-21 report. Open: Linux (cloud-init clean); custom images when the catalog golden is missing (wizard hides them); cancel during the copy step finishes the copy first; a labd restart mid-job leaves the `before-base-image` snapshot to revert by hand; PM verification |

## Order of work (PM, 2026-12-08)
1. Running: WP-20b (browser tests: flows; screenshots + axe). WP-21 (base image from a machine + agent tab fixes) awaiting PM verification.
2. WP-10 rest: RAM admission control + capacity meter, idle auto-stop (RAM is the host's real limit).
3. WP-12: Linux agent install + Ubuntu Desktop image (with GPU-accelerated console where possible).
4. Windows catalog: Windows 10, Server 2022/2025; Secure Boot keys; msiexec hang on a malformed custom command.
5. WP-15 subset for agent testing: network profiles (offline, isolated, slow/lossy), bulk create.
6. WP-16 docs + first-login tour; newcomer walkthrough by a design agent.
7. WP-13 GPU desktops (Selkies), then WP-14 macOS (needs a Mac: hardware decision for the user).
Also: flaky `linked_clone_lifecycle_with_snapshots`; console inactivity; ChromeOS steps (with user); Friday: USB HDD (storage.md).

## Parked ideas (not planned)
- **ControlUp environment scenario** (AD domain + Monitor + Real-Time DX agents + Scoutbees hive), modelled on github.com/IsaiahDuarte/cu-lab (Hyper-V/AutomatedLab). User said 2026-12-08: not needed now; the team tests only the DEX agent. Would need a Windows Server base image and encrypted DEX API / Scoutbees keys.
