<script lang="ts">
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { archiveMachine } from '#lib/data/actions.js';
	import { capacityQuery } from '#lib/data/queries.svelte.js';
	import { snapshotFate } from '#lib/domain/archive.js';
	import { archiveLocation, unavailableText } from '#lib/domain/storage.js';
	import ActionDialog from '#lib/ui/ActionDialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';

	let {
		open = $bindable(false),
		m,
		snapshots
	}: { open?: boolean; m: Machine; snapshots: Snapshot[] | undefined } = $props();

	const cap = capacityQuery();
	const where = $derived(archiveLocation(cap.data?.storage));
	const frees = $derived(
		m.disk_used_gib !== null ? `${m.disk_used_gib} GB` : `up to ${m.resources.disk_gib} GB`
	);
</script>

<ActionDialog
	bind:open
	alert
	title="Archive {m.name}?"
	description="Moves the machine to the archive drive. Restore it later exactly as it is now."
	cancelLabel="Keep it on the host"
	confirmLabel="Archive machine"
	busyLabel="Starting…"
	confirmIcon="archive"
	formClass="stack sm g-12"
	onconfirm={async () => !!(await archiveMachine(m))}
>
	<ol class="stack g-6" style="margin:0;padding-left:20px">
		<li>
			{m.state !== 'stopped'
				? 'Stops the machine first. Save any open work.'
				: 'The machine is already stopped.'}
		</li>
		<li>
			Copies the machine, compressed, to the archive drive{#if where?.path}&nbsp;(<span
					class="mono wrap-any"
				>
					{where.path}
				</span>){/if}.
		</li>
		<li>Removes its disk from the host, freeing {frees} on the host and in your disk quota.</li>
	</ol>
	<p>{snapshotFate(snapshots?.map((s) => s.name))}</p>
	<p class="muted">
		Archived machines can’t be started or opened; they’re listed under Archived on Machines. Large
		machines take a few minutes each way. <LearnMore page="archive" about="archive and restore" />
	</p>
	{#if where && !where.available}
		<div class="note warn" role="note">
			<Icon name="warning" />
			<span><strong>{unavailableText(where).reason}</strong> {unavailableText(where).hint}</span>
		</div>
	{/if}
</ActionDialog>
