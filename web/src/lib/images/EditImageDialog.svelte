<script lang="ts">
	import { untrack } from 'svelte';
	import type { Image } from '#lib/api/types/Image.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import { updateImage } from '#lib/data/image-actions.js';
	import { parseNodeLabels } from '#lib/domain/nodes.js';
	import ActionDialog from '#lib/ui/ActionDialog.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';

	const OS_OPTIONS: { value: OsFamily; label: string }[] = [
		{ value: 'linux', label: 'Linux' },
		{ value: 'windows', label: 'Windows' }
	];

	let { open = $bindable(false), img }: { open?: boolean; img: Image } = $props();
	const isIso = $derived(!!img.custom_iso);

	let name = $state('');
	let description = $state('');
	let os = $state<OsFamily>('linux');
	let labelsRaw = $state('');

	let wasOpen = false;
	$effect(() => {
		const isOpen = open;
		if (isOpen && !wasOpen) {
			untrack(() => {
				name = img.name;
				description = img.custom_iso?.description ?? img.custom?.description ?? '';
				os = img.custom_iso?.os === 'windows' ? 'windows' : 'linux';
				labelsRaw = img.required_node_labels.join(', ');
			});
		}
		wasOpen = isOpen;
	});
</script>

<ActionDialog
	bind:open
	title="Edit {img.name}"
	confirmLabel="Save"
	busyLabel="Saving…"
	confirmDisabled={!name.trim()}
	errorContext="Couldn’t save"
	onconfirm={() =>
		updateImage(
			img,
			name.trim(),
			description.trim(),
			isIso ? os : undefined,
			parseNodeLabels(labelsRaw)
		)}
>
	<div class="field">
		<label class="label" for="ei-name">Name</label>
		<input
			id="ei-name"
			class="input"
			maxlength="64"
			required
			bind:value={name}
			autocomplete="off"
		/>
	</div>
	{#if isIso}
		<div class="field">
			<span class="label">Operating system</span>
			<div class="row">
				<Segmented bind:value={os} options={OS_OPTIONS} label="Operating system" wrap />
			</div>
		</div>
	{/if}
	<div class="field">
		<label class="label" for="ei-desc">Description</label>
		<textarea id="ei-desc" class="input" rows="3" maxlength="500" bind:value={description}
		></textarea>
	</div>
	<div class="field">
		<label class="label" for="ei-labels">
			Required node labels <span class="opt">(optional)</span>
		</label>
		<input
			id="ei-labels"
			class="input mono"
			bind:value={labelsRaw}
			placeholder="gpu, nvme"
			spellcheck="false"
			autocomplete="off"
		/>
		<span class="help">
			Comma-separated node labels required for machines created from this image.
		</span>
	</div>
</ActionDialog>
