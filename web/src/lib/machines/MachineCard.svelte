<script lang="ts">
	// One machine on the Machines page. The preview doubles as status; the first button is
	// always the most likely next step for that state.
	import { goto } from '$app/navigation';
	import { api } from '#lib/api/client.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { queryClient, keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { toUiError } from '#lib/api/errors.js';
	import ArchiveDialog from './ArchiveDialog.svelte';
	import DeleteDialog from './DeleteDialog.svelte';
	import RestoreDialog from './RestoreDialog.svelte';
	import RevertDialog from './RevertDialog.svelte';
	import type { Job } from '#lib/api/types/Job.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { rebootMachine, startMachine, stopMachine } from '#lib/data/actions.js';
	import { kindOf, opensTerminal, osLabel } from '#lib/domain/catalog.js';
	import { archiveBlocker } from '#lib/domain/archive.js';
	import { ago, diskSize, firstName, initials, sizeLine, timeLeft } from '#lib/domain/format.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import { lifecycleQuery } from '#lib/data/queries.svelte.js';
	import { expiryChip, idleWarning, stoppedText } from '#lib/domain/lifecycle.js';
	import { machineStatus, TRANSIENT_STATES } from '#lib/domain/status.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import NetBadge from './NetBadge.svelte';

	let {
		m,
		job,
		canAct,
		canManage = canAct,
		ownerName,
		showOwner,
		isMine,
		fresh = false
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
	} = $props();

	const kind = $derived(kindOf(m.os, m.gpu));
	const look = $derived(machineStatus(m.state, job));
	const busy = $derived(look.tone === 'busy' || TRANSIENT_STATES.includes(m.state));
	const terminal = $derived(opensTerminal(m));
	const pct = $derived(
		job?.progress !== null && job?.progress !== undefined ? Math.round(job.progress * 100) : null
	);
	const href = $derived(`/machines/${m.id}`);
	const archived = $derived(m.state === 'archived');
	let archiveOpen = $state(false);
	let restoreOpen = $state(false);
	let deleteOpen = $state(false);

	// Reset to clean straight from the card (prototype rev 1): find the clean snapshot, then
	// open the same dialog as the machine page.
	let cleanSnap = $state<Snapshot | null>(null);
	let resetOpen = $state(false);
	async function openReset() {
		try {
			const list = await queryClient.fetchQuery({
				queryKey: keys.snapshots(m.id),
				queryFn: () => api.snapshots(m.id)
			});
			const clean = list.find((s) => s.name === 'clean');
			if (!clean) {
				toasts.error(
					`Couldn’t reset ${m.name} to clean`,
					'It has no snapshot named clean. Older and imported machines may not have one.',
					'Take a snapshot named clean on its Snapshots tab.'
				);
				return;
			}
			cleanSnap = clean;
			resetOpen = true;
		} catch (e) {
			const u = toUiError(e, `Couldn’t reset ${m.name} to clean`);
			toasts.error(u.title, u.detail, u.hint);
		}
	}

	const menu: MenuItem[] = $derived.by(() => {
		const items: MenuItem[] = [];
		if (m.state === 'running') {
			items.push({ label: 'Stop', run: () => void stopMachine(m) });
			items.push({ label: 'Restart', run: () => void rebootMachine(m) });
		}
		if (canManage) items.push({ label: 'Reset to clean…', run: () => void openReset() });
		if (canManage && !archiveBlocker(m))
			items.push({ label: 'Archive…', run: () => (archiveOpen = true) });
		items.push({ label: 'Snapshots and more', run: () => void goto(`${href}?tab=snapshots`) });
		return items;
	});
	const hasMenu = $derived(canAct && !busy && (m.state === 'running' || m.state === 'stopped'));
	// WP-22: when it deletes itself, and the last hour before an idle stop.
	const lifecycle = lifecycleQuery();
	const expiry = $derived(expiryChip(m, lifecycle.data, clock.now));
	const idleSoon = $derived(busy ? null : idleWarning(m, clock.now));
</script>

<article
	class="card"
	aria-labelledby="m-{m.id}"
	style="padding:14px;display:flex;flex-direction:column;gap:12px;{fresh
		? 'border-color:var(--primary);box-shadow:0 0 0 3px color-mix(in srgb, var(--primary) 25%, transparent)'
		: look.tone === 'err'
			? 'border-color:color-mix(in srgb, var(--status-error) 55%, var(--border))'
			: ''}"
