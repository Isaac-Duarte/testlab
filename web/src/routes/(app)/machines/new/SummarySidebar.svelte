<script lang="ts">
	// Right-hand live summary of the machine being configured, including host RAM and
	// personal RAM quota meters.
	import type { Image } from '#lib/api/types/Image.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import type { Resources } from '#lib/api/types/Resources.js';
	import { meterKind, type Cost, type HostRam } from '#lib/domain/capacity.js';
	import type { OsChoice } from '#lib/domain/catalog.js';
	import { gb } from '#lib/domain/format.js';
	import Meter from '#lib/ui/Meter.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';

	let {
		n,
		names,
		finalName,
		os,
		base,
		isIsoBoot = false,
		resources,
		diskGib,
		softwareLabel,
		nodeLabel,
		previewNode = undefined,
		targetNodeDisk = null,
		visibilityLabel = 'Private',
		ram,
		capacityPending,
		cost
	}: {
		n: number;
		names: string[];
		finalName: string;
		os: OsChoice;
		base: Image | undefined;
		isIsoBoot?: boolean;
		resources: Resources;
		diskGib: number;
		softwareLabel: string;
		nodeLabel: string;
		previewNode?: NodeInfo;
		targetNodeDisk?: { totalGib: number; freeGib: number } | null;
		visibilityLabel?: string;
		ram: HostRam | null;
		capacityPending: boolean;
		cost: Cost;
	} = $props();

	const isMac = $derived(os.os === 'mac_os');
	const ramHeading = $derived(
		previewNode
			? `RAM on ${previewNode.name}`
			: isMac
				? 'RAM on the Mac node'
				: 'RAM on compute node'
	);
	const diskUsedGib = $derived(
		targetNodeDisk ? Math.max(0, targetNodeDisk.totalGib - targetNodeDisk.freeGib) : 0
	);
</script>

<aside class="card pad side-col stack g-16" aria-label="Summary">
	<h2 class="sec-title">{n > 1 ? `Your ${n} machines` : 'Your machine'}</h2>
	<div class="identity">
		<OsIcon kind={os.kind} />
		<div class="min-0">
			<div class="mono semi wrap-any">
				{n > 1 ? `${names[0]} to ${names[n - 1]}` : finalName || '…'}
			</div>
			<div class="sm muted wrap-any">
				{isIsoBoot
					? `Boot from ISO · ${os.name}`
					: base
						? `${os.name}, from ${base.name}`
						: os.name}
			</div>
		</div>
	</div>
	<div class="stack g-8 sm">
		<div class="spec-row">
			<span class="muted">Size</span><span class="num ta-r">
				{gb(resources.memory_mib)}, {resources.vcpus} vCPU, {diskGib} GB disk{n > 1 ? ' each' : ''}
			</span>
		</div>
		<div class="spec-row">
			<span class="muted">Node</span><span class="ta-r wrap-any">{nodeLabel}</span>
		</div>
		<div class="spec-row">
			<span class="muted">Visibility</span><span class="ta-r wrap-any">{visibilityLabel}</span>
		</div>
		<div class="spec-row">
			<span class="muted">Software</span><span class="ta-r">{softwareLabel}</span>
		</div>
		<div class="spec-row">
			<span class="muted">Ready in</span><span class="ta-r">
				{isIsoBoot
					? 'Starts right away'
					: os.minutes <= 1
						? 'under a minute'
						: `about ${os.minutes} min`}
			</span>
		</div>
	</div>
	<hr class="rule" />
	<div class="stack g-8">
		<div class="between-base">
			<span class="semi wrap-any">{ramHeading}</span>{#if ram}<span class="sm num">
					{gb(ram.usedMib + cost.host.addMib).replace(' GB', '')} of {gb(ram.poolMib)}
				</span>{/if}
		</div>
		{#if ram}
			<Meter
				label="{ramHeading} after this machine"
				total={ram.poolMib}
				valueText="{gb(ram.usedMib)} in use, this adds {gb(cost.host.addMib)}"
				segments={[
					{ value: ram.usedMib, kind: 'used' },
					{ value: cost.host.addMib, kind: cost.host.fits ? 'add' : 'err' }
				]}
			/>
			<span class="xs {cost.host.fits ? 'muted' : 'err-text'}">
				{cost.host.fits
					? `Leaves ${gb(cost.host.freeAfterMib)} free of ${gb(ram.poolMib)} for machines.`
					: (cost.problems[0]?.message ?? `Doesn’t fit: only ${gb(ram.freeMib)} free.`)}
			</span>
		{:else if !cost.host.fits && cost.problems[0]}
			<span class="xs err-text">{cost.problems[0].message}</span>
		{:else if capacityPending}
			<span class="xs muted">Checking node capacity…</span>
		{/if}
	</div>
	{#if targetNodeDisk && targetNodeDisk.totalGib > 0}
		<div class="stack g-8">
			<div class="between-base">
				<span class="semi wrap-any">Disk on {previewNode?.name ?? 'node'}</span>
				<span class="sm num">{targetNodeDisk.freeGib} GB free</span>
			</div>
			<Meter
				size="thin"
				label="Disk headroom on {previewNode?.name ?? 'node'}"
				total={targetNodeDisk.totalGib}
				valueText="{diskUsedGib} of {targetNodeDisk.totalGib} GB used ({targetNodeDisk.freeGib} GB free)"
				segments={[{ value: diskUsedGib, kind: meterKind(diskUsedGib, targetNodeDisk.totalGib) }]}
			/>
			<span class="xs muted">
				{diskUsedGib} of {targetNodeDisk.totalGib} GB used; thin-provisioned disks grow as written.
			</span>
		</div>
	{/if}
	<div class="stack g-8">
		<div class="between-base">
			<span class="semi">Your RAM quota</span>
			<span class="sm num">
				{cost.quota.exempt
					? 'None'
					: `${gb(cost.quota.after.memoryMib).replace(' GB', '')} of ${gb(cost.quota.max.max_memory_mib)}`}
			</span>
		</div>
		{#if !cost.quota.exempt}
			<Meter
				size="thin"
				label="Your RAM quota after this machine"
				total={cost.quota.max.max_memory_mib}
				valueText="{gb(cost.quota.use.memoryMib)} used by your running machines, this adds {gb(
					cost.host.addMib
				)}"
				segments={[
					{ value: cost.quota.use.memoryMib, kind: 'used' },
					{ value: cost.host.addMib, kind: cost.quota.fits ? 'add' : 'err' }
				]}
			/>
		{/if}
		<span class="xs {cost.quota.fits ? 'muted' : 'err-text'}">
			{#if cost.quota.exempt}Admins have no quota.
			{:else if cost.quota.fits}Fits. Your running machines use {gb(cost.quota.use.memoryMib)}.
			{:else}Over your quota. Stop a machine or ask an admin for more.{/if}
		</span>
	</div>
</aside>

<style>
	.identity {
		display: flex;
		gap: 12px;
		align-items: center;
	}
	.spec-row {
		display: flex;
		justify-content: space-between;
		gap: 12px;
	}
</style>
