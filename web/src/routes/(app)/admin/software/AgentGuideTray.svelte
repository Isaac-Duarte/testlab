<script lang="ts">
	// Inline AI coding agent guide strip and collapsible Markdown preview tray for
	// Software Packs (`.pack.toml`) and Runbook Scripts (`.runbook.toml`).
	import type { Snippet } from 'svelte';
	import { downloadTextFile } from '#lib/data/download.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import {
		buildPackAgentPrompt,
		buildRunbookAgentPrompt
	} from '#lib/domain/software-agent-prompt.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		kind,
		currentToml = '',
		itemName = '',
		itemSlug = '',
		allowIncludeCurrent = false,
		includeLabel,
		leading
	}: {
		kind: 'pack' | 'runbook';
		currentToml?: string;
		itemName?: string;
		itemSlug?: string;
		allowIncludeCurrent?: boolean;
		includeLabel?: string;
		leading?: Snippet;
	} = $props();

	const uid = $props.id();
	const panelId = `${uid}-panel`;

	let open = $state(false);
	let includeCurrent = $state(true);

	const trimmedCurrent = $derived(currentToml.trim());
	const canIncludeCurrent = $derived(allowIncludeCurrent && trimmedCurrent.length > 0);
	const usingCurrent = $derived(canIncludeCurrent && includeCurrent);

	const markdown = $derived(
		kind === 'pack'
			? buildPackAgentPrompt(
					usingCurrent
						? { currentToml: trimmedCurrent, packName: itemName, packSlug: itemSlug }
						: {}
				)
			: buildRunbookAgentPrompt(
					usingCurrent
						? { currentToml: trimmedCurrent, runbookName: itemName, runbookSlug: itemSlug }
						: {}
				)
	);

	const lineCount = $derived(markdown.replace(/\n$/, '').split('\n').length);
	const fileExt = $derived(kind === 'pack' ? '.pack.toml' : '.runbook.toml');
	const filename = $derived(kind === 'pack' ? 'pack-agent-guide.md' : 'runbook-agent-guide.md');
	const toastLabel = $derived(kind === 'pack' ? 'Pack agent guide' : 'Runbook agent guide');
	const sectionLabel = $derived(
		kind === 'pack' ? 'Software pack AI agent guide' : 'Runbook AI agent guide'
	);
	const previewAriaLabel = $derived(
		kind === 'pack'
			? 'Markdown instructions for AI agents authoring software packs'
			: 'Markdown instructions for AI agents authoring runbooks'
	);
	const subtitle = $derived(
		kind === 'pack'
			? 'Copy the .pack.toml schema brief to author or edit a pack with an AI coding agent.'
			: 'Copy the .runbook.toml schema brief to author or edit a runbook with an AI coding agent.'
	);
	const effectiveIncludeLabel = $derived(includeLabel ?? `Include current ${fileExt}`);

	function downloadGuide() {
		downloadTextFile(filename, markdown, 'text/markdown;charset=utf-8');
		toasts.success(`Downloaded ${filename}`);
	}
</script>

{#snippet previewBox()}
	<div class="cmdbox">
		<div class="cmdbox-head">
			<div class="row g-6 min-0 guide-head-meta">
				<span class="mono">{filename}</span>
				<span class="num">· {lineCount} lines</span>
				{#if usingCurrent}
					<span>· includes current TOML</span>
				{/if}
			</div>
			<button type="button" class="btn btn-gh btn-sm" onclick={downloadGuide}>
				<Icon name="download" size={14} />Download .md
			</button>
		</div>
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<pre
			class="cmd guide-pre"
			tabindex="0"
			role="region"
			aria-label={previewAriaLabel}>{markdown}</pre>
	</div>
{/snippet}

{#if leading}
	<div class="stack g-12">
		<div class="between">
			{@render leading()}
			<div class="row g-8">
				{#if canIncludeCurrent}
					<label class="check guide-check">
						<input type="checkbox" bind:checked={includeCurrent} />
						<span class="xs muted">{effectiveIncludeLabel}</span>
					</label>
				{/if}
				<button
					type="button"
					class="disclosure-btn"
					aria-expanded={open}
					aria-controls={open ? panelId : undefined}
					onclick={() => (open = !open)}
				>
					AI agent guide
					<Icon name="chevronDown" size={14} />
				</button>
				<CopyButton text={markdown} {toastLabel} label="Copy Markdown" copiedLabel="Copied" />
			</div>
		</div>

		{#if open}
			<section id={panelId} class="card guide-panel stack g-10 tray-in" aria-label={sectionLabel}>
				<p class="xs muted wrap-any">{subtitle}</p>
				{@render previewBox()}
			</section>
		{/if}
	</div>
{:else}
	<section class="card guide-bar stack g-12" aria-label={sectionLabel}>
		<div class="between">
			<div class="row g-8 min-0 guide-lead">
				<span class="guide-ico" aria-hidden="true">
					<Icon name="terminal" size={14} />
				</span>
				<span class="sm semi">AI agent guide</span>
				<span class="xs muted wrap-any">{subtitle}</span>
			</div>
			<div class="row g-8">
				{#if canIncludeCurrent}
					<label class="check guide-check">
						<input type="checkbox" bind:checked={includeCurrent} />
						<span class="xs muted">{effectiveIncludeLabel}</span>
					</label>
				{/if}
				<button
					type="button"
					class="disclosure-btn"
					aria-expanded={open}
					aria-controls={open ? panelId : undefined}
					onclick={() => (open = !open)}
				>
					{open ? 'Hide preview' : 'Preview'}
					<Icon name="chevronDown" size={14} />
				</button>
				<CopyButton text={markdown} {toastLabel} label="Copy Markdown" copiedLabel="Copied" />
			</div>
		</div>

		{#if open}
			<div id={panelId} class="guide-drawer tray-in stack g-10">
				{@render previewBox()}
			</div>
		{/if}
	</section>
{/if}

<style>
	.guide-bar {
		padding: 10px 14px;
	}
	.guide-panel {
		padding: 14px;
	}
	.guide-lead {
		flex: 1 1 260px;
	}
	.guide-ico {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		width: 24px;
		height: 24px;
		border-radius: var(--radius-sm);
		background: var(--muted);
		color: var(--foreground);
		flex: none;
	}
	.guide-check {
		align-items: center;
		gap: 6px;
		margin-right: 4px;
	}
	.guide-check input {
		width: 15px;
		height: 15px;
		margin: 0;
	}
	.guide-drawer {
		border-top: 1px solid var(--border);
		padding-top: 12px;
	}
	.guide-head-meta {
		color: var(--console-foreground);
	}
	.guide-pre {
		max-height: 340px;
		overflow: auto;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.guide-pre:focus-visible {
		outline: 2px solid var(--ring);
		outline-offset: -2px;
	}
</style>
