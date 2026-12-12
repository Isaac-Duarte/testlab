mod common;

use lab_core::{
    CloneSpec, CreateSpec, LabError, MachineState, OsFamily, Ownership, Provider, Resources,
};

use common::{spawn_connected_pair, spawn_connected_pair_with_suspendable};

fn make_spec(name: &str) -> CreateSpec {
    CreateSpec {
        backend_name: name.into(),
        os: OsFamily::MacOs,
        os_variant: "macos-26".into(),
        resources: Resources {
            vcpus: 4,
            memory_mib: 8192,
            disk_gib: 50,
        },
        base_image: Some("ghcr.io/cirruslabs/macos-tahoe-base:latest".into()),
        install_media: Vec::new(),
        network: "shared".into(),
    }
}

#[tokio::test]
async fn clone_from_stopped_vm_and_offline_snapshot_over_ws_tunnel() {
    let harness = spawn_connected_pair(1).await;
    assert!(harness.hub.is_online());
    let p = &harness.provider;
    let noop = |_: f32| {};

    let src = p.create(&make_spec("tl-alice-src")).await.unwrap();
    assert!(harness.runner.checked_staging_dir(&src).is_ok());
    assert!(harness.cli.guest_file_bytes(&src, "/tmp/none").is_none());
    p.snapshot(&src, "clean", "golden state").await.unwrap();

    // Clone from stopped VM with custom resource overrides succeeds.
    let cloned = p
        .clone_machine(
            &CloneSpec {
                source_backend_ref: src.clone(),
                target_backend_name: "tl-alice-clone-stopped".into(),
                snapshot: None,
                resources: Some(Resources {
                    vcpus: 6,
                    memory_mib: 12_288,
                    disk_gib: 64,
                }),
                network: None,
            },
            &noop,
        )
        .await
        .unwrap();
    assert_eq!(cloned, "tl-alice-clone-stopped");
    let listed = p.list().await.unwrap();
    let entry = listed
        .iter()
        .find(|m| m.backend_ref == cloned)
        .expect("cloned VM listed");
    assert_eq!(entry.ownership, Ownership::Ours);
    assert_eq!(entry.resources.vcpus, 6);
    assert_eq!(entry.resources.memory_mib, 12_288);
    assert_eq!(entry.resources.disk_gib, 64);

    // Start the source VM: cloning without snapshot must be rejected with Conflict...
    p.start(&src).await.unwrap();
    let running_err = p
        .clone_machine(
            &CloneSpec {
                source_backend_ref: src.clone(),
                target_backend_name: "tl-alice-clone-fail".into(),
                snapshot: None,
                resources: None,
                network: None,
            },
            &noop,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(running_err, LabError::Conflict { .. }),
        "expected Conflict cloning running VM without snapshot, got {running_err:?}"
    );

    // ...while cloning from an offline APFS snapshot works even while the source VM is running!
    let from_snap = p
        .clone_machine(
            &CloneSpec {
                source_backend_ref: src.clone(),
                target_backend_name: "tl-alice-clone-snap".into(),
                snapshot: Some("clean".into()),
                resources: None,
                network: None,
            },
            &noop,
        )
        .await
        .unwrap();
    assert_eq!(from_snap, "tl-alice-clone-snap");
    assert_eq!(p.state(&from_snap).await.unwrap(), MachineState::Stopped);

    // Missing snapshot returns NotFound.
    let missing = p
        .clone_machine(
            &CloneSpec {
                source_backend_ref: src.clone(),
                target_backend_name: "tl-alice-clone-missing".into(),
                snapshot: Some("does-not-exist".into()),
                resources: None,
                network: None,
            },
            &noop,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(missing, LabError::NotFound { .. }),
        "expected NotFound for missing snapshot, got {missing:?}"
    );

    // Path traversal in source, target, or snapshot is rejected as Invalid.
    for (s, t, snap) in [
        ("../escape", "tl-ok", None),
        ("tl-alice-src", "../escape", None),
        ("tl-alice-src", "tl-ok", Some("../escape")),
    ] {
        let err = p
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: s.into(),
                    target_backend_name: t.into(),
                    snapshot: snap.map(str::to_owned),
                    resources: None,
                    network: None,
                },
                &noop,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, LabError::Invalid { .. }),
            "expected Invalid for ({s:?}, {t:?}, {snap:?}), got {err:?}"
        );
    }

    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();
}

