<script lang="ts">
	// Full-window pages without the sidebar (the console). Always dark.
	import { LabApiError } from '#lib/api/client.js';
	import { meQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
	const me = meQuery();
	const signedOut = $derived(me.error instanceof LabApiError && me.error.status === 401);
</script>

<div class="dark console-root">
	{#if me.data}
		{@render children()}
	{:else if me.isPending}
		<p class="sr-only" role="status">Loading Testlab…</p>
	{:else}
		<main
			style="max-width:560px;margin:12vh auto;padding:0 16px;display:flex;flex-direction:column;gap:16px"
		>
			{#if signedOut}
				<h1 style="font-size:var(--text-2xl)">Couldn’t identify you</h1>
				<p class="muted">
					Open Testlab from a device on the tailnet, using the address your admin gave you.
				</p>
				<div class="row">
					<button type="button" class="btn btn-pri" onclick={() => me.refetch()}>
						Try again
					</button><a class="btn btn-gh" href="/">Back to machines</a>
				</div>
			{:else}
				<ErrorNote error={me.error} context="Couldn’t open Testlab" onretry={() => me.refetch()} />
			{/if}
		</main>
	{/if}
</div>

<style>
	.console-root {
		min-height: 100vh;
		background: var(--console-background);
		color: var(--console-foreground);
	}
</style>
