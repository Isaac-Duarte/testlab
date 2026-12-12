<script lang="ts">
	import type { Shape } from '#lib/domain/status.js';

	let {
		shape,
		size = 10,
		pulse = false
	}: { shape: Shape; size?: number; pulse?: boolean } = $props();
</script>

<svg
	class="status-svg {shape === 'ring' ? 'spin' : ''}"
	width={size}
	height={size}
	viewBox="0 0 10 10"
	aria-hidden="true"
>
	{#if shape === 'circle'}
		{#if pulse}
			<circle
				class="status-pulse"
				cx="5"
				cy="5"
				r="4"
				fill="none"
				stroke="currentColor"
				stroke-width="1.2"
			/>
		{/if}
		<circle cx="5" cy="5" r="4" fill="currentColor" />
	{:else if shape === 'square'}
		<rect x="1.5" y="1.5" width="7" height="7" rx="1.5" fill="currentColor" />
	{:else if shape === 'ring'}
		<circle
			cx="5"
			cy="5"
			r="3.6"
			fill="none"
			stroke="currentColor"
			stroke-opacity="0.22"
			stroke-width="1.8"
		/>
		<circle
			cx="5"
			cy="5"
			r="3.6"
			fill="none"
			stroke="currentColor"
			stroke-width="1.8"
			stroke-dasharray="15 8"
			stroke-linecap="round"
		/>
	{:else if shape === 'triangle'}
		<path d="M5 0.6L9.6 9H0.4Z" fill="currentColor" />
	{:else if shape === 'bars'}
		<path d="M2 1.5h2v7H2ZM6 1.5h2v7H6Z" fill="currentColor" />
	{:else if shape === 'moon'}
		<path d="M8.3 6.2A3.6 3.6 0 0 1 3.8 1.7a3.8 3.8 0 1 0 4.5 4.5Z" fill="currentColor" />
	{:else}
		<path d="M5 0.8L9.2 5L5 9.2L0.8 5Z" fill="currentColor" />
	{/if}
</svg>
