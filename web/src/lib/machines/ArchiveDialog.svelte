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
	import LearnMore from '#lib/ui/LearnMore.svelte';

	let {
		open = $bindable(false),
		m,
		snapshots
	}: { open?: boolean; m: Machine; snapshots: Snapshot[] | undefined } = $props();

	const cap = capacityQuery();
	const where = $derived(archiveLocation(cap.data?.storage));
	const running = $derived(m.state !== 'stopped');
	const frees = $derived(
		m.disk_used_gib !== null ? `${m.disk_used_gib} GB` : `up to ${m.resources.disk_gib} GB`
	);
	let busy = $state(false);

	async function confirm() {
		if (busy) return;
		busy = true;
		const job = await archiveMachine(m);
		busy = false;
		if (job) open = false;
	}
</script>

<Dialog
	bind:open
	alert
	title="Archive {m.name}?"
	description="Moves the machine to the archive drive. Restore it later exactly as it is now."
>
	<ol class="steps sm">
		<li>
			{running ? 'Stops the machine first. Save any open work.' : 'The machine is already stopped.'}
		</li>
		<li>
			Copies the machine, compressed, to the archive drive{#if where?.path}&nbsp;(<span
					class="mono"
					style="overflow-wrap:anywhere"
				>
					{where.path}
				</span>){/if}.
		</li>
		<li>Removes its disk from the host, freeing {frees} on the host and in your disk quota.</li>
	</ol>
	<p class="sm">{snapshotFate(snapshots?.map((s) => s.name))}</p>
	<p class="sm muted">
		Archived machines can’t be started or opened; they’re listed under Archived on Machines. Large
		machines take a few minutes each way. <LearnMore page="archive" about="archive and restore" />
	</p>
	{#if where && !where.available}
		<div class="note warn" role="note">
			<Icon name="warning" />
			<span><strong>{unavailableText(where).reason}</strong> {unavailableText(where).hint}</span>
		</div>
	{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>
			Keep it on the host
		</button>
		<button type="button" class="btn btn-pri" disabled={busy} onclick={confirm}>
			<Icon name="archive" />{busy ? 'Starting…' : 'Archive machine'}
		</button>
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