#[tokio::test]
async fn hibernate_resume_discard_and_disabled_over_ws_tunnel() {
    let harness = spawn_connected_pair(1).await;
    let p = &harness.provider;

    let vm = p.create(&make_spec("tl-alice-hib")).await.unwrap();
    p.start(&vm).await.unwrap();
    assert_eq!(p.state(&vm).await.unwrap(), MachineState::Running);

    // Hibernate running VM -> Hibernated, clearing VNC console availability.
    p.hibernate(&vm).await.unwrap();
    assert_eq!(p.state(&vm).await.unwrap(), MachineState::Hibernated);
    assert!(p.consoles(&vm).await.unwrap().is_empty());

    // Resume via start -> Running again with VNC (and SSH when IP is available) reported.
    p.start(&vm).await.unwrap();
    assert_eq!(p.state(&vm).await.unwrap(), MachineState::Running);
    let consoles = p.consoles(&vm).await.unwrap();
    assert!(
        consoles
            .iter()
            .any(|c| c.protocol == lab_core::ConsoleProtocol::Vnc),
        "expected VNC console after resume, got {consoles:?}"
    );

    // Hibernate again, verify non-force stop returns Conflict, then discard_saved_state -> Stopped.
    p.hibernate(&vm).await.unwrap();
    assert_eq!(p.state(&vm).await.unwrap(), MachineState::Hibernated);
    let stop_err = p.stop(&vm, false).await.unwrap_err();
    assert!(
        matches!(stop_err, LabError::Conflict { .. }),
        "expected Conflict for non-force stop on hibernated VM, got {stop_err:?}"
    );
    p.discard_saved_state(&vm).await.unwrap();
    assert_eq!(p.state(&vm).await.unwrap(), MachineState::Stopped);

    // Also verify stop(force=true) transitions Hibernated -> Stopped.
    p.start(&vm).await.unwrap();
    p.hibernate(&vm).await.unwrap();
    p.stop(&vm, true).await.unwrap();
    assert_eq!(p.state(&vm).await.unwrap(), MachineState::Stopped);

    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();

    // Node with suspendable = false returns LabError::Unsupported with a clear hint.
    let disabled = spawn_connected_pair_with_suspendable(1, false).await;
    let dp = &disabled.provider;
    let vm2 = dp.create(&make_spec("tl-alice-nosuspend")).await.unwrap();
    dp.start(&vm2).await.unwrap();
    let err = dp.hibernate(&vm2).await.unwrap_err();
    assert!(
        matches!(err, LabError::Unsupported { .. }),
        "expected Unsupported when suspendable=false, got {err:?}"
    );
    assert!(
        err.hint().is_some_and(|h| h.contains("suspendable = true")),
        "expected hint mentioning suspendable = true, got {:?}",
        err.hint()
    );

    disabled.client_shutdown.cancel();
    disabled.server_shutdown.cancel();
}

#[cfg(unix)]
mod real_runner {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use lab_core::{CloneSpec, MachineState, Resources};
    use lab_tart::RpcErrorCode;
    use lab_tart::node::RealTartRunner;
    use tempfile::TempDir;

    use crate::common;

