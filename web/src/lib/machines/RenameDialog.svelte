<script lang="ts">
	// Rename a machine's display name in Testlab (owner or admin).
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { renameMachine } from '#lib/data/actions.js';
	import { machinesQuery } from '#lib/data/queries.svelte.js';
	import { checkMachineName } from '#lib/domain/names.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		m
	}: {
		open?: boolean;
		m: Machine;
	} = $props();

	const machines = machinesQuery();
	const taken = $derived(
		(machines.data ?? [])
			.filter((x) => x.owner_id === m.owner_id && x.id !== m.id)
			.map((x) => x.name)
	);

	let name = $state('');
	let touched = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let nameInput = $state.raw<HTMLInputElement>();

	const trimmed = $derived(name.trim());
	const unchanged = $derived(trimmed === m.name);
	const check = $derived(checkMachineName(name, taken));

	let wasOpen = false;
	$effect(() => {
		const isOpen = open;
		if (isOpen && !wasOpen) {
			name = untrack(() => m.name);
			touched = false;
			error = null;
			queueMicrotask(() => nameInput?.select());
		}
		wasOpen = isOpen;
	});

	async function submit(e?: SubmitEvent) {
		e?.preventDefault();
		touched = true;
		if (busy || unchanged || !check.ok) return;
		busy = true;
		error = null;
		try {
			await renameMachine(m, trimmed);
			open = false;
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	title="Rename {m.name}"
	description="Changes the display name in Testlab. The guest hostname stays the same."
>
	<form class="stack sm" style="gap:14px" onsubmit={submit}>
		<div class="field min-0">
			<label class="label" for="rename-name">Machine name</label>
			<input
				id="rename-name"
				class="input mono {touched && !check.ok ? 'bad' : ''}"
				bind:this={nameInput}
				bind:value={name}
				oninput={() => (touched = true)}
				maxlength="48"
				spellcheck="false"
				autocomplete="off"
				required
				aria-describedby="rename-name-help"
				aria-invalid={touched && !check.ok}
			/>
			<span id="rename-name-help" class="help wrap-any {touched && !check.ok ? 'err' : ''}">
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

		{#if error}
			<ErrorNote {error} context="Couldn’t rename {m.name}" />
		{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button
			type="button"
			class="btn btn-pri"
			disabled={busy || unchanged || !check.ok}
			onclick={() => void submit()}
		>
			<Icon name="edit" />{busy ? 'Renaming…' : 'Rename'}
		</button>
	{/snippet}
</Dialog>
