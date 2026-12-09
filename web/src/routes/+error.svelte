<script lang="ts">
	// Last resort for errors outside the app shell (unknown app paths get the shell's own
	// not-found page, `(app)/[...rest]`). Styled like the rest, with a way back.
	import { page } from '$app/state';
	import Logo from '#lib/shell/Logo.svelte';
</script>

<svelte:head><title>{page.status === 404 ? 'Not found' : 'Error'} · Testlab</title></svelte:head>

<main
	style="max-width:560px;margin:12vh auto;padding:0 16px;display:flex;flex-direction:column;gap:20px"
>
	<div style="display:flex;gap:8px;align-items:center"><Logo /></div>
	<h1 style="font-size:var(--text-3xl);line-height:40px">
		{page.status === 404 ? 'Page not found' : 'Something went wrong'}
	</h1>
	<p style="font-size:16px;line-height:24px;overflow-wrap:anywhere" class="muted">
		{page.status === 404
			? `Nothing here at ${page.url.pathname}.`
			: (page.error?.message ?? 'This page couldn’t load.')}
	</p>
	<div class="row"><a class="btn btn-pri" href="/">Go to Machines</a></div>
</main>
