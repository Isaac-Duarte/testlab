<script lang="ts">
	// Admin Team, Users & Invites tabbed workspace:
	// - People & invites (default)
	// - Host & defaults (host capacity, lifecycle auto-stop/expiry, default member quotas)
	// - Audit log (filterable, paginated audit trail)
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { Tabs } from 'bits-ui';
	import { getSession, invitesQuery, usersQuery } from '#lib/data/queries.svelte.js';
	import LifecycleSettings from '#lib/host/LifecycleSettings.svelte';
	import TeamDefaults from '#lib/host/TeamDefaults.svelte';
	import AuditLogSection from './AuditLogSection.svelte';
	import HostCapacitySection from './HostCapacitySection.svelte';
	import InvitesSection from './InvitesSection.svelte';
	import PeopleSection from './PeopleSection.svelte';
	import RetentionSection from './RetentionSection.svelte';
	import WebhooksSection from './WebhooksSection.svelte';

	const session = getSession();
	const users = usersQuery();
	const invites = invitesQuery(() => session.isAdmin);

	type TeamTab = 'people' | 'host' | 'alerts' | 'audit';
	const TABS: readonly TeamTab[] = ['people', 'host', 'alerts', 'audit'];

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
	const activeInviteCount = $derived(
		(invites.data ?? []).filter((inv) => !inv.used_at && Date.parse(inv.expires_at) > Date.now())
			.length
	);
</script>

<svelte:head><title>Team and invites · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Team and invites</h1>
			<p class="lead">People, invites, host capacity, lifecycle defaults, and the audit log.</p>
		</div>
		{#if session.isAdmin}
			<a class="btn btn-sec" href="/admin/nodes">Manage nodes</a>
		{/if}
	</div>

	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin for more quota or a different role.</span>
		</div>
	{:else}
		<div class="team-tabs">
			<Tabs.Root value={activeTab} onValueChange={switchTab}>
				<Tabs.List class="tabs" aria-label="Team management sections">
					<Tabs.Trigger class="tab" value="people">
						People &amp; invites
						{#if peopleCount > 0 || activeInviteCount > 0}
							<span class="count">{peopleCount}</span>
						{/if}
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="host">Host &amp; defaults</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="alerts">Alerts &amp; retention</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="audit">Audit log</Tabs.Trigger>
				</Tabs.List>

				<Tabs.Content value="people" class="tab-panel stack g-20">
					<div class="reveal-rise" style="--i:0">
						<PeopleSection />
					</div>
					<div class="reveal-rise" style="--i:1">
						<InvitesSection />
					</div>
				</Tabs.Content>

				<Tabs.Content value="host" class="tab-panel stack g-20">
					<div class="reveal-rise" style="--i:0">
						<HostCapacitySection />
					</div>
					<div class="reveal-rise" style="--i:1">
						<LifecycleSettings />
					</div>
					<div class="reveal-rise" style="--i:2">
						<TeamDefaults />
					</div>
				</Tabs.Content>

				<Tabs.Content value="alerts" class="tab-panel stack g-20">
					<div class="reveal-rise" style="--i:0">
						<WebhooksSection />
					</div>
					<div class="reveal-rise" style="--i:1">
						<RetentionSection />
					</div>
				</Tabs.Content>

				<Tabs.Content value="audit" class="tab-panel">
					<AuditLogSection />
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
