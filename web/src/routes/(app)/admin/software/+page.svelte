<script lang="ts">
	// Admin → Software (`/admin/software`): pack-centric index with two top-level tabs
	// (Packs with embedded Profiles, and Runbooks). All authoring happens in dedicated workspaces.
	import { Tabs } from 'bits-ui';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { packsApi } from '#lib/api/packs.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import {
		getSession,
		packProfilesQuery,
		packsQuery,
		runbooksQuery
	} from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';
	import PacksTab from './PacksTab.svelte';
	import RunbooksTab from './RunbooksTab.svelte';

	const session = getSession();
	const packs = packsQuery(() => session.isAdmin);
	const profiles = packProfilesQuery(undefined, () => session.isAdmin);
	const runbooks = runbooksQuery(() => session.isAdmin);

	type SoftwareTab = 'packs' | 'runbooks';
	const tab = $derived<SoftwareTab>(
		page.url.searchParams.get('tab') === 'runbooks' ? 'runbooks' : 'packs'
	);

	let syncBusy = $state(false);

	function setTab(next: SoftwareTab) {
		if (next === tab) return;
		const u = new URL(page.url.href);
		if (next === 'packs') u.searchParams.delete('tab');
		else u.searchParams.set('tab', next);
		void goto(u, { replace: true, reset: false });
	}

	async function syncGitOps() {
		syncBusy = true;
		const res = await attempt(() => packsApi.syncPacks(), 'Couldn’t sync GitOps');
		syncBusy = false;
		if (res) {
			toasts.success(
				'Synced GitOps',
				`${res.synced_packs.length} packs, ${res.synced_runbooks.length} runbooks loaded.`
			);
			void refresh(keys.packs);
			void refresh(keys.packProfiles());
			void refresh(keys.runbooks);
		}
	}
</script>

<svelte:head><title>Software · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Software</h1>
			<p class="lead">
				Manage software packs, their environment profiles, and standalone guest runbooks.
			</p>
		</div>
		{#if session.isAdmin}
			<div class="row g-8">
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={syncBusy}
					onclick={() => void syncGitOps()}
				>
					<Icon name="refresh" size={14} />{syncBusy ? 'Syncing…' : 'Sync GitOps'}
				</button>
				<a
					class="btn btn-sec btn-sm"
					href={tab === 'packs'
						? '/admin/software/packs/new?mode=toml'
						: '/admin/software/runbooks/new?mode=toml'}
				>
					<Icon name="upload" size={14} />Import TOML
				</a>
				<a
					class="btn btn-pri btn-sm"
					href={tab === 'packs' ? '/admin/software/packs/new' : '/admin/software/runbooks/new'}
				>
					<Icon name="plus" size={14} />{tab === 'packs' ? 'New pack' : 'New runbook'}
				</a>
			</div>
		{/if}
	</div>

	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin to add software packs, profiles, or runbooks.</span>
		</div>
	{:else}
		<div class="sw-tabs">
			<Tabs.Root value={tab} onValueChange={(v) => setTab(v as SoftwareTab)}>
				<Tabs.List class="tabs" aria-label="Software management sections">
					<Tabs.Trigger class="tab" value="packs">
						Packs{#if packs.data}<span class="count">{packs.data.length}</span>{/if}
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="runbooks">
						Runbooks{#if runbooks.data}<span class="count">{runbooks.data.length}</span>{/if}
					</Tabs.Trigger>
				</Tabs.List>
				<Tabs.Content value="packs" class="tab-panel">
					<PacksTab allProfiles={profiles.data ?? []} />
				</Tabs.Content>
				<Tabs.Content value="runbooks" class="tab-panel">
					<RunbooksTab />
				</Tabs.Content>
			</Tabs.Root>
		</div>
	{/if}
</div>

<style>
	.sw-tabs :global(.tab-panel) {
		padding-top: 20px;
	}
	.sw-tabs :global(.tab-panel[data-state='active']) {
		animation: tab-rise 190ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) backwards;
	}
	@keyframes tab-rise {
		from {
			opacity: 0;
			transform: translateY(6px);
		}
		to {
			opacity: 1;
			transform: none;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.sw-tabs :global(.tab-panel[data-state='active']) {
			animation: none;
		}
	}
</style>
