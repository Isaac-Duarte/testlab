<script lang="ts">
	import { page } from '$app/state';
	import { getSession } from '#lib/data/queries.svelte.js';
	import RunbookWorkspace from '../../RunbookWorkspace.svelte';

	const session = getSession();
	const initialMode = $derived<'visual' | 'toml'>(
		page.url.searchParams.get('mode') === 'toml' ? 'toml' : 'visual'
	);
</script>

<svelte:head><title>New runbook · Testlab</title></svelte:head>

<div class="page">
	{#if !session.canWriteMachines}
		<div class="stack g-14">
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/software?tab=runbooks">Software</a>
				<span aria-hidden="true">/</span>
				<span aria-current="page">New runbook</span>
			</nav>
			<div class="note info">
				<span>
					Viewers have read-only access. Ask an admin to update your role to create runbooks.
				</span>
			</div>
		</div>
	{:else}
		<RunbookWorkspace runbook={null} {initialMode} />
	{/if}
</div>
