<script lang="ts">
	import '@fontsource-variable/inter';
	import '@fontsource-variable/instrument-sans/wdth.css';
	import '@fontsource-variable/jetbrains-mono';
	import '../app.css';
	import '#lib/ui/testlab.css';
	import { QueryClientProvider } from '@tanstack/svelte-query';
	import { Tooltip } from 'bits-ui';
	import { queryClient } from '#lib/data/query.js';
	import Toaster from '#lib/ui/Toaster.svelte';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
</script>

<QueryClientProvider client={queryClient}>
	<Tooltip.Provider delayDuration={300} skipDelayDuration={0}>
		{@render children()}
		<Toaster />
	</Tooltip.Provider>
</QueryClientProvider>
