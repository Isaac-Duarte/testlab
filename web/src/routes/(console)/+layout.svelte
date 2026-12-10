<script lang="ts">
	// Full-window pages without the sidebar (the console). Always dark.
	import { isUnauthenticated, LabApiError, SESSION_EXPIRED_ERROR } from '#lib/api/client.js';
	import { meQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
	const me = meQuery();
	const sessionExpired = $derived(
		me.error instanceof LabApiError && me.error.body.message === SESSION_EXPIRED_ERROR.message
	);
	const signedOut = $derived(sessionExpired || isUnauthenticated(me.error));
</script>

<div class="dark console-root">
	{#if signedOut}
		<main
			style="max-width:560px;margin:12vh auto;padding:0 16px;display:flex;flex-direction:column;gap:16px"
		>
			<h1 style="font-size:var(--text-2xl)">
				{sessionExpired ? 'Your session expired' : 'Couldn’t identify you'}
			</h1>
			<p class="muted">
				{sessionExpired
					? 'Your Cloudflare Access session expired. Sign in again to continue using Testlab.'
					: 'Sign in through Cloudflare Access to open Testlab.'}
			</p>
			<div class="row">
				<button type="button" class="btn btn-pri" onclick={() => window.location.reload()}>
					Sign in
				</button><a class="btn btn-gh" href="/">Back to machines</a>
			</div>
		</main>
	{:else if me.data}
		{@render children()}
	{:else if me.isPending}
		<p class="sr-only" role="status">Loading Testlab…</p>
	{:else}
		<main
			style="max-width:560px;margin:12vh auto;padding:0 16px;display:flex;flex-direction:column;gap:16px"
		>
			<ErrorNote error={me.error} context="Couldn’t open Testlab" onretry={() => me.refetch()} />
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
