<script lang="ts">
	// Delete an image file. Says up front what depends on it and what happens to the file on
	// the host; if labd still refuses (e.g. a machine was just created from it), shows why.
	import type { Image } from '#lib/api/types/Image.js';
	import { deleteImage } from '#lib/data/image-actions.js';
	import { deleteBlocker, deleteEffect } from '#lib/domain/images.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), img, users = [] }: { open?: boolean; img: Image; /** Names of machines cloned from it, when known. */ users?: string[] } = $props();
	let busy = $state(false);
	let error = $state<unknown>(null);
	const blocker = $derived(deleteBlocker(img));

	$effect(() => {
		if (open) error = null;
	});

	async function confirm() {
		busy = true;
		error = null;
		try {
			await deleteImage(img);
			open = false;
		} catch (e) {
			error = e;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog bind:open alert title={blocker ? `${img.name} can’t be deleted yet` : `Delete ${img.name}?`}>
	<div class="stack body sm" style="gap:12px">
		{#if blocker}
			<div class="note warn" style="margin:0"><Icon name="warning" /><span>{blocker}</span></div>
			{#if users.length}<p>Built on it: <span class="mono">{users.join(', ')}</span>.</p>{/if}
		{:else}
			<p>{deleteEffect(img)}</p>
			{#if img.kind === 'golden'}<p>Nobody can create machines from it until it’s built or downloaded again.</p>{/if}
		{/if}
		{#if error}<ErrorNote {error} context="Couldn’t delete {img.name}" />{/if}
	</div>
	{#snippet actions()}
		{#if blocker}
			<button type="button" class="btn btn-pri" onclick={() => (open = false)}>OK</button>
		{:else}
			<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Keep it</button>
			<button type="button" class="btn btn-des" disabled={busy} onclick={confirm}>{busy ? 'Deleting…' : img.managed ? 'Delete it' : 'Remove from Testlab'}</button>
		{/if}
	{/snippet}
</Dialog>
