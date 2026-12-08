<script lang="ts">
	import type { Snippet } from 'svelte';
	import Icon, { type IconName } from './Icon.svelte';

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
