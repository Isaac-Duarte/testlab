<script lang="ts">
	// Edit compute node settings (`PATCH /api/nodes/{id}`): display name, RAM reserve,
	// max concurrent VMs, labels, and schedulable flag.
	import { nodesApi } from '#lib/api/nodes.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { parseNodeLabels } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';

	let {
		open = $bindable(false),
		node
	}: {
		open?: boolean;
		node: NodeInfo;
	} = $props();

	let name = $state('');
	let reserveGb = $state(0);
	let maxVms = $state(0);
	let labelsText = $state('');
	let schedulable = $state(true);
	let busy = $state(false);
	let error = $state<unknown>(null);

	$effect(() => {
		if (open) {
			name = node.name;
			reserveGb = Math.round(node.memory_reserve_mib / 1024);
			maxVms = node.max_vms ?? 0;
			labelsText = node.labels.join(', ');
			schedulable = node.schedulable;
			error = null;
		}
	});

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy || !name.trim()) return;
		busy = true;
		error = null;
		try {
			await nodesApi.update(node.id, {
				name: name.trim(),
				memory_reserve_mib: Math.max(0, Math.round(reserveGb * 1024)),
				max_vms: Math.max(0, Math.round(maxVms)),
				labels: parseNodeLabels(labelsText),
				schedulable
			});
			open = false;
			toasts.success(`Updated ${name.trim()}`);
			void refresh(keys.nodes);
			void refresh(keys.capacity);
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	title="Edit {node.name}"
	description="Changes apply immediately without restarting the node."
>
	<form id="edit-node-form" class="stack g-14" onsubmit={submit}>
		<div class="field">
			<label class="label" for="en-name">Display name</label>
			<input id="en-name" class="input" type="text" maxlength="64" required bind:value={name} />
		</div>
		<div class="two-col">
			<div class="field">
				<label class="label" for="en-ram">RAM reserve (GB)</label>
				<input
					id="en-ram"
					class="input num"
					type="number"
					min="0"
					step="1"
					bind:value={reserveGb}
				/>
				<span class="help">Held back for the host OS and other services.</span>
			</div>
			<div class="field">
				<label class="label" for="en-vms">Max concurrent VMs</label>
				<input
					id="en-vms"
					class="input num"
					type="number"
					min="0"
					max={node.provider === 'tart' ? 2 : 512}
					step="1"
					bind:value={maxVms}
				/>
				<span class="help">
					{node.provider === 'tart' ? '1 or 2 for macOS nodes.' : '0 for unlimited.'}
				</span>
			</div>
		</div>
		<div class="field">
			<label class="label" for="en-labels">Labels <span class="opt">(optional)</span></label>
			<input
				id="en-labels"
				class="input mono"
				type="text"
				bind:value={labelsText}
				placeholder="gpu, rack-a, ssd"
			/>
			<span class="help">Comma-separated placement tags.</span>
		</div>
		<label class="check">
			<input type="checkbox" bind:checked={schedulable} />
			<span>
				<span class="label">Schedulable</span>
				<span class="help">Allow automatic and manual placement of new machines on this node.</span>
			</span>
		</label>
		{#if error}
			<ErrorNote {error} context="Couldn’t update node" />
		{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			Cancel
		</button>
		<button type="submit" form="edit-node-form" class="btn btn-pri" disabled={busy || !name.trim()}>
			{busy ? 'Saving…' : 'Save changes'}
		</button>
	{/snippet}
</Dialog>

<style>
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(160px, 1fr));
		gap: 12px;
	}
</style>
