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
	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin to add software packs.</span>
		</div>
	{:else}
		<PackWorkspace pack={null} {initialMode} />
	{/if}
</div>
