<script lang="ts" generics="T extends string">
	// Segmented control: a group of toggle buttons (aria-pressed), one pressed at a time.
	let {
		value = $bindable(),
		options,
		label
	}: { value: T; options: { value: T; label: string; count?: number }[]; label: string } = $props();
</script>

<div class="seg" role="group" aria-label={label}>
	{#each options as o (o.value)}
		<button type="button" aria-pressed={value === o.value} onclick={() => (value = o.value)}>
			{o.label}{#if o.count !== undefined}<span class="count">{o.count}</span>{/if}
		</button>
	{/each}
</div>
