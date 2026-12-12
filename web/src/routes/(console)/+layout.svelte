<script lang="ts">
	// Full-window pages without the sidebar (the console). Always dark.
	import '#lib/console/console-chrome.css';
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { isUnauthenticated, LabApiError, SESSION_EXPIRED_ERROR } from '#lib/api/client.js';
	import { signedOutRedirectTarget } from '#lib/data/auth-redirect.js';
	import { live } from '#lib/data/live.svelte.js';
	import { authStatusQuery, meQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
	const me = meQuery();
	const authStatus = authStatusQuery();
	const sessionExpired = $derived(
		live.status === 'expired' ||
			(me.error instanceof LabApiError && me.error.body.message === SESSION_EXPIRED_ERROR.message)
	);
	const signedOut = $derived(sessionExpired || isUnauthenticated(me.error));
	const redirectTarget = $derived(signedOutRedirectTarget(authStatus.data, page.url));

	// When built-in local or OIDC auth is active, send signed-out visitors to /bootstrap or /login.
	$effect(() => {
		if (!signedOut || !redirectTarget) return;
		void goto(redirectTarget, { replaceState: true });
	});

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
				{sessionExpired ? 'Session expired' : 'Sign in required'}
			</h1>
			<p class="muted">
				{#if redirectTarget}
					Sign in to continue.
				{:else}
					Sign in required. Open Testlab through Cloudflare Access, or reload to sign in again.
				{/if}
			</p>
			<div class="row g-8">
				{#if redirectTarget}
					<a class="btn btn-pri" href={redirectTarget}>Sign in</a>
				{:else}
					<button type="button" class="btn btn-pri" onclick={() => window.location.reload()}>
						Sign in
					</button>
				{/if}<a class="btn btn-gh" href="/">Back to machines</a>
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
		min-height: 100dvh;
		background: var(--console-background);
		color: var(--console-foreground);
	}
	.console-loading {
		min-height: 100vh;
		min-height: 100dvh;
		display: flex;
		align-items: center;
		justify-content: center;
		gap: 10px;
		font-size: 14px;
		color: var(--console-subtle);
	}
</style>
