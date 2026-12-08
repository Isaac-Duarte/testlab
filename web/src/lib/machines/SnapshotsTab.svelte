<script lang="ts">
	import type { CreateQueryResult } from '@tanstack/svelte-query';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { deleteSnapshot, takeSnapshot } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { dateTime, gb, utcTitle } from '#lib/domain/format.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { checkSnapshotName, firstFree } from '#lib/domain/names.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Tip from '#lib/ui/Tip.svelte';
	import RevertDialog, { CLEAN_MEANS } from './RevertDialog.svelte';

	let {
		m,
		canUse,
		canManage,
		query,
		formOpen = $bindable(false)
	}: { m: Machine; canUse: boolean; canManage: boolean; query: CreateQueryResult<Snapshot[]>; formOpen?: boolean } = $props();
	const session = getSession();
	/** "by Dana Kim, 1.2 GB" from the snapshot's metadata (each part only when known). */
	function meta(s: Snapshot): string {
		const by = s.created_by ? `by ${s.created_by === session.me.login ? 'you' : s.created_by}` : '';
		const size = s.size_bytes != null ? gb(Math.max(1, Math.round(s.size_bytes / 1048576))) : '';
		return [by, size].filter(Boolean).join(', ');
	}

	const list = $derived([...(query.data ?? [])].sort((a, b) => b.created_at.localeCompare(a.created_at)));
	const names = $derived(list.map((s) => s.name));
	const current = $derived(list.find((s) => s.is_current));
	const blocked = $derived(m.state === 'creating' || m.state === 'deleting');
	const working = $derived(!!jobs.activeFor(m.id));
	const agentSnap = $derived(list.find((s) => s.name === 'agent-installed'));
	const justSaved = (s: Snapshot) => Date.now() - Date.parse(s.created_at) < 10 * 60_000;

	let name = $state('');
	let desc = $state('');
	let touched = $state(false);
	let nameInput = $state<HTMLInputElement>();
	const check = $derived(checkSnapshotName(name, names));

	$effect(() => {
		if (formOpen) {
			name = firstFree('before-change', names);
			desc = '';
			touched = false;
			queueMicrotask(() => nameInput?.select());
		}
	});

	async function save(e: SubmitEvent) {
		e.preventDefault();
		touched = true;
		if (!check.ok) return;
		const job = await takeSnapshot(m, name.trim(), desc.trim());
		if (job) formOpen = false;
	}

	let revertTo = $state<Snapshot | null>(null);
	let revertOpen = $state(false);
	let deleting = $state<Snapshot | null>(null);
	let deleteOpen = $state(false);
</script>

