<script lang="ts">
	// Remote compute node summary (e.g. an Apple Silicon Mac Tart node): connectivity badge,
	// usable RAM, disk space, and concurrent VM slots. Compact for the Machines capacity strip;
	// detailed for the Team host section.
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import { meterLevel, nodeRam } from '#lib/domain/capacity.js';
	import { ago, gb, utcTitle } from '#lib/domain/format.js';
	import { nodeStatusLook, versionStatusLook } from '#lib/domain/nodes.js';
	import Meter from '#lib/ui/Meter.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	let {
		node,
		pending = 0,
		detailed = false
	}: {
		node: NodeInfo;
		pending?: number;
		detailed?: boolean;
	} = $props();

	const online = $derived(node.status === 'online');
	const look = $derived(nodeStatusLook(node));
	const ver = $derived(versionStatusLook(node.version_status));
	const ncap = $derived(node.capacity ?? null);
	const ram = $derived(online && ncap ? nodeRam(ncap, pending) : null);
	const diskUsed = $derived(ncap ? Math.max(0, ncap.disk_total_gib - ncap.disk_free_gib) : 0);
	const lvl = (l: 'ok' | 'warn' | 'err') => (l === 'ok' ? 'used' : l);
	const slotLabel = $derived(
		ncap
			? ncap.max_vms > 0
				? `${ncap.running_vms} of ${ncap.max_vms} VM ${ncap.max_vms === 1 ? 'slot' : 'slots'} used`
				: `${ncap.running_vms} running`
			: ''
	);
	const slotsFull = $derived(!!ncap && ncap.max_vms > 0 && ncap.running_vms >= ncap.max_vms);
	const isMacNode = $derived(node.provider === 'tart');
</script>

{#if detailed}
	<li class="node-row" class:offline={!online}>
		<div class="node-head">
			<div class="row g-8">
				<span class="semi">{node.name}</span>
				<StatusBadge {look} />
				<span class="chip mono">{node.provider}</span>
				<span class="chip mono">{node.arch}</span>
				{#if node.version}
					<span class="chip mono {ver.tone === 'warn' ? 'warn' : ''}">v{node.version}</span>
				{/if}
			</div>
			{#if online && ncap}
				<span class="xs muted">
					<span class="mono">{ncap.hostname}</span> · {ncap.cpu_threads} CPU threads · {slotLabel}
				</span>
			{:else if node.last_seen_at}
				<span class="xs muted" title={utcTitle(node.last_seen_at)}>
					Last seen {ago(node.last_seen_at)}
				</span>
			{/if}
		</div>

		{#if online && ncap && ram}
			<div class="node-meters">
				<div class="stack meter-col">
					<div class="between-sm">
						<span class="sm semi">RAM for {isMacNode ? 'macOS' : 'machines'}</span>
						<span class="sm num">
							{gb(ram.usedMib).replace(' GB', '')} of {gb(ram.poolMib)} used
						</span>
					</div>
					<Meter
						size="mid"
						label="RAM on {node.name}"
						total={ram.poolMib}
						valueText="{gb(ram.usedMib)} of {gb(ram.poolMib)} used, {gb(ram.freeMib)} free"
						segments={[{ value: ram.usedMib, kind: lvl(meterLevel(ram.usedMib, ram.poolMib)) }]}
					/>
					<span class="xs {ram.freeMib < 8192 ? 'err-text' : 'muted'}">
						{gb(ram.freeMib)} free ({gb(ncap.memory_total_mib)} total, {gb(ram.reservedMib)} held back).
					</span>
				</div>
				<div class="stack meter-col">
					<div class="between-sm">
						<span class="sm semi">Disk</span>
						<span class="sm num">{diskUsed} of {ncap.disk_total_gib} GB used</span>
					</div>
					<Meter
						size="mid"
						label="Disk on {node.name}"
						total={ncap.disk_total_gib}
						valueText="{diskUsed} of {ncap.disk_total_gib} GB used"
						segments={[{ value: diskUsed, kind: lvl(meterLevel(diskUsed, ncap.disk_total_gib)) }]}
					/>
					<span class="xs {ncap.disk_free_gib < 20 ? 'err-text' : 'muted'}">
						{ncap.disk_free_gib} GB free · {slotLabel}.
					</span>
				</div>
			</div>
			{#if ncap.cached_images.length > 0}
				<div class="row g-8 cached-row">
					<span class="xs muted">Cached images:</span>
					{#each ncap.cached_images as img (img)}
						<span class="chip mono">{img}</span>
					{/each}
				</div>
			{/if}
		{:else if !online}
			<p class="xs muted">
				Offline. Existing {isMacNode ? 'macOS ' : ''}machines stay intact and will be usable again
				once the node reconnects.
			</p>
		{:else}
			<p class="xs muted">Connected. Waiting for the first capacity report…</p>
		{/if}
	</li>
{:else}
	<div class="stack compact-node">
		<div class="compact-head">
			<div class="row g-8">
				<span class="semi">{node.name}</span>
				<span class="badge s-{look.tone}" style="height:22px">
					<StatusShape shape={look.shape} />{look.label}
				</span>
			</div>
			{#if online && ncap && ram}
				<span class="sm num">{gb(ram.usedMib).replace(' GB', '')} of {gb(ram.poolMib)} RAM</span>
			{/if}
		</div>
		{#if online && ncap && ram}
			<Meter
				label="RAM on {node.name}"
				total={ram.poolMib}
				valueText="{gb(ram.usedMib)} of {gb(ram.poolMib)} used, {gb(ram.freeMib)} free"
				segments={[{ value: ram.usedMib, kind: lvl(meterLevel(ram.usedMib, ram.poolMib)) }]}
			/>
			<span class="xs {ram.freeMib < 8192 || slotsFull ? 'err-text' : 'muted'}">
				{gb(ram.freeMib)} free · {ncap.disk_free_gib} GB disk free · {slotLabel}.
			</span>
		{:else if !online}
			<span class="xs muted" title={node.last_seen_at ? utcTitle(node.last_seen_at) : undefined}>
				Offline{node.last_seen_at ? ` (last seen ${ago(node.last_seen_at)})` : ''}. {isMacNode
					? 'macOS machines'
					: 'Machines'} resume when it reconnects.
			</span>
		{:else}
			<span class="xs muted">Connected. Waiting for capacity report…</span>
		{/if}
	</div>
{/if}

<style>
	.compact-node {
		gap: 7px;
	}
	.compact-head {
		display: flex;
		justify-content: space-between;
		align-items: center;
		gap: 8px;
		flex-wrap: wrap;
	}
	.node-row {
		display: flex;
		flex-direction: column;
		gap: 12px;
		padding: 14px 16px;
	}
	.node-row.offline {
		background: color-mix(in srgb, var(--muted) 45%, transparent);
	}
	.node-head {
		display: flex;
		justify-content: space-between;
		align-items: center;
		flex-wrap: wrap;
		gap: 6px 12px;
	}
	.node-meters {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
		gap: 16px 28px;
	}
	.meter-col {
		gap: 7px;
	}
	.cached-row {
		flex-wrap: wrap;
		align-items: center;
	}
</style>
