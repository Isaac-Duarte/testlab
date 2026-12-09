<script lang="ts">
	// "(?)" help hint: a popover on click or focus, so touch and keyboard users get it too.
	import { Popover } from 'bits-ui';
	import type { Snippet } from 'svelte';

	let { label, children }: { label: string; children: Snippet } = $props();
</script>

<Popover.Root>
	<Popover.Trigger class="hint-btn" aria-label={`What is ${label}?`}>?</Popover.Trigger>
	<Popover.Portal>
		<Popover.Content class="popover" sideOffset={6} align="start">
			{@render children()}
		</Popover.Content>
	</Popover.Portal>
</Popover.Root>
