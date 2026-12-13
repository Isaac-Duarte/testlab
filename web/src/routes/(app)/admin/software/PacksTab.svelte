<script lang="ts">
	// Admin → Software → Packs index: searchable pack list with inline profile links,
	// gliding OS filter, and full-page navigation into each Pack or Profile workspace.
	import { packsApi } from '#lib/api/packs.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackProfile } from '#lib/api/types/PackProfile.js';
	import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { downloadTextFile } from '#lib/data/download.js';
	import { packsQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { osLabelShort } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import AgentGuideTray from './AgentGuideTray.svelte';

	let {
		allProfiles = []
	}: {
		allProfiles?: PackProfile[];
	} = $props();

	const packs = packsQuery();

	type OsFilter = 'all' | OsFamily;
	let search = $state('');
	let osFilter = $state<OsFilter>('all');
	let deleting = $state<SoftwarePackSummary | null>(null);
	let deleteBusy = $state(false);

	const profilesByPack = $derived.by(() => {
		const map: Record<string, PackProfile[]> = {};
		for (const prof of allProfiles) {
			const list = map[prof.pack_id] ?? [];
			list.push(prof);
			map[prof.pack_id] = list;
		}
		return map;
	});

	const filtered = $derived.by(() => {
		const list = packs.data ?? [];
		const q = search.trim().toLowerCase();
		return list.filter((p) => {
			if (osFilter !== 'all' && !p.supported_os.includes(osFilter)) return false;
			if (!q) return true;
			const profNames = (profilesByPack[p.id] ?? []).map((pr) => pr.name.toLowerCase());
			return (
				p.name.toLowerCase().includes(q) ||
				p.slug.toLowerCase().includes(q) ||
				p.category.toLowerCase().includes(q) ||
				p.description.toLowerCase().includes(q) ||
				profNames.some((n) => n.includes(q))
			);
		});
	});

	async function exportPack(summary: SoftwarePackSummary) {
		const toml = await attempt(
			() => packsApi.exportPackToml(summary.id),
			`Couldn’t export ${summary.name}`
		);
		if (!toml) return;
		downloadTextFile(`${summary.slug}.pack.toml`, toml, 'application/toml;charset=utf-8');
		toasts.success(`Exported ${summary.slug}.pack.toml`);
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
	{#if (packs.data?.length ?? 0) > 0}
		<div class="between">
			<SearchBox
				bind:value={search}
				label="Search packs or profiles"
				placeholder="Search packs or profiles…"
			/>
			<Segmented
				bind:value={osFilter}
				label="Filter by platform"
				options={[
					{ value: 'all', label: 'All' },
					{ value: 'windows', label: 'Windows' },
					{ value: 'linux', label: 'Linux' },
					{ value: 'mac_os', label: 'macOS' }
				]}
			/>
		</div>
	{/if}

	<AgentGuideTray kind="pack" />

	{#if packs.isPending}
		<div class="stack g-10" aria-busy="true">
			<Skeleton h="84px" r="10px" />
			<Skeleton h="84px" r="10px" />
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
				No software packs yet. Create one visually, import a <code class="mono">.pack.toml</code>
				file, or sync GitOps.
			</p>
			<div class="row g-8">
				<a class="btn btn-sec btn-sm" href="/admin/software/packs/new">New pack</a>
				<a class="btn btn-sec btn-sm" href="/admin/software/packs/new?mode=toml">Import TOML</a>
			</div>
		</div>
	{:else if filtered.length === 0}
		<div class="card pad">
			<p class="sm muted">No software packs match your filter.</p>
		</div>
	{:else}
		<div class="stack g-10">
			{#each filtered as p, i (p.id)}
				{@const packProfiles = profilesByPack[p.id] ?? []}
				{@const needsProfile =
					p.requires_profile && packProfiles.length === 0 && p.profile_count === 0}
				<article class="card pad pack-row reveal-rise" style="--i:{i}">
					<div class="stack g-6 min-0 grow">
						<div class="row g-8">
							<a class="pack-title" href="/admin/software/packs/{p.id}">{p.name}</a>
							<span class="xs muted mono">{p.slug} · v{p.version}</span>
							<span class="xs muted">{p.category}</span>
							{#if p.source === 'gitops'}
								<span class="chip">GitOps</span>
							{/if}
							{#if !p.requires_profile}
								<StatusBadge look={{ tone: 'run', shape: 'circle', label: 'Stateless' }} dense />
							{:else if needsProfile}
								<StatusBadge
									look={{ tone: 'busy', shape: 'triangle', label: 'Needs profile' }}
									dense
								/>
							{/if}
						</div>
						{#if p.description}
							<p class="sm muted">{p.description}</p>
						{/if}
						<div class="between xs muted">
							<div class="row g-6">
								{#each p.supported_os as os (os)}
									<span class="chip">{osLabelShort(os)}</span>
								{/each}
							</div>
							<span class="wrap-any">
								{#if packProfiles.length > 0}
									Profiles:
									{#each packProfiles as prof, idx (prof.id)}
										{#if idx > 0},
										{/if}<a
											class="prof-link"
											href="/admin/software/packs/{p.id}/profiles/{prof.id}"
										>
											{prof.name}
										</a>
									{/each}
									·
								{:else if p.requires_profile}
									0 profiles ·
								{/if}
								{p.machine_count}
								{p.machine_count === 1 ? 'machine' : 'machines'}
							</span>
						</div>
					</div>
					<div class="row g-6">
						{#if needsProfile}
							<a class="btn btn-sec btn-sm" href="/admin/software/packs/{p.id}/profiles/new">
								Add profile
							</a>
						{:else}
							<a class="btn btn-sec btn-sm" href="/admin/software/packs/{p.id}">
								{p.source === 'gitops' ? 'Inspect' : 'Manage'}
							</a>
						{/if}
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
		flex: 1 1 260px;
	}
	.pack-title {
		color: var(--foreground);
		font-weight: 600;
		text-decoration: none;
	}
	.pack-title:hover {
		text-decoration: underline;
	}
	.prof-link {
		color: var(--foreground);
		text-decoration: underline;
		text-underline-offset: 2px;
	}
</style>
