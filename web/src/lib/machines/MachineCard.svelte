<script lang="ts">
	// One machine on the Machines page. The preview doubles as status; the first button is
	// always the most likely next step for that state.
	import { goto } from '$app/navigation';
	import type { Job } from '#lib/api/types/Job.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import {
		findCleanSnapshot,
		hibernateMachine,
		rebootMachine,
		stopMachine
	} from '#lib/data/actions.js';
	import { viewerCountLabel } from '#lib/console/recording-player.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import { capacityQuery, lifecycleQuery } from '#lib/data/queries.svelte.js';
	import { archiveBlocker } from '#lib/domain/archive.js';
	import { kindOf, opensTerminal, osLabel } from '#lib/domain/catalog.js';
	import { ago, diskSize, initials, sizeLine, statsLine, timeLeft } from '#lib/domain/format.js';
	import { expiryChip, idleWarning, stoppedText } from '#lib/domain/lifecycle.js';
	import { isNodeOffline } from '#lib/domain/nodes.js';
	import { summarizeMachinePacks } from '#lib/domain/packs.js';
	import { machineStatus, TRANSIENT_STATES } from '#lib/domain/status.js';
	import type { MenuItem } from '#lib/ui/menu.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import ArchiveDialog from './ArchiveDialog.svelte';
	import DeleteDialog from './DeleteDialog.svelte';
	import MachineCardActions from './MachineCardActions.svelte';
	import MachinePreview from './MachinePreview.svelte';
	import NetBadge from './NetBadge.svelte';
	import RenameDialog from './RenameDialog.svelte';
	import RestoreDialog from './RestoreDialog.svelte';
	import RevertDialog from './RevertDialog.svelte';

	let {
		m,
		job,
		canAct,
		canManage = canAct,
		ownerName,
		showOwner,
		isMine,
		fresh = false,
		index = 0
	}: {
		m: Machine;
		job: Job | undefined;
		/** May use it: open, start, stop, restart (owner, admin, or shared with the team). */
		canAct: boolean;
		/** May reset it to clean, archive, restore or delete it (owner or admin). */
		canManage?: boolean;
		ownerName: string;
		showOwner: boolean;
		isMine: boolean;
		fresh?: boolean;
		index?: number;
	} = $props();

	const kind = $derived(kindOf(m.os));
	const look = $derived(machineStatus(m.state, job));
	const busy = $derived(look.tone === 'busy' || TRANSIENT_STATES.includes(m.state));
	const terminal = $derived(opensTerminal(m));
	const pct = $derived(
		job?.progress !== null && job?.progress !== undefined ? Math.round(job.progress * 100) : null
	);
	const href = $derived(`/machines/${m.id}`);
	const archived = $derived(m.state === 'archived');

	let archiveOpen = $state(false);
	let renameOpen = $state(false);
	let restoreOpen = $state(false);
	let deleteOpen = $state(false);
	let discardStateOpen = $state(false);
	let discarding = $state(false);
	let cleanSnap = $state<Snapshot | null>(null);
	let resetOpen = $state(false);

	const lifecycle = lifecycleQuery();
	const cap = capacityQuery();
	const nodeOffline = $derived(isNodeOffline(cap.data?.nodes, m.node_id));

	async function openReset() {
		const clean = await findCleanSnapshot(m);
		if (!clean) return;
		cleanSnap = clean;
		resetOpen = true;
	}

	async function confirmDiscardState() {
		if (discarding) return;
		discarding = true;
		discardStateOpen = false;
		try {
			await stopMachine(m, true);
		} finally {
			discarding = false;
		}
	}

	const menu: MenuItem[] = $derived.by(() => {
		const items: MenuItem[] = [];
		if (m.state === 'running') {
			items.push({
				label: 'Hibernate',
				disabled: nodeOffline,
				run: () => void hibernateMachine(m)
			});
			items.push({ label: 'Stop', disabled: nodeOffline, run: () => void stopMachine(m) });
			items.push({ label: 'Restart', disabled: nodeOffline, run: () => void rebootMachine(m) });
		} else if (m.state === 'hibernated') {
			items.push({
				label: 'Discard saved state…',
				aside: 'force stop',
				disabled: nodeOffline,
				run: () => (discardStateOpen = true)
			});
		}
		if (canManage) items.push({ label: 'Rename…', run: () => (renameOpen = true) });
		if (canManage)
			items.push({
				label: 'Reset to clean…',
				disabled: nodeOffline,
				run: () => void openReset()
			});
		if (canManage && !archiveBlocker(m))
			items.push({
				label: 'Archive…',
				disabled: nodeOffline,
				run: () => (archiveOpen = true)
			});
		items.push({ label: 'Snapshots and more', run: () => void goto(`${href}?tab=snapshots`) });
		return items;
	});
	const hasMenu = $derived(
		canAct && !busy && (m.state === 'running' || m.state === 'stopped' || m.state === 'hibernated')
	);
	const packBadge = $derived(summarizeMachinePacks(m.packs ?? []));
	const expiry = $derived(expiryChip(m, lifecycle.data, clock.now));
	const idleSoon = $derived(
		busy ? null : idleWarning(m, clock.now, lifecycle.data?.idle_action ?? 'hibernate')
	);
	const viewers = $derived(viewerCountLabel(m.active_consoles));
