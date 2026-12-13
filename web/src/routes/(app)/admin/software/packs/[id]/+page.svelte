<script lang="ts">
	import { page } from '$app/state';
	import { getSession, packQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import PackWorkspace from '../../PackWorkspace.svelte';

	const session = getSession();
	const id = $derived(page.params.id ?? '');
	const pack = packQuery(
		() => id,
		() => session.isAdmin && !!id
	);
</script>

<svelte:head>
	<title>{pack.data ? `${pack.data.name} · Software · Testlab` : 'Software pack · Testlab'}</title>
</svelte:head>

<div class="page">
	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin to manage software packs.</span>
		</div>
	{:else if pack.isPending}
		<div class="stack g-16" aria-busy="true">
			<Skeleton h="36px" w="280px" r="8px" />
			<Skeleton h="42px" r="8px" />
			<Skeleton h="240px" r="10px" />
		</div>
	{:else if pack.isError}
		<div class="stack g-14">
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/admin/software">Software</a>
			</nav>
			<ErrorNote
				error={pack.error}
				context="Couldn’t load software pack"
				onretry={() => pack.refetch()}
			/>
		</div>
	{:else if pack.data}
		<PackWorkspace pack={pack.data} />
	{/if}
</div>
