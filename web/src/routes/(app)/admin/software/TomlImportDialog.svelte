<script lang="ts">
	// Shared TOML import modal for Admin → Software (Packs and Runbooks).
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		idPrefix,
		title,
		description,
		fileLabel,
		submitLabel,
		errorContext,
		placeholder = '',
		onimport
	}: {
		open?: boolean;
		idPrefix: string;
		title: string;
		description: string;
		fileLabel: string;
		submitLabel: string;
		errorContext: string;
		placeholder?: string;
		onimport: (toml: string) => Promise<void>;
	} = $props();

	let toml = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);

	$effect(() => {
		if (open) {
			toml = '';
			error = null;
		}
	});

	async function loadFile(e: Event & { currentTarget: HTMLInputElement }) {
		const file = e.currentTarget.files?.[0];
		e.currentTarget.value = '';
		if (!file) return;
		toml = await file.text();
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy || !toml.trim()) return;
		busy = true;
		error = null;
		try {
			await onimport(toml);
			open = false;
			toml = '';
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog bind:open {title} {description}>
	<form id="{idPrefix}-form" class="stack g-12" onsubmit={submit}>
		<label class="btn btn-sec btn-sm file-pick">
			<Icon name="upload" size={14} />{fileLabel}
			<input type="file" accept=".toml,text/plain" class="sr-only" onchange={loadFile} />
		</label>
		<div class="field">
			<label class="label" for="{idPrefix}-toml">TOML manifest</label>
			<textarea
				id="{idPrefix}-toml"
				class="input mono"
				rows="10"
				required
				bind:value={toml}
				{placeholder}></textarea>
		</div>
		{#if error}
			<ErrorNote {error} context={errorContext} />
		{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			Cancel
		</button>
		<button
			type="submit"
			form="{idPrefix}-form"
			class="btn btn-pri"
			disabled={busy || !toml.trim()}
		>
			{busy ? 'Importing…' : submitLabel}
		</button>
	{/snippet}
</Dialog>

<style>
	.file-pick {
		cursor: pointer;
		align-self: flex-start;
	}
</style>
