<script lang="ts">
	import type { Image } from '#lib/api/types/Image.js';
	import { deleteImage } from '#lib/data/image-actions.js';
	import { deleteBlocker, deleteEffect } from '#lib/domain/images.js';
	import ActionDialog from '#lib/ui/ActionDialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), img }: { open?: boolean; img: Image } = $props();
	const blocker = $derived(deleteBlocker(img));
</script>

<ActionDialog
	bind:open
	alert
	title={blocker ? `${img.name} can’t be deleted yet` : `Delete ${img.name}?`}
	okOnly={!!blocker}
	cancelLabel="Keep it"
	confirmLabel={img.managed ? 'Delete it' : 'Remove from Testlab'}
	busyLabel="Deleting…"
	confirmVariant="des"
	formClass="stack body sm g-12"
	errorContext="Couldn’t delete {img.name}"
	onconfirm={() => deleteImage(img)}
>
	{#if blocker}
		<div class="note warn" style="margin:0"><Icon name="warning" /><span>{blocker}</span></div>
	{:else}
		<p>{deleteEffect(img)}</p>
		{#if img.kind === 'golden'}
			<p>Machines can’t be created from it until it’s built or downloaded again.</p>
		{/if}
	{/if}
</ActionDialog>
