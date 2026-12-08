<script lang="ts">
	// Admin-written Markdown (help text, guided agent steps). renderMarkdown escapes all HTML.
	import { renderMarkdown } from '#lib/domain/markdown.js';

	let { text, class: cls = 'sm' }: { text: string; class?: string } = $props();
</script>

<!-- eslint-disable-next-line svelte/no-at-html-tags -- renderMarkdown escapes all HTML -->
<div class="md {cls}">{@html renderMarkdown(text)}</div>

<style>
	.md :global(:first-child) {
		margin-top: 0;
	}
	.md :global(:last-child) {
		margin-bottom: 0;
	}
	.md :global(ul),
	.md :global(ol) {
		padding-left: 20px;
		margin: 6px 0;
	}
	.md :global(ul) {
		list-style: disc;
	}
	.md :global(ol) {
		list-style: decimal;
	}
	.md :global(p) {
		margin: 6px 0;
	}
	.md :global(a) {
		color: var(--primary);
		text-decoration: underline;
	}
	.md :global(code) {
		font-family: var(--font-mono);
		font-size: 0.92em;
		padding: 1px 5px;
		border-radius: 4px;
		background: color-mix(in srgb, var(--foreground) 8%, transparent);
	}
</style>
