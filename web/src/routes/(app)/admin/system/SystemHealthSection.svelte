<script lang="ts">
	// Health & storage tab on Admin → System (`/admin/system`):
	// Control plane subsystem health (`/api/system/health`), fleet capacity overview,
	// and controller storage locations (`StorageSection`).
	import {
		capacityQuery,
		getSession,
		machinesQuery,
		systemHealthQuery
	} from '#lib/data/queries.svelte.js';
	import { isActive, meterKind } from '#lib/domain/capacity.js';
	import { formatDurationShort, gb, plural, utcTitle } from '#lib/domain/format.js';
	import { componentStatusLook } from '#lib/domain/nodes.js';
	import StorageSection from '#lib/host/StorageSection.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	const session = getSession();
	const sysHealth = systemHealthQuery(() => session.canManageInfra);
	const cap = capacityQuery();
	const machines = machinesQuery();

	const COMPONENT_LABELS: Record<string, string> = {
		database: 'Database',
		leader: 'Leader lock',
		leader_lock: 'Leader lock',
		guacd: 'Console relay',
		storage: 'Artifact storage',
		nodes: 'Compute nodes'
	};

	function componentLabel(name: string): string {
		return COMPONENT_LABELS[name] ?? name;
	}

	const c = $derived(cap.data);
	const nodes = $derived(c?.nodes ?? []);
	const onlineNodes = $derived(nodes.filter((n) => n.status === 'online'));
	const activeMachines = $derived((machines.data ?? []).filter((m) => isActive(m)));
	const activeMib = $derived(activeMachines.reduce((s, m) => s + m.resources.memory_mib, 0));
	const activeVcpus = $derived(activeMachines.reduce((s, m) => s + m.resources.vcpus, 0));
	const diskUsed = $derived(c ? Math.max(0, c.disk_total_gib - c.disk_free_gib) : 0);
	const isObjectStore = $derived(c?.storage_backend === 'object_store');
</script>