</script>

<article
	class="card machine-card"
	class:card-fresh={fresh}
	class:card-err={!fresh && look.tone === 'err'}
	style:--i={Math.min(index, 8)}
	aria-labelledby="m-{m.id}"
>
	<MachinePreview
		{busy}
		{archived}
		hibernated={m.state === 'hibernated'}
		tone={look.tone}
		{terminal}
		{kind}
		{pct}
		machineId={m.id}
		live={!m.imported && canAct && m.state === 'running' && !busy && !nodeOffline}
	/>

	<div class="head-row">
		<OsIcon {kind} size="sm" />
		<div class="head-text min-0">
			<h2 id="m-{m.id}" class="card-name wrap-any">
				<a {href} class="name-link">{m.name}</a>
			</h2>
			<div class="meta-line">{osLabel(m)}, {sizeLine(m.resources)}</div>
		</div>
	</div>

	<div class="row g-6">
		<StatusBadge {look} />
		{#if m.node_name}
			<span
				class="chip {nodeOffline ? 'warn' : ''}"
				title={nodeOffline ? `Node ${m.node_name} is offline` : `Hosted on ${m.node_name}`}
			>
				<Icon name="nodes" size={12} />{m.node_name}{nodeOffline ? ' (offline)' : ''}
			</span>
		{/if}
		{#if packBadge.mode !== 'none'}
			<StatusBadge look={packBadge} style="height:22px" title={packBadge.title} />
		{/if}
		{#if fresh}<span class="chip accent">New</span>{/if}
		{#if m.imported}<span class="chip">Imported</span>{/if}
		{#if m.shared}<span class="chip">Shared</span>{/if}
		<NetBadge {m} />
		{#if viewers}<span class="chip accent"><Icon name="eye" size={12} />{viewers}</span>{/if}
		{#if expiry}<span class="chip warn">{expiry}</span>{/if}
		{#if idleSoon}<span class="chip warn">{idleSoon}</span>{/if}
	</div>

	{#if busy}
		<div class="stack g-6">
			<div class="busy-line">
				<span>{job?.message ?? 'Working on it'}</span>
				{#if job?.eta_seconds !== null && job?.eta_seconds !== undefined}<span class="muted nowrap">
						{timeLeft(job.eta_seconds)}
					</span>{/if}
			</div>
			<Progress
				value={job && job.state !== 'queued' ? job.progress : null}
				label="{look.label} {m.name}"
			/>
		</div>
	{:else if look.tone === 'run'}
		<div class="run-line">
			<span class="mono">{m.ip_address ?? 'Getting an address…'}</span>
			<span class="ta-r">{packBadge.mode === 'none' ? 'No software packs' : packBadge.label}</span>
		</div>
		{#if m.state === 'running' && m.stats}
			<div class="stats-line num">{statsLine(m.stats)}</div>
		{/if}
	{:else if look.tone === 'err'}
		<p class="err-copy">Something went wrong. See details; starting it again often fixes it.</p>
	{:else if archived}
		<p class="state-copy muted">
			Archived{m.archive
				? ` ${ago(m.archive.archived_at, clock.now.getTime())}, ${diskSize(m.archive.size_bytes)} on the archive drive`
				: ''}. Restore it to use it again.
		</p>
	{:else if m.state === 'unknown'}
		<p class="state-copy muted">State unknown. Checking again every few seconds.</p>
	{:else if m.state === 'paused'}
		<p class="state-copy muted">Paused. Still holds its RAM.</p>
	{:else}
		<p class="state-copy muted">{stoppedText(m)} Uses no RAM.</p>
	{/if}

	{#if showOwner}
		<div class="owner-line">
			<span class="avatar sm" aria-hidden="true">{initials(ownerName)}</span>{ownerName}{isMine
				? ' (you)'
				: ''}
		</div>
	{/if}

	<MachineCardActions
		{m}
		{href}
		{archived}
		{busy}
		tone={look.tone}
		{terminal}
		{canAct}
		{canManage}
		{nodeOffline}
		{ownerName}
		{hasMenu}
		{menu}
		onrestore={() => (restoreOpen = true)}
		ondelete={() => (deleteOpen = true)}
	/>

	{#if canManage && renameOpen}<RenameDialog bind:open={renameOpen} {m} />{/if}
	{#if cleanSnap}<RevertDialog bind:open={resetOpen} {m} snapshot={cleanSnap} />{/if}
	{#if canManage && archived}
		<RestoreDialog bind:open={restoreOpen} {m} />
		<DeleteDialog bind:open={deleteOpen} {m} snapshots={undefined} ondeleted={() => {}} />
	{:else if canManage && archiveOpen}
		<ArchiveDialog bind:open={archiveOpen} {m} snapshots={undefined} />
	{/if}
	{#if canAct && m.state === 'hibernated'}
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
					disabled={discarding || nodeOffline}
					onclick={() => void confirmDiscardState()}
				>
					Discard saved state
				</button>
			{/snippet}
		</Dialog>
	{/if}
</article>

<style>
	.machine-card {
		padding: 14px;
		display: flex;
		flex-direction: column;
		gap: 12px;
		min-width: 0;
		transition:
			transform var(--duration-base) var(--ease-snappy, cubic-bezier(0.16, 1, 0.3, 1)),
			border-color var(--duration-fast) var(--ease-standard),
			box-shadow var(--duration-base) var(--ease-snappy, cubic-bezier(0.16, 1, 0.3, 1));
		animation: card-enter 280ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1))
			calc(var(--i, 0) * 35ms) backwards;
	}
	.machine-card:hover {
		transform: translateY(-2px);
		border-color: color-mix(in srgb, var(--foreground) 22%, var(--border));
		box-shadow: var(--shadow-md);
	}
	.card-fresh {
		border-color: var(--primary);
		box-shadow: 0 0 0 3px color-mix(in srgb, var(--primary) 22%, transparent);
		animation:
			card-enter 280ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) calc(var(--i, 0) * 35ms)
				backwards,
			fresh-ring 1.5s var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1))
				calc(var(--i, 0) * 35ms + 180ms) 2;
	}
	.card-fresh:hover {
		border-color: var(--primary);
		box-shadow:
			0 0 0 3px color-mix(in srgb, var(--primary) 28%, transparent),
			var(--shadow-md);
	}
	.card-err {
		border-color: color-mix(in srgb, var(--status-error) 55%, var(--border));
	}
	.card-err:hover {
		border-color: color-mix(in srgb, var(--status-error) 75%, var(--border));
	}
	@keyframes card-enter {
		from {
			opacity: 0;
			transform: translateY(10px) scale(0.99);
		}
		to {
			opacity: 1;
			transform: none;
		}
	}
	@keyframes fresh-ring {
		0% {
			box-shadow:
				0 0 0 2px color-mix(in srgb, var(--primary) 34%, transparent),
				0 0 0 2px color-mix(in srgb, var(--primary) 28%, transparent);
		}
		70% {
			box-shadow:
				0 0 0 3px color-mix(in srgb, var(--primary) 24%, transparent),
				0 0 0 11px color-mix(in srgb, var(--primary) 0%, transparent);
		}
		100% {
			box-shadow:
				0 0 0 3px color-mix(in srgb, var(--primary) 22%, transparent),
				0 0 0 11px color-mix(in srgb, var(--primary) 0%, transparent);
		}
	}
	.head-row {
		display: flex;
		gap: 10px;
		align-items: flex-start;
	}
	.head-text {
		flex: 1;
	}
	.card-name {
		font-family: var(--font-sans);
		letter-spacing: 0;
		font-size: 15px;
	}
	.name-link {
		color: var(--foreground);
		text-decoration: none;
	}
	.name-link:hover {
		text-decoration: underline;
		text-underline-offset: 3px;
	}
	.meta-line,
	.state-copy {
		font-size: 12.5px;
	}
	.meta-line {
		color: var(--muted-foreground);
	}
	.busy-line,
	.run-line {
		display: flex;
		justify-content: space-between;
		font-size: 12.5px;
		gap: 8px;
	}
	.run-line {
		color: var(--muted-foreground);
	}
	.stats-line {
		font-size: 12px;
		color: var(--muted-foreground);
		margin-top: -6px;
	}
	.err-copy {
		font-size: 13px;
		line-height: 1.45;
	}
	.owner-line {
		display: flex;
		gap: 8px;
		align-items: center;
		font-size: 12.5px;
		color: var(--muted-foreground);
	}
	@media (prefers-reduced-motion: reduce) {
		.machine-card,
		.card-fresh {
			animation: none;
		}
		.machine-card:hover {
			transform: none;
		}
	}
</style>
