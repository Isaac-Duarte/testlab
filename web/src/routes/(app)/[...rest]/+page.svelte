<script lang="ts">
	// Not found, inside the app shell (WP-27): what was asked for, and the ways back.
	import { page } from '$app/state';
	import Icon from '#lib/ui/Icon.svelte';
</script>

<svelte:head><title>Not found · Testlab</title></svelte:head>

<div class="page">
	<section
		class="card"
		aria-labelledby="nf-t"
		style="padding:40px clamp(20px,5vw,56px);display:flex;flex-direction:column;gap:16px;max-width:640px"
	>
		<span class="chip" style="align-self:flex-start">404</span>
		<h1 id="nf-t" style="font-size:var(--text-2xl);line-height:34px">Page not found</h1>
		<p class="muted" style="font-size:15px;line-height:22px;overflow-wrap:anywhere">
			Nothing here at <span class="mono">{page.url.pathname}</span>. The link may be old or
			mistyped.
		</p>
		<div class="row" style="gap:10px">
			<a class="btn btn-pri" href="/"><Icon name="machines" />Go to Machines</a>
			<a class="btn btn-gh" href="/help">Help</a>
		</div>
	</section>
</div>
