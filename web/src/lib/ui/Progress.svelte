<script lang="ts">
	// Progress for long jobs. `value` 0..1, or null when unknown (sliding bar).
	let {
		value,
		label,
		size = 'md'
	}: { value: number | null | undefined; label: string; size?: 'hair' | 'md' | 'thick' } = $props();
	const pct = $derived(
		value === null || value === undefined ? null : Math.round(Math.max(0, Math.min(1, value)) * 100)
	);
</script>

<div
	class="prog {size === 'md' ? '' : size} {pct === null ? 'indeterminate' : ''}"
	role="progressbar"
	aria-label={label}
	aria-valuemin={0}
	aria-valuemax={100}
	aria-valuenow={pct ?? undefined}
>
	<span style:width={pct === null ? undefined : `${pct}%`}></span>
</div>
