<script lang="ts">
	// Clone / fork a machine (current state or a specific snapshot) into a new independent machine.
	import { goto } from '$app/navigation';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { cloneMachine } from '#lib/data/actions.js';
	import { getSession, machinesQuery } from '#lib/data/queries.svelte.js';
	import { gb } from '#lib/domain/format.js';
	import { checkMachineName, firstFree, slugify } from '#lib/domain/names.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		m,
		snapshot = null
	}: {
		open?: boolean;
		m: Machine;
		/** Snapshot name to fork from; null clones the machine's current state. */
		snapshot?: string | null;
	} = $props();

	const session = getSession();
	const machines = machinesQuery();
	const taken = $derived(
		(machines.data ?? []).filter((x) => x.owner_id === session.me.id).map((x) => x.name)
	);

	let name = $state('');
	let start = $state(false);
	let expiryDays = $state<string>('');
	let notes = $state('');
	let touched = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let nameInput = $state<HTMLInputElement>();

	const check = $derived(checkMachineName(name, taken));

	$effect(() => {
		if (open) {
			const base = slugify(snapshot ? `${m.name}-${snapshot}` : `${m.name}-copy`) || 'clone';
			name = firstFree(base, taken);
			start = false;
			expiryDays = '';
			notes = '';
			touched = false;
			error = null;
			queueMicrotask(() => nameInput?.select());
		}
	});

	async function submit(e?: SubmitEvent) {
		e?.preventDefault();
		touched = true;
		if (busy || !check.ok) return;
		busy = true;
		error = null;
		try {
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
			open = false;
			void goto(`/machines/${res.machine.id}`);
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	title={snapshot ? `Fork from “${snapshot}”` : `Clone ${m.name}`}
	description={snapshot
		? `Creates an independent copy of ${m.name} at snapshot “${snapshot}”.`
		: `Creates an independent copy of ${m.name}’s current state.`}
>
	<form class="stack sm" style="gap:14px" onsubmit={submit}>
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
						<button
							type="button"
							class="link-btn"
							onclick={() => (name = check.suggestion ?? name)}
						>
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
					Needs {gb(m.resources.memory_mib)} of free RAM and a running-machine slot. Leave off to keep
					it stopped.
				</span>
			</span>
		</label>

		<div class="field">
			<label class="label" for="clone-expiry">
				Auto-delete <span class="opt">(optional)</span>
			</label>
			<select id="clone-expiry" class="input" bind:value={expiryDays}>
				<option value="">Keep until deleted</option>
				<option value="7">After 7 days</option>
				<option value="14">After 14 days</option>
				<option value="30">After 30 days</option>
			</select>
		</div>

		<div class="field">
			<label class="label" for="clone-notes">
				Notes <span class="opt">(optional)</span>
			</label>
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

		{#if error}
			<ErrorNote {error} context="Couldn’t clone {m.name}" />
		{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button
			type="button"
			class="btn btn-pri"
			disabled={busy || !check.ok}
			onclick={() => void submit()}
		>
			<Icon name="fork" />{busy
				? 'Cloning…'
				: snapshot
					? start
						? 'Fork and start'
						: 'Fork machine'
					: start
						? 'Clone and start'
						: 'Clone machine'}
		</button>
	{/snippet}
</Dialog>
