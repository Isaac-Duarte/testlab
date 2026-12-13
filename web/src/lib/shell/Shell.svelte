<script lang="ts">
	// The signed-in app: sets the session context, starts live updates, renders the sidebar.
	import { useQueryClient } from '@tanstack/svelte-query';
	import { onMount, type Snippet } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { User } from '#lib/api/types/User.js';
	import type { UserSummary } from '#lib/api/types/UserSummary.js';
	import { live } from '#lib/data/live.svelte.js';
	import {
		machinesQuery,
		setSession,
		userDirectoryQuery,
		type Session
	} from '#lib/data/queries.svelte.js';
	import { canManage, canUse, canViewConsole } from '#lib/domain/sharing.js';
	import Sidebar from './Sidebar.svelte';
	import Tour from './Tour.svelte';

	let { me, children }: { me: User; children: Snippet } = $props();

	const directory = userDirectoryQuery();
	const byId = $derived.by(() => {
		const map: Record<string, UserSummary> = {};
		for (const u of directory.data ?? []) map[u.id] = u;
		return map;
	});
	const byLogin = $derived.by(() => {
		const map: Record<string, UserSummary> = {};
		for (const u of directory.data ?? []) map[u.login] = u;
		return map;
	});

	const session: Session = {
		get me() {
			return me;
		},
		get role() {
			return me.role;
		},
		get isAdmin() {
			return me.role === 'admin';
		},
		get isOperator() {
			return me.role === 'operator';
		},
		get canManageInfra() {
			return me.role === 'admin' || me.role === 'operator';
		},
		get isViewer() {
			return me.role === 'viewer';
		},
		get canWriteMachines() {
			return me.role !== 'viewer';
		},
		nameOf(id, fallback) {
			if (!id) return fallback ?? 'Testlab';
			if (id === me.id) return me.display_name;
			return byId[id]?.display_name ?? fallback ?? 'Someone';
		},
		nameOfLogin(login) {
			if (login === me.login) return me.display_name;
			return byLogin[login]?.display_name ?? login;
		},
		mine(list: Machine[] | undefined) {
			return (list ?? []).filter((m) => m.owner_id === me.id);
		},
		canUse(m: Machine) {
			return canUse(me, m);
		},
		canViewConsole(m: Machine) {
			return canViewConsole(me, m);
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
		{@render children()}
	</main>
</div>
<Tour />