    /// Build a stateful fake `tart` shell script backed by `$TART_HOME/vms/<name>/` files so
    /// we can test `RealTartRunner`'s exact CLI invocations, child process supervision, and
    /// `state.vzvmsave` handling deterministically on Linux.
    async fn write_fake_tart(root: &Path, tart_home: &Path, log_path: &Path) -> std::path::PathBuf {
        let script_path = root.join("fake-tart.sh");
        let script = format!(
            r#"#!/bin/sh
set -eu
TART_HOME="{tart_home}"
LOG="{log}"
printf '%s\n' "$*" >> "$LOG"
cmd="${{1:-}}"
shift || true

vm_dir() {{
    printf '%s/vms/%s' "$TART_HOME" "$1"
}}

case "$cmd" in
    get)
        name="$1"
        dir="$(vm_dir "$name")"
        if [ ! -d "$dir" ]; then
            echo "VM $name does not exist" >&2
            exit 1
        fi
        cpu="$(cat "$dir/cpu" 2>/dev/null || echo 4)"
        mem="$(cat "$dir/mem" 2>/dev/null || echo 8192)"
        disk="$(cat "$dir/disk" 2>/dev/null || echo 50)"
        if [ -f "$dir/running.pid" ] && kill -0 "$(cat "$dir/running.pid")" 2>/dev/null; then
            state="running"
            running="true"
        elif [ -f "$dir/state.vzvmsave" ]; then
            state="suspended"
            running="false"
        else
            state="stopped"
            running="false"
        fi
        printf '{{"CPU":%s,"Memory":%s,"Disk":%s,"Size":"19.000","Display":"1440x900","Running":%s,"State":"%s","OS":"macos"}}\n' \
            "$cpu" "$mem" "$disk" "$running" "$state"
        ;;
    list)
        printf '['
        first=1
        if [ -d "$TART_HOME/vms" ]; then
            for dir in "$TART_HOME/vms"/*; do
                [ -d "$dir" ] || continue
                name="$(basename "$dir")"
                if [ -f "$dir/running.pid" ] && kill -0 "$(cat "$dir/running.pid")" 2>/dev/null; then
                    state="running"; running="true"
                elif [ -f "$dir/state.vzvmsave" ]; then
                    state="suspended"; running="false"
                else
                    state="stopped"; running="false"
                fi
                if [ "$first" -eq 0 ]; then printf ','; fi
                first=0
                printf '{{"Source":"local","Name":"%s","Disk":50,"Size":19,"State":"%s","Running":%s}}' \
                    "$name" "$state" "$running"
            done
        fi
        printf ']\n'
        ;;
    clone)
        src="$1"
        dst="$2"
        src_dir="$(vm_dir "$src")"
        dst_dir="$(vm_dir "$dst")"
        if [ ! -d "$src_dir" ]; then
            echo "VM $src does not exist" >&2
            exit 1
        fi
        if [ -d "$dst_dir" ]; then
            echo "VM $dst already exists" >&2
            exit 1
        fi
        mkdir -p "$dst_dir"
        cp -R "$src_dir"/. "$dst_dir"/
        rm -f "$dst_dir/running.pid" "$dst_dir/state.vzvmsave"
        ;;
    set)
        name="$1"
        shift
        dir="$(vm_dir "$name")"
        while [ $# -gt 0 ]; do
            case "$1" in
                --cpu) echo "$2" > "$dir/cpu"; shift 2 ;;
                --memory) echo "$2" > "$dir/mem"; shift 2 ;;
                --disk-size) echo "$2" > "$dir/disk"; shift 2 ;;
                --display) shift 2 ;;
                --random-mac) seq_num="$(wc -l < "$LOG" | tr -d ' ')"; printf '02:aa:bb:00:%02x:%02x\n' "$((seq_num % 256))" "$(($$ % 256))" > "$dir/mac"; shift ;;
                *) shift ;;
            esac
        done
        ;;
    delete)
        name="$1"
        rm -rf "$(vm_dir "$name")"
        ;;
    run)
        # Last positional argument is VM name.
        name=""
        for arg in "$@"; do
            name="$arg"
        done
        dir="$(vm_dir "$name")"
        if [ ! -d "$dir" ]; then
            echo "VM $name does not exist" >&2
            exit 1
        fi
        rm -f "$dir/state.vzvmsave"
        echo "$$" > "$dir/running.pid"
        trap 'rm -f "$dir/running.pid"; exit 0' TERM INT USR1
        echo "VNC server is running at vnc://:test-pass@127.0.0.1:59444"
        while [ -f "$dir/running.pid" ]; do
            sleep 0.05
        done
        ;;
    suspend)
        name="$1"
        dir="$(vm_dir "$name")"
        if [ ! -f "$dir/running.pid" ]; then
            echo "VM $name is not running" >&2
            exit 1
        fi
        pid="$(cat "$dir/running.pid")"
        printf 'saved-ram-bytes' > "$dir/state.vzvmsave"
        rm -f "$dir/running.pid"
        kill -TERM "$pid" 2>/dev/null || true
        ;;
    stop)
        name=""
        for arg in "$@"; do
            name="$arg"
        done
        dir="$(vm_dir "$name")"
        if [ -f "$dir/running.pid" ]; then
            pid="$(cat "$dir/running.pid")"
            rm -f "$dir/running.pid"
            kill -TERM "$pid" 2>/dev/null || true
        fi
        ;;
    *)
        echo "unknown fake tart subcommand: $cmd" >&2
        exit 2
        ;;
esac
"#,
            tart_home = tart_home.display(),
            log = log_path.display(),
        );
        tokio::fs::write(&script_path, script).await.unwrap();
        tokio::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();
        script_path
    }

    async fn seed_vm(tart_home: &Path, name: &str) {
        let dir = tart_home.join("vms").join(name);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("cpu"), "4").await.unwrap();
        tokio::fs::write(dir.join("mem"), "8192").await.unwrap();
        tokio::fs::write(dir.join("disk"), "50").await.unwrap();
        tokio::fs::write(dir.join("mac"), "02:00:00:00:00:01\n")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn real_runner_clone_stopped_snapshot_resources_and_validation() {
        let tmp = TempDir::new().unwrap();
        let tart_home = tmp.path().join("tart-home");
        let log_path = tmp.path().join("tart.log");
        let fake_tart = write_fake_tart(tmp.path(), &tart_home, &log_path).await;
        seed_vm(&tart_home, "tl-alice-src").await;

        let mut cfg = common::test_node_config(2);
        cfg.tart_bin = fake_tart.display().to_string();
        cfg.data_dir = tmp.path().join("data");
        tokio::fs::create_dir_all(cfg.data_dir.join("meta"))
            .await
            .unwrap();
        tokio::fs::write(
            cfg.data_dir.join("meta").join("tl-alice-src.json"),
            r#"{"instance_id":"inst-1","oci_image":null,"created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .await
        .unwrap();
        let runner = RealTartRunner::new(&cfg).with_tart_home(tart_home.clone());

        // Take an offline snapshot while stopped.
        runner
            .snapshot("tl-alice-src", "clean", "before edits")
            .await
            .unwrap();

        // Clone from stopped source with resource overrides writes target + ownership sidecar.
        let dst = runner
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: "tl-alice-src".into(),
                    target_backend_name: "tl-alice-dst".into(),
                    snapshot: None,
                    resources: Some(Resources {
                        vcpus: 6,
                        memory_mib: 12_288,
                        disk_gib: 64,
                    }),
                    network: None,
                },
                "inst-1",
            )
            .await
            .unwrap();
        assert_eq!(dst, "tl-alice-dst");
        let meta_text =
            tokio::fs::read_to_string(cfg.data_dir.join("meta").join("tl-alice-dst.json"))
                .await
                .unwrap();
        assert!(meta_text.contains("\"instance_id\": \"inst-1\""));
        assert_eq!(
            tokio::fs::read_to_string(tart_home.join("vms/tl-alice-dst/cpu"))
                .await
                .unwrap()
                .trim(),
            "6"
        );
        assert_eq!(
            tokio::fs::read_to_string(tart_home.join("vms/tl-alice-dst/disk"))
                .await
                .unwrap()
                .trim(),
            "64"
        );

        // Start source VM: cloning without snapshot fails with Conflict.
        runner.start("tl-alice-src", 2).await.unwrap();
        let err = runner
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: "tl-alice-src".into(),
                    target_backend_name: "tl-alice-bad".into(),
                    snapshot: None,
                    resources: None,
                    network: None,
                },
                "inst-1",
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Conflict);
        assert!(
            err.hint
                .as_deref()
                .is_some_and(|h| h.contains("offline snapshot"))
        );

        // Cloning from the offline snapshot succeeds even while source VM is running.
        let from_snap = runner
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: "tl-alice-src".into(),
                    target_backend_name: "tl-alice-snap-clone".into(),
                    snapshot: Some("clean".into()),
                    resources: None,
                    network: None,
                },
                "inst-1",
            )
            .await
            .unwrap();
        assert_eq!(from_snap, "tl-alice-snap-clone");
        assert!(tart_home.join("vms/tl-alice-snap-clone").is_dir());

        // Missing snapshot returns NotFound.
        let missing = runner
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: "tl-alice-src".into(),
                    target_backend_name: "tl-alice-nope".into(),
                    snapshot: Some("missing".into()),
                    resources: None,
                    network: None,
                },
                "inst-1",
            )
            .await
            .unwrap_err();
        assert_eq!(missing.code, RpcErrorCode::NotFound);

        // Path traversal rejected.
        for (src, tgt, snap) in [
            ("../src", "ok", None),
            ("tl-alice-src", "../dst", None),
            ("tl-alice-src", "ok", Some("../snap")),
        ] {
            let e = runner
                .clone_machine(
                    &CloneSpec {
                        source_backend_ref: src.into(),
                        target_backend_name: tgt.into(),
                        snapshot: snap.map(str::to_owned),
                        resources: None,
                        network: None,
                    },
                    "inst-1",
                )
                .await
                .unwrap_err();
            assert_eq!(e.code, RpcErrorCode::Invalid);
        }

        runner.stop("tl-alice-src", true, 5).await.unwrap();
    }

    #[tokio::test]
    async fn real_runner_hibernate_resume_discard_and_suspendable_flag() {
        let tmp = TempDir::new().unwrap();
        let tart_home = tmp.path().join("tart-home");
        let log_path = tmp.path().join("tart.log");
        let fake_tart = write_fake_tart(tmp.path(), &tart_home, &log_path).await;
        seed_vm(&tart_home, "tl-alice-hib").await;

        let mut cfg = common::test_node_config(2);
        cfg.tart_bin = fake_tart.display().to_string();
        cfg.data_dir = tmp.path().join("data");
        cfg.suspendable = true;
        tokio::fs::create_dir_all(cfg.data_dir.join("meta"))
            .await
            .unwrap();
        tokio::fs::write(
            cfg.data_dir.join("meta").join("tl-alice-hib.json"),
            r#"{"instance_id":"inst-1","oci_image":null,"created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .await
        .unwrap();
        let runner = RealTartRunner::new(&cfg).with_tart_home(tart_home.clone());

        // Start with suspendable=true passes `--suspendable`.
        runner.start("tl-alice-hib", 2).await.unwrap();
        assert_eq!(
            runner.state("tl-alice-hib").await.unwrap(),
            MachineState::Running
        );
        assert!(runner.console_info("tl-alice-hib").unwrap().available);
        let log = tokio::fs::read_to_string(&log_path).await.unwrap();
        assert!(
            log.lines()
                .any(|l| l.starts_with("run ") && l.contains("--suspendable")),
            "expected --suspendable in `tart run` args, got:\n{log}"
        );

        // Hibernate runs `tart suspend`, clears VNC runtime, waits for child exit, state -> Hibernated.
        runner.hibernate("tl-alice-hib").await.unwrap();
        assert_eq!(
            runner.state("tl-alice-hib").await.unwrap(),
            MachineState::Hibernated
        );
        assert!(!runner.console_info("tl-alice-hib").unwrap().available);
        let save_file = tart_home.join("vms/tl-alice-hib/state.vzvmsave");
        assert!(save_file.exists());

        // Cloning a hibernated VM without snapshot returns Conflict.
        let hib_clone = runner
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: "tl-alice-hib".into(),
                    target_backend_name: "tl-alice-hib-copy".into(),
                    snapshot: None,
                    resources: None,
                    network: None,
                },
                "inst-1",
            )
            .await
            .unwrap_err();
        assert_eq!(hib_clone.code, RpcErrorCode::Conflict);

        // Resume via start brings it back to Running and consumes state.vzvmsave.
        runner.start("tl-alice-hib", 2).await.unwrap();
        assert_eq!(
            runner.state("tl-alice-hib").await.unwrap(),
            MachineState::Running
        );
        assert!(!save_file.exists());

        // Hibernate again; non-force stop returns Conflict; force stop removes state.vzvmsave -> Stopped.
        runner.hibernate("tl-alice-hib").await.unwrap();
        assert!(save_file.exists());
        let non_force = runner.stop("tl-alice-hib", false, 10).await.unwrap_err();
        assert_eq!(non_force.code, RpcErrorCode::Conflict);
        runner.stop("tl-alice-hib", true, 10).await.unwrap();
        assert!(!save_file.exists());
        assert_eq!(
            runner.state("tl-alice-hib").await.unwrap(),
            MachineState::Stopped
        );

        // discard_saved_state is idempotent when file is already absent, and rejects traversal.
        runner.discard_saved_state("tl-alice-hib").await.unwrap();
        let bad = runner.discard_saved_state("../escape").await.unwrap_err();
        assert_eq!(bad.code, RpcErrorCode::Invalid);

        // With suspendable=false, `tart run` omits `--suspendable` and `hibernate` returns Unsupported.
        let log_path_2 = tmp.path().join("tart-nosuspend.log");
        let fake_tart_2 = write_fake_tart(tmp.path(), &tart_home, &log_path_2).await;
        cfg.tart_bin = fake_tart_2.display().to_string();
        cfg.suspendable = false;
        let runner_no_suspend = RealTartRunner::new(&cfg).with_tart_home(tart_home.clone());
        runner_no_suspend.start("tl-alice-hib", 2).await.unwrap();
        let log2 = tokio::fs::read_to_string(&log_path_2).await.unwrap();
        assert!(
            !log2.lines().any(|l| l.contains("--suspendable")),
            "expected no --suspendable when suspendable=false, got:\n{log2}"
        );
        let unsup = runner_no_suspend
            .hibernate("tl-alice-hib")
            .await
            .unwrap_err();
        assert_eq!(unsup.code, RpcErrorCode::Unsupported);
        assert_eq!(
            unsup.hint.as_deref(),
            Some("Enable suspendable = true in lab-tart-node.toml.")
        );
        runner_no_suspend
            .stop("tl-alice-hib", true, 5)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn real_runner_checkpoint_clone_hygiene_random_mac_isolation_and_two_vm_cap() {
        let tmp = TempDir::new().unwrap();
        let tart_home = tmp.path().join("tart-home");
        let log_path = tmp.path().join("tart-hygiene.log");
        let fake_tart = write_fake_tart(tmp.path(), &tart_home, &log_path).await;
        seed_vm(&tart_home, "tl-golden").await;

        let mut cfg = common::test_node_config(2);
        cfg.tart_bin = fake_tart.display().to_string();
        cfg.data_dir = tmp.path().join("data");
        cfg.suspendable = true;
        tokio::fs::create_dir_all(cfg.data_dir.join("meta"))
            .await
            .unwrap();
        tokio::fs::write(
            cfg.data_dir.join("meta").join("tl-alice-hib.json"),
            r#"{"instance_id":"inst-1","oci_image":null,"created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .await
        .unwrap();
        let runner = RealTartRunner::new(&cfg).with_tart_home(tart_home.clone());

        // Seed ownership metadata for golden VM under inst-1.
        tokio::fs::create_dir_all(cfg.data_dir.join("meta"))
            .await
            .unwrap();
        tokio::fs::write(
            cfg.data_dir.join("meta/tl-golden.json"),
            r#"{"instance_id":"inst-1","oci_image":"ghcr.io/cirruslabs/macos-tahoe-base:latest","created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .await
        .unwrap();

        // Take an immutable offline auth/golden checkpoint snapshot; duplicate name is rejected.
        runner
            .snapshot("tl-golden", "auth-ready", "signed in")
            .await
            .unwrap();
        let dup = runner
            .snapshot("tl-golden", "auth-ready", "duplicate")
            .await
            .unwrap_err();
        assert_eq!(dup.code, RpcErrorCode::Conflict);

        // ADR-0003 isolation: another labd instance must NOT clone inst-1's VM.
        let cross_tenant = runner
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: "tl-golden".into(),
                    target_backend_name: "tl-stolen".into(),
                    snapshot: Some("auth-ready".into()),
                    resources: None,
                    network: None,
                },
                "inst-other",
            )
            .await
            .unwrap_err();
        assert_eq!(cross_tenant.code, RpcErrorCode::Forbidden);

        // Reserved `--snap--` names are rejected in clone targets.
        let bad_target = runner
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: "tl-golden".into(),
                    target_backend_name: "tl-a--snap--b".into(),
                    snapshot: Some("auth-ready".into()),
                    resources: None,
                    network: None,
                },
                "inst-1",
            )
            .await
            .unwrap_err();
        assert_eq!(bad_target.code, RpcErrorCode::Invalid);

        // Fork two clones from the auth checkpoint; verify --random-mac + isolated metadata.
        for name in ["tl-clone-a", "tl-clone-b"] {
            runner
                .clone_machine(
                    &CloneSpec {
                        source_backend_ref: "tl-golden".into(),
                        target_backend_name: name.into(),
                        snapshot: Some("auth-ready".into()),
                        resources: None,
                        network: None,
                    },
                    "inst-1",
                )
                .await
                .unwrap();
            let meta = tokio::fs::read_to_string(cfg.data_dir.join(format!("meta/{name}.json")))
                .await
                .unwrap();
            assert!(meta.contains("\"instance_id\": \"inst-1\""), "{meta}");
            assert!(meta.contains("\"cloned_from\": \"tl-golden\""), "{meta}");
            assert!(
                meta.contains("\"cloned_from_snapshot\": \"auth-ready\""),
                "{meta}"
            );
            let mac = tokio::fs::read_to_string(tart_home.join(format!("vms/{name}/mac")))
                .await
                .unwrap();
            assert_ne!(
                mac.trim(),
                "02:00:00:00:00:01",
                "clone must receive a randomized MAC"
            );
        }

        let log = tokio::fs::read_to_string(&log_path).await.unwrap();
        assert!(
            log.lines()
                .any(|l| l.starts_with("set tl-clone-a ") && l.contains("--random-mac")),
            "expected `tart set tl-clone-a --random-mac`, got:\n{log}"
        );

        // Apple 2-VM cap: start both clones (2 running). Cloning a 3rd stopped VM still succeeds!
        runner.start("tl-clone-a", 2).await.unwrap();
        runner.start("tl-clone-b", 2).await.unwrap();
        runner
            .clone_machine(
                &CloneSpec {
                    source_backend_ref: "tl-golden".into(),
                    target_backend_name: "tl-clone-c".into(),
                    snapshot: Some("auth-ready".into()),
                    resources: None,
                    network: None,
                },
                "inst-1",
            )
            .await
            .unwrap();

        // Starting the 3rd VM hits Apple's 2-VM cap even if caller passes max_vms=99.
        let cap_err = runner.start("tl-clone-c", 99).await.unwrap_err();
        assert_eq!(cap_err.code, RpcErrorCode::Capacity);
        assert!(cap_err.message.contains('2'), "{}", cap_err.message);

        // Hibernating one running VM frees a Virtualization.framework slot so clone-c can start.
        runner.hibernate("tl-clone-a").await.unwrap();
        runner.start("tl-clone-c", 2).await.unwrap();

        runner.stop("tl-clone-b", true, 5).await.unwrap();
        runner.stop("tl-clone-c", true, 5).await.unwrap();
        runner.stop("tl-clone-a", true, 5).await.unwrap();
    }
}
