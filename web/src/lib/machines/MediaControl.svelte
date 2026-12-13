<script lang="ts">
	// Machine page: virtual optical drive(s) — inspect mounted ISOs, eject, or attach/swap
	// any ready library ISO without leaving the Overview tab.
	import type { AttachedMedia } from '#lib/api/types/AttachedMedia.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { attachMachineMedia, ejectMachineMedia } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { capacityQuery, imagesQuery } from '#lib/data/queries.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import { isNodeOffline } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	let {
		m,
		canUse,
		revealIndex = 0
	}: {
		m: Machine;
		canUse: boolean;
		revealIndex?: number;
	} = $props();

	const imgs = imagesQuery();
	const cap = capacityQuery();
	const nodeOffline = $derived(isNodeOffline(cap.data?.nodes, m.node_id));
	const activeJob = $derived(jobs.activeFor(m.id));
	const hibernated = $derived(m.state === 'hibernated');
	const disabledReason = $derived(
		nodeOffline
			? `Node ${m.node_name} is offline.`
			: hibernated
				? 'Resume or force stop before changing discs.'
				: activeJob
					? 'Wait for the current job to finish.'
					: null
	);

	const slots = $derived(m.attached_media ?? []);
	const mounted = $derived(slots.filter((s) => !!s.image_id));

	const readyIsos = $derived(
		(imgs.data ?? []).filter((i) => i.kind === 'iso' && i.state === 'ready')
	);
	const customIsos = $derived(readyIsos.filter((i) => !!i.custom_iso));
	const catalogIsos = $derived(readyIsos.filter((i) => !i.custom_iso));

	let trayOpen = $state(false);
	let selectedIsoId = $state('');
	let targetDev = $state('');
	let working = $state(false);
	let ejectConfirm = $state<AttachedMedia | null>(null);
	let ejectConfirmOpen = $state(false);

	function isoById(id: string | undefined) {
		return id ? (imgs.data ?? []).find((i) => i.id === id) : undefined;
	}

	function discName(slot: AttachedMedia): string {
		return slot.image_name ?? isoById(slot.image_id)?.name ?? slot.image_id ?? 'ISO';
	}

	function openTray(dev = '') {
		targetDev = dev;
		const first = customIsos[0] ?? catalogIsos[0];
		selectedIsoId = first?.id ?? '';
		trayOpen = true;
	}

	async function doAttach(e: SubmitEvent) {
		e.preventDefault();
		if (working || !selectedIsoId || disabledReason) return;
		const chosen = readyIsos.find((i) => i.id === selectedIsoId);
		if (!chosen) return;
		working = true;
		try {
			const job = await attachMachineMedia(m, chosen.id, chosen.name, targetDev || undefined);
			if (job) trayOpen = false;
		} finally {
			working = false;
		}
	}

	function requestEject(slot: AttachedMedia) {
		if (working || disabledReason) return;
		if (m.state === 'running') {
			ejectConfirm = slot;
			ejectConfirmOpen = true;
			return;
		}
		void runEject(slot);
	}

	async function runEject(slot: AttachedMedia) {
		working = true;
		try {
			await ejectMachineMedia(m, discName(slot), slot.target_dev);
		} finally {
			working = false;
		}
	}
</script>

<section
	class="card pad stack reveal-rise"
	style="--i:{revealIndex};gap:12px"
	aria-labelledby="media-t"
