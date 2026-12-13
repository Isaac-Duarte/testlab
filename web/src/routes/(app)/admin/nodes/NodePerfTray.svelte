<script lang="ts">
	// Inline performance trends tray inside a node card: CPU %, RAM %, Disk I/O, and WS RTT sparklines.
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import { nodeMetricsQuery } from '#lib/data/queries.svelte.js';
	import { formatCpuPct, formatThroughput, gb } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Sparkline from '#lib/ui/Sparkline.svelte';

	let { node }: { node: NodeInfo } = $props();

	const metrics = nodeMetricsQuery(() => node.id);
	const points = $derived(metrics.data?.points ?? []);

	const cpuValues = $derived(
		points.filter((p) => p.cpu_usage_pct !== undefined).map((p) => p.cpu_usage_pct!)
	);
	const latestCpu = $derived(cpuValues[cpuValues.length - 1]);
	const cpuTone = $derived<'default' | 'warn' | 'err'>(
		latestCpu !== undefined && latestCpu >= 95
			? 'err'
			: latestCpu !== undefined && latestCpu >= 80
				? 'warn'
				: 'default'
	);

	const ramPctValues = $derived(
		points.map((p) =>
			p.memory_total_mib > 0 ? Math.min(100, (p.memory_used_mib / p.memory_total_mib) * 100) : 0
		)
	);
	const latestPoint = $derived(points[points.length - 1]);
	const latestRamPct = $derived(ramPctValues[ramPctValues.length - 1]);
	const ramTone = $derived<'default' | 'warn' | 'err'>(
		latestRamPct !== undefined && latestRamPct >= 95
			? 'err'
			: latestRamPct !== undefined && latestRamPct >= 85
				? 'warn'
				: 'default'
	);

	const diskIoValues = $derived(
		points
			.filter(
				(p) => p.disk_read_bytes_per_sec !== undefined || p.disk_write_bytes_per_sec !== undefined
			)
			.map((p) => (p.disk_read_bytes_per_sec ?? 0) + (p.disk_write_bytes_per_sec ?? 0))
	);

	const rttValues = $derived(
		points.filter((p) => p.ws_rtt_ms !== undefined).map((p) => p.ws_rtt_ms!)
	);
	const latestRtt = $derived(rttValues[rttValues.length - 1]);
	const rttTone = $derived<'default' | 'warn' | 'err'>(
		latestRtt !== undefined && latestRtt >= 400
			? 'err'
			: latestRtt !== undefined && latestRtt >= 150
				? 'warn'
				: 'default'
	);
</script>

<div
	class="perf-tray divider-top stack g-10 tray-in"
	role="region"
	aria-label="Performance trends for {node.name}"
>
	<div class="between-sm">
		<span class="xs semi muted">Performance trends</span>
		{#if points.length > 0}
			<span class="xs muted num">{points.length} {points.length === 1 ? 'sample' : 'samples'}</span>
		{/if}
	</div>

	{#if metrics.isPending}
		<div class="perf-grid" aria-busy="true">
			{#each [1, 2, 3, 4] as i (i)}
				<Skeleton h="88px" r="8px" />
			{/each}
		</div>
	{:else if metrics.isError}
		<ErrorNote
			error={metrics.error}
			context="Couldn’t load performance trends"
			onretry={() => metrics.refetch()}
		/>
	{:else if points.length === 0}
		<p class="xs muted">No telemetry samples recorded for {node.name} yet.</p>
	{:else}
		<div class="perf-grid">
			<Sparkline
				label="CPU"
				values={cpuValues}
				min={0}
				max={100}
				formatValue={formatCpuPct}
				tone={cpuTone}
			/>
			<Sparkline
				label="RAM"
				values={ramPctValues}
				min={0}
				max={100}
				current={latestPoint && latestRamPct !== undefined
					? `${gb(latestPoint.memory_used_mib)} (${Math.round(latestRamPct)}%)`
					: undefined}
				formatValue={formatCpuPct}
				tone={ramTone}
			/>
			<Sparkline label="Disk I/O" values={diskIoValues} min={0} formatValue={formatThroughput} />
			<Sparkline
				label="WS RTT"
				values={rttValues}
				min={0}
				formatValue={(v: number) => `${Math.round(v)} ms`}
				tone={rttTone}
			/>
		</div>
	{/if}
</div>

<style>
	.perf-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(180px, 100%), 1fr));
		gap: 10px;
	}
</style>
