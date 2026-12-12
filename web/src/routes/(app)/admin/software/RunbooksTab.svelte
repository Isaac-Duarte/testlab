<script lang="ts">
	// Admin → Software → Runbooks tab: list/create/edit/delete standalone runbook scripts + TOML Import/Export.
	import { packsApi } from '#lib/api/packs.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { RunbookScript } from '#lib/api/types/RunbookScript.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { downloadTextFile } from '#lib/data/download.js';
	import { runbooksQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { osLabelShort } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import RunbookEditorDialog from './RunbookEditorDialog.svelte';
	import TomlImportDialog from './TomlImportDialog.svelte';

	const runbooks = runbooksQuery();

	let editorOpen = $state(false);
	let editing = $state<RunbookScript | null>(null);
	let importOpen = $state(false);
	let deleting = $state<RunbookScript | null>(null);
	let deleteBusy = $state(false);

	function supportedOses(r: RunbookScript): OsFamily[] {
		const out: OsFamily[] = [];
		if (r.manifest.os.windows) out.push('windows');
		if (r.manifest.os.linux) out.push('linux');
		if (r.manifest.os.mac_os) out.push('mac_os');
		return out;
	}

	async function exportRunbook(r: RunbookScript) {
		const toml = await attempt(() => packsApi.exportRunbookToml(r.id), `Couldn’t export ${r.name}`);
		if (!toml) return;
		downloadTextFile(`${r.slug}.runbook.toml`, toml, 'application/toml;charset=utf-8');
		toasts.success(`Exported ${r.slug}.runbook.toml`);
	}

	async function importRunbook(toml: string) {
		const saved = await packsApi.importRunbookToml(toml);
		toasts.success(`Imported runbook “${saved.name}”`);
		void refresh(keys.runbooks);
	}

	async function confirmDelete() {
		const target = deleting;
		if (!target) return;
		deleteBusy = true;
		const ok = await attempt(async () => {
			await packsApi.deleteRunbook(target.id);
			return true;
		}, `Couldn’t delete runbook “${target.name}”`);
		deleteBusy = false;
		if (ok) {
			deleting = null;
			toasts.success(`Deleted runbook “${target.name}”`);
			void refresh(keys.runbooks);
		}
	}
</script>

<section class="stack g-16" aria-label="Runbooks">
	<div class="between">
		<p class="sm muted">
			Standalone guest diagnostic and maintenance scripts runnable from any machine’s Software tab.
		</p>
		<div class="row g-8">
			<button type="button" class="btn btn-sec btn-sm" onclick={() => (importOpen = true)}>
				<Icon name="upload" size={14} />Import TOML
			</button>
			<button
				type="button"
				class="btn btn-pri btn-sm"
				onclick={() => {
					editing = null;
					editorOpen = true;
				}}
			>
				<Icon name="plus" size={14} />New runbook
			</button>
		</div>
	</div>

	{#if runbooks.isPending}
		<div class="stack g-10" aria-busy="true">
			<Skeleton h="68px" r="10px" />
		</div>
	{:else if runbooks.isError}
		<ErrorNote
			error={runbooks.error}
			context="Couldn’t load runbooks"
			onretry={() => runbooks.refetch()}
		/>
	{:else if !runbooks.data || runbooks.data.length === 0}
		<div class="card pad stack g-12" style="align-items:flex-start">
			<p class="sm muted">
				No runbooks yet. Create one or import a <code class="mono">.runbook.toml</code> file.
			</p>
			<button
				type="button"
				class="btn btn-sec btn-sm"
				onclick={() => {
					editing = null;
					editorOpen = true;
				}}
			>
				New runbook
			</button>
		</div>
	{:else}
		<div class="stack g-10">
			{#each runbooks.data as r (r.id)}
				<article class="card pad rb-row">
					<div class="stack g-6 min-0 grow">
						<div class="row g-8">
							<span class="semi">{r.name}</span>
							<span class="chip mono">{r.slug}</span>
							<span class="chip">{r.category}</span>
							{#if r.source === 'gitops'}
								<span class="chip accent">GitOps · read-only</span>
							{/if}
							{#if r.manifest.safety_snapshot}
								<span class="chip">Safety snapshot</span>
							{/if}
							{#if r.manifest.collect_bundle}
								<span class="chip">Bundle zip</span>
							{/if}
						</div>
						{#if r.description}
							<p class="sm muted">{r.description}</p>
						{/if}
						<div class="row g-6 xs muted">
							{#each supportedOses(r) as os (os)}
								<span class="chip">{osLabelShort(os)}</span>
							{/each}
							<span>
								{r.manifest.params?.length ?? 0}
								{(r.manifest.params?.length ?? 0) === 1 ? 'param' : 'params'}
							</span>
						</div>
					</div>
					<div class="row g-6">
						<button
							type="button"
							class="btn btn-sec btn-sm"
							onclick={() => {
								editing = r;
								editorOpen = true;
							}}
						>
							{r.source === 'gitops' ? 'Inspect' : 'Edit'}
						</button>
						<button type="button" class="btn btn-gh btn-sm" onclick={() => void exportRunbook(r)}>
							<Icon name="download" size={14} />Export
						</button>
						{#if r.source !== 'gitops'}
							<button type="button" class="btn btn-red btn-sm" onclick={() => (deleting = r)}>
								Delete
							</button>
						{/if}
					</div>
				</article>
			{/each}
		</div>
	{/if}
</section>

<RunbookEditorDialog bind:open={editorOpen} runbook={editing} />

<TomlImportDialog
	bind:open={importOpen}
	idPrefix="imp-rb"
	title="Import runbook TOML"
	description="Paste a .runbook.toml manifest or choose a file from disk."
	fileLabel="Choose .runbook.toml file"
	submitLabel="Import runbook"
	errorContext="Couldn’t import runbook"
	onimport={importRunbook}
/>

<Dialog
	bind:open={
		() => !!deleting,
		(v) => {
			if (!v && !deleteBusy) deleting = null;
		}
	}
	alert
	title={deleting ? `Delete runbook “${deleting.name}”?` : 'Delete runbook?'}
	description="Deletes this runbook script and its sealed secrets."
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
			{deleteBusy ? 'Deleting…' : 'Delete runbook'}
		</button>
	{/snippet}
</Dialog>

<style>
	.rb-row {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		gap: 16px;
		flex-wrap: wrap;
	}
	.rb-row > .grow {
		flex: 1 1 220px;
	}
</style>
