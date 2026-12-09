<script lang="ts">
	import { ICONS, type IconName } from './icons.js';

	let {
		name,
		size = 16,
		stroke = 2,
		class: cls = ''
	}: { name: IconName; size?: number; stroke?: number; class?: string } = $props();
</script>

<svg
	class={cls}
	width={size}
	height={size}
	viewBox="0 0 24 24"
	fill="none"
	stroke="currentColor"
	stroke-width={name === 'more' ? 3.4 : stroke}
	stroke-linecap="round"
	stroke-linejoin="round"
	aria-hidden="true"
>
	<path d={ICONS[name]}></path>
</svg>
