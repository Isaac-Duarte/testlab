<script lang="ts">
	import { page } from '$app/state';
	import { packProfileQuery, packQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import ProfileWorkspace from '../../../../ProfileWorkspace.svelte';

	const packId = $derived(page.params.id ?? '');
	const profileId = $derived(page.params.profileId ?? '');

	const pack = packQuery(
		() => packId,
		() => !!packId
	);
	const profile = packProfileQuery(
		() => profileId,
		() => !!profileId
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
	{#if pack.isPending || profile.isPending}
		<div class="stack g-16" aria-busy="true">
			<Skeleton h="36px" w="280px" r="8px" />
			<Skeleton h="260px" r="10px" />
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
	{:else if profile.isError}
		<div class="stack g-14">
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/software">Software</a>
			</nav>
			<ErrorNote
				error={profile.error}
				context="Couldn’t load profile"
				onretry={() => profile.refetch()}
			/>
		</div>
	{:else if pack.data && profile.data}
		<ProfileWorkspace pack={pack.data} profile={profile.data} />
	{/if}
</div>
