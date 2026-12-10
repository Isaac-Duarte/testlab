<script lang="ts">
	// Full-window pages without the sidebar (the console). Always dark.
	import { onMount } from 'svelte';
	import { isUnauthenticated, LabApiError, SESSION_EXPIRED_ERROR } from '#lib/api/client.js';
	import { meQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
	const me = meQuery();
	const sessionExpired = $derived(
		me.error instanceof LabApiError && me.error.body.message === SESSION_EXPIRED_ERROR.message
	);
	const signedOut = $derived(sessionExpired || isUnauthenticated(me.error));

	onMount(() => {
		document.documentElement.classList.add('console-page');
		return () => document.documentElement.classList.remove('console-page');
	});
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
		<div class="console-loading" role="status">
			<Spinner size={18} style="color:var(--console-status-busy)" />
			<span>Loading Testlab…</span>
		</div>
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
	.console-loading {
		min-height: 100vh;
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 10px;
		font-size: 14px;
		color: var(--console-subtle);
	}
</style>
