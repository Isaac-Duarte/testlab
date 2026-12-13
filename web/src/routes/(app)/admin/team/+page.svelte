<script lang="ts">
	// Admin Team tabbed workspace (`/admin/team`):
	// - People & invites (default): member roles/quotas and invite/reset links
	// - Default quotas (`?tab=defaults`): default resource limits for new members
	// Legacy `?tab=host|lifecycle|alerts|audit` bookmarks redirect to `/admin/system`.
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { Tabs } from 'bits-ui';
	import { getSession, groupsQuery, invitesQuery, usersQuery } from '#lib/data/queries.svelte.js';
	import TeamDefaults from '#lib/host/TeamDefaults.svelte';
	import GroupsSection from './GroupsSection.svelte';
	import InvitesSection from './InvitesSection.svelte';
	import PeopleSection from './PeopleSection.svelte';

	const session = getSession();
	const users = usersQuery(() => session.isAdmin);
	const invites = invitesQuery(() => session.isAdmin);
	const groups = groupsQuery(() => session.isAdmin);

	const LEGACY_SYSTEM_TABS: Record<string, string> = {
		host: '/admin/system',
		lifecycle: '/admin/system?tab=lifecycle',
		alerts: '/admin/system?tab=alerts',
		audit: '/admin/system?tab=audit'
	};

	$effect(() => {
		const raw = page.url.searchParams.get('tab');
		const target = raw ? LEGACY_SYSTEM_TABS[raw] : undefined;
		if (target) {
			void goto(target, { replace: true, reset: false });
		}
	});

	type TeamTab = 'people' | 'groups' | 'defaults';
	const TABS: readonly TeamTab[] = ['people', 'groups', 'defaults'];

	const activeTab = $derived.by<TeamTab>(() => {
		const raw = page.url.searchParams.get('tab') as TeamTab | null;
		return raw && TABS.includes(raw) ? raw : 'people';
	});

	function switchTab(next: string) {
		const t = next as TeamTab;
		if (t === activeTab) return;
		const u = new URL(page.url.href);
		if (t === 'people') u.searchParams.delete('tab');
		else u.searchParams.set('tab', t);
		void goto(u, { replace: true, reset: false });
	}

	const peopleCount = $derived((users.data ?? []).length);
	const groupCount = $derived((groups.data ?? []).length);
	const activeInviteCount = $derived(
		(invites.data ?? []).filter((inv) => !inv.used_at && Date.parse(inv.expires_at) > Date.now())
			.length
	);
</script>

<svelte:head><title>Team · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Team</h1>
			<p class="lead">
				People, roles, groups, quotas, invites, and default limits for new members.
			</p>
		</div>
	</div>

	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin for more quota or a different role.</span>
		</div>
	{:else}
		<div class="team-tabs">
			<Tabs.Root value={activeTab} onValueChange={switchTab}>
				<Tabs.List class="tabs" aria-label="Team sections">
					<Tabs.Trigger class="tab" value="people">
						People &amp; invites
						{#if peopleCount > 0 || activeInviteCount > 0}
							<span class="count">{peopleCount}</span>
						{/if}
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="groups">
						Groups
						{#if groupCount > 0}
							<span class="count">{groupCount}</span>
						{/if}
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="defaults">Default quotas</Tabs.Trigger>
				</Tabs.List>

				<Tabs.Content value="people" class="tab-panel stack g-20">
					<div class="reveal-rise" style="--i:0">
						<PeopleSection />
					</div>
					<div class="reveal-rise" style="--i:1">
						<InvitesSection />
					</div>
				</Tabs.Content>

				<Tabs.Content value="groups" class="tab-panel">
					<div class="reveal-rise" style="--i:0">
						<GroupsSection />
					</div>
				</Tabs.Content>

				<Tabs.Content value="defaults" class="tab-panel">
					<div class="reveal-rise" style="--i:0">
						<TeamDefaults />
					</div>
				</Tabs.Content>
			</Tabs.Root>
		</div>
	{/if}
</div>

<style>
	.team-tabs :global(.tab-panel) {
		padding-top: 20px;
	}
</style>
