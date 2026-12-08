<script lang="ts">
	// Tooltip (Bits UI): 300 ms in, 0 out, max 320 px. Shows on keyboard focus too.
	// Wrap disabled controls in a span so the tip still explains why they're disabled.
	import { Tooltip } from 'bits-ui';
	import type { Snippet } from 'svelte';

	let { text, children }: { text: string; children: Snippet } = $props();
</script>

<Tooltip.Root delayDuration={300}>
	<Tooltip.Trigger>
		{#snippet child({ props })}
			<span {...props} style="display:inline-flex">{@render children()}</span>
		{/snippet}
	</Tooltip.Trigger>
	<Tooltip.Portal>
		<Tooltip.Content class="tooltip" sideOffset={6}>{text}</Tooltip.Content>
	</Tooltip.Portal>
</Tooltip.Root>
