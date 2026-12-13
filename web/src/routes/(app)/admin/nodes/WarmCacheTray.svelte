<script lang="ts">
	// Inline warm cache tray inside a node card: pick a ready base image and trigger
	// `POST /api/nodes/{id}/cache/warm`.
	import { untrack } from 'svelte';
	import { nodesApi } from '#lib/api/nodes.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import { refresh } from '#lib/data/actions.js';
	import { imagesQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	let {
		node,
		onclose
	}: {
		node: NodeInfo;
		onclose: () => void;
	} = $props();

	const imgs = imagesQuery();
	const goldenImages = $derived(
		(imgs.data ?? []).filter((i) => i.kind === 'golden' && i.state === 'ready')
	);

	let imageId = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);

	$effect(() => {
		const firstId = goldenImages[0]?.id ?? '';
		const current = untrack(() => imageId);
		if (!goldenImages.some((img) => img.id === current)) {
			imageId = firstId;
		}
	});

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy || !imageId) return;
		busy = true;
		error = null;
		try {
			const res = await nodesApi.warmCache(node.id, { image_id: imageId });
			onclose();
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

<div
	class="warm-tray divider-top stack g-10 tray-in"
	role="region"
	aria-labelledby="warm-title-{node.id}"
>
	<div class="tray-head">
		<div class="min-0">
			<h3 id="warm-title-{node.id}" class="sm semi">Warm image cache</h3>
			<p class="xs muted" style="margin-top:2px">
				Pre-pull a ready base image onto {node.name} so new machines start faster.
			</p>
		</div>
		<button
			type="button"
			class="btn btn-gh btn-sm btn-icon close-btn"
			aria-label="Close warm cache for {node.name}"
			disabled={busy}
			onclick={onclose}
		>
			<Icon name="x" size={14} />
		</button>
	</div>

	{#if imgs.isPending}
		<Skeleton h="36px" />
	{:else if imgs.isError}
		<ErrorNote error={imgs.error} context="Couldn’t load images" onretry={() => imgs.refetch()} />
	{:else if goldenImages.length === 0}
		<p class="sm muted">
			No ready base images yet. Download or build one on the Images page first.
		</p>
	{:else}
		<form class="stack g-10" onsubmit={submit}>
			<div class="warm-row">
				<div class="field warm-select min-0">
					<label class="label" for="wc-image-{node.id}">Base image</label>
					<select id="wc-image-{node.id}" class="input" bind:value={imageId}>
						{#each goldenImages as img (img.id)}
							<option value={img.id}>
								{img.name} ({img.catalog_id}{img.size_bytes ? `, ${fileSize(img.size_bytes)}` : ''})
							</option>
						{/each}
					</select>
				</div>
				<div class="row g-8">
					<button type="submit" class="btn btn-sec" disabled={busy || !imageId}>
						{busy ? 'Starting…' : 'Warm cache'}
					</button>
					<button type="button" class="btn btn-gh" disabled={busy} onclick={onclose}>
						Cancel
					</button>
				</div>
			</div>
			{#if error}
				<ErrorNote {error} context="Couldn’t warm cache" />
			{/if}
		</form>
	{/if}
</div>

<style>
	.tray-head {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		gap: 12px;
		flex-wrap: nowrap;
	}
	.close-btn {
		flex: none;
	}
	.warm-row {
		display: flex;
		flex-wrap: wrap;
		gap: 10px;
		align-items: flex-end;
	}
	.warm-select {
		flex: 1 1 min(260px, 100%);
	}
</style>
