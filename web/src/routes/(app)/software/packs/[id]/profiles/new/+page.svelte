<script lang="ts">
	import { page } from '$app/state';
	import { getSession, packQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import ProfileWorkspace from '../../../../ProfileWorkspace.svelte';

	const session = getSession();
	const packId = $derived(page.params.id ?? '');
	const pack = packQuery(
		() => packId,
		() => session.canWriteMachines && !!packId
	);
</script>

<svelte:head>
	<title>
		{pack.data ? `New profile · ${pack.data.name} · Testlab` : 'New profile · Testlab'}
	</title>
</svelte:head>

<div class="page">
	{#if !session.canWriteMachines}
		<div class="stack g-14">
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/software">Software</a>
				<span aria-hidden="true">/</span>
				<span aria-current="page">New profile</span>
			</nav>
			<div class="note info">
				<span>
					Viewers have read-only access. Ask an admin to update your role to create profiles.
				</span>
			</div>
		</div>
	{:else if pack.isPending}
		<div class="stack g-16" aria-busy="true">
			<Skeleton h="36px" w="280px" r="8px" />
			<Skeleton h="240px" r="10px" />
		</div>
	{:else if pack.isError}
		<div class="stack g-14">
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/software">Software</a>
			</nav>
			<ErrorNote
				error={pack.error}
				context="Couldn’t load software pack"
				onretry={() => pack.refetch()}
			/>
		</div>
	{:else if pack.data}
		<ProfileWorkspace pack={pack.data} profile={null} />
	{/if}
</div>
