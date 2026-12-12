<script lang="ts">
	// Status = shape + word + colour. Read by screen readers as "Status: Running".
	import type { StatusLook } from '#lib/domain/status.js';
	import StatusShape from './StatusShape.svelte';

	let {
		look,
		dense = false,
		pulse,
		class: cls = '',
		title,
		style
	}: {
		look: StatusLook;
		dense?: boolean;
		pulse?: boolean;
		class?: string;
		title?: string;
		style?: string;
	} = $props();

	const livePulse = $derived(
		pulse ??
			(look.tone === 'run' && look.shape === 'circle' && !dense && look.label !== 'Succeeded')
	);
</script>

<span class="{dense ? 'dense xs' : 'badge'} s-{look.tone} {cls}" {title} {style}>
	<StatusShape shape={look.shape} pulse={livePulse} /><span class="sr-only">
		Status:&#32;
	</span>{look.label}
</span>
