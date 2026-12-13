<script lang="ts">
	import { page } from '$app/state';
	import { runbookQuery } from '#lib/data/queries.svelte.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import RunbookWorkspace from '../../RunbookWorkspace.svelte';

	const id = $derived(page.params.id ?? '');
	const runbook = runbookQuery(
		() => id,
		() => !!id
	);
</script>

<svelte:head>
	<title>
		{runbook.data ? `${runbook.data.name} · Runbooks · Testlab` : 'Runbook · Testlab'}
	</title>
</svelte:head>

<div class="page">
	{#if runbook.isPending}
		<div class="stack g-16" aria-busy="true">
			<Skeleton h="36px" w="280px" r="8px" />
			<Skeleton h="260px" r="10px" />
		</div>
	{:else if runbook.isError}
		<div class="stack g-14">
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/software?tab=runbooks">Software</a>
			</nav>
			<ErrorNote
				error={runbook.error}
				context="Couldn’t load runbook"
				onretry={() => runbook.refetch()}
			/>
		</div>
	{:else if runbook.data}
		<RunbookWorkspace runbook={runbook.data} />
	{/if}
</div>
