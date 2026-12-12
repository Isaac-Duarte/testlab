<script lang="ts">
	import type { Component } from 'svelte';
	import { QueryClientProvider } from '@tanstack/svelte-query';
	import { createQueryClient } from './data/query.js';

	let {
		component: Comp,
		props = {}
	}: {
		// eslint-disable-next-line @typescript-eslint/no-explicit-any
		component: Component<any>;
		props?: Record<string, unknown>;
	} = $props();

	const client = createQueryClient();
</script>

<QueryClientProvider {client}>
	<Comp {...props} />
</QueryClientProvider>
