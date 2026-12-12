<script lang="ts">
	// Admin → Software → Packs tab: list, create/edit/delete, TOML Import/Export, GitOps Sync.
	import { packsApi } from '#lib/api/packs.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { packsQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { osLabelShort } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import PackEditorDialog from './PackEditorDialog.svelte';

	const packs = packsQuery();

	let editorOpen = $state(false);
	let editingPack = $state<SoftwarePack | null>(null);
	let loadingId = $state<string | null>(null);

	let importOpen = $state(false);
	let importToml = $state('');
	let importBusy = $state(false);
	let importError = $state<unknown>(null);

	let syncBusy = $state(false);
	let deleting = $state<SoftwarePackSummary | null>(null);
	let deleteBusy = $state(false);

	function openNew() {
		editingPack = null;
		editorOpen = true;
	}

	async function openEdit(summary: SoftwarePackSummary) {
		loadingId = summary.id;
		const full = await attempt(() => packsApi.getPack(summary.id), `Couldn’t load ${summary.name}`);
		loadingId = null;
		if (full) {
			editingPack = full;
			editorOpen = true;
		}
	}

	async function exportPack(summary: SoftwarePackSummary) {
		const toml = await attempt(
			() => packsApi.exportPackToml(summary.id),
			`Couldn’t export ${summary.name}`
		);
		if (!toml) return;
		const blob = new Blob([toml], { type: 'application/toml;charset=utf-8' });
		const url = URL.createObjectURL(blob);
		const a = document.createElement('a');
		a.href = url;
		a.download = `${summary.slug}.pack.toml`;
		a.click();
		URL.revokeObjectURL(url);
		toasts.success(`Exported ${summary.slug}.pack.toml`);
	}

	async function submitImport(e: SubmitEvent) {
		e.preventDefault();
		if (importBusy || !importToml.trim()) return;
		importBusy = true;
		importError = null;
		try {
			const saved = await packsApi.importPackToml(importToml);
			importOpen = false;
			importToml = '';
			toasts.success(`Imported ${saved.name}`);
			void refresh(keys.packs);
		} catch (err) {
			importError = err;
		} finally {
			importBusy = false;
		}
	}

	async function loadTomlFile(e: Event & { currentTarget: HTMLInputElement }) {
		const file = e.currentTarget.files?.[0];
		e.currentTarget.value = '';
		if (!file) return;
		importToml = await file.text();
	}

	async function syncPacksDir() {
		syncBusy = true;
		const res = await attempt(() => packsApi.syncPacks(), 'Couldn’t sync packs_dir');
		syncBusy = false;
		if (res) {
			toasts.success(
				'Synced packs_dir',
				`${res.synced_packs.length} packs, ${res.synced_runbooks.length} runbooks loaded.`
			);
			void refresh(keys.packs);
			void refresh(keys.runbooks);
		}
	}

	async function confirmDelete() {
		const target = deleting;
		if (!target) return;
		deleteBusy = true;
		const ok = await attempt(async () => {
			await packsApi.deletePack(target.id);
			return true;
		}, `Couldn’t delete ${target.name}`);
		deleteBusy = false;
		if (ok) {
			deleting = null;
			toasts.success(`Deleted ${target.name}`);
			void refresh(keys.packs);
			void refresh(keys.packProfiles());
		}
	}
</script>

