<script lang="ts">
	// The signed-in app: sets the session context, starts live updates, renders the sidebar.
	import { page } from '$app/state';
	import { useQueryClient } from '@tanstack/svelte-query';
	import { onMount, type Snippet } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { User } from '#lib/api/types/User.js';
	import { live } from '#lib/data/live.svelte.js';
	import { machinesQuery, setSession, usersQuery, type Session } from '#lib/data/queries.svelte.js';
	import { canManage, canUse } from '#lib/domain/sharing.js';
	import Sidebar from './Sidebar.svelte';
	import Tour from './Tour.svelte';

	let { me, children }: { me: User; children: Snippet } = $props();

	const users = usersQuery();
	const byId = $derived(new Map((users.data ?? []).map((u) => [u.id, u])));
	const byLogin = $derived(new Map((users.data ?? []).map((u) => [u.login, u])));

	const session: Session = {
		get me() {
			return me;
		},
		get isAdmin() {
			return me.role === 'admin';
		},
		nameOf(id, fallback) {
			if (!id) return fallback ?? 'Testlab';
			if (id === me.id) return me.display_name;
			return byId.get(id)?.display_name ?? fallback ?? 'Someone';
		},
		nameOfLogin(login) {
			if (login === me.login) return me.display_name;
			return byLogin.get(login)?.display_name ?? login;
		},
		mine(list: Machine[] | undefined) {
			return (list ?? []).filter((m) => m.owner_id === me.id);
		},
		canUse(m: Machine) {
			return canUse(me, m);
		},
		canManage(m: Machine) {
			return canManage(me, m);
		}
	};
	setSession(session);

	const machines = machinesQuery();
	const qc = useQueryClient();
	onMount(() => {
		live.start(qc);
		return () => live.stop();
	});
</script>

<a href="#main" class="sr-only skip-link">Skip to content</a>
<div class="app">
	<Sidebar {session} machines={machines.data} />
	<main class="main" id="main" tabindex="-1">
		{#key page.url.pathname}
			<div class="page-enter">
				{@render children()}
			</div>
		{/key}
	</main>
</div>
<Tour />
