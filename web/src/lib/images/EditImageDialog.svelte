<script lang="ts">
	// Rename a custom base image or custom ISO, or change its description / OS family.
	import { untrack } from 'svelte';
	import type { Image } from '#lib/api/types/Image.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import { updateImage } from '#lib/data/image-actions.js';
	import { parseNodeLabels } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';

	const OS_OPTIONS: { value: OsFamily; label: string }[] = [
		{ value: 'linux', label: 'Linux' },
		{ value: 'windows', label: 'Windows' }
	];

	let { open = $bindable(false), img }: { open?: boolean; img: Image } = $props();
	let name = $state('');
	let description = $state('');
	let os = $state<OsFamily>('linux');
	let labelsRaw = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);

	const isIso = $derived(!!img.custom_iso);

	let wasOpen = false;
	$effect(() => {
		const isOpen = open;
		if (isOpen && !wasOpen) {
			untrack(() => {
				name = img.name;
				description = img.custom_iso?.description ?? img.custom?.description ?? '';
				os = img.custom_iso?.os === 'windows' ? 'windows' : 'linux';
				labelsRaw = img.required_node_labels.join(', ');
				error = null;
			});
		}
		wasOpen = isOpen;
	});

	async function save() {
		if (busy || !name.trim()) return;
		busy = true;
		error = null;
		try {
			await updateImage(
				img,
				name.trim(),
				description.trim(),
				isIso ? os : undefined,
				parseNodeLabels(labelsRaw)
			);
			open = false;
		} catch (e) {
			error = e;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog bind:open title="Edit {img.name}">
	<form
		class="stack sm"
		style="gap:14px"
		onsubmit={(e) => {
			e.preventDefault();
			void save();
		}}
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
		{#if error}<ErrorNote {error} context="Couldn’t save" />{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button type="button" class="btn btn-pri" disabled={busy || !name.trim()} onclick={save}>
			{busy ? 'Saving…' : 'Save'}
		</button>
	{/snippet}
</Dialog>