<section class="stack g-16" aria-label="Software packs">
	<div class="between">
		<p class="sm muted" style="flex:1 1 280px">
			Reusable vendor-neutral software manifests. Secrets live in Profiles, never in packs or TOML.
		</p>
		<div class="row g-8">
			<button
				type="button"
				class="btn btn-sec btn-sm"
				disabled={syncBusy}
				onclick={() => void syncPacksDir()}
			>
				<Icon name="refresh" size={14} />{syncBusy ? 'Syncing…' : 'Sync packs_dir'}
			</button>
			<button
				type="button"
				class="btn btn-sec btn-sm"
				onclick={() => {
					importToml = '';
					importError = null;
					importOpen = true;
				}}
			>
				<Icon name="upload" size={14} />Import TOML
			</button>
			<button type="button" class="btn btn-pri btn-sm" onclick={openNew}>
				<Icon name="plus" size={14} />New pack
			</button>
		</div>
	</div>

	{#if packs.isPending}
		<div class="stack g-10" aria-busy="true">
			<Skeleton h="72px" r="10px" />
			<Skeleton h="72px" r="10px" />
		</div>
	{:else if packs.isError}
		<ErrorNote
			error={packs.error}
			context="Couldn’t load software packs"
			onretry={() => packs.refetch()}
		/>
	{:else if !packs.data || packs.data.length === 0}
		<div class="card pad stack g-12" style="align-items:flex-start">
			<p class="sm muted">
				No software packs yet. Create one, import a <code class="mono">.pack.toml</code> file, or
				sync
				<code class="mono">packs_dir</code>.
			</p>
			<div class="row g-8">
				<button type="button" class="btn btn-pri btn-sm" onclick={openNew}>New pack</button>
				<button type="button" class="btn btn-sec btn-sm" onclick={() => (importOpen = true)}>
					Import TOML
				</button>
			</div>
		</div>
	{:else}
		<div class="stack g-10">
			{#each packs.data as p (p.id)}
				<article class="card pad pack-row">
					<div class="stack g-6 min-0 grow">
						<div class="row g-8">
							<span class="semi">{p.name}</span>
							<span class="chip mono">{p.slug}</span>
							<span class="chip mono">v{p.version}</span>
							<span class="chip">{p.category}</span>
							{#if p.source === 'gitops'}
								<span class="chip accent">GitOps · read-only</span>
							{/if}
							{#if !p.requires_profile}
								<span class="chip ok">Stateless</span>
							{/if}
						</div>
						{#if p.description}
							<p class="sm muted">{p.description}</p>
						{/if}
						<div class="row g-6 xs muted">
							{#each p.supported_os as os (os)}
								<span class="chip">{osLabelShort(os)}</span>
							{/each}
							<span>{p.profile_count} {p.profile_count === 1 ? 'profile' : 'profiles'}</span>
							<span>· {p.machine_count} {p.machine_count === 1 ? 'machine' : 'machines'}</span>
						</div>
					</div>
					<div class="row g-6">
						<button
							type="button"
							class="btn btn-sec btn-sm"
							disabled={loadingId === p.id}
							onclick={() => void openEdit(p)}
						>
							{loadingId === p.id ? 'Loading…' : p.source === 'gitops' ? 'Inspect' : 'Edit'}
						</button>
						<button type="button" class="btn btn-gh btn-sm" onclick={() => void exportPack(p)}>
							<Icon name="download" size={14} />Export
						</button>
						{#if p.source !== 'gitops'}
							<button
								type="button"
								class="btn btn-red btn-sm"
								disabled={p.profile_count > 0}
								title={p.profile_count > 0 ? 'Delete its profiles first' : 'Delete pack'}
								onclick={() => (deleting = p)}
							>
								Delete
							</button>
						{/if}
					</div>
				</article>
			{/each}
		</div>
	{/if}
</section>

<PackEditorDialog bind:open={editorOpen} pack={editingPack} />

<Dialog
	bind:open={importOpen}
	title="Import software pack TOML"
	description="Paste a .pack.toml manifest or choose a file from disk."
>
	<form id="import-pack-form" class="stack g-12" onsubmit={submitImport}>
		<div class="row g-8">
			<label class="btn btn-sec btn-sm" style="cursor:pointer">
				<Icon name="upload" size={14} />Choose .pack.toml file
				<input type="file" accept=".toml,text/plain" class="sr-only" onchange={loadTomlFile} />
			</label>
		</div>
		<div class="field">
			<label class="label" for="imp-pack-toml">TOML manifest</label>
			<textarea
				id="imp-pack-toml"
				class="input mono"
				rows="10"
				required
				bind:value={importToml}
				placeholder="schema_version = 1&#10;slug = &quot;my-pack&quot;..."></textarea>
		</div>
		{#if importError}
			<ErrorNote error={importError} context="Couldn’t import pack" />
		{/if}
	</form>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={importBusy}
			onclick={() => (importOpen = false)}
		>
			Cancel
		</button>
		<button
			type="submit"
			form="import-pack-form"
			class="btn btn-pri"
			disabled={importBusy || !importToml.trim()}
		>
			{importBusy ? 'Importing…' : 'Import pack'}
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={
		() => !!deleting,
		(v) => {
			if (!v && !deleteBusy) deleting = null;
		}
	}
	alert
	title={deleting ? `Delete pack “${deleting.name}”?` : 'Delete pack?'}
	description="Removes the software pack definition. Existing machines keep their guest files."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={deleteBusy}
			onclick={() => (deleting = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={deleteBusy}
			onclick={() => void confirmDelete()}
		>
			{deleteBusy ? 'Deleting…' : 'Delete pack'}
		</button>
	{/snippet}
</Dialog>

<style>
	.pack-row {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		gap: 16px;
		flex-wrap: wrap;
	}
	.pack-row > .grow {
		flex: 1 1 220px;
	}
</style>
