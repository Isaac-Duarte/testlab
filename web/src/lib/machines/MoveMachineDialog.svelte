<script lang="ts">
	// Move a machine to another compatible online compute node (`POST /api/machines/{id}/move`).
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { moveMachine } from '#lib/data/actions.js';
	import { capacityQuery, machinesQuery } from '#lib/data/queries.svelte.js';
	import { formatCpuPct, gb } from '#lib/domain/format.js';
	import { eligibleMoveTargets } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		m
	}: {
		open?: boolean;
		m: Machine;
	} = $props();

	const cap = capacityQuery();
	const allMachines = machinesQuery();
	const targets = $derived(eligibleMoveTargets(cap.data?.nodes ?? [], m));

	const isolatedGroup = $derived(
		m.network_condition.mode === 'isolated' ? m.network_condition.group : null
	);
	const isolatedSiblings = $derived.by(() => {
		if (!isolatedGroup) return [];
		return (allMachines.data ?? []).filter(
			(other) =>
				other.id !== m.id &&
				other.node_id === m.node_id &&
				other.state !== 'archived' &&
				other.network_condition.mode === 'isolated' &&
				other.network_condition.group === isolatedGroup
		);
	});
	const hasIsolatedRisk = $derived(isolatedSiblings.length > 0);

	let targetNodeId = $state('');
	let keepRunning = $state(false);
	let forceBreakIsolated = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);

	$effect(() => {
		if (!open) return;
		const list = targets;
		const currentTarget = untrack(() => targetNodeId);
		if (!list.some((n) => n.id === currentTarget)) {
			targetNodeId = list[0]?.id ?? '';
		}
		keepRunning = untrack(() => m.state === 'running');
		forceBreakIsolated = false;
		error = null;
	});

	const selectedNode = $derived(targets.find((n) => n.id === targetNodeId));
	const canSubmit = $derived(!busy && !!selectedNode && (!hasIsolatedRisk || forceBreakIsolated));

	async function submit(e?: SubmitEvent) {
		e?.preventDefault();
		if (!canSubmit || !selectedNode) return;
		busy = true;
		error = null;
		try {
			await moveMachine(
				m,
				{
					target_node_id: selectedNode.id,
					keep_running: keepRunning,
					...(hasIsolatedRisk ? { force_break_isolated: forceBreakIsolated } : {})
				},
				selectedNode.name
			);
			open = false;
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	title="Move {m.name} to another node"
	description="Transfers this machine from {m.node_name ||
		m.node_id} to another compatible compute node."
>
	<form class="stack g-14 sm" onsubmit={submit}>
		{#if targets.length === 0}
			<div class="note info" role="status">
				<Icon name="info" />
				<span>
					No other eligible online nodes match this machine’s provider ({m.provider}) and operating
					system.
				</span>
			</div>
		{:else}
			<div class="stack g-8" role="radiogroup" aria-label="Destination compute node">
				<span class="label">Destination node</span>
				{#each targets as node (node.id)}
					{@const ncap = node.capacity}
					{@const freeRamMib = ncap
						? Math.max(0, ncap.memory_available_mib - ncap.memory_reserved_mib)
						: null}
					<button
						type="button"
						class="tile"
						role="radio"
						aria-checked={targetNodeId === node.id}
						onclick={() => (targetNodeId = node.id)}
					>
						<div class="between-sm" style="width:100%;align-items:center">
							<div class="row g-8 min-0">
								<span class="radio" aria-hidden="true"><span></span></span>
								<span class="semi wrap-any">{node.name}</span>
								<span class="chip mono">{node.arch}</span>
							</div>
							{#if ncap?.cpu_usage_pct !== undefined}
								<span class="xs num muted">CPU {formatCpuPct(ncap.cpu_usage_pct)}</span>
							{/if}
						</div>
						{#if ncap}
							<div class="row g-10 xs muted num" style="padding-left:28px">
								<span>{freeRamMib !== null ? `${gb(freeRamMib)} RAM free` : ''}</span>
								<span>{ncap.disk_free_gib} GB disk free</span>
								<span>
									{ncap.running_vms} running{ncap.max_vms > 0 ? ` / ${ncap.max_vms}` : ''}
								</span>
							</div>
						{/if}
					</button>
				{/each}
			</div>

			<label class="check boxed">
				<input type="checkbox" bind:checked={keepRunning} />
				<span>
					<span class="label">Keep running after moving</span>
					<span class="help" style="display:block;margin-top:2px">
						{m.state === 'running'
							? 'Stops the machine briefly during transfer, then starts it on the destination node.'
							: 'Starts the machine on the destination node once transfer completes.'}
					</span>
				</span>
			</label>

			{#if hasIsolatedRisk && isolatedGroup}
				<div class="note warn" role="alert">
					<Icon name="warning" />
					<span>
						<b class="semi">Isolated network split:</b>
						{m.name} shares the local isolated network “{isolatedGroup}” with
						{isolatedSiblings.length === 1
							? isolatedSiblings[0]!.name
							: `${isolatedSiblings.length} machines (${isolatedSiblings
									.slice(0, 3)
									.map((x) => x.name)
									.join(', ')}${isolatedSiblings.length > 3 ? '…' : ''})`} on {m.node_name ||
							m.node_id}. Moving it to another node disconnects it from those siblings.
					</span>
				</div>
				<label class="check boxed">
					<input type="checkbox" bind:checked={forceBreakIsolated} />
					<span>
						<span class="label">Move anyway and disconnect from isolated siblings</span>
						<span class="help" style="display:block;margin-top:2px">
							The isolated network “{isolatedGroup}” is local to each compute node.
						</span>
					</span>
				</label>
			{/if}
		{/if}

		{#if error}
			<ErrorNote {error} context="Couldn’t move {m.name}" />
		{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			Cancel
		</button>
		<button type="button" class="btn btn-pri" disabled={!canSubmit} onclick={() => void submit()}>
			<Icon name="nodes" />{busy ? 'Starting move…' : 'Move machine'}
		</button>
	{/snippet}
</Dialog>
