<script lang="ts">
	// Tactile copy-to-clipboard button: flips icon and label from Copy -> Copied for 1.8 s.
	import { copyToClipboard } from '#lib/data/clipboard.js';
	import Icon from './Icon.svelte';

	let {
		text,
		toastLabel,
		label = 'Copy',
		copiedLabel = 'Copied',
		ariaLabel,
		iconSize = 14,
		class: cls = 'btn btn-sec btn-sm',
		disabled = false
	}: {
		text: string;
		toastLabel: string;
		label?: string;
		copiedLabel?: string;
		ariaLabel?: string;
		iconSize?: number;
		class?: string;
		disabled?: boolean;
	} = $props();

	let copied = $state(false);
	let timer: ReturnType<typeof setTimeout> | null = null;

	$effect(() => {
		return () => {
			if (timer) clearTimeout(timer);
		};
	});

	async function handleCopy() {
		const ok = await copyToClipboard(text, toastLabel);
		if (!ok) return;
		copied = true;
		if (timer) clearTimeout(timer);
		timer = setTimeout(() => {
			copied = false;
			timer = null;
		}, 1800);
	}
</script>

<button
	type="button"
	class={cls}
	class:is-copied={copied}
	{disabled}
	aria-label={ariaLabel}
	onclick={() => void handleCopy()}
>
	<span class="copy-ico" aria-hidden="true">
		<Icon name={copied ? 'check' : 'clipboard'} size={iconSize} />
	</span>
	{copied ? copiedLabel : label}
</button>

<style>
	.copy-ico {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		transition: transform var(--t-fast) var(--ease-spring);
	}
	.is-copied .copy-ico {
		color: var(--status-running-text);
		transform: scale(1.12);
	}
	@media (prefers-reduced-motion: reduce) {
		.copy-ico {
			transition: none;
		}
		.is-copied .copy-ico {
			transform: none;
		}
	}
</style>
