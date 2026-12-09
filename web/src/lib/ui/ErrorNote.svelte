<script lang="ts">
	// An error as the Voice page wants it: what happened, why, what to do, and the button.
	import { joinSentences, toUiError, type UiError } from '#lib/api/errors.js';
	import Icon from './Icon.svelte';

	let {
		error,
		context,
		onretry,
		retryLabel = 'Try again'
	}: { error: unknown; context?: string; onretry?: () => void; retryLabel?: string } = $props();

	const e: UiError = $derived(toUiError(error, context));
</script>

<div class="note bad" role="alert">
	<Icon name="warning" />
	<div class="stack" style="gap:6px;flex:1">
		<span>
			<b style="font-weight:600">{joinSentences(e.title)}</b>{#if e.detail}&nbsp;{e.detail}{/if}
		</span>
		<span>{e.hint}</span>
		{#if onretry && e.retryable}
			<button
				type="button"
				class="btn btn-sec btn-sm"
				style="align-self:flex-start"
				onclick={onretry}
			>
				<Icon name="refresh" />{retryLabel}
			</button>
		{/if}
	</div>
</div>
