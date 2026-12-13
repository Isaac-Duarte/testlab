<script lang="ts">
	// Admin → Software → Runbooks index: full-page navigation into Runbook workspaces.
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
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import AgentGuideTray from './AgentGuideTray.svelte';

	const runbooks = runbooksQuery();

	let search = $state('');
	let deleting = $state<RunbookScript | null>(null);
	let deleteBusy = $state(false);

	const filtered = $derived.by(() => {
		const list = runbooks.data ?? [];
		const q = search.trim().toLowerCase();
		if (!q) return list;
		return list.filter(
			(r) =>
				r.name.toLowerCase().includes(q) ||
				r.slug.toLowerCase().includes(q) ||
				r.category.toLowerCase().includes(q) ||
				r.description.toLowerCase().includes(q)
		);
	});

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
	{#if (runbooks.data?.length ?? 0) > 0}
		<div class="between">
			<SearchBox bind:value={search} label="Search runbooks" placeholder="Search runbooks…" />
			<p class="xs muted">Standalone guest diagnostic and maintenance scripts.</p>
		</div>
	{/if}

	<AgentGuideTray kind="runbook" />

	{#if runbooks.isPending}
		<div class="stack g-10" aria-busy="true">
			<Skeleton h="76px" r="10px" />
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
				No runbooks yet. Create one visually or import a <code class="mono">.runbook.toml</code>
				file.
			</p>
			<div class="row g-8">
				<a class="btn btn-sec btn-sm" href="/admin/software/runbooks/new">New runbook</a>
				<a class="btn btn-sec btn-sm" href="/admin/software/runbooks/new?mode=toml">Import TOML</a>
			</div>
		</div>
	{:else if filtered.length === 0}
		<div class="card pad">
			<p class="sm muted">No runbooks match your search.</p>
		</div>
	{:else}
		<div class="stack g-10">
			{#each filtered as r, i (r.id)}
				<article class="card pad rb-row reveal-rise" style="--i:{i}">
					<div class="stack g-6 min-0 grow">
						<div class="row g-8">
							<a class="rb-title" href="/admin/software/runbooks/{r.id}">{r.name}</a>
							<span class="xs muted mono">{r.slug}</span>
							<span class="xs muted">{r.category}</span>
							{#if r.source === 'gitops'}
								<span class="chip">GitOps</span>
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
						<div class="row g-8 xs muted">
							{#each supportedOses(r) as os (os)}
								<span class="chip">{osLabelShort(os)}</span>
							{/each}
							<span>
								{r.manifest.params?.length ?? 0}
								{(r.manifest.params?.length ?? 0) === 1 ? 'parameter' : 'parameters'}
							</span>
							{#if r.secret_keys_set.length > 0}
								<span>
									{r.secret_keys_set.length}
									{r.secret_keys_set.length === 1 ? 'secret' : 'secrets'} sealed
								</span>
							{/if}
						</div>
					</div>
					<div class="row g-6">
						<a class="btn btn-sec btn-sm" href="/admin/software/runbooks/{r.id}">
							{r.source === 'gitops' ? 'Inspect' : 'Edit'}
						</a>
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
		flex: 1 1 260px;
	}
	.rb-title {
		color: var(--foreground);
		font-weight: 600;
		text-decoration: none;
	}
	.rb-title:hover {
		text-decoration: underline;
	}
</style>
