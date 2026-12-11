<script lang="ts">
	// Admin Team, Users & Invites page: invites, people/quotas/offboarding, host capacity,
	// lifecycle and default quota settings, and the audit log.
	import { getSession } from '#lib/data/queries.svelte.js';
	import LifecycleSettings from '#lib/host/LifecycleSettings.svelte';
	import TeamDefaults from '#lib/host/TeamDefaults.svelte';
	import AuditLogSection from './AuditLogSection.svelte';
	import HostCapacitySection from './HostCapacitySection.svelte';
	import InvitesSection from './InvitesSection.svelte';
	import PeopleSection from './PeopleSection.svelte';

	const session = getSession();
</script>

<svelte:head><title>Team and invites · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Team and invites</h1>
			<p class="lead">Invites, accounts, quotas, host capacity, and the audit log.</p>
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
		<InvitesSection />
		<PeopleSection />
		<HostCapacitySection />
		<LifecycleSettings />
		<TeamDefaults />
		<AuditLogSection />
	{/if}
</div>
