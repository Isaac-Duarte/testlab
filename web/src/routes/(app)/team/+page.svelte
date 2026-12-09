<script lang="ts">
	// Team and capacity admin page: host capacity and storage, lifecycle and default quota
	// settings, people and quotas, and the audit log.
	import { getSession } from '#lib/data/queries.svelte.js';
	import LifecycleSettings from '#lib/host/LifecycleSettings.svelte';
	import TeamDefaults from '#lib/host/TeamDefaults.svelte';
	import AuditLogSection from './AuditLogSection.svelte';
	import HostCapacitySection from './HostCapacitySection.svelte';
	import PeopleSection from './PeopleSection.svelte';

	const session = getSession();
</script>

<svelte:head><title>Team and capacity · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Team and capacity</h1>
			<p class="lead">
				Host capacity, quotas and the audit log. People appear here after their first visit.
			</p>
		</div>
	</div>

	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin for more quota or a different role.</span>
		</div>
	{:else}
		<HostCapacitySection />
		<LifecycleSettings />
		<TeamDefaults />
		<PeopleSection />
		<AuditLogSection />
	{/if}
</div>
