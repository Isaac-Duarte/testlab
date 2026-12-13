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
		() => session.isAdmin && !!packId
	);
</script>

<svelte:head>
	<title>
		{pack.data ? `New profile · ${pack.data.name} · Testlab` : 'New profile · Testlab'}
	</title>
</svelte:head>

<div class="page">
	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin to manage software profiles.</span>
		</div>
	{:else if pack.isPending}
		<div class="stack g-16" aria-busy="true">
			<Skeleton h="36px" w="280px" r="8px" />
			<Skeleton h="240px" r="10px" />
		</div>
	{:else if pack.isError}
		<ErrorNote
			error={pack.error}
			context="Couldn’t load software pack"
			onretry={() => pack.refetch()}
		/>
	{:else if pack.data}
		<ProfileWorkspace pack={pack.data} profile={null} />
	{/if}
</div>
