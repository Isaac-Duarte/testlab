<script lang="ts">
	// Visual editor for a Software Pack manifest (create, edit, or read-only GitOps inspect).
	// Delegates section forms to focused sub-components under `./pack-editor/`.
	import { packsApi } from '#lib/api/packs.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { emptyPackManifest } from '#lib/domain/packs.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import PackActionsSection from './pack-editor/PackActionsSection.svelte';
	import PackGeneralSection from './pack-editor/PackGeneralSection.svelte';
	import PackOptionsSection from './pack-editor/PackOptionsSection.svelte';
	import PackOsHooksSection from './pack-editor/PackOsHooksSection.svelte';
	import PackParamsSection from './pack-editor/PackParamsSection.svelte';
	import { cloneManifest, type PackEditorSection } from './pack-editor/pack-manifest.js';

	let {
		open = $bindable(false),
		pack = null,
		onsaved
	}: {
		open?: boolean;
		pack?: SoftwarePack | null;
		onsaved?: (saved: SoftwarePack) => void;
	} = $props();

	let section = $state<PackEditorSection>('general');
	let osTab = $state<OsFamily>('windows');
	let manifest = $state<PackManifest>(emptyPackManifest());
	let busy = $state(false);
	let error = $state<unknown>(null);

	const readOnly = $derived(pack?.source === 'gitops');
	const isNew = $derived(!pack);

	const sections = $derived<[PackEditorSection, string][]>([
		['general', 'General'],
		['params', `Params (${manifest.params?.length ?? 0})`],
		['options', `Options (${manifest.install_options?.length ?? 0})`],
		['os', 'OS hooks'],
		['actions', `Actions (${manifest.actions?.length ?? 0})`]
	]);

	$effect(() => {
		if (open) {
			section = 'general';
			osTab = 'windows';
			manifest = pack ? cloneManifest(pack.manifest) : emptyPackManifest();
			error = null;
		}
	});

	async function save(e: SubmitEvent) {
		e.preventDefault();
		if (busy || readOnly) return;
		busy = true;
		error = null;
		try {
			const cleanManifest = cloneManifest(manifest);
			const saved = pack
				? await packsApi.updatePack(pack.id, { manifest: cleanManifest })
				: await packsApi.createPack({ manifest: cleanManifest });
			toasts.success(pack ? `Updated ${saved.name}` : `Created ${saved.name}`);
			void refresh(keys.packs);
			void refresh(keys.pack(saved.id));
			onsaved?.(saved);
			open = false;
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	wide
	title={isNew ? 'New software pack' : readOnly ? `Inspect ${pack?.name}` : `Edit ${pack?.name}`}
	description={readOnly
		? 'Managed by packs_dir GitOps (read-only). Edit the .pack.toml file and run Sync.'
		: 'Reusable vendor-neutral software pack manifest (zero secrets).'}
>
	<div class="seg wrap" role="group" aria-label="Pack editor sections">
		{#each sections as [id, label] (id)}
			<button type="button" aria-pressed={section === id} onclick={() => (section = id)}>
				{label}
			</button>
		{/each}
	</div>

	<form id="pack-editor-form" class="stack g-14 editor-body" onsubmit={save}>
		{#if section === 'general'}
			<PackGeneralSection bind:manifest {readOnly} {isNew} />
		{:else if section === 'params'}
			<PackParamsSection bind:manifest {readOnly} />
		{:else if section === 'options'}
			<PackOptionsSection bind:manifest {readOnly} />
		{:else if section === 'os'}
			<PackOsHooksSection bind:manifest bind:osTab {pack} {readOnly} />
		{:else if section === 'actions'}
			<PackActionsSection bind:manifest {readOnly} />
		{/if}

		{#if error}
			<ErrorNote {error} context="Couldn’t save software pack" />
		{/if}
	</form>

	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			{readOnly ? 'Close' : 'Cancel'}
		</button>
		{#if !readOnly}
			<button type="submit" form="pack-editor-form" class="btn btn-pri" disabled={busy}>
				{busy ? 'Saving…' : isNew ? 'Create pack' : 'Save pack'}
			</button>
		{/if}
	{/snippet}
</Dialog>

<style>
	.editor-body {
		max-height: 58vh;
		overflow-y: auto;
		padding: 4px 6px 4px 4px;
		margin: -4px -6px -4px -4px;
	}
</style>
