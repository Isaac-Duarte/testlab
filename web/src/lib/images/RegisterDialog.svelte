<script lang="ts">
	import { registerImage } from '#lib/data/image-actions.js';
	import { checkHostPath } from '#lib/domain/images.js';
	import ActionDialog from '#lib/ui/ActionDialog.svelte';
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
	let input = $state.raw<HTMLInputElement>();
	const problem = $derived(checkHostPath(path));
	const fieldId = $derived(`reg-path-${catalogId}`);

	$effect(() => {
		if (open) touched = false;
	});
</script>

<ActionDialog
	bind:open
	title="Add the {name} file"
	initialFocus={() => input}
	confirmLabel="Add and check it"
	busyLabel="Adding…"
	errorContext="Couldn’t add that file"
	onconfirm={async () => {
		touched = true;
		if (problem) {
			input?.focus();
			return false;
		}
		await registerImage(catalogId, name, path);
		path = '';
	}}
>
	<p class="body">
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
</ActionDialog>