>
	<!-- Preview: a sketch of what's on the screen, or the state when there's no screen. -->
	<div
		aria-hidden="true"
		class="pv pv-{busy
			? 'busy'
			: archived
				? 'arch'
				: look.tone === 'run'
					? `run-${terminal ? 'term' : kind}`
					: look.tone}"
	>
		{#if busy}
			<div class="fill" style:height="{pct ?? 30}%"></div>
			{#if pct !== null}<span class="num pct">{pct}%</span>{/if}
		{:else if look.tone === 'run'}
			{#if terminal}
				<div class="term">
					<span style="width:46%;background:#3CCB7F"></span><span style="width:72%"></span><span
						style="width:64%"
					></span><span style="width:30%"></span><span style="width:52%;background:#3CCB7F"></span>
				</div>
			{:else}
				<div class="win">
					<div class="bar"></div>
					<div class="line" style="width:60%"></div>
					<div class="line" style="width:40%"></div>
				</div>
				<div class="win2"></div>
				<div class="task"></div>
			{/if}
		{:else if look.tone === 'err'}
			<Icon name="warning" size={24} />
		{:else if archived}
			<Icon name="archive" size={24} />
		{:else}
			<Icon name="stop" size={22} />
		{/if}
	</div>

	<div style="display:flex;gap:10px;align-items:flex-start">
		<OsIcon {kind} size="sm" />
		<div style="flex:1;min-width:0">
			<h3
				id="m-{m.id}"
				style="font-family:var(--font-sans);letter-spacing:0;font-size:15px;overflow-wrap:anywhere"
			>
				<a {href} style="color:var(--foreground);text-decoration:none">{m.name}</a>
			</h3>
			<div style="font-size:12.5px;color:var(--muted-foreground)">
				{osLabel(m)}, {sizeLine(m.resources)}
			</div>
		</div>
	</div>

	<div class="row" style="gap:6px">
		<StatusBadge {look} />
		{#if fresh}<span class="chip accent">New</span>{/if}
		{#if m.imported}<span class="chip">Imported</span>{/if}
		{#if m.gpu}<span class="chip">Graphics card</span>{/if}
		{#if m.shared}<span class="chip">Shared</span>{/if}
		<NetBadge {m} />
		{#if expiry}<span class="chip warn">{expiry}</span>{/if}
		{#if idleSoon}<span class="chip warn">{idleSoon}</span>{/if}
	</div>

	{#if busy}
		<div class="stack" style="gap:6px">
			<div style="display:flex;justify-content:space-between;font-size:12.5px;gap:8px">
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
		<div
			style="font-size:12.5px;color:var(--muted-foreground);display:flex;justify-content:space-between;gap:8px"
		>
			<span class="mono">{m.ip_address ?? 'Getting an address…'}</span>
			<span style="text-align:right">
				Agent: {m.agent_installed ? 'installed' : 'not installed'}
			</span>
		</div>
	{:else if look.tone === 'err'}
		<p style="font-size:13px;line-height:1.45">
			Something went wrong. See details; starting it again often fixes it.
		</p>
	{:else if archived}
		<p style="font-size:12.5px" class="muted">
			Archived{m.archive
				? ` ${ago(m.archive.archived_at)}, ${diskSize(m.archive.size_bytes)} on the archive drive`
				: ''}. Restore it to use it again.
		</p>
	{:else if m.state === 'unknown'}
		<p style="font-size:12.5px" class="muted">State unknown. Checking again every few seconds.</p>
	{:else if m.state === 'paused'}
		<p style="font-size:12.5px" class="muted">Paused. Still holds its RAM.</p>
	{:else}
		<p style="font-size:12.5px" class="muted">{stoppedText(m)} Uses no RAM.</p>
	{/if}

	{#if showOwner}
		<div
			style="display:flex;gap:8px;align-items:center;font-size:12.5px;color:var(--muted-foreground)"
		>
			<span class="avatar sm" aria-hidden="true">{initials(ownerName)}</span>{ownerName}{isMine
				? ' (you)'
				: ''}
		</div>
	{/if}

	<div style="display:flex;gap:6px;flex-wrap:wrap;margin-top:auto;align-items:center">
		{#if archived && !busy}
			{#if canManage}
				<button type="button" class="btn btn-sec btn-sm" onclick={() => (restoreOpen = true)}>
					<Icon name="undo" />Restore…
				</button>
				<button type="button" class="btn btn-gh btn-sm" onclick={() => (deleteOpen = true)}>
					Delete…
				</button>
			{/if}
			<a class="btn btn-gh btn-sm" {href}>Details</a>
		{:else if !canAct}
			<a class="btn btn-gh btn-sm" {href}>View details</a>
			<span class="xs muted">Not shared. Only {firstName(ownerName)} and admins can open it.</span>
		{:else if busy}
			<a class="btn btn-sec btn-sm" {href}>Watch progress</a>
		{:else if look.tone === 'run'}
			<a class="btn btn-pri btn-sm" href="{href}/console">
				<Icon name={terminal ? 'terminal' : 'desktop'} />{terminal
					? 'Open terminal'
					: 'Open desktop'}
			</a>
			<a class="btn btn-gh btn-sm" {href}>Details</a>
		{:else if look.tone === 'err'}
			<button type="button" class="btn btn-sec btn-sm" onclick={() => startMachine(m)}>
				Try again
			</button>
			<a class="btn btn-gh btn-sm" {href}>Show details</a>
		{:else if m.state === 'stopped'}
			<button type="button" class="btn btn-pri btn-sm" onclick={() => startMachine(m)}>
				<Icon name="play" />Start
			</button>
			<a class="btn btn-gh btn-sm" {href}>Details</a>
		{:else}
			<a class="btn btn-sec btn-sm" {href}>Details</a>
		{/if}
		{#if hasMenu}
			<span style="margin-left:auto">
				<Menu label="More actions for {m.name}" items={menu} size="sm" />
			</span>
		{/if}
	</div>
	{#if cleanSnap}<RevertDialog bind:open={resetOpen} {m} snapshot={cleanSnap} />{/if}
	{#if canManage && archived}
		<RestoreDialog bind:open={restoreOpen} {m} />
		<DeleteDialog bind:open={deleteOpen} {m} snapshots={undefined} ondeleted={() => {}} />
	{:else if canManage && archiveOpen}
		<ArchiveDialog bind:open={archiveOpen} {m} snapshots={undefined} />
	{/if}
</article>

<style>
	.pv {
		height: 124px;
		border-radius: 8px;
		position: relative;
		overflow: hidden;
		border: 1px solid var(--border);
		background: var(--muted);
		display: grid;
		place-items: center;
		color: var(--muted-foreground);
	}
	.pv-arch {
		background: repeating-linear-gradient(
			135deg,
			var(--muted) 0 10px,
			color-mix(in srgb, var(--muted) 70%, var(--card)) 10px 20px
		);
	}
	.pv-err {
		background: var(--status-error-soft);
		color: var(--status-error);
	}
	.pv-run-win {
		background: var(--os-windows-soft);
		--tint: var(--os-windows);
	}
	.pv-run-linux {
		background: var(--os-linux-soft);
		--tint: var(--os-linux);
	}
	.pv-run-mac {
		background: var(--os-macos-soft);
		--tint: var(--os-macos);
	}
	.pv-run-gpu {
		background: #0c1407;
		--tint: #a8e05a;
	}
	.pv-run-term {
		background: var(--console-background);
	}
	.win {
		position: absolute;
		left: 14px;
		top: 14px;
		width: 46%;
		height: 58px;
		border-radius: 5px;
		background: var(--card);
		box-shadow: var(--shadow-sm);
	}
	.win .bar {
		height: 9px;
		border-radius: 5px 5px 0 0;
		background: var(--tint);
	}
	.win .line {
		margin: 8px 8px 0;
		height: 5px;
		border-radius: 3px;
		background: var(--muted);
	}
	.win2 {
		position: absolute;
		right: 16px;
		top: 32px;
		width: 34%;
		height: 48px;
		border-radius: 5px;
		background: var(--card);
		opacity: 0.85;
		box-shadow: var(--shadow-sm);
	}
	.task {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		height: 16px;
		background: color-mix(in srgb, var(--foreground) 14%, transparent);
	}
	.term {
		position: absolute;
		inset: 12px 14px;
		display: flex;
		flex-direction: column;
		gap: 7px;
	}
	.term span {
		height: 5px;
		border-radius: 2px;
		background: rgb(201 209 228 / 0.45);
	}
	.fill {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		background: color-mix(in srgb, var(--primary) 22%, var(--muted));
		transition: height var(--duration-slow) var(--ease-standard);
	}
	.pct {
		position: absolute;
		left: 12px;
		top: 10px;
		font: 600 22px/1 var(--font-display);
		color: var(--foreground);
	}
</style>
