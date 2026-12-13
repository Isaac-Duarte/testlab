<script lang="ts">
	// Machine detail: header with the one main action for its state, then Overview,
	// Snapshots and Activity.
	import { Tabs } from 'bits-ui';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import {
		hibernateMachine,
		rebootMachine,
		setShared,
		startMachine,
		stopMachine
	} from '#lib/data/actions.js';
	import { copyToClipboard } from '#lib/data/clipboard.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { live } from '#lib/data/live.svelte.js';
	import {
		capacityQuery,
		catalogQuery,
		getSession,
		machineQuery,
		machinesQuery,
		recordingsQuery,
		snapshotsQuery
	} from '#lib/data/queries.svelte.js';
	import { viewerCountLabel, viewerSummaryTooltip } from '#lib/console/recording-player.js';
	import { about, kindOf, opensTerminal, osLabel } from '#lib/domain/catalog.js';
	import { firstName, sizeLine, timeLeft } from '#lib/domain/format.js';
	import { canMakeBaseImage, defaultMakeImageSecs } from '#lib/domain/images.js';
	import { buildMachineAgentMarkdown } from '#lib/domain/machine-agent-brief.js';
	import { isNodeOffline } from '#lib/domain/nodes.js';
	import { machineVisibilityLabel } from '#lib/domain/roles.js';
	import { machineStatus } from '#lib/domain/status.js';
	import { archiveBlocker } from '#lib/domain/archive.js';
	import { canResize, resizeBlocker } from '#lib/domain/resize.js';
	import ActivityTab from '#lib/machines/ActivityTab.svelte';
	import ArchiveDialog from '#lib/machines/ArchiveDialog.svelte';
	import ArchivedPanel from '#lib/machines/ArchivedPanel.svelte';
	import HitlBanner from '#lib/components/cua/HitlBanner.svelte';
	import SoftwareTab from '#lib/machines/SoftwareTab.svelte';
	import CloneDialog from '#lib/machines/CloneDialog.svelte';
	import CreatingView from '#lib/machines/CreatingView.svelte';
	import DeleteDialog from '#lib/machines/DeleteDialog.svelte';
	import MakeImageDialog from '#lib/machines/MakeImageDialog.svelte';
	import MoveMachineDialog from '#lib/machines/MoveMachineDialog.svelte';
	import OverviewTab from '#lib/machines/OverviewTab.svelte';
	import RecordingsTab from '#lib/machines/RecordingsTab.svelte';
	import RenameDialog from '#lib/machines/RenameDialog.svelte';
	import ResizeDialog from '#lib/machines/ResizeDialog.svelte';
	import RestoreDialog from '#lib/machines/RestoreDialog.svelte';
	import RevertDialog from '#lib/machines/RevertDialog.svelte';
	import SnapshotsTab from '#lib/machines/SnapshotsTab.svelte';
	import TransferMachineDialog from '#lib/machines/TransferMachineDialog.svelte';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';
	import NetBadge from '#lib/machines/NetBadge.svelte';

	const session = getSession();
	const id = $derived(page.params.id ?? '');

	// Show the card's data straight away when coming from the list.
	const machine = machineQuery(() => id, {
		enabled: () => !live.deleted[id],
		useListInitialData: true
	});
	// Archived machines have no snapshots of their own (labd answers []).
	const snapshots = snapshotsQuery(
		() => id,
		() =>
			!!machine.data &&
			machine.data.state !== 'creating' &&
			machine.data.state !== 'archived' &&
			!live.deleted[id]
	);
	const recordings = recordingsQuery(
		() => id,
		() => !!machine.data && machine.data.state !== 'creating' && !live.deleted[id]
	);

	type Tab = 'overview' | 'snapshots' | 'recordings' | 'software' | 'activity';
	const TABS: Tab[] = ['overview', 'snapshots', 'recordings', 'software', 'activity'];
	const tab = $derived.by<Tab>(() => {
		const raw = page.url.searchParams.get('tab');
		if (raw === 'agent') return 'software';
		const t = raw as Tab | null;
		return t && TABS.includes(t) ? t : 'overview';
	});

	function setTab(next: Tab) {
		if (next === tab) return;
		const u = new URL(page.url.href);
		if (next === 'overview') u.searchParams.delete('tab');
		else u.searchParams.set('tab', next);
		u.searchParams.delete('delete');
		void goto(u, { replace: true, reset: false });
	}

	let deleteOpen = $state(page.url.searchParams.get('delete') === '1');
	let snapFormOpen = $state(false);
	let resetOpen = $state(false);
	let cancelOpen = $state(false);
	let archiveOpen = $state(false);
	let restoreOpen = $state(false);
	let makeImageOpen = $state(false);
	let renameOpen = $state(false);
	let resizeOpen = $state(false);
	let moveOpen = $state(false);
	let transferOpen = $state(false);
	let cloneOpen = $state(false);
	let cloneSnapshot = $state<string | null>(null);
	let forceStopOpen = $state(false);
	let discardStateOpen = $state(false);
	let powerBusy = $state(false);

	async function runPower(fn: () => Promise<unknown>) {
		if (powerBusy) return;
		powerBusy = true;
		try {
			await fn();
		} finally {
			powerBusy = false;
		}
	}

	// Reset dialog state when navigating between machines so nothing leaks across routes.
	let lastId = page.params.id ?? '';
	$effect(() => {
		if (id === lastId) return;
		lastId = id;
		deleteOpen = page.url.searchParams.get('delete') === '1';
		snapFormOpen = false;
		resetOpen = false;
		cancelOpen = false;
		archiveOpen = false;
		restoreOpen = false;
		makeImageOpen = false;
		renameOpen = false;
		resizeOpen = false;
		moveOpen = false;
		transferOpen = false;
		cloneOpen = false;
		cloneSnapshot = null;
		forceStopOpen = false;
		discardStateOpen = false;
		powerBusy = false;
	});

	const m = $derived(machine.data);
	const allMachines = machinesQuery();
	const forkSourceExists = $derived(
		!!m?.forked_from_machine_id &&
			(allMachines.data ?? []).some((x) => x.id === m.forked_from_machine_id)
	);
	const forkSourceLabel = $derived(
		m?.forked_from_machine_name ?? m?.forked_from_machine_id?.slice(0, 8) ?? ''
	);

	function openClone(snap: string | null = null) {
		cloneSnapshot = snap;
		cloneOpen = true;
	}
	const job = $derived(m ? jobs.activeFor(m.id) : undefined);
	const look = $derived(m ? machineStatus(m.state, job) : null);
	const canUse = $derived(m ? session.canUse(m) : false);
	const canWatch = $derived(m ? session.canViewConsole(m) : false);
	const canManage = $derived(m ? session.canManage(m) : false);
	const ownerFirst = $derived(m ? firstName(session.nameOf(m.owner_id, m.owner_login)) : '');
	const creating = $derived(m?.state === 'creating');
	const archived = $derived(m?.state === 'archived');
	// Make base image: this host's recent runs for this system, else the OS default.
	const catalog = catalogQuery();
	const makeImageSecs = $derived(
		catalog.data?.os.find((o) => o.id === m?.os_variant)?.make_image?.seconds ||
			defaultMakeImageSecs(m?.os)
	);
	// Windows and Linux machines Testlab made can become base images (owner or admin).
	const canMakeImage = $derived(canMakeBaseImage(m, canManage));
	const busy = $derived(
		!!m &&
			(look?.tone === 'busy' || ['creating', 'starting', 'stopping', 'deleting'].includes(m.state))
	);
	const terminal = $derived(m ? opensTerminal(m) : false);
	const viewers = $derived(viewerCountLabel(m?.active_consoles));
	const viewerTip = $derived(
		viewerSummaryTooltip(m?.active_consoles, (l) => session.nameOfLogin(l))
	);
	const hasActiveRecording = $derived(!!m?.active_consoles?.some((s) => s.recording_id !== null));
	const clean = $derived(snapshots.data?.find((s) => s.name === 'clean'));
	const cap = capacityQuery();
	const nodeOffline = $derived(m ? isNodeOffline(cap.data?.nodes, m.node_id) : false);
	const activePackCount = $derived(
		m ? m.packs.filter((p) => p.state !== 'not_installed').length : 0
	);
	const mountedMedia = $derived((m?.attached_media ?? []).filter((s) => !!s.image_id));
	const showIsoGuide = $derived(
		!!m && m.iso_boot && mountedMedia.length > 0 && (m.state === 'running' || m.state === 'stopped')
	);

	function takeSnapshot() {
		setTab('snapshots');
		snapFormOpen = true;
	}

	const baseUrl =
		typeof window !== 'undefined' ? window.location.origin : 'https://testlab.example.com';

	function copyAgentBrief() {
		if (!m) return;
		const md = buildMachineAgentMarkdown({
			machine: m,
			snapshotCount: snapshots.data?.length,
			baseUrl
		});
		void copyToClipboard(md, 'Agent brief');
	}

	const menu: MenuItem[] = $derived.by(() => {
		if (!m) return [];
		const items: MenuItem[] = [];
		if (m.state === 'running') {
			items.push({
				label: 'Record session',
				aside: 'opens console',
				disabled: nodeOffline,
				run: () => void goto(`/machines/${m.id}/console?record=1`)
			});
			items.push({
				label: 'Watch and record',
				aside: 'read-only',
				disabled: nodeOffline,
				run: () => void goto(`/machines/${m.id}/console?watch=1&record=1`)
			});
			items.push({
				label: 'Restart',
				sep: true,
				disabled: nodeOffline,
				run: () => void rebootMachine(m)
			});
			items.push({
				label: 'Force stop',
				aside: 'when Stop hangs',
				disabled: nodeOffline,
				run: () => (forceStopOpen = true)
			});
		} else if (m.state === 'error' || m.state === 'unknown' || m.state === 'paused') {
			items.push({
				label: 'Force stop',
				aside: 'pulls the plug',
				disabled: nodeOffline,
				run: () => (forceStopOpen = true)
			});
		}
		if (m.state === 'archived') {
			items.push({
				label: 'Copy agent brief',
				aside: 'Markdown',
				run: copyAgentBrief
			});
			if (canManage) {
				items.push({ label: 'Rename…', sep: true, run: () => (renameOpen = true) });
				items.push({
					label: 'Delete machine…',
					red: true,
					sep: true,
					run: () => (deleteOpen = true)
				});
			}
			return items;
		}
		items.push({
			label: 'Copy agent brief',
			aside: 'Markdown',
			sep: items.length > 0,
			run: copyAgentBrief
		});
		if (canUse) {
			items.push({
				label: 'Clone / Fork…',
				aside: m.state === 'hibernated' ? 'resume or force stop first' : 'independent copy',
				disabled: m.state === 'hibernated' || nodeOffline,
				run: () => openClone(null)
			});
		}
		if (!canManage) return items;
		if (m.state !== 'deleting') items.push({ label: 'Rename…', run: () => (renameOpen = true) });
		if (clean)
			items.push({
				label: 'Reset to clean…',
				disabled: nodeOffline,
				run: () => (resetOpen = true)
			});
		items.push({
			label: m.shared ? 'Stop sharing' : 'Share',
			aside: m.shared ? 'shared now' : undefined,
			run: () => void setShared(m, !m.shared)
		});
		if (canResize(m, canManage))
			items.push({
				label: 'Resize…',
				aside: 'CPU, RAM, disk',
				disabled: nodeOffline,
				run: () => (resizeOpen = true)
			});
		if (!m.imported && m.state !== 'creating' && m.state !== 'deleting')
			items.push({
				label: 'Move to another node…',
				aside: 'migrate VM',
				disabled: nodeOffline,
				run: () => (moveOpen = true)
			});
		if (session.isAdmin && !m.imported && m.state !== 'creating' && m.state !== 'deleting')
			items.push({
				label: 'Transfer owner…',
				aside: 'admin',
				run: () => (transferOpen = true)
			});
		if (canMakeImage)
			items.push({
				label: 'Make base image…',
				aside: about(makeImageSecs),
				disabled: nodeOffline,
				run: () => (makeImageOpen = true)
			});
		if (!archiveBlocker(m))
			items.push({
				label: 'Archive…',
				aside: 'frees disk space',
				sep: true,
				disabled: nodeOffline,
				run: () => (archiveOpen = true)
			});
		if (m.imported)
			items.push({
				label: 'Can’t delete: imported machine',
				sep: true,
				disabled: true,
				run: () => {}
			});
		else
			items.push({
				label: 'Delete machine…',
				red: true,
				sep: true,
				run: () => (deleteOpen = true)
			});
		return items;
	});