>
	<div class="between">
		<h2 id="media-t" class="sec-title">Optical drive</h2>
	</div>

	{#if mounted.length === 0}
		<p class="sm muted">No disc attached.</p>
	{:else}
		<ul class="plain stack g-8" aria-label="Attached discs">
			{#each mounted as slot (slot.target_dev)}
				{@const img = isoById(slot.image_id)}
				{@const name = discName(slot)}
				<li class="media-row">
					<Icon name="images" size={16} />
					<div class="stack g-2 min-0 grow">
						<div class="row g-8">
							<span class="sm semi wrap-any">{name}</span>
							{#if img?.catalog_id === 'virtio-win'}
								<span class="chip">Drivers</span>
							{/if}
						</div>
						<span class="xs muted num">
							{slot.target_dev}{img?.size_bytes ? ` · ${fileSize(img.size_bytes)}` : ''}
						</span>
					</div>
					{#if canUse}
						{#if disabledReason}
							<Tip text={disabledReason}>
								<button type="button" class="btn btn-sec btn-sm" disabled>Eject</button>
							</Tip>
						{:else}
							<button
								type="button"
								class="btn btn-sec btn-sm"
								disabled={working}
								onclick={() => requestEject(slot)}
							>
								Eject
							</button>
						{/if}
					{/if}
				</li>
			{/each}
		</ul>
	{/if}

	{#if canUse}
		{#if trayOpen}
			<form class="stack g-12 tray-in" onsubmit={doAttach}>
				{#if readyIsos.length === 0}
					<p class="sm muted">
						No ISOs in the library. <a href="/images?tab=isos">Upload one on Images</a>.
					</p>
				{:else}
					<div class="field">
						<label class="label" for="media-iso-{m.id}">ISO image</label>
						<select id="media-iso-{m.id}" class="input" bind:value={selectedIsoId}>
							{#if customIsos.length > 0}
								<optgroup label="Custom ISOs">
									{#each customIsos as iso (iso.id)}
										<option value={iso.id}>
											{iso.name}{iso.size_bytes ? ` (${fileSize(iso.size_bytes)})` : ''}
										</option>
									{/each}
								</optgroup>
							{/if}
							{#if catalogIsos.length > 0}
								<optgroup label="Catalog and driver discs">
									{#each catalogIsos as iso (iso.id)}
										<option value={iso.id}>
											{iso.name}{iso.size_bytes ? ` (${fileSize(iso.size_bytes)})` : ''}
										</option>
									{/each}
								</optgroup>
							{/if}
						</select>
						<span class="help">
							{m.state === 'running'
								? 'Changes take effect immediately without restarting.'
								: 'Takes effect the next time the machine starts.'}
						</span>
					</div>
				{/if}

				<div class="row g-8">
					{#if readyIsos.length > 0}
						<button
							type="submit"
							class="btn btn-sec btn-sm"
							disabled={working || !selectedIsoId || !!disabledReason}
						>
							{working
								? mounted.length > 0
									? 'Swapping…'
									: 'Attaching…'
								: mounted.length > 0
									? 'Swap ISO'
									: 'Attach ISO'}
						</button>
					{/if}
					<button type="button" class="btn btn-gh btn-sm" onclick={() => (trayOpen = false)}>
						Cancel
					</button>
				</div>
			</form>
		{:else}
			<div class="row g-8">
				{#if disabledReason}
					<Tip text={disabledReason}>
						<button type="button" class="btn btn-sec btn-sm" disabled>
							{mounted.length > 0 ? 'Swap ISO…' : 'Attach ISO…'}
						</button>
					</Tip>
				{:else}
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={working}
						onclick={() => openTray(mounted[0]?.target_dev ?? '')}
					>
						{mounted.length > 0 ? 'Swap ISO…' : 'Attach ISO…'}
					</button>
				{/if}
			</div>
		{/if}
	{/if}
</section>

{#if ejectConfirm}
	<Dialog
		bind:open={ejectConfirmOpen}
		alert
		title="Eject {discName(ejectConfirm)}?"
		description="The guest loses access to this disc immediately. After ejecting, restarts boot from disk."
	>
		{#snippet actions()}
			<button type="button" class="btn btn-gh" onclick={() => (ejectConfirmOpen = false)}>
				Cancel
			</button>
			<button
				type="button"
				class="btn btn-pri"
				disabled={working}
				onclick={() => {
					const target = ejectConfirm;
					ejectConfirmOpen = false;
					if (target) void runEject(target);
				}}
			>
				Eject
			</button>
		{/snippet}
	</Dialog>
{/if}

<style>
	.media-row {
		display: flex;
		align-items: center;
		gap: 10px;
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--background);
	}
	.media-row :global(svg) {
		flex: none;
		color: var(--muted-foreground);
	}
</style>
