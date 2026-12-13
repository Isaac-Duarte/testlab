<script lang="ts">
	// Pure monochrome SVG sparkline with subtle area fill, tabular current value, and min/max range.
	let {
		values,
		label,
		current,
		min,
		max,
		formatValue = (v: number) => String(Math.round(v)),
		tone = 'default',
		height = 40,
		emptyText = 'Waiting for samples…'
	}: {
		values: readonly number[];
		label: string;
		current?: string;
		min?: number;
		max?: number;
		formatValue?: (v: number) => string;
		tone?: 'default' | 'warn' | 'err';
		height?: number;
		emptyText?: string;
	} = $props();

	const W = 160;
	const H = 40;
	const PAD_Y = 3;

	const clean = $derived(values.filter((v) => Number.isFinite(v)));

	const stats = $derived.by(() => {
		if (clean.length === 0) return null;
		let lo = clean[0] ?? 0;
		let hi = clean[0] ?? 0;
		for (const v of clean) {
			if (v < lo) lo = v;
			if (v > hi) hi = v;
		}
		const last = clean[clean.length - 1] ?? 0;
		const domMin = min !== undefined ? Math.min(min, lo) : lo;
		const domMax = max !== undefined ? Math.max(max, hi) : hi;
		const span = domMax - domMin;
		const yOf = (v: number) => {
			if (span <= 0) return H / 2;
			const ratio = (v - domMin) / span;
			return H - PAD_Y - ratio * (H - PAD_Y * 2);
		};

		const pts: { x: number; y: number }[] =
			clean.length === 1
				? [
						{ x: 0, y: yOf(last) },
						{ x: W, y: yOf(last) }
					]
				: clean.map((v, i) => ({
						x: (i / (clean.length - 1)) * W,
						y: yOf(v)
					}));

		const linePoints = pts.map((p) => `${p.x.toFixed(1)},${p.y.toFixed(1)}`).join(' ');
		const areaPoints = `0,${H} ${linePoints} ${W},${H}`;
		const end = pts[pts.length - 1] ?? { x: W, y: H / 2 };

		return {
			lo,
			hi,
			last,
			linePoints,
			areaPoints,
			end
		};
	});

	const currentText = $derived(current ?? (stats ? formatValue(stats.last) : '—'));
	const rangeText = $derived(
		stats ? `Min ${formatValue(stats.lo)} · Max ${formatValue(stats.hi)}` : ''
	);
	const ariaLabel = $derived(
		stats
			? `${label}: ${currentText}. ${rangeText} across ${clean.length} ${clean.length === 1 ? 'sample' : 'samples'}.`
			: `${label}: no samples yet.`
	);
</script>

<div
	class="spark stack g-4 min-0"
	class:tone-warn={tone === 'warn'}
	class:tone-err={tone === 'err'}
>
	<div class="between-sm spark-head">
		<span class="xs muted spark-label">{label}</span>
		<span class="sm semi num spark-val">{currentText}</span>
	</div>
	{#if stats}
		<div class="spark-plot" style:height="{height}px" title={rangeText}>
			<svg
				viewBox="0 0 {W} {H}"
				preserveAspectRatio="none"
				class="spark-svg"
				role="img"
				aria-label={ariaLabel}
			>
				<line x1="0" y1={H - 0.5} x2={W} y2={H - 0.5} class="spark-base" />
				<polygon points={stats.areaPoints} class="spark-fill" />
				<polyline points={stats.linePoints} class="spark-line" />
			</svg>
		</div>
		<div class="between-sm xs muted num spark-range" title={rangeText}>
			<span>min {formatValue(stats.lo)}</span>
			<span>max {formatValue(stats.hi)}</span>
		</div>
	{:else}
		<div class="spark-empty xs muted" style:height="{height}px">{emptyText}</div>
	{/if}
</div>

<style>
	.spark {
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--card);
		--spark-stroke: var(--foreground);
	}
	.spark.tone-warn {
		--spark-stroke: var(--status-busy);
	}
	.spark.tone-warn .spark-val {
		color: var(--status-busy-text);
	}
	.spark.tone-err {
		--spark-stroke: var(--status-error);
	}
	.spark.tone-err .spark-val {
		color: var(--status-error-text);
	}
	.spark-head {
		align-items: baseline;
	}
	.spark-label {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.spark-val {
		white-space: nowrap;
		flex: none;
	}
	.spark-plot {
		width: 100%;
		overflow: hidden;
	}
	.spark-svg {
		display: block;
		width: 100%;
		height: 100%;
	}
	.spark-base {
		stroke: var(--border);
		stroke-width: 1;
		vector-effect: non-scaling-stroke;
	}
	.spark-fill {
		fill: var(--spark-stroke);
		fill-opacity: 0.1;
		stroke: none;
	}
	.spark-line {
		fill: none;
		stroke: var(--spark-stroke);
		stroke-width: 1.75;
		stroke-linejoin: round;
		stroke-linecap: round;
		vector-effect: non-scaling-stroke;
	}
	.spark-empty {
		display: flex;
		align-items: center;
		border-bottom: 1px dashed var(--border);
	}
	.spark-range {
		font-size: 11px;
		line-height: 1.2;
	}
</style>
