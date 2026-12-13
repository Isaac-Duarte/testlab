<script lang="ts">
	// "Add a file that's on the host": an installer ISO an admin downloaded by hand (Windows),
	// or a copy of a driver disc. Testlab checks it and reads it where it is.
	import { registerImage } from '#lib/data/image-actions.js';
	import { checkHostPath } from '#lib/domain/images.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		catalogId,
		name,
		sourcePage,
		hostname
	}: {
		open?: boolean;
		catalogId: string;
		name: string;
		sourcePage?: string | null;
		hostname?: string;
	} = $props();

	let path = $state('');
	let touched = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let input = $state<HTMLInputElement>();
	const problem = $derived(checkHostPath(path));
	const fieldId = $derived(`reg-path-${catalogId}`);

	$effect(() => {
		if (open) {
			error = null;
			touched = false;
		}
	});

	async function submit(e: Event) {
		e.preventDefault();
		touched = true;
		if (problem) {
			input?.focus();
			return;
		}
		busy = true;
		error = null;
		try {
			await registerImage(catalogId, name, path);
			open = false;
			path = '';
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog bind:open title="Add the {name} file" initialFocus={() => input}>
	<form id="reg-{catalogId}" class="stack" style="gap:14px" onsubmit={submit} novalidate>
		<p class="body sm">
			{#if sourcePage}
				Download it from <a href={sourcePage} target="_blank" rel="noopener">
					{new URL(sourcePage).host}<span class="sr-only"> (opens in a new tab)</span>
				</a>, copy it to the controller{hostname ? ` (${hostname})` : ''}, then enter its full local
				path.
			{:else}
				Copy the file to the controller{hostname ? ` (${hostname})` : ''}, then enter its full local
				path.
			{/if}
			The file is verified and read in place; it’s never moved, changed or deleted.
		</p>
		<div class="field">
			<label class="label" for={fieldId}>Controller local path</label>
			<input
				bind:this={input}
				id={fieldId}
				class="input mono {touched && problem ? 'bad' : ''}"
				bind:value={path}
				placeholder="/srv/iso/Win11_x64.iso"
				spellcheck="false"
				autocomplete="off"
				aria-invalid={touched && !!problem}
				aria-describedby="{fieldId}-help"
			/>
			<span id="{fieldId}-help" class="help {touched && problem ? 'err' : ''}" aria-live="polite">
				{#if touched && problem}<Icon name="warning" size={14} />{problem}{:else}An absolute path on
					the controller filesystem, not your computer.{/if}
			</span>
		</div>
		{#if error}<ErrorNote {error} context="Couldn’t add that file" />{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button type="submit" form="reg-{catalogId}" class="btn btn-pri" disabled={busy}>
			{busy ? 'Adding…' : 'Add and check it'}
		</button>
	{/snippet}
</Dialog>
