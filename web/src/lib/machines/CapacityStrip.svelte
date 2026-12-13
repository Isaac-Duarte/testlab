<script lang="ts">
	// Compute capacity at a glance: enrolled worker nodes (RAM + disk), falling back to the
	// local host probe only when no remote compute nodes are enrolled (e.g. dev/E2E fake mode).
	import type { Machine } from '#lib/api/types/Machine.js';
	import { capacityQuery } from '#lib/data/queries.svelte.js';
	import {
		formatRamDisplay,
		hostRam,
		meterLevel,
		nodeRam,
		pendingMibFor,
		pendingMibForNode
	} from '#lib/domain/capacity.js';
	import RemoteNodeCard from '#lib/machines/RemoteNodeCard.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	let { machines }: { machines: Machine[] | undefined } = $props();
	const cap = capacityQuery();

	const computeNodes = $derived((cap.data?.nodes ?? []).filter((n) => n.id !== 'local'));
	const singleOnlineNode = $derived(
		computeNodes.length === 1 && computeNodes[0]?.status === 'online' && computeNodes[0]?.capacity
			? computeNodes[0]
			: null
	);
	const singleNodeRam = $derived(
		singleOnlineNode?.capacity
			? nodeRam(singleOnlineNode.capacity, pendingMibForNode(machines ?? [], singleOnlineNode.id))
			: null
	);
	const singleNodeRamFmt = $derived(singleNodeRam ? formatRamDisplay(singleNodeRam) : null);
	const singleNodeDiskUsed = $derived(
		singleOnlineNode?.capacity
			? Math.max(
					0,
					singleOnlineNode.capacity.disk_total_gib - singleOnlineNode.capacity.disk_free_gib
				)
			: 0
	);

	const fallbackRam = $derived(
		cap.data ? hostRam(cap.data, pendingMibFor(machines ?? [], 'libvirt')) : null
	);
	const fallbackRamFmt = $derived(fallbackRam ? formatRamDisplay(fallbackRam) : null);
	const fallbackDiskUsed = $derived(
		cap.data ? Math.max(0, cap.data.disk_total_gib - cap.data.disk_free_gib) : 0
	);
	const lvl = (l: 'ok' | 'warn' | 'err') => (l === 'ok' ? 'used' : l);
</script>

<section
	class="card"
	aria-label={computeNodes.length > 0 ? 'Compute node capacity' : 'Room on the host'}
	style="padding:16px 20px;display:grid;grid-template-columns:repeat(auto-fit,minmax(220px,1fr));gap:16px 28px"
>
	{#if cap.data}
		{#if singleOnlineNode && singleOnlineNode.capacity && singleNodeRam && singleNodeRamFmt}
			{@const ncap = singleOnlineNode.capacity}
			<div class="stack" style="gap:7px">
				<div style="display:flex;justify-content:space-between;align-items:baseline;gap:8px">
					<span style="font-weight:600">RAM on {singleOnlineNode.name}</span>
					<span class="sm num">
						{singleNodeRamFmt.usedShort} of {singleNodeRamFmt.pool} used
					</span>
				</div>
				<Meter
					label="RAM on {singleOnlineNode.name}"
					total={singleNodeRam.poolMib}
					valueText="{singleNodeRamFmt.used} of {singleNodeRamFmt.pool} used, {singleNodeRamFmt.free} free"
					segments={[
						{
							value: singleNodeRam.usedMib,
							kind: lvl(meterLevel(singleNodeRam.usedMib, singleNodeRam.poolMib))
						}
					]}
				/>
				<span class="xs {singleNodeRam.freeMib < 2048 ? 'err-text' : 'muted'}">
					{singleNodeRamFmt.free} free ({singleNodeRamFmt.total} total, {singleNodeRamFmt.reserved} held
					back).
				</span>
			</div>
			<div class="stack" style="gap:7px">
				<div style="display:flex;justify-content:space-between;align-items:baseline;gap:8px">
					<span style="font-weight:600">Disk on {singleOnlineNode.name}</span>
					<span class="sm num">{singleNodeDiskUsed} of {ncap.disk_total_gib} GB used</span>
				</div>
				<Meter
					label="Disk on {singleOnlineNode.name}"
					total={ncap.disk_total_gib}
					valueText="{singleNodeDiskUsed} of {ncap.disk_total_gib} GB used"
					segments={[
						{
							value: singleNodeDiskUsed,
							kind: lvl(meterLevel(singleNodeDiskUsed, ncap.disk_total_gib))
						}
					]}
				/>
				<span class="xs {ncap.disk_free_gib < 20 ? 'err-text' : 'muted'}">
					{ncap.disk_free_gib} GB free · {ncap.running_vms} running{ncap.max_vms > 0
						? ` of ${ncap.max_vms}`
						: ''}.
				</span>
			</div>
		{:else if computeNodes.length > 0}
			{#each computeNodes as node (node.id)}
				<RemoteNodeCard {node} pending={pendingMibForNode(machines ?? [], node.id)} />
			{/each}
		{:else if fallbackRam && fallbackRamFmt}
			{@const c = cap.data}
			<div class="stack" style="gap:7px">
				<div style="display:flex;justify-content:space-between;align-items:baseline;gap:8px">
					<span style="font-weight:600">RAM for machines</span>
					<span class="sm num">
						{fallbackRamFmt.usedShort} of {fallbackRamFmt.pool} used
					</span>
				</div>
				<Meter
					label="RAM for machines on the host"
					total={fallbackRam.poolMib}
					valueText="{fallbackRamFmt.used} of {fallbackRamFmt.pool} used, {fallbackRamFmt.free} free"
					segments={[
						{
							value: fallbackRam.usedMib,
							kind: lvl(meterLevel(fallbackRam.usedMib, fallbackRam.poolMib))
						}
					]}
				/>
				<span class="xs {fallbackRam.freeMib < 2048 ? 'err-text' : 'muted'}">
					{fallbackRamFmt.free} free ({fallbackRamFmt.total} total, {fallbackRamFmt.reserved} held back
					for other services).
				</span>
			</div>
			<div class="stack" style="gap:7px">
				<div style="display:flex;justify-content:space-between;align-items:baseline;gap:8px">
					<span style="font-weight:600">Disk</span>
					<span class="sm num">{fallbackDiskUsed} of {c.disk_total_gib} GB used</span>
				</div>
				<Meter
					label="Disk on the host"
					total={c.disk_total_gib}
					valueText="{fallbackDiskUsed} of {c.disk_total_gib} GB used"
					segments={[
						{ value: fallbackDiskUsed, kind: lvl(meterLevel(fallbackDiskUsed, c.disk_total_gib)) }
					]}
				/>
				<span class="xs {c.disk_free_gib < 20 ? 'err-text' : 'muted'}">
					{c.disk_free_gib} GB free for machines, snapshots and images.
				</span>
			</div>
		{/if}
	{:else if cap.isPending}
		{#each [1, 2] as i (i)}
			<div class="stack" style="gap:9px">
				<Skeleton w="60%" /><Skeleton h="10px" r="9999px" /><Skeleton w="80%" h="12px" />
			</div>
		{/each}
	{:else}
		<p class="sm" style="grid-column:1/-1">
			<span class="err-text">Couldn’t load the host’s capacity.</span>
			<span class="muted">Machines are unaffected.</span>
			<button type="button" class="link-btn" onclick={() => cap.refetch()}>Try again</button>
		</p>
	{/if}
</section>
