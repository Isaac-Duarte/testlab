<script lang="ts">
	// Admin → Software page (`/admin/software`): three clean tabs for Packs, Profiles, and Runbooks.
	import { Tabs } from 'bits-ui';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import {
		getSession,
		packProfilesQuery,
		packsQuery,
		runbooksQuery
	} from '#lib/data/queries.svelte.js';
	import PacksTab from './PacksTab.svelte';
	import ProfilesTab from './ProfilesTab.svelte';
	import RunbooksTab from './RunbooksTab.svelte';

	const session = getSession();
	const packs = packsQuery(() => session.isAdmin);
	const profiles = packProfilesQuery(undefined, () => session.isAdmin);
	const runbooks = runbooksQuery(() => session.isAdmin);

	type SoftwareTab = 'packs' | 'profiles' | 'runbooks';
	const TABS: SoftwareTab[] = ['packs', 'profiles', 'runbooks'];
	const tab = $derived.by<SoftwareTab>(() => {
		const raw = page.url.searchParams.get('tab') as SoftwareTab | null;
		return raw && TABS.includes(raw) ? raw : 'packs';
	});

	function setTab(next: SoftwareTab) {
		if (next === tab) return;
		const u = new URL(page.url.href);
		if (next === 'packs') u.searchParams.delete('tab');
		else u.searchParams.set('tab', next);
		void goto(u, { replace: true, reset: false });
	}
</script>

<svelte:head><title>Software · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Software</h1>
			<p class="lead">Manage software packs, environment profiles, and standalone runbooks.</p>
		</div>
	</div>

	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin to add software packs, profiles, or runbooks.</span>
		</div>
	{:else}
		<Tabs.Root value={tab} onValueChange={(v) => setTab(v as SoftwareTab)}>
			<Tabs.List class="tabs" aria-label="Software management sections">
				<Tabs.Trigger class="tab" value="packs">
					Packs{#if packs.data}<span class="count">{packs.data.length}</span>{/if}
				</Tabs.Trigger>
				<Tabs.Trigger class="tab" value="profiles">
					Profiles{#if profiles.data}<span class="count">{profiles.data.length}</span>{/if}
				</Tabs.Trigger>
				<Tabs.Trigger class="tab" value="runbooks">
					Runbooks{#if runbooks.data}<span class="count">{runbooks.data.length}</span>{/if}
				</Tabs.Trigger>
			</Tabs.List>
			<Tabs.Content value="packs" style="padding-top:20px">
				<PacksTab />
			</Tabs.Content>
			<Tabs.Content value="profiles" style="padding-top:20px">
				<ProfilesTab />
			</Tabs.Content>
			<Tabs.Content value="runbooks" style="padding-top:20px">
				<RunbooksTab />
			</Tabs.Content>
		</Tabs.Root>
	{/if}
</div>
