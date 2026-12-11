<script lang="ts">
	// Warm node cache modal: pick a ready golden image and trigger `POST /api/nodes/{id}/cache/warm`.
	import { nodesApi } from '#lib/api/nodes.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import { imagesQuery } from '#lib/data/queries.svelte.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';

	let {
		open = $bindable(false),
		node
	}: {
		open?: boolean;
		node: NodeInfo;
	} = $props();

	const imgs = imagesQuery();
	const goldenImages = $derived(
		(imgs.data ?? []).filter((i) => i.kind === 'golden' && i.state === 'ready')
	);

	let imageId = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);

	$effect(() => {
		if (open) {
			error = null;
			imageId = goldenImages[0]?.id ?? '';
		}
	});

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy || !imageId) return;
		busy = true;
		error = null;
		try {
			const res = await nodesApi.warmCache(node.id, { image_id: imageId });
			open = false;
			toasts.success(
				res.status === 'already_cached'
					? `Image already cached on ${node.name}`
					: `Warming cache on ${node.name}`
			);
			void refresh(keys.nodes);
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	title="Warm cache on {node.name}"
	description="Pre-pull a ready base image onto this node so new machines start faster."
>
	{#if goldenImages.length === 0}
		<p class="sm muted">
			No ready base images yet. Download or build one on the Images page first.
		</p>
	{:else}
		<form id="warm-cache-form" class="stack g-14" onsubmit={submit}>
			<div class="field">
				<label class="label" for="wc-image">Base image</label>
				<select id="wc-image" class="input" bind:value={imageId}>
					{#each goldenImages as img (img.id)}
						<option value={img.id}>
							{img.name} ({img.catalog_id}{img.size_bytes ? `, ${fileSize(img.size_bytes)}` : ''})
						</option>
					{/each}
				</select>
			</div>
			{#if error}
				<ErrorNote {error} context="Couldn’t warm cache" />
			{/if}
		</form>
	{/if}
	{#snippet actions()}
		{#if goldenImages.length === 0}
			<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Close</button>
		{:else}
			<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
				Cancel
			</button>
			<button type="submit" form="warm-cache-form" class="btn btn-pri" disabled={busy || !imageId}>
				{busy ? 'Starting…' : 'Warm cache'}
			</button>
		{/if}
	{/snippet}
</Dialog>
