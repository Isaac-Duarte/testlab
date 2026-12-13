<script lang="ts">
	import { untrack } from 'svelte';
	import type { CreateQueryResult } from '@tanstack/svelte-query';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { deleteSnapshot, takeSnapshot } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { dateTime, utcTitle } from '#lib/domain/format.js';
	import {
		CLEAN_MEANS,
		CLEAN_MEANS_WITH_PACKS,
		nowLines,
		snapshotMeta
	} from '#lib/domain/snapshots.js';
	import { catalogQuery, getSession } from '#lib/data/queries.svelte.js';
	import { estimateText } from '#lib/domain/catalog.js';
	import { checkSnapshotName, firstFree } from '#lib/domain/names.js';
	import { beforePackSnapshots } from '#lib/domain/packs.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Tip from '#lib/ui/Tip.svelte';
	import RevertDialog from './RevertDialog.svelte';

	let {
		m,
		canUse,
		canManage,
		nodeOffline = false,
		query,
		formOpen = $bindable(false),
		onfork
	}: {
		m: Machine;
		canUse: boolean;
		canManage: boolean;
		nodeOffline?: boolean;
		query: CreateQueryResult<Snapshot[]>;
		formOpen?: boolean;
		onfork?: (snapshotName: string) => void;
	} = $props();
	const session = getSession();
	// How long a snapshot takes on this host (the catalog's 20 s until it has history).
	const cat = catalogQuery();
	const snapTakes = $derived(
		estimateText(cat.data?.os.find((o) => o.id === m.os_variant)?.snapshot, 20)
	);
	/** "by Dana Kim, 1.2 GB" from the snapshot's metadata (each part only when known). */
	const meta = (s: Snapshot) => snapshotMeta(s, session.me.login, (l) => session.nameOfLogin(l));

	const list = $derived(
		[...(query.data ?? [])].sort((a, b) => b.created_at.localeCompare(a.created_at))
	);
	const cleanSnap = $derived(list.find((s) => s.name === 'clean'));
	const cleanMeans = $derived(
		(cleanSnap?.clean_packs?.length ?? 0) > 0 ? CLEAN_MEANS_WITH_PACKS : CLEAN_MEANS
	);
	const names = $derived(list.map((s) => s.name));
	const current = $derived(list.find((s) => s.is_current));
	const blocked = $derived(m.state === 'creating' || m.state === 'deleting');
	const blockedReason = $derived(
		nodeOffline
			? 'Node is offline.'
			: blocked
				? 'Available once setup finishes.'
				: m.state === 'hibernated'
					? 'Resume or discard saved state before taking a snapshot.'
					: ''
	);
	const working = $derived(!!jobs.activeFor(m.id));
	const packSnaps = $derived(beforePackSnapshots(list));
	const now = $derived(nowLines(current, list.length));
	const justSaved = (s: Snapshot) => Date.now() - Date.parse(s.created_at) < 10 * 60_000;

	let name = $state('');
	let desc = $state('');
	let touched = $state(false);
	let saving = $state(false);
	let nameInput = $state<HTMLInputElement>();
	const check = $derived(checkSnapshotName(name, names));

	let wasOpen = false;
	$effect(() => {
		if (formOpen && !wasOpen) {
			name = firstFree(
				'before-change',
				untrack(() => names)
			);
			desc = '';
			touched = false;
			queueMicrotask(() => nameInput?.select());
		}
		wasOpen = formOpen;
	});

	async function save(e: SubmitEvent) {
		e.preventDefault();
		touched = true;
		if (!check.ok || saving) return;
		saving = true;
		const job = await takeSnapshot(m, name.trim(), desc.trim());
		saving = false;
		if (job) formOpen = false;
	}

	let revertTo = $state<Snapshot | null>(null);
	let revertOpen = $state(false);
	let deleting = $state<Snapshot | null>(null);
	let deleteOpen = $state(false);
</script>

