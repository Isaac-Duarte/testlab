<script lang="ts">
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { renameMachine } from '#lib/data/actions.js';
	import { machinesQuery } from '#lib/data/queries.svelte.js';
	import { checkMachineName } from '#lib/domain/names.js';
	import ActionDialog from '#lib/ui/ActionDialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), m }: { open?: boolean; m: Machine } = $props();

	const machines = machinesQuery();
	const taken = $derived(
		(machines.data ?? [])
			.filter((x) => x.owner_id === m.owner_id && x.id !== m.id)
			.map((x) => x.name)
	);

	let name = $state('');
	let touched = $state(false);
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
			queueMicrotask(() => nameInput?.select());
		}
		wasOpen = isOpen;
	});
</script>

<ActionDialog
	bind:open
	title="Rename {m.name}"
	description="Changes the display name in Testlab. The guest hostname stays the same."
	confirmLabel="Rename"
	busyLabel="Renaming…"
	confirmIcon="edit"
	confirmDisabled={unchanged || !check.ok}
	errorContext="Couldn’t rename {m.name}"
	onconfirm={async () => {
		touched = true;
		if (unchanged || !check.ok) return false;
		await renameMachine(m, trimmed);
	}}
>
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
					<button type="button" class="link-btn" onclick={() => (name = check.suggestion ?? name)}>
						Use it
					</button>
				{/if}
			{:else}
				Letters, numbers, dots, dashes or underscores (up to 48 characters).
			{/if}
		</span>
	</div>
</ActionDialog>
