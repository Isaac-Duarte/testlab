<script lang="ts">
	// Everything with the sidebar. Waits for "who am I" first: pages can rely on the session.
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { isUnauthenticated, LabApiError, SESSION_EXPIRED_ERROR } from '#lib/api/client.js';
	import { live } from '#lib/data/live.svelte.js';
	import { authStatusQuery, meQuery } from '#lib/data/queries.svelte.js';
	import Shell from '#lib/shell/Shell.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Logo from '#lib/shell/Logo.svelte';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
	const me = meQuery();
	const authStatus = authStatusQuery();
	const sessionExpired = $derived(
		live.status === 'expired' ||
			(me.error instanceof LabApiError && me.error.body.message === SESSION_EXPIRED_ERROR.message)
	);
	const signedOut = $derived(sessionExpired || isUnauthenticated(me.error));

	// When built-in local or OIDC auth is active, send signed-out visitors to /bootstrap or /login.
	$effect(() => {
		if (!signedOut || !authStatus.data) return;
		const cfg = authStatus.data;
		if (cfg.bootstrap_required) {
			void goto('/bootstrap', { replaceState: true });
			return;
		}
		if (cfg.local_enabled || cfg.oidc_enabled) {
			const next = `${page.url.pathname}${page.url.search}`;
			const target = next && next !== '/' ? `/login?next=${encodeURIComponent(next)}` : '/login';
			void goto(target, { replaceState: true });
		}
	});
</script>

{#if signedOut}
	<main
		style="max-width:560px;margin:12vh auto;padding:0 16px;display:flex;flex-direction:column;gap:20px"
	>
		<div style="display:flex;gap:8px;align-items:center"><Logo /></div>
		<h1 style="font-size:var(--text-3xl);line-height:40px">
			{sessionExpired ? 'Session expired' : 'Sign in required'}
		</h1>
		<p style="font-size:16px;line-height:24px" class="muted">
			{#if authStatus.data?.local_enabled || authStatus.data?.oidc_enabled}
				Sign in to continue.
			{:else}
				Sign in required. Open Testlab through Cloudflare Access, or reload to sign in again.
			{/if}
		</p>
		<div class="row g-8">
			{#if authStatus.data?.local_enabled || authStatus.data?.oidc_enabled}
				<a class="btn btn-pri" href="/login">Sign in</a>
			{:else}
				<button type="button" class="btn btn-pri" onclick={() => window.location.reload()}>
					Sign in
				</button>
			{/if}
		</div>
	</main>
{:else if me.data}
	<Shell me={me.data}>{@render children()}</Shell>
{:else if me.isPending}
	<div class="app" aria-busy="true">
		<div class="side-rail">
			<aside class="side" aria-label="Loading navigation">
				<div style="padding:2px 10px 14px;display:flex;gap:8px;align-items:center"><Logo /></div>
				{#each [1, 2, 3] as i (i)}<div style="padding:9px 10px"><Skeleton w="70%" /></div>{/each}
			</aside>
		</div>
		<main class="main">
			<div class="page">
				<Skeleton w="220px" h="34px" /><Skeleton h="96px" r="10px" /><Skeleton h="240px" r="10px" />
			</div>
		</main>
	</div>
	<span class="sr-only" role="status">Loading Testlab…</span>
{:else}
	<main
		style="max-width:560px;margin:12vh auto;padding:0 16px;display:flex;flex-direction:column;gap:20px"
	>
		<div style="display:flex;gap:8px;align-items:center"><Logo /></div>
		<ErrorNote error={me.error} context="Couldn’t open Testlab" onretry={() => me.refetch()} />
	</main>
{/if}
