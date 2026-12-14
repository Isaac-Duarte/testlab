<script lang="ts">
	// Shared action/confirm/form dialog wrapper over `Dialog.svelte`:
	// manages `busy` & inline `error` state, Enter-to-submit form wrapping, and standard footer buttons.
	import type { Snippet } from 'svelte';
	import Dialog from './Dialog.svelte';
	import ErrorNote from './ErrorNote.svelte';
	import Icon from './Icon.svelte';
	import type { IconName } from './icons.js';

	let {
		open = $bindable(false),
		title,
		description,
		alert = false,
		wide = false,
		initialFocus,
		confirmLabel = 'Confirm',
		busyLabel,
		cancelLabel = 'Cancel',
		confirmVariant = 'pri',
		confirmIcon,
		confirmDisabled = false,
		okOnly = false,
		formClass = 'stack sm g-14',
		errorContext = 'Action failed',
		onconfirm,
		children
	}: {
		open?: boolean;
		title: string;
		description?: string;
		alert?: boolean;
		wide?: boolean;
		initialFocus?: () => HTMLElement | null | undefined;
		confirmLabel?: string;
		busyLabel?: string;
		cancelLabel?: string;
		confirmVariant?: 'pri' | 'des';
		confirmIcon?: IconName;
		confirmDisabled?: boolean;
		okOnly?: boolean;
		formClass?: string;
		errorContext?: string;
		/** Return `false` to keep the dialog open without treating it as an error. */
		onconfirm: () => Promise<boolean | void> | boolean | void;
		children?: Snippet;
	} = $props();

	let busy = $state(false);
	let error = $state<unknown>(null);

	$effect(() => {
		if (open) error = null;
	});

	async function run(e?: SubmitEvent) {
		e?.preventDefault();
		if (busy || confirmDisabled) return;
		busy = true;
		error = null;
		try {
			const res = await onconfirm();
			if (res !== false) open = false;
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog bind:open {title} {description} {alert} {wide} {initialFocus}>
	<form class={formClass} onsubmit={run} novalidate>
		{@render children?.()}
		{#if error}
			<ErrorNote {error} context={errorContext} />
		{/if}
	</form>
	{#snippet actions()}
		{#if okOnly}
			<button type="button" class="btn btn-pri" onclick={() => (open = false)}>OK</button>
		{:else}
			<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
				{cancelLabel}
			</button>
			<button
				type="button"
				class="btn btn-{confirmVariant}"
				disabled={busy || confirmDisabled}
				onclick={() => void run()}
			>
				{#if confirmIcon}<Icon name={confirmIcon} />{/if}{busy
					? (busyLabel ?? confirmLabel)
					: confirmLabel}
			</button>
		{/if}
	{/snippet}
</Dialog>
