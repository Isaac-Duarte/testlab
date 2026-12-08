<script lang="ts">
	// Restore an archived machine: copy it back onto the host, optionally start it afterwards.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { restoreMachine } from '#lib/data/actions.js';
	import { capacityQuery } from '#lib/data/queries.svelte.js';
	import { diskSize, gb } from '#lib/domain/format.js';
	import { archiveLocation, unavailableText } from '#lib/domain/storage.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), m }: { open?: boolean; m: Machine } = $props();

	const cap = capacityQuery();
	const where = $derived(archiveLocation(cap.data?.storage));
	let start = $state(false);
	let busy = $state(false);
	$effect(() => {
		if (!open) start = false;
	});

	async function confirm() {
		if (busy) return;
		busy = true;
		const job = await restoreMachine(m, start);
		busy = false;
		if (job) open = false;
	}
</script>

<Dialog bind:open title="Restore {m.name}?" description="This copies the machine back from the archive onto the host, as it was when it was archived.">
	<ul class="sm stack" style="gap:6px;margin:0;padding-left:20px">
		<li>It takes up to {m.resources.disk_gib} GB on the host again, and counts toward your disk quota.</li>
		<li>Once it’s back, the archive copy{m.archive ? ` (${diskSize(m.archive.size_bytes)})` : ''} is removed from the archive drive.</li>
		{#if m.archive?.snapshots.length}<li>Its old snapshots aren’t restored: they were folded into its disk when it was archived.</li>{/if}
	</ul>
	<label class="check boxed">
		<input type="checkbox" bind:checked={start} />
		<span><span class="label">Start it afterwards</span><span class="help" style="display:block;margin-top:2px">Needs room for its {gb(m.resources.memory_mib)} of RAM on the host, and a free running-machine slot in your quota.</span></span>
	</label>
	{#if where && !where.available}
		<div class="note warn" role="note">
			<Icon name="warning" />
			<span><strong>{unavailableText(where).reason}</strong> {unavailableText(where).hint}</span>
		</div>
	{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button type="button" class="btn btn-pri" disabled={busy} onclick={confirm}>{busy ? 'Starting…' : start ? 'Restore and start' : 'Restore machine'}</button>
	{/snippet}
</Dialog>
