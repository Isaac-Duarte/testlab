<script lang="ts" module>
	export interface MeterSegment {
		value: number;
		/** used = grey; held = held back (hatched); add = this request (striped primary); warn/err = solid over-threshold */
		kind: 'used' | 'held' | 'add' | 'warn' | 'err';
		/** Optional stripe overlay for speculative/request segments in warn/err states. */
		striped?: boolean;
	}
</script>

<script lang="ts">
	// Capacity meter: grey = in use, striped = what this request would add.
	// Always paired with words (the caller prints the free amount next to it).
	let {
		segments,
		total,
		label,
		valueText,
		size = 'md',
		decorative = false
	}: {
		segments: MeterSegment[];
		total: number;
		label: string;
		valueText?: string;
		size?: 'thin' | 'mid' | 'md';
		decorative?: boolean;
	} = $props();

	const shown = $derived.by(() => {
		let left = 100;
		return segments.map((s) => {
			const w = total > 0 ? Math.min(left, Math.max(0, (s.value / total) * 100)) : 0;
			left -= w;
			return { ...s, w };
		});
	});
	const now = $derived(segments.reduce((n, s) => n + s.value, 0));
	const CLS = {
		used: 'm-used',
		held: 'm-held hatch',
		add: 'm-add stripes',
		warn: 'm-warn',
		err: 'm-err'
	};
</script>

{#if decorative}
	<div class="meter {size === 'md' ? '' : size}" aria-hidden="true">
		{#each shown as s, i (i)}
			<span
				class="{CLS[s.kind]}{s.striped && s.kind !== 'add' ? ' stripes' : ''}"
				style:width="{s.w}%"
			></span>
		{/each}
	</div>
{:else}
	<div
		class="meter {size === 'md' ? '' : size}"
		role="meter"
		aria-label={label}
		aria-valuemin={0}
		aria-valuemax={Math.round(total)}
		aria-valuenow={Math.round(Math.min(now, total))}
		aria-valuetext={valueText}
	>
		{#each shown as s, i (i)}
			<span
				class="{CLS[s.kind]}{s.striped && s.kind !== 'add' ? ' stripes' : ''}"
				style:width="{s.w}%"
			></span>
		{/each}
	</div>
{/if}