<div class="split">
	<section class="card pad grow stack" style="gap:18px" aria-labelledby="snaps-t">
		<div
			style="display:flex;justify-content:space-between;gap:12px;align-items:flex-start;flex-wrap:wrap"
		>
			<div>
				<h2 id="snaps-t" class="sec-title">Snapshots</h2>
				<p class="sm muted" style="margin-top:2px">Newest first.</p>
			</div>
			{#if canUse && !formOpen}
				{#if blockedReason}
					<Tip text={blockedReason}>
						<button type="button" class="btn btn-sec" disabled>
							<Icon name="snapshot" />Take snapshot
						</button>
					</Tip>
				{:else}
					<button type="button" class="btn btn-sec" onclick={() => (formOpen = true)}>
						<Icon name="snapshot" />Take snapshot
					</button>
				{/if}
			{/if}
		</div>

		{#if formOpen}
			<form
				class="tray-in"
				onsubmit={save}
				style="border:1px solid var(--border);border-radius:10px;padding:16px;display:grid;grid-template-columns:repeat(auto-fit,minmax(200px,1fr));gap:14px;align-items:start;background:var(--muted)"
			>
				<div class="field">
					<label class="label" for="snap-name">Name</label>
					<input
						id="snap-name"
						class="input mono {touched && !check.ok ? 'bad' : ''}"
						bind:this={nameInput}
						bind:value={name}
						oninput={() => (touched = true)}
						spellcheck="false"
						autocomplete="off"
						aria-describedby="snap-name-help"
						aria-invalid={touched && !check.ok}
					/>
					<span id="snap-name-help" class="help {touched && !check.ok ? 'err' : ''}">
						{#if touched && !check.ok}<Icon name="warning" size={14} />{check.message}
							{#if check.suggestion}<button
									type="button"
									class="link-btn"
									onclick={() => (name = check.suggestion ?? name)}
								>
									Use it
								</button>{/if}
						{:else}Letters, numbers, dots and dashes.{/if}
					</span>
				</div>
				<div class="field">
					<label class="label" for="snap-desc">
						What’s about to change <span class="opt">(optional)</span>
					</label>
					<input
						id="snap-desc"
						class="input"
						bind:value={desc}
						placeholder="Before the agent upgrade"
						maxlength="500"
					/>
				</div>
				<div class="row" style="grid-column:1 / -1">
					<button type="submit" class="btn btn-sec" disabled={saving}>
						{saving ? 'Saving…' : 'Save snapshot'}
					</button>
					<button
						type="button"
						class="btn btn-gh"
						disabled={saving}
						onclick={() => (formOpen = false)}
					>
						Cancel
					</button>
					<span class="xs muted">Takes {snapTakes}. The machine keeps running.</span>
				</div>
			</form>
		{/if}

		{#if query.isPending}
			<div class="stack" style="gap:14px" aria-busy="true">
				{#each [1, 2, 3] as i (i)}<div class="stack" style="gap:6px">
						<Skeleton w="40%" h="16px" /><Skeleton w="70%" h="12px" />
					</div>{/each}
			</div>
		{:else if query.isError}
			<ErrorNote
				error={query.error}
				context="Couldn’t load the snapshots"
				onretry={() => query.refetch()}
			/>
		{:else}
			<ol class="plain timeline">
				<li class="now">
					<span class="dot" aria-hidden="true"></span>
					<div class="body">
						<div class="stack" style="gap:3px;flex:1 1 260px">
							<span style="font-weight:600">Now</span>
							{#if now.line}<span class="sm">{now.line}</span>{/if}
							<span class="xs muted">{now.sub}</span>
						</div>
					</div>
				</li>
				{#each list as s, idx (s.name)}
					{@const clean = s.name === 'clean'}
					{@const delLabel = clean
						? 'The clean snapshot can’t be deleted: Reset to clean needs it'
						: `Delete snapshot ${s.name}`}
					<li class="reveal-rise" class:clean class:current={s.is_current} style="--i:{idx}">
						<span class="dot" aria-hidden="true"></span>
						<div class="body">
							<div class="stack" style="gap:3px;flex:1 1 260px;min-width:0">
								<div class="row" style="gap:8px">
									<span class="mono" style="font-weight:600;overflow-wrap:anywhere">{s.name}</span>
									{#if clean}<span class="chip ok">Clean</span>{/if}
									{#if justSaved(s) && !clean}<span class="chip accent">Just saved</span>{/if}
								</div>
								{#if s.description}<span class="sm" style="overflow-wrap:anywhere">
										{s.description}
									</span>{/if}
								<span class="xs muted">
									<span title={utcTitle(s.created_at)}>
										{dateTime(s.created_at)}
									</span>{#if meta(s)}<span>, {meta(s)}</span>{/if}
								</span>
							</div>
							{#if canUse || canManage}
								<div class="row" style="gap:6px">
									{#if canUse && onfork}
										{#if m.state === 'hibernated'}
											<Tip text="Resume or discard saved state before forking.">
												<button type="button" class="btn btn-sec btn-sm" disabled>
													<Icon name="fork" size={14} />Fork
												</button>
											</Tip>
										{:else}
											<button
												type="button"
												class="btn btn-sec btn-sm"
												disabled={working || blocked || nodeOffline}
												onclick={() => onfork(s.name)}
											>
												<Icon name="fork" size={14} />Fork
											</button>
										{/if}
									{/if}
									{#if canManage}
										<button
											type="button"
											class="btn btn-sec btn-sm"
											disabled={working || blocked || nodeOffline}
											onclick={() => ((revertTo = s), (revertOpen = true))}
										>
											{clean ? 'Reset to clean' : 'Go back to this'}
										</button>
										<Tip text={delLabel}>
											<button
												type="button"
												class="btn btn-gh btn-sm btn-icon"
												aria-label={delLabel}
												aria-disabled={clean || working || nodeOffline}
												onclick={() =>
													!clean &&
													!working &&
													!nodeOffline &&
													((deleting = s), (deleteOpen = true))}
											>
												<Icon name="trash" size={15} />
											</button>
										</Tip>
									{/if}
								</div>
							{/if}
						</div>
					</li>
				{/each}
			</ol>
			{#if list.length === 0}
				<p class="sm muted">No snapshots yet. Take one before a risky change.</p>
			{/if}
			{#if working && canManage}<p class="xs muted">
					A job is running. Going back and deleting are available when it finishes.
				</p>{/if}
		{/if}
		{#if !canUse}
			<p class="sm muted">Not shared. Only the owner and admins can manage its snapshots.</p>
		{:else if !canManage}
			<p class="sm muted">
				You can take snapshots. Going back and deleting are limited to the owner and admins.
			</p>
		{/if}
	</section>

	<!-- Only for people who can go back (owner, admins): to anyone else it explains a button they don't have. -->
	{#if canManage}
		<aside class="card pad side-col stack" style="gap:12px" aria-labelledby="goback-t">
			<h2 id="goback-t" class="sec-title">What “go back” does</h2>
			<ul class="plain stack" style="gap:12px;font-size:13.5px">
				<li style="display:flex;gap:10px">
					<span style="color:var(--primary);flex:none;margin-top:2px">
						<Icon name="undo" size={14} stroke={2.4} />
					</span><span>Disk and memory return to the moment of the snapshot.</span>
				</li>
				<li style="display:flex;gap:10px">
					<span style="color:var(--status-busy);flex:none;margin-top:2px">
						<Icon name="warning" size={14} stroke={2.4} />
					</span><span>
						Later changes are lost, unless you snapshot the current state first (offered in the
						dialog).
					</span>
				</li>
				<li style="display:flex;gap:10px">
					<span style="color:var(--status-running);flex:none;margin-top:2px">
						<Icon name="check" size={14} stroke={2.6} />
					</span><span>Other snapshots are kept.</span>
				</li>
			</ul>
			<div class="note">
				<span>{cleanMeans} <b style="font-weight:600">Reset to clean</b> goes back to it.</span>
			</div>
			{#each packSnaps as ps (ps.snapshot.name)}
				<div class="note info" style="flex-direction:column;gap:8px">
					<span class="wrap-any">
						To test installing <b class="mono" style="font-weight:600">{ps.slug}</b> again, go back
						to <b class="mono" style="font-weight:600">{ps.snapshot.name}</b>.
					</span>
					<button
						type="button"
						class="btn btn-sec btn-sm pack-revert-btn"
						disabled={working}
						onclick={() => ((revertTo = ps.snapshot), (revertOpen = true))}
					>
						Go back to {ps.snapshot.name}
					</button>
				</div>
			{/each}
		</aside>
	{/if}
</div>

{#if revertTo}
	<RevertDialog bind:open={revertOpen} {m} snapshot={revertTo} />
{/if}

{#if deleting}
	{@const s = deleting}
	<Dialog
		bind:open={deleteOpen}
		alert
		title="Delete snapshot “{s.name}”?"
		description="You can’t go back to it afterwards. The machine and other snapshots are unchanged."
	>
		{#snippet actions()}
			<button type="button" class="btn btn-gh" onclick={() => (deleteOpen = false)}>
				Keep snapshot
			</button>
			<button
				type="button"
				class="btn btn-des"
				onclick={() => {
					deleteOpen = false;
					void deleteSnapshot(m, s.name);
				}}
			>
				Delete snapshot
			</button>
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
	.current .dot {
		border-color: var(--primary);
	}
	.clean .dot {
		border: 0;
		background: var(--status-running);
	}
	.body {
		position: relative;
		padding: 10px 0 14px;
		display: flex;
		justify-content: space-between;
		gap: 12px;
		align-items: flex-start;
		flex-wrap: wrap;
		border-bottom: 1px solid var(--border);
	}
	.current .body {
		padding-left: 12px;
	}
	.current .body::before {
		content: '';
		position: absolute;
		left: 0;
		top: 10px;
		bottom: 14px;
		width: 2.5px;
		border-radius: 9999px;
		background: var(--primary);
	}
	.timeline li:last-child .body {
		border-bottom: 0;
	}
	.pack-revert-btn {
		align-self: flex-start;
		max-width: 100%;
		height: auto;
		white-space: normal;
		text-align: left;
		overflow-wrap: anywhere;
		padding-block: 5px;
	}
</style>
