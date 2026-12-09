<script lang="ts">
	import type { Snippet } from 'svelte';
	import Icon from './Icon.svelte';
	import type { IconName } from './icons.js';

	let {
		tone = 'plain',
		icon,
		children
	}: { tone?: 'plain' | 'info' | 'warn' | 'bad'; icon?: IconName; children: Snippet } = $props();
</script>

<div class="note {tone === 'plain' ? '' : tone}">
	{#if icon}<Icon name={icon} />{/if}
	<div style="flex:1">{@render children()}</div>
</div>
