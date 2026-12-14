<script lang="ts">
	import { copyToClipboard } from '#lib/data/clipboard.js';
	import CodeEditor from '#lib/ui/CodeEditor.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		value = $bindable(''),
		readOnly,
		ext,
		label,
		headerLabel,
		hint,
		copyToast,
		error = null,
		minHeight = '380px',
		maxHeight = '65vh',
		onupload,
		onvalidate,
		onchange
	}: {
		value?: string;
		readOnly: boolean;
		ext: string;
		label: string;
		headerLabel: string;
		hint: string;
		copyToast: string;
		error?: string | null;
		minHeight?: string;
		maxHeight?: string;
		onupload?: (content: string) => void;
		onvalidate?: () => void;
		onchange?: () => void;
	} = $props();

	async function onFile(e: Event & { currentTarget: HTMLInputElement }) {
		const file = e.currentTarget.files?.[0];
		e.currentTarget.value = '';
		if (file && onupload) onupload(await file.text());
	}
</script>

<div class="between">
	<p class="xs muted">{hint}</p>
	<div class="row g-8">
		{#if !readOnly && onupload}
			<label class="btn btn-sec btn-sm" style="cursor:pointer">
				<Icon name="upload" size={14} />Upload {ext}
				<input type="file" accept=".toml,text/plain" class="sr-only" onchange={onFile} />
			</label>
		{/if}
		{#if !readOnly && onvalidate}
			<button type="button" class="btn btn-sec btn-sm" onclick={onvalidate}>Validate syntax</button>
		{/if}
		<button
			type="button"
			class="btn btn-sec btn-sm"
			onclick={() => void copyToClipboard(value, copyToast)}
		>
			<Icon name="clipboard" size={14} />Copy TOML
		</button>
	</div>
</div>

{#if error}
	<ErrorNote {error} context="Invalid TOML syntax" />
{/if}

<CodeEditor
	bind:value
	language="toml"
	{readOnly}
	{label}
	{headerLabel}
	{minHeight}
	{maxHeight}
	{onchange}
/>