</script>

<svelte:head><title>{m?.name ?? 'Machine'} · Testlab</title></svelte:head>

<div class="page">
	{#key id}
		{#if live.deleted[id]}
			<nav class="crumb" aria-label="Breadcrumb"><a href="/">Machines</a></nav>
			<section class="card pad stack" style="gap:12px;align-items:flex-start">
				<h1 style="font-size:var(--text-xl)">This machine was deleted</h1>
				<p class="muted">
					{m
						? `${m.name} and its disk and snapshots are gone.`
						: 'It and its disk and snapshots are gone.'}
				</p>
				<a class="btn btn-pri" href="/">Back to machines</a>
			</section>
		{:else if m && look}
			<div class="stack" style="gap:14px">
				<nav class="crumb" aria-label="Breadcrumb">
					<a href="/">Machines</a><span aria-hidden="true">/</span><span
						aria-current="page"
						title={m.name}
					>
						{m.name}
					</span>
				</nav>
				<div class="ph" style="align-items:center">
					<div style="display:flex;gap:16px;align-items:center;min-width:0">
						<OsIcon kind={kindOf(m.os)} size="lg" />
						<div class="stack" style="gap:6px;min-width:0">
							<h1 style="overflow-wrap:anywhere">{m.name}</h1>
							<div class="row">
								<StatusBadge {look} />
								<span class="sm muted">{osLabel(m)}, {sizeLine(m.resources)}.</span>
								{#if m.node_name}
									<span class="chip {nodeOffline ? 'warn' : ''}">
										<Icon name="nodes" size={12} />{m.node_name}{nodeOffline ? ' (offline)' : ''}
									</span>
								{/if}
								{#if m.imported}<span class="chip">Imported</span>{/if}
								{#if m.visibility === 'everyone' || m.shared}
									<span class="chip" title="Visible to everyone in the lab">Shared</span>
								{:else if m.visibility === 'group'}
									<span class="chip" title={machineVisibilityLabel(m.visibility, m.group_name)}>
										{m.group_name ?? 'Group'}
									</span>
								{:else if m.shares.length > 0}
									<span class="chip">
										Shared ({m.shares.length})
									</span>
								{:else}
									<span class="chip">Private</span>
								{/if}
								{#each m.tags as tag (tag)}
									<span class="chip mono xs">#{tag}</span>
								{/each}
								{#if mountedMedia.length > 0}
									<span
										class="chip"
										title={mountedMedia.map((s) => s.image_name ?? s.target_dev).join(', ')}
									>
										<Icon name="images" size={12} />ISO attached
									</span>
								{/if}
								{#if m.forked_from_machine_id || m.forked_from_machine_name}
									<span class="xs muted">
										Forked from
										{#if forkSourceExists && m.forked_from_machine_id}
											<a href="/machines/{m.forked_from_machine_id}">{forkSourceLabel}</a>
										{:else}
											{forkSourceLabel}
										{/if}{#if m.forked_from_snapshot}
											<span> (@ <span class="mono">{m.forked_from_snapshot}</span>)</span>{/if}
									</span>
								{/if}
								<NetBadge {m} />
								{#if viewers}
									<span class="chip accent" title={viewerTip}>
										<Icon name="eye" size={13} />{viewers}
									</span>
								{/if}
								{#if hasActiveRecording}
									<span class="chip warn">
										<StatusShape shape="circle" size={8} />Recording
									</span>
								{/if}
							</div>
						</div>
					</div>
					{#if canUse}
						<div class="row">
							{#if busy}
								{#if job && creating && canManage}<button
										type="button"
										class="btn btn-sec"
										onclick={() => (cancelOpen = true)}
									>
										Cancel and delete…
									</button>{/if}
							{:else if archived}
								{#if canManage}<button
										type="button"
										class="btn btn-pri btn-lg"
										disabled={nodeOffline}
										onclick={() => (restoreOpen = true)}
									>
										<Icon name="undo" size={18} />Restore…
									</button>{/if}
							{:else if m.state === 'running'}
								<button
									type="button"
									class="btn btn-gh"
									disabled={nodeOffline}
									onclick={takeSnapshot}
								>
									<Icon name="snapshot" />Take snapshot
								</button>
								<button
									type="button"
									class="btn btn-sec"
									disabled={powerBusy || nodeOffline}
									onclick={() => void runPower(() => hibernateMachine(m))}
								>
									<Icon name="moon" />Hibernate
								</button>
								<button
									type="button"
									class="btn btn-sec"
									disabled={powerBusy || nodeOffline}
									onclick={() => void runPower(() => stopMachine(m))}
								>
									<Icon name="stop" />Stop
								</button>
								{#if nodeOffline}
									<button type="button" class="btn btn-sec" disabled>
										<Icon name="eye" />Watch (read-only)
									</button>
									<button type="button" class="btn btn-pri btn-lg" disabled>
										<Icon name={terminal ? 'terminal' : 'desktop'} size={18} />{terminal
											? 'Open terminal'
											: 'Open desktop'}
									</button>
								{:else}
									<a class="btn btn-sec" href="/machines/{m.id}/console?watch=1">
										<Icon name="eye" />Watch (read-only)
									</a>
									<a class="btn btn-pri btn-lg" href="/machines/{m.id}/console">
										<Icon name={terminal ? 'terminal' : 'desktop'} size={18} />{terminal
											? 'Open terminal'
											: 'Open desktop'}
									</a>
								{/if}
							{:else if m.state === 'hibernated'}
								<button
									type="button"
									class="btn btn-sec"
									disabled={powerBusy || nodeOffline}
									onclick={() => (discardStateOpen = true)}
								>
									<Icon name="stop" />Discard saved state
								</button>
								<button
									type="button"
									class="btn btn-pri btn-lg"
									disabled={powerBusy || nodeOffline}
									onclick={() => void runPower(() => startMachine(m))}
								>
									<Icon name="play" size={18} />Resume
								</button>
							{:else if m.state === 'stopped'}
								<button
									type="button"
									class="btn btn-gh"
									disabled={nodeOffline}
									onclick={takeSnapshot}
								>
									<Icon name="snapshot" />Take snapshot
								</button>
								<button
									type="button"
									class="btn btn-pri btn-lg"
									disabled={powerBusy || nodeOffline}
									onclick={() => void runPower(() => startMachine(m))}
								>
									<Icon name="play" size={18} />Start
								</button>
							{:else}
								<button
									type="button"
									class="btn btn-pri btn-lg"
									disabled={powerBusy || nodeOffline}
									onclick={() => void runPower(() => startMachine(m))}
								>
									<Icon name="play" size={18} />Try starting it
								</button>
							{/if}
							{#if !busy && menu.length}<Menu label="More actions" items={menu} />{/if}
						</div>
					{:else if canWatch}
						<div class="row">
							<span class="chip">View only</span>
							{#if m.state === 'running' && !busy}
								{#if nodeOffline}
									<button type="button" class="btn btn-sec" disabled>
										<Icon name="eye" />Watch (read-only)
									</button>
								{:else}
									<a class="btn btn-sec" href="/machines/{m.id}/console?watch=1">
										<Icon name="eye" />Watch (read-only)
									</a>
								{/if}
							{/if}
						</div>
					{:else}
						<p class="sm muted" style="max-width:320px">
							Not shared. Only {ownerFirst} and admins can open or use it.
						</p>
					{/if}
				</div>
				{#if nodeOffline}
					<div class="note warn" role="status">
						<Icon name="warning" />
						<span>
							Compute node <b class="semi">{m.node_name}</b> is offline. Power, console, snapshot, and
							software operations are unavailable until the node reconnects.
						</span>
					</div>
				{/if}
				{#if m.shared && canUse && !canManage}
					<div class="note info" role="note">
						<Icon name="info" />
						<span>
							Shared by {ownerFirst}. You can open, start, stop and snapshot it. Deleting, going
							back to a snapshot and sharing are limited to {ownerFirst} and admins.
						</span>
					</div>
				{/if}
				{#if m.state === 'running'}
					<HitlBanner machineId={m.id} machineName={m.name} canAct={canUse} />
				{/if}
				{#if showIsoGuide}
					<div class="note info" role="note">
						<Icon name="info" />
						<span>
							<b class="semi">
								Installing from {mountedMedia[0]?.image_name ?? 'the attached ISO'}.
							</b>
							Open the console to install the OS, eject the ISO under Optical drive so restarts boot from
							disk, then optionally save it with <b class="semi">Make base image…</b> under More actions.
						</span>
					</div>
				{/if}
				{#if busy && !creating}
					<div
						class="card"
						style="padding:12px 16px;display:flex;flex-direction:column;gap:8px"
						role="status"
					>
						<div
							class="sm"
							style="display:flex;justify-content:space-between;gap:12px;flex-wrap:wrap"
						>
							<span>{job?.message ?? `${look.label}…`}</span>
							<span class="muted">
								{job?.eta_seconds !== null && job?.eta_seconds !== undefined
									? timeLeft(job.eta_seconds) + '. '
									: ''}Safe to leave this page.
							</span>
						</div>
						<Progress
							value={job && job.state !== 'queued' ? job.progress : null}
							label={look.label}
						/>
					</div>
				{:else if m.state === 'error'}
					<div class="note bad" role="status">
						<Icon name="warning" />
						<span>
							Something went wrong. See the Activity tab for the last event. Starting it again often
							fixes it; if not, ask an admin.
						</span>
					</div>
				{/if}
			</div>

			{#if creating}
				<CreatingView {m} {job} canAct={canManage} bind:cancelOpen />
			{:else if archived}
				<ArchivedPanel
					{m}
					{canManage}
					{busy}
					onrestore={() => (restoreOpen = true)}
					ondelete={() => (deleteOpen = true)}
				/>
				<ActivityTab {m} />
			{:else}
				<div class="machine-tabs">
					<Tabs.Root value={tab} onValueChange={(v) => setTab(v as Tab)}>
						<Tabs.List class="tabs" aria-label="Machine sections">
							<Tabs.Trigger class="tab" value="overview">Overview</Tabs.Trigger>
							<Tabs.Trigger class="tab" value="snapshots">
								Snapshots{#if snapshots.data}<span class="count">{snapshots.data.length}</span>{/if}
							</Tabs.Trigger>
							<Tabs.Trigger class="tab" value="recordings">
								Recordings{#if recordings.data?.length}<span class="count">
										{recordings.data.length}
									</span>{/if}
							</Tabs.Trigger>
							<Tabs.Trigger class="tab" value="software">
								Software{#if activePackCount}<span class="count">{activePackCount}</span>{/if}
							</Tabs.Trigger>
							<Tabs.Trigger class="tab" value="activity">Activity</Tabs.Trigger>
						</Tabs.List>
						<Tabs.Content value="overview" class="tab-panel">
							<OverviewTab
								{m}
								{canUse}
								{canWatch}
								{canManage}
								snapshotCount={snapshots.data?.length}
								ondelete={() => (deleteOpen = true)}
								onarchive={archiveBlocker(m, busy) ? undefined : () => (archiveOpen = true)}
								onresize={resizeBlocker(m, busy) ? undefined : () => (resizeOpen = true)}
								ontransfer={session.isAdmin && !m.imported && !creating
									? () => (transferOpen = true)
									: undefined}
								onsoftware={() => setTab('software')}
							/>
						</Tabs.Content>
						<Tabs.Content value="snapshots" class="tab-panel">
							<SnapshotsTab
								{m}
								{canUse}
								{canManage}
								{nodeOffline}
								query={snapshots}
								bind:formOpen={snapFormOpen}
								onfork={(snap: string) => openClone(snap)}
							/>
						</Tabs.Content>
						<Tabs.Content value="recordings" class="tab-panel">
							<RecordingsTab {m} {canUse} {canManage} query={recordings} />
						</Tabs.Content>
						<Tabs.Content value="software" class="tab-panel">
							<SoftwareTab
								{m}
								canAct={canUse}
								onmakeimage={canMakeImage ? () => (makeImageOpen = true) : undefined}
							/>
						</Tabs.Content>
						<Tabs.Content value="activity" class="tab-panel tab-panel-activity">
							<ActivityTab {m} />
						</Tabs.Content>
					</Tabs.Root>
				</div>
			{/if}

			{#if canManage && !m.imported}<DeleteDialog
					bind:open={deleteOpen}
					{m}
					snapshots={snapshots.data}
				/>{/if}
			{#if clean && canManage}<RevertDialog bind:open={resetOpen} {m} snapshot={clean} />{/if}
			{#if canManage && !archived && !m.imported}<ArchiveDialog
					bind:open={archiveOpen}
					{m}
					snapshots={snapshots.data}
				/>{/if}
			{#if canManage && archived}<RestoreDialog bind:open={restoreOpen} {m} />{/if}
			{#if canManage && !archived && !m.imported}<ResizeDialog bind:open={resizeOpen} {m} />{/if}
			{#if canManage && !archived && !creating && !m.imported}<MoveMachineDialog
					bind:open={moveOpen}
					{m}
				/>{/if}
			{#if session.isAdmin && !creating && !m.imported}<TransferMachineDialog
					bind:open={transferOpen}
					{m}
				/>{/if}
			{#if canUse && !archived && !creating}<CloneDialog
					bind:open={cloneOpen}
					{m}
					snapshot={cloneSnapshot}
				/>{/if}
			{#if canMakeImage}<MakeImageDialog bind:open={makeImageOpen} {m} />{/if}
			{#if canManage && !creating}<RenameDialog bind:open={renameOpen} {m} />{/if}
			{#if canUse}
				<Dialog
					bind:open={forceStopOpen}
					alert
					title="Force stop {m.name}?"
					description="This pulls the power immediately without shutting down the OS. Unsaved work inside the machine will be lost."
				>
					{#snippet actions()}
						<button type="button" class="btn btn-gh" onclick={() => (forceStopOpen = false)}>
							Cancel
						</button>
						<button
							type="button"
							class="btn btn-des"
							disabled={powerBusy}
							onclick={() => {
								forceStopOpen = false;
								void runPower(() => stopMachine(m, true));
							}}
						>
							Force stop
						</button>
					{/snippet}
				</Dialog>
				<Dialog
					bind:open={discardStateOpen}
					alert
					title="Discard saved state for {m.name}?"
					description="This discards the hibernated memory state and leaves the machine stopped. Open apps and unsaved work from before hibernation will be lost."
				>
					{#snippet actions()}
						<button type="button" class="btn btn-gh" onclick={() => (discardStateOpen = false)}>
							Cancel
						</button>
						<button
							type="button"
							class="btn btn-des"
							disabled={powerBusy}
							onclick={() => {
								discardStateOpen = false;
								void runPower(() => stopMachine(m, true));
							}}
						>
							Discard saved state
						</button>
					{/snippet}
				</Dialog>
			{/if}
		{:else if machine.isPending}
			<div class="stack" style="gap:14px" aria-busy="true">
				<Skeleton w="160px" h="14px" />
				<div style="display:flex;gap:16px;align-items:center">
					<Skeleton w="52px" h="52px" r="12px" />
					<div class="stack" style="gap:8px;flex:1">
						<Skeleton w="260px" h="30px" /><Skeleton w="340px" h="20px" />
					</div>
				</div>
				<Skeleton h="42px" />
				<div class="split">
					<div class="grow"><Skeleton h="320px" r="10px" /></div>
					<div class="side-col"><Skeleton h="320px" r="10px" /></div>
				</div>
			</div>
			<span class="sr-only" role="status">Loading the machine…</span>
		{:else}
			<nav class="crumb" aria-label="Breadcrumb"><a href="/">Machines</a></nav>
			<ErrorNote
				error={machine.error}
				context="Couldn’t open this machine"
				onretry={() => machine.refetch()}
			/>
			<a class="btn btn-sec" href="/" style="align-self:flex-start">Back to machines</a>
		{/if}
	{/key}
</div>

<style>
	.machine-tabs :global(.tab-panel) {
		padding-top: 24px;
	}
	.machine-tabs :global(.tab-panel-activity) {
		display: flex;
		flex-direction: column;
		gap: 20px;
	}
</style>
