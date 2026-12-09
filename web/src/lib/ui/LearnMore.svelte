<script lang="ts">
	// A small "Learn more" link into the docs. Opens a new tab, so a half-filled form stays as
	// it is; data-sveltekit-reload because /docs/ is served by labd, not by the SPA's router.
	import { docsUrl, type DocPage } from '#lib/domain/docs.js';
	import Icon from './Icon.svelte';

	let {
		page,
		about,
		label = 'Learn more'
	}: { page: DocPage; about: string; label?: string } = $props();
</script>

<a class="learn-more" href={docsUrl(page)} target="_blank" rel="noopener" data-sveltekit-reload>
	{label}<span class="sr-only"> about {about} (opens in a new tab)</span><Icon
		name="external"
		size={12}
		class="lm-icon"
	/>
</a>

<style>
	/* Inline, same font size as the text around it: it must not change the height of its line. */
	.learn-more {
		font-weight: 500;
		white-space: nowrap;
		/* Underlined: it often sits in a line of muted text (axe link-in-text-block). */
		text-decoration: underline;
		text-underline-offset: 2px;
	}
	.learn-more :global(.lm-icon) {
		display: inline;
		margin-left: 3px;
		vertical-align: -1px;
	}
</style>