<section class="card pad stack g-14 reveal-rise" style="--i:0" aria-labelledby="sys-health-t">
	<div class="between">
		<div class="row g-8">
			<h2 id="sys-health-t" class="sec-title">Control plane health</h2>
			{#if sysHealth.data}
				<StatusBadge look={componentStatusLook(sysHealth.data.status)} />
			{/if}
		</div>
		{#if sysHealth.data}
			<span class="xs muted num" title={utcTitle(sysHealth.data.checked_at)}>
				v{sysHealth.data.version} · up {formatDurationShort(sysHealth.data.uptime_secs)}
			</span>
		{/if}
	</div>

	{#if sysHealth.data}
		<div class="health-grid" role="list" aria-label="Control plane subsystems">
			{#each sysHealth.data.components as comp (comp.name)}
				{@const clook = componentStatusLook(comp.status)}
				<div class="comp-card stack g-4" role="listitem">
					<div class="between-sm" style="align-items:center">
						<span class="sm semi">{componentLabel(comp.name)}</span>
						<span
							class="chip {comp.status === 'ok'
								? 'ok'
								: comp.status === 'degraded'
									? 'warn'
									: 'err-chip'}"
						>
							<StatusShape shape={clook.shape} size={8} />
							{clook.label}
						</span>
					</div>
					<div class="between-sm xs muted">
						<span class="wrap-any">{comp.detail ?? clook.label}</span>
						{#if comp.latency_ms !== undefined}
							<span class="num nowrap">{comp.latency_ms} ms</span>
						{/if}
					</div>
				</div>
			{/each}
		</div>
	{:else if sysHealth.isPending}
		<div class="health-grid" aria-busy="true">
			{#each [1, 2, 3, 4] as i (i)}
				<Skeleton h="64px" r="8px" />
			{/each}
		</div>
	{:else}
		<ErrorNote
			error={sysHealth.error}
			context="Couldn’t load control plane health"
			onretry={() => sysHealth.refetch()}
		/>
	{/if}
</section>

<section class="card pad stack g-18 reveal-rise" style="--i:1" aria-labelledby="sys-storage-t">
	<div class="between">
		<div class="row g-8 min-0">
			<h2 id="sys-storage-t" class="sec-title">
				Controller &amp; storage{#if c}: <span class="mono semi">{c.hostname}</span>{/if}
			</h2>
			{#if nodes.length > 0}
				<span class="chip {onlineNodes.length === nodes.length ? 'ok' : 'warn'} num">
					{onlineNodes.length}/{nodes.length} nodes online
				</span>
			{/if}
		</div>
		{#if c}
			<span class="xs muted num">
				{gb(c.memory_total_mib)} RAM · {c.cpu_threads} threads · {c.disk_total_gib} GB disk
			</span>
		{/if}
	</div>

	{#if c}
		<div class="cap-grid">
			<div class="stack meter-col">
				<div class="between-sm">
					<span class="semi">Fleet RAM</span>
					<span class="sm num">
						{gb(c.memory_total_mib - c.memory_available_mib).replace(' GB', '')} of {gb(
							c.memory_total_mib
						)} used
					</span>
				</div>
				<Meter
					label="Fleet RAM"
					total={c.memory_total_mib}
					valueText="{gb(c.memory_reserved_mib)} reserved, {gb(activeMib)} for machines"
					segments={[
						{ value: c.memory_reserved_mib, kind: 'held' },
						{ value: activeMib, kind: 'used' }
					]}
				/>
				<div class="xs muted row g-12">
					<span><span class="key m-held hatch"></span>Reserved {gb(c.memory_reserved_mib)}</span>
					<span><span class="key m-used"></span>Machines {gb(activeMib)}</span>
					<span>
						{gb(Math.max(0, c.memory_available_mib - c.memory_reserved_mib))} free
					</span>
				</div>
				<span class="xs muted">
					Per-node RAM reserves are configured per compute node on <a href="/admin/nodes">Nodes</a>.
				</span>
			</div>

			<div class="stack meter-col">
				<div class="between-sm">
					<span class="semi">Allocated vCPU</span>
					<span class="sm num">{activeVcpus} vCPU on {c.cpu_threads} threads</span>
				</div>
				<Meter
					label="vCPU of running machines"
					total={Math.max(c.cpu_threads * 1.5, activeVcpus)}
					valueText="{activeVcpus} vCPU on {c.cpu_threads} threads"
					segments={[
						{ value: activeVcpus, kind: activeVcpus > c.cpu_threads * 1.5 ? 'warn' : 'used' }
					]}
				/>
				<span class="xs muted">
					{plural(activeMachines.length, 'active machine')} across the fleet. Per-node CPU and I/O telemetry
					lives on <a href="/admin/nodes">Nodes</a>.
				</span>
			</div>

			<div class="stack meter-col">
				<div class="between-sm">
					<span class="semi">{isObjectStore ? 'Artifact storage' : 'Disk'}</span>
					<span class="sm num">
						{isObjectStore ? 'Shared object storage' : `${diskUsed} of ${c.disk_total_gib} GB`}
					</span>
				</div>
				{#if isObjectStore}
					<span class="xs muted">
						Images and archives live in shared object storage; per-node local disk headroom is shown
						on <a href="/admin/nodes">Nodes</a>.
					</span>
				{:else}
					<Meter
						label="Disk capacity"
						total={c.disk_total_gib}
						valueText="{diskUsed} of {c.disk_total_gib} GB used"
						segments={[{ value: diskUsed, kind: meterKind(diskUsed, c.disk_total_gib) }]}
					/>
					<span class="xs muted">
						{c.disk_free_gib} GB free for machines, snapshots, and base images.
					</span>
				{/if}
			</div>
		</div>

		{#if !isObjectStore || (c.storage?.length ?? 0) > 0}
			<StorageSection storage={c.storage ?? []} />
		{/if}
	{:else if cap.isPending}
		<div class="cap-grid" aria-busy="true">
			{#each [1, 2, 3] as i (i)}
				<div class="stack skel-col">
					<Skeleton w="60%" />
					<Skeleton h="10px" r="9999px" />
					<Skeleton w="80%" h="12px" />
				</div>
			{/each}
		</div>
	{:else}
		<ErrorNote
			error={cap.error}
			context="Couldn’t load controller capacity and storage"
			onretry={() => cap.refetch()}
		/>
	{/if}
</section>

<style>
	.health-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(210px, 100%), 1fr));
		gap: 10px;
	}
	.comp-card {
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.err-chip {
		background: var(--status-error-soft);
		color: var(--status-error-text);
	}
	.cap-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(240px, 100%), 1fr));
		gap: 20px 32px;
	}
	.meter-col {
		gap: 7px;
	}
	.skel-col {
		gap: 9px;
	}
</style>
