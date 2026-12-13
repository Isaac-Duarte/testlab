<script lang="ts">
	import { page } from '$app/state';
	import { getSession } from '#lib/data/queries.svelte.js';
	import PackWorkspace from '../../PackWorkspace.svelte';

	const session = getSession();
	const initialMode = $derived<'visual' | 'toml'>(
		page.url.searchParams.get('mode') === 'toml' ? 'toml' : 'visual'
	);
</script>

<svelte:head><title>New software pack · Testlab</title></svelte:head>

<div class="page">
	{#if !session.canWriteMachines}
		<div class="stack g-14">
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/software">Software</a>
				<span aria-hidden="true">/</span>
				<span aria-current="page">New pack</span>
			</nav>
			<div class="note info">
				<span>
					Viewers have read-only access. Ask an admin to update your role to create packs.
				</span>
			</div>
		</div>
	{:else}
		<PackWorkspace pack={null} {initialMode} />
	{/if}
</div>
