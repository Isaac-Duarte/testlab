<script lang="ts">
	// WP-15: a machine's network condition as a chip (nothing when normal). Warns when labd
	// couldn't put it in effect.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { networkOptionsQuery } from '#lib/data/queries.svelte.js';
	import { netBadge, netLabel } from '#lib/domain/network.js';
	import Icon from '#lib/ui/Icon.svelte';

	let { m }: { m: Machine } = $props();
	const opts = networkOptionsQuery();
	const presets = $derived(opts.data?.presets ?? []);
	const text = $derived(netBadge(m.network_condition, presets));
	const icon = $derived(
		m.network_condition?.mode === 'offline'
			? 'unplug'
			: m.network_condition?.mode === 'isolated'
				? 'shield'
				: 'clock'
	);
	const title = $derived(
		`Network: ${netLabel(m.network_condition, presets)}${m.network_error ? `. Not in effect: ${m.network_error}` : ''}`
	);
</script>

{#if text}
	<span class="chip {m.network_error ? 'warn' : ''}" {title} data-testid="net-badge">
		<Icon name={m.network_error ? 'warning' : icon} size={12} /><span class="sr-only">
			Network:&#32;
		</span>{text}{#if m.network_error}<span class="sr-only">, not in effect</span>{/if}
	</span>
{/if}
