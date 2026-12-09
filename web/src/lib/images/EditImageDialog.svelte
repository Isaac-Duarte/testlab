<script lang="ts">
	// Rename a custom base image or change its description (its creator or an admin).
	import type { Image } from '#lib/api/types/Image.js';
	import { updateImage } from '#lib/data/image-actions.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';

	let { open = $bindable(false), img }: { open?: boolean; img: Image } = $props();
	let name = $state('');
	let description = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);

	$effect(() => {
		if (open) {
			name = img.name;
			description = img.custom?.description ?? '';
			error = null;
		}
	});

	async function save() {
		if (busy || !name.trim()) return;
		busy = true;
		error = null;
		try {
			await updateImage(img, name.trim(), description.trim());
			open = false;
		} catch (e) {
			error = e;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog bind:open title="Edit {img.name}">
	<form
		class="stack sm"
		style="gap:14px"
		onsubmit={(e) => {
			e.preventDefault();
			void save();
		}}
	>
		<div class="field">
			<label class="label" for="ei-name">Name</label>
			<input
				id="ei-name"
				class="input"
				maxlength="64"
				required
				bind:value={name}
				autocomplete="off"
			/>
		</div>
		<div class="field">
			<label class="label" for="ei-desc">Description</label>
			<textarea id="ei-desc" class="input" rows="3" maxlength="500" bind:value={description}
			></textarea>
		</div>
		{#if error}<ErrorNote {error} context="Couldn’t save" />{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button type="button" class="btn btn-pri" disabled={busy || !name.trim()} onclick={save}>
			{busy ? 'Saving…' : 'Save'}
		</button>
	{/snippet}
</Dialog>
