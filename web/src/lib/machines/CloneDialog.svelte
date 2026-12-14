<script lang="ts">
	import { goto } from '$app/navigation';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { cloneMachine } from '#lib/data/actions.js';
	import { getSession, machinesQuery } from '#lib/data/queries.svelte.js';
	import { gb } from '#lib/domain/format.js';
	import { checkMachineName, firstFree, slugify } from '#lib/domain/names.js';
	import ActionDialog from '#lib/ui/ActionDialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		m,
		snapshot = null
	}: { open?: boolean; m: Machine; snapshot?: string | null } = $props();

	const session = getSession();
	const machines = machinesQuery();
	const taken = $derived(
		(machines.data ?? []).filter((x) => x.owner_id === session.me.id).map((x) => x.name)
	);

	let name = $state('');
	let start = $state(false);
	let expiryDays = $state('');
	let notes = $state('');
	let touched = $state(false);
	let nameInput = $state.raw<HTMLInputElement>();
	const check = $derived(checkMachineName(name, taken));

	$effect(() => {
		if (!open) return;
		const base = slugify(snapshot ? `${m.name}-${snapshot}` : `${m.name}-copy`) || 'clone';
		name = firstFree(base, taken);
		start = false;
		expiryDays = '';
		notes = '';
		touched = false;
		queueMicrotask(() => nameInput?.select());
	});
</script>

<ActionDialog
	bind:open
	title={snapshot ? `Fork from “${snapshot}”` : `Clone ${m.name}`}
	description={snapshot
		? `Creates an independent copy of ${m.name} at snapshot “${snapshot}”.`
		: `Creates an independent copy of ${m.name}’s current state.`}
	confirmLabel={snapshot
		? start
			? 'Fork and start'
			: 'Fork machine'
		: start
			? 'Clone and start'
			: 'Clone machine'}
	busyLabel="Cloning…"
	confirmIcon="fork"
	confirmDisabled={!check.ok}
	errorContext="Couldn’t clone {m.name}"
	onconfirm={async () => {
		touched = true;
		if (!check.ok) return false;
		const days = expiryDays ? Number(expiryDays) : null;
		const expires_at =
			days && Number.isFinite(days)
				? new Date(Date.now() + days * 24 * 60 * 60 * 1000).toISOString()
				: null;
		const res = await cloneMachine(m, {
			name: name.trim(),
			snapshot: snapshot ?? undefined,
			start,
			notes: notes.trim() || undefined,
			expires_at
		});
		void goto(`/machines/${res.machine.id}`);
	}}
>
	<div class="field">
		<label class="label" for="clone-name">New machine name</label>
		<input
			id="clone-name"
			class="input mono {touched && !check.ok ? 'bad' : ''}"
			bind:this={nameInput}
			bind:value={name}
			oninput={() => (touched = true)}
			maxlength="48"
			spellcheck="false"
			autocomplete="off"
			required
			aria-describedby="clone-name-help"
			aria-invalid={touched && !check.ok}
		/>
		<span id="clone-name-help" class="help {touched && !check.ok ? 'err' : ''}">
			{#if touched && !check.ok}
				<Icon name="warning" size={14} />{check.message}
				{#if check.suggestion}
					<button type="button" class="link-btn" onclick={() => (name = check.suggestion ?? name)}>
						Use it
					</button>
				{/if}
			{:else}
				Letters, numbers, dots, dashes or underscores (up to 48 characters).
			{/if}
		</span>
	</div>

	<label class="check boxed">
		<input type="checkbox" bind:checked={start} />
		<span>
			<span class="label">Start after cloning</span>
			<span class="help" style="display:block;margin-top:2px">
				Needs {gb(m.resources.memory_mib)} of free RAM and a running-machine slot. Leave off to keep it
				stopped.
			</span>
		</span>
	</label>

	<div class="field">
		<label class="label" for="clone-expiry">Auto-delete <span class="opt">(optional)</span></label>
		<select id="clone-expiry" class="input" bind:value={expiryDays}>
			<option value="">Keep until deleted</option>
			<option value="7">After 7 days</option>
			<option value="14">After 14 days</option>
			<option value="30">After 30 days</option>
		</select>
	</div>

	<div class="field">
		<label class="label" for="clone-notes">Notes <span class="opt">(optional)</span></label>
		<textarea
			id="clone-notes"
			class="input"
			rows="2"
			maxlength="4000"
			bind:value={notes}
			placeholder="What this fork is for"></textarea>
	</div>

	<p class="xs muted" style="margin:0">
		Uses up to {m.resources.disk_gib} GB of disk quota. The clone is independent: changing or deleting
		either machine won’t affect the other.
	</p>
</ActionDialog>
