<script lang="ts">
	import { page } from '$app/state';
	import { getSession, packProfileQuery, packQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import ProfileWorkspace from '../../../../ProfileWorkspace.svelte';

	const session = getSession();
	const packId = $derived(page.params.id ?? '');
	const profileId = $derived(page.params.profileId ?? '');

	const pack = packQuery(
		() => packId,
		() => session.isAdmin && !!packId
	);
	const profile = packProfileQuery(
		() => profileId,
		() => session.isAdmin && !!profileId
	);
</script>

<svelte:head>
	<title>
		{profile.data
			? `${profile.data.name} · ${pack.data?.name ?? 'Software'} · Testlab`
			: 'Profile · Testlab'}
	</title>
</svelte:head>

<div class="page">
	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin to manage software profiles.</span>
		</div>
	{:else if pack.isPending || profile.isPending}
		<div class="stack g-16" aria-busy="true">
			<Skeleton h="36px" w="280px" r="8px" />
			<Skeleton h="260px" r="10px" />
		</div>
	{:else if pack.isError}
		<ErrorNote
			error={pack.error}
			context="Couldn’t load software pack"
			onretry={() => pack.refetch()}
		/>
	{:else if profile.isError}
		<ErrorNote
			error={profile.error}
			context="Couldn’t load profile"
			onretry={() => profile.refetch()}
		/>
	{:else if pack.data && profile.data}
		<ProfileWorkspace pack={pack.data} profile={profile.data} />
	{/if}
</div>