<div class="split">
	<section class="card pad grow stack" style="gap:18px" aria-labelledby="snaps-t">
		<div style="display:flex;justify-content:space-between;gap:12px;align-items:flex-start;flex-wrap:wrap">
			<div>
				<h2 id="snaps-t" class="sec-title">Snapshots</h2>
				<p class="sm muted" style="margin-top:2px">Newest first. Take one before a risky change, then go back to it in one click.</p>
			</div>
			{#if canUse && !formOpen}
				{#if blocked}
					<Tip text="You can take snapshots once the machine has finished being set up.">
						<button type="button" class="btn btn-sec" disabled><Icon name="snapshot" />Take snapshot</button>
					</Tip>
				{:else}
					<button type="button" class="btn btn-sec" onclick={() => (formOpen = true)}><Icon name="snapshot" />Take snapshot</button>
				{/if}
			{/if}
		</div>

		{#if formOpen}
			<form onsubmit={save} style="border:1px solid var(--border);border-radius:10px;padding:16px;display:grid;grid-template-columns:repeat(auto-fit,minmax(200px,1fr));gap:14px;align-items:start;background:var(--muted)">
				<div class="field">
					<label class="label" for="snap-name">Name</label>
					<input id="snap-name" class="input mono {touched && !check.ok ? 'bad' : ''}" bind:this={nameInput} bind:value={name} oninput={() => (touched = true)} spellcheck="false" autocomplete="off" aria-describedby="snap-name-help" aria-invalid={touched && !check.ok} />
					<span id="snap-name-help" class="help {touched && !check.ok ? 'err' : ''}">
						{#if touched && !check.ok}<Icon name="warning" size={14} />{check.message}
							{#if check.suggestion}<button type="button" class="link-btn" onclick={() => (name = check.suggestion ?? name)}>Use it</button>{/if}
						{:else}Letters, numbers, dots and dashes, e.g. before-update.{/if}
					</span>
				</div>
				<div class="field">
					<label class="label" for="snap-desc">What’s about to change <span class="opt">(optional)</span></label>
					<input id="snap-desc" class="input" bind:value={desc} placeholder="e.g. Before the agent upgrade" maxlength="500" />
				</div>
				<div class="row" style="grid-column:1 / -1">
					<button type="submit" class="btn btn-pri">Save snapshot</button>
					<button type="button" class="btn btn-gh" onclick={() => (formOpen = false)}>Cancel</button>
					<span class="xs muted">Takes about 20 s. The machine keeps running.</span>
				</div>
			</form>
		{/if}

		{#if query.isPending}
			<div class="stack" style="gap:14px" aria-busy="true">
				{#each [1, 2, 3] as i (i)}<div class="stack" style="gap:6px"><Skeleton w="40%" h="16px" /><Skeleton w="70%" h="12px" /></div>{/each}
			</div>
		{:else if query.isError}
			<ErrorNote error={query.error} context="Couldn’t load the snapshots" onretry={() => query.refetch()} />
		{:else}
			<ol class="plain timeline">
				<li class="now">
					<span class="dot" aria-hidden="true"></span>
					<div class="body">
						<div class="stack" style="gap:3px;flex:1 1 260px">
							<span style="font-weight:600">Now</span>
							<span class="sm">{current ? `Started from “${current.name}”. Changes since then aren’t saved in any snapshot.` : list.length ? 'Not saved in any snapshot.' : 'The machine as it is right now.'}</span>
							<span class="xs muted">The machine as it is right now</span>
						</div>
					</div>
				</li>
				{#each list as s (s.name)}
					{@const clean = s.name === 'clean'}
					{@const delLabel = clean ? 'The clean snapshot can’t be deleted: Reset to clean needs it' : `Delete snapshot ${s.name}`}
					<li class={clean ? 'clean' : ''}>
						<span class="dot" aria-hidden="true"></span>
						<div class="body">
							<div class="stack" style="gap:3px;flex:1 1 260px;min-width:0">
								<div class="row" style="gap:8px">
									<span class="mono" style="font-weight:600;overflow-wrap:anywhere">{s.name}</span>
									{#if clean}<span class="chip ok">Clean</span>{/if}
									{#if justSaved(s) && !clean}<span class="chip accent">Just saved</span>{/if}
								</div>
								{#if s.description}<span class="sm">{s.description}</span>{/if}
								<span class="xs muted"><span title={utcTitle(s.created_at)}>{dateTime(s.created_at)}</span>{#if meta(s)}<span>, {meta(s)}</span>{/if}</span>
							</div>
							{#if canManage}
								<div class="row" style="gap:6px">
									<button type="button" class="btn btn-sec btn-sm" disabled={working || blocked} onclick={() => ((revertTo = s), (revertOpen = true))}>{clean ? 'Reset to clean' : 'Go back to this'}</button>
									<Tip text={delLabel}>
										<button type="button" class="btn btn-gh btn-sm btn-icon" aria-label={delLabel} aria-disabled={clean || working} onclick={() => !clean && !working && ((deleting = s), (deleteOpen = true))}><Icon name="trash" size={15} /></button>
									</Tip>
								</div>
							{/if}
						</div>
					</li>
				{/each}
			</ol>
			{#if list.length === 0}
				<p class="sm muted">No snapshots yet. Take one before a risky change, then go back to it in one click.</p>
			{/if}
			{#if working && canManage}<p class="xs muted">Something is running on this machine. Going back and deleting are available again when it finishes.</p>{/if}
		{/if}
		{#if !canUse}
			<p class="sm muted">Only the owner and admins can take, go back to or delete this machine’s snapshots, because it isn’t shared with the team.</p>
		{:else if !canManage}
			<p class="sm muted">You can take snapshots of this shared machine. Going back to one or deleting one stays with the owner and admins.</p>
		{/if}
	</section>

	<aside class="card pad side-col stack" style="gap:12px" aria-labelledby="goback-t">
		<h2 id="goback-t" class="sec-title">What “go back” does</h2>
		<ul class="plain stack" style="gap:12px;font-size:13.5px">
			<li style="display:flex;gap:10px"><span style="color:var(--primary);flex:none;margin-top:2px"><Icon name="undo" size={14} stroke={2.4} /></span><span>The machine’s disk and memory return to the moment of the snapshot, like an undo for the whole computer.</span></li>
			<li style="display:flex;gap:10px"><span style="color:var(--status-busy);flex:none;margin-top:2px"><Icon name="warning" size={14} stroke={2.4} /></span><span>Anything you did after it is lost. We offer to snapshot the current state first, so you can come back.</span></li>
			<li style="display:flex;gap:10px"><span style="color:var(--status-running);flex:none;margin-top:2px"><Icon name="check" size={14} stroke={2.6} /></span><span>Your other snapshots stay. Going back never deletes one.</span></li>
		</ul>
		<div class="note"><span>{CLEAN_MEANS} <b style="font-weight:600">Reset to clean</b> goes back to it.</span></div>
		{#if agentSnap && canManage}
			<div class="note info" style="flex-direction:column;gap:8px">
				<span>Want a fresh machine that still has the agent? Go back to <b class="mono" style="font-weight:600">agent-installed</b>.</span>
				<button type="button" class="btn btn-sec btn-sm" style="align-self:flex-start" disabled={working} onclick={() => ((revertTo = agentSnap ?? null), (revertOpen = true))}>Go back to agent-installed</button>
			</div>
		{/if}
	</aside>
</div>

{#if revertTo}
	<RevertDialog bind:open={revertOpen} {m} snapshot={revertTo} />
{/if}

{#if deleting}
	{@const s = deleting}
	<Dialog bind:open={deleteOpen} alert title="Delete snapshot “{s.name}”?" description="You won’t be able to go back to it afterwards. The machine itself doesn’t change, and your other snapshots stay.">
		{#snippet actions()}
			<button type="button" class="btn btn-gh" onclick={() => (deleteOpen = false)}>Keep snapshot</button>
			<button
				type="button"
				class="btn btn-des"
				onclick={() => {
					deleteOpen = false;
					void deleteSnapshot(m, s.name);
				}}>Delete snapshot</button
			>
		{/snippet}
	</Dialog>
{/if}

<style>
	.timeline {
		display: flex;
		flex-direction: column;
	}
	.timeline li {
		display: grid;
		grid-template-columns: 28px minmax(0, 1fr);
		gap: 14px;
		position: relative;
	}
	.timeline li::before {
		content: '';
		position: absolute;
		left: 13px;
		top: 0;
		bottom: 0;
		width: 2px;
		background: var(--border);
	}
	.timeline li:first-child::before {
		top: 22px;
	}
	.timeline li:last-child::before {
		bottom: calc(100% - 22px);
	}
	.dot {
		position: relative;
		justify-self: center;
		margin-top: 16px;
		width: 12px;
		height: 12px;
		border-radius: 9999px;
		background: var(--card);
		border: 2px solid var(--input);
		box-shadow: 0 0 0 4px var(--card);
	}
	.now .dot {
		width: 14px;
		height: 14px;
		border: 0;
		background: var(--primary);
	}
	.clean .dot {
		border: 0;
		background: var(--status-running);
	}
	.body {
		padding: 10px 0 14px;
		display: flex;
		justify-content: space-between;
		gap: 12px;
		align-items: flex-start;
		flex-wrap: wrap;
		border-bottom: 1px solid var(--border);
	}
	.timeline li:last-child .body {
		border-bottom: 0;
	}
</style>
