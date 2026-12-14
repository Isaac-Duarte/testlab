<script lang="ts">
	// Accessible scrollable command/snippet box with copy button header.
	import CopyButton from './CopyButton.svelte';

	let {
		title,
		code,
		toastLabel = title,
		ariaLabel = title
	}: {
		title: string;
		code: string;
		toastLabel?: string;
		ariaLabel?: string;
	} = $props();
</script>

<div class="cmdbox">
	<div class="cmdbox-head">
		<span class="medium wrap-any min-0">{title}</span>
		<CopyButton
			text={code}
			{toastLabel}
			class="btn btn-sm cmdbox-copy"
			ariaLabel="Copy {ariaLabel}"
		/>
	</div>
	<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
	<pre class="cmd" tabindex="0" role="region" aria-label={ariaLabel}>{code}</pre>
</div>
