<script lang="ts">
	// Archive a machine: say what happens (stop, compressed copy to the archive drive, removed
	// from the host, snapshots folded in) and what it frees, then start the job. When labd
	// already says the archive drive isn't there, show why up front; labd checks again anyway.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { archiveMachine } from '#lib/data/actions.js';
	import { capacityQuery } from '#lib/data/queries.svelte.js';
	import { snapshotFate } from '#lib/domain/archive.js';
	import { archiveLocation, unavailableText } from '#lib/domain/storage.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), m, snapshots }: { open?: boolean; m: Machine; snapshots: Snapshot[] | undefined } = $props();

	const cap = capacityQuery();
	const where = $derived(archiveLocation(cap.data?.storage));
	const running = $derived(m.state !== 'stopped');
	const frees = $derived(m.disk_used_gib != null ? `${m.disk_used_gib} GB` : `up to ${m.resources.disk_gib} GB`);
	let busy = $state(false);

	async function confirm() {
		if (busy) return;
		busy = true;
		const job = await archiveMachine(m);
		busy = false;
		if (job) open = false;
	}
</script>

<Dialog bind:open alert title="Archive {m.name}?" description="Archiving puts the machine away on the archive drive. You can restore it later, exactly as it is now.">
	<ol class="steps sm">
		<li>{running ? 'It stops the machine first. Save anything open in it.' : 'The machine is already stopped.'}</li>
		<li>It copies the machine, compressed, to the archive drive{#if where}&nbsp;(<span class="mono" style="overflow-wrap:anywhere">{where.path}</span>){/if}.</li>
		<li>It removes the machine’s disk from the host. That frees {frees} on the host and in your disk quota.</li>
	</ol>
	<p class="sm">{snapshotFate(snapshots?.map((s) => s.name))}</p>
	<p class="sm muted">While archived it can’t be started or opened. It stays listed under Archived on the Machines page; Restore copies it back. Big machines take a few minutes each way.</p>
	{#if where && !where.available}
		<div class="note warn" role="note">
			<Icon name="warning" />
			<span><strong>{unavailableText(where).reason}</strong> {unavailableText(where).hint}</span>
		</div>
	{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Keep it on the host</button>
		<button type="button" class="btn btn-pri" disabled={busy} onclick={confirm}><Icon name="archive" />{busy ? 'Starting…' : 'Archive machine'}</button>
	{/snippet}
</Dialog>

<style>
	.steps {
		margin: 0;
		padding-left: 20px;
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
</style>
