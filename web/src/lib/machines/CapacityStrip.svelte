<script lang="ts">
	// The host's capacity at a glance: RAM (what machines can still take), disk, GPU memory.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { capacityQuery } from '#lib/data/queries.svelte.js';
	import { hostRam, meterLevel, pendingMib } from '#lib/domain/capacity.js';
	import { gb } from '#lib/domain/format.js';
	import Meter from '#lib/ui/Meter.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	let { machines }: { machines: Machine[] | undefined } = $props();
	const cap = capacityQuery();

	const ram = $derived(cap.data ? hostRam(cap.data, pendingMib(machines ?? [])) : null);
	const diskUsed = $derived(cap.data ? cap.data.disk_total_gib - cap.data.disk_free_gib : 0);
	const lvl = (l: 'ok' | 'warn' | 'err') => (l === 'ok' ? 'used' : l);
</script>

<section class="card" aria-label="Host capacity" style="padding:16px 20px;display:grid;grid-template-columns:repeat(auto-fit,minmax(220px,1fr));gap:16px 28px">
	{#if cap.data && ram}
		{@const c = cap.data}
		<div class="stack" style="gap:7px">
			<div style="display:flex;justify-content:space-between;align-items:baseline;gap:8px">
				<span style="font-weight:600">RAM for machines</span>
				<span class="sm num"><b style="font-weight:600">{gb(ram.usedMib)}</b> of {gb(ram.poolMib)} used</span>
			</div>
			<Meter
				label="RAM for machines on the host"
				total={ram.poolMib}
				valueText="{gb(ram.usedMib)} of {gb(ram.poolMib)} used, {gb(ram.freeMib)} free"
				segments={[{ value: ram.usedMib, kind: lvl(meterLevel(ram.usedMib, ram.poolMib)) }]}
			/>
			<span class="xs {ram.freeMib < 2048 ? 'err-text' : 'muted'}"
				>{gb(ram.freeMib)} free. Another {gb(ram.reservedMib)} is held back for other services on the host.</span
			>
		</div>
		<div class="stack" style="gap:7px">
			<div style="display:flex;justify-content:space-between;align-items:baseline;gap:8px">
				<span style="font-weight:600">Disk</span>
				<span class="sm num"><b style="font-weight:600">{diskUsed} GB</b> of {c.disk_total_gib} GB used</span>
			</div>
			<Meter
				label="Disk on the host"
				total={c.disk_total_gib}
				valueText="{diskUsed} of {c.disk_total_gib} GB used"
				segments={[{ value: diskUsed, kind: lvl(meterLevel(diskUsed, c.disk_total_gib)) }]}
			/>
			<span class="xs {c.disk_free_gib < 20 ? 'err-text' : 'muted'}">{c.disk_free_gib} GB free for machines, snapshots and images.</span>
		</div>
		{#if c.gpu}
			{@const g = c.gpu}
			<div class="stack" style="gap:7px">
				<div style="display:flex;justify-content:space-between;align-items:baseline;gap:8px">
					<span style="font-weight:600">GPU memory</span>
					<span class="sm num"><b style="font-weight:600">{gb(g.memory_used_mib)}</b> of {gb(g.memory_total_mib)} used</span>
				</div>
				<Meter
					label="GPU memory, {g.name}"
					total={g.memory_total_mib}
					valueText="{gb(g.memory_used_mib)} of {gb(g.memory_total_mib)} used"
					segments={[{ value: g.memory_used_mib, kind: lvl(meterLevel(g.memory_used_mib, g.memory_total_mib)) }]}
				/>
				<span class="xs muted">{gb(g.memory_total_mib - g.memory_used_mib)} free on the {g.name.replace(/^NVIDIA\s+/, '')}. Busy {g.utilization_pct}%.</span>
			</div>
		{/if}
	{:else if cap.isPending}
		{#each [1, 2, 3] as i (i)}
			<div class="stack" style="gap:9px"><Skeleton w="60%" /><Skeleton h="10px" r="9999px" /><Skeleton w="80%" h="12px" /></div>
		{/each}
	{:else}
		<p class="sm" style="grid-column:1/-1">
			<span class="err-text">Couldn’t load the host’s capacity.</span>
			<span class="muted">Machines still work; the numbers come back when the host answers.</span>
			<button type="button" class="link-btn" onclick={() => cap.refetch()}>Try again</button>
		</p>
	{/if}
</section>
