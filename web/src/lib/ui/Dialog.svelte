<script lang="ts">
	// Modal dialog on Bits UI: focus trap, Escape to close, focus returns to the trigger.
	// `alert` = alertdialog (destructive confirms: no closing by clicking outside).
	import { AlertDialog, Dialog } from 'bits-ui';
	import type { Snippet } from 'svelte';

	let {
		open = $bindable(false),
		title,
		description,
		alert = false,
		wide = false,
		initialFocus,
		children,
		actions
	}: {
		open?: boolean;
		title: string;
		description?: string;
		alert?: boolean;
		/** Wider container (640px) for multi-column editor forms. */
		wide?: boolean;
		/** Element to focus when it opens (e.g. the type-to-confirm field). Default: first focusable. */
		initialFocus?: () => HTMLElement | null | undefined;
		children?: Snippet;
		actions: Snippet;
	} = $props();

	function focusFirst(e: Event) {
		const el = initialFocus?.();
		if (el) {
			e.preventDefault();
			el.focus();
		}
	}
</script>

{#if alert}
	<AlertDialog.Root bind:open>
		<AlertDialog.Portal>
			<AlertDialog.Overlay class="overlay" />
			<AlertDialog.Content class="dialog {wide ? 'dialog-wide' : ''}" onOpenAutoFocus={focusFirst}>
				<AlertDialog.Title class="dialog-title">{title}</AlertDialog.Title>
				{#if description}<AlertDialog.Description class="body">
						{description}
					</AlertDialog.Description>{/if}
				{@render children?.()}
				<div class="actions">{@render actions()}</div>
			</AlertDialog.Content>
		</AlertDialog.Portal>
	</AlertDialog.Root>
{:else}
	<Dialog.Root bind:open>
		<Dialog.Portal>
			<Dialog.Overlay class="overlay" />
			<Dialog.Content class="dialog {wide ? 'dialog-wide' : ''}" onOpenAutoFocus={focusFirst}>
				<Dialog.Title class="dialog-title">{title}</Dialog.Title>
				{#if description}<Dialog.Description class="body">{description}</Dialog.Description>{/if}
				{@render children?.()}
				<div class="actions">{@render actions()}</div>
			</Dialog.Content>
		</Dialog.Portal>
	</Dialog.Root>
{/if}
