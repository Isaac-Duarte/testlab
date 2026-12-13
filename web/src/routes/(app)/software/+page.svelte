<script lang="ts">
	// Software (`/software`): pack-centric index with two top-level tabs
	// (Packs with embedded Profiles, and Runbooks). Available to all signed-in users;
	// authoring is enabled for non-Viewer roles and GitOps sync for Admins/Operators.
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
	const packs = packsQuery();
	const profiles = packProfilesQuery();
	const runbooks = runbooksQuery();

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
		<div class="min-0">
			<h1>Software</h1>
			<p class="lead">
				Global and shared software packs, environment profiles, and standalone guest runbooks.
			</p>
		</div>
		{#if session.canManageInfra || session.canWriteMachines}
			<div class="row g-8">
				{#if session.canManageInfra}
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={syncBusy}
						onclick={() => void syncGitOps()}
					>
						<Icon name="refresh" size={14} />{syncBusy ? 'Syncing…' : 'Sync GitOps'}
					</button>
				{/if}
				{#if session.canWriteMachines}
					<a
						class="btn btn-sec btn-sm"
						href={tab === 'packs'
							? '/software/packs/new?mode=toml'
							: '/software/runbooks/new?mode=toml'}
					>
						<Icon name="upload" size={14} />Import TOML
					</a>
					<a
						class="btn btn-pri btn-sm"
						href={tab === 'packs' ? '/software/packs/new' : '/software/runbooks/new'}
					>
						<Icon name="plus" size={14} />{tab === 'packs' ? 'New pack' : 'New runbook'}
					</a>
				{/if}
			</div>
		{/if}
	</div>

	<div class="sw-tabs">
		<Tabs.Root value={tab} onValueChange={(v) => setTab(v as SoftwareTab)}>
			<Tabs.List class="tabs" aria-label="Software sections">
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
</div>

<style>
	.sw-tabs :global(.tab-panel) {
		padding-top: 20px;
	}
</style>
